//! Records one telemetry launch line per engine start of the node's local model deployments.
//!
//! The node owns each launch's key: the deployment, its lifecycle generation and an engine start
//! number counted from one within the generation, so a crash restart is a new launch with its own
//! started context and ready time. Every engine start is polled for memory by its own background
//! task, from engine start until its engine ends, reading GPU and host memory together at the
//! startup interval until it is ready and at the ready interval after. When startup ends, ready or
//! not, the launch line is written with the start peak, the ready reading and the engine's own
//! figures; a ready engine's line is written again, with the same record identity, in each new day
//! file while it runs. Once ready, its readings also make a memory line per hour since ready and a
//! stop line when the engine ends.
//!
//! After a backend restart, a running engine the node finds again is matched to its launch line on
//! disk by its workload instance identity, so it keeps its start number and ready time. One with
//! no matching line, as when the backend stopped during startup or the line was lost, is a launch
//! whose start and free memory before it are unknown, numbered after the generation's highest
//! number given out. A ready launch on disk whose engine is gone gets its stop line once the
//! node's workloads are discovered.
//!
//! The node reports each launch's key and ready time in its deployment status. The task publishes
//! them as it learns them, which can be after the engine is ready, and tells the registered
//! observers so the status is reported without waiting for another change. A start number is kept
//! on disk before it is published, so it is never given out again. Nothing is published for a
//! launch that ended or was replaced.
//!
//! Launch hooks never wait for measurements or writes. A pre-start reading runs alongside the
//! runtime's own startup work; readings or required storage facts not available at the cutoff
//! stay unknown. The launch task handles the remaining reads and writes.

