//! Reconciles desired model deployments against live runtime observations,
//! preparing each deployment's model artifacts and driving its workload and
//! lifecycle state toward the desired configuration.
//!
//! A single observer task runs one reconciliation at a time, waking promptly
//! when a lifecycle change occurs and otherwise settling into a periodic
//! safety scan that catches missing workloads and orphaned resources; a
//! failed reconciliation clears the serving endpoints it previously
//! published rather than leaving stale ones.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use dotcore_artifact::{
    ArtifactCacheError, ArtifactManager, ArtifactPreparationError, ModelArtifactPreparation,
    ModelArtifactProgress, ModelArtifactProgressObserver, ModelArtifactStage,
    ModelArtifactStageObserver, PreparationOutput, PreparedModelArtifacts,
};
use dotcore_domain::{
    clock::Clock,
    deployment::{ModelDeploymentId, crash::CrashFailure},
    diagnostic::diagnostic_chain,
    timing::{ModelTiming, ReconcileCadence, ReconcileOutcome},
};
use dotcore_proto::dotcore::model::private::v1::ModelAssignment;
use dotcore_proto::dotcore::model::v1::{
    CurrentModelDeployment, ModelDeploymentActivationPhase, ModelDeploymentFailure,
    ModelDeploymentStatus, ModelWorkloadProcess,
};
use dotcore_proto::dotcore::telemetry::record::v1::startup::EngineFigures as StartupEngineFigures;
use dotcore_runtime::{
    RuntimeBackendError, WorkloadAssetMaterialization, WorkloadObservation,
    WorkloadRealizationProvenance, WorkloadStartupObserver, WorkloadStartupProgressUnit,
    WorkloadStartupRequest,
};
use dotcore_site::view::fencing::{
    LifecycleOperationAttempt, LifecycleOperationToken, RuntimeActionPermit,
};
use tokio::{sync::Notify, time::Instant};
use tracing::{Instrument, Span, debug, error, field, info, info_span, warn};

use self::lifecycle_gate::{LifecycleGate, lifecycle_gate};
use self::observation_record::{
    ObservationRecord, ObservationRecordInput, ResumeStartCheck, observation_record,
    resume_start_check,
};
use self::preparation_plan::{
    PreparationPlan, StartupAdmission, preparation_plan, startup_admission,
};
use self::serving_target_retention::{
    LaunchRetention, SelectedLaunch, ServingTargetRetention, launch_retention,
    serving_target_retention,
};
use self::workload_transition::{
    FailedStartRecord, StaleWorkload, StoppedAction, WorkloadTransition, WorkloadTransitionInput,
    failed_start_record, stopped_action, workload_transition,
};
use super::{
    ModelRealizerInner,
    ownership::{validate_action_observation, validate_observations},
};
use crate::model::deployment_state::{
    ObservedStatus, RegisteredObservationStatus, apply_failed_start, apply_observation,
    checking_model_artifacts_state, configuration, current_error, desired_error, downloading_state,
    failed_start_message, failed_state, generation_state, now, observation_identity, paused_state,
    pausing_state, previously_realized, realization_prepared_state, reconciled_generation,
    register_observation_status, resolve_observation_status, resume_matches_lifecycle,
    resume_start_state, resume_start_uncertain_state, runtime_startup_progress_state,
    unavailable_state, verification_progress_state,
};
use crate::model::lifecycle::ModelLifecycleError;
use crate::model::realizer::construction::site_with_deployments;
use crate::model::realizer::launch::{resolved_launch, selected_target, workload_launch};
use crate::model::realizer::launch_records::{AuditedStartupOutput, StartupAttempt, StartupReport};
use crate::model::realizer::preparation::{PreparationEntry, PreparationLease, PreparationTicket};
use crate::model::realizer::serving_targets::{ReadyServingTarget, serving_targets};
use crate::{
    deployment_logs::PreparationOwner,
    dispatch::model::{RuntimeTargetError, RuntimeTargetMap, TargetObservation},
    model::{
        engine::{
            resolved_launch::ResolvedModelLaunch,
            started_context::{
                StartedCapacityMismatch, StartedContextRead, check_started_context,
                merge_startup_figures, read_context_report_with_evidence,
            },
        },
        engine_artifact_selection::RetainedTargetCapabilityError,
    },
};

mod crash;
mod lifecycle_gate;
mod observation_record;
mod preparation_plan;
mod serving_target_retention;
mod workload_transition;

pub(super) use crash::CrashTracker;

impl ModelRealizerInner {
    pub(super) async fn reconcile(&self) -> Result<ReconcileOutcome, ModelLifecycleError> {
        let span = tracing::debug_span!(
            "model_reconcile",
            operation = "model_reconcile",
            state = field::Empty,
            outcome = field::Empty,
            error_kind = field::Empty,
        );

        let result = self.reconcile_operation().instrument(span.clone()).await;
        match &result {
            Ok(state) => {
                span.record("state", format!("{state:?}"));
                span.record("outcome", "success");
            }
            // The observer reports entering and leaving this state once, so each pass stays quiet.
            Err(error) if error.awaits_desired_view() => {
                span.record("outcome", "waiting");
                span.record("error_kind", "awaiting_desired_view");
            }
            Err(error)
                if matches!(
                    error.category(),
                    crate::model::lifecycle::ModelLifecycleErrorCategory::OutcomeUncertain
                ) =>
            {
                span.record("outcome", "uncertain");
                span.record("error_kind", "outcome_uncertain");
                error!(
                    parent: &span,
                    error_kind = "outcome_uncertain",
                    error = %diagnostic_chain(error),
                    "reconciliation outcome is uncertain"
                );
            }
            Err(error) => {
                span.record("outcome", "failed");
                span.record("error_kind", "reconciliation");
                error!(
                    parent: &span,
                    error_kind = "reconciliation",
                    error = %diagnostic_chain(error),
                    "reconciliation failed"
                );
            }
        }
        result
    }

    async fn reconcile_operation(&self) -> Result<ReconcileOutcome, ModelLifecycleError> {
        let _reconciliation = self.reconciliation.lock().await;
        let result = async {
            self.pin_withheld_engines().await?;
            // A shut-down realizer starts no further work, such as a build or a workload.
            if self.shutdown.is_cancelled() {
                return Ok(ReconcileOutcome::Settled);
            }
            self.initialize_missing_current_records().await?;
            let previously_realized_deployments = self
                .state
                .snapshot()
                .map_err(current_error)?
                .model_deployments
                .into_iter()
                .filter_map(|record| {
                    record
                        .state
                        .as_ref()
                        .is_some_and(previously_realized)
                        .then_some(record.model_deployment_id)
                })
                .collect::<BTreeSet<_>>();
            let preparations = self.prepare_model_artifacts().await?;
            self.reconcile_once(&preparations, &previously_realized_deployments)
                .await
        }
        .await;
        if !matches!(
            &result,
            Err(ModelLifecycleError::Runtime(
                crate::dispatch::model::RuntimeTargetError::StaleCompletion
            ))
        ) && result.is_err()
        {
            self.serving_targets_publisher.withdraw_all();
        }
        result
    }

    async fn initialize_missing_current_records(&self) -> Result<(), ModelLifecycleError> {
        let operation = self.operation.lock().await;
        let site =
            site_with_deployments(self.desired.as_ref(), &self.runtimes).map_err(desired_error)?;
        let snapshot = self.state.snapshot().map_err(current_error)?;
        let mut missing_operations = BTreeMap::new();
        for deployment in &site.model_deployments {
            // A teardown whose cleanup is already confirmed needs no operational record; it
            // would only be recreated and removed again on every pass.
            if snapshot
                .model_deployments
                .iter()
                .any(|record| record.model_deployment_id == deployment.model_deployment_id)
                || self.results.cleanup_confirmed(deployment)?
            {
                continue;
            }
            let operation = self.capture_operation(
                deployment,
                LifecycleOperationAttempt::Runtime {
                    reconcile_generation: deployment.lifecycle_generation,
                },
            )?;
            missing_operations.insert(deployment.model_deployment_id.clone(), operation);
        }
        if missing_operations.is_empty() {
            return Ok(());
        }
        drop(operation);

        let observations = self.runtimes.discover_workloads().await?;
        let _operation = self.operation.lock().await;
        let site =
            site_with_deployments(self.desired.as_ref(), &self.runtimes).map_err(desired_error)?;
        validate_observations(&site, &self.runtimes, &observations)?;
        let snapshot = self.state.snapshot().map_err(current_error)?;
        let missing = crate::model::realizer::construction::missing_current_records(
            &site,
            &snapshot.model_deployments,
            &observations,
            &self.artifacts,
        )?;
        for record in missing
            .into_iter()
            .filter(|record| missing_operations.contains_key(&record.model_deployment_id))
        {
            let desired = site
                .model_deployments
                .iter()
                .find(|deployment| deployment.model_deployment_id == record.model_deployment_id)
                .expect("missing current record belongs to projected desired input");
            let operation = missing_operations
                .get(&record.model_deployment_id)
                .ok_or_else(|| configuration("missing state belongs to changed desired input"))?;
            let initialized = self.commit_operation(operation, || {
                if self
                    .state
                    .snapshot()
                    .map_err(current_error)?
                    .model_deployments
                    .iter()
                    .any(|existing| existing.model_deployment_id == record.model_deployment_id)
                {
                    return Ok(false);
                }
                self.state
                    .upsert(record, None)
                    .map(|_| true)
                    .map_err(current_error)
            })??;
            if initialized {
                info!(
                    event_kind = "model_current_state_initialized",
                    deployment_id = %desired.model_deployment_id,
                    lifecycle_generation = desired.lifecycle_generation,
                    "model realizer initialized missing operational state"
                );
            }
        }
        Ok(())
    }

    /// Prepares the artifacts of every declared deployment that may run, at most a few at a time,
    /// and returns the preparations that completed for the current declaration. Progress is
    /// written as it is observed, and a failure cancels the preparations still running before the
    /// pass reports it.
    async fn prepare_model_artifacts(
        &self,
    ) -> Result<BTreeMap<String, PreparedDeployment>, ModelLifecycleError> {
        let site = {
            let _operation = self.operation.lock().await;
            site_with_deployments(self.desired.as_ref(), &self.runtimes).map_err(desired_error)?
        };
        self.sync_preparation_gates(&site.model_deployments)?;
        let mut run = PreparationRun::new(&self.wakeup);
        self.run_model_preparations(&mut run, &site).await?;
        self.settle_unfinished_downloads(&mut run).await?;
        self.drain_engine_acquisitions(&mut run).await?;
        run.release().await
    }

    /// Starts model preparations as slots free up and settles each as it finishes, writing due
    /// progress and following intent changes meanwhile. No preparation starts after a failure.
    async fn run_model_preparations(
        &self,
        run: &mut PreparationRun<'_>,
        site: &dotcore_proto::dotcore::site::v1::Site,
    ) -> Result<(), ModelLifecycleError> {
        const MAX_CONCURRENT_DEPLOYMENT_PREPARATIONS: usize = 2;

        let mut planned = site.model_deployments.iter();
        let mut planning_complete = false;
        while !planning_complete || !run.model_tasks.is_empty() {
            while run.first_error.is_none()
                && run.model_tasks.len() < MAX_CONCURRENT_DEPLOYMENT_PREPARATIONS
                && !planning_complete
            {
                let Some(desired) = planned.next() else {
                    planning_complete = true;
                    break;
                };
                self.start_model_preparation(run, site, desired).await?;
            }

            if run.model_tasks.is_empty() {
                break;
            }
            let now = self.clock.now();
            let next_progress_write = run
                .progress_publications
                .values()
                .filter_map(|publication| publication.next_due_write(now))
                .min();
            let joined = tokio::select! {
                biased;
                joined = run.model_tasks.join_next() => joined,
                () = wait_for_progress_write(self.clock.as_ref(), next_progress_write) => {
                    collect_observed_download_progress(&mut run.progress_publications);
                    self.flush_due_download_progress(
                        &mut run.progress_publications,
                        &run.active_operations,
                    ).await?;
                    continue;
                }
                () = run.progress_notification.notified() => {
                    collect_observed_download_progress(&mut run.progress_publications);
                    self.flush_due_download_progress(
                        &mut run.progress_publications,
                        &run.active_operations,
                    ).await?;
                    continue;
                }
                () = run.wakeup.notified() => {
                    self.sync_input_preparation_gates().await?;
                    continue;
                }
            };
            let Some(joined) = joined else {
                break;
            };
            self.finish_model_preparation(run, joined).await?;
        }
        Ok(())
    }

    /// Plans `desired`'s preparation and, when it goes ahead, captures its operation and spawns
    /// the task that prepares its model files on the host or its realization on the runtime.
    async fn start_model_preparation(
        &self,
        run: &mut PreparationRun<'_>,
        site: &dotcore_proto::dotcore::site::v1::Site,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    ) -> Result<(), ModelLifecycleError> {
        let Some((deployment_id, resolved, requirements, lease, entry)) =
            self.plan_preparation(site, desired).await?
        else {
            return Ok(());
        };
        let ticket = lease.ticket();
        let quiet_revalidation = entry.previously_prepared(&ticket);
        run.active_entries.push(Arc::clone(&entry));
        if !self
            .invalidate_stale_download_state(&deployment_id, &ticket)
            .await?
        {
            return Ok(());
        }
        let operation = {
            let _transition = entry.transition().await;
            let _controller_operation = self.operation.lock().await;
            self.capture_operation(
                &ticket.declaration,
                LifecycleOperationAttempt::Preparation {
                    incarnation: ticket.incarnation,
                    generation: ticket.generation,
                },
            )?
        };
        let cancellation = lease.cancellation();
        run.active_leases.insert(deployment_id.clone(), lease);
        run.active_operations
            .insert(deployment_id.clone(), operation);
        let mut publication = DownloadProgressPublication::new(
            ticket.clone(),
            download_progress_kind(requirements),
            self.timing,
        );
        publication.quiet_revalidation = quiet_revalidation;
        let artifact_progress = publication.observer(run.progress_notification.clone());
        let artifact_stage = publication.stage_observer(run.progress_notification.clone());
        let artifact_verification =
            publication.verification_observer(run.progress_notification.clone());
        let startup_progress = publication.runtime_observer(run.progress_notification.clone());
        run.progress_publications
            .insert(deployment_id.clone(), publication);
        let artifacts = self.downloads.for_assignment(
            self.artifacts.clone(),
            deployment_id.clone(),
            desired.lifecycle_generation,
        );
        let preparation_output = self
            .preparation_logs
            .output(PreparationOwner::Model, &deployment_id);
        run.attempt_outputs
            .insert(deployment_id.clone(), preparation_output.clone());
        let runtimes = self.runtimes.clone();
        let execution_target_id = desired
            .placement
            .as_ref()
            .ok_or_else(|| configuration("local model deployment has no exact placement"))?
            .execution_target_id
            .clone();
        let startup_request = WorkloadStartupRequest {
            owner_id: deployment_id.clone(),
            provenance: WorkloadRealizationProvenance::FirstActivation,
        };
        let parent = Span::current();
        run.model_tasks.spawn(
            async move {
                let result = match requirements.host_mounts {
                    WorkloadAssetMaterialization::Physical => artifacts
                        .prepare_model(
                            &resolved.artifacts,
                            &cancellation,
                            Some(artifact_progress),
                            Some(artifact_stage),
                            Some(artifact_verification),
                            &preparation_output,
                        )
                        .await
                        .map(|prepared| ModelPreparationResult::Physical {
                            prepared,
                            prepare_engine: requirements.executable_artifact
                                == WorkloadAssetMaterialization::Physical,
                        })
                        .map_err(ModelPreparationError::Artifact),
                    WorkloadAssetMaterialization::ReferenceOnly => runtimes
                        .prepare_realization(
                            &execution_target_id,
                            &startup_request,
                            cancellation,
                            Some(startup_progress),
                        )
                        .await
                        .map(|()| ModelPreparationResult::ReferenceOnly)
                        .map_err(ModelPreparationError::Runtime),
                };
                (deployment_id, resolved, ticket, result)
            }
            .instrument(parent),
        );
        Ok(())
    }

