//! Inference credentials limited to the lifetime of a local coding agent.
//!
//! The local site owner can request a key for a launch. Only a verifier and the process identity
//! survive in storage. An exit watch refuses new calls and ends current calls even if the agent's
//! children are still running.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use dotcore_domain::{deployment::secret::SecretValue, real_time};
use dotcore_host_process::{ExitWatch, boot_id, start_token};
use dotcore_proto::dotcore::access::v1::{
    IssueCodingAgentCredentialRequest, IssueCodingAgentCredentialResponse,
    coding_agent_credential_service_server::{
        CodingAgentCredentialService, CodingAgentCredentialServiceServer,
    },
};
use tokio::{
    io::{Interest, unix::AsyncFd},
    sync::{Mutex as AsyncMutex, Notify},
};
use tokio_util::sync::{CancellationToken, DropGuard};
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use super::{
    Caller,
    store::{AccessStore, StoredCodingAgentCredential},
};
use crate::access::token::{self, BearerToken};

/// Time allowed to inspect a process and commit a change to local storage.
const IO_LIMIT: Duration = Duration::from_secs(5);

/// Issues and verifies credentials for coding agents on the site manager machine.
#[derive(Clone)]
pub(crate) struct CodingAgentCredentials(Arc<Shared>);

impl CodingAgentCredentials {
    /// Restores live launch verifiers under the current manager's exclusive custody of the store.
    pub(crate) async fn open(site_root: PathBuf, custody: Arc<dyn Send + Sync>) -> Result<Self> {
        let shared = real_time::bound(
            IO_LIMIT,
            tokio::task::spawn_blocking(move || {
                let store = AccessStore::open(&site_root)?;
                let boot_id = boot_id().context("read the host boot identity")?;
                let restored = store.coding_agent_credentials()?;
                let mut live = BTreeMap::new();
                for (id, record) in &restored {
                    if let Some(exit) = watch_process(&boot_id, record)? {
                        live.insert(id.clone(), LiveCredential::new(record.clone(), exit));
                    }
                }
                let lifetime = CancellationToken::new();
                let shared = Arc::new(Shared {
                    store,
                    boot_id,
                    live: Mutex::new(live),
                    write_gate: Arc::new(AsyncMutex::new(())),
                    prune: Arc::new(Notify::new()),
                    _cancel_on_drop: lifetime.clone().drop_guard(),
                    lifetime,
                    _custody: custody,
                });
                if shared.live.lock().expect("coding-agent credentials").len() != restored.len() {
                    shared.persist(None)?;
                }
                Ok::<_, anyhow::Error>(shared)
            }),
        )
        .await
        .context("timed out restoring local coding-agent credentials")?
        .context("local coding-agent credential restore task did not complete")??;

        for entry in shared
            .live
            .lock()
            .expect("coding-agent credentials")
            .values()
        {
            shared.watch_exit(entry);
        }
        tokio::spawn(Shared::prune_exits(
            Arc::downgrade(&shared),
            shared.prune.clone(),
            shared.lifetime.clone(),
        ));
        Ok(Self(shared))
    }

    /// Verifies an inference key and returns a signal to end the caller when its process exits.
    /// A caller admitted just before exit receives the same signal as callers already streaming.
    pub(crate) fn admit(&self, presented: &str) -> Option<CancellationToken> {
        let (id, _) = presented.strip_prefix("dotcore_")?.split_once('_')?;
        let live = self.0.live.lock().expect("coding-agent credentials");
        let entry = live.get(id)?;
        if !token::matches(presented, &entry.record.token_sha256) || entry.ended.is_cancelled() {
            return None;
        }
        if !matches!(entry.exit.get_ref().has_exited(), Ok(false)) {
            entry.ended.cancel();
            self.0.prune.notify_one();
            return None;
        }
        Some(entry.ended.child_token())
    }

    pub(crate) fn into_server(self) -> CodingAgentCredentialServiceServer<Self> {
        CodingAgentCredentialServiceServer::new(self).max_decoding_message_size(1024)
    }

    async fn issue(
        &self,
        process: IssueCodingAgentCredentialRequest,
    ) -> Result<SecretValue, Status> {
        let shared = self.0.clone();
        real_time::bound(IO_LIMIT, async move {
            let permit = shared.write_gate.clone().lock_owned().await;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                shared.issue(process)
            })
            .await
            .map_err(|error| {
                internal_error(
                    anyhow::Error::new(error).context("finish issuing coding-agent credential"),
                )
            })?
        })
        .await
        .map_err(|_| {
            Status::deadline_exceeded("Timed out issuing a local coding-agent credential")
        })?
    }
}