use std::{
    collections::BTreeMap,
    future::Future,
    ops::Range,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use dotcore_domain::{
    ResolvedAccelerators,
    clock::Clock,
    hardware_observation::{HardwareSnapshotSource, MemorySample},
    host_process::HostProcessIdentity,
    timing::TelemetryTiming,
};
use dotcore_proto::dotcore::{
    model::private::v1::ModelAssignment,
    model::v1::{
        ModelCatalogSource, ModelDeploymentDeclaration, ResolvedLocalModelDeploymentSnapshot,
    },
    observation::v1::{
        AcceleratorFacts, AcceleratorMemoryArchitecture, HardwareSnapshot, HostFacts,
        accelerator_observation, host_observation,
    },
    site::v1::ExecutionTarget,
    telemetry::record::v1::{
        AttributedScope, Build, CatalogOrigin, Eligibility, EngineCacheState, Gpu, LaunchKey,
        LaunchLine, LaunchSource, Machine, MemoryArchitecture, MemoryLine, PoolBytes, RecordLine,
        StartedContext, Startup, StartupExtractionOutcome as Extraction, StartupFailure,
        StartupFailureReason, StartupObservationStatus, StartupOutcome, StartupStage,
        StartupStageKind, StartupTimingSource, record_line::Line, startup::EngineFigures,
    },
};
use dotcore_runtime::{
    ObservedWorkload, RuntimeLogHistory, RuntimeLogQuery, RuntimeLogSource,
    RuntimeWorkloadLogQuery, WorkloadId, WorkloadObservation, WorkloadStartObserver,
    WorkloadStorageAttachment, WorkloadStorageKey,
};
use dotcore_site::node::hardware_inventory::HardwareCollection;
use tokio::sync::{Notify, OnceCell, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use self::memory_lines::{Closing, DiscoveredState, DiscoveredWorkload, MemoryHours, OpenLaunches};
use super::accelerator_memory::ProcessMemoryPort;
use crate::{
    dispatch::model::RuntimeTargetMap,
    hardware::{
        attribution::{AttributionSource, attributed_memory_scope},
        memory_reading::{AttributedGpus, HostScope, ReadingGpu, ScheduledPeak, StartupCharge},
    },
    inference::InferenceFuture,
    model::engine::{
        EngineIntegrationRegistry, resolved_launch::ResolvedModelLaunch,
        started_context::StartupOutput, startup_facts::read_startup_diagnostics,
        startup_refusal::StartupRefusal,
    },
    telemetry::{ReadBackLines, RecordedLine, TelemetrySink, new_record_id, record_day},
};

mod acquisition;
mod memory_lines;
mod startup;

use acquisition::{Capture, Profile, Readers, read};
use startup::{Early, Window};
use tokio::time::Instant;

/// Bound on one memory reading's hardware or runtime read, a real I/O call; a reading that takes
/// longer reads as unavailable.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// A pre-start hardware read that began longer ago is too old to describe the start.
const START_READ_TIMEOUT: Duration = Duration::from_secs(1);

/// Bound on reading the engine's own startup figures from its output before the launch line is
/// written without them.
const FIGURES_TIMEOUT: Duration = Duration::from_secs(30);

/// Bound on the check of whether an engine's cache exists before it starts. The runtime answers a
/// local folder lookup at once; past this the start goes on and the cache state stays unknown.
pub(crate) const ENGINE_CACHE_CHECK_TIMEOUT: Duration = Duration::from_secs(1);

/// Closings of open launches on disk waiting for their task; more are dropped, since a stalled disk
/// must never hold up reconciliation, and a later pass discovers the workloads again.
const CLOSING_QUEUE: usize = 64;

/// Called when a launch's published identity changes.
pub(super) type ChangeObserver = Arc<dyn Fn() + Send + Sync>;

/// Engine startup figures read once when an engine becomes ready.
pub(super) type EngineFiguresFuture = Pin<Box<dyn Future<Output = EngineReport> + Send>>;

pub(super) struct EngineReport {
    figures: Option<EngineFigures>,
    stages: Vec<StartupStage>,
    extraction: Extraction,
}

impl EngineReport {
    fn unavailable(extraction: Extraction) -> Self {
        Self {
            figures: None,
            stages: Vec::new(),
            extraction,
        }
    }
}

/// An optional, attempt-scoped read to classify an engine's failed startup.
pub(super) type StartupRefusalRead = Box<
    dyn FnOnce(
            std::ops::Range<SystemTime>,
        ) -> futures_util::future::BoxFuture<'static, Option<StartupRefusal>>
        + Send,
>;

/// What launch lines are recorded with on this node.
pub(crate) struct LaunchRecording {
    pub(crate) sink: Arc<dyn TelemetrySink>,

    /// Light reader of the node's host and accelerator memory with the processes on each device.
    pub(crate) memory: Arc<dyn HardwareSnapshotSource + Send + Sync>,

    /// Dotcore source revision of a packaged node; `None` on a development build.
    pub(crate) node_revision: Option<String>,

    pub(crate) timing: TelemetryTiming,

    /// Backend clock readings are scheduled and stamped on.
    pub(crate) clock: Arc<dyn Clock>,
}

/// The launches of the node's deployments, at most one running engine each.
pub(super) struct LaunchRecords {
    context: Arc<RecordingContext>,
    launches: Mutex<BTreeMap<String, TrackedLaunch>>,

    /// Queue of the task closing the open launches on disk, started by the first closing.
    closings: Mutex<Option<mpsc::Sender<Closing>>>,

    /// Cancelled when the records are dropped, ending the closing task.
    cancellation: CancellationToken,
}

impl LaunchRecords {
    pub(super) fn new(
        recording: LaunchRecording,
        runtime: Option<Arc<dyn ProcessMemoryPort>>,
    ) -> Self {
        Self {
            context: Arc::new(RecordingContext {
                readers: Readers::new(),
                recording,
                runtime,
                starts: Mutex::new(BTreeMap::new()),
                disk: OnceCell::new(),
                keying: Mutex::new(None),
                observers: Mutex::new(Vec::new()),
                may_hold_open: AtomicBool::new(true),
                #[cfg(test)]
                finished: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                closings_done: std::sync::atomic::AtomicUsize::new(0),
            }),
            launches: Mutex::new(BTreeMap::new()),
            closings: Mutex::new(None),
            cancellation: CancellationToken::new(),
        }
    }

    /// Starts a best-effort memory read for this attempt, after any previous engine was released.
    /// A busy or slow reader cannot hold the runtime start or supply evidence after it.
    pub(super) fn observe_start(
        &self,
        collection: HardwareCollection,
        storage: &[WorkloadStorageAttachment],
        target: &ExecutionTarget,
    ) -> EngineStartObservation {
        let clock = &self.context.recording.clock;
        let deadline = clock.now() + START_READ_TIMEOUT;
        let memory = Arc::clone(&self.context.readers.hardware)
            .try_acquire_owned()
            .ok()
            .map(|permit| {
                let (sample, result) = oneshot::channel();
                let memory = Arc::clone(&self.context.recording.memory);
                let clock = Arc::clone(clock);
                tokio::task::spawn_blocking(move || {
                    // Keep the permit until the physical read returns, even if the launch moved on.
                    let _permit = permit;
                    if !sample.is_closed() && clock.now() <= deadline {
                        let _ = sample.send(memory.sample_memory());
                    }
                });
                result
            });
        EngineStartObservation {
            clock: Arc::clone(clock),
            arm: reading_profile(&collection, target)
                .map(|profile| (Arc::clone(&self.context), profile)),
            collection,
            memory,
            deadline,
            caches: crate::workload_storage::engine_cache_keys(storage)
                .into_iter()
                .map(|key| (key, None))
                .collect(),
            mark: None,
        }
    }

    /// Begins a launch for an engine this node just started, ending the deployment's previous
    /// one if it was still tracked.
    pub(super) fn started(
        &self,
        mut mark: EngineStartMark,
        assignment: &ModelAssignment,
        target: &ExecutionTarget,
        workload: &ObservedWorkload,
    ) {
        let early = mark.early.take().map(Early::handoff);
        self.begin(
            early,
            Some(&mark),
            &mark.collection,
            assignment,
            target,
            workload,
        );
    }

    /// Follows a starting or running engine seen in a reconciliation pass. One the node didn't
    /// start in this process, as after a backend restart or an engine relaunched in place, begins
    /// a rediscovered launch; the tracked one learns its engine process once the runtime names it.
    pub(super) fn observed(
        &self,
        collection: &HardwareCollection,
        assignment: &ModelAssignment,
        target: &ExecutionTarget,
        workload: &ObservedWorkload,
    ) {
        let desired = assignment
            .declaration
            .as_ref()
            .expect("validated model assignment");
        let observed = WorkloadInstance::of(workload);
        {
            let mut launches = self.lock();
            if let Some(tracked) = launches.get_mut(&desired.model_deployment_id)
                && tracked.generation == desired.lifecycle_generation
                && tracked.instance.continues_as(&observed)
            {
                if tracked.instance.process.is_none() && observed.process.is_some() {
                    // Never release the launch lock between matching the start and assigning its root.
                    let mut signals = tracked.shared.signals();
                    signals.process.clone_from(&observed.process);
                    signals.verified_at = Some(self.context.recording.clock.now());
                    drop(signals);
                    tracked.instance = observed;
                    tracked.shared.changed.notify_one();
                }
                return;
            }
        }
        self.begin(None, None, collection, assignment, target, workload);
    }

    /// Captures the recorded start before reading from the engine. A replacement never inherits
    /// the result, even when it reuses the same workload and deployment generation.
    pub(super) fn startup_attempt(
        &self,
        desired: &ModelDeploymentDeclaration,
        workload: &ObservedWorkload,
    ) -> Option<StartupAttempt> {
        let instance = WorkloadInstance::of(workload);
        let launches = self.lock();
        let tracked = launches.get(&desired.model_deployment_id)?;
        (tracked.generation == desired.lifecycle_generation && tracked.instance == instance).then(
            || StartupAttempt {
                shared: Arc::clone(&tracked.shared),
                started_at: tracked.started_at,
            },
        )
    }

    /// Keeps a completed read for the exact start. A context rejection closes startup recording
    /// without implying that the runtime stopped the engine.
    pub(super) fn record_startup(
        &self,
        deployment_id: &str,
        attempt: &StartupAttempt,
        report: StartupReport,
        rejected: bool,
    ) {
        let mut launches = self.lock();
        let Some(tracked) = launches
            .get(deployment_id)
            .filter(|tracked| Arc::ptr_eq(&tracked.shared, &attempt.shared))
        else {
            return;
        };
        let mut signals = tracked.shared.signals();
        if signals.ready.is_some() || signals.end.is_some() {
            return;
        }
        if rejected {
            drop(signals);
            let tracked = launches.remove(deployment_id).expect("matched launch");
            tracked.end(
                LaunchEnd::ReadinessRejected(report),
                self.context.recording.clock.as_ref(),
                None,
                None,
            );
            drop(launches);
            self.context.notify_changed();
        } else {
            signals.startup.get_or_insert(report);
        }
    }

    /// Tells the matching launch that its engine can serve. History supplies independent
    /// timing evidence even when the engine already reported its figures at readiness.
    pub(super) fn ready_for(
        &self,
        desired: &ModelDeploymentDeclaration,
        workload: &ObservedWorkload,
        figures: impl FnOnce(SystemTime, SystemTime) -> Option<EngineFiguresFuture>,
    ) {
        let Some(attempt) = self.startup_attempt(desired, workload) else {
            return;
        };
        let mut signals = attempt.shared.signals();
        if signals.ready.is_some() || signals.end.is_some() {
            return;
        }
        let at = self.context.recording.clock.wall_now();
        let report = signals.startup.take().unwrap_or_default();
        signals.ready = Some(ReadySignal {
            instant: self.context.recording.clock.now(),
            at,
            report,
            figures: attempt
                .started_at
                .and_then(|start| (start < at).then(|| figures(start, at)).flatten()),
        });
        drop(signals);
        attempt.shared.changed.notify_one();
    }

    /// Notes that the runtime is being asked to stop the deployment's tracked engine, seen as
    /// `workload`. The request counts only once the caller confirms that the runtime took it;
    /// `None` when no such engine is tracked or its stop was already requested.
    pub(super) fn stop_requested(
        &self,
        deployment_id: &str,
        workload: &ObservedWorkload,
    ) -> Option<StopRequest> {
        let launches = self.lock();
        let tracked = launches.get(deployment_id).filter(|tracked| {
            tracked
                .instance
                .continues_as(&WorkloadInstance::of(workload))
        })?;
        let mut signals = tracked.shared.signals();
        if signals.stop_requested.is_some() || signals.end.is_some() {
            return None;
        }
        signals.stop_requested = Some(self.context.recording.clock.now());
        Some(StopRequest {
            shared: Arc::clone(&tracked.shared),
            confirmed: false,
        })
    }

    /// Whether the deployment's tracked engine has a stop the runtime was asked for.
    #[cfg(test)]
    pub(super) fn has_stop_request(&self, deployment_id: &str) -> bool {
        self.lock()[deployment_id]
            .shared
            .signals()
            .stop_requested
            .is_some()
    }

    /// Records a stopped engine before its unusable container is replaced. Only a matching
    /// live launch has timing evidence; discovery handles launches left on disk separately.
    pub(super) fn unusable_exit(
        &self,
        deployment_id: &str,
        workload: &ObservedWorkload,
        exit: dotcore_runtime::WorkloadExit,
    ) {
        let mut launches = self.lock();
        let Some(tracked) = launches.get(deployment_id) else {
            return;
        };
        if !tracked
            .instance
            .continues_as(&WorkloadInstance::of(workload))
        {
            return;
        }
        tracked.end(
            LaunchEnd::Exited {
                exit_status: exit.exit_status,
                out_of_memory_killed: exit.out_of_memory_killed,
                refusal: None,
            },
            self.context.recording.clock.as_ref(),
            exit.exited_at,
            None,
        );
        launches.remove(deployment_id);
        drop(launches);
        self.context.notify_changed();
    }

    /// Ends the deployment's launch, which then writes how its startup ended, or its stop line
    /// once ready. `exited_at` is when the runtime saw the engine's last process end, which can be
    /// well before this call. An end with no tracked launch may close the deployment's open launch
    /// on disk.
    pub(super) fn ended(&self, deployment_id: &str, end: LaunchEnd, exited_at: Option<SystemTime>) {
        self.ended_with_refusal(deployment_id, end, exited_at, None);
    }

    /// Ends this launch and lets its task obtain a refusal for that start's own output window.
    pub(super) fn ended_with_refusal(
        &self,
        deployment_id: &str,
        end: LaunchEnd,
        exited_at: Option<SystemTime>,
        refusal: Option<StartupRefusalRead>,
    ) {
        let at = self.context.recording.clock.wall_now();
        let mut launches = self.lock();
        let tracked = launches.remove(deployment_id);
        match tracked {
            Some(tracked) => {
                tracked.end(
                    end,
                    self.context.recording.clock.as_ref(),
                    exited_at,
                    refusal,
                );
                drop(launches);
                self.context.notify_changed();
            }
            None => self.close(Closing::Ended {
                deployment_id: deployment_id.to_owned(),
                end,
                at,
            }),
        }
    }

    /// Tells the open launches on disk what a reconciliation pass discovered: every workload of a
    /// declared deployment, and every orphan the pass removes.
    pub(super) fn discovered<'a>(
        &self,
        workloads: impl IntoIterator<Item = (&'a str, bool, &'a WorkloadObservation)>,
    ) {
        if !self.context.may_hold_open.load(Ordering::Relaxed) {
            return;
        }
        let workloads = workloads
            .into_iter()
            .map(|(deployment_id, declared, observation)| {
                let (instance, state) = match observation {
                    WorkloadObservation::Starting(workload)
                    | WorkloadObservation::Running(workload)
                    | WorkloadObservation::Stopping(workload)
                    | WorkloadObservation::Unusable {
                        workload,
                        exit: None,
                    } => (WorkloadInstance::of(workload), DiscoveredState::Running),
                    WorkloadObservation::Unusable {
                        workload,
                        exit: Some(exit),
                    } => (
                        WorkloadInstance::of(workload),
                        DiscoveredState::Stopped {
                            exit_status: exit.exit_status,
                        },
                    ),
                    WorkloadObservation::Stopped {
                        workload,
                        exit_status,
                        ..
                    } => (
                        WorkloadInstance::of(workload),
                        DiscoveredState::Stopped {
                            exit_status: *exit_status,
                        },
                    ),
                    WorkloadObservation::Absent(workload) => {
                        (WorkloadInstance::of(workload), DiscoveredState::Absent)
                    }
                    WorkloadObservation::Unknown { workload_id, .. } => (
                        WorkloadInstance {
                            workload_id: workload_id.0.clone(),
                            process: None,
                        },
                        DiscoveredState::Unknown,
                    ),
                };
                DiscoveredWorkload {
                    deployment_id: deployment_id.to_owned(),
                    declared,
                    instance,
                    state,
                }
            })
            .collect();
        self.close(Closing::Discovered {
            workloads,
            at: self.context.recording.clock.wall_now(),
        });
    }

    /// Begins tracking a launch: of an engine this node started at `mark`, or of one found
    /// running without it. A launch of the deployment still tracked is replaced: by a new
    /// lifecycle generation, which Dotcore stopped it for, or within its generation by an engine
    /// found in its place, whose own end went unseen.
    fn begin(
        &self,
        early: Option<startup::Handoff>,
        mark: Option<&EngineStartMark>,
        collection: &HardwareCollection,
        assignment: &ModelAssignment,
        target: &ExecutionTarget,
        workload: &ObservedWorkload,
    ) {
        let Some(source) = recorded_source(target, workload) else {
            return;
        };
        let desired = assignment
            .declaration
            .as_ref()
            .expect("validated model assignment");
        let facts = match launch_facts(
            &self.context.recording,
            assignment,
            collection,
            mark.and_then(|mark| mark.before_start.as_ref()),
            mark.and_then(|mark| mark.engine_cache),
            target,
            source,
        ) {
            Ok(facts) => facts,
            Err(error) => {
                debug!(
                    event_kind = "telemetry_launch_unrecorded",
                    deployment_id = %desired.model_deployment_id,
                    error = %error,
                    "engine start is not recorded: its launch could not be resolved"
                );
                return;
            }
        };
        let instance = WorkloadInstance::of(workload);
        let returned = self.context.recording.clock.now();
        let shared = Arc::new(LaunchShared::new(
            instance.process.clone(),
            returned,
            mark.map(|m| m.instant),
        ));
        let cancellation = CancellationToken::new();
        let plan = LaunchPlan {
            key: (
                desired.model_deployment_id.clone(),
                desired.lifecycle_generation,
            ),
            origin: mark.map_or(Origin::Rediscovered, |mark| Origin::Started {
                at: mark.at,
                instant: mark.instant,
            }),
            early,
            returned,
            workload_id: workload.workload_id.clone(),
            // An engine found running was read with its memory already taken: nothing is known
            // of the memory free before it started.
            facts,
        };
        let mut launches = self.lock();
        let replaced = launches.insert(
            desired.model_deployment_id.clone(),
            TrackedLaunch {
                started_at: mark.map(|mark| mark.at),
                generation: desired.lifecycle_generation,
                instance,
                shared: Arc::clone(&shared),
                cancellation: cancellation.clone(),
            },
        );
        if let Some(replaced) = &replaced {
            let end = if replaced.generation == desired.lifecycle_generation {
                LaunchEnd::Unknown
            } else {
                LaunchEnd::Stopped
            };
            replaced.end(end, self.context.recording.clock.as_ref(), None, None);
        }
        let (keyed, next) = oneshot::channel();
        let previous = self
            .context
            .keying
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(next);
        drop(launches);
        if replaced.is_some() {
            self.context.notify_changed();
        }
        tokio::spawn(record_launch(
            Arc::clone(&self.context),
            plan,
            shared,
            KeyingTurn { previous, keyed },
            cancellation,
        ));
    }

    /// Queues a closing for the task that closes the open launches on disk, starting it on first
    /// use; nothing is queued once no launch on disk is left open.
    fn close(&self, closing: Closing) {
        if !self.context.may_hold_open.load(Ordering::Relaxed) {
            return;
        }
        let mut closings = self
            .closings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sender = closings.get_or_insert_with(|| {
            let (sender, receiver) = mpsc::channel(CLOSING_QUEUE);
            tokio::spawn(close_open_launches(
                Arc::clone(&self.context),
                receiver,
                self.cancellation.clone(),
            ));
            sender
        });
        if sender.try_send(closing).is_err() {
            debug!(
                event_kind = "telemetry_closing_dropped",
                "open launch closing dropped: earlier ones are still being written"
            );
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, TrackedLaunch>> {
        self.launches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the deployment's current launch is still starting: tracked, not yet ready and not
    /// ended.
    pub(super) fn starting(&self, deployment_id: &str) -> bool {
        self.lock().get(deployment_id).is_some_and(|tracked| {
            let signals = tracked.shared.signals();
            signals.ready.is_none() && signals.end.is_none()
        })
    }

    /// The identity of the deployment's current launch for `generation`, once its task has keyed
    /// it; `None` before, and after the launch ended or was replaced.
    pub(super) fn identity(&self, deployment_id: &str, generation: u64) -> Option<LaunchIdentity> {
        self.lock()
            .get(deployment_id)
            .filter(|tracked| tracked.generation == generation)
            .and_then(|tracked| tracked.shared.signals().identity.clone())
    }

    /// Registers `observer`, called after each change of a launch's published identity, which
    /// readers then read again. Observers only signal; they never block.
    pub(super) fn register_change_observer(&self, observer: ChangeObserver) {
        self.context
            .observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(observer);
    }

    #[cfg(test)]
    fn ready(
        &self,
        deployment_id: &str,
        context: Option<dotcore_proto::dotcore::model::v1::StartedContext>,
        figures: impl FnOnce() -> EngineFiguresFuture,
    ) {
        let launches = self.lock();
        let tracked = launches.get(deployment_id).expect("recorded launch");
        let mut signals = tracked.shared.signals();
        if signals.ready.is_some() || signals.end.is_some() {
            return;
        }
        signals.ready = Some(ReadySignal {
            instant: self.context.recording.clock.now(),
            at: self.context.recording.clock.wall_now(),
            report: StartupReport {
                context: context.map(|context| StartedContext {
                    total_context_tokens: context.total_context_tokens,
                    context_tokens_per_request: context.context_tokens_per_request,
                    ..StartedContext::default()
                }),
                figures: None,
            },
            figures: Some(figures()),
        });
        drop(signals);
        tracked.shared.changed.notify_one();
    }
}

impl Drop for LaunchRecords {
    fn drop(&mut self) {
        self.cancellation.cancel();
        for tracked in self
            .launches
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            tracked.cancellation.cancel();
        }
    }
}

/// In-flight evidence for a single runtime start. The runtime seals it before the engine can run.
pub(super) struct EngineStartObservation {
    clock: Arc<dyn Clock>,
    collection: HardwareCollection,
    memory: Option<oneshot::Receiver<MemorySample>>,
    deadline: tokio::time::Instant,
    caches: BTreeMap<WorkloadStorageKey, Option<bool>>,
    mark: Option<EngineStartMark>,
    arm: Option<(Arc<RecordingContext>, Profile)>,
}

impl EngineStartObservation {
    /// Takes the mark if the runtime reached the start boundary.
    pub(super) fn into_mark(self) -> Option<EngineStartMark> {
        self.mark
    }
}

impl WorkloadStartObserver for EngineStartObservation {
    fn storage_checked(&mut self, key: WorkloadStorageKey, existed: bool) {
        if self.mark.is_none()
            && let Some(first) = self.caches.get_mut(&key)
        {
            first.get_or_insert(existed);
        }
    }

    fn workload_registered(&mut self, id: &WorkloadId) {
        if let Some(early) = self.mark.as_ref().and_then(|mark| mark.early.as_ref()) {
            early.register(id.clone());
        }
    }

    fn before_start(&mut self) {
        if self.mark.is_some() {
            return;
        }
        let before_start = self
            .memory
            .take()
            .and_then(|mut memory| memory.try_recv().ok())
            .filter(|_| self.clock.now() <= self.deadline);
        let engine_cache = if self.caches.values().any(|state| *state == Some(false)) {
            Some(EngineCacheState::Cold)
        } else if !self.caches.is_empty() && self.caches.values().all(|state| *state == Some(true))
        {
            Some(EngineCacheState::Existing)
        } else {
            None
        };
        let instant = self.clock.now();
        self.mark = Some(EngineStartMark {
            instant,
            early: self
                .arm
                .take()
                .map(|(context, profile)| Early::start(context, profile, instant)),
            at: self.clock.wall_now(),
            collection: std::mem::take(&mut self.collection),
            before_start,
            engine_cache,
        });
    }
}

/// The moment just before an engine started, with the node's latest hardware collection then, its
/// memory read then and whether the engine's cache existed.
pub(super) struct EngineStartMark {
    early: Option<Early>,
    instant: Instant,
    at: SystemTime,
    collection: HardwareCollection,

    /// The node's memory read just before the start; `None` when the read failed or ran late.
    before_start: Option<MemorySample>,

    engine_cache: Option<EngineCacheState>,
}

/// How a launch's engine ended.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum LaunchEnd {
    /// Dotcore stopped or replaced the engine.
    Stopped,

    /// The engine exited on its own, with its exit status, whether an out-of-memory killer ended
    /// it, and the refusal it printed. The flag is what a stop after ready records as its reason.
    Exited {
        exit_status: Option<i64>,
        out_of_memory_killed: bool,
        refusal: Option<StartupRefusal>,
    },

    /// The engine reported less context than the deployment needs to serve.
    ReadinessRejected(StartupReport),

    /// Another engine of the deployment took its place before its end was seen, so how it ended
    /// is unknown.
    Unknown,
}

/// A launch's key and ready time as the node holds them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LaunchIdentity {
    pub(super) key: LaunchKey,

    /// When the engine became ready; `None` before, or when its start isn't known.
    pub(super) ready_at: Option<SystemTime>,
}

/// Identifies a recorded start while its engine is being queried.
pub(super) struct StartupAttempt {
    shared: Arc<LaunchShared>,
    pub(super) started_at: Option<SystemTime>,
}

impl StartupAttempt {
    pub(super) fn stage(&self, kind: StartupStageKind, start: Instant, end: Instant) {
        let mut signals = self.shared.signals();
        let Some(origin) = signals.origin else { return };
        if signals.ready.is_some() || signals.end.is_some() || start < origin {
            return;
        }
        signals.stages.stage(StartupStage {
            kind: kind.into(),
            source: StartupTimingSource::RecorderMonotonic.into(),
            status: StartupObservationStatus::Observed.into(),
            span: Some(
                dotcore_proto::dotcore::telemetry::record::v1::LaunchTimeSpan {
                    start_since_launch_ms: Some(acquisition::millis(start - origin)),
                    end_since_launch_ms: Some(acquisition::millis(end - origin)),
                },
            ),
            ..Default::default()
        });
    }
}

/// A stop being asked of the runtime. Dropping it unconfirmed withdraws the request, since a
/// failed or abandoned call doesn't show that the engine was asked to stop.
pub(super) struct StopRequest {
    shared: Arc<LaunchShared>,
    confirmed: bool,
}

impl StopRequest {
    /// The runtime took the request.
    pub(super) fn confirm(mut self) {
        self.confirmed = true;
    }
}

impl Drop for StopRequest {
    fn drop(&mut self) {
        if !self.confirmed {
            self.shared.signals().stop_requested = None;
        }
    }
}

/// Evidence the engine supplied when its started context was read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct StartupReport {
    pub(super) context: Option<StartedContext>,
    pub(super) figures: Option<EngineFigures>,
}
/// One tracked engine start of a deployment.
struct TrackedLaunch {
    generation: u64,
    started_at: Option<SystemTime>,
    instance: WorkloadInstance,
    shared: Arc<LaunchShared>,