    /// Settles one finished model preparation: a cancelled one clears its progress, a failed one
    /// cancels every other preparation of the pass, and a completed one commits its artifacts or
    /// goes on to acquire its engine.
    async fn finish_model_preparation(
        &self,
        run: &mut PreparationRun<'_>,
        joined: Result<ModelPreparationOutput, tokio::task::JoinError>,
    ) -> Result<(), ModelLifecycleError> {
        match joined {
            Err(error) => {
                run.first_error = Some(ModelLifecycleError::Task(error));
                cancel_active_preparations(&run.active_entries);
            }
            Ok((
                deployment_id,
                resolved,
                ticket,
                Err(ModelPreparationError::Artifact(ArtifactCacheError::Cancelled)),
            )) => {
                let operation = run
                    .active_operations
                    .get(&deployment_id)
                    .expect("active preparation operation");
                let downloaded = self
                    .finish_download_progress(
                        &deployment_id,
                        &mut run.progress_publications,
                        operation,
                    )
                    .await?;
                run.active_leases.remove(&deployment_id);
                self.invalidate_stale_download_state_fenced(&deployment_id, &ticket, operation)
                    .await?;
                if downloaded {
                    debug!(event_kind = "model_artifact_download_cancelled", deployment_id = %deployment_id, "model artifact download cancelled");
                }
                drop((resolved, ticket));
            }
            Ok((
                deployment_id,
                resolved,
                ticket,
                Err(ModelPreparationError::Runtime(
                    crate::dispatch::model::RuntimeTargetError::Adapter { source, .. },
                )),
            )) if source.is_preparation_cancelled() => {
                let operation = run
                    .active_operations
                    .get(&deployment_id)
                    .expect("active preparation operation");
                let downloaded = self
                    .finish_download_progress(
                        &deployment_id,
                        &mut run.progress_publications,
                        operation,
                    )
                    .await?;
                run.active_leases.remove(&deployment_id);
                self.invalidate_stale_download_state_fenced(&deployment_id, &ticket, operation)
                    .await?;
                if downloaded {
                    debug!(event_kind = "model_runtime_preparation_cancelled", deployment_id = %deployment_id, "Runtime realization preparation cancelled");
                }
                drop((resolved, ticket));
            }
            Ok((deployment_id, _resolved, ticket, Err(error))) => {
                let operation = run
                    .active_operations
                    .get(&deployment_id)
                    .expect("active preparation operation");
                self.finish_download_progress(
                    &deployment_id,
                    &mut run.progress_publications,
                    operation,
                )
                .await?;
                run.failed_downloads.push((deployment_id.clone(), ticket));
                match error {
                    ModelPreparationError::Artifact(error) => {
                        warn!(event_kind = "model_artifact_download_failed", deployment_id = %deployment_id, error = %error, "model artifact preparation failed");
                        run.first_error = Some(ModelLifecycleError::Artifact(error));
                    }
                    ModelPreparationError::Runtime(error) => {
                        warn!(event_kind = "model_runtime_preparation_failed", deployment_id = %deployment_id, error = %error, "Runtime realization preparation failed");
                        run.first_error = Some(ModelLifecycleError::Runtime(error));
                    }
                }
                cancel_active_preparations(&run.active_entries);
            }
            Ok((deployment_id, resolved, ticket, Ok(prepared))) => {
                let operation = run
                    .active_operations
                    .get(&deployment_id)
                    .expect("active preparation operation")
                    .clone();
                let downloaded = self
                    .finish_download_progress(
                        &deployment_id,
                        &mut run.progress_publications,
                        &operation,
                    )
                    .await?;
                if downloaded {
                    info!(event_kind = "model_preparation_progress_completed", deployment_id = %deployment_id, "model preparation progress completed");
                }
                match prepared {
                    ModelPreparationResult::Physical {
                        prepared,
                        prepare_engine,
                    } => {
                        let completed = CompletedModelPreparation {
                            deployment_id,
                            resolved,
                            ticket,
                            operation,
                            prepared,
                            downloaded,
                        };
                        if prepare_engine {
                            self.start_engine_acquisition(run, completed).await?;
                        } else {
                            self.commit_virtualized_preparation(run, completed).await?;
                        }
                    }
                    ModelPreparationResult::ReferenceOnly => {
                        self.finish_virtualized_realization_preparation(
                            &deployment_id,
                            &ticket,
                            &operation,
                        )
                        .await?;
                        run.active_leases.remove(&deployment_id);
                    }
                }
            }
        }
        Ok(())
    }

    /// Commits model files a runtime realizes without a separate engine: the deployment is
    /// recorded prepared and its artifacts kept for the pass, if its preparation is still current.
    async fn commit_virtualized_preparation(
        &self,
        run: &mut PreparationRun<'_>,
        completed: CompletedModelPreparation,
    ) -> Result<(), ModelLifecycleError> {
        let CompletedModelPreparation {
            deployment_id,
            ticket,
            operation,
            prepared,
            ..
        } = completed;
        if self
            .finish_virtualized_realization_preparation(&deployment_id, &ticket, &operation)
            .await?
        {
            let preparations = &mut run.preparations;
            self.commit_preparation_if_current(&deployment_id, &ticket, &operation, || {
                ticket.entry.mark_prepared(&ticket);
                let mut prepared = prepared;
                prepared.replaced = ticket.entry.pending_replacement(prepared.replaced);
                preparations.insert(deployment_id.clone(), PreparedDeployment { prepared });
            })
            .await?;
        }
        run.active_leases.remove(&deployment_id);
        Ok(())
    }

    /// Records that the deployment's engine is being acquired and spawns the task that acquires
    /// it; a deployment whose preparation is no longer current releases its lease instead.
    async fn start_engine_acquisition(
        &self,
        run: &mut PreparationRun<'_>,
        completed: CompletedModelPreparation,
    ) -> Result<(), ModelLifecycleError> {
        let CompletedModelPreparation {
            deployment_id,
            resolved,
            ticket,
            operation,
            prepared,
            downloaded,
        } = completed;
        let quiet_revalidation =
            ticket.entry.previously_prepared(&ticket) && !downloaded && !prepared.replaced;
        let Some(announce) = self
            .begin_engine_acquisition(&deployment_id, &ticket, &operation, quiet_revalidation)
            .await?
        else {
            run.active_leases.remove(&deployment_id);
            return Ok(());
        };
        if announce {
            debug!(
                event_kind = "model_preparation_complete",
                deployment_id = %deployment_id,
                stage = "artifact_prepared",
                "model artifacts prepared; acquiring engine image",
            );
        }
        let cancellation = run
            .active_leases
            .get(&deployment_id)
            .expect("active preparation lease")
            .cancellation();
        let artifacts = self.artifacts.clone();
        let preparation_output = run
            .attempt_outputs
            .remove(&deployment_id)
            .unwrap_or_else(|| {
                self.preparation_logs
                    .output(PreparationOwner::Model, &deployment_id)
            });
        let parent = Span::current();
        run.acquisition_tasks.spawn(
            async move {
                let result = artifacts
                    .prepare_engine(
                        &resolved.engine.preparation(),
                        cancellation,
                        &preparation_output,
                    )
                    .await;
                (deployment_id, ticket, prepared, announce, result)
            }
            .instrument(parent),
        );
        Ok(())
    }

    /// Clears the progress of every download that didn't complete, once no model preparation
    /// runs, so no record keeps showing a transfer that stopped.
    async fn settle_unfinished_downloads(
        &self,
        run: &mut PreparationRun<'_>,
    ) -> Result<(), ModelLifecycleError> {
        for (deployment_id, publication) in &run.progress_publications {
            run.active_leases.remove(deployment_id);
            let operation = run
                .active_operations
                .get(deployment_id)
                .expect("active preparation operation");
            self.invalidate_stale_download_state_fenced(
                deployment_id,
                &publication.ticket,
                operation,
            )
            .await?;
        }
        run.progress_publications.clear();
        for (deployment_id, ticket) in std::mem::take(&mut run.failed_downloads) {
            run.active_leases.remove(&deployment_id);
            let operation = run
                .active_operations
                .get(&deployment_id)
                .expect("active preparation operation");
            self.invalidate_stale_download_state_fenced(&deployment_id, &ticket, operation)
                .await?;
        }
        Ok(())
    }

    /// Waits for every engine acquisition of the pass and commits each result, following intent
    /// changes meanwhile.
    async fn drain_engine_acquisitions(
        &self,
        run: &mut PreparationRun<'_>,
    ) -> Result<(), ModelLifecycleError> {
        loop {
            let joined = tokio::select! {
                joined = run.acquisition_tasks.join_next() => joined,
                () = run.wakeup.notified() => {
                    self.sync_input_preparation_gates().await?;
                    continue;
                }
            };
            let Some(joined) = joined else {
                break;
            };
            match joined {
                Err(error) => {
                    run.first_error
                        .get_or_insert(ModelLifecycleError::Task(error));
                    cancel_active_preparations(&run.active_entries);
                }
                Ok((deployment_id, ticket, prepared, announce, result)) => {
                    let operation = run
                        .active_operations
                        .get(&deployment_id)
                        .expect("active preparation operation")
                        .clone();
                    self.commit_engine_acquisition(
                        &mut run.preparations,
                        EngineAcquisitionCommit {
                            deployment_id: &deployment_id,
                            ticket: &ticket,
                            operation: &operation,
                            prepared,
                            announce,
                            result,
                        },
                    )
                    .await?;
                    run.active_leases.remove(&deployment_id);
                }
            }
        }
        Ok(())
    }

    /// Re-reads the input after a change notification during preparation and closes the
    /// preparation of every deployment it no longer wants present. The pass that follows
    /// preparation reconciles the change itself.
    async fn sync_input_preparation_gates(&self) -> Result<(), ModelLifecycleError> {
        let site = {
            let _operation = self.operation.lock().await;
            site_with_deployments(self.desired.as_ref(), &self.runtimes).map_err(desired_error)?
        };
        self.sync_preparation_gates(&site.model_deployments)
    }

    /// Keeps each deployment's preparation gate in step with its intent: a pause or teardown
    /// cancels the active preparation and fences its result, and Present intent admits a fresh one.
    fn sync_preparation_gates(
        &self,
        deployments: &[dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration],
    ) -> Result<(), ModelLifecycleError> {
        for deployment in deployments {
            let entry = self.preparations.entry(&deployment.model_deployment_id);
            match crate::model::deployment_state::desired_state(deployment)? {
                dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState::Present => {
                    entry.reopen();
                }
                _ => entry.withdraw(),
            }
        }
        Ok(())
    }

    async fn plan_preparation(
        &self,
        site: &dotcore_proto::dotcore::site::v1::Site,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    ) -> Result<
        Option<(
            String,
            ResolvedModelLaunch,
            dotcore_runtime::WorkloadMaterializationRequirements,
            PreparationLease,
            Arc<PreparationEntry>,
        )>,
        ModelLifecycleError,
    > {
        let record = self
            .state
            .snapshot()
            .map_err(current_error)?
            .model_deployments
            .into_iter()
            .find(|record| record.model_deployment_id == desired.model_deployment_id);
        if preparation_plan(desired, record.as_ref())? == PreparationPlan::Skip {
            return Ok(None);
        }
        let selected_target = selected_target(site, desired)?;
        let requirements = self.runtimes.materialization_requirements(
            &desired
                .placement
                .as_ref()
                .ok_or_else(|| configuration("local model deployment has no exact placement"))?
                .execution_target_id,
        )?;
        let resolved = resolved_launch(desired)?;
        // The present reconcile records the mismatch, under the deployment's runtime permit.
        if self
            .target_capability_mismatch(selected_target, &resolved)
            .await?
            .is_some()
        {
            return Ok(None);
        }
        let deployment_id = desired.model_deployment_id.clone();
        let entry = self.preparations.entry(&deployment_id);
        let _transition = entry.transition().await;
        let _operation = self.operation.lock().await;
        let current = self
            .desired
            .model_deployments()
            .map_err(desired_error)?
            .into_iter()
            .find(|candidate| candidate.model_deployment_id == deployment_id);
        if current.as_ref() != Some(desired)
            || current.as_ref().is_none_or(|candidate| {
                !crate::model::deployment_state::desired_state(candidate).is_ok_and(|state| {
                    state == dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState::Present
                })
            })
        {
            return Ok(None);
        }
        let Some(lease) = entry.register(desired.clone()) else {
            return Ok(None);
        };
        let existing = self
            .state
            .snapshot()
            .map_err(current_error)?
            .model_deployments
            .into_iter()
            .find(|record| record.model_deployment_id == deployment_id);
        match startup_admission(requirements.host_mounts, desired, existing.as_ref(), now()) {
            StartupAdmission::NotNeeded => {}
            StartupAdmission::Admit(write) => {
                self.state
                    .upsert(write.record, Some(write.expected_revision))
                    .map_err(current_error)?;
            }
            StartupAdmission::Skip => return Ok(None),
        }
        Ok(Some((deployment_id, resolved, requirements, lease, entry)))
    }

    async fn invalidate_stale_download_state(
        &self,
        deployment_id: &str,
        ticket: &PreparationTicket,
    ) -> Result<bool, ModelLifecycleError> {
        self.update_preparation_state_if(deployment_id, ticket, checking_model_artifacts_state)
            .await
    }

    async fn invalidate_stale_download_state_fenced(
        &self,
        deployment_id: &str,
        ticket: &PreparationTicket,
        operation: &LifecycleOperationToken,
    ) -> Result<bool, ModelLifecycleError> {
        self.update_preparation_state_if_inner(
            deployment_id,
            ticket,
            Some(operation),
            checking_model_artifacts_state,
        )
        .await
    }

    async fn flush_due_download_progress(
        &self,
        publications: &mut BTreeMap<String, DownloadProgressPublication>,
        operations: &BTreeMap<String, LifecycleOperationToken>,
    ) -> Result<(), ModelLifecycleError> {
        let now = self.clock.now();
        let due = publications
            .iter()
            .filter(|(_, publication)| publication.write_is_due(now))
            .map(|(deployment_id, _)| deployment_id.clone())
            .collect::<Vec<_>>();
        for deployment_id in due {
            let operation = operations
                .get(&deployment_id)
                .expect("active preparation operation");
            self.persist_artifact_stages(&deployment_id, publications, operation)
                .await?;
            self.persist_download_progress(&deployment_id, publications, operation, false)
                .await?;
        }
        Ok(())
    }

    async fn finish_download_progress(
        &self,
        deployment_id: &str,
        publications: &mut BTreeMap<String, DownloadProgressPublication>,
        operation: &LifecycleOperationToken,
    ) -> Result<bool, ModelLifecycleError> {
        collect_observed_download_progress(publications);
        self.persist_artifact_stages(deployment_id, publications, operation)
            .await?;
        self.persist_download_progress(deployment_id, publications, operation, true)
            .await?;
        let downloaded = publications
            .remove(deployment_id)
            .is_some_and(|publication| publication.latest.is_some());
        Ok(downloaded)
    }

    async fn persist_artifact_stages(
        &self,
        deployment_id: &str,
        publications: &mut BTreeMap<String, DownloadProgressPublication>,
        operation: &LifecycleOperationToken,
    ) -> Result<(), ModelLifecycleError> {
        while let Some(observed) = publications
            .get_mut(deployment_id)
            .and_then(|publication| publication.pending_stages.pop_front())
        {
            let active =
                observed.progress_before.is_some() || observed.stage == ModelArtifactStage::Publish;
            if let Some(progress) = observed.progress_before
                && let Some(publication) = publications.get_mut(deployment_id)
            {
                publication.latest = Some(progress);
            }
            self.persist_download_progress(deployment_id, publications, operation, true)
                .await?;
            let ticket = match publications.get(deployment_id) {
                Some(publication) => publication.ticket.clone(),
                None => return Ok(()),
            };
            let stage = observed.stage;
            let quiet = publications
                .get_mut(deployment_id)
                .is_some_and(|publication| {
                    if active {
                        publication.quiet_revalidation = false;
                    }
                    publication.quiet_revalidation
                });
            if quiet
                && matches!(
                    stage,
                    ModelArtifactStage::Verify | ModelArtifactStage::Reuse
                )
            {
                continue;
            }
            let mut changed = false;
            let current = self
                .update_preparation_state_if_inner(
                    deployment_id,
                    &ticket,
                    Some(operation),
                    |previous| {
                        let next = crate::model::deployment_state::artifact_preparation_stage_state(
                            previous, stage,
                        );
                        changed = next.is_some();
                        next
                    },
                )
                .await?;
            if current && changed {
                info!(
                    event_kind = "model_preparation_stage",
                    deployment_id = %deployment_id,
                    stage = stage.as_str(),
                    "model artifact preparation stage changed",
                );
            }
        }
        if let Some(publication) = publications.get_mut(deployment_id)
            && let Some(progress) = publication.pending_trailing.take()
        {
            publication.latest = Some(progress);
        }
        Ok(())
    }

