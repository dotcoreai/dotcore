//! Keeps the site's upstream model deployments probed, recorded, and routable from the manager.
//!
//! Upstream deployments run at a privately configured endpoint rather than on any node, so no node
//! realizer ever sees them. This manager-side reconciler probes each declared endpoint on its
//! health schedule, records the resulting lifecycle in the model owner's current state, publishes
//! or withdraws its router target, finalizes upstream teardowns, and prunes owner current records
//! whose deployment is no longer declared. Local runtime failures never reach it, so they cannot
//! revoke an admitted upstream route.

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Weak},
    time::Duration,
};

use dotcore_domain::{
    clock::Clock,
    deployment::ModelDeploymentId,
    diagnostic::diagnostic_chain,
    timing::{ModelTiming, ReconcileCadence, ReconcileOutcome, ReconcileSchedule},
};
use dotcore_proto::dotcore::model::v1::{
    CurrentModelDeployment, ModelDeploymentDeclaration, ModelDeploymentDesiredState,
    ModelDeploymentStatus, ModelWorkloadProcess, SharedModelState, SharingSiteConnection,
    SharingSiteObservation,
};
use dotcore_site::repository::SiteRepositoryError;
use futures_util::StreamExt;
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, error, field, info};

use crate::model::deployment_state::{
    current_error, deployment_status_state, desired_error, is_absent, loading_state,
    reconciled_generation,
};
use crate::model::lifecycle::{ModelLifecycleError, is_upstream_deployment};
use crate::model::owner::upstream_serving_targets::upstream_serving_targets;
use crate::model::repository::ModelDeclarationRepository;
use crate::model::{
    current_state::{CurrentStateError, CurrentStateRepository},
    upstream_reach::UpstreamReach,
    upstream_verification::{
        HealthDependencies, HealthJitter, HealthSchedule, ProbeClassification, VerificationHttp,
        VerificationObservation, VerificationRequest, VerificationTarget,
        VerificationTransportError, sharing_site_message, unreachable_sharing_site,
    },
};
use crate::serving_state::{ServingTarget, ServingTargetsPublisher};
use crate::upstream_endpoint::{TunnelReachError, UpstreamEndpoint};

/// Manager-side reconciler for upstream model deployments.
///
/// It reads the owner's authoritative declarations, writes the owner's current state, and shares
/// the owner's lifecycle operation fence, so a declaration mutation and a stale probe result or
/// publication can never interleave.
pub(super) struct UpstreamReconciler {
    desired: Arc<dyn ModelDeclarationRepository>,
    state: Arc<dyn CurrentStateRepository>,
    operation: Arc<AsyncMutex<()>>,
    serving_targets_publisher: ServingTargetsPublisher,
    verification_http: Arc<dyn VerificationHttp>,
    reach: UpstreamReach,
    health_jitter: Arc<dyn HealthJitter>,
    timing: ModelTiming,
    clock: Arc<dyn Clock>,
    health_shutdown: CancellationToken,
    upstream_health: AsyncMutex<BTreeMap<String, UpstreamHealthEntry>>,
    wakeup: Arc<Notify>,
    refresh_wakeup: Arc<Notify>,
}