    /// Cancelled when the records are dropped, ending the task without a line.
    cancellation: CancellationToken,
}

impl TrackedLaunch {
    fn end(
        &self,
        end: LaunchEnd,
        clock: &dyn Clock,
        exited_at: Option<SystemTime>,
        refusal: Option<StartupRefusalRead>,
    ) {
        let mut signals = self.shared.signals();
        if signals.end.is_none() {
            let (instant, at) = (clock.now(), clock.wall_now());
            let stop_requested = signals
                .stop_requested
                .filter(|_| matches!(end, LaunchEnd::Stopped));
            signals.end = Some(EndSignal {
                end,
                stop_requested,
                at,
                instant,
                exited: exited_at
                    .and_then(|exited_at| instant.checked_sub(at.duration_since(exited_at).ok()?)),
                refusal,
            });
        }
        drop(signals);
        self.shared.changed.notify_one();
    }
}

/// What a launch's hooks tell its task, and the identity the task publishes back.
struct LaunchShared {
    signals: Mutex<Signals>,
    changed: Notify,
}

impl LaunchShared {
    fn new(process: Option<HostProcessIdentity>, now: Instant, origin: Option<Instant>) -> Self {
        Self {
            signals: Mutex::new(Signals {
                verified_at: process.as_ref().map(|_| now),
                origin,
                stages: crate::hardware::StartupTrace::default(),
                process,
                ready: None,
                startup: None,
                stop_requested: None,
                end: None,
                identity: None,
            }),
            changed: Notify::new(),
        }
    }