    async fn persist_download_progress(
        &self,
        deployment_id: &str,
        publications: &mut BTreeMap<String, DownloadProgressPublication>,
        operation: &LifecycleOperationToken,
        force: bool,
    ) -> Result<(), ModelLifecycleError> {
        let now = self.clock.now();
        let Some((ticket, observed, kind, first)) =
            publications.get(deployment_id).and_then(|publication| {
                publication
                    .pending_write(now, force)
                    .map(|(ticket, progress)| {
                        (
                            ticket,
                            progress,
                            publication.kind,
                            publication.persisted.is_none(),
                        )
                    })
            })
        else {
            return Ok(());
        };
        let progress = observed.progress.clone();
        let current = self
            .update_preparation_state_if_inner(
                deployment_id,
                &ticket,
                Some(operation),
                |previous| match (kind, observed.verification) {
                    (DownloadProgressKind::Artifact, true) => {
                        verification_progress_state(previous, progress.clone())
                    }
                    (DownloadProgressKind::Artifact, false) => {
                        Some(downloading_state(previous, progress.clone()))
                    }
                    (DownloadProgressKind::RuntimeStartup, _) => {
                        Some(runtime_startup_progress_state(
                            previous,
                            progress.clone(),
                            observed
                                .detail
                                .as_deref()
                                .unwrap_or("Preparing model realization"),
                        ))
                    }
                },
            )
            .await?;
        if current {
            if let Some(publication) = publications.get_mut(deployment_id) {
                publication.mark_persisted(observed, now);
            }
            if first {
                info!(event_kind = "model_preparation_progress_started", deployment_id = %deployment_id, "model preparation progress started");
            }
        } else {
            publications.remove(deployment_id);
        }
        Ok(())
    }

    async fn finish_virtualized_realization_preparation(
        &self,
        deployment_id: &str,
        ticket: &PreparationTicket,
        operation: &LifecycleOperationToken,
    ) -> Result<bool, ModelLifecycleError> {
        self.update_preparation_state_fenced(
            deployment_id,
            ticket,
            operation,
            realization_prepared_state,
        )
        .await
    }

    async fn begin_engine_acquisition(
        &self,
        deployment_id: &str,
        ticket: &PreparationTicket,
        operation: &LifecycleOperationToken,
        quiet_revalidation: bool,
    ) -> Result<Option<bool>, ModelLifecycleError> {
        let mut announced = false;
        let current = self
            .update_preparation_state_if_inner(deployment_id, ticket, Some(operation), |previous| {
                let next = if quiet_revalidation {
                    None
                } else {
                    crate::model::deployment_state::acquiring_engine_image_state(previous)
                };
                announced = next.is_some();
                next
            })
            .await?;
        Ok(current.then_some(announced))
    }

    async fn commit_engine_acquisition(
        &self,
        preparations: &mut BTreeMap<String, PreparedDeployment>,
        commit: EngineAcquisitionCommit<'_>,
    ) -> Result<(), ModelLifecycleError> {
        match commit.result {
            Ok(()) => {
                // The record keeps the acquisition message until its next write, which a Loading
                // observation skips, so clear it here. The guard leaves a Ready record alone
                // because preparation re-runs on every pass.
                if self
                    .update_preparation_state_if_inner(
                        commit.deployment_id,
                        commit.ticket,
                        Some(commit.operation),
                        crate::model::deployment_state::preparation_completed_state,
                    )
                    .await?
                    && self
                        .commit_preparation_if_current(
                            commit.deployment_id,
                            commit.ticket,
                            commit.operation,
                            || {
                                commit.ticket.entry.mark_prepared(commit.ticket);
                                let mut prepared = commit.prepared;
                                prepared.replaced =
                                    commit.ticket.entry.pending_replacement(prepared.replaced);
                                preparations.insert(
                                    commit.deployment_id.to_owned(),
                                    PreparedDeployment { prepared },
                                );
                            },
                        )
                        .await?
                {
                    if commit.announce {
                        info!(
                            event_kind = "model_preparation_ready",
                            deployment_id = %commit.deployment_id,
                            stage = "ready",
                            "model preparation complete",
                        );
                    }
                } else {
                    debug!(event_kind = "model_preparation_stale", deployment_id = %commit.deployment_id, "model preparation result ignored after desired-state change");
                }
            }
            Err(ArtifactPreparationError::OciPreparerNotConfigured) => {
                return Err(ModelLifecycleError::configuration(
                    "physical OCI model deployment requires image preparation",
                ));
            }
            Err(
                ArtifactPreparationError::Oci(dotcore_artifact::OciPreparationError::Cancelled)
                | ArtifactPreparationError::Nix(dotcore_artifact::NixPreparationError::Cancelled)
                | ArtifactPreparationError::DockerImage(
                    dotcore_artifact::DockerImagePreparationError::Cancelled
                    | dotcore_artifact::DockerImagePreparationError::Nix(
                        dotcore_artifact::NixPreparationError::Cancelled,
                    ),
                ),
            ) => {
                debug!(
                    event_kind = "model_preparation_cancelled",
                    deployment_id = %commit.deployment_id,
                    "model engine artifact preparation cancelled",
                );
            }
            Err(error) => {
                let output_tail = match &error {
                    ArtifactPreparationError::DockerImage(error) => error.output_tail(),
                    _ => None,
                };
                let diagnostics =
                    crate::model::deployment_state::engine_image_acquisition_diagnostics(
                        output_tail,
                    );
                self.update_preparation_state_fenced(
                    commit.deployment_id,
                    commit.ticket,
                    commit.operation,
                    |previous| {
                        crate::model::deployment_state::engine_image_acquisition_failed_state(
                            previous,
                            diagnostics,
                        )
                    },
                )
                .await?;
                warn!(event_kind = "model_preparation_failed", deployment_id = %commit.deployment_id, error_kind = "engine_image_acquisition", error = %error, "model engine artifact preparation failed");
            }
        }
        Ok(())
    }

    pub(super) fn capture_operation(
        &self,
        deployment: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        attempt: LifecycleOperationAttempt,
    ) -> Result<LifecycleOperationToken, ModelLifecycleError> {
        let assignment = self.desired.assignment(deployment).map_err(desired_error)?;
        self.runtimes
            .capture_operation(&assignment, attempt)
            .map_err(ModelLifecycleError::Runtime)
    }

    pub(super) fn commit_operation<T>(
        &self,
        token: &LifecycleOperationToken,
        commit: impl FnOnce() -> T,
    ) -> Result<T, ModelLifecycleError> {
        self.runtimes
            .commit_operation(token, commit)
            .map_err(ModelLifecycleError::Runtime)
    }

    fn commit_status_operation<T>(
        &self,
        token: &LifecycleOperationToken,
        binding: Option<&crate::inference::EngineBinding>,
        commit: impl FnOnce() -> T,
    ) -> Result<T, ModelLifecycleError> {
        match self.commit_operation(token, commit) {
            Ok(value) => Ok(value),
            Err(error) => {
                if let Some(binding) = binding {
                    self.engine_integrations.retire_inactive_binding(binding);
                }
                Err(error)
            }
        }
    }

    pub(super) fn authorize_deployment_action(
        &self,
        deployment: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    ) -> Result<RuntimeActionPermit, ModelLifecycleError> {
        self.runtimes
            .authorize_deployment_action(deployment)
            .map_err(|error| {
                self.serving_targets_publisher
                    .withdraw_deployment(&ModelDeploymentId(
                        deployment.model_deployment_id.clone(),
                    ));
                self.engine_integrations
                    .retire_inactive_deployment(&deployment.model_deployment_id);
                ModelLifecycleError::Runtime(error)
            })
    }

    fn preparation_is_current(
        &self,
        deployment_id: &str,
        ticket: &PreparationTicket,
    ) -> Result<bool, ModelLifecycleError> {
        let current = self
            .desired
            .model_deployments()
            .map_err(desired_error)?
            .into_iter()
            .find(|candidate| candidate.model_deployment_id == deployment_id);
        Ok(self
            .preparations
            .is_current(deployment_id, ticket.incarnation)
            && ticket.entry.accepts(ticket)
            && current.as_ref() == Some(&ticket.declaration)
            && current.as_ref().is_some_and(|candidate| {
                crate::model::deployment_state::desired_state(candidate).is_ok_and(|state| {
                    state == dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState::Present
                })
            }))
    }

    async fn commit_preparation_if_current<T>(
        &self,
        deployment_id: &str,
        ticket: &PreparationTicket,
        operation: &LifecycleOperationToken,
        commit: impl FnOnce() -> T,
    ) -> Result<bool, ModelLifecycleError> {
        let _transition = ticket.entry.transition().await;
        let _controller_operation = self.operation.lock().await;
        if !self.preparation_is_current(deployment_id, ticket)? {
            return Ok(false);
        }
        self.commit_operation(operation, commit)?;
        Ok(true)
    }

    async fn update_preparation_state_fenced(
        &self,
        deployment_id: &str,
        ticket: &PreparationTicket,
        operation: &LifecycleOperationToken,
        next: impl FnOnce(
            Option<&dotcore_proto::dotcore::model::v1::ModelDeploymentState>,
        ) -> dotcore_proto::dotcore::model::v1::ModelDeploymentState,
    ) -> Result<bool, ModelLifecycleError> {
        self.update_preparation_state_if_inner(deployment_id, ticket, Some(operation), |previous| {
            Some(next(previous))
        })
        .await
    }

    async fn update_preparation_state_if(
        &self,
        deployment_id: &str,
        ticket: &PreparationTicket,
        next: impl FnOnce(
            Option<&dotcore_proto::dotcore::model::v1::ModelDeploymentState>,
        ) -> Option<dotcore_proto::dotcore::model::v1::ModelDeploymentState>,
    ) -> Result<bool, ModelLifecycleError> {
        self.update_preparation_state_if_inner(deployment_id, ticket, None, next)
            .await
    }

    async fn update_preparation_state_if_inner(
        &self,
        deployment_id: &str,
        ticket: &PreparationTicket,
        operation: Option<&LifecycleOperationToken>,
        next: impl FnOnce(
            Option<&dotcore_proto::dotcore::model::v1::ModelDeploymentState>,
        ) -> Option<dotcore_proto::dotcore::model::v1::ModelDeploymentState>,
    ) -> Result<bool, ModelLifecycleError> {
        let _transition = ticket.entry.transition().await;
        let _controller_operation = self.operation.lock().await;
        if !self.preparation_is_current(deployment_id, ticket)? {
            return Ok(false);
        }
        let update = || {
            let snapshot = self.state.snapshot().map_err(current_error)?;
            let existing = snapshot
                .model_deployments
                .into_iter()
                .find(|record| record.model_deployment_id == deployment_id);
            let Some(state) =
                next(generation_state(existing.as_ref(), &ticket.declaration).as_ref())
            else {
                return Ok(());
            };
            self.state
                .upsert(
                    dotcore_proto::dotcore::model::v1::CurrentModelDeployment {
                        model_deployment_id: deployment_id.to_owned(),
                        reconciled_lifecycle_generation: Some(
                            ticket.declaration.lifecycle_generation,
                        ),
                        record_revision: 0,
                        recovery_barrier: None,
                        state: Some(state),
                        workload_process: ModelWorkloadProcess::Unspecified as i32,
                    },
                    existing.map(|record| record.record_revision),
                )
                .map(|_| ())
                .map_err(current_error)
        };
        match operation {
            Some(operation) => self.commit_operation(operation, update)??,
            None => {
                let _permit = self.authorize_deployment_action(&ticket.declaration)?;
                update()?;
            }
        }
        Ok(true)
    }

    /// Runs one reconcile pass over the node's declared deployments: withdraws the serving targets
    /// it may replace or doesn't serve, reconciles each deployment, removes orphaned workloads and
    /// publishes the targets that became ready. Reports whether any deployment awaits another pass.
    async fn reconcile_once(
        &self,
        preparations: &BTreeMap<String, PreparedDeployment>,
        previously_realized_deployments: &BTreeSet<String>,
    ) -> Result<ReconcileOutcome, ModelLifecycleError> {
        let PassSnapshot {
            site,
            current,
            mut observations,
            orphans,
        } = self.pass_snapshot().await?;
        // The snapshot holds every discovered workload, so this replaces what status reports read.
        self.workload_processes.observe(
            observations
                .values()
                .chain(orphans.values())
                .map(|target| &target.observation),
        );
        if let Some(attribution) = &self.accelerator_attribution {
            let declared = observations
                .iter()
                .map(|(deployment_id, target)| (deployment_id.as_str(), true, &target.observation));
            let orphaned = orphans
                .iter()
                .map(|(owner_id, target)| (owner_id.as_str(), false, &target.observation));
            attribution.engines_discovered(declared.chain(orphaned));
        }
        self.crashes.retain(
            &site
                .model_deployments
                .iter()
                .map(|desired| desired.model_deployment_id.as_str())
                .collect(),
        );
        // Revoke leases for stale targets before runtime mutations can replace their workloads.
        let unserved = self
            .retain_ready_serving_targets(&site, &current, &observations, preparations)
            .await?;
        let mut pending = false;
        let mut ready_targets = Vec::new();
        for desired in &site.model_deployments {
            let outcome = self
                .reconcile_deployment(
                    &site,
                    desired,
                    &current,
                    &mut observations,
                    preparations,
                    previously_realized_deployments,
                )
                .await?;
            pending |= outcome.pending;
            ready_targets.extend(outcome.ready);
        }
        pending |= self.remove_orphans(orphans).await?;
        self.publish_ready_serving_targets(&site, ready_targets, &unserved)
            .await?;
        Ok(if pending {
            ReconcileOutcome::Pending
        } else {
            ReconcileOutcome::Settled
        })
    }

    /// Reads what the pass works from: the declared site, each declared deployment's observed
    /// workload, the owned workloads no declared deployment claims, and the retained records.
    async fn pass_snapshot(&self) -> Result<PassSnapshot, ModelLifecycleError> {
        let site =
            site_with_deployments(self.desired.as_ref(), &self.runtimes).map_err(desired_error)?;
        let observations = self.runtimes.discover_workloads().await?;
        validate_observations(&site, &self.runtimes, &observations)?;
        let mut observations = observations
            .into_iter()
            .filter_map(|target| {
                let deployment_id = observation_identity(&target.observation)
                    .map(|identity| identity.correlation.owner_id.clone());
                deployment_id.map(|deployment_id| (deployment_id, target))
            })
            .collect::<BTreeMap<_, _>>();
        let current = self
            .state
            .snapshot()
            .map_err(current_error)?
            .model_deployments
            .into_iter()
            .map(|record| (record.model_deployment_id.clone(), record))
            .collect::<BTreeMap<_, _>>();
        // Every deployment in this pass's snapshot claims its observation before any runtime call,
        // so a declaration that changes mid-pass is skipped rather than left behind as an orphan.
        let deployment_observations = site
            .model_deployments
            .iter()
            .filter_map(|desired| observations.remove_entry(&desired.model_deployment_id))
            .collect::<BTreeMap<_, _>>();
        Ok(PassSnapshot {
            site,
            current,
            observations: deployment_observations,
            orphans: observations,
        })
    }