impl UpstreamReconciler {
    /// Creates the reconciler and records a Loading state for every declared upstream deployment
    /// that has no current record yet, so the owner can project it before the first probe.
    pub(super) fn new(
        desired: Arc<dyn ModelDeclarationRepository>,
        state: Arc<dyn CurrentStateRepository>,
        operation: Arc<AsyncMutex<()>>,
        serving_targets_publisher: ServingTargetsPublisher,
        health: HealthDependencies,
        timing: ModelTiming,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ModelLifecycleError> {
        let wakeup = desired.register_change_listener();
        let reconciler = Self {
            desired,
            state,
            operation,
            serving_targets_publisher,
            verification_http: health.verification_http,
            reach: health.reach,
            health_jitter: health.jitter,
            timing,
            clock,
            health_shutdown: CancellationToken::new(),
            upstream_health: AsyncMutex::new(BTreeMap::new()),
            wakeup,
            refresh_wakeup: Arc::new(Notify::new()),
        };
        reconciler.initialize_missing_current_records()?;
        Ok(reconciler)
    }

    /// Runs one complete pass: probes due endpoints, publishes ready targets, finalizes upstream
    /// teardowns, and prunes owner current records of undeclared deployments.
    pub(super) async fn reconcile(&self) -> Result<(), ModelLifecycleError> {
        let span = tracing::debug_span!(
            "model_upstream_reconcile",
            operation = "model_upstream_reconcile",
            outcome = field::Empty,
            error_kind = field::Empty,
        );
        let result = self.reconcile_operation().instrument(span.clone()).await;
        match &result {
            Ok(()) => {
                span.record("outcome", "success");
            }
            Err(error) => {
                span.record("outcome", "failed");
                span.record("error_kind", "upstream_reconciliation");
                error!(
                    parent: &span,
                    error_kind = "upstream_reconciliation",
                    error = %diagnostic_chain(error),
                    "upstream model reconciliation failed"
                );
            }
        }
        result
    }

    /// Wakes the reconciliation loop after an owner mutation.
    pub(super) fn wake(&self) {
        self.wakeup.notify_one();
    }

    /// Returns the current generation eligible for a refresh, without starting one.
    pub(super) async fn refresh_candidate(&self, deployment_id: &str) -> Option<u64> {
        let health = self.upstream_health.lock().await;
        let entry = health.get(deployment_id)?;
        let now = self.clock.now();
        (entry.accepts_refresh(now) && self.current_refresh_entry(entry))
            .then_some(entry.declaration.lifecycle_generation)
    }

    /// Joins or requests the current generation's check. The waiter can leave independently of
    /// the check, which belongs to the reconciler.
    pub(super) async fn request_refresh(
        &self,
        deployment_id: &str,
        generation: u64,
    ) -> Option<FriendRefresh> {
        let mut health = self.upstream_health.lock().await;
        let entry = health.get_mut(deployment_id)?;
        let now = self.clock.now();
        if entry.declaration.lifecycle_generation != generation
            || !entry.accepts_refresh(now)
            || !self.current_refresh_entry(entry)
        {
            return None;
        }
        let pending = entry.refresh.get_or_insert_with(|| {
            let (finished, _) = watch::channel(());
            self.refresh_wakeup.notify_one();
            PendingRefresh {
                deadline: now + self.timing.friend_refresh_timeout,
                finished,
                confirming: false,
            }
        });
        let mut finished = pending.finished.subscribe();
        let deadline = pending.deadline;
        let clock = Arc::clone(&self.clock);
        Some(Box::pin(async move {
            tokio::select! {
                _ = finished.changed() => {}
                () = clock.sleep_until(deadline) => {}
            }
        }))
    }

    /// Cancels an in-flight probe so its result is never recorded for a replaced or withdrawn
    /// declaration.
    pub(super) async fn cancel_health(&self, deployment_id: &str) {
        if let Some(entry) = self.upstream_health.lock().await.get_mut(deployment_id) {
            entry.cancellation.cancel();
            entry.refresh = None;
        }
    }

    /// Sends one owner preflight request through the same verification client as health probes;
    /// dropping the reconciler cancels it.
    pub(super) async fn verify(
        &self,
        request: VerificationRequest,
    ) -> Result<VerificationObservation, VerificationTransportError> {
        self.verification_http
            .verify(request, self.health_shutdown.child_token())
            .await
    }

    /// Reaches `endpoint` by the same path as health probes, waiting up to
    /// `connect_within` for a tunnel still connecting.
    pub(super) async fn reach(
        &self,
        endpoint: &UpstreamEndpoint,
        connect_within: Duration,
    ) -> Result<url::Url, TunnelReachError> {
        self.reach.reach(endpoint, connect_within).await
    }

    /// Publishes ready upstream targets and withdraws the rest, each only while its declaration is
    /// still current under the owner's operation fence.
    pub(super) async fn publish_upstream_serving_targets(
        &self,
        ready: Vec<(ModelDeploymentDeclaration, Option<Vec<ServingTarget>>)>,
    ) -> Result<(), ModelLifecycleError> {
        for (deployment, target) in ready {
            let deployment_id = ModelDeploymentId(deployment.model_deployment_id.clone());
            let _operation = self.operation.lock().await;
            let current = self.declared(&deployment.model_deployment_id)?;
            // Desired mutations and publication share this fence so a stale reconciliation snapshot
            // cannot restore a route after its generation was withdrawn.
            match (
                current.as_ref() == Some(&deployment) && !is_absent(&deployment),
                target,
            ) {
                (true, Some(target)) => self
                    .serving_targets_publisher
                    .upsert_deployment(&deployment_id, target),
                _ => self
                    .serving_targets_publisher
                    .withdraw_deployment(&deployment_id),
            }
        }
        Ok(())
    }

    async fn reconcile_operation(&self) -> Result<(), ModelLifecycleError> {
        let upstreams = self
            .desired
            .model_deployments()
            .map_err(desired_error)?
            .into_iter()
            .filter(is_upstream_deployment)
            .collect::<Vec<_>>();
        self.reconcile_upstreams(&upstreams).await?;
        self.sync_upstream_serving_targets(&upstreams).await?;
        self.finalize_teardowns(&upstreams).await?;
        self.remove_stale_current_state().await
    }

    fn initialize_missing_current_records(&self) -> Result<(), ModelLifecycleError> {
        let snapshot = self.state.snapshot().map_err(current_error)?;
        let missing = self
            .desired
            .model_deployments()
            .map_err(desired_error)?
            .into_iter()
            .filter(|deployment| is_upstream_deployment(deployment) && !is_absent(deployment))
            .filter(|deployment| {
                !snapshot
                    .model_deployments
                    .iter()
                    .any(|record| record.model_deployment_id == deployment.model_deployment_id)
            })
            .map(|deployment| CurrentModelDeployment {
                model_deployment_id: deployment.model_deployment_id.clone(),
                reconciled_lifecycle_generation: Some(deployment.lifecycle_generation),
                record_revision: 0,
                recovery_barrier: None,
                state: Some(loading_state()),
                workload_process: ModelWorkloadProcess::Unspecified as i32,
            })
            .collect::<Vec<_>>();
        if missing.is_empty() {
            return Ok(());
        }
        self.state
            .prepare(missing, snapshot.storage_revision)
            .map(|_| ())
            .map_err(ModelLifecycleError::from_current_state)
    }

    async fn next_upstream_probe_delay(&self) -> Option<Duration> {
        let now = self.clock.now();
        self.upstream_health
            .lock()
            .await
            .values()
            .filter(|entry| !entry.revoked)
            .map(|entry| {
                entry
                    .schedule
                    .next_probe_at()
                    .saturating_duration_since(now)
            })
            .min()
    }

    async fn reconcile_upstreams(
        &self,
        upstreams: &[ModelDeploymentDeclaration],
    ) -> Result<(), ModelLifecycleError> {
        let (due, unrecorded_revocations) = self.refresh_health_entries(upstreams).await?;

        // A revocation whose record failed is written again without asking the sharing site.
        for (deployment, revocation) in unrecorded_revocations {
            let _operation = self.operation.lock().await;
            if self.declared(&deployment.model_deployment_id)?.as_ref() == Some(&deployment) {
                self.record_revocation(&deployment, revocation).await?;
            }
        }

        let mut probes = due
            .into_iter()
            .map(|work| self.run_probe(work))
            .collect::<futures_util::stream::FuturesUnordered<_>>();
        let mut error = None;
        while !probes.is_empty() {
            tokio::select! {
                biased;
                Some((work, result, completed_at)) = probes.next() => {
                    let confirmed_candidate = result.as_ref().is_some_and(|result| {
                        result.classification == ProbeClassification::Success
                    });
                    let applied = self.apply_probe(&work, result, completed_at).await;
                    // Publish before waking waiters. Even a failed record must not delay withdrawal.
                    let published = self.sync_upstream_serving_targets(upstreams).await;
                    let may_confirm = confirmed_candidate && applied.is_ok() && published.is_ok();
                    if let Err(failure) = applied.and(published) {
                        error.get_or_insert(failure);
                    }
                    if let Some(confirmation) = self.complete_probe(work, may_confirm).await {
                        probes.push(self.run_probe(confirmation));
                    }
                }
                () = self.refresh_wakeup.notified() => {
                    for work in self.requested_probes().await {
                        probes.push(self.run_probe(work));
                    }
                }
            }
        }
        error.map_or(Ok(()), Err)
    }

    /// Starts requested checks while an unrelated probe is still waiting, on the same worker.
    async fn requested_probes(&self) -> Vec<DueProbe> {
        let mut health = self.upstream_health.lock().await;
        let now = self.clock.now();
        health
            .values_mut()
            .filter(|entry| entry.refresh.is_some() && self.current_refresh_entry(entry))
            .filter_map(|entry| entry.begin_probe(self.desired.as_ref(), now, false))
            .collect()
    }

    async fn run_probe(&self, work: DueProbe) -> (DueProbe, Option<ProbeResult>, Instant) {
        let verify = probe(
            self.verification_http.as_ref(),
            &self.reach,
            &work.target,
            work.early.is_some_and(|early| early.reconnect),
            work.cancellation.clone(),
        );
        let result = tokio::select! {
            biased;
            () = work.cancellation.cancelled() => None,
            () = wait_for_deadline(self.clock.as_ref(), work.early.map(|early| early.deadline)) => None,
            result = verify => Some(result),
        };
        (work, result, self.clock.now())
    }

    /// Releases the probe slot and the refresh waiters, unless the same refresh needs a
    /// confirming success while it still has time.
    async fn complete_probe(&self, work: DueProbe, may_confirm: bool) -> Option<DueProbe> {
        let mut health = self.upstream_health.lock().await;
        let entry = health.get_mut(&work.deployment.model_deployment_id)?;
        if !entry.in_flight.ptr_eq(&Arc::downgrade(&work.lease)) {
            return None;
        }
        drop(work.lease);
        let pending = entry.refresh.as_mut()?;
        let now = self.clock.now();
        if may_confirm
            && !pending.confirming
            && now < pending.deadline
            && entry.refresh_cause == Some(RefreshCause::Confirm)
            && self.current_refresh_entry(entry)
        {
            entry.refresh.as_mut()?.confirming = true;
            return entry.begin_probe(self.desired.as_ref(), now, false);
        }
        entry.finish_refresh(now);
        None
    }

    /// Brings the health entries in line with the present `upstreams` and records the ones whose
    /// success went stale. Returns the probes due now, and the revocations whose record failed
    /// and is still to be written.
    async fn refresh_health_entries(
        &self,
        upstreams: &[ModelDeploymentDeclaration],
    ) -> Result<(Vec<DueProbe>, Vec<UnrecordedRevocation>), ModelLifecycleError> {
        let now = self.clock.now();
        let present = upstreams
            .iter()
            .filter(|deployment| !is_absent(deployment))
            .collect::<Vec<_>>();
        let stored = self
            .state
            .snapshot()
            .map_err(current_error)?
            .model_deployments;
        let mut due = Vec::new();
        let mut unrecorded_revocations = Vec::new();
        let mut health = self.upstream_health.lock().await;
        health.retain(|deployment_id, entry| {
            let retained = present
                .iter()
                .any(|deployment| deployment.model_deployment_id == *deployment_id);
            if !retained {
                entry.cancellation.cancel();
            }
            retained
        });
        for deployment in present {
            let entry = health
                .entry(deployment.model_deployment_id.clone())
                .or_insert_with(|| {
                    // A restart keeps a revocation its generation recorded; changing the
                    // configuration records a fresh state, so it never carries one.
                    let revoked = stored_revocation(&stored, deployment);
                    self.health_entry(deployment, now, revoked)
                });
            // A display name changes neither the probe target nor its health history.
            if entry.declaration.model_deployment_name != deployment.model_deployment_name {
                entry
                    .declaration
                    .model_deployment_name
                    .clone_from(&deployment.model_deployment_name);
            }
            if entry.declaration != *deployment {
                entry.cancellation.cancel();
                // A revocation belongs to the endpoint and credential, so a change elsewhere,
                // such as a rename, keeps it.
                let revoked = entry.revoked
                    && entry.declaration.upstream_desired_configuration
                        == deployment.upstream_desired_configuration;
                let unrecorded_revocation = entry.unrecorded_revocation.filter(|_| revoked);
                *entry = self.health_entry(deployment, now, revoked);
                entry.unrecorded_revocation = unrecorded_revocation;
            }
            if entry.schedule.withdraw_if_stale(now) {
                self.record_upstream_lifecycle(
                    deployment,
                    ModelDeploymentStatus::Unavailable,
                    None,
                )?;
            }
            if let Some(revocation) = entry.unrecorded_revocation {
                unrecorded_revocations.push((deployment.clone(), revocation));
            }
            if !entry.can_probe(now, true) {
                continue;
            }
            if let Some(work) = entry.begin_probe(self.desired.as_ref(), now, true) {
                due.push(work);
            } else if self
                .desired
                .upstream_input(deployment)
                .ok()
                .and_then(|input| VerificationTarget::of_configuration(&input).ok())
                .is_none()
            {
                self.record_upstream_lifecycle(
                    deployment,
                    ModelDeploymentStatus::Unavailable,
                    None,
                )?;
            }
        }
        Ok((due, unrecorded_revocations))
    }

    /// Applies one probe of `deployment` that completed at `completed_at`: paces its next probe,
    /// keeps what its sharing site showed, and records its lifecycle, unless the declaration
    /// changed or the probe was cancelled meanwhile.
    async fn apply_probe(
        &self,
        work: &DueProbe,
        probe: Option<ProbeResult>,
        completed_at: Instant,
    ) -> Result<(), ModelLifecycleError> {
        let deployment = &work.deployment;
        let _operation = self.operation.lock().await;
        if !self
            .current_upstream_probe(deployment, &work.cancellation)
            .map_err(desired_error)?
        {
            return Ok(());
        }
        let Some(ProbeResult {
            classification,
            minimum_retry,
            sharing_site,
            evidence,
        }) = probe
        else {
            // A due periodic check consumed this slot too; don't spin on an expired early wait.
            if work.scheduled
                && let Some(entry) = self
                    .upstream_health
                    .lock()
                    .await
                    .get_mut(&deployment.model_deployment_id)
                && entry.declaration == *deployment
            {
                entry.schedule.record(
                    completed_at,
                    ProbeClassification::TransientFailure,
                    None,
                    self.health_jitter.fraction(&deployment.model_deployment_id),
                );
            }
            return Ok(());
        };
        let revocation = sharing_site.filter(is_revoked);
        let version_mismatch = sharing_site.as_ref().is_some_and(|observation| {
            observation.connection() == SharingSiteConnection::VersionMismatch
        });
        let ready = {
            let mut health = self.upstream_health.lock().await;
            let Some(entry) = health.get_mut(&deployment.model_deployment_id) else {
                return Ok(());
            };
            if entry.declaration != *deployment || entry.cancellation.is_cancelled() {
                return Ok(());
            }
            let jitter = self.health_jitter.fraction(&deployment.model_deployment_id);
            // A version mismatch lasts until one of the sites updates Dotcore, so it is checked
            // again at the healthy pace rather than retried.
            if version_mismatch {
                entry.schedule.record_lasting_failure(completed_at, jitter);
            } else if work.scheduled || evidence == ProbeEvidence::Overloaded {
                entry
                    .schedule
                    .record(completed_at, classification, minimum_retry, jitter);
            } else {
                entry
                    .schedule
                    .record_early(completed_at, classification, jitter);
            }
            let needs_confirmation = classification == ProbeClassification::Success
                && !entry.schedule.ready()
                && entry.refresh_cause.is_some()
                && sharing_site
                    .is_some_and(|site| site.shared_model_state() != SharedModelState::Unavailable);
            entry.refresh_cause = match evidence {
                ProbeEvidence::TransportFailure => Some(RefreshCause::Transport),
                _ if needs_confirmation => Some(RefreshCause::Confirm),
                _ => None,
            };
            if let Some(observation) = sharing_site
                .as_ref()
                .filter(|observation| observation.connection() == SharingSiteConnection::Connected)
            {
                entry.sharing_site = Some(*observation);
            }
            if revocation.is_some() {
                entry.revoked = true;
                entry.unrecorded_revocation = revocation;
            }
            entry.ready()
        };
        debug!(
            event_kind = "model_upstream_probe",
            deployment_id = %deployment.model_deployment_id,
            classification = ?classification,
            retry_scheduled = minimum_retry.is_some(),
            sharing_site_connection = sharing_site
                .as_ref()
                .map(|observation| observation.connection().as_str_name()),
            "upstream model health probe completed",
        );
        if let Some(revocation) = revocation {
            return self.record_revocation(deployment, revocation).await;
        }
        let next_lifecycle = if ready {
            ModelDeploymentStatus::Ready
        } else {
            ModelDeploymentStatus::Unavailable
        };
        self.record_upstream_lifecycle(deployment, next_lifecycle, sharing_site)
    }

    /// Records `deployment`'s `revocation`, then stops retrying it. Callers hold the operation
    /// fence and have checked the declaration is current.
    async fn record_revocation(
        &self,
        deployment: &ModelDeploymentDeclaration,
        revocation: SharingSiteObservation,
    ) -> Result<(), ModelLifecycleError> {
        self.record_upstream_lifecycle(
            deployment,
            ModelDeploymentStatus::Unavailable,
            Some(revocation),
        )?;
        if let Some(entry) = self
            .upstream_health
            .lock()
            .await
            .get_mut(&deployment.model_deployment_id)
            .filter(|entry| entry.declaration == *deployment)
        {
            entry.unrecorded_revocation = None;
        }
        Ok(())
    }

    /// A fresh health entry for `deployment`, due for a probe at `now` unless `revoked`.
    fn health_entry(
        &self,
        deployment: &ModelDeploymentDeclaration,
        now: Instant,
        revoked: bool,
    ) -> UpstreamHealthEntry {
        let friend = deployment
            .upstream_desired_configuration
            .as_ref()
            .and_then(|c| c.endpoint.as_ref())
            .is_some_and(|e| e.shared);
        UpstreamHealthEntry {
            declaration: deployment.clone(),
            schedule: HealthSchedule::new(now, self.timing, friend),
            cancellation: self.health_shutdown.child_token(),
            sharing_site: None,
            revoked,
            unrecorded_revocation: None,
            in_flight: Weak::new(),
            refresh: None,
            refresh_cause: None,
        }
    }

    async fn sync_upstream_serving_targets(
        &self,
        upstreams: &[ModelDeploymentDeclaration],
    ) -> Result<(), ModelLifecycleError> {
        let ready = {
            let health = self.upstream_health.lock().await;
            upstreams
                .iter()
                .map(|deployment| {
                    let target = (!is_absent(deployment))
                        .then(|| health.get(&deployment.model_deployment_id))
                        .flatten()
                        .filter(|entry| entry.declaration == *deployment && entry.ready())
                        .map(|entry| {
                            upstream_serving_targets(
                                deployment,
                                &self
                                    .desired
                                    .upstream_input(deployment)
                                    .map_err(desired_error)?,
                                entry.sharing_site.as_ref(),
                            )
                        })
                        .transpose()?;
                    Ok((deployment.clone(), target))
                })
                .collect::<Result<Vec<_>, ModelLifecycleError>>()?
        };
        self.publish_upstream_serving_targets(ready).await
    }

    /// Removes the current record of each upstream deployment in teardown, then finalizes its
    /// teardown with the owner. Upstream deployments hold no workload, so teardown completes as
    /// soon as the record is gone.
    async fn finalize_teardowns(
        &self,
        upstreams: &[ModelDeploymentDeclaration],
    ) -> Result<(), ModelLifecycleError> {
        let absent = upstreams
            .iter()
            .filter(|deployment| is_absent(deployment))
            .collect::<Vec<_>>();
        if absent.is_empty() {
            return Ok(());
        }
        let _operation = self.operation.lock().await;
        for deployment in absent {
            if self.declared(&deployment.model_deployment_id)?.as_ref() != Some(deployment) {
                continue;
            }
            let record = self
                .state
                .snapshot()
                .map_err(current_error)?
                .model_deployments
                .into_iter()
                .find(|record| record.model_deployment_id == deployment.model_deployment_id);
            if let Some(record) = record {
                match self
                    .state
                    .remove(&record.model_deployment_id, record.record_revision)
                {
                    Ok(_) | Err(CurrentStateError::NotFound) => {}
                    // A concurrent record write wins; the next pass retries the teardown.
                    Err(CurrentStateError::RevisionConflict) => continue,
                    Err(error) => return Err(current_error(error)),
                }
            }
            self.serving_targets_publisher
                .withdraw_deployment(&ModelDeploymentId(deployment.model_deployment_id.clone()));
            self.desired
                .finalize_teardown(deployment)
                .map_err(ModelLifecycleError::from_declaration)?;
            info!(
                event_kind = "model_upstream_teardown_finalized",
                deployment_id = %deployment.model_deployment_id,
                lifecycle_generation = deployment.lifecycle_generation,
                "upstream model deployment teardown finalized",
            );
        }
        Ok(())
    }

    /// Removes current records whose deployment is absent from the complete authoritative
    /// intent. Records of deployments realized on any node stay intact while declared.
    async fn remove_stale_current_state(&self) -> Result<(), ModelLifecycleError> {
        let _operation = self.operation.lock().await;
        self.desired.with_declared_deployment_ids(&mut |declared| {
            let current = self.state.snapshot().map_err(current_error)?;
            for record in current.model_deployments {
                if declared.contains(&record.model_deployment_id) {
                    continue;
                }
                match self
                    .state
                    .remove(&record.model_deployment_id, record.record_revision)
                {
                    Ok(_) => info!(
                        event_kind = "model_stale_current_state_removed",
                        deployment_id = %record.model_deployment_id,
                        "removed current state of an undeclared model deployment",
                    ),
                    Err(CurrentStateError::NotFound | CurrentStateError::RevisionConflict) => {}
                    Err(error) => return Err(current_error(error)),
                }
            }
            Ok(())
        })
    }

    fn declared(
        &self,
        deployment_id: &str,
    ) -> Result<Option<ModelDeploymentDeclaration>, ModelLifecycleError> {
        Ok(self
            .desired
            .model_deployments()
            .map_err(desired_error)?
            .into_iter()
            .find(|candidate| candidate.model_deployment_id == deployment_id))
    }

    fn current_refresh_entry(&self, entry: &UpstreamHealthEntry) -> bool {
        self.current_upstream_probe(&entry.declaration, &entry.cancellation)
            .unwrap_or(false)
    }

    fn current_upstream_probe(
        &self,
        deployment: &ModelDeploymentDeclaration,
        cancellation: &CancellationToken,
    ) -> Result<bool, SiteRepositoryError> {
        Ok(!cancellation.is_cancelled()
            && self
                .desired
                .model_deployments()?
                .into_iter()
                .find(|candidate| candidate.model_deployment_id == deployment.model_deployment_id)
                .as_ref()
                == Some(deployment))
    }

    /// Records `lifecycle` and, for a friend's model, what its sharing site showed; `None` keeps
    /// the last observation. Writes nothing when both are unchanged.
    fn record_upstream_lifecycle(
        &self,
        desired: &ModelDeploymentDeclaration,
        lifecycle: ModelDeploymentStatus,
        sharing_site: Option<SharingSiteObservation>,
    ) -> Result<(), ModelLifecycleError> {
        let snapshot = self.state.snapshot().map_err(current_error)?;
        let existing = snapshot
            .model_deployments
            .into_iter()
            .find(|record| record.model_deployment_id == desired.model_deployment_id);
        let existing_state = existing.as_ref().and_then(|record| record.state.as_ref());
        let sharing_site = sharing_site.or_else(|| {
            existing_state
                .filter(|_| reconciled_generation(existing.as_ref(), desired))
                .and_then(|state| state.sharing_site)
        });
        if reconciled_generation(existing.as_ref(), desired)
            && existing_state.is_some_and(|state| {
                state.status() == lifecycle && state.sharing_site == sharing_site
            })
        {
            return Ok(());
        }
        let mut state = deployment_status_state(lifecycle, None, None);
        if let Some(message) = sharing_site
            .as_ref()
            .filter(|_| lifecycle != ModelDeploymentStatus::Ready)
            .and_then(sharing_site_message)
        {
            message.clone_into(&mut state.status_message);
        }
        state.sharing_site = sharing_site;
        self.state
            .upsert(
                CurrentModelDeployment {
                    model_deployment_id: desired.model_deployment_id.clone(),
                    reconciled_lifecycle_generation: Some(desired.lifecycle_generation),
                    record_revision: 0,
                    recovery_barrier: None,
                    state: Some(state),
                    workload_process: ModelWorkloadProcess::Unspecified as i32,
                },
                existing.map(|record| record.record_revision),
            )
            .map(|_| {
                info!(
                    event_kind = "model_upstream_health_transition",
                    deployment_id = %desired.model_deployment_id,
                    next_state = ?lifecycle,
                    "upstream model health changed",
                );
            })
            .map_err(current_error)
    }
}

impl UpstreamReconciler {
    /// Starts the loop that reconciles after each owner mutation or site change and otherwise
    /// wakes for the next due probe. The loop stops once the reconciler is dropped.
    pub(super) fn start(self: &Arc<Self>) {
        let observer = run_observer(
            Arc::downgrade(self),
            Arc::clone(&self.wakeup),
            Arc::clone(&self.refresh_wakeup),
            self.timing.reconcile,
            Arc::clone(&self.clock),
        );
        let task_span = tracing::info_span!(
            "model_upstream_observer",
            operation = "model_upstream_observer"
        );
        tokio::spawn(observer.instrument(task_span));
    }
}

impl Drop for UpstreamReconciler {
    fn drop(&mut self) {
        self.health_shutdown.cancel();
    }
}

struct UpstreamHealthEntry {
    declaration: ModelDeploymentDeclaration,
    schedule: HealthSchedule,
    cancellation: CancellationToken,