#[tonic::async_trait]
impl CodingAgentCredentialService for CodingAgentCredentials {
    async fn issue_coding_agent_credential(
        &self,
        request: Request<IssueCodingAgentCredentialRequest>,
    ) -> Result<Response<IssueCodingAgentCredentialResponse>, Status> {
        if !request
            .extensions()
            .get::<Caller>()
            .is_some_and(Caller::is_local)
        {
            return Err(Status::permission_denied(
                "A local management credential is required",
            ));
        }
        let credential = self.issue(request.into_inner()).await?;
        Ok(Response::new(IssueCodingAgentCredentialResponse {
            credential: credential.expose().to_owned(),
        }))
    }
}

struct Shared {
    store: AccessStore,
    boot_id: String,
    live: Mutex<BTreeMap<String, LiveCredential>>,
    write_gate: Arc<AsyncMutex<()>>,
    prune: Arc<Notify>,
    lifetime: CancellationToken,
    _cancel_on_drop: DropGuard,
    // A cancelled request can leave one blocking write in flight. Another manager must not open
    // the store until that write has finished.
    _custody: Arc<dyn Send + Sync>,
}

impl Shared {
    fn issue(&self, process: IssueCodingAgentCredentialRequest) -> Result<SecretValue, Status> {
        let (id, token) = BearerToken::generate_agent_key().map_err(|error| {
            internal_error(anyhow::anyhow!("draw coding-agent credential: {error}"))
        })?;
        let record = StoredCodingAgentCredential {
            token_sha256: token.sha256_hex(),
            process_id: process.process_id,
            start_token: process.start_token,
            boot_id: process.boot_id,
        };
        let exited =
            || Status::failed_precondition("The local coding-agent process is no longer running");
        let exit = watch_process(&self.boot_id, &record)
            .map_err(internal_error)?
            .ok_or_else(exited)?;
        let entry = LiveCredential::new(record, exit);
        self.persist(Some((&id, &entry.record)))
            .map_err(internal_error)?;
        let running = matches!(entry.exit.get_ref().has_exited(), Ok(false));
        self.watch_exit(&entry);
        let process_id = entry.record.process_id;
        self.live
            .lock()
            .expect("coding-agent credentials")
            .insert(id, entry);
        if !running {
            return Err(exited());
        }
        info!(
            event_kind = "coding_agent_credential_issued",
            process_id, "coding-agent inference credential issued"
        );
        Ok(token.into_secret())
    }

    /// Commits a snapshot without holding the admission lock during filesystem I/O.
    fn persist(&self, added: Option<(&str, &StoredCodingAgentCredential)>) -> Result<()> {
        let mut snapshot = {
            let mut live = self.live.lock().expect("coding-agent credentials");
            live.retain(|_, entry| !entry.ended.is_cancelled());
            live.iter()
                .map(|(id, entry)| (id.clone(), entry.record.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        if let Some((id, record)) = added {
            ensure!(
                snapshot.insert(id.to_owned(), record.clone()).is_none(),
                "coding-agent credential identity repeated"
            );
        }
        self.store.write_coding_agent_credentials(&snapshot)?;
        Ok(())
    }

    fn watch_exit(&self, entry: &LiveCredential) {
        let exit = entry.exit.clone();
        let ended = entry.ended.clone();
        let prune = self.prune.clone();
        let lifetime = self.lifetime.clone();
        let process_id = entry.record.process_id;
        tokio::spawn(async move {
            tokio::select! {
                () = lifetime.cancelled() => return,
                result = wait_for_exit(&exit) => {
                    if let Err(error) = result {
                        warn!(event_kind = "coding_agent_exit_watch_failed", process_id, error = %format_args!("{error:#}"), "coding-agent exit watch stopped");
                    }
                }
            }
            ended.cancel();
            prune.notify_one();
        });
    }

    async fn prune_exits(shared: Weak<Self>, prune: Arc<Notify>, lifetime: CancellationToken) {
        loop {
            tokio::select! {
                () = lifetime.cancelled() => return,
                () = prune.notified() => {}
            }
            let Some(shared) = shared.upgrade() else {
                return;
            };
            let result = real_time::bound(IO_LIMIT, async {
                let permit = shared.write_gate.clone().lock_owned().await;
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    shared.persist(None)
                })
                .await
                .context("finish pruning coding-agent credentials")?
            })
            .await
            .context("timed out pruning coding-agent credentials")
            .and_then(|result| result);
            match result {
                Ok(()) => {}
                Err(error) => {
                    warn!(event_kind = "coding_agent_credentials_prune_failed", error = %format_args!("{error:#}"), "could not prune ended coding-agent credentials")
                }
            }
        }
    }
}

struct LiveCredential {
    record: StoredCodingAgentCredential,
    exit: Arc<AsyncFd<ExitWatch>>,
    ended: CancellationToken,
    _cancel_on_drop: DropGuard,
}

impl LiveCredential {
    fn new(record: StoredCodingAgentCredential, exit: AsyncFd<ExitWatch>) -> Self {
        let ended = CancellationToken::new();
        Self {
            record,
            exit: Arc::new(exit),
            _cancel_on_drop: ended.clone().drop_guard(),
            ended,
        }
    }
}

fn watch_process(
    boot: &str,
    record: &StoredCodingAgentCredential,
) -> Result<Option<AsyncFd<ExitWatch>>> {
    if record.boot_id != boot || record.process_id == 0 || record.process_id > i32::MAX as u32 {
        return Ok(None);
    }
    // A successful identity read cannot race a later PID reuse: the registered descriptor watches
    // the process instance, not whichever process next receives this number.
    let watch = match ExitWatch::register(record.process_id) {
        Ok(Some(watch)) => watch,
        Ok(None) => return Ok(None),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.context("watch the local coding-agent process")),
    };
    if start_token(record.process_id).context("verify the local coding-agent process identity")?
        != Some(record.start_token)
        || watch
            .has_exited()
            .context("check whether the coding agent exited")?
    {
        return Ok(None);
    }
    // The macOS exit descriptor is read-pollable only.
    // SAFETY: the watch owns an open descriptor and never changes or closes it while registered.
    unsafe { AsyncFd::register_with_interest(watch, Interest::READABLE) }
        .map(Some)
        .context("track coding-agent process exit")
}