    /// Reconciles one declared deployment while its declaration is still current: its lifecycle
    /// gate decides, and each outcome's effect runs under the deployment's runtime permit.
    async fn reconcile_deployment<'a>(
        &self,
        site: &'a dotcore_proto::dotcore::site::v1::Site,
        desired: &'a dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        current: &BTreeMap<String, CurrentModelDeployment>,
        observations: &mut BTreeMap<String, TargetObservation>,
        preparations: &BTreeMap<String, PreparedDeployment>,
        previously_realized_deployments: &BTreeSet<String>,
    ) -> Result<DeploymentOutcome<'a>, ModelLifecycleError> {
        let _transition = self
            .preparations
            .entry(&desired.model_deployment_id)
            .transition()
            .await;
        let operation = self.operation.lock().await;
        let declaration_is_current = self
            .desired
            .model_deployments()
            .map_err(desired_error)?
            .into_iter()
            .find(|candidate| candidate.model_deployment_id == desired.model_deployment_id)
            .as_ref()
            == Some(desired);
        drop(operation);
        if !declaration_is_current {
            return Ok(DeploymentOutcome::pending(true));
        }
        let _permit = self.authorize_deployment_action(desired)?;
        let observation = observations.remove(&desired.model_deployment_id);
        let current_record = match lifecycle_gate(
            desired,
            current.get(&desired.model_deployment_id),
            now(),
        )? {
            LifecycleGate::Absent => {
                let outcome = self.reconcile_absent(site, desired, observation).await?;
                return Ok(DeploymentOutcome::pending(matches!(
                    outcome,
                    ReconcileOutcome::Pending
                )));
            }
            LifecycleGate::Paused => {
                let outcome = self.reconcile_paused(site, desired, observation).await?;
                return Ok(DeploymentOutcome::pending(matches!(
                    outcome,
                    ReconcileOutcome::Pending
                )));
            }
            LifecycleGate::RecoveryRequired { barrier } => {
                self.serving_targets_publisher
                    .withdraw_deployment(&ModelDeploymentId(desired.model_deployment_id.clone()));
                if let Some(barrier) = barrier {
                    self.state
                        .upsert(barrier.record, Some(barrier.expected_revision))
                        .map_err(current_error)?;
                }
                return Ok(DeploymentOutcome::pending(false));
            }
            LifecycleGate::AwaitingRecord => return Ok(DeploymentOutcome::pending(true)),
            LifecycleGate::Rebind {
                write,
                retained_generation,
                failed,
            } => {
                self.serving_targets_publisher
                    .withdraw_deployment(&ModelDeploymentId(desired.model_deployment_id.clone()));
                self.state
                    .upsert(write.record, Some(write.expected_revision))
                    .map_err(current_error)?;
                warn!(
                    event_kind = "model_lifecycle_generation_rebound",
                    deployment_id = %desired.model_deployment_id,
                    retained_generation = ?retained_generation,
                    declared_generation = desired.lifecycle_generation,
                    failed,
                    "retained lifecycle progress belongs to another generation and was rebound to the declared one",
                );
                return Ok(DeploymentOutcome::pending(!failed));
            }
            LifecycleGate::Failed => return Ok(DeploymentOutcome::pending(false)),
            LifecycleGate::RecoverResumeIntent(write) => {
                self.state
                    .upsert(write.record, Some(write.expected_revision))
                    .map_err(current_error)?;
                info!(
                    event_kind = "model_resume_intent_recovered",
                    deployment_id = %desired.model_deployment_id,
                    "persisted Resume activation before touching the retained workload",
                );
                return Ok(DeploymentOutcome::pending(true));
            }
            LifecycleGate::Realize(current_record) => current_record,
        };
        self.realize_deployment(
            site,
            desired,
            current_record,
            observation,
            preparations,
            previously_realized_deployments,
        )
        .await
    }

    /// Realizes a deployment the gate lets through: checks its target can run it, selects its
    /// artifacts, moves its workload as its transition decides and records what it observed. A
    /// definitive failure is recorded and stops retries; a transient one leaves it pending.
    async fn realize_deployment<'a>(
        &self,
        site: &'a dotcore_proto::dotcore::site::v1::Site,
        desired: &'a dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        current_record: &CurrentModelDeployment,
        observation: Option<TargetObservation>,
        preparations: &BTreeMap<String, PreparedDeployment>,
        previously_realized_deployments: &BTreeSet<String>,
    ) -> Result<DeploymentOutcome<'a>, ModelLifecycleError> {
        let target = selected_target(site, desired)?;
        let resolved = resolved_launch(desired)?;
        // Checked before artifact selection, since a mismatch is never prepared.
        if let Some(mismatch) = self.target_capability_mismatch(target, &resolved).await? {
            self.record_capability_mismatch(desired, &target.execution_target_id, &mismatch)?;
            self.serving_targets_publisher
                .withdraw_deployment(&ModelDeploymentId(desired.model_deployment_id.clone()));
            error!(
                event_kind = "model_target_capability_mismatch",
                deployment_id = %desired.model_deployment_id,
                execution_target_id = %target.execution_target_id,
                reason = %diagnostic_chain(&mismatch),
                "execution target cannot run the deployment; recorded Failed and stopped retrying",
            );
            return Ok(DeploymentOutcome::pending(false));
        }
        let Some((artifacts, artifacts_replaced)) = self.select_artifacts(
            target,
            &resolved,
            preparations,
            &desired.model_deployment_id,
        )?
        else {
            return Ok(DeploymentOutcome::pending(true));
        };
        let assignment = self.desired.assignment(desired).map_err(desired_error)?;
        let launch = super::launch::bound_launch(desired, target, &artifacts, Some(&assignment))?;
        let activation_state = current_record.state.as_ref();
        let previously_realized =
            previously_realized_deployments.contains(&desired.model_deployment_id);
        debug!(
            event_kind = "model_reconciliation_decision",
            deployment_id = %desired.model_deployment_id,
            reason = "desired_present",
            current_state = ?current_record.state.as_ref().and_then(|state| {
                ModelDeploymentStatus::try_from(state.status).ok()
            }),
            observation_present = observation.is_some(),
            artifacts_replaced,
            "model reconciliation selected runtime workload action",
        );
        // Runtime errors may quote the launch, so neither failure text nor logs show them
        // unredacted.
        let protected = protected_startup_values(&assignment, &launch.spec.environment);
        if let (Some(attribution), Some(observed)) = (&self.accelerator_attribution, &observation) {
            attribution.record_unusable_exit(&desired.model_deployment_id, &observed.observation);
        }
        let transition = workload_transition(WorkloadTransitionInput {
            observation,
            activation: activation_state,
            lifecycle_generation: desired.lifecycle_generation,
            workload_generation: launch.correlation.reconcile_generation,
            artifacts_replaced,
            previously_realized,
        });
        match self
            .transition_workload(
                desired,
                &assignment,
                target,
                &launch,
                transition,
                activation_state,
            )
            .await
        {
            Ok(Some(transitioned)) => {
                let result = match self
                    .record_workload_observation(
                        site,
                        desired,
                        target,
                        &launch,
                        transitioned.observation,
                        transitioned.crash,
                    )
                    .await
                {
                    Err(ModelLifecycleError::EngineReadiness(error)) => {
                        self.record_readiness_failure(desired, &error)?;
                        return Ok(DeploymentOutcome::pending(false));
                    }
                    result => result?,
                };
                Ok(DeploymentOutcome {
                    pending: result.pending,
                    ready: result.ready_target.map(|ready_target| {
                        (ready_target, result.ready_transition, result.operation)
                    }),
                })
            }
            Ok(None) => Ok(DeploymentOutcome::pending(false)),
            Err(error) if is_definitive_realization_failure(&error) => {
                self.record_realization_failure(desired, &error, &protected)
                    .await?;
                self.serving_targets_publisher
                    .withdraw_deployment(&ModelDeploymentId(desired.model_deployment_id.clone()));
                error!(
                    event_kind = "model_realization_failed",
                    deployment_id = %desired.model_deployment_id,
                    error_kind = "definitive",
                    reason = %protected.redact(&diagnostic_chain(&error)),
                    "model workload realization failed definitively; recorded Failed and stopped retrying",
                );
                Ok(DeploymentOutcome::pending(false))
            }
            Err(error) => {
                debug!(
                    event_kind = "model_realization_retry",
                    deployment_id = %desired.model_deployment_id,
                    error_kind = "transient",
                    reason = %protected.redact(&diagnostic_chain(&error)),
                    "model workload realization failed transiently; keeping in-progress and retrying",
                );
                Ok(DeploymentOutcome::pending(true))
            }
        }
    }

    /// Publishes the serving target of each deployment that ended the pass ready and withdraws the
    /// others', except those retention already withdrew as unserved. A target that became ready
    /// and was published is logged once.
    async fn publish_ready_serving_targets(
        &self,
        site: &dotcore_proto::dotcore::site::v1::Site,
        ready_targets: Vec<ReadyDeployment<'_>>,
        unserved: &BTreeSet<String>,
    ) -> Result<(), ModelLifecycleError> {
        let mut ready_targets = ready_targets
            .into_iter()
            .map(|(target, ready_transition, operation)| {
                let deployment_id = target.deployment.model_deployment_id.clone();
                let execution_target_id = target.target.execution_target_id.clone();
                let workload_id = target.workload.workload_id.0.clone();
                serving_targets([target]).map(|targets| {
                    (
                        deployment_id,
                        (
                            targets,
                            execution_target_id,
                            workload_id,
                            ready_transition,
                            operation,
                        ),
                    )
                })
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        for desired in &site.model_deployments {
            if unserved.contains(&desired.model_deployment_id) {
                continue;
            }
            let ready_target = ready_targets.remove(&desired.model_deployment_id);
            let (target, execution_target_id, workload_id, ready_transition, operation) =
                match ready_target {
                    Some((
                        target,
                        execution_target_id,
                        workload_id,
                        ready_transition,
                        operation,
                    )) => (
                        Some(target),
                        Some(execution_target_id),
                        Some(workload_id),
                        ready_transition,
                        Some(operation),
                    ),
                    None => (None, None, None, false, None),
                };
            let published = self
                .publish_ready_serving_target(desired, target, operation.as_ref())
                .await?;
            if ready_transition && published {
                let (Some(execution_target_id), Some(workload_id)) =
                    (execution_target_id, workload_id)
                else {
                    unreachable!("ready target metadata");
                };
                info!(
                    event_kind = "model_serving_target_ready",
                    deployment_id = %desired.model_deployment_id,
                    execution_target_id = %execution_target_id,
                    workload_id = %workload_id,
                    outcome = "ready",
                    "model serving target became ready",
                );
            }
        }
        Ok(())
    }

    /// Records a terminal `Failed` state with an actionable reason after a definitive runtime
    /// realization failure, so the deployment stops retrying and stays removable. The error text
    /// may quote the launch, so its `protected` values are redacted before anything is recorded.
    async fn record_realization_failure(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        error: &ModelLifecycleError,
        protected: &crate::management_logs::ProtectedLogValues,
    ) -> Result<(), ModelLifecycleError> {
        let reason = protected.redact(&realization_failure_reason(error));
        let failure = ModelDeploymentFailure {
            code: "runtime_realization_failed".to_owned(),
            message: reason.clone(),
            diagnostics: vec![reason.clone(), protected.redact(&error.to_string())],
        };
        self.record_failure(desired, &reason, failure)
    }

    /// Records a terminal `Failed` state for a deployment its execution target cannot run, so it
    /// stops retrying until a resume re-evaluates it. A workload it already runs is left running,
    /// unserved, until the deployment is paused or torn down.
    fn record_capability_mismatch(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        execution_target_id: &str,
        mismatch: &RetainedTargetCapabilityError,
    ) -> Result<(), ModelLifecycleError> {
        let failure = ModelDeploymentFailure {
            code: "target_capability_mismatch".to_owned(),
            message: format!(
                "Execution target {execution_target_id:?} cannot run this deployment: {mismatch}; pause and resume the deployment once the target supports it, or tear it down"
            ),
            diagnostics: Vec::new(),
        };
        self.record_failure(
            desired,
            "Execution target cannot run the deployment",
            failure,
        )
    }

    /// Records a terminal `Failed` state for a deployment whose engine started but can never serve
    /// it, such as with less context per request than the deployment sets, so it stops retrying
    /// and is never served. Its workload is left running until the deployment is paused or torn
    /// down.
    fn record_readiness_failure(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        error: &anyhow::Error,
    ) -> Result<(), ModelLifecycleError> {
        let reason = format!("{error:#}");
        let failure = ModelDeploymentFailure {
            code: "engine_readiness_failed".to_owned(),
            message: format!(
                "The engine cannot serve this deployment: {reason}; pause and resume the deployment once that is fixed, or tear it down"
            ),
            diagnostics: Vec::new(),
        };
        self.record_failure(desired, "Engine cannot serve the deployment", failure)?;
        self.serving_targets_publisher
            .withdraw_deployment(&ModelDeploymentId(desired.model_deployment_id.clone()));
        error!(
            event_kind = "model_readiness_failed",
            deployment_id = %desired.model_deployment_id,
            reason = %reason,
            "engine failed readiness for good; recorded Failed and stopped retrying",
        );
        Ok(())
    }

    /// Records `failure` as the deployment's terminal `Failed` state for its declared lifecycle
    /// generation.
    fn record_failure(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        status_message: &str,
        failure: ModelDeploymentFailure,
    ) -> Result<(), ModelLifecycleError> {
        let snapshot = self.state.snapshot().map_err(current_error)?;
        let existing = snapshot
            .model_deployments
            .into_iter()
            .find(|record| record.model_deployment_id == desired.model_deployment_id);
        let state = failed_state(
            existing.as_ref().and_then(|record| record.state.as_ref()),
            status_message,
            failure,
        );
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
            .map_err(current_error)?;
        Ok(())
    }

    /// Stops and removes owned workloads whose deployment was absent from this pass's snapshot.
    /// Absence is rechecked against current intent before each runtime action, and each action is
    /// admitted only while no accepted deployment owns the workload. Returns whether any orphan
    /// was left for a later pass because its deployment became declared.
    async fn remove_orphans(
        &self,
        orphans: BTreeMap<String, TargetObservation>,
    ) -> Result<bool, ModelLifecycleError> {
        let mut pending = false;
        for TargetObservation {
            execution_target_id,
            observation,
        } in orphans.into_values()
        {
            let Some(workload) = observation_identity(&observation) else {
                continue;
            };
            if !observation.is_stopped() && !matches!(observation, WorkloadObservation::Absent(_)) {
                if self.orphan_owner_declared(workload)? {
                    pending = true;
                    continue;
                }
                self.runtimes
                    .stop_orphan_workload(&execution_target_id, workload)
                    .await?;
            }
            if !matches!(observation, WorkloadObservation::Absent(_)) {
                if self.orphan_owner_declared(workload)? {
                    pending = true;
                    continue;
                }
                self.runtimes
                    .remove_orphan_workload(&execution_target_id, workload)
                    .await?;
            }
        }
        Ok(pending)
    }

    fn orphan_owner_declared(
        &self,
        workload: &dotcore_runtime::ObservedWorkload,
    ) -> Result<bool, ModelLifecycleError> {
        let declared = self
            .desired
            .model_deployments()
            .map_err(desired_error)?
            .iter()
            .any(|deployment| deployment.model_deployment_id == workload.correlation.owner_id);
        if declared {
            info!(
                event_kind = "model_orphan_cleanup_skipped",
                deployment_id = %workload.correlation.owner_id,
                workload_id = %workload.workload_id.0,
                "owned workload became declared during reconciliation; orphan cleanup skipped",
            );
        }
        Ok(declared)
    }

    /// Withdraws, before any runtime mutation, the serving target of each declared deployment
    /// whose engine this pass may replace or doesn't serve, and keeps those whose running engine
    /// is probed ready. Returns the deployments the pass doesn't serve: retention is the only step
    /// that withdraws their targets.
    async fn retain_ready_serving_targets(
        &self,
        site: &dotcore_proto::dotcore::site::v1::Site,
        current: &BTreeMap<String, dotcore_proto::dotcore::model::v1::CurrentModelDeployment>,
        observations: &BTreeMap<String, TargetObservation>,
        preparations: &BTreeMap<String, PreparedDeployment>,
    ) -> Result<BTreeSet<String>, ModelLifecycleError> {
        let mut unserved = BTreeSet::new();
        for desired in &site.model_deployments {
            let retained_target = match serving_target_retention(
                desired,
                current.get(&desired.model_deployment_id),
                observations.get(&desired.model_deployment_id),
            )? {
                ServingTargetRetention::Unserved => {
                    self.retain_ready_serving_target(desired, None, None)
                        .await?;
                    unserved.insert(desired.model_deployment_id.clone());
                    continue;
                }
                ServingTargetRetention::Withdraw => None,
                ServingTargetRetention::Check { workload } => {
                    let selected_target = selected_target(site, desired)?;
                    let resolved = resolved_launch(desired)?;
                    // The launch is only built for artifacts the pass keeps.
                    let launch = match self.select_artifacts(
                        selected_target,
                        &resolved,
                        preparations,
                        &desired.model_deployment_id,
                    )? {
                        None => SelectedLaunch::Waiting,
                        Some((_, true)) => SelectedLaunch::ArtifactsReplaced,
                        Some((artifacts, false)) => SelectedLaunch::Current {
                            reconcile_generation: workload_launch(
                                desired,
                                selected_target,
                                &artifacts,
                            )?
                            .correlation
                            .reconcile_generation,
                        },
                    };
                    match launch_retention(workload, launch) {
                        LaunchRetention::Withdraw => None,
                        LaunchRetention::Probe => {
                            let (observed, operation, attempt_binding) = match self
                                .fenced_status_from_observation(
                                    desired,
                                    selected_target,
                                    &WorkloadObservation::Running(workload.clone()),
                                    false,
                                )
                                .await
                            {
                                Err(ModelLifecycleError::EngineReadiness(error)) => {
                                    self.record_readiness_failure(desired, &error)?;
                                    continue;
                                }
                                result => result?,
                            };
                            // A running engine not ready yet keeps its target until the pass
                            // records its status.
                            if observed.status != ModelDeploymentStatus::Ready {
                                continue;
                            }
                            Some((
                                serving_targets([ReadyServingTarget {
                                    deployment: desired,
                                    target: selected_target,
                                    workload: workload.clone(),
                                    binding: observed.binding.ok_or_else(|| {
                                        configuration(
                                            "READY workload has no resolved engine binding",
                                        )
                                    })?,
                                }])?,
                                operation,
                                attempt_binding,
                            ))
                        }
                    }
                }
            };
            let (retained_target, operation, attempt_binding) = match retained_target {
                Some((target, operation, attempt_binding)) => {
                    (Some(target), Some(operation), attempt_binding)
                }
                None => (None, None, None),
            };
            if let Err(error) = self
                .retain_ready_serving_target(desired, retained_target, operation.as_ref())
                .await
            {
                if let Some(binding) = attempt_binding {
                    self.engine_integrations.retire_inactive_binding(&binding);
                }
                return Err(error);
            }
        }
        Ok(unserved)
    }

    async fn retain_ready_serving_target(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        target: Option<Vec<crate::serving_state::LocalServingTarget>>,
        operation: Option<&LifecycleOperationToken>,
    ) -> Result<(), ModelLifecycleError> {
        self.update_serving_target(desired, target, operation, ServingTargetUpdate::Retain)
            .await
            .map(|_| ())
    }

    async fn publish_ready_serving_target(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        target: Option<Vec<crate::serving_state::LocalServingTarget>>,
        operation: Option<&LifecycleOperationToken>,
    ) -> Result<bool, ModelLifecycleError> {
        self.update_serving_target(desired, target, operation, ServingTargetUpdate::Upsert)
            .await
    }

    async fn update_serving_target(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        target: Option<Vec<crate::serving_state::LocalServingTarget>>,
        operation: Option<&LifecycleOperationToken>,
        update: ServingTargetUpdate,
    ) -> Result<bool, ModelLifecycleError> {
        let deployment_id = ModelDeploymentId(desired.model_deployment_id.clone());
        let entry = self.preparations.entry(&desired.model_deployment_id);
        let _transition = entry.transition().await;
        let _operation = self.operation.lock().await;
        let current = self
            .desired
            .model_deployments()
            .map_err(desired_error)?
            .into_iter()
            .find(|candidate| candidate.model_deployment_id == desired.model_deployment_id);
        let can_publish = current.as_ref() == Some(desired)
            && current.as_ref().is_some_and(|candidate| {
                crate::model::deployment_state::desired_state(candidate).is_ok_and(|state| {
                    state == dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState::Present
                })
            });
        let upserted = if can_publish && target.is_some() {
            let operation = operation.ok_or_else(|| {
                configuration("ready serving target has no lifecycle operation identity")
            })?;
            self.commit_operation(operation, || match (target, update) {
                (Some(target), ServingTargetUpdate::Retain) => {
                    self.serving_targets_publisher
                        .retain_deployment(&deployment_id, &target);
                    false
                }
                (Some(target), ServingTargetUpdate::Upsert) => {
                    let previous = self.serving_targets_source.snapshot();
                    self.serving_targets_publisher
                        .upsert_deployment(&deployment_id, target);
                    let changed = self.serving_targets_source.snapshot() != previous;
                    if changed {
                        info!(event_kind = "model_serving_target_published", deployment_id = %deployment_id.0, outcome = "published", "model serving target published");
                    } else {
                        debug!(event_kind = "model_serving_target_published", deployment_id = %deployment_id.0, outcome = "unchanged", "model serving target publication unchanged");
                    }
                    changed
                }
                (None, _) => unreachable!("ready target checked above"),
            })?
        } else {
            self.serving_targets_publisher
                .withdraw_deployment(&deployment_id);
            debug!(event_kind = "model_serving_target_withdrawn", deployment_id = %deployment_id.0, reason = "not_ready_or_stale", "model serving target withdrawn");
            false
        };
        Ok(upserted)
    }

    async fn fenced_status_from_observation(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
        observation: &WorkloadObservation,
        transition_held: bool,
    ) -> Result<
        (
            ObservedStatus,
            LifecycleOperationToken,
            Option<crate::inference::EngineBinding>,
        ),
        ModelLifecycleError,
    > {
        let reconcile_generation = observation_identity(observation)
            .map_or(desired.lifecycle_generation, |workload| {
                workload.correlation.reconcile_generation
            });
        let entry = self.preparations.entry(&desired.model_deployment_id);
        let registration = {
            let _transition = if transition_held {
                None
            } else {
                Some(entry.transition().await)
            };
            let _operation = self.operation.lock().await;
            let assignment = self.desired.assignment(desired).map_err(desired_error)?;
            let token = self
                .runtimes
                .capture_operation(
                    &assignment,
                    LifecycleOperationAttempt::Runtime {
                        reconcile_generation,
                    },
                )
                .map_err(ModelLifecycleError::Runtime)?;
            let (registered, attempt) = self.commit_operation(&token, || {
                let registered =
                    register_observation_status(&self.engine_integrations, desired, observation)?;
                let attempt = self
                    .accelerator_attribution
                    .as_ref()
                    .and_then(|attribution| {
                        attribution.engine_observed(&assignment, target, observation);
                        let WorkloadObservation::Running(workload) = observation else {
                            return None;
                        };
                        attribution.startup_attempt(desired, workload)
                    });
                Ok::<_, ModelLifecycleError>((registered, attempt))
            })??;
            (token, registered, attempt)
        };
        let (token, registered, attempt) = registration;
        let attempt_binding = match &registered {
            RegisteredObservationStatus::Bound { binding, .. } => Some(binding.clone()),
            RegisteredObservationStatus::Immediate(_) => None,
        };
        let probe = self.clock.now();
        let result = resolve_observation_status(registered).await;
        if let Some(attempt) = &attempt
            && attempt_binding.is_some()
        {
            attempt.stage(
                dotcore_proto::dotcore::telemetry::record::v1::StartupStageKind::ReadinessProbe,
                probe,
                self.clock.now(),
            );
        }
        let (result, startup) = self
            .read_started_context(desired, observation, result?, attempt.as_ref())
            .await?;
        let committed = {
            let _transition = if transition_held {
                None
            } else {
                Some(entry.transition().await)
            };
            let _operation = self.operation.lock().await;
            self.commit_operation(&token, || {
                if let Some(CheckedStartup { report, check }) = startup {
                    if let (Some(attribution), Some(attempt)) =
                        (&self.accelerator_attribution, &attempt)
                    {
                        attribution.record_startup(
                            &desired.model_deployment_id,
                            attempt,
                            report,
                            check.is_err(),
                        );
                    }
                    check.map_err(|error| ModelLifecycleError::EngineReadiness(error.into()))?;
                }
                Ok::<_, ModelLifecycleError>(())
            })
        };
        if let Err(error) = committed {
            if let Some(binding) = &attempt_binding {
                self.engine_integrations.retire_inactive_binding(binding);
            }
            return Err(error);
        }
        committed??;
        Ok((result, token, attempt_binding))
    }

    /// Reads the context a ready engine started with before its deployment is recorded Ready, once
    /// per realization: later passes keep what the binding holds. A report the engine needs that
    /// can't be read yet keeps the deployment loading, so the next pass reads again; an engine that
    /// cannot meet the required context or serving slot count fails the deployment.
    async fn read_started_context(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        observation: &WorkloadObservation,
        observed: ObservedStatus,
        attempt: Option<&StartupAttempt>,
    ) -> Result<(ObservedStatus, Option<CheckedStartup>), ModelLifecycleError> {
        let (ModelDeploymentStatus::Ready, Some(ready), WorkloadObservation::Running(workload)) =
            (observed.status, observed.binding.as_ref(), observation)
        else {
            return Ok((observed, None));
        };
        if ready.started_context().is_some() {
            return Ok((observed, None));
        }
        let service = crate::model::engine::http_service(workload)
            .ok_or_else(|| configuration("Runtime returned no http service binding"))?;
        let output = crate::model::realizer::launch_records::WorkloadOutput {
            runtimes: self.runtimes.clone(),
            execution_target_id: desired
                .placement
                .as_ref()
                .ok_or_else(|| configuration("local model deployment has no exact placement"))?
                .execution_target_id
                .clone(),
            workload_id: workload.workload_id.clone(),
        };
        let resolved = resolved_launch(desired)?;
        let output_scope = AuditedStartupOutput::new(
            &output,
            attempt
                .and_then(|attempt| attempt.started_at)
                .map(|start| start..self.clock.wall_now()),
        );
        let verification = self.clock.now();
        let read = read_context_report_with_evidence(
            &self.engine_integrations,
            &resolved.snapshot,
            &service.access,
            &output_scope,
        );
        let (read, optional_figures) = if attempt
            .is_some_and(|attempt| attempt.started_at.is_some())
            && workload.host_process.is_some()
            && !self
                .serving_targets_source
                .snapshot()
                .targets
                .iter()
                .any(|target| target.deployment_id.0 == desired.model_deployment_id)
            && let Some(figures) = self
                .engine_integrations
                .reported_figures(&resolved.snapshot, &service.access)
        {
            let optional = readiness_figures(
                &self.runtimes,
                &output.execution_target_id,
                workload,
                figures,
            );
            tokio::pin!(read);
            tokio::select! {
                biased;
                figures = optional => (read.await, figures),
                result = &mut read => (result, None),
            }
        } else {
            (read.await, None)
        };
        if let Some(attempt) = attempt {
            attempt.stage(
                dotcore_proto::dotcore::telemetry::record::v1::StartupStageKind::ContextVerification,
                verification,
                self.clock.now(),
            );
        }
        let (started, evidence) = read;
        let (started, engine_figures, check) = match started {
            StartedContextRead::Started {
                context,
                engine_figures,
            } => (
                context,
                engine_figures,
                context.map_or(Ok(()), |started| {
                    check_started_context(&resolved.snapshot, started)
                }),
            ),
            StartedContextRead::Refused(reason) => (None, None, Err(reason)),
            StartedContextRead::Pending(reason) => {
                debug!(
                    event_kind = "model_started_context_pending",
                    deployment_id = %desired.model_deployment_id,
                    reason = %format!("{reason:#}"),
                    "engine started context the engine needs isn't readable yet; keeping the deployment loading",
                );
                return Ok((
                    ObservedStatus::new(ModelDeploymentStatus::Loading, None),
                    None,
                ));
            }
        };
        if check.is_ok() {
            ready.record_started_context(started, engine_figures);
        }
        let report = StartupReport {
            context: output_scope.is_scoped().then_some(evidence).flatten(),
            figures: merge_startup_figures(
                output_scope.is_scoped().then_some(engine_figures).flatten(),
                optional_figures,
            ),
        };
        if check.is_ok() {
            info!(
                event_kind = "model_started_context_read",
                deployment_id = %desired.model_deployment_id,
                total_context_tokens = ?started.and_then(|started| started.total_context_tokens),
                context_tokens_per_request = ?started.and_then(|started| started.context_tokens_per_request),
                "engine started context read",
            );
        }
        Ok((observed, Some(CheckedStartup { report, check })))
    }

    /// Revalidates a retained launch against its target's current capabilities and returns the
    /// mismatch when the target cannot run it. A missing or stale observation is an error of the
    /// whole pass, since it holds for every deployment until the next observation.
    async fn target_capability_mismatch(
        &self,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
        resolved: &crate::model::engine::resolved_launch::ResolvedModelLaunch,
    ) -> Result<Option<RetainedTargetCapabilityError>, ModelLifecycleError> {
        let inventory = self
            .target_capabilities
            .observe()
            .await
            .map_err(ModelLifecycleError::configuration_source)?;
        match crate::model::engine_artifact_selection::validate_retained_target_capabilities(
            target, &inventory, resolved,
        ) {
            Ok(()) => Ok(None),
            Err(error) if error.is_observation_gap() => {
                Err(ModelLifecycleError::configuration_source(error))
            }
            Err(error) => Ok(Some(error)),
        }
    }

    fn select_artifacts(
        &self,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
        resolved: &crate::model::engine::resolved_launch::ResolvedModelLaunch,
        preparations: &BTreeMap<String, PreparedDeployment>,
        deployment_id: &str,
    ) -> Result<Option<(PreparedModelArtifacts, bool)>, ModelLifecycleError> {
        let requirements = self
            .runtimes
            .materialization_requirements(&target.execution_target_id)?;
        if requirements.host_mounts == WorkloadAssetMaterialization::Physical {
            let Some(PreparedDeployment { prepared }) = preparations.get(deployment_id) else {
                return Ok(None);
            };
            Ok(Some((prepared.artifacts.clone(), prepared.replaced)))
        } else {
            Ok(Some((
                self.artifacts.expected_model_paths(&resolved.artifacts)?,
                false,
            )))
        }
    }

    async fn reconcile_paused(
        &self,
        site: &dotcore_proto::dotcore::site::v1::Site,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        observation: Option<TargetObservation>,
    ) -> Result<ReconcileOutcome, ModelLifecycleError> {
        let reconcile_generation = observation
            .as_ref()
            .and_then(|target| observation_identity(&target.observation))
            .map_or(desired.lifecycle_generation, |workload| {
                workload.correlation.reconcile_generation
            });
        let operation = self.capture_operation(
            desired,
            LifecycleOperationAttempt::Runtime {
                reconcile_generation,
            },
        )?;
        match paused_observation(site, &self.artifacts, desired, observation)? {
            PausedObservation::Exact(TargetObservation {
                execution_target_id,
                observation:
                    observation @ (WorkloadObservation::Starting(_) | WorkloadObservation::Running(_)),
            })
            | PausedObservation::Exact(TargetObservation {
                execution_target_id,
                observation: observation @ WorkloadObservation::Unusable { exit: None, .. },
            }) => {
                let workload = observation_identity(&observation)
                    .expect("conclusive paused observation has an identity");
                self.stop_paused_workload(desired, &operation, &execution_target_id, workload)
                    .await?;
                self.commit_operation(&operation, || {
                    self.record_paused_state(desired, ModelDeploymentStatus::Pausing)
                })??;
                Ok(ReconcileOutcome::Pending)
            }
            PausedObservation::Exact(TargetObservation {
                observation: WorkloadObservation::Stopping(_),
                ..
            }) => {
                self.commit_operation(&operation, || {
                    self.record_paused_state(desired, ModelDeploymentStatus::Pausing)
                })??;
                Ok(ReconcileOutcome::Pending)
            }
            observation @ (PausedObservation::Absent
            | PausedObservation::Exact(TargetObservation {
                observation:
                    WorkloadObservation::Stopped { .. }
                    | WorkloadObservation::Unusable { exit: Some(_), .. }
                    | WorkloadObservation::Absent(_),
                ..
            })) => {
                let exited_at = match observation {
                    PausedObservation::Exact(TargetObservation {
                        observation: WorkloadObservation::Stopped { exited_at, .. },
                        ..
                    }) => exited_at,
                    PausedObservation::Exact(TargetObservation {
                        observation:
                            WorkloadObservation::Unusable {
                                exit: Some(exit), ..
                            },
                        ..
                    }) => exit.exited_at,
                    _ => None,
                };
                let retired = self.commit_operation(&operation, || {
                    if let Some(attribution) = &self.accelerator_attribution {
                        attribution.forget(&desired.model_deployment_id, exited_at);
                    }
                    let retired = self
                        .engine_integrations
                        .retire_inactive_deployment(&desired.model_deployment_id);
                    self.record_paused_state(desired, ModelDeploymentStatus::Paused)
                        .map(|()| retired)
                })??;
                debug!(
                    event_kind = "model_engine_bindings_retired",
                    deployment_id = %desired.model_deployment_id,
                    binding_count = retired,
                    reason = "workload_stopped",
                    "inactive model engine bindings retired"
                );
                Ok(ReconcileOutcome::Settled)
            }
            PausedObservation::Exact(TargetObservation {
                observation: WorkloadObservation::Unknown { .. },
                ..
            }) => Err(configuration(
                "Runtime returned an inconclusive paused observation",
            )),
            PausedObservation::Stale(TargetObservation {
                execution_target_id,
                observation:
                    observation @ (WorkloadObservation::Starting(_) | WorkloadObservation::Running(_)),
            })
            | PausedObservation::Stale(TargetObservation {
                execution_target_id,
                observation: observation @ WorkloadObservation::Unusable { exit: None, .. },
            }) => {
                let workload = observation_identity(&observation)
                    .expect("conclusive stale paused observation has an identity");
                self.stop_paused_workload(desired, &operation, &execution_target_id, workload)
                    .await?;
                self.commit_operation(&operation, || {
                    self.record_paused_state(desired, ModelDeploymentStatus::Unavailable)
                })??;
                Ok(ReconcileOutcome::Settled)
            }
            PausedObservation::Stale(_) => {
                self.commit_operation(&operation, || {
                    self.record_paused_state(desired, ModelDeploymentStatus::Unavailable)
                })??;
                Ok(ReconcileOutcome::Settled)
            }
        }
    }

    /// Stops the engine of a deployment being paused, noting the request on its recorded launch.
    async fn stop_paused_workload(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        operation: &LifecycleOperationToken,
        execution_target_id: &str,
        workload: &dotcore_runtime::ObservedWorkload,
    ) -> Result<(), ModelLifecycleError> {
        let stop = self.runtimes.stop_workload_admitted(
            operation,
            execution_target_id,
            &workload.workload_id,
        );
        match &self.accelerator_attribution {
            Some(attribution) => {
                attribution
                    .stopping(&desired.model_deployment_id, workload, stop)
                    .await
            }
            None => stop.await,
        }?;
        Ok(())
    }

    fn record_paused_state(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        lifecycle: ModelDeploymentStatus,
    ) -> Result<(), ModelLifecycleError> {
        let snapshot = self.state.snapshot().map_err(current_error)?;
        let existing = snapshot
            .model_deployments
            .into_iter()
            .find(|record| record.model_deployment_id == desired.model_deployment_id);
        if reconciled_generation(existing.as_ref(), desired)
            && existing
                .as_ref()
                .and_then(|record| record.state.as_ref())
                .is_some_and(|state| state.status() == lifecycle)
        {
            return Ok(());
        }
        let previous = existing.as_ref().and_then(|record| record.state.as_ref());
        let state = match lifecycle {
            ModelDeploymentStatus::Pausing => pausing_state(previous),
            ModelDeploymentStatus::Paused => paused_state(previous),
            ModelDeploymentStatus::Unavailable => unavailable_state(previous),
            _ => unreachable!("paused reconciliation only records paused lifecycle states"),
        };
        self.state
            .upsert(
                dotcore_proto::dotcore::model::v1::CurrentModelDeployment {
                    model_deployment_id: desired.model_deployment_id.clone(),
                    reconciled_lifecycle_generation: Some(desired.lifecycle_generation),
                    record_revision: 0,
                    recovery_barrier: None,
                    state: Some(state),
                    workload_process: ModelWorkloadProcess::Unspecified as i32,
                },
                existing.map(|record| record.record_revision),
            )
            .map_err(current_error)?;
        Ok(())
    }

    /// Applies `transition` to a deployment's engine. The operation token is captured before any
    /// branch acts, so every runtime action and its write is fenced by the same operation.
    async fn transition_workload(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        assignment: &ModelAssignment,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
        launch: &dotcore_runtime::WorkloadLaunch,
        transition: WorkloadTransition,
        activation_state: Option<&dotcore_proto::dotcore::model::v1::ModelDeploymentState>,
    ) -> Result<Option<TransitionedWorkload>, ModelLifecycleError> {
        let generation = launch.correlation.reconcile_generation;
        let protected = protected_startup_values(assignment, &launch.spec.environment);
        let operation = self
            .runtimes
            .capture_operation(
                assignment,
                LifecycleOperationAttempt::Runtime {
                    reconcile_generation: generation,
                },
            )
            .map_err(ModelLifecycleError::Runtime)?;
        match transition {
            WorkloadTransition::ReplaceStale(stale) => {
                replace_stale_workload_admitted(&self.runtimes, &operation, stale).await?;
                self.engine_integrations
                    .retire_inactive_deployment(&desired.model_deployment_id);
                self.forget_announced_workload(desired);
                self.create_workload(
                    assignment,
                    target,
                    launch,
                    &operation,
                    &protected,
                    activation_state,
                )
                .await
            }
            WorkloadTransition::StaleUnidentified => Err(configuration(
                "Runtime returned an inconclusive stale observation",
            )),
            WorkloadTransition::Create { engine_vanished } => {
                self.forget_announced_workload(desired);
                if engine_vanished {
                    self.engine_integrations
                        .retire_inactive_deployment(&desired.model_deployment_id);
                }
                self.create_workload(
                    assignment,
                    target,
                    launch,
                    &operation,
                    &protected,
                    activation_state,
                )
                .await
            }
            WorkloadTransition::StartOutcomeLost => {
                self.forget_announced_workload(desired);
                self.persist_resume_uncertain(desired)?;
                warn!(
                    event_kind = "model_lifecycle_problem",
                    deployment_id = %desired.model_deployment_id,
                    error_kind = "resume_start_uncertain",
                    "retained workload disappeared before its Start outcome was confirmed",
                );
                Ok(None)
            }
            WorkloadTransition::Recreate {
                reset_resume_activation,
            } => {
                self.forget_announced_workload(desired);
                if reset_resume_activation {
                    self.persist_resume_activation(
                        desired,
                        ModelDeploymentActivationPhase::Unspecified,
                        generation,
                    )?;
                }
                self.engine_integrations
                    .retire_inactive_deployment(&desired.model_deployment_id);
                self.create_workload(
                    assignment,
                    target,
                    launch,
                    &operation,
                    &protected,
                    activation_state,
                )
                .await
            }
            WorkloadTransition::StartUnconfirmed {
                workload,
                exit_status,
                out_of_memory_killed,
                exited_at,
            } => {
                self.forget_announced_workload(desired);
                Ok(Some(TransitionedWorkload::from(
                    WorkloadObservation::Stopped {
                        workload,
                        exit_status,
                        out_of_memory_killed,
                        exited_at,
                    },
                )))
            }
            WorkloadTransition::ResumeStart {
                execution_target_id,
                workload,
            } => {
                self.forget_announced_workload(desired);
                // Fence the side effect before runtime Start; recovery never retries an unknown call.
                self.commit_operation(&operation, || {
                    self.persist_resume_activation(
                        desired,
                        ModelDeploymentActivationPhase::StartInFlight,
                        generation,
                    )
                })??;
                let mut start_observer = self.observe_engine_start(launch, target);
                let started = self
                    .runtimes
                    .start_workload_admitted(
                        &operation,
                        &execution_target_id,
                        &workload.workload_id,
                        &protected,
                        start_observer.as_mut().map(|observer| observer as _),
                    )
                    .await?;
                self.record_engine_ran(desired, activation_state);
                self.record_engine_started(start_observer, assignment, target, &started);
                self.announce_started_workload(desired);
                self.commit_operation(&operation, || {
                    self.persist_resume_activation(
                        desired,
                        ModelDeploymentActivationPhase::StartConfirmed,
                        generation,
                    )
                })??;
                Ok(Some(started.into()))
            }
            WorkloadTransition::Stopped {
                execution_target_id,
                workload,
                exit_status,
                out_of_memory_killed,
                exited_at,
            } => self
                .restart_stopped_workload(
                    assignment,
                    target,
                    &operation,
                    &protected,
                    &execution_target_id,
                    launch,
                    workload,
                    exit_status,
                    out_of_memory_killed,
                    exited_at,
                    activation_state,
                )
                .await
                .map(Some),
            WorkloadTransition::Running(observation) => {
                self.record_engine_ran(desired, activation_state);
                self.workload_lifecycle.running(
                    &desired.model_deployment_id,
                    crate::model::log_sources::MODEL_LOG_SOURCE_NAME,
                );
                Ok(Some(observation.into()))
            }
            WorkloadTransition::Observe(observation) => {
                self.forget_announced_workload(desired);
                Ok(Some(observation.into()))
            }
        }
    }

    /// Applies the crash rule to a deployment's stopped engine workload. Once the crash budget is
    /// spent the workload stays stopped with the failure to record; otherwise it starts again in
    /// its lifecycle generation, after the bindings of its previous run are retired.
    #[expect(
        clippy::too_many_arguments,
        reason = "the restart names the stopped workload, its target and the pass's fencing"
    )]
    async fn restart_stopped_workload(
        &self,
        assignment: &ModelAssignment,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
        operation: &LifecycleOperationToken,
        protected: &crate::management_logs::ProtectedLogValues,
        execution_target_id: &str,
        launch: &dotcore_runtime::WorkloadLaunch,
        workload: dotcore_runtime::ObservedWorkload,
        exit_status: Option<i64>,
        out_of_memory_killed: bool,
        exited_at: Option<SystemTime>,
        activation_state: Option<&dotcore_proto::dotcore::model::v1::ModelDeploymentState>,
    ) -> Result<TransitionedWorkload, ModelLifecycleError> {
        let desired = assignment
            .declaration
            .as_ref()
            .expect("validated model assignment");
        self.forget_announced_workload(desired);
        let retained = activation_state.map(|state| state.status());
        let record_loading =
            match stopped_action(self.decide_stop(desired, activation_state), retained) {
                StoppedAction::Fail(failure) => {
                    return Ok(TransitionedWorkload {
                        observation: WorkloadObservation::Stopped {
                            workload,
                            exit_status,
                            out_of_memory_killed,
                            exited_at,
                        },
                        crash: Some(failure),
                    });
                }
                StoppedAction::Start { record_loading } => record_loading,
            };
        if let Some(attribution) = &self.accelerator_attribution {
            // Only the old launch's recorder needs this output; the replacement can start now.
            let refusal = (!out_of_memory_killed
                && attribution.engine_starting(&desired.model_deployment_id))
            .then(|| self.stopped_refusal_reader(desired, target, &workload, launch));
            attribution.engine_ended_with_refusal(
                &desired.model_deployment_id,
                crate::model::realizer::launch_records::LaunchEnd::Exited {
                    exit_status,
                    out_of_memory_killed,
                    refusal: None,
                },
                exited_at,
                refusal,
            );
        }
        self.engine_integrations
            .retire_inactive_deployment(&desired.model_deployment_id);
        let mut start_observer = self.observe_engine_start(launch, target);
        let started = match self
            .runtimes
            .start_workload_admitted(
                operation,
                execution_target_id,
                &workload.workload_id,
                protected,
                start_observer.as_mut().map(|observer| observer as _),
            )
            .await
        {
            Ok(started) => started,
            Err(error) => {
                let error = ModelLifecycleError::from(error);
                let message =
                    failed_start_message(&protected.redact(&realization_failure_reason(&error)));
                let record = failed_start_record(
                    record_loading,
                    activation_state.map(|state| state.status_message.as_str()),
                    &message,
                    is_definitive_realization_failure(&error),
                );
                if record == FailedStartRecord::Loading {
                    self.record_failed_restart(
                        desired, target, &workload, retained, &message, operation,
                    );
                }
                return Err(error);
            }
        };
        self.record_engine_ran(desired, activation_state);
        self.record_engine_started(start_observer, assignment, target, &started);
        self.announce_started_workload(desired);
        self.commit_operation(operation, || ())?;
        Ok(started.into())
    }

    /// Creates the deployment's engine workload on its placed target under `operation` and
    /// announces it started. The created workload runs on the current artifacts, so a replacement
    /// its preparation reported is no longer pending.
    async fn create_workload(
        &self,
        assignment: &ModelAssignment,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
        launch: &dotcore_runtime::WorkloadLaunch,
        operation: &LifecycleOperationToken,
        protected: &crate::management_logs::ProtectedLogValues,
        activation_state: Option<&dotcore_proto::dotcore::model::v1::ModelDeploymentState>,
    ) -> Result<Option<TransitionedWorkload>, ModelLifecycleError> {
        let desired = assignment
            .declaration
            .as_ref()
            .expect("validated model assignment");
        let execution_target_id = &desired
            .placement
            .as_ref()
            .ok_or_else(|| configuration("local model deployment has no exact placement"))?
            .execution_target_id;
        let mut start_observer = self.observe_engine_start(launch, target);
        let created = self
            .runtimes
            .create_workload_admitted(
                operation,
                execution_target_id,
                launch,
                protected,
                start_observer.as_mut().map(|observer| observer as _),
            )
            .await?;
        self.preparations
            .settle_replacement(&desired.model_deployment_id);
        self.record_engine_ran(desired, activation_state);
        self.record_engine_started(start_observer, assignment, target, &created);
        self.announce_started_workload(desired);
        self.commit_operation(operation, || ())?;
        Ok(Some(created.into()))
    }

    /// Records a deployment whose stopped engine failed to start again as loading under
    /// `operation`, explained by the start error's `message`, so it doesn't stay recorded ready
    /// while its starts keep failing. A refused or failed write is left to the next pass, which
    /// starts the engine again.
    fn record_failed_restart(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
        workload: &dotcore_runtime::ObservedWorkload,
        retained: Option<ModelDeploymentStatus>,
        message: &str,
        operation: &LifecycleOperationToken,
    ) {
        let recorded = runtime_execution_target(target).and_then(|execution_target| {
            self.commit_status_operation(operation, None, || {
                apply_failed_start(
                    self.state.as_ref(),
                    desired,
                    workload,
                    Some(&execution_target),
                    message,
                )
            })?
        });
        match recorded {
            Ok(()) => {
                log_lifecycle_transition(
                    desired,
                    retained,
                    ModelDeploymentStatus::Loading,
                    retained != Some(ModelDeploymentStatus::Loading),
                );
            }
            Err(error) => debug!(
                event_kind = "model_restart_record_skipped",
                deployment_id = %desired.model_deployment_id,
                reason = %diagnostic_chain(&error),
                "failed engine restart was not recorded as loading; the next pass starts it again",
            ),
        }
    }

    /// Forgets that the deployment's engine workload was announced, before an action that may
    /// create or start it, so a pass that sees it running announces it even when that action
    /// fails after acting.
    fn forget_announced_workload(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    ) {
        self.workload_lifecycle.forget(
            &desired.model_deployment_id,
            crate::model::log_sources::MODEL_LOG_SOURCE_NAME,
        );
    }

    /// Tells the node's log follows of the deployment that its engine workload was created or
    /// started again, so they follow the new output.
    fn announce_started_workload(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    ) {
        self.workload_lifecycle.started(
            &desired.model_deployment_id,
            crate::model::log_sources::MODEL_LOG_SOURCE_NAME,
        );
    }

    fn persist_resume_activation(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        phase: ModelDeploymentActivationPhase,
        generation: u64,
    ) -> Result<(), ModelLifecycleError> {
        let record = self
            .state
            .snapshot()
            .map_err(current_error)?
            .model_deployments
            .into_iter()
            .find(|record| record.model_deployment_id == desired.model_deployment_id)
            .ok_or_else(|| configuration("Resume has no retained deployment state"))?;
        let previous = record
            .state
            .as_ref()
            .ok_or_else(|| configuration("Resume has no retained operational state"))?;
        if !resume_matches_lifecycle(previous, desired.lifecycle_generation) {
            return Err(configuration(
                "Resume activation does not match the desired lifecycle generation",
            ));
        }
        self.state
            .upsert(
                CurrentModelDeployment {
                    model_deployment_id: desired.model_deployment_id.clone(),
                    reconciled_lifecycle_generation: Some(desired.lifecycle_generation),
                    record_revision: 0,
                    recovery_barrier: None,
                    state: Some(resume_start_state(previous, phase, generation)),
                    workload_process: ModelWorkloadProcess::Unspecified as i32,
                },
                Some(record.record_revision),
            )
            .map_err(current_error)?;
        Ok(())
    }

    fn persist_resume_uncertain(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    ) -> Result<(), ModelLifecycleError> {
        let record = self
            .state
            .snapshot()
            .map_err(current_error)?
            .model_deployments
            .into_iter()
            .find(|record| record.model_deployment_id == desired.model_deployment_id)
            .ok_or_else(|| configuration("Resume has no retained deployment state"))?;
        let previous = record
            .state
            .as_ref()
            .ok_or_else(|| configuration("Resume has no retained operational state"))?;
        if !resume_matches_lifecycle(previous, desired.lifecycle_generation) {
            return Err(configuration(
                "Resume activation does not match the desired lifecycle generation",
            ));
        }
        self.state
            .upsert(
                CurrentModelDeployment {
                    model_deployment_id: desired.model_deployment_id.clone(),
                    reconciled_lifecycle_generation: Some(desired.lifecycle_generation),
                    record_revision: 0,
                    recovery_barrier: None,
                    state: Some(resume_start_uncertain_state(previous)),
                    workload_process: ModelWorkloadProcess::Unspecified as i32,
                },
                Some(record.record_revision),
            )
            .map_err(current_error)?;
        Ok(())
    }

    /// Records what this pass observed of a present deployment's engine, or the failure its
    /// `crash` decided when the engine stopped on its own.
    async fn record_workload_observation<'a>(
        &self,
        site: &dotcore_proto::dotcore::site::v1::Site,
        desired: &'a dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        target: &'a dotcore_proto::dotcore::site::v1::ExecutionTarget,
        launch: &dotcore_runtime::WorkloadLaunch,
        observation: WorkloadObservation,
        crash: Option<CrashFailure>,
    ) -> Result<RecordedWorkloadObservation<'a>, ModelLifecycleError> {
        self.validate_workload_observation(site, desired, &observation)?;
        let (observed, operation, attempt_binding) = self
            .fenced_status_from_observation(desired, target, &observation, true)
            .await?;
        let workload_generation = launch.correlation.reconcile_generation;
        self.confirm_resume_start(
            desired,
            target,
            &observation,
            workload_generation,
            &operation,
            attempt_binding.as_ref(),
        )?;
        let previous_state = self.retained_state(desired)?;
        let previous_lifecycle = previous_state
            .as_ref()
            .and_then(|state| ModelDeploymentStatus::try_from(state.status).ok());
        // A reported stop is a crash only once it holds for the confirmation time, whatever the
        // recorded status: a service can answer that way briefly while its engine starts.
        let engine_stop_confirmed = matches!(observation, WorkloadObservation::Running(_))
            && self.engine_stop_confirmed(desired, observed.engine_stopped);
        let (observation, crash) = match observation {
            WorkloadObservation::Running(workload) if engine_stop_confirmed => {
                let protected = protected_startup_values(
                    &self.desired.assignment(desired).map_err(desired_error)?,
                    &launch.spec.environment,
                );
                match self
                    .stop_running_crashed_engine(
                        desired,
                        target,
                        launch,
                        workload,
                        previous_state.as_ref(),
                        &operation,
                    )
                    .await
                {
                    Ok(transitioned) => (transitioned.observation, transitioned.crash),
                    Err(error) if is_definitive_realization_failure(&error) => {
                        self.record_realization_failure(desired, &error, &protected)
                            .await?;
                        self.serving_targets_publisher
                            .withdraw_deployment(&ModelDeploymentId(
                                desired.model_deployment_id.clone(),
                            ));
                        error!(
                            event_kind = "model_realization_failed",
                            deployment_id = %desired.model_deployment_id,
                            error_kind = "definitive",
                            reason = %protected.redact(&diagnostic_chain(&error)),
                            "stopping or starting again the workload of a stopped engine failed definitively; recorded Failed and stopped retrying",
                        );
                        return Ok(RecordedWorkloadObservation {
                            pending: false,
                            ready_transition: false,
                            ready_target: None,
                            operation,
                        });
                    }
                    Err(error) => {
                        // A failed stop keeps the confirmed stop, so the next pass stops the
                        // workload again; a failed start leaves the workload stopped, which the
                        // next pass starts again.
                        debug!(
                            event_kind = "model_realization_retry",
                            deployment_id = %desired.model_deployment_id,
                            error_kind = "transient",
                            reason = %protected.redact(&diagnostic_chain(&error)),
                            "stopping or starting again the workload of a stopped engine failed transiently; retrying",
                        );
                        return Ok(RecordedWorkloadObservation {
                            pending: true,
                            ready_transition: false,
                            ready_target: None,
                            operation,
                        });
                    }
                }
            }
            observation => (observation, crash),
        };
        let resume_uncertain = self.record_resume_uncertain(
            desired,
            &observation,
            previous_state.as_ref(),
            workload_generation,
            &operation,
            attempt_binding.as_ref(),
        )?;
        let crash_recorded = match (crash, &observation) {
            (
                Some(failure),
                WorkloadObservation::Stopped {
                    workload,
                    exit_status,
                    out_of_memory_killed,
                    exited_at,
                },
            ) => {
                self.record_crash_failure(
                    desired,
                    target,
                    launch,
                    workload,
                    *exit_status,
                    *out_of_memory_killed,
                    *exited_at,
                    failure,
                    engine_stop_confirmed,
                    &operation,
                    attempt_binding.as_ref(),
                )
                .await?
            }
            _ => false,
        };
        Ok(
            match observation_record(ObservationRecordInput {
                observation: &observation,
                probed: observed.status,
                failure_recorded: resume_uncertain || crash_recorded,
                previous: previous_lifecycle,
            }) {
                ObservationRecord::Failed { transitioned } => {
                    log_lifecycle_transition(
                        desired,
                        previous_lifecycle,
                        ModelDeploymentStatus::Failed,
                        transitioned,
                    );
                    RecordedWorkloadObservation {
                        pending: false,
                        ready_transition: false,
                        ready_target: None,
                        operation,
                    }
                }
                ObservationRecord::Ready { transitioned } => {
                    self.apply_observed_status(
                        desired,
                        target,
                        &observation,
                        ModelDeploymentStatus::Ready,
                        &operation,
                        attempt_binding.as_ref(),
                    )?;
                    log_lifecycle_transition(
                        desired,
                        previous_lifecycle,
                        ModelDeploymentStatus::Ready,
                        transitioned,
                    );
                    RecordedWorkloadObservation {
                        pending: false,
                        ready_transition: transitioned,
                        ready_target: Some(self.serve_ready_workload(
                            desired,
                            target,
                            &observation,
                            observed.binding,
                        )?),
                        operation,
                    }
                }
                ObservationRecord::Recorded {
                    status,
                    withdraw,
                    pending,
                    transitioned,
                } => {
                    if withdraw {
                        self.commit_status_operation(&operation, attempt_binding.as_ref(), || {
                            self.serving_targets_publisher
                                .withdraw_deployment(&ModelDeploymentId(
                                    desired.model_deployment_id.clone(),
                                ));
                        })?;
                    }
                    self.apply_observed_status(
                        desired,
                        target,
                        &observation,
                        status,
                        &operation,
                        attempt_binding.as_ref(),
                    )?;
                    log_lifecycle_transition(desired, previous_lifecycle, status, transitioned);
                    RecordedWorkloadObservation {
                        pending,
                        ready_transition: false,
                        ready_target: None,
                        operation,
                    }
                }
            },
        )
    }

    /// Checks that `observation` is evidence about `desired`'s workload on its placed target.
    fn validate_workload_observation(
        &self,
        site: &dotcore_proto::dotcore::site::v1::Site,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        observation: &WorkloadObservation,
    ) -> Result<(), ModelLifecycleError> {
        validate_action_observation(
            site,
            &self.runtimes,
            &self.artifacts,
            desired,
            &desired
                .placement
                .as_ref()
                .ok_or_else(|| configuration("local model deployment has no exact placement"))?
                .execution_target_id,
            None,
            observation,
        )
    }

    /// Reads the retained operational state of `desired`, if any.
    fn retained_state(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    ) -> Result<Option<dotcore_proto::dotcore::model::v1::ModelDeploymentState>, ModelLifecycleError>
    {
        Ok(self
            .state
            .snapshot()
            .map_err(current_error)?
            .model_deployments
            .into_iter()
            .find(|record| record.model_deployment_id == desired.model_deployment_id)
            .and_then(|record| record.state))
    }

    /// Confirms a resume start in flight once the engine is seen starting or running, after
    /// telling accelerator attribution what was observed, under the observation's `operation`.
    fn confirm_resume_start(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
        observation: &WorkloadObservation,
        workload_generation: u64,
        operation: &LifecycleOperationToken,
        attempt_binding: Option<&crate::inference::EngineBinding>,
    ) -> Result<(), ModelLifecycleError> {
        self.commit_status_operation(operation, attempt_binding, || {
            if let Some(attribution) = &self.accelerator_attribution {
                attribution.observe(&desired.model_deployment_id, Some(target), observation);
            }
            let record = self
                .state
                .snapshot()
                .map_err(current_error)?
                .model_deployments
                .into_iter()
                .find(|record| record.model_deployment_id == desired.model_deployment_id);
            let check = resume_start_check(
                observation,
                record.as_ref().and_then(|record| record.state.as_ref()),
                desired.lifecycle_generation,
                workload_generation,
            );
            if check == ResumeStartCheck::Confirm {
                self.persist_resume_activation(
                    desired,
                    ModelDeploymentActivationPhase::StartConfirmed,
                    workload_generation,
                )?;
            }
            Ok::<(), ModelLifecycleError>(())
        })?
    }

    /// Records a resume start in flight as uncertain once its engine is seen stopped, and reports
    /// whether it did.
    fn record_resume_uncertain(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        observation: &WorkloadObservation,
        previous_state: Option<&dotcore_proto::dotcore::model::v1::ModelDeploymentState>,
        workload_generation: u64,
        operation: &LifecycleOperationToken,
        attempt_binding: Option<&crate::inference::EngineBinding>,
    ) -> Result<bool, ModelLifecycleError> {
        let uncertain = resume_start_check(
            observation,
            previous_state,
            desired.lifecycle_generation,
            workload_generation,
        ) == ResumeStartCheck::Uncertain;
        if uncertain {
            self.commit_status_operation(operation, attempt_binding, || {
                self.persist_resume_uncertain(desired)
            })??;
            warn!(
                event_kind = "model_lifecycle_problem",
                deployment_id = %desired.model_deployment_id,
                error_kind = "resume_start_uncertain",
                "retained workload start outcome is uncertain",
            );
        }
        Ok(uncertain)
    }

    /// Marks the deployment's engine ready for the crash tracker and its recorded launch, and
    /// returns its serving target.
    fn serve_ready_workload<'a>(
        &self,
        desired: &'a dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        target: &'a dotcore_proto::dotcore::site::v1::ExecutionTarget,
        observation: &WorkloadObservation,
        binding: Option<crate::inference::EngineBinding>,
    ) -> Result<ReadyServingTarget<'a>, ModelLifecycleError> {
        let workload = observation_identity(observation)
            .ok_or_else(|| configuration("Runtime returned no identity for a READY workload"))?;
        self.crashes
            .record_ready(&desired.model_deployment_id, desired.lifecycle_generation);
        self.record_launch_ready(desired, target, workload, binding.as_ref());
        Ok(ReadyServingTarget {
            deployment: desired,
            target,
            workload: workload.clone(),
            binding: binding
                .ok_or_else(|| configuration("READY workload has no resolved engine binding"))?,
        })
    }

    /// Records the engine's `observation` in `status` on its execution target, under `operation`.
    fn apply_observed_status(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
        observation: &WorkloadObservation,
        status: ModelDeploymentStatus,
        operation: &LifecycleOperationToken,
        attempt_binding: Option<&crate::inference::EngineBinding>,
    ) -> Result<(), ModelLifecycleError> {
        let execution_target = runtime_execution_target(target)?;
        self.commit_status_operation(operation, attempt_binding, || {
            apply_observation(
                self.state.as_ref(),
                desired,
                observation,
                status,
                Some(&execution_target),
            )
        })?
    }

    /// Marks this recorded start ready and supplies a bounded reader for its startup output.
    fn record_launch_ready(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
        workload: &dotcore_runtime::ObservedWorkload,
        binding: Option<&crate::inference::EngineBinding>,
    ) {
        let Some(attribution) = &self.accelerator_attribution else {
            return;
        };
        // A retained binding may outlive a launch. Its figures only tell us whether
        // another figures-only read would be redundant, never what to publish.
        let has_figures = binding
            .and_then(crate::inference::EngineBinding::engine_figures)
            .is_some();
        attribution.engine_ready(desired, workload, |start, ready| {
            let launch = resolved_launch(desired).ok()?;
            Some(
                crate::model::realizer::launch_records::engine_figures_future(
                    Arc::clone(&self.engine_integrations),
                    self.runtimes.clone(),
                    launch.snapshot,
                    target.execution_target_id.clone(),
                    workload.clone(),
                    start..ready,
                    has_figures,
                ),
            )
        });
    }

    /// Begins collecting evidence after any preceding workload was observed stopped or removed.
    fn observe_engine_start(
        &self,
        launch: &dotcore_runtime::WorkloadLaunch,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
    ) -> Option<crate::model::realizer::launch_records::EngineStartObservation> {
        self.accelerator_attribution
            .as_ref()
            .and_then(|attribution| attribution.observe_engine_start(&launch.spec.storage, target))
    }

    /// Records that this node started the deployment's engine, as `observation` shows it.
    fn record_engine_started(
        &self,
        start: Option<crate::model::realizer::launch_records::EngineStartObservation>,
        assignment: &ModelAssignment,
        target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
        observation: &WorkloadObservation,
    ) {
        if let Some(attribution) = &self.accelerator_attribution {
            attribution.engine_started(
                start.and_then(|start| start.into_mark()),
                assignment,
                target,
                observation,
            );
        }
    }

    /// Ends the deployment's recorded launch the way its engine ended.
    fn record_engine_ended(
        &self,
        desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
        end: crate::model::realizer::launch_records::LaunchEnd,
        exited_at: Option<SystemTime>,
    ) {
        if let Some(attribution) = &self.accelerator_attribution {
            attribution.engine_ended(&desired.model_deployment_id, end, exited_at);
        }
    }
}