    /// What a friend's model's sharing site showed the last time a probe reached it, so a
    /// transient failure that keeps the model ready keeps its facts too.
    sharing_site: Option<SharingSiteObservation>,

    /// Whether the sharing site revoked this configuration's share. A revoked deployment is
    /// never probed again.
    revoked: bool,

    /// The sharing site's revoking answer while its record is still to be written, so a failed
    /// write is retried without asking the sharing site again.
    unrecorded_revocation: Option<SharingSiteObservation>,
    in_flight: Weak<()>,
    refresh: Option<PendingRefresh>,
    refresh_cause: Option<RefreshCause>,
}

impl UpstreamHealthEntry {
    /// Whether the deployment can serve: its share isn't revoked, its endpoint answers, and a
    /// sharing site has the shared model in a state that serves or wakes.
    fn ready(&self) -> bool {
        !self.revoked
            && self.schedule.ready()
            && self.sharing_site.as_ref().is_none_or(|observation| {
                observation.shared_model_state() != SharedModelState::Unavailable
            })
    }

    fn accepts_refresh(&self, now: Instant) -> bool {
        self.declaration.desired_state() == ModelDeploymentDesiredState::Present
            && !self.revoked
            && !self.cancellation.is_cancelled()
            && !self.ready()
            && match &self.refresh {
                Some(pending) => now < pending.deadline,
                None => self.refresh_cause.is_some() && self.schedule.refresh_due(now),
            }
    }