async fn wait_for_exit(exit: &AsyncFd<ExitWatch>) -> Result<()> {
    loop {
        let mut ready = exit
            .readable()
            .await
            .context("wait for coding-agent exit readiness")?;
        if exit
            .get_ref()
            .has_exited()
            .context("check coding-agent exit readiness")?
        {
            return Ok(());
        }
        ready.clear_ready();
    }
}

fn internal_error(error: anyhow::Error) -> Status {
    warn!(event_kind = "coding_agent_credential_issue_failed", error = %format_args!("{error:#}"), "could not issue a coding-agent inference credential");
    Status::internal("Could not issue a local coding-agent credential")
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, process::Stdio};

    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        process::Command,
    };

    use super::*;

    #[tokio::test]
    async fn a_launch_keeps_its_key_across_exec_and_restart_but_not_its_own_exit() {
        let root = tempfile::tempdir().expect("site root");
        let mut process = Command::new("/bin/sh")
            .args([
                "-c",
                r#"read start; exec /bin/sh -c 'echo execed; read exit'"#,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn agent launcher");
        let pid = process.id().expect("launcher PID");
        let identity = process_identity(pid);
        let mut input = process.stdin.take().expect("agent input");

        let manager = CodingAgentCredentials::open(root.path().into(), Arc::new(()))
            .await
            .expect("open access");
        let token = manager
            .issue(identity.clone())
            .await
            .expect("issue launch key");
        let separately_issued = manager
            .issue(identity.clone())
            .await
            .expect("issue a distinct key");
        assert_ne!(token, separately_issued);
        assert!(manager.admit("dotcore_agent-unknown_fake").is_none());

        let file = root.path().join("access/coding-agent-credentials.json");
        assert_eq!(
            fs::metadata(&file)
                .expect("credential file")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let stored = fs::read_to_string(&file).expect("verifier file");
        assert!(!stored.contains(token.expose()));
        assert!(!stored.contains(separately_issued.expose()));
        let records = manager
            .0
            .store
            .coding_agent_credentials()
            .expect("read verifiers");
        assert_eq!(records.len(), 2);
        for record in records.values() {
            assert_eq!(record.process_id, identity.process_id);
            assert_eq!(record.start_token, identity.start_token);
            assert_eq!(record.boot_id, identity.boot_id);
            assert_eq!(record.token_sha256.len(), 64);
        }
        assert!(!root.path().join("site.yaml").exists());

        input.write_all(b"start\n").await.expect("signal exec");
        let mut lines = BufReader::new(process.stdout.take().expect("agent stdout")).lines();
        let ack = real_time::bound(IO_LIMIT, lines.next_line())
            .await
            .expect("exec acknowledgement deadline")
            .expect("read agent output");
        assert_eq!(ack.as_deref(), Some("execed"));
        assert_eq!(
            start_token(pid).expect("execed process"),
            Some(identity.start_token)
        );
        assert!(manager.admit(token.expose()).is_some());

        drop(manager);
        let restored = CodingAgentCredentials::open(root.path().into(), Arc::new(()))
            .await
            .expect("reopen access");
        let caller = restored.admit(token.expose()).expect("credential restored");
        let another = restored
            .admit(separately_issued.expose())
            .expect("other credential restored");
        assert!(!caller.is_cancelled());
        input.write_all(b"exit\n").await.expect("signal agent exit");
        assert!(
            real_time::bound(IO_LIMIT, process.wait())
                .await
                .expect("agent exit deadline")
                .expect("wait for agent")
                .success()
        );

        real_time::bound(IO_LIMIT, caller.cancelled())
            .await
            .expect("first caller cancelled on exit");
        real_time::bound(IO_LIMIT, another.cancelled())
            .await
            .expect("second caller cancelled on exit");
        assert!(restored.admit(token.expose()).is_none());
        wait_for_prune(&restored).await;
    }

    #[tokio::test]
    async fn agent_exit_cancels_callers_while_its_descendant_is_still_alive() {
        let root = tempfile::tempdir().expect("site root");
        let manager = CodingAgentCredentials::open(root.path().into(), Arc::new(()))
            .await
            .expect("open access");
        let mut agent = Command::new("/bin/sh")
            .args([
                "-c",
                r#"exec 3<&0; read start; (read stop <&3) & echo "$!""#,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn agent");
        let token = manager
            .issue(process_identity(agent.id().expect("agent PID")))
            .await
            .expect("issue key");
        let caller = manager.admit(token.expose()).expect("caller admitted");

        let mut input = agent.stdin.take().expect("keep descendant input open");
        input.write_all(b"start\n").await.expect("start descendant");
        let mut lines = BufReader::new(agent.stdout.take().expect("agent stdout")).lines();
        let descendant = real_time::bound(IO_LIMIT, lines.next_line())
            .await
            .expect("descendant PID deadline")
            .expect("read the agent's output")
            .expect("descendant PID")
            .parse()
            .expect("numeric PID");
        assert!(
            real_time::bound(IO_LIMIT, agent.wait())
                .await
                .expect("agent exit deadline")
                .expect("wait for originating process")
                .success()
        );

        real_time::bound(IO_LIMIT, caller.cancelled())
            .await
            .expect("caller cancelled");
        assert!(
            start_token(descendant)
                .expect("read descendant identity")
                .is_some()
        );
        assert!(manager.admit(token.expose()).is_none());
        input
            .write_all(b"stop\n")
            .await
            .expect("release descendant");
        wait_for_prune(&manager).await;
    }

    #[tokio::test]
    async fn stale_process_identity_cannot_issue_or_restore_a_key() {
        let root = tempfile::tempdir().expect("site root");
        let live = process_identity(std::process::id());
        let wrong_boot = IssueCodingAgentCredentialRequest {
            boot_id: "previous-boot".into(),
            ..live.clone()
        };
        let reused_pid = IssueCodingAgentCredentialRequest {
            start_token: live.start_token.wrapping_add(1),
            ..live
        };
        let store = AccessStore::open(root.path()).expect("create access store");
        let mut stale = BTreeMap::new();
        for process in [&wrong_boot, &reused_pid] {
            let (id, key) = BearerToken::generate_agent_key().expect("generate synthetic key");
            let record = StoredCodingAgentCredential {
                token_sha256: key.sha256_hex(),
                process_id: process.process_id,
                start_token: process.start_token,
                boot_id: process.boot_id.clone(),
            };
            stale.insert(id, record);
        }
        store
            .write_coding_agent_credentials(&stale)
            .expect("seed stale records");

        let manager = CodingAgentCredentials::open(root.path().into(), Arc::new(()))
            .await
            .expect("restore");
        assert_eq!(
            store.coding_agent_credentials().expect("pruned records"),
            BTreeMap::new()
        );
        for process in [wrong_boot, reused_pid] {
            let refused = manager.issue(process).await.expect_err("stale process");
            assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        }
        assert_eq!(
            store.coding_agent_credentials().expect("no issue"),
            BTreeMap::new()
        );
    }

    fn process_identity(process_id: u32) -> IssueCodingAgentCredentialRequest {
        IssueCodingAgentCredentialRequest {
            process_id,
            start_token: start_token(process_id)
                .expect("read process identity")
                .expect("live process"),
            boot_id: boot_id().expect("boot identity"),
        }
    }

    async fn wait_for_prune(manager: &CodingAgentCredentials) {
        real_time::bound(IO_LIMIT, async {
            while !manager
                .0
                .store
                .coding_agent_credentials()
                .expect("read verifiers")
                .is_empty()
            {
                real_time::pause(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("ended verifiers pruned");
    }
}