/// Reads optional live figures only while the same engine is still running at readiness.
async fn readiness_figures(
    runtimes: &RuntimeTargetMap,
    target: &str,
    workload: &dotcore_runtime::ObservedWorkload,
    figures: crate::inference::InferenceFuture<'static, Option<StartupEngineFigures>>,
) -> Option<StartupEngineFigures> {
    let is_current = || async {
        matches!(
            runtimes.inspect_workload(target, &workload.workload_id).await,
            Ok(WorkloadObservation::Running(observed)) if observed == *workload
        )
    };
    if workload.host_process.is_none() || !is_current().await {
        return None;
    }
    let figures = figures.await?;
    is_current().await.then_some(figures)
}

struct CheckedStartup {
    report: StartupReport,
    check: Result<(), StartedCapacityMismatch>,
}
fn download_progress_kind(
    requirements: dotcore_runtime::WorkloadMaterializationRequirements,
) -> DownloadProgressKind {
    match requirements.host_mounts {
        WorkloadAssetMaterialization::Physical => DownloadProgressKind::Artifact,
        WorkloadAssetMaterialization::ReferenceOnly => DownloadProgressKind::RuntimeStartup,
    }
}

enum ModelPreparationError {
    Artifact(ArtifactCacheError),

    Runtime(crate::dispatch::model::RuntimeTargetError),
}