    fn can_probe(&self, now: Instant, allow_periodic: bool) -> bool {
        !self.revoked
            && !self.cancellation.is_cancelled()
            && self.in_flight.strong_count() == 0
            && ((allow_periodic && self.schedule.due(now)) || self.refresh.is_some())
    }

    fn begin_probe(
        &mut self,
        desired: &dyn ModelDeclarationRepository,
        now: Instant,
        allow_periodic: bool,
    ) -> Option<DueProbe> {
        if !self.can_probe(now, allow_periodic) {
            return None;
        }
        if self
            .refresh
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline)
        {
            self.finish_refresh(now);
        }
        let early = self.refresh.as_ref().map(|pending| EarlyProbe {
            deadline: pending.deadline,
            reconnect: self.refresh_cause == Some(RefreshCause::Transport),
        });
        let scheduled = self.schedule.due(now);
        if early.is_none() && !(allow_periodic && scheduled) {
            return None;
        }
        let input = desired.upstream_input(&self.declaration).ok()?;
        let target = VerificationTarget::of_configuration(&input).ok()?;
        let lease = Arc::new(());
        self.in_flight = Arc::downgrade(&lease);
        Some(DueProbe {
            deployment: self.declaration.clone(),
            target,
            cancellation: self.cancellation.clone(),
            lease,
            scheduled,
            early,
        })
    }

    fn finish_refresh(&mut self, now: Instant) {
        self.schedule.finish_refresh(now);
        self.refresh = None;
    }
}

/// A passive wait for the owner to publish or finish an early check.
pub(crate) type FriendRefresh = Pin<Box<dyn Future<Output = ()> + Send>>;

struct PendingRefresh {
    deadline: Instant,
    finished: watch::Sender<()>,
    confirming: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefreshCause {
    Transport,
    Confirm,
}

#[derive(Clone, Copy)]
struct EarlyProbe {
    deadline: Instant,
    reconnect: bool,
}

struct DueProbe {
    deployment: ModelDeploymentDeclaration,
    target: VerificationTarget,
    cancellation: CancellationToken,
    lease: Arc<()>,
    scheduled: bool,
    early: Option<EarlyProbe>,
}

/// A revoked deployment and the sharing site's answer still to be recorded for it.
type UnrecordedRevocation = (ModelDeploymentDeclaration, SharingSiteObservation);

/// The outcome of one verification of an upstream endpoint.
struct ProbeResult {
    classification: ProbeClassification,
    minimum_retry: Option<Duration>,