    fn publish(&self, context: &RecordingContext, identity: LaunchIdentity) {
        let mut signals = self.signals();
        if signals.end.is_none() {
            signals.identity = Some(identity);
            drop(signals);
            context.notify_changed();
        }
    }

    fn signals(&self) -> std::sync::MutexGuard<'_, Signals> {
        self.signals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct Signals {
    origin: Option<Instant>,
    stages: crate::hardware::StartupTrace,
    verified_at: Option<Instant>,
    /// The engine's main process, once the runtime names it.
    process: Option<HostProcessIdentity>,
    ready: Option<ReadySignal>,
    startup: Option<StartupReport>,

    /// When the runtime was asked to stop the engine.
    stop_requested: Option<Instant>,
    end: Option<EndSignal>,
    identity: Option<LaunchIdentity>,
}

/// How and when the launch's engine ended.
struct EndSignal {
    instant: Instant,

    /// When the runtime saw the engine's last process end, on the clock readings are taken on.
    exited: Option<Instant>,

    /// When the runtime was asked for the stop that ended the engine; `None` for any other end.
    stop_requested: Option<Instant>,
    end: LaunchEnd,
    at: SystemTime,
    refusal: Option<StartupRefusalRead>,
}

struct ReadySignal {
    instant: Instant,
    at: SystemTime,
    report: StartupReport,

    /// Taken by the task when it writes the launch line.
    figures: Option<EngineFiguresFuture>,
}

impl ReadySignal {
    /// The ready time, context and figures read for the launch line; the figures only once.
    fn take(
        &mut self,
    ) -> (
        SystemTime,
        Instant,
        StartupReport,
        Option<EngineFiguresFuture>,
    ) {
        (self.at, self.instant, self.report, self.figures.take())
    }
}

/// The runtime's identity of one engine instance: its workload and, once known, its main process,
/// which a relaunch in place changes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkloadInstance {
    workload_id: String,
    process: Option<HostProcessIdentity>,
}

impl WorkloadInstance {
    fn of(workload: &ObservedWorkload) -> Self {
        Self {
            workload_id: workload.workload_id.0.clone(),
            process: workload.host_process.clone(),
        }
    }

    /// The identity a launch line records, which a rediscovered engine is matched by.
    fn recorded(&self) -> String {
        match &self.process {
            Some(process) => format!(
                "{}#{}-{}",
                self.workload_id, process.process_id, process.process_start_token
            ),
            None => self.workload_id.clone(),
        }
    }

    /// Whether an observed instance is still this one; an unnamed process is unknown, not
    /// different.
    fn continues_as(&self, observed: &Self) -> bool {
        self.workload_id == observed.workload_id
            && (self.process.is_none()
                || observed.process.is_none()
                || self.process == observed.process)
    }
}

/// Whether the launch's engine was started by this node process or found running.
#[derive(Clone, Copy, Debug)]
enum Origin {
    Started { at: SystemTime, instant: Instant },
    Rediscovered,
}

/// Everything a launch's task needs, fixed when the launch begins.
struct LaunchPlan {
    /// Deployment and lifecycle generation.
    key: (String, u64),
    origin: Origin,
    early: Option<startup::Handoff>,
    returned: Instant,
    workload_id: WorkloadId,
    facts: LaunchFacts,
}

/// Launch line facts known when a launch begins, and how its readings are taken.
struct LaunchFacts {
    eligibility: Eligibility,
    build: Build,
    inputs: dotcore_proto::dotcore::telemetry::record::v1::LaunchInputs,
    machine: Machine,
    profile: Profile,
}

/// Shared by every launch's task: the recording, the runtime port and the start numbers.
struct RecordingContext {
    readers: Readers,
    recording: LaunchRecording,
    runtime: Option<Arc<dyn ProcessMemoryPort>>,

    /// Highest engine start number per deployment and generation keyed in this process.
    starts: Mutex<BTreeMap<(String, u64), u64>>,

    /// Launch and memory lines on disk, read once when first needed.
    disk: OnceCell<DiskLaunches>,

    /// Done once the latest launch to begin is keyed. Each task keys after the one begun before
    /// it, so start numbers follow the order engines started in, whichever task runs first.
    keying: Mutex<Option<oneshot::Receiver<()>>>,

    /// Told when a launch's published identity changes.
    observers: Mutex<Vec<ChangeObserver>>,

    /// False once every launch left open on disk is closed or continued, so hooks stop queueing
    /// closings.
    may_hold_open: AtomicBool,

    /// Launch tasks ended and closings handled, which tests wait on before asserting nothing more
    /// is written.
    #[cfg(test)]
    finished: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    closings_done: std::sync::atomic::AtomicUsize,
}

impl RecordingContext {
    async fn disk(&self) -> &DiskLaunches {
        self.disk
            .get_or_init(|| async {
                let sink = Arc::clone(&self.recording.sink);
                // Reading back every day file is blocking file I/O, kept off the executor. The
                // start numbers are read after the files: pruning keeps a file's numbers before
                // it removes the file, so none is missed.
                let (read, floors) = tokio::task::spawn_blocking(move || {
                    let read = sink.recorded_launches_and_memory();
                    (read, sink.start_floors())
                })
                .await
                .unwrap_or_default();
                DiskLaunches::index(read, floors)
            })
            .await
    }

    /// Tells the observers a launch's published identity changed.
    fn notify_changed(&self) {
        let observers = self
            .observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for observer in observers {
            observer();
        }
    }