enum ModelPreparationResult {
    Physical {
        prepared: ModelArtifactPreparation,
        prepare_engine: bool,
    },

    ReferenceOnly,
}

#[derive(Clone, Copy)]
enum DownloadProgressKind {
    Artifact,

    RuntimeStartup,
}

/// Progress observed for one deployment's preparation: bytes transferred, or bytes hashed when
/// `verification` is set.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ObservedPreparationProgress {
    progress: ModelArtifactProgress,
    detail: Option<String>,
    verification: bool,
}

impl ObservedPreparationProgress {
    fn artifact(progress: ModelArtifactProgress) -> Self {
        Self {
            progress,
            detail: None,
            verification: false,
        }
    }

    fn verification(progress: ModelArtifactProgress) -> Self {
        Self {
            progress,
            detail: None,
            verification: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ObservedArtifactStage {
    progress_before: Option<ObservedPreparationProgress>,
    stage: ModelArtifactStage,
}

#[derive(Default)]
struct ObservedPreparationActivity {
    progress: Option<ObservedPreparationProgress>,
    stages: VecDeque<ObservedArtifactStage>,
}

struct DownloadProgressPublication {
    ticket: PreparationTicket,
    kind: DownloadProgressKind,
    observed: Arc<Mutex<ObservedPreparationActivity>>,
    pending_stages: VecDeque<ObservedArtifactStage>,
    pending_trailing: Option<ObservedPreparationProgress>,
    latest: Option<ObservedPreparationProgress>,
    persisted: Option<ObservedPreparationProgress>,
    quiet_revalidation: bool,
    next_write_at: Option<Instant>,
    timing: ModelTiming,
}

impl DownloadProgressPublication {
    fn new(ticket: PreparationTicket, kind: DownloadProgressKind, timing: ModelTiming) -> Self {
        Self {
            ticket,
            kind,
            observed: Arc::new(Mutex::new(ObservedPreparationActivity::default())),
            pending_stages: VecDeque::new(),
            pending_trailing: None,
            latest: None,
            persisted: None,
            quiet_revalidation: false,
            next_write_at: None,
            timing,
        }
    }

    fn observer(&self, notification: Arc<Notify>) -> ModelArtifactProgressObserver {
        let observed = self.observed.clone();
        Arc::new(move |progress| {
            observed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .progress = Some(ObservedPreparationProgress::artifact(progress));
            notification.notify_one();
        })
    }

    fn verification_observer(&self, notification: Arc<Notify>) -> ModelArtifactProgressObserver {
        let observed = self.observed.clone();
        Arc::new(move |progress| {
            observed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .progress = Some(ObservedPreparationProgress::verification(progress));
            notification.notify_one();
        })
    }

    fn stage_observer(&self, notification: Arc<Notify>) -> ModelArtifactStageObserver {
        let observed = self.observed.clone();
        Arc::new(move |stage| {
            let mut observed = observed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let progress_before = observed.progress.take();
            observed.stages.push_back(ObservedArtifactStage {
                progress_before,
                stage,
            });
            notification.notify_one();
        })
    }

    fn runtime_observer(&self, notification: Arc<Notify>) -> WorkloadStartupObserver {
        let observed = self.observed.clone();
        Arc::new(move |activity| {
            let Some(progress) = activity.progress else {
                return;
            };
            if progress.unit != WorkloadStartupProgressUnit::Bytes {
                return;
            }
            observed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .progress = Some(ObservedPreparationProgress {
                progress: ModelArtifactProgress {
                    completed: progress.completed,
                    total: progress.total,
                },
                detail: activity.detail,
                verification: false,
            });
            notification.notify_one();
        })
    }

    fn collect_observed(&mut self) {
        let mut observed = self
            .observed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.pending_stages.append(&mut observed.stages);
        if let Some(progress) = observed.progress.take() {
            if self.pending_stages.is_empty() {
                self.latest = Some(progress);
            } else {
                self.pending_trailing = Some(progress);
            }
        }
    }

    fn next_due_write(&self, now: Instant) -> Option<Instant> {
        if !self.pending_stages.is_empty() {
            return Some(now);
        }
        (self.latest != self.persisted)
            .then_some(self.next_write_at)
            .flatten()
    }

    fn write_is_due(&self, now: Instant) -> bool {
        !self.pending_stages.is_empty()
            || (self.latest != self.persisted
                && self
                    .next_write_at
                    .is_none_or(|next_write_at| now >= next_write_at))
    }

    fn pending_write(
        &self,
        now: Instant,
        force: bool,
    ) -> Option<(PreparationTicket, ObservedPreparationProgress)> {
        let progress = self.latest.clone()?;
        if self.persisted.as_ref() == Some(&progress) {
            return None;
        }
        if !force
            && self
                .next_write_at
                .is_some_and(|next_write_at| now < next_write_at)
        {
            return None;
        }
        Some((self.ticket.clone(), progress))
    }

    fn mark_persisted(&mut self, progress: ObservedPreparationProgress, now: Instant) {
        self.persisted = Some(progress);
        self.next_write_at = Some(now + self.timing.download_progress_interval);
    }
}

fn collect_observed_download_progress(
    publications: &mut BTreeMap<String, DownloadProgressPublication>,
) {
    for publication in publications.values_mut() {
        publication.collect_observed();
    }
}

async fn wait_for_progress_write(clock: &dyn Clock, deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        clock.sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn cancel_active_preparations(entries: &[Arc<PreparationEntry>]) {
    for entry in entries {
        entry.cancel_active();
    }
}

struct PreparedDeployment {
    prepared: ModelArtifactPreparation,
}

/// One pass's artifact preparations: the tasks running, what each active preparation holds until
/// it settles, the first failure, and the preparations that completed. Fields drop in declaration
/// order, so on an early return the leases are released before the tasks are aborted.
struct PreparationRun<'a> {
    first_error: Option<ModelLifecycleError>,
    attempt_outputs: BTreeMap<String, PreparationOutput>,
    failed_downloads: Vec<(String, PreparationTicket)>,
    active_operations: BTreeMap<String, LifecycleOperationToken>,
    active_leases: BTreeMap<String, PreparationLease>,
    active_entries: Vec<Arc<PreparationEntry>>,
    progress_publications: BTreeMap<String, DownloadProgressPublication>,
    wakeup: PassWakeup<'a>,
    progress_notification: Arc<Notify>,
    acquisition_tasks: tokio::task::JoinSet<EngineAcquisitionOutput>,
    model_tasks: tokio::task::JoinSet<ModelPreparationOutput>,
    preparations: BTreeMap<String, PreparedDeployment>,
}

impl<'a> PreparationRun<'a> {
    fn new(wakeup: &'a Notify) -> Self {
        Self {
            first_error: None,
            attempt_outputs: BTreeMap::new(),
            failed_downloads: Vec::new(),
            active_operations: BTreeMap::new(),
            active_leases: BTreeMap::new(),
            active_entries: Vec::new(),
            progress_publications: BTreeMap::new(),
            wakeup: PassWakeup::new(wakeup),
            progress_notification: Arc::new(Notify::new()),
            acquisition_tasks: tokio::task::JoinSet::new(),
            model_tasks: tokio::task::JoinSet::new(),
            preparations: BTreeMap::new(),
        }
    }

    /// Releases the pass's leases, lets each preparation entry refresh once its work drained, and
    /// returns the completed preparations, or the first failure.
    async fn release(self) -> Result<BTreeMap<String, PreparedDeployment>, ModelLifecycleError> {
        let Self {
            first_error,
            active_leases,
            active_entries,
            preparations,
            ..
        } = self;
        drop(active_leases);
        for entry in active_entries {
            let transition = entry.transition().await;
            entry.refresh_after_drain();
            drop(transition);
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(preparations),
        }
    }
}

/// What a model preparation task returns: its deployment, launch, ticket and result.
type ModelPreparationOutput = (
    String,
    ResolvedModelLaunch,
    PreparationTicket,
    Result<ModelPreparationResult, ModelPreparationError>,
);

/// What an engine acquisition task returns: its deployment, ticket, prepared model files, whether
/// its acquisition was announced, and its result.
type EngineAcquisitionOutput = (
    String,
    PreparationTicket,
    ModelArtifactPreparation,
    bool,
    Result<(), ArtifactPreparationError>,
);

/// A model preparation whose files are on the host, waiting for its engine or its commit.
struct CompletedModelPreparation {
    deployment_id: String,
    resolved: ResolvedModelLaunch,
    ticket: PreparationTicket,
    operation: LifecycleOperationToken,
    prepared: ModelArtifactPreparation,
    downloaded: bool,
}

struct EngineAcquisitionCommit<'a> {
    deployment_id: &'a str,
    ticket: &'a PreparationTicket,
    operation: &'a LifecycleOperationToken,
    prepared: ModelArtifactPreparation,
    announce: bool,
    result: Result<(), ArtifactPreparationError>,
}

#[derive(Clone, Copy)]
enum ServingTargetUpdate {
    Retain,
    Upsert,
}

enum PausedObservation {
    Absent,
    Exact(TargetObservation),
    Stale(TargetObservation),
}

fn paused_observation(
    site: &dotcore_proto::dotcore::site::v1::Site,
    artifacts: &ArtifactManager,
    desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    observation: Option<TargetObservation>,
) -> Result<PausedObservation, ModelLifecycleError> {
    let Some(observation) = observation else {
        return Ok(PausedObservation::Absent);
    };
    let identity = observation_identity(&observation.observation)
        .ok_or_else(|| configuration("Runtime returned an inconclusive paused observation"))?;
    if observation.execution_target_id
        != desired
            .placement
            .as_ref()
            .ok_or_else(|| configuration("local model deployment has no exact placement"))?
            .execution_target_id
        || identity.correlation.owner_id != desired.model_deployment_id
    {
        return Err(configuration(
            "Runtime returned ownership evidence that conflicts with the paused deployment",
        ));
    }
    let target = selected_target(site, desired)?;
    let resolved = resolved_launch(desired)?;
    let artifacts = artifacts.expected_model_paths(&resolved.artifacts)?;
    let launch = workload_launch(desired, target, &artifacts)?;
    if identity.correlation == launch.correlation {
        Ok(PausedObservation::Exact(observation))
    } else {
        Ok(PausedObservation::Stale(observation))
    }
}

pub(super) fn paused_initial_state(
    site: &dotcore_proto::dotcore::site::v1::Site,
    artifacts: &ArtifactManager,
    desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    observation: Option<TargetObservation>,
) -> Result<dotcore_proto::dotcore::model::v1::ModelDeploymentState, ModelLifecycleError> {
    match paused_observation(site, artifacts, desired, observation)? {
        PausedObservation::Stale(_) => Ok(unavailable_state(None)),
        PausedObservation::Exact(TargetObservation {
            observation:
                WorkloadObservation::Starting(_)
                | WorkloadObservation::Running(_)
                | WorkloadObservation::Stopping(_)
                | WorkloadObservation::Unusable { exit: None, .. },
            ..
        }) => Ok(pausing_state(None)),
        PausedObservation::Absent
        | PausedObservation::Exact(TargetObservation {
            observation:
                WorkloadObservation::Stopped { .. }
                | WorkloadObservation::Unusable { exit: Some(_), .. }
                | WorkloadObservation::Absent(_),
            ..
        }) => Ok(paused_state(None)),
        PausedObservation::Exact(TargetObservation {
            observation: WorkloadObservation::Unknown { .. },
            ..
        }) => Err(configuration(
            "Runtime returned an inconclusive paused observation",
        )),
    }
}

/// What one reconcile pass works from, read at its start.
struct PassSnapshot {
    site: dotcore_proto::dotcore::site::v1::Site,
    current: BTreeMap<String, CurrentModelDeployment>,
    /// Each declared deployment's observed workload, by deployment.
    observations: BTreeMap<String, TargetObservation>,
    /// Owned workloads no declared deployment claims, by owner.
    orphans: BTreeMap<String, TargetObservation>,
}

/// What reconciling one deployment leaves for the rest of the pass: whether it awaits another
/// pass, and the serving target it made ready.
struct DeploymentOutcome<'a> {
    pending: bool,
    ready: Option<ReadyDeployment<'a>>,
}

impl DeploymentOutcome<'_> {
    fn pending(pending: bool) -> Self {
        Self {
            pending,
            ready: None,
        }
    }
}