    /// What a friend's model's sharing site showed; none for other endpoints.
    sharing_site: Option<SharingSiteObservation>,
    evidence: ProbeEvidence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeEvidence {
    TransportFailure,
    Overloaded,
    Other,
}

/// Verifies model discovery once. Only an early check of a transport failure can wake a tunnel.
async fn probe(
    verification_http: &dyn VerificationHttp,
    reach: &UpstreamReach,
    target: &VerificationTarget,
    reconnect: bool,
    cancellation: CancellationToken,
) -> ProbeResult {
    let reached = if reconnect {
        reach.refresh(target.endpoint()).await
    } else {
        reach.reach(target.endpoint(), Duration::ZERO).await
    };
    let base = match reached {
        Ok(base) => base,
        // A tunnel reconnects, so an unreachable sharing site is a transient failure.
        Err(unreachable) => {
            return ProbeResult {
                classification: ProbeClassification::TransientFailure,
                minimum_retry: None,
                sharing_site: Some(unreachable_sharing_site(unreachable)),
                evidence: if unreachable == TunnelReachError::InvalidAddress {
                    ProbeEvidence::Other
                } else {
                    ProbeEvidence::TransportFailure
                },
            };
        }
    };
    let Ok(request) = target.request(&base) else {
        return ProbeResult {
            classification: ProbeClassification::ImmediateWithdrawal,
            minimum_retry: None,
            sharing_site: None,
            evidence: ProbeEvidence::Other,
        };
    };
    let result = verification_http.verify(request, cancellation).await;
    let evidence = if target.endpoint().is_share() {
        match &result {
            Ok(observation) if matches!(observation.status, 429 | 503) => ProbeEvidence::Overloaded,
            Err(
                VerificationTransportError::Timeout
                | VerificationTransportError::Dns
                | VerificationTransportError::Network
                | VerificationTransportError::InvalidResponse,
            ) => ProbeEvidence::TransportFailure,
            _ => ProbeEvidence::Other,
        }
    } else {
        ProbeEvidence::Other
    };
    let minimum_retry = result
        .as_ref()
        .ok()
        .and_then(|observation| observation.minimum_retry);
    let (classification, sharing_site) = target.classify(result);
    ProbeResult {
        classification,
        minimum_retry,
        sharing_site,
        evidence,
    }
}

async fn wait_for_deadline(clock: &dyn Clock, deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        clock.sleep_until(deadline).await;
    } else {
        std::future::pending().await
    }
}

/// Whether a sharing site's answer says the share was revoked.
fn is_revoked(observation: &SharingSiteObservation) -> bool {
    observation.connection() == SharingSiteConnection::Revoked
}

/// Whether the current state `stored` for `deployment`'s generation records a revoked share.
fn stored_revocation(
    stored: &[CurrentModelDeployment],
    deployment: &ModelDeploymentDeclaration,
) -> bool {
    let record = stored
        .iter()
        .find(|record| record.model_deployment_id == deployment.model_deployment_id);
    reconciled_generation(record, deployment)
        && record
            .and_then(|record| record.state.as_ref())
            .and_then(|state| state.sharing_site.as_ref())
            .is_some_and(is_revoked)
}

/// Reconciles on `schedule` and after each `wakeup`, never keeping the reconciler alive.
async fn run_observer(
    reconciler: Weak<UpstreamReconciler>,
    wakeup: Arc<Notify>,
    refresh_wakeup: Arc<Notify>,
    schedule: ReconcileSchedule,
    clock: Arc<dyn Clock>,
) {
    let mut cadence = ReconcileCadence::new(schedule);
    loop {
        let Some(reconciler) = reconciler.upgrade() else {
            info!(
                operation = "model_upstream_observer",
                outcome = "stopped",
                state = "dropped",
                "upstream model observer stopped",
            );
            return;
        };
        let state = match reconciler.reconcile().await {
            Ok(()) => ReconcileOutcome::Settled,
            Err(_) => ReconcileOutcome::Pending,
        };
        let delay = cadence.next_delay(state).min(
            reconciler
                .next_upstream_probe_delay()
                .await
                .unwrap_or(Duration::MAX),
        );
        drop(reconciler);
        tokio::select! {
            _ = wakeup.notified() => cadence.reset(),
            _ = refresh_wakeup.notified() => {},
            () = clock.sleep(delay) => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::Pin,
        sync::{Arc, Mutex},
        time::{Duration, SystemTime},
    };

    use dotcore_domain::{
        clock::{Clock, ManualClock, SystemClock, VirtualClock},
        deployment::{ModelDeploymentId, secret::SecretValue},
        timing::Timing,
    };
    use dotcore_proto::dotcore::model::v1::{
        ModelDeploymentDeclaration, ModelDeploymentDesiredState, ModelDeploymentSnapshot,
        ModelDeploymentStatus, SharedModelState, SharingSiteConnection, SharingSiteObservation,
        UpstreamModelDesiredConfiguration,
        model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
    };
    use tokio::sync::Mutex as AsyncMutex;
    use tokio_util::sync::CancellationToken;

    use super::{UpstreamReach, UpstreamReconciler};
    use crate::model::{
        current_state::CurrentStateRepository,
        lifecycle::ModelLifecycleController,
        owner::{
            InferenceController, ModelDeclarationRepository,
            test_support::{
                FRIEND_ADDRESS, FRIEND_TOKEN, friend_configuration, friend_desired_deployment,
                share_listing, upstream_desired_deployment,
            },
            upstream_serving_targets::upstream_serving_targets,
        },
        realizer::ModelRealizationInput,
        test_support::{
            TestCurrent, TestDesired, TestFailure, current_deployment, test_desired_deployment,
            valid_upstream_desired_deployment,
        },
        upstream_verification::{
            HealthDependencies, HealthJitter, HealthSchedule, ProbeClassification,
            ScriptedVerificationHttp, StableHealthJitter, VerificationHttp,
            VerificationObservation, VerificationRequest, VerificationTransportError,
        },
    };
    use crate::serving_state::{
        ServingTarget, ServingTargetsPublisher, ServingTargetsRevocationReason,
    };
    use crate::upstream_endpoint::{FakeTunnel, FakeTunnelReach};

    mod refresh;

    #[tokio::test]
    async fn upstream_only_site_without_execution_targets_serves_and_unloads() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let deployment = valid_upstream_desired_deployment();
        {
            let mut site = desired.state.lock().expect("desired state");
            site.execution_targets.clear();
            site.model_deployments.push(deployment.clone());
        }
        let current = TestCurrent::new(calls);
        let verification = Arc::new(ScriptedVerificationHttp::new([Ok(
            VerificationObservation {
                status: 200,
                minimum_retry: None,
                body: br#"{}"#.to_vec(),
            },
        )]));
        let controller = InferenceController::new_with_verification(
            desired.clone(),
            current.clone(),
            verification,
        )
        .expect("upstream-only controller");

        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("upstream reconciliation");
        let sources = controller.serving_targets();
        let (upstream_model_id, lease) = sources
            .admit(|targets| {
                let target = targets.first().expect("published upstream target").clone();
                let ServingTarget::Upstream(upstream) = &target else {
                    panic!("upstream-only site must publish an upstream target");
                };
                let upstream_model_id = upstream.dispatch().upstream_model_id.clone();
                Ok::<_, ()>((target, upstream_model_id))
            })
            .expect("upstream selection")
            .expect("upstream lease");
        assert_eq!(upstream_model_id, "gpt-4o");
        assert_eq!(
            current
                .snapshot()
                .expect("current state")
                .model_deployments
                .iter()
                .map(|record| (
                    record.model_deployment_id.as_str(),
                    record.state.as_ref().map(|state| state.status)
                ))
                .collect::<Vec<_>>(),
            [(
                deployment.model_deployment_id.as_str(),
                Some(ModelDeploymentStatus::Ready as i32)
            )]
        );

        controller
            .unload_model(ModelDeploymentId(deployment.model_deployment_id.clone()))
            .await
            .expect("unload upstream deployment");
        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("upstream teardown reconciliation");

        assert!(sources.snapshot().targets.is_empty());
        assert_eq!(
            *lease.into_parts().1.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert!(
            current
                .snapshot()
                .expect("current state")
                .model_deployments
                .is_empty()
        );
        assert_eq!(
            desired.model_deployments().expect("desired state"),
            Vec::new()
        );
    }

    #[tokio::test]
    async fn cancelled_or_replaced_upstream_probe_is_not_current() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let deployment = upstream_desired_deployment();
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(deployment.clone());
        let inner = test_reconciler(desired.clone(), TestCurrent::new(calls));
        let cancellation = CancellationToken::new();

        assert!(
            inner
                .current_upstream_probe(&deployment, &cancellation)
                .expect("current probe")
        );
        cancellation.cancel();
        assert!(
            !inner
                .current_upstream_probe(&deployment, &cancellation)
                .expect("cancelled probe")
        );

        let replacement = UpstreamModelDesiredConfiguration {
            api_key: "replacement-key".to_owned(),
            ..desired
                .upstream_input(&deployment)
                .expect("current provider")
        };
        desired
            .update_upstream_model(
                &deployment.model_deployment_id,
                &replacement,
                &Default::default(),
            )
            .expect("replace upstream declaration");
        assert!(
            !inner
                .current_upstream_probe(&deployment, &CancellationToken::new())
                .expect("replaced probe")
        );
    }

    #[tokio::test]
    async fn verified_upstream_publication_is_generation_scoped_and_failed_replacement_withdraws() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let deployment = valid_upstream_desired_deployment();
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(deployment.clone());
        let verification = Arc::new(ScriptedVerificationHttp::new([
            Ok(VerificationObservation {
                status: 200,
                minimum_retry: None,
                body: br#"{"id":"gpt-4o"}"#.to_vec(),
            }),
            Ok(VerificationObservation {
                status: 200,
                minimum_retry: None,
                body: br#"{"id":"replacement-model"}"#.to_vec(),
            }),
            Err(VerificationTransportError::Network),
        ]));
        let controller = InferenceController::new_with_verification(
            desired.clone(),
            TestCurrent::new(calls),
            verification.clone(),
        )
        .expect("controller construction");

        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("initial reconciliation");
        let sources = controller.serving_targets();
        let published = sources.snapshot();
        let ServingTarget::Upstream(target) = &published.targets[0] else {
            panic!("verified deployment must publish an upstream target");
        };
        let first_generation = target.reconcile_generation;
        let lease = sources
            .lease_for(&published.targets[0])
            .expect("target lease");

        let mut replacement = desired.upstream_input(&deployment).unwrap();
        replacement.upstream_model_id = "replacement-model".to_owned();
        replacement.api_key = "replacement-key".to_owned();
        desired
            .update_upstream_model("upstream-deployment", &replacement, &Default::default())
            .expect("replacement desired configuration");
        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("replacement reconciliation");
        let replacement = sources.snapshot();
        let replacement_target = replacement.targets[0].clone();
        let ServingTarget::Upstream(replacement) = &replacement_target else {
            panic!("verified replacement must publish an upstream target");
        };
        assert_ne!(first_generation, replacement.reconcile_generation);
        let replacement_lease = sources
            .lease_for(&replacement_target)
            .expect("replacement target lease");
        assert_eq!(
            *lease.into_parts().1.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );

        let mut unavailable = crate::model::repository::public_upstream(
            deployment.upstream_desired_configuration.as_ref().unwrap(),
        );
        unavailable.upstream_model_id = "unavailable-model".to_owned();
        unavailable.api_key = "unavailable-key".to_owned();
        desired
            .update_upstream_model("upstream-deployment", &unavailable, &Default::default())
            .expect("unavailable desired configuration");
        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("unavailable reconciliation");

        assert!(sources.snapshot().targets.is_empty());
        assert_eq!(
            *replacement_lease.into_parts().1.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(verification.requests().len(), 3);
    }

    #[tokio::test]
    async fn stale_upstream_publication_is_fenced_after_update_and_unload() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let deployment = valid_upstream_desired_deployment();
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(deployment.clone());
        let verification = Arc::new(ScriptedVerificationHttp::new([
            Ok(VerificationObservation {
                status: 200,
                minimum_retry: None,
                body: br#"{"id":"gpt-4o"}"#.to_vec(),
            }),
            Ok(VerificationObservation {
                status: 200,
                minimum_retry: None,
                body: br#"{"id":"replacement-model"}"#.to_vec(),
            }),
        ]));
        let current = TestCurrent::new(calls);
        let controller = InferenceController::new_with_verification(
            desired.clone(),
            current.clone(),
            verification,
        )
        .expect("controller construction");
        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("initial reconciliation");
        assert!(matches!(
            controller.serving_targets().snapshot().targets.as_slice(),
            [ServingTarget::Upstream(target)]
                if target.dispatch().upstream_model_id == "gpt-4o"
        ));

        let stale = vec![{
            let target = upstream_serving_targets(
                &deployment,
                &desired.upstream_input(&deployment).unwrap(),
                None,
            )
            .expect("stale upstream target");
            (deployment.clone(), Some(target))
        }];
        let mut replacement = desired.upstream_input(&deployment).unwrap();
        replacement.upstream_model_id = "replacement-model".to_owned();
        replacement.api_key = "replacement-key".to_owned();
        let updated = controller
            .update_upstream_model(
                ModelDeploymentId(deployment.model_deployment_id.clone()),
                replacement,
                false,
                Default::default(),
            )
            .await
            .expect("update upstream deployment");
        let updated = updated.state.expect("updated state");
        assert_eq!(updated.status, ModelDeploymentStatus::Loading as i32);
        assert_eq!(updated.steps, None, "an upstream start has no start steps");
        assert_eq!(
            current.start_step_history(&deployment.model_deployment_id),
            [None]
        );

        controller
            .inner
            .upstream
            .publish_upstream_serving_targets(stale)
            .await
            .expect("stale publication is ignored");
        assert!(controller.serving_targets().snapshot().targets.is_empty());

        let replacement = desired
            .model_deployments()
            .expect("replacement desired declaration")
            .into_iter()
            .next()
            .expect("replacement deployment");
        let stale = vec![{
            let target = upstream_serving_targets(
                &replacement,
                &desired.upstream_input(&replacement).unwrap(),
                None,
            )
            .expect("stale replacement target");
            (replacement, Some(target))
        }];
        controller
            .unload_model(ModelDeploymentId(deployment.model_deployment_id.clone()))
            .await
            .expect("unload upstream deployment");

        controller
            .inner
            .upstream
            .publish_upstream_serving_targets(stale)
            .await
            .expect("stale publication is ignored");
        assert!(controller.serving_targets().snapshot().targets.is_empty());
    }