    /// Reserves a number before any reader learns it. The launch line may be written much
    /// later, or never if the backend stops first.
    async fn reserve_start(&self, key: &(String, u64), disk: &DiskLaunches) -> Option<u64> {
        let minimum = self
            .starts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .copied()
            .unwrap_or(0)
            .max(disk.highest_start(key))
            .checked_add(1)?;
        let sink = Arc::clone(&self.recording.sink);
        let (deployment_id, generation) = key.clone();
        let start = tokio::task::spawn_blocking(move || {
            sink.reserve_start(&deployment_id, generation, minimum)
        })
        .await
        .ok()??;
        self.note_start(key, start);
        Some(start)
    }

    /// Notes a start number found on disk, so later starts number after it.
    fn note_start(&self, key: &(String, u64), start: u64) {
        let mut starts = self
            .starts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let highest = starts.entry(key.clone()).or_insert(0);
        *highest = (*highest).max(start);
    }

    /// Appends a memory line of the launch keyed `key`, with a fresh record identity, to the day
    /// file of `at`.
    async fn write_memory(&self, key: Option<LaunchKey>, line: MemoryLine, at: SystemTime) {
        let line = RecordLine {
            record_id: new_record_id(),
            key,
            line: Some(Line::Memory(line)),
        };
        self.write(line, at).await;
    }

    /// Appends a line to the day file of `at`, off the executor; a failed write is logged by the
    /// sink and never retried.
    async fn write(&self, line: RecordLine, at: SystemTime) -> String {
        let day = record_day(at);
        let sink = Arc::clone(&self.recording.sink);
        let written_day = day.clone();
        let _ = tokio::task::spawn_blocking(move || sink.record_line(&line, &written_day)).await;
        day
    }
}

/// Launch lines on disk by deployment and lifecycle generation, and the ready launches among them
/// with no stop line.
#[derive(Default)]
struct DiskLaunches {
    launches: BTreeMap<(String, u64), Vec<RecordedLine>>,
    open: OpenLaunches,

    /// Highest start number given out or pruned in each generation, kept apart from the day
    /// files.
    start_floors: BTreeMap<(String, u64), u64>,
}

impl DiskLaunches {
    fn index(read: ReadBackLines, start_floors: BTreeMap<(String, u64), u64>) -> Self {
        let mut index = Self {
            open: OpenLaunches::index(&read.lines, read.newest_unread_day.as_deref()),
            start_floors,
            ..Self::default()
        };
        for recorded in read.lines {
            let (Some(key), Some(Line::Launch(_))) = (&recorded.line.key, &recorded.line.line)
            else {
                continue;
            };
            index
                .launches
                .entry((key.deployment_id.clone(), key.lifecycle_generation))
                .or_default()
                .push(recorded);
        }
        index
    }

    /// The highest start number of the generation, on disk or kept apart from the day files.
    fn highest_start(&self, key: &(String, u64)) -> u64 {
        self.launches
            .get(key)
            .into_iter()
            .flatten()
            .filter_map(|recorded| recorded.line.key.as_ref())
            .map(|key| key.engine_start)
            .max()
            .unwrap_or(0)
            .max(self.start_floors.get(key).copied().unwrap_or(0))
    }

    /// The newest launch line of the generation that recorded this workload instance.
    fn find(&self, key: &(String, u64), instance: &str) -> Option<&RecordedLine> {
        self.launches
            .get(key)
            .into_iter()
            .flatten()
            .filter(|recorded| {
                matches!(&recorded.line.line, Some(Line::Launch(launch))
                    if launch.workload_instance_id == instance)
            })
            .max_by_key(|recorded| recorded.line.key.as_ref().map(|key| key.engine_start))
    }
}

/// A launch as its task writes it: its line identity, and its startup until the line is written.
struct RecordedLaunch {
    record: RecordLine,

    /// Day file the launch line was last written to; `None` until startup ends.
    written_day: Option<String>,

    /// When the engine started; `None` for a rediscovered engine with no line on disk.
    started_at: Option<SystemTime>,
    ready_at: Option<SystemTime>,
    window: Option<Window>,

    /// Hours since ready; `None` until ready, and for a launch whose ready time is unknown or
    /// whose stop line is already on disk.
    hours: Option<MemoryHours>,
}

impl RecordedLaunch {
    fn identity(&self) -> LaunchIdentity {
        LaunchIdentity {
            key: self.record.key.clone().unwrap_or_default(),
            ready_at: self.ready_at,
        }
    }

    fn startup_ended(&self) -> bool {
        self.written_day.is_some()
    }

    /// When to read memory after `now`: at the next slot of a launch with hours, else an
    /// `interval` later.
    fn next_reading(&self, now: Instant, interval: Duration) -> Instant {
        self.hours
            .as_ref()
            .map_or(now + interval, |hours| hours.next_reading(now))
    }
}

/// Records one launch from its start, or rediscovery, until its engine ends. Readings go on at
/// their interval while the engine's figures are read, and a ready signal is recorded as ready
/// even when the end arrives with it.
async fn record_launch(
    context: Arc<RecordingContext>,
    plan: LaunchPlan,
    shared: Arc<LaunchShared>,
    turn: KeyingTurn,
    cancellation: CancellationToken,
) {
    record_launch_until_ended(&context, plan, shared, turn, cancellation).await;
    #[cfg(test)]
    context.finished.fetch_add(1, Ordering::SeqCst);
}

async fn record_launch_until_ended(
    context: &Arc<RecordingContext>,
    mut plan: LaunchPlan,
    shared: Arc<LaunchShared>,
    turn: KeyingTurn,
    cancellation: CancellationToken,
) {
    let context = Arc::clone(context);
    let early = plan.early.take();
    let reserve = async {
        if let Some(previous) = turn.previous {
            let _ = previous.await;
        }
        let launch = key_launch(&context, &plan, &shared).await;
        let _ = turn.keyed.send(());
        let launch = launch.ok_or(())?;
        shared.publish(&context, launch.identity());
        Ok::<_, ()>(launch)
    };
    let collect = async { Ok::<_, ()>(Window::collect(&context, &plan, &shared, early).await) };
    let Ok((mut launch, window)) = (tokio::select! {
        biased;
        () = cancellation.cancelled() => return,
        result = async { tokio::try_join!(reserve, collect) } => result,
    }) else {
        return;
    };
    launch.window = window;
    let timing = context.recording.timing;
    let clock = Arc::clone(&context.recording.clock);
    let mut next_reading = clock.now();
    let mut pending: Option<PendingReady> = None;
    loop {
        let figures = tokio::select! {
            // A dropped backend takes no further reading.
            biased;
            () = cancellation.cancelled() => return,
            () = shared.changed.notified() => None,
            () = clock.sleep_until(next_reading) => None,
            figures = pending_figures(&mut pending) => Some(figures),
        };
        if let Some(figures) = figures {
            let ready = pending
                .take()
                .expect("figures come from a pending ready line");
            write_ready(&context, &plan, &shared, &mut launch, ready, figures).await;
        }
        let (end, ready) = {
            let mut signals = shared.signals();
            let ready = (!launch.startup_ended() && pending.is_none())
                .then(|| signals.ready.as_mut().map(ReadySignal::take))
                .flatten();
            (signals.end.take(), ready)
        };
        if let Some((ready_at, instant, report, figures)) = ready {
            launch.ready_at = match plan.origin {
                Origin::Started { at, instant: start } => Some(
                    UNIX_EPOCH
                        + Duration::from_millis(unix_ms(at))
                        + Duration::from_millis(
                            u64::try_from((instant - start).as_millis()).unwrap_or(u64::MAX),
                        ),
                ),
                Origin::Rediscovered => None,
            };
            launch.hours = launch
                .ready_at
                .map(|_| MemoryHours::new(instant, timing, None));
            shared.publish(&context, launch.identity());

            let capture = if let Some(window) = &mut launch.window {
                window.ready.take()
            } else if end.is_none() {
                read(&context, &plan, &shared, false, false).await
            } else {
                None
            };
            let mut startup = Startup {
                outcome: StartupOutcome::Ready.into(),
                started_context: report.context,
                engine_figures: report.figures,
                ..Default::default()
            };
            launch.seal_startup(&plan, instant, capture.as_ref(), &mut startup);
            if let (Some(hours), Some(capture)) = (&mut launch.hours, capture)
                && let Some(closed) = hours.add(&plan.facts, capture)
            {
                context
                    .write_memory(launch.record.key.clone(), closed, clock.wall_now())
                    .await;
            }
            let ready = PendingReady {
                startup,
                at: ready_at,
                figures: figures.map(|figures| {
                    let expiry = clock.sleep_until(instant + FIGURES_TIMEOUT);
                    Box::pin(async move {
                        tokio::select! {
                            figures = figures => figures,
                            () = expiry => EngineReport::unavailable(Extraction::Timeout),
                        }
                    }) as EngineFiguresFuture
                }),
            };
            if ready.figures.is_some() {
                pending = Some(ready);
            } else {
                write_ready(
                    &context,
                    &plan,
                    &shared,
                    &mut launch,
                    ready,
                    EngineReport::unavailable(Extraction::Unavailable),
                )
                .await;
            }
            next_reading = launch.next_reading(clock.now(), timing.ready_reading_interval);
        }
        if let Some(end) = end {
            finish(
                &context,
                &plan,
                &shared,
                &mut launch,
                pending,
                end,
                &cancellation,
            )
            .await;
            return;
        }
        let now = clock.now();
        if now < next_reading {
            // Woken by a signal that changes nothing yet, such as a process learned.
            continue;
        }
        let startup = !launch.startup_ended() && pending.is_none();
        let Some(capture) = read(&context, &plan, &shared, startup, false).await else {
            continue;
        };
        let wall = clock.wall_now();
        let started = capture.started;
        let closed = launch
            .hours
            .as_mut()
            .and_then(|hours| hours.add(&plan.facts, capture));
        if let Some(written) = &launch.written_day
            && *written != record_day(wall)
        {
            launch.written_day = Some(context.write(launch.record.clone(), wall).await);
        }
        if let Some(closed) = closed {
            context
                .write_memory(launch.record.key.clone(), closed, wall)
                .await;
        }
        let interval = if launch.startup_ended() || pending.is_some() {
            timing.ready_reading_interval
        } else {
            timing.startup_reading_interval
        };
        let now = clock.now();
        // Readings that fell behind, as after a stalled read, resume from now without catching up.
        next_reading = if launch.hours.is_none() && started + interval > now {
            started + interval
        } else {
            launch.next_reading(now, interval)
        };
    }
}