/// A ready serving target to publish, whether it just became ready, and the operation that
/// observed it.
type ReadyDeployment<'a> = (ReadyServingTarget<'a>, bool, LifecycleOperationToken);

struct RecordedWorkloadObservation<'a> {
    pending: bool,
    ready_transition: bool,
    ready_target: Option<ReadyServingTarget<'a>>,
    operation: LifecycleOperationToken,
}

/// A deployment's engine after this pass acted on it: what the runtime reports, and the crash
/// failure to record when its engine stopped on its own and is not started again.
#[derive(Debug)]
struct TransitionedWorkload {
    observation: WorkloadObservation,
    crash: Option<CrashFailure>,
}

impl From<WorkloadObservation> for TransitionedWorkload {
    fn from(observation: WorkloadObservation) -> Self {
        Self {
            observation,
            crash: None,
        }
    }
}

impl super::ModelRealizer {
    /// Starts the observer that reconciles desired deployments with runtime observations.
    pub(crate) fn start_observer(&self) {
        let mut started = self
            .inner
            .observer_started
            .lock()
            .unwrap_or_else(|value| value.into_inner());
        if *started {
            return;
        }
        *started = true;
        drop(started);
        let inner = Arc::downgrade(&self.inner);
        let wakeup = Arc::clone(&self.inner.wakeup);
        let schedule = self.inner.timing.reconcile;
        let clock = Arc::clone(&self.inner.clock);
        let task_span = info_span!("model_observer", operation = "model_observer");
        let observer_span = task_span.clone();
        tokio::spawn(
            async move {
                let mut cadence = ReconcileCadence::new(schedule);
                let mut awaiting_view = false;
                loop {
                    let Some(inner) = inner.upgrade() else {
                        info!(
                            parent: &observer_span,
                            operation = "model_observer",
                            outcome = "stopped",
                            state = "dropped",
                            "model observer stopped",
                        );
                        return;
                    };
                    let result = inner.reconcile().await;
                    let awaits_view = result
                        .as_ref()
                        .is_err_and(ModelLifecycleError::awaits_desired_view);
                    if awaits_view != awaiting_view {
                        emit_desired_view_wait(&observer_span, awaits_view);
                        awaiting_view = awaits_view;
                    }
                    let state = match result {
                        Err(_) if awaits_view => ReconcileOutcome::Pending,
                        Ok(state) => {
                            debug!(
                                parent: &observer_span,
                                operation = "model_reconcile",
                                outcome = "success",
                                state = ?state,
                                "model reconciliation completed",
                            );
                            state
                        }
                        Err(error) => {
                            emit_observer_failure(&observer_span, &error);
                            ReconcileOutcome::Pending
                        }
                    };
                    let delay = cadence.next_delay(state);
                    drop(inner);
                    tokio::select! {
                        _ = wakeup.notified() => cadence.reset(),
                        () = clock.sleep(delay) => {},
                    }
                }
            }
            .instrument(task_span),
        );
    }
}

