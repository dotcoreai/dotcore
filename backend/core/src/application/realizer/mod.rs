//! Node-local application realizer that drives runtime workload groups for the deployments
//! assigned to one SiteNode.
//!
//! It runs one serialized observer that reconciles on intent changes, which include linked-route
//! renames projected into its assignments, or on a fixed cadence, and sooner while a deployment
//! boots and its group does not serve yet. It reads intent without
//! mutation authority and never writes or deletes declarations. It also keeps node records:
//! ownership evidence, once-resolved launch identities, and the view each deployment last
//! reconciled, and tracks whether each booting deployment is still starting.

pub(in crate::application) mod accelerator_memory;
mod crash;
pub(in crate::application) mod launch;
pub(in crate::application) mod metrics;
pub(in crate::application) mod node;
pub(in crate::application) mod node_logs;
pub(in crate::application) mod observation;
pub(in crate::application) mod readiness;
pub(in crate::application) mod realization;
pub(in crate::application) mod reconciliation;
pub(in crate::application) mod resources;
mod startup;

use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use dotcore_domain::{
    clock::Clock,
    deployment::launch_pin::LaunchPinResolver,
    timing::{ApplicationTiming, ReconcileCadence, ReconcileOutcome, ReconcileSchedule},
};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tracing::{debug, info, warn};

use crate::application::controller::{ApplicationLifecycleError, InferenceRouteResolver};
use crate::{
    application::repository::CurrentApplicationRepository,
    deployment_logs::{PreparationLogs, WorkloadLifecycle},
    dispatch::application::ApplicationRuntimeMap,
};
use node::ReconciledAssignments;
use realization::{
    ApplicationRealizationInput, ApplicationRealizationResults, NodeRealizationRecords,
};
use startup::StartupTracker;

/// Reconciles assigned application declarations against its node's runtime target map.
///
/// The realizer reads intent only through its realization input, writes only the current records
/// of assigned deployments, and reports completed teardown through its results port. It holds no
/// declaration repository, so it cannot write or delete declarations.
pub(crate) struct ApplicationRealizer {
    pub(super) input: Arc<dyn ApplicationRealizationInput>,
    pub(super) current: Arc<dyn CurrentApplicationRepository>,
    pub(super) results: Arc<dyn ApplicationRealizationResults>,
    pub(super) runtimes: ApplicationRuntimeMap,
    pub(super) publication_host: Ipv4Addr,
    pub(super) launch_pins: Option<Arc<dyn LaunchPinResolver>>,
    pub(super) artifact_manager: Option<dotcore_artifact::ArtifactManager>,
    pub(super) preparation_logs: PreparationLogs,
    pub(super) lifecycle: WorkloadLifecycle,
    pub(super) inference_route_resolver: Arc<dyn InferenceRouteResolver>,
    pub(super) coordination: RealizerCoordination,
    pub(super) node: NodeRealization,
    pub(super) accelerator_attribution: Option<accelerator_memory::GroupAcceleratorAttribution>,
    pub(super) resource_attribution: Option<resources::GroupResourceAttribution>,
    pub(super) startup: StartupTracker,
    pub(super) active_reconciliation: Mutex<Option<tokio_util::sync::CancellationToken>>,
    pub(super) shutdown: tokio_util::sync::CancellationToken,
    observer_started: Mutex<bool>,
    reconcile: ReconcileSchedule,
    pub(super) clock: Arc<dyn Clock>,
}

/// Node realization state: durable node records and the view each deployment last reconciled.
/// Its realization records also guard teardown storage removal, so a node deletes only storage it
/// realized.
pub(super) struct NodeRealization {
    pub(super) records: Arc<dyn NodeRealizationRecords>,
    pub(super) reconciled: ReconciledAssignments,
}

/// Runtime-facing dependencies of one realizer, separate from its owner ports.
pub(super) struct RealizerDependencies {
    pub(super) runtimes: ApplicationRuntimeMap,
    pub(super) publication_host: Ipv4Addr,

    /// Resolver pinning development and locked service sources to launch identities.
    pub(super) launch_pins: Option<Arc<dyn LaunchPinResolver>>,

    /// Image preparation, present only on a node with a Docker application target.
    pub(super) artifact_manager: Option<dotcore_artifact::ArtifactManager>,

    /// Preparation logs each deployment's artifact preparation writes its steps to.
    pub(super) preparation_logs: PreparationLogs,

    /// Workload changes the open log follows of each deployment are told about.
    pub(super) lifecycle: WorkloadLifecycle,
    pub(super) inference_route_resolver: Arc<dyn InferenceRouteResolver>,
    pub(super) node: NodeRealization,
    pub(super) accelerator_attribution: Option<accelerator_memory::GroupAcceleratorAttribution>,

    /// Host resource attribution of the groups this node realizes, read with each hardware
    /// collection.
    pub(super) resource_attribution: Option<resources::GroupResourceAttribution>,

    /// Timing of the observer's passes and of each deployment's startup.
    pub(super) timing: ApplicationTiming,