    #[tokio::test]
    async fn upstream_only_snapshot_removes_stale_non_upstream_current_state() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(valid_upstream_desired_deployment());
        let current = TestCurrent::new(calls);
        current
            .upsert(current_deployment("stale-local-deployment"), None)
            .expect("stale current deployment");
        let verification = Arc::new(ScriptedVerificationHttp::new([]));
        let controller =
            InferenceController::new_with_verification(desired, current.clone(), verification)
                .expect("controller");

        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("upstream-only reconciliation");

        assert_eq!(
            current
                .snapshot()
                .expect("current state")
                .model_deployments
                .into_iter()
                .map(|record| record.model_deployment_id)
                .collect::<Vec<_>>(),
            vec!["upstream-deployment"]
        );
    }

    #[tokio::test]
    async fn unloading_an_upstream_only_deployment_removes_its_current_state() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let deployment = upstream_desired_deployment();
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(deployment.clone());
        let current = TestCurrent::new(calls.clone());
        let controller = InferenceController::new_with_verification(
            desired.clone(),
            current.clone(),
            Arc::new(ScriptedVerificationHttp::new([])),
        )
        .expect("model owner");

        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("upstream reconciliation");
        assert_eq!(
            current
                .snapshot()
                .expect("current state")
                .model_deployments
                .iter()
                .map(|record| record.model_deployment_id.as_str())
                .collect::<Vec<_>>(),
            [deployment.model_deployment_id.as_str()]
        );

        controller
            .unload_model(ModelDeploymentId(deployment.model_deployment_id.clone()))
            .await
            .expect("unload upstream deployment");

        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("upstream reconciliation");
        assert!(
            current
                .snapshot()
                .expect("current state")
                .model_deployments
                .is_empty()
        );
    }

    #[tokio::test]
    async fn upstream_only_declarations_are_recorded_by_the_owner_without_any_runtime() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let mut upstream =
            test_desired_deployment("upstream-deployment", ModelDeploymentDesiredState::Present);
        upstream.placement = None;
        upstream.requested_parallel_shape = 0;
        upstream.snapshot = Some(ModelDeploymentSnapshot {
            source: Some(ModelDeploymentSnapshotSource::Upstream(Default::default())),
        });
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(upstream);
        let controller = InferenceController::new_with_verification(
            desired.clone(),
            TestCurrent::new(calls),
            Arc::new(ScriptedVerificationHttp::new([])),
        )
        .expect("model owner");

        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("upstream reconciliation");
    }

    #[tokio::test]
    async fn a_friends_model_is_probed_through_its_tunnel_and_shows_its_sharing_site() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(friend_desired_deployment());
        let current = TestCurrent::new(calls);
        let transport = FakeTunnelReach::default();
        transport.set(
            FRIEND_ADDRESS,
            FakeTunnel::Connected("http://127.0.0.1:9/v1".parse().expect("tunnel URL")),
        );
        let verification = Arc::new(ScriptedVerificationHttp::new([
            Ok(listing("sleeping")),
            Ok(listing("ready")),
        ]));
        let clock = Arc::new(ManualClock::new());
        let controller = InferenceController::new_with_upstream(
            desired,
            current.clone(),
            verification.clone(),
            UpstreamReach::new(Arc::new(transport)),
            clock.clone(),
        )
        .expect("model owner");

        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("first probe");
        let first = recorded(&current);
        clock.advance(Timing::test().model.upstream_healthy_interval * 2);
        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("next probe");

        assert_eq!(
            first,
            (
                ModelDeploymentStatus::Ready,
                "Ready".to_owned(),
                Some(connected(SharedModelState::Sleeping))
            )
        );
        assert_eq!(
            recorded(&current),
            (
                ModelDeploymentStatus::Ready,
                "Ready".to_owned(),
                Some(connected(SharedModelState::Ready))
            )
        );
        let request = VerificationRequest {
            url: "http://127.0.0.1:9/v1/models".parse().expect("models URL"),
            authorization: Some(SecretValue::new(format!("Bearer {FRIEND_TOKEN}"))),
            headers: vec![("dotcore-share-version", "1".to_owned())],
        };
        assert_eq!(verification.requests(), [request.clone(), request.clone()]);
        let debug = format!("{request:?}");
        assert!(!debug.contains(FRIEND_TOKEN), "{debug}");
    }

    #[tokio::test]
    async fn an_unreachable_sharing_site_is_transient_and_a_refused_token_withdraws_at_once() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(friend_desired_deployment());
        let current = TestCurrent::new(calls);
        let transport = FakeTunnelReach::default();
        transport.set(FRIEND_ADDRESS, FakeTunnel::Connecting);
        let verification = Arc::new(ScriptedVerificationHttp::new([
            Ok(listing("ready")),
            Ok(VerificationObservation {
                status: 401,
                minimum_retry: None,
                body: br#"{"error":{"code":"invalid_share_token"}}"#.to_vec(),
            }),
        ]));
        let clock = Arc::new(ManualClock::new());
        let controller = InferenceController::new_with_upstream(
            desired,
            current.clone(),
            verification.clone(),
            UpstreamReach::new(Arc::new(transport.clone())),
            clock.clone(),
        )
        .expect("model owner");
        let sources = controller.serving_targets();
        let pass = || async {
            controller.inner.upstream.reconcile().await.expect("probe");
            clock.advance(Timing::test().model.upstream_healthy_interval * 2);
            (recorded(&current), sources.snapshot().targets.len())
        };

        let connecting = pass().await;
        let tunnel_url = "http://127.0.0.1:9/v1".parse().expect("tunnel URL");
        transport.set(FRIEND_ADDRESS, FakeTunnel::Connected(tunnel_url));
        let ready = pass().await;
        transport.set(FRIEND_ADDRESS, FakeTunnel::Offline);
        let offline = pass().await;
        transport.set(
            FRIEND_ADDRESS,
            FakeTunnel::Connected("http://127.0.0.1:9/v1".parse().expect("tunnel URL")),
        );
        let revoked = pass().await;

        assert_eq!(
            connecting,
            (
                (
                    ModelDeploymentStatus::Unavailable,
                    "Connecting to the sharing site".to_owned(),
                    Some(sharing_site(SharingSiteConnection::Connecting))
                ),
                0
            )
        );
        assert_eq!(
            ready,
            (
                (
                    ModelDeploymentStatus::Ready,
                    "Ready".to_owned(),
                    Some(connected(SharedModelState::Ready))
                ),
                1
            )
        );
        assert_eq!(
            offline,
            (
                (
                    ModelDeploymentStatus::Ready,
                    "Ready".to_owned(),
                    Some(sharing_site(SharingSiteConnection::Offline))
                ),
                1
            ),
            "one unreachable check keeps the model ready"
        );
        assert_eq!(
            revoked,
            (
                (
                    ModelDeploymentStatus::Unavailable,
                    "The share was revoked".to_owned(),
                    Some(sharing_site(SharingSiteConnection::Revoked))
                ),
                0
            )
        );
        assert_eq!(verification.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_revoked_share_whose_record_fails_is_withdrawn_and_recorded_without_probing_again() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(friend_desired_deployment());
        let current = TestCurrent::new(calls);
        let transport = FakeTunnelReach::default();
        transport.set(FRIEND_ADDRESS, connected_tunnel());
        let clock = Arc::new(ManualClock::new());
        let owner = |answers: Vec<_>| {
            let verification = Arc::new(ScriptedVerificationHttp::new(answers));
            let controller = InferenceController::new_with_upstream(
                desired.clone(),
                current.clone(),
                verification.clone(),
                UpstreamReach::new(Arc::new(transport.clone())),
                clock.clone(),
            )
            .expect("model owner");
            (controller, verification)
        };
        let ready = (
            ModelDeploymentStatus::Ready,
            "Ready".to_owned(),
            Some(connected(SharedModelState::Ready)),
        );
        let revoked = (
            ModelDeploymentStatus::Unavailable,
            "The share was revoked".to_owned(),
            Some(sharing_site(SharingSiteConnection::Revoked)),
        );

        let (controller, verification) = owner(vec![Ok(listing("ready")), refusal(401)]);
        controller.inner.upstream.reconcile().await.expect("probe");
        clock.advance(Timing::test().model.upstream_healthy_interval * 2);
        current.fail_next(TestFailure::Current);
        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect_err("the revocation's record fails");

        assert_eq!(recorded(&current), ready);
        assert_eq!(controller.serving_targets().snapshot().targets.len(), 0);

        // A later pass records the revocation without asking again, even once the sharing site's
        // server stops at the end of the revocation's grace.
        transport.set(FRIEND_ADDRESS, FakeTunnel::Offline);
        clock.advance(Timing::test().model.upstream_retry.max * 4);
        controller
            .inner
            .upstream
            .reconcile()
            .await
            .expect("later pass");

        assert_eq!(recorded(&current), revoked);
        assert_eq!(verification.requests().len(), 2);
        assert_eq!(
            controller.inner.upstream.next_upstream_probe_delay().await,
            None
        );

        drop(controller);
        let (restarted, verification) = owner(vec![Ok(listing("ready"))]);
        restarted
            .inner
            .upstream
            .reconcile()
            .await
            .expect("pass after restart");
        let renamed = {
            let mut site = desired.state.lock().expect("desired state");
            site.model_deployments[0].model_deployment_name = "renamed".to_owned();
            site.model_deployments[0].clone()
        };
        restarted
            .inner
            .upstream
            .reconcile()
            .await
            .expect("pass after a rename");

        assert_eq!(recorded(&current), revoked);
        assert_eq!(verification.requests(), []);
        assert_eq!(restarted.serving_targets().snapshot().targets.len(), 0);

        // A new share token is a new configuration, verified afresh.
        let mut configuration = friend_configuration();
        configuration.api_key = "share-2.token-secret".to_owned();
        let mut updated = renamed;
        desired.set_upstream(&mut updated, &configuration);
        desired.state.lock().unwrap().model_deployments[0] = updated;
        transport.set(FRIEND_ADDRESS, connected_tunnel());
        restarted
            .inner
            .upstream
            .reconcile()
            .await
            .expect("pass after a new token");

        assert_eq!(
            recorded(&current),
            (
                ModelDeploymentStatus::Ready,
                "Ready".to_owned(),
                Some(connected(SharedModelState::Ready))
            )
        );
        assert_eq!(verification.requests().len(), 1);
    }

    #[tokio::test]
    async fn an_upstream_stuck_on_an_unreachable_sharing_site_doesnt_hold_back_another() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        {
            let mut site = desired.state.lock().expect("desired state");
            site.model_deployments.push(friend_desired_deployment());
            site.model_deployments.push(upstream_desired_deployment());
        }
        let transport = FakeTunnelReach::default();
        transport.set(FRIEND_ADDRESS, connected_tunnel());
        let verification = Arc::new(StuckTunnelVerificationHttp::new(listing("ready")));
        let controller = InferenceController::new_with_upstream(
            desired,
            TestCurrent::new(calls),
            verification.clone(),
            UpstreamReach::new(Arc::new(transport)),
            Arc::new(ManualClock::new()),
        )
        .expect("model owner");
        let sources = controller.serving_targets();
        let published = Arc::new(tokio::sync::Notify::new());
        let notify = Arc::clone(&published);
        sources.register_change_observer(Arc::new(move || notify.notify_one()));

        let pass = tokio::spawn({
            let controller = controller.clone();
            async move { controller.inner.upstream.reconcile().await }
        });
        let ready_ids = || {
            let mut ids = sources
                .snapshot()
                .targets
                .iter()
                .map(|target| target.deployment_id().0.clone())
                .collect::<Vec<_>>();
            ids.sort();
            ids
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            while ready_ids() != ["deployment"] {
                published.notified().await;
            }
        })
        .await
        .expect("the reachable upstream is published while the other is stuck");
        assert!(!pass.is_finished(), "the stuck probe still holds its pass");

        verification.release_tunnel.notify_one();
        pass.await.expect("pass task").expect("pass");
        assert_eq!(ready_ids(), ["deployment", "friend"]);
    }

    #[tokio::test]
    async fn a_busy_sharing_site_keeps_the_model_ready_and_paces_probes_by_its_retry_after() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(friend_desired_deployment());
        let current = TestCurrent::new(calls);
        let transport = FakeTunnelReach::default();
        transport.set(FRIEND_ADDRESS, connected_tunnel());
        let retry_after = Timing::test().model.upstream_retry.max * 3;
        let verification = Arc::new(ScriptedVerificationHttp::new([
            Ok(listing("ready")),
            Ok(VerificationObservation {
                status: 429,
                minimum_retry: Some(retry_after),
                body: br#"{"error":{"code":"rate_limit_exceeded"}}"#.to_vec(),
            }),
            Err(VerificationTransportError::InvalidResponse),
        ]));
        let clock = Arc::new(ManualClock::new());
        let controller = InferenceController::new_with_upstream(
            desired,
            current.clone(),
            verification.clone(),
            UpstreamReach::new(Arc::new(transport)),
            clock.clone(),
        )
        .expect("model owner");
        let upstream = &controller.inner.upstream;
        let busy_but_ready = (
            ModelDeploymentStatus::Ready,
            "Ready".to_owned(),
            Some(sharing_site(SharingSiteConnection::Offline)),
        );

        upstream.reconcile().await.expect("first probe");
        clock.advance(Timing::test().model.upstream_healthy_interval * 2);
        upstream.reconcile().await.expect("rate-limited probe");
        let rate_limited = recorded(&current);
        let next_probe = upstream
            .next_upstream_probe_delay()
            .await
            .expect("next probe");
        clock.advance(retry_after);
        upstream.reconcile().await.expect("closed-connection probe");

        assert_eq!(rate_limited, busy_but_ready);
        // Above the backoff cap, so the Retry-After set it; the manual clock still runs.
        assert!(
            next_probe > Timing::test().model.upstream_retry.max && next_probe <= retry_after,
            "{next_probe:?}"
        );
        assert_eq!(recorded(&current), busy_but_ready);
        assert_eq!(controller.serving_targets().snapshot().targets.len(), 1);
        assert_eq!(verification.requests().len(), 3);
    }

    #[tokio::test]
    async fn a_model_unavailable_on_its_sharing_site_is_withdrawn_until_a_probe_shows_it_back() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(friend_desired_deployment());
        let current = TestCurrent::new(calls);
        let transport = FakeTunnelReach::default();
        transport.set(FRIEND_ADDRESS, connected_tunnel());
        let verification = Arc::new(ScriptedVerificationHttp::new([
            Ok(listing("ready")),
            Ok(listing("unavailable")),
            Ok(listing("sleeping")),
        ]));
        let clock = Arc::new(ManualClock::new());
        let controller = InferenceController::new_with_upstream(
            desired,
            current.clone(),
            verification,
            UpstreamReach::new(Arc::new(transport)),
            clock.clone(),
        )
        .expect("model owner");
        let sources = controller.serving_targets();
        let pass = || async {
            controller.inner.upstream.reconcile().await.expect("probe");
            clock.advance(Timing::test().model.upstream_healthy_interval * 2);
            (recorded(&current), sources.snapshot().targets.len())
        };

        let ready = pass().await;
        let unavailable = pass().await;
        let back = pass().await;

        assert_eq!(ready.1, 1);
        assert_eq!(
            unavailable,
            (
                (
                    ModelDeploymentStatus::Unavailable,
                    "The model is unavailable on the sharing site".to_owned(),
                    Some(connected(SharedModelState::Unavailable))
                ),
                0
            )
        );
        assert_eq!(
            back,
            (
                (
                    ModelDeploymentStatus::Ready,
                    "Ready".to_owned(),
                    Some(connected(SharedModelState::Sleeping))
                ),
                1
            )
        );
    }

    #[tokio::test]
    async fn a_version_mismatch_is_checked_at_the_healthy_pace_and_clears_once_updated() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(friend_desired_deployment());
        let current = TestCurrent::new(calls);
        let transport = FakeTunnelReach::default();
        transport.set(FRIEND_ADDRESS, connected_tunnel());
        let clock = Arc::new(ManualClock::new());
        let timing = Timing::test().model;
        let owner = |answers: Vec<_>| {
            let verification = Arc::new(ScriptedVerificationHttp::new(answers));
            let controller = InferenceController::new_with_upstream(
                desired.clone(),
                current.clone(),
                verification.clone(),
                UpstreamReach::new(Arc::new(transport.clone())),
                clock.clone(),
            )
            .expect("model owner");
            (controller, verification)
        };
        let mismatch = (
            ModelDeploymentStatus::Unavailable,
            "The sharing site runs a Dotcore version this site can't share with".to_owned(),
            Some(sharing_site(SharingSiteConnection::VersionMismatch)),
        );

        let (controller, verification) = owner(vec![
            Ok(listing("ready")),
            version_mismatch(),
            version_mismatch(),
        ]);
        let upstream = &controller.inner.upstream;
        upstream.reconcile().await.expect("first probe");
        clock.advance(timing.upstream_healthy_interval * 2);
        upstream.reconcile().await.expect("mismatched probe");
        let after_mismatch = recorded(&current);
        let next_probe = upstream
            .next_upstream_probe_delay()
            .await
            .expect("next probe");
        clock.advance(timing.upstream_retry.max * 2);
        upstream
            .reconcile()
            .await
            .expect("pass within the healthy pace");

        assert_eq!(after_mismatch, mismatch);
        assert!(
            next_probe > timing.upstream_retry.max * 2
                && next_probe <= timing.upstream_healthy_interval * 2,
            "{next_probe:?}"
        );
        assert_eq!(
            verification.requests().len(),
            2,
            "no retry within the healthy pace"
        );
        assert_eq!(controller.serving_targets().snapshot().targets.len(), 0);

        // A restart checks again at once, and the sharing site's update clears the mismatch.
        drop(controller);
        let (restarted, verification) = owner(vec![version_mismatch(), Ok(listing("ready"))]);
        restarted
            .inner
            .upstream
            .reconcile()
            .await
            .expect("pass after restart");
        let after_restart = recorded(&current);
        clock.advance(timing.upstream_healthy_interval * 2);
        restarted
            .inner
            .upstream
            .reconcile()
            .await
            .expect("pass after the update");

        assert_eq!(after_restart, mismatch);
        assert_eq!(
            recorded(&current),
            (
                ModelDeploymentStatus::Ready,
                "Ready".to_owned(),
                Some(connected(SharedModelState::Ready))
            )
        );
        assert_eq!(verification.requests().len(), 2);
        assert_eq!(restarted.serving_targets().snapshot().targets.len(), 1);
    }

    #[tokio::test]
    async fn a_probed_fact_change_keeps_a_friends_request_in_flight_and_a_revocation_ends_it() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(friend_desired_deployment());
        let transport = FakeTunnelReach::default();
        transport.set(FRIEND_ADDRESS, connected_tunnel());
        let woken = br#"{"object":"list","data":[{"id":"gemma","object":"model","created":0,"owned_by":"dotcore","context_length":65536,"dotcore":{"state":"ready","image_input":false}}]}"#;
        let verification = Arc::new(ScriptedVerificationHttp::new([
            Ok(listing("ready")),
            Ok(VerificationObservation {
                status: 200,
                minimum_retry: None,
                body: woken.to_vec(),
            }),
            refusal(401),
        ]));
        let clock = Arc::new(ManualClock::new());
        let controller = InferenceController::new_with_upstream(
            desired,
            TestCurrent::new(calls),
            verification,
            UpstreamReach::new(Arc::new(transport)),
            clock.clone(),
        )
        .expect("model owner");
        let sources = controller.serving_targets();
        let pass = || async {
            controller.inner.upstream.reconcile().await.expect("probe");
            clock.advance(Timing::test().model.upstream_healthy_interval * 2);
        };
        let facts = || {
            sources
                .snapshot()
                .targets
                .iter()
                .map(|target| match target {
                    ServingTarget::Upstream(target) => {
                        (target.context_per_request, target.supports_image)
                    }
                    ServingTarget::Node(_) => panic!("only the friend's model is published"),
                })
                .collect::<Vec<_>>()
        };

        pass().await;
        let before = facts();
        let (_, lease) = sources
            .admit(|targets| Ok::<_, ()>((targets[0].clone(), ())))
            .expect("selection")
            .expect("lease");
        let (_, mut revocation) = lease.into_parts();
        pass().await;
        let after = facts();
        let kept = *revocation.borrow();
        pass().await;

        assert_eq!(before, [(Some(32_768), true)]);
        assert_eq!(after, [(Some(65_536), false)]);
        assert_eq!(kept, None, "the request in flight keeps its lease");
        assert_eq!(
            *revocation.borrow_and_update(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
    }

    #[tokio::test]
    async fn a_slow_probe_paces_its_next_one_from_its_answer_apart_from_other_probes() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        {
            let mut site = desired.state.lock().expect("desired state");
            site.model_deployments.push(friend_desired_deployment());
            site.model_deployments.push(upstream_desired_deployment());
        }
        let transport = FakeTunnelReach::default();
        transport.set(FRIEND_ADDRESS, connected_tunnel());
        let timing = Timing::test().model;
        let retry_after = timing.upstream_retry.max * 3;
        let verification = Arc::new(StuckTunnelVerificationHttp::new(VerificationObservation {
            status: 429,
            minimum_retry: Some(retry_after),
            body: br#"{"error":{"code":"rate_limit_exceeded"}}"#.to_vec(),
        }));
        let clock = Arc::new(VirtualClock::starting_at(SystemTime::UNIX_EPOCH));
        let started = clock.now();
        let controller = InferenceController::new_with_upstream(
            desired,
            TestCurrent::new(calls),
            verification.clone(),
            UpstreamReach::new(Arc::new(transport)),
            clock.clone(),
        )
        .expect("model owner");
        let sources = controller.serving_targets();
        let published = Arc::new(tokio::sync::Notify::new());
        let notify = Arc::clone(&published);
        sources.register_change_observer(Arc::new(move || notify.notify_one()));

        let pass = tokio::spawn({
            let controller = controller.clone();
            async move { controller.inner.upstream.reconcile().await }
        });
        tokio::time::timeout(Duration::from_secs(30), async {
            while sources.snapshot().targets.is_empty() {
                published.notified().await;
            }
        })
        .await
        .expect("the direct endpoint answers while the tunnel request is slow");
        let slow = retry_after * 2;
        clock.advance(slow);
        verification.release_tunnel.notify_one();
        pass.await.expect("pass task").expect("pass");

        let next_probes = {
            let health = controller.inner.upstream.upstream_health.lock().await;
            ["friend", "deployment"].map(|id| health[id].schedule.next_probe_at())
        };
        let mut direct = HealthSchedule::new(started, timing, false);
        direct.record(
            started,
            ProbeClassification::Success,
            None,
            StableHealthJitter.fraction("deployment"),
        );
        assert_eq!(
            next_probes,
            [started + slow + retry_after, direct.next_probe_at()]
        );
    }

    fn connected_tunnel() -> FakeTunnel {
        FakeTunnel::Connected("http://127.0.0.1:9/v1".parse().expect("tunnel URL"))
    }

    fn refusal(status: u16) -> Result<VerificationObservation, VerificationTransportError> {
        Ok(VerificationObservation {
            status,
            minimum_retry: None,
            body: br#"{"error":{"code":"invalid_share_token"}}"#.to_vec(),
        })
    }

    fn version_mismatch() -> Result<VerificationObservation, VerificationTransportError> {
        Ok(VerificationObservation {
            status: 400,
            minimum_retry: None,
            body: br#"{"error":{"message":"Update Dotcore.","code":"share_version_mismatch"}}"#
                .to_vec(),
        })
    }

    /// The status, status message and sharing site observation of the one recorded deployment.
    fn recorded(
        current: &TestCurrent,
    ) -> (
        ModelDeploymentStatus,
        String,
        Option<SharingSiteObservation>,
    ) {
        let records = current.snapshot().expect("current state").model_deployments;
        let [record] = records.as_slice() else {
            panic!("one recorded deployment: {records:?}");
        };
        let state = record.state.as_ref().expect("recorded state");
        (
            state.status(),
            state.status_message.clone(),
            state.sharing_site,
        )
    }

    fn listing(state: &str) -> VerificationObservation {
        VerificationObservation {
            status: 200,
            minimum_retry: None,
            body: share_listing(state),
        }
    }

    fn connected(state: SharedModelState) -> SharingSiteObservation {
        SharingSiteObservation {
            connection: SharingSiteConnection::Connected as i32,
            shared_model_state: state as i32,
            context_per_request: Some(32_768),
            image_input: true,
        }
    }

    fn sharing_site(connection: SharingSiteConnection) -> SharingSiteObservation {
        SharingSiteObservation {
            connection: connection as i32,
            ..Default::default()
        }
    }

    /// Answers every direct endpoint at once and holds each tunnel request until released, then
    /// gives its tunnel answer.
    struct StuckTunnelVerificationHttp {
        release_tunnel: tokio::sync::Notify,
        tunnel_answer: VerificationObservation,
    }

    impl StuckTunnelVerificationHttp {
        fn new(tunnel_answer: VerificationObservation) -> Self {
            Self {
                release_tunnel: tokio::sync::Notify::new(),
                tunnel_answer,
            }
        }
    }

    impl VerificationHttp for StuckTunnelVerificationHttp {
        fn verify(
            &self,
            request: VerificationRequest,
            _cancellation: CancellationToken,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<VerificationObservation, VerificationTransportError>>
                    + Send
                    + '_,
            >,
        > {
            Box::pin(async move {
                if request.url.host_str() == Some("127.0.0.1") {
                    self.release_tunnel.notified().await;
                    Ok(self.tunnel_answer.clone())
                } else {
                    Ok(VerificationObservation {
                        status: 200,
                        minimum_retry: None,
                        body: br#"{}"#.to_vec(),
                    })
                }
            })
        }
    }

    fn test_reconciler(desired: TestDesired, state: TestCurrent) -> UpstreamReconciler {
        UpstreamReconciler::new(
            Arc::new(desired),
            Arc::new(state),
            Arc::new(AsyncMutex::new(())),
            ServingTargetsPublisher::new().0,
            HealthDependencies {
                verification_http: Arc::new(ScriptedVerificationHttp::new([])),
                reach: UpstreamReach::for_test(),
                jitter: Arc::new(StableHealthJitter),
            },
            Timing::test().model,
            Arc::new(SystemClock),
        )
        .expect("upstream reconciler")
    }
}