/// A launch's place in the keying order: the turn before it, and its own to hand on.
struct KeyingTurn {
    previous: Option<oneshot::Receiver<()>>,
    keyed: oneshot::Sender<()>,
}

/// A ready startup whose launch line waits for the engine's figures.
struct PendingReady {
    startup: Startup,

    /// When the engine was found ready, which names the day file of its line.
    at: SystemTime,

    /// The bounded read of the engine's startup figures.
    figures: Option<EngineFiguresFuture>,
}

/// Waits for the pending ready line's figures; never completes without one.
async fn pending_figures(pending: &mut Option<PendingReady>) -> EngineReport {
    match pending
        .as_mut()
        .and_then(|pending| pending.figures.as_mut())
    {
        Some(figures) => figures.await,
        None => std::future::pending().await,
    }
}

/// Writes a ready launch line with the engine's figures, when they were read.
async fn write_ready(
    context: &RecordingContext,
    plan: &LaunchPlan,
    shared: &LaunchShared,
    launch: &mut RecordedLaunch,
    ready: PendingReady,
    report: EngineReport,
) {
    let mut startup = ready.startup;
    startup.engine_figures = startup.engine_figures.or(report.figures);
    if let Some(diagnostics) = startup
        .evidence
        .as_mut()
        .and_then(|evidence| evidence.diagnostics.as_mut())
    {
        diagnostics.extraction = report.extraction.into();
        diagnostics.stages.extend(report.stages);
    }
    let line = launch_line(plan, launch, shared, startup);
    launch.record = line.clone();
    launch.written_day = Some(context.write(line, ready.at).await);
}

/// Writes how a launch's startup ended once its engine ended: a ready line still waiting for its
/// figures gets them first, within their bound, and a startup that never became ready is failed
/// or stopped. A ready launch then gets its stop line.
async fn finish(
    context: &RecordingContext,
    plan: &LaunchPlan,
    shared: &LaunchShared,
    launch: &mut RecordedLaunch,
    mut pending: Option<PendingReady>,
    ended: EndSignal,
    cancellation: &CancellationToken,
) {
    let EndSignal {
        instant,
        exited,
        stop_requested,
        mut end,
        at,
        refusal,
    } = ended;
    if pending.is_some() {
        let figures = tokio::select! {
            () = cancellation.cancelled() => return,
            figures = pending_figures(&mut pending) => figures,
        };
        let ready = pending.take().expect("pending ready line");
        write_ready(context, plan, shared, launch, ready, figures).await;
    } else if !launch.startup_ended() {
        if let (
            LaunchEnd::Exited {
                out_of_memory_killed: false,
                refusal: state @ None,
                ..
            },
            Some(read),
            Some(started_at),
        ) = (&mut end, refusal, launch.started_at)
            && started_at < at
        {
            *state = tokio::select! {
                () = cancellation.cancelled() => return,
                refusal = read(started_at..at) => refusal,
            };
        }
        let mut startup = ended_startup(&end);
        launch.seal_startup(plan, instant, None, &mut startup);
        let line = launch_line(plan, launch, shared, startup);
        context.write(line, at).await;
    }
    if let Some(hours) = &mut launch.hours {
        let (closed, stop) = hours.stop(&end, instant, exited, stop_requested);
        if let Some(closed) = closed {
            context
                .write_memory(launch.record.key.clone(), closed, at)
                .await;
        }
        context
            .write_memory(launch.record.key.clone(), stop, at)
            .await;
    }
    debug!(
        event_kind = "telemetry_launch_ended",
        deployment_id = %plan.key.0,
        end = ?end,
        "engine start recording ended"
    );
}

/// Closes the open launches on disk as closings arrive, in order, once the records on disk are
/// read; ends when the records are dropped.
async fn close_open_launches(
    context: Arc<RecordingContext>,
    mut closings: mpsc::Receiver<Closing>,
    cancellation: CancellationToken,
) {
    loop {
        let closing = tokio::select! {
            biased;
            () = cancellation.cancelled() => return,
            closing = closings.recv() => match closing {
                Some(closing) => closing,
                None => return,
            },
        };
        let disk = tokio::select! {
            () = cancellation.cancelled() => return,
            disk = context.disk() => disk,
        };
        for line in disk.open.close(&closing, context.recording.timing) {
            debug!(
                event_kind = "telemetry_launch_closed",
                deployment_id = %line.key.as_ref().map_or("", |key| key.deployment_id.as_str()),
                "open launch on disk closed with its stop line"
            );
            let at = match &closing {
                Closing::Discovered { at, .. } | Closing::Ended { at, .. } => *at,
            };
            context.write(line, at).await;
        }
        if disk.open.is_empty() {
            context.may_hold_open.store(false, Ordering::Relaxed);
        }
        #[cfg(test)]
        context.closings_done.fetch_add(1, Ordering::SeqCst);
    }
}

/// Keys a launch: a started engine takes the next start number, and a rediscovered one continues
/// its launch line on disk when one matches its workload instance, with its hours when the launch
/// is still open there.
async fn key_launch(
    context: &RecordingContext,
    plan: &LaunchPlan,
    shared: &LaunchShared,
) -> Option<RecordedLaunch> {
    let disk = context.disk().await;
    let instance = WorkloadInstance {
        workload_id: plan.workload_id.0.clone(),
        process: shared.signals().process.clone(),
    };
    let found = match plan.origin {
        Origin::Rediscovered if instance.process.is_some() => {
            disk.find(&plan.key, &instance.recorded())
        }
        _ => None,
    };
    if let Some(found) = found
        && let Some(Line::Launch(line)) = &found.line.line
        && let Some(open) = found.line.key.as_ref().and_then(|key| disk.open.take(key))
    {
        let start = found.line.key.as_ref().map_or(0, |key| key.engine_start);
        context.note_start(&plan.key, start);
        let started_at = line
            .started_at_unix_ms
            .map(|started_at| UNIX_EPOCH + Duration::from_millis(started_at));
        let hours = open.hours(context.recording.timing, context.recording.clock.as_ref());
        debug!(
            event_kind = "telemetry_launch_continued",
            deployment_id = %plan.key.0,
            engine_start = start,
            "rediscovered engine continues its recorded launch"
        );
        return Some(RecordedLaunch {
            record: found.line.clone(),
            written_day: Some(found.last_day.clone()),
            started_at,
            ready_at: ready_at(line),
            window: None,
            hours,
        });
    }
    let Some(start) = context.reserve_start(&plan.key, disk).await else {
        tracing::warn!(event_kind = "telemetry_launch_unrecorded", deployment_id = %plan.key.0, "no durable engine start number available");
        return None;
    };
    Some(RecordedLaunch {
        record: RecordLine {
            record_id: new_record_id(),
            key: Some(LaunchKey {
                deployment_id: plan.key.0.clone(),
                lifecycle_generation: plan.key.1,
                engine_start: start,
            }),
            line: None,
        },
        written_day: None,
        started_at: match plan.origin {
            Origin::Started { at, .. } => Some(at),
            Origin::Rediscovered => None,
        },
        ready_at: None,
        window: None,
        hours: None,
    })
}

/// When a ready launch's engine became ready, from its launch line; `None` when it never was or
/// its start is unknown.
fn ready_at(line: &LaunchLine) -> Option<SystemTime> {
    let startup = line
        .startup
        .as_ref()
        .filter(|startup| startup.outcome() == StartupOutcome::Ready)?;
    let started_at = UNIX_EPOCH + Duration::from_millis(line.started_at_unix_ms?);
    Some(started_at + Duration::from_millis(startup.duration_ms))
}

/// The startup of a launch whose engine ended before it was ready.
fn ended_startup(end: &LaunchEnd) -> Startup {
    let report = match end {
        LaunchEnd::ReadinessRejected(report) => *report,
        _ => StartupReport::default(),
    };
    let (outcome, failure) = match end {
        LaunchEnd::Stopped => (StartupOutcome::Stopped, None),
        LaunchEnd::Unknown => (StartupOutcome::Unknown, None),
        LaunchEnd::ReadinessRejected(_) => (StartupOutcome::Failed, None),
        LaunchEnd::Exited {
            exit_status,
            out_of_memory_killed,
            refusal,
        } => (
            StartupOutcome::Failed,
            Some(startup_failure(
                *exit_status,
                *out_of_memory_killed,
                refusal.as_ref(),
            )),
        ),
    };
    Startup {
        outcome: outcome.into(),
        started_context: report.context,
        failure,
        engine_figures: report.figures,
        ..Default::default()
    }
}

