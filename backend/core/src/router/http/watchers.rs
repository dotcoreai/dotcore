//! Inference request timeout and client-disconnect watchers.

use dotcore_domain::real_time;
use futures_util::future::{FutureExt, Shared};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::watch,
};
use tracing::{Instrument, Span};

use super::{
    errors::{ConnectionError, OpenAiWriteError},
    policy::CredentialEnded,
};
use crate::router::cancellation::{RequestCancellation, RequestCancellationReason};

pub(super) async fn wait_for_request_cancellation(
    cancellation: &mut watch::Receiver<Option<RequestCancellationReason>>,
) -> RequestCancellationReason {
    loop {
        if let Some(reason) = *cancellation.borrow() {
            return reason;
        }
        let _ = cancellation.changed().await;
    }
}

pub(super) struct RequestWatchers {
    sender: watch::Sender<Option<RequestCancellationReason>>,
    credential: Option<Shared<CredentialEnded>>,
    client: Option<tokio::task::JoinHandle<()>>,
    timeout: Option<tokio::task::JoinHandle<()>>,

    /// How long each phase of the request may take before it times out.
    phase_timeout: std::time::Duration,
}

impl RequestWatchers {
    pub(super) fn new() -> Self {
        let (sender, _) = watch::channel(None);
        Self {
            sender,
            credential: None,
            client: None,
            timeout: None,
            phase_timeout: std::time::Duration::ZERO,
        }
    }

    pub(super) fn start_client<R: AsyncRead + Unpin + Send + 'static>(&mut self, reader: R) {
        let sender = self.sender.clone();
        self.client = Some(tokio::spawn(
            async move {
                let mut reader = reader;
                let mut byte = [0_u8; 1];
                let _ = reader.read(&mut byte).await;
                signal(&sender, RequestCancellationReason::ClientDisconnected);
            }
            .instrument(Span::current()),
        ));
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<Option<RequestCancellationReason>> {
        self.sender.subscribe()
    }

    /// Makes credential expiry and revocation another source of request cancellation.
    pub(super) fn watch_credential(
        &mut self,
        ended: Option<CredentialEnded>,
    ) -> Option<Shared<CredentialEnded>> {
        self.credential = ended.map(|ended| {
            let sender = self.sender.clone();
            async move {
                ended.await;
                sender.send_replace(Some(RequestCancellationReason::CredentialEnded));
            }
            .boxed()
            .shared()
        });
        self.credential.clone()
    }

    pub(super) fn with_credential(&self, cancellation: RequestCancellation) -> RequestCancellation {
        cancellation.with_credential(self.credential.clone())
    }

    /// Times the request out once `phase_timeout` passes from now, and again from each restart.
    pub(super) fn start_timeout(&mut self, phase_timeout: std::time::Duration) {
        self.phase_timeout = phase_timeout;
        self.spawn_timeout(tokio::time::Instant::now() + phase_timeout);
    }

    /// Restarts the request's timeout from now; a timeout that already fired stays fired.
    pub(super) fn restart_timeout(&mut self) {
        if let Some(timeout) = self.timeout.take() {
            timeout.abort();
        }
        self.spawn_timeout(tokio::time::Instant::now() + self.phase_timeout);
    }

    fn spawn_timeout(&mut self, deadline: tokio::time::Instant) {
        let sender = self.sender.clone();
        self.timeout = Some(tokio::spawn(
            async move {
                real_time::deadline(deadline).await;
                signal(&sender, RequestCancellationReason::RequestTimedOut);
            }
            .instrument(Span::current()),
        ));
    }

    pub(super) fn signal_write_failure(&self) {
        signal(&self.sender, RequestCancellationReason::ClientDisconnected);
    }

    pub(super) fn finish_write(
        &self,
        result: Result<(), OpenAiWriteError>,
    ) -> Result<(), ConnectionError> {
        if result.is_err() {
            self.signal_write_failure();
        }
        result.map_err(ConnectionError::Write)
    }
}

impl Drop for RequestWatchers {
    fn drop(&mut self) {
        if let Some(client) = &self.client {
            client.abort();
        }
        if let Some(timeout) = &self.timeout {
            timeout.abort();
        }
    }
}

fn signal(
    sender: &watch::Sender<Option<RequestCancellationReason>>,
    reason: RequestCancellationReason,
) {
    sender.send_if_modified(|current| {
        if current.is_some() {
            false
        } else {
            *current = Some(reason);
            true
        }
    });
}