    /// Span within which crashes after ready count against a deployment's crash budget.
    pub(super) crash_window: Duration,

    /// Backend clock the observer waits through.
    pub(super) clock: Arc<dyn Clock>,
}

/// Serialization of one realizer's reconciliation passes and the wakeup that schedules the next.
pub(super) struct RealizerCoordination {
    pub(super) operation: AsyncMutex<()>,
    pub(super) wakeup: Arc<Notify>,
}

impl ApplicationRealizer {
    pub(super) fn new(
        input: Arc<dyn ApplicationRealizationInput>,
        current: Arc<dyn CurrentApplicationRepository>,
        results: Arc<dyn ApplicationRealizationResults>,
        dependencies: RealizerDependencies,
    ) -> Self {
        let wakeup = input.register_change_listener();
        Self {
            input,
            current,
            results,
            runtimes: dependencies.runtimes,
            publication_host: dependencies.publication_host,
            launch_pins: dependencies.launch_pins,
            artifact_manager: dependencies.artifact_manager,
            preparation_logs: dependencies.preparation_logs,
            lifecycle: dependencies.lifecycle,
            inference_route_resolver: dependencies.inference_route_resolver,
            coordination: RealizerCoordination {
                operation: AsyncMutex::new(()),
                wakeup,
            },
            node: dependencies.node,
            accelerator_attribution: dependencies.accelerator_attribution,
            resource_attribution: dependencies.resource_attribution,
            startup: StartupTracker::new(
                dependencies.timing.startup_window,
                dependencies.crash_window,
            ),
            active_reconciliation: Mutex::new(None),
            shutdown: tokio_util::sync::CancellationToken::new(),
            observer_started: Mutex::new(false),
            reconcile: dependencies.timing.reconcile,
            clock: dependencies.clock,
        }
    }

    /// Starts one serialized observer that reconciles on intent or cadence wakeups.
    pub(super) fn start_observer(realizer: &Arc<Self>) {
        if !realizer.claim_observer_start() {
            debug!(
                event_kind = "application_observer_noop",
                reason = "already_started",
                "Application observer start was already claimed"
            );
            return;
        }
        info!(
            event_kind = "application_observer_started",
            "Application observer started"
        );
        tokio::spawn(observer_loop(ObserverDependencies {
            realizer: Arc::downgrade(realizer),
            desired_wakeup: Arc::clone(&realizer.coordination.wakeup),
            reconcile: realizer.reconcile,
            clock: Arc::clone(&realizer.clock),
        }));
    }

    /// Returns the token cancelled when the composed realizer is dropped.
    pub(super) fn shutdown_token(&self) -> tokio_util::sync::CancellationToken {
        self.shutdown.clone()
    }

    fn claim_observer_start(&self) -> bool {
        let mut started = self
            .observer_started
            .lock()
            .unwrap_or_else(|value| value.into_inner());
        if *started {
            return false;
        }
        *started = true;
        true
    }
}

struct ObserverDependencies {
    realizer: std::sync::Weak<ApplicationRealizer>,
    desired_wakeup: Arc<Notify>,
    reconcile: ReconcileSchedule,
    clock: Arc<dyn Clock>,
}

async fn observer_loop(observer: ObserverDependencies) {
    let mut cadence = ReconcileCadence::new(observer.reconcile);
    loop {
        let Some(realizer) = observer.realizer.upgrade() else {
            return;
        };
        let result = realizer.reconcile().await;
        let delay = cadence.next_delay(record_observer_reconciliation(result));
        drop(realizer);
        if wait_for_observer_wakeup(&observer.desired_wakeup, observer.clock.as_ref(), delay).await
        {
            cadence.reset();
        }
    }
}

/// Whether a reconciliation pass left a deployment waiting for its primary endpoint.
/// Logs one observer pass outcome and returns its state; a failed pass is retried at the settled
/// cadence.
fn record_observer_reconciliation(
    result: Result<ReconcileOutcome, ApplicationLifecycleError>,
) -> ReconcileOutcome {
    match result {
        Err(source) => {
            warn!(event_kind = "application_observer_reconciliation_failed", error = ?source, "Application observer reconciliation failed");
            ReconcileOutcome::Settled
        }
        Ok(state) => {
            debug!(
                event_kind = "application_observer_reconciliation_completed",
                state = ?state,
                "Application observer reconciliation completed"
            );
            state
        }
    }
}

/// Waits for the next intent change or `delay` on `clock`, and returns whether intent changed.
pub(super) async fn wait_for_observer_wakeup(
    desired_wakeup: &Notify,
    clock: &dyn Clock,
    delay: Duration,
) -> bool {
    let (reason, desired_change) = tokio::select! {
        _ = desired_wakeup.notified() => ("desired_change", true),
        () = clock.sleep(delay) => ("cadence", false),
    };
    debug!(
        event_kind = "application_observer_wakeup",
        reason, "Application observer scheduled reconciliation"
    );
    desired_change
}