/// The runtime's view of a site execution target: its node and accelerator devices.
fn runtime_execution_target(
    target: &dotcore_proto::dotcore::site::v1::ExecutionTarget,
) -> Result<dotcore_runtime::ExecutionTarget, ModelLifecycleError> {
    Ok(dotcore_runtime::ExecutionTarget {
        managed_node_id: dotcore_domain::SiteNodeId::parse(&target.site_node_id).map_err(
            |error| {
                ModelLifecycleError::Configuration(
                    anyhow::Error::new(error).context("execution target node identity is invalid"),
                )
            },
        )?,
        accelerator_device_ids: target.accelerator_device_ids.clone(),
    })
}

/// Logs whether a deployment's recorded status changed from `previous` to `lifecycle`.
fn log_lifecycle_transition(
    desired: &dotcore_proto::dotcore::model::v1::ModelDeploymentDeclaration,
    previous: Option<ModelDeploymentStatus>,
    lifecycle: ModelDeploymentStatus,
    transitioned: bool,
) {
    if transitioned {
        info!(
            event_kind = "model_lifecycle_transition",
            deployment_id = %desired.model_deployment_id,
            previous_state = ?previous,
            next_state = ?lifecycle,
            "model deployment lifecycle transitioned",
        );
    } else {
        debug!(event_kind = "model_lifecycle_unchanged", deployment_id = %desired.model_deployment_id, state = ?lifecycle, "model deployment lifecycle unchanged");
    }
}

/// Reports the observer entering or leaving the wait for a desired view from the site manager.
fn emit_desired_view_wait(span: &Span, waiting: bool) {
    if waiting {
        warn!(
            parent: span,
            operation = "model_reconcile",
            outcome = "awaiting_desired_view",
            "model reconciliation is waiting for a desired view from the site manager",
        );
    } else {
        info!(
            parent: span,
            operation = "model_reconcile",
            outcome = "desired_view_available",
            "model reconciliation resumed with a desired view from the site manager",
        );
    }
}

fn emit_observer_failure(span: &Span, error: &ModelLifecycleError) {
    error!(
        parent: span,
        operation = "model_reconcile",
        outcome = "failed",
        error_kind = match error.category() {
            crate::model::lifecycle::ModelLifecycleErrorCategory::OutcomeUncertain => "outcome_uncertain",
            _ => "reconciliation",
        },
        "model reconciliation failed",
    );
}

/// Returns whether a workload-realization failure is a stable capability or contract mismatch that
/// will not clear without a new deployment mutation, so the deployment is recorded `Failed`
/// instead of retried.
fn is_definitive_realization_failure(error: &ModelLifecycleError) -> bool {
    let ModelLifecycleError::Runtime(RuntimeTargetError::Adapter { source, .. }) = error else {
        return false;
    };
    matches!(
        source,
        RuntimeBackendError::ExecutionPlatformUnavailable
            | RuntimeBackendError::TargetPlatformMismatch { .. }
            | RuntimeBackendError::ExecutionTargetMismatch { .. }
            | RuntimeBackendError::ImagePlatformMismatch { .. }
            | RuntimeBackendError::HostSharedIpcUnavailable
            | RuntimeBackendError::LogCapabilityUnavailable
            | RuntimeBackendError::UnsupportedExecutableArtifact { .. }
    )
}

fn realization_failure_reason(error: &ModelLifecycleError) -> String {
    if let ModelLifecycleError::Runtime(RuntimeTargetError::Adapter { source, .. }) = error {
        source.to_string()
    } else {
        error.to_string()
    }
}

/// A wait on the observer's wakeup from inside a pass. A wakeup the pass consumes is raised again
/// once the wait is dropped, so the observer runs another pass for the change instead of waiting
/// for the safety scan.
pub(super) struct PassWakeup<'a> {
    wakeup: &'a Notify,
    consumed: bool,
}

impl<'a> PassWakeup<'a> {
    pub(super) fn new(wakeup: &'a Notify) -> Self {
        Self {
            wakeup,
            consumed: false,
        }
    }

    /// Waits for the next wakeup and keeps it to raise again.
    pub(super) async fn notified(&mut self) {
        self.wakeup.notified().await;
        self.consumed = true;
    }
}

impl Drop for PassWakeup<'_> {
    fn drop(&mut self) {
        if self.consumed {
            self.wakeup.notify_one();
        }
    }
}

async fn replace_stale_workload_admitted(
    runtimes: &RuntimeTargetMap,
    token: &LifecycleOperationToken,
    stale: StaleWorkload,
) -> Result<(), ModelLifecycleError> {
    if stale.stop {
        runtimes
            .stop_workload_admitted(
                token,
                &stale.execution_target_id,
                &stale.workload.workload_id,
            )
            .await?;
        runtimes.commit_operation(token, || ())?;
    }
    if stale.remove {
        runtimes
            .remove_workload_admitted(
                token,
                &stale.execution_target_id,
                &stale.workload.workload_id,
            )
            .await?;
        runtimes.commit_operation(token, || ())?;
    }
    Ok(())
}

/// Values startup output and failure text never show: the deployment's secret engine parameter
/// values and the literal values of sensitive environment variables.
fn protected_startup_values(
    assignment: &ModelAssignment,
    environment: &BTreeMap<String, dotcore_runtime::WorkloadValue>,
) -> crate::management_logs::ProtectedLogValues {
    // Token values are runtime-resolved paths, hosts, and ports, never owner secrets, so each
    // literal segment of a sensitive value is protected on its own.
    let values = environment
        .iter()
        .filter(|(key, _)| dotcore_catalog::may_carry_secret(key))
        .flat_map(|(_, value)| value.segments())
        .filter_map(|segment| match segment {
            dotcore_runtime::WorkloadValueSegment::Literal(literal) if !literal.is_empty() => {
                Some(literal.clone())
            }
            _ => None,
        })
        .chain(super::launch::protected_values(assignment));
    crate::management_logs::ProtectedLogValues::new(values)
}

#[cfg(test)]
mod tests;