/// A failed start's typed reason and figures: an out-of-memory kill, whatever the engine printed
/// before it, else the refusal the engine printed; an engine that printed none exited without a
/// recognized reason.
pub(crate) fn startup_failure(
    exit_status: Option<i64>,
    out_of_memory_killed: bool,
    refusal: Option<&StartupRefusal>,
) -> StartupFailure {
    let mut failure = StartupFailure {
        reason: StartupFailureReason::EngineExit.into(),
        exit_code: exit_status.and_then(|status| i32::try_from(status).ok()),
        ..StartupFailure::default()
    };
    if out_of_memory_killed {
        failure.reason = StartupFailureReason::OutOfMemoryKill.into();
        return failure;
    }
    match refusal {
        Some(StartupRefusal::InsufficientFreeMemory {
            needed_bytes,
            free_bytes,
            ..
        }) => {
            failure.reason = StartupFailureReason::InsufficientFreeMemory.into();
            failure.needed_bytes = Some(*needed_bytes);
            failure.available_bytes = Some(*free_bytes);
        }
        Some(StartupRefusal::InsufficientKvCacheMemory {
            context_tokens,
            needed_bytes,
            available_bytes,
            ..
        }) => {
            failure.reason = StartupFailureReason::InsufficientKvCacheMemory.into();
            failure.needed_bytes = Some(*needed_bytes);
            failure.available_bytes = Some(*available_bytes);
            failure.context_tokens = Some(*context_tokens);
        }
        Some(StartupRefusal::NoRoomForKvCache { .. }) => {
            failure.reason = StartupFailureReason::NoRoomForKvCache.into();
        }
        Some(StartupRefusal::UnsupportedOperatingSystem { .. }) => {
            failure.reason = StartupFailureReason::UnsupportedOperatingSystem.into();
        }
        None => {}
    }
    failure
}

/// The launch line of a launch whose startup ended.
fn launch_line(
    plan: &LaunchPlan,
    launch: &RecordedLaunch,
    shared: &LaunchShared,
    startup: Startup,
) -> RecordLine {
    let facts = &plan.facts;
    let instance = WorkloadInstance {
        workload_id: plan.workload_id.0.clone(),
        process: shared.signals().process.clone(),
    };
    RecordLine {
        line: Some(Line::Launch(LaunchLine {
            started_at_unix_ms: launch.started_at.map(unix_ms),
            eligibility: Some(facts.eligibility),
            build: Some(facts.build.clone()),
            inputs: Some(facts.inputs.clone()),
            machine: Some(facts.machine.clone()),
            memory_method: acquisition::method(&startup),
            startup: Some(startup),
            development: None,
            workload_instance_id: instance.recorded(),
        })),
        ..launch.record.clone()
    }
}

/// Captures the launch and hardware facts known at engine start or rediscovery.
/// The private arguments are bound only here. The recorder retains masked tokens.
fn launch_facts(
    recording: &LaunchRecording,
    assignment: &ModelAssignment,
    collection: &HardwareCollection,
    before_start: Option<&MemorySample>,
    engine_cache: Option<EngineCacheState>,
    target: &ExecutionTarget,
    source: AttributionSource,
) -> Result<LaunchFacts, dotcore_catalog::CatalogError> {
    let desired = assignment
        .declaration
        .as_ref()
        .expect("validated model assignment");
    let mut launch = ResolvedModelLaunch::from_declaration(desired)?;
    launch.bind(assignment.launch_inputs.as_ref())?;
    let mut inputs = launch.launch_inputs();

    // Sensitive flags mask their own values, but other arguments can repeat them.
    let protected = crate::management_logs::ProtectedLogValues::new(
        super::launch::protected_values(assignment),
    );
    if !protected.values().is_empty() {
        for token in inputs
            .launch_argument_tokens
            .iter_mut()
            .chain(&mut inputs.custom_argument_tokens)
        {
            *token = protected.redact(token);
        }
    }

    let snapshot = &launch.snapshot;
    let node = dotcore_domain::SiteNodeId::parse(&target.site_node_id).ok();
    let hardware = node
        .as_ref()
        .and_then(|node| collection.entry(node))
        .and_then(|entry| entry.snapshot.as_ref());
    let devices = ResolvedAccelerators::resolve(&target.accelerator_device_ids, hardware).ids;
    let platform = target.platform.as_ref();
    let operating_system = platform.map_or("", |platform| platform.operating_system.as_str());

    // Only a launch with an engine cache uses the runtime's observation.
    if let Some(engine_cache) = engine_cache
        && inputs.engine_cache() == EngineCacheState::Unspecified
    {
        inputs.engine_cache = engine_cache.into();
    }
    inputs.free_before_start = before_start.map(|sample| free_in_sample(sample, &devices));
    Ok(LaunchFacts {
        eligibility: Eligibility {
            source: LaunchSource::Deployment.into(),
            catalog_origin: catalog_origin(snapshot).into(),
            simulated: source == AttributionSource::Simulated,
        },
        build: Build {
            node_revision: recording.node_revision.clone().unwrap_or_default(),
            development_build: recording.node_revision.is_none(),
            catalog_revision: snapshot.catalog_revision.clone().unwrap_or_default(),
        },
        inputs,
        machine: Machine {
            node_id: target.site_node_id.clone(),
            os: operating_system.to_owned(),
            architecture: platform
                .map_or_else(String::new, |platform| platform.architecture.clone()),
            ..snapshot_machine(hardware, &devices)
        },
        profile: profile(target, hardware, &devices, source),
    })
}

fn reading_profile(collection: &HardwareCollection, target: &ExecutionTarget) -> Option<Profile> {
    let scope = crate::hardware::attribution::attribution_scope(
        true,
        target,
        crate::hardware::accelerator_presence(&target.accelerator_device_ids),
    )?;
    let hardware = collection
        .entry(&scope.node)
        .and_then(|entry| entry.snapshot.as_ref());
    let devices = ResolvedAccelerators::resolve(&target.accelerator_device_ids, hardware).ids;
    Some(profile(target, hardware, &devices, scope.source))
}

fn profile(
    target: &ExecutionTarget,
    hardware: Option<&HardwareSnapshot>,
    devices: &[String],
    source: AttributionSource,
) -> Profile {
    Profile {
        source,
        target: target.execution_target_id.clone(),
        gpus: devices
            .iter()
            .map(|device_id| ReadingGpu {
                device_id: device_id.clone(),
                unified: device_facts(hardware, device_id).is_some_and(unified),
            })
            .collect(),
        host_scope: if attributed_memory_scope(target) == AttributedScope::ProcessTree {
            HostScope::WithinGpu
        } else {
            HostScope::Separate
        },
    }
}

/// How the node attributes a workload's memory when its engine start is recorded: Docker and
/// native engines, and simulated ones with a simulated process on a declared machine.
fn recorded_source(
    target: &ExecutionTarget,
    workload: &ObservedWorkload,
) -> Option<AttributionSource> {
    let scope = crate::hardware::attribution::attribution_scope(
        true,
        target,
        crate::hardware::accelerator_presence(&target.accelerator_device_ids),
    )?;
    (scope.source != AttributionSource::Simulated || workload.host_process.is_some())
        .then_some(scope.source)
}

/// The catalog that declared the launch's model; an unknown source is never the master catalog.
fn catalog_origin(snapshot: &ResolvedLocalModelDeploymentSnapshot) -> CatalogOrigin {
    match snapshot.catalog_source() {
        ModelCatalogSource::Master => CatalogOrigin::Master,
        ModelCatalogSource::Site => CatalogOrigin::Site,
        ModelCatalogSource::Development => CatalogOrigin::Development,
        ModelCatalogSource::Unspecified => CatalogOrigin::Unspecified,
    }
}

/// What a hardware snapshot says of the machine a launch runs on: its operating system and kernel
/// versions, its host memory and the GPUs in `devices`, in that order. The node, operating system
/// and architecture of the execution target are the caller's to name.
pub(crate) fn snapshot_machine(hardware: Option<&HardwareSnapshot>, devices: &[String]) -> Machine {
    let host = hardware.and_then(host_facts);
    Machine {
        os_version: host.map_or_else(String::new, |host| host.operating_system_or_kernel.clone()),
        kernel_version: host.map_or_else(String::new, |host| host.kernel_version.clone()),
        host_memory_bytes: host.map(|host| host.total_memory_bytes),
        gpus: devices
            .iter()
            .map(|device_id| gpu(device_id, device_facts(hardware, device_id)))
            .collect(),
        ..Machine::default()
    }
}

/// The snapshot's facts of one accelerator, when it read them.
fn device_facts<'a>(
    hardware: Option<&'a HardwareSnapshot>,
    device_id: &str,
) -> Option<&'a AcceleratorFacts> {
    hardware
        .into_iter()
        .flat_map(accelerator_facts)
        .find(|facts| facts.device_id == device_id)
}

/// One GPU of the machine as a launch line records it; its own memory only when it has some.
fn gpu(device_id: &str, facts: Option<&AcceleratorFacts>) -> Gpu {
    let architecture = match facts.map(AcceleratorFacts::memory_architecture) {
        Some(AcceleratorMemoryArchitecture::Dedicated) => MemoryArchitecture::Dedicated,
        Some(AcceleratorMemoryArchitecture::Unified) => MemoryArchitecture::Unified,
        _ => MemoryArchitecture::Unspecified,
    };
    Gpu {
        device_id: device_id.to_owned(),
        model: facts.map_or_else(String::new, |facts| facts.model.clone()),
        memory_architecture: architecture.into(),
        memory_bytes: facts
            .filter(|facts| !unified(facts))
            .and_then(|facts| facts.total_memory_bytes),
        driver_version: facts
            .map_or_else(String::new, |facts| facts.driver_or_runtime_version.clone()),
        cuda_driver_version: facts
            .map_or_else(String::new, |facts| facts.cuda_driver_version.clone()),
        working_set_limit_bytes: facts.and_then(|facts| facts.working_set_limit_bytes),
    }
}

/// The memory free on a machine before an engine starts on `devices`: each dedicated GPU's free
/// memory, listed only when every GPU has its own, and the host's available memory, each absent
/// when the hardware snapshot couldn't read it.
pub(crate) fn free_before_start(
    hardware: Option<&HardwareSnapshot>,
    devices: &[String],
) -> PoolBytes {
    let gpu_bytes = devices
        .iter()
        .map(|device_id| {
            let facts = device_facts(hardware, device_id).filter(|facts| !unified(facts))?;
            Some(
                facts
                    .total_memory_bytes?
                    .saturating_sub(facts.used_memory_bytes?),
            )
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    PoolBytes {
        gpu_bytes,
        host_bytes: hardware
            .and_then(host_facts)
            .map(|host| host.available_memory_bytes),
    }
}

/// The memory free before an engine starts on `devices`, from the node's memory read just
/// before: each dedicated GPU's free memory, listed only when every GPU has its own, and the
/// host's available memory, each absent when the read couldn't tell.
fn free_in_sample(sample: &MemorySample, devices: &[String]) -> PoolBytes {
    let gpu_bytes = devices
        .iter()
        .map(|device_id| {
            let device = sample
                .accelerators
                .iter()
                .find(|device| device.device_id == *device_id)?;
            Some(
                device
                    .memory_total_bytes?
                    .saturating_sub(device.memory_used_bytes?),
            )
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    PoolBytes {
        gpu_bytes,
        host_bytes: sample.host.as_ref().map(|host| host.available_bytes),
    }
}

/// Whether the engine caches among a launch's storage `attachments` existed just before its
/// engine started, asking `exists` for each one and stopping at the first missing: cold when any
/// is missing, existing when all are there. `None` when the launch attaches no engine cache; an
/// error when a check fails, since a failed check says nothing about the cache.
pub(crate) async fn engine_cache_state<F, Fut, E>(
    attachments: &[WorkloadStorageAttachment],
    exists: F,
) -> Result<Option<EngineCacheState>, E>
where
    F: Fn(WorkloadStorageKey) -> Fut,
    Fut: Future<Output = Result<bool, E>>,
{
    let keys = crate::workload_storage::engine_cache_keys(attachments);
    if keys.is_empty() {
        return Ok(None);
    }
    for key in keys {
        if !exists(key).await? {
            return Ok(Some(EngineCacheState::Cold));
        }
    }
    Ok(Some(EngineCacheState::Existing))
}

fn unified(facts: &AcceleratorFacts) -> bool {
    facts.memory_architecture() == AcceleratorMemoryArchitecture::Unified
}

fn host_facts(snapshot: &HardwareSnapshot) -> Option<&HostFacts> {
    match snapshot.host.as_ref()?.result.as_ref()? {
        host_observation::Result::Facts(facts) => Some(facts),
        _ => None,
    }
}

fn accelerator_facts(snapshot: &HardwareSnapshot) -> impl Iterator<Item = &AcceleratorFacts> {
    snapshot
        .accelerators
        .iter()
        .filter_map(|observation| match &observation.result {
            Some(accelerator_observation::Result::Facts(set)) => Some(set.facts.iter()),
            _ => None,
        })
        .flatten()
}

/// Milliseconds from `from` to `to`; zero when `from` is unknown or later.
fn offset(from: Option<SystemTime>, to: SystemTime) -> u64 {
    from.and_then(|from| to.duration_since(from).ok())
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn unix_ms(at: SystemTime) -> u64 {
    offset(Some(UNIX_EPOCH), at)
}

/// Extracts startup figures from output dated within this engine's start and readiness window.
pub(super) fn engine_figures_future(
    registry: Arc<EngineIntegrationRegistry>,
    runtimes: RuntimeTargetMap,
    snapshot: ResolvedLocalModelDeploymentSnapshot,
    execution_target_id: String,
    workload: ObservedWorkload,
    window: Range<SystemTime>,
    has_figures: bool,
) -> EngineFiguresFuture {
    Box::pin(async move {
        let Some(extractor) = registry.startup_fact_extractor(&snapshot) else {
            return EngineReport::unavailable(Extraction::Unsupported);
        };
        if has_figures && !extractor.requires_complete_history() {
            return EngineReport::unavailable(Extraction::Unsupported);
        }
        let Some(engine) = snapshot.engine_artifact.as_ref() else {
            return EngineReport::unavailable(Extraction::Unavailable);
        };
        if workload.host_process.is_none() {
            return EngineReport::unavailable(Extraction::Unavailable);
        }
        let output = WorkloadOutput {
            runtimes,
            execution_target_id,
            workload_id: workload.workload_id.clone(),
        };
        let verify = || async {
            match output
                .runtimes
                .inspect_workload(&output.execution_target_id, &output.workload_id)
                .await
            {
                Ok(WorkloadObservation::Running(current)) if current == workload => Ok(()),
                Ok(_) => Err(Extraction::IdentityMismatch),
                Err(_) => Err(Extraction::Unavailable),
            }
        };
        if let Err(reason) = verify().await {
            return EngineReport::unavailable(reason);
        }
        let result = read_startup_diagnostics(extractor, &engine.engine_version, |query| {
            let output = &output;
            let window = &window;
            async move {
                let before = query
                    .before_timestamp()
                    .unwrap_or(window.end)
                    .min(window.end);
                let query = RuntimeLogQuery::new(query.maximum_entries(), Some(before))
                    .map_err(|_| Extraction::Unavailable)?;
                let mut history = output
                    .read_page(query)
                    .await
                    .map_err(|_| Extraction::Unavailable)?;
                history
                    .entries
                    .retain(|entry| window.contains(&entry.timestamp));
                Ok(history)
            }
        })
        .await;
        if let Err(reason) = verify().await {
            return EngineReport::unavailable(reason);
        }
        EngineReport {
            figures: result.read.map(|read| read.extracted.facts),
            stages: result.stages,
            extraction: result.extraction,
        }
    })
}

/// The output of one model workload, read through its execution target's runtime.
pub(super) struct WorkloadOutput {
    pub(super) runtimes: RuntimeTargetMap,
    pub(super) execution_target_id: String,
    pub(super) workload_id: WorkloadId,
}

/// Observes whether a readiness read used output outside this start, without changing what the
/// engine can read for serving. A report built from ambiguous output is not launch evidence.
pub(super) struct AuditedStartupOutput<'a> {
    output: &'a WorkloadOutput,
    window: Option<Range<SystemTime>>,
    scoped: AtomicBool,
}

impl<'a> AuditedStartupOutput<'a> {
    pub(super) fn new(output: &'a WorkloadOutput, window: Option<Range<SystemTime>>) -> Self {
        Self {
            output,
            window,
            scoped: AtomicBool::new(true),
        }
    }

    pub(super) fn is_scoped(&self) -> bool {
        self.scoped.load(Ordering::Relaxed)
    }
}

impl StartupOutput for AuditedStartupOutput<'_> {
    fn read_page(
        &self,
        query: RuntimeLogQuery,
    ) -> InferenceFuture<'_, anyhow::Result<RuntimeLogHistory>> {
        Box::pin(async move {
            let history = self.output.read_page(query).await?;
            if history.entries.iter().any(|entry| {
                !self
                    .window
                    .as_ref()
                    .is_some_and(|window| window.contains(&entry.timestamp))
            }) {
                self.scoped.store(false, Ordering::Relaxed);
            }
            Ok(history)
        })
    }
}
impl StartupOutput for WorkloadOutput {
    fn read_page<'a>(
        &'a self,
        query: RuntimeLogQuery,
    ) -> InferenceFuture<'a, anyhow::Result<RuntimeLogHistory>> {
        Box::pin(async move {
            let query = RuntimeWorkloadLogQuery::new(
                RuntimeLogSource {
                    name: crate::model::log_sources::MODEL_LOG_SOURCE_NAME.to_owned(),
                    label: crate::model::log_sources::MODEL_LOG_SOURCE_LABEL.to_owned(),
                },
                query,
            );
            Ok(self
                .runtimes
                .read_workload_logs(&self.execution_target_id, &self.workload_id, &query)
                .await?)
        })
    }
}

#[cfg(test)]
pub(in crate::model::realizer) mod tests;
