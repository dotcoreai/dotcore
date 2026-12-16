//! Records one telemetry launch line per engine start of the node's local model deployments.
//!
//! The node owns each launch's key: the deployment, its lifecycle generation and an engine start
//! number counted from one within the generation, so a crash restart is a new launch with its own
//! started context and ready time. Every engine start is polled for memory by its own background
//! task, from engine start until its engine ends, reading GPU and host memory together at the
//! startup interval until it is ready and at the ready interval after. When startup ends, ready or
//! not, the launch line is written with the start peak, the ready reading and the engine's own
//! figures; a ready engine's line is written again, with the same record identity, in each new day
//! file while it runs.
//!
//! After a backend restart, a running engine the node finds again is matched to its launch line on
//! disk by its workload instance identity, so it keeps its start number and ready time. One with
//! no matching line, as when the backend stopped during startup or the line was lost, is a launch
//! whose start is unknown, numbered after the generation's last one on disk.
//!
//! Recording never touches the reconciliation path: hooks only signal the launch's task, and
//! every reading and write happens there, so a slow runtime, hardware read or disk delays only
//! the next reading.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use dotcore_domain::{
    ResolvedAccelerators,
    clock::Clock,
    hardware_observation::{HardwareSnapshotSource, MemorySample},
    host_process::HostProcessIdentity,
    real_time,
    timing::TelemetryTiming,
};
use dotcore_proto::dotcore::{
    model::v1::{
        ModelCatalogSource, ModelDeploymentDeclaration, ResolvedLocalModelDeploymentSnapshot,
        StartedContext as DeploymentStartedContext,
    },
    observation::v1::{
        AcceleratorFacts, AcceleratorMemoryArchitecture, HardwareSnapshot, HostFacts,
        accelerator_observation, host_observation,
    },
    site::v1::ExecutionTarget,
    telemetry::{
        record::v1::{
            AttributedScope, Build, CatalogOrigin, Eligibility, EngineCacheState, Gpu, GpuReading,
            HostMemoryMethod, LaunchKey, LaunchLine, LaunchSource, Machine, MemoryArchitecture,
            MemoryMethod, MemoryPeak, MemoryReading, PoolBytes, RecordLine, StartedContext,
            Startup, StartupFailure, StartupFailureReason, StartupOutcome, record_line::Line,
            startup::EngineFigures,
        },
        v1::AttributedMemoryScope,
    },
};
use dotcore_runtime::{
    HostMemory, ObservedWorkload, ProcessMemory, ProcessMemoryObservation, RuntimeLogHistory,
    RuntimeLogQuery, RuntimeLogSource, RuntimeWorkloadLogQuery, WorkloadId, WorkloadServiceAccess,
};
use dotcore_site::node::hardware_inventory::HardwareCollection;
use tokio::sync::{Notify, OnceCell, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::accelerator_memory::ProcessMemoryPort;
use crate::{
    dispatch::model::RuntimeTargetMap,
    hardware::{
        attribution::{AttributionSource, attributed_memory_scope},
        memory_reading::{HostScope, ReadingGpu, ReadingPass, host_memory_method, memory_reading},
    },
    inference::InferenceFuture,
    model::engine::{
        EngineIntegrationRegistry, resolved_launch::ResolvedModelLaunch,
        started_context::StartupOutput, startup_facts::read_startup_facts,
        startup_refusal::StartupRefusal,
    },
    telemetry::{RecordedLine, TelemetrySink, new_record_id, record_day},
};

/// Bound on one memory reading's hardware or runtime read, a real I/O call; a reading that takes
/// longer reads as unavailable.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Bound on reading the engine's own startup figures from its output before the launch line is
/// written without them.
const FIGURES_TIMEOUT: Duration = Duration::from_secs(30);

/// Engine startup figures read once when an engine becomes ready.
pub(super) type EngineFiguresFuture = Pin<Box<dyn Future<Output = Option<EngineFigures>> + Send>>;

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
}

impl LaunchRecords {
    pub(super) fn new(
        recording: LaunchRecording,
        runtime: Option<Arc<dyn ProcessMemoryPort>>,
    ) -> Self {
        Self {
            context: Arc::new(RecordingContext {
                recording,
                runtime,
                starts: Mutex::new(BTreeMap::new()),
                disk: OnceCell::new(),
                keying: Mutex::new(None),
            }),
            launches: Mutex::new(BTreeMap::new()),
        }
    }

    /// Marks the moment just before an engine starts, with the node's memory then.
    pub(super) fn start_mark(&self, collection: HardwareCollection) -> EngineStartMark {
        EngineStartMark {
            at: self.context.recording.clock.wall_now(),
            collection,
            engine_cache: None,
        }
    }

    /// Begins a launch for an engine this node just started, ending the deployment's previous
    /// one as stopped by Dotcore if it was still tracked.
    pub(super) fn started(
        &self,
        mark: EngineStartMark,
        desired: &ModelDeploymentDeclaration,
        target: &ExecutionTarget,
        workload: &ObservedWorkload,
    ) {
        self.begin(
            Origin::Started { at: mark.at },
            &mark.collection,
            mark.engine_cache,
            desired,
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
        desired: &ModelDeploymentDeclaration,
        target: &ExecutionTarget,
        workload: &ObservedWorkload,
    ) {
        let observed = WorkloadInstance::of(workload);
        {
            let launches = self.lock();
            if let Some(tracked) = launches.get(&desired.model_deployment_id)
                && tracked.generation == desired.lifecycle_generation
                && tracked.instance.continues_as(&observed)
            {
                if tracked.instance.process.is_none() && observed.process.is_some() {
                    drop(launches);
                    self.learn_process(&desired.model_deployment_id, observed);
                }
                return;
            }
        }
        self.begin(
            Origin::Rediscovered,
            collection,
            None,
            desired,
            target,
            workload,
        );
    }

    /// Tells the deployment's launch its engine is ready, with the context it started with; only
    /// the first signal of a launch counts, and `figures` is built only then.
    pub(super) fn ready(
        &self,
        deployment_id: &str,
        started_context: Option<DeploymentStartedContext>,
        figures: impl FnOnce() -> EngineFiguresFuture,
    ) {
        let launches = self.lock();
        let Some(tracked) = launches.get(deployment_id) else {
            return;
        };
        let mut signals = tracked.shared.signals();
        if signals.ready.is_some() || signals.end.is_some() {
            return;
        }
        signals.ready = Some(ReadySignal {
            at: self.context.recording.clock.wall_now(),
            started_context: started_context.map(|context| StartedContext {
                total_context_tokens: context.total_context_tokens,
                context_tokens_per_request: context.context_tokens_per_request,
            }),
            figures: Some(figures()),
        });
        drop(signals);
        tracked.shared.changed.notify_one();
    }

    /// Ends the deployment's launch, which then writes a startup that ended this way.
    pub(super) fn ended(&self, deployment_id: &str, end: LaunchEnd) {
        if let Some(tracked) = self.lock().remove(deployment_id) {
            tracked.end(end);
        }
    }

    fn begin(
        &self,
        origin: Origin,
        collection: &HardwareCollection,
        engine_cache: Option<EngineCacheState>,
        desired: &ModelDeploymentDeclaration,
        target: &ExecutionTarget,
        workload: &ObservedWorkload,
    ) {
        let Some(source) = recorded_source(target, workload) else {
            return;
        };
        let launch = match crate::model::realizer::launch::resolved_launch(desired) {
            Ok(launch) => launch,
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
        let shared = Arc::new(LaunchShared::new(instance.process.clone()));
        let cancellation = CancellationToken::new();
        let plan = LaunchPlan {
            key: (
                desired.model_deployment_id.clone(),
                desired.lifecycle_generation,
            ),
            origin,
            execution_target_id: target.execution_target_id.clone(),
            workload_id: workload.workload_id.clone(),
            facts: launch_facts(
                &self.context.recording,
                &launch,
                collection,
                engine_cache,
                target,
                source,
            ),
        };
        let replaced = self.lock().insert(
            desired.model_deployment_id.clone(),
            TrackedLaunch {
                generation: desired.lifecycle_generation,
                instance,
                shared: Arc::clone(&shared),
                cancellation: cancellation.clone(),
            },
        );
        if let Some(replaced) = replaced {
            replaced.end(LaunchEnd::Stopped);
        }
        let (keyed, next) = oneshot::channel();
        let previous = self
            .context
            .keying
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(next);
        tokio::spawn(record_launch(
            Arc::clone(&self.context),
            plan,
            shared,
            KeyingTurn { previous, keyed },
            cancellation,
        ));
    }

    fn learn_process(&self, deployment_id: &str, observed: WorkloadInstance) {
        if let Some(tracked) = self.lock().get_mut(deployment_id) {
            tracked
                .shared
                .signals()
                .process
                .clone_from(&observed.process);
            tracked.instance = observed;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, TrackedLaunch>> {
        self.launches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The deployment's current launch identity, once its task has keyed it.
    #[cfg(test)]
    pub(super) fn identity(&self, deployment_id: &str) -> Option<LaunchIdentity> {
        self.lock()
            .get(deployment_id)
            .and_then(|tracked| tracked.shared.signals().identity.clone())
    }
}

impl Drop for LaunchRecords {
    fn drop(&mut self) {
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

/// The moment just before an engine started, with the node's latest hardware collection then and
/// whether the engine's cache existed.
pub(super) struct EngineStartMark {
    at: SystemTime,
    collection: HardwareCollection,
    engine_cache: Option<EngineCacheState>,
}

impl EngineStartMark {
    /// Adds whether the engine's cache existed just before it started, for an engine that keeps
    /// one.
    pub(super) fn with_engine_cache(self, engine_cache: Option<EngineCacheState>) -> Self {
        Self {
            engine_cache,
            ..self
        }
    }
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
}

/// A launch's key and ready time as the node holds them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LaunchIdentity {
    pub(super) key: LaunchKey,

    /// When the engine became ready; `None` before, or when its start isn't known.
    pub(super) ready_at: Option<SystemTime>,
}

/// One tracked engine start of a deployment.
struct TrackedLaunch {
    generation: u64,
    instance: WorkloadInstance,
    shared: Arc<LaunchShared>,

    /// Cancelled when the records are dropped, ending the task without a line.
    cancellation: CancellationToken,
}

impl TrackedLaunch {
    fn end(&self, end: LaunchEnd) {
        let mut signals = self.shared.signals();
        if signals.end.is_none() {
            signals.end = Some(end);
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
    fn new(process: Option<HostProcessIdentity>) -> Self {
        Self {
            signals: Mutex::new(Signals {
                process,
                ready: None,
                end: None,
                identity: None,
            }),
            changed: Notify::new(),
        }
    }

    fn signals(&self) -> std::sync::MutexGuard<'_, Signals> {
        self.signals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct Signals {
    /// The engine's main process, once the runtime names it.
    process: Option<HostProcessIdentity>,
    ready: Option<ReadySignal>,
    end: Option<LaunchEnd>,
    identity: Option<LaunchIdentity>,
}

struct ReadySignal {
    at: SystemTime,
    started_context: Option<StartedContext>,

    /// Taken by the task when it writes the launch line.
    figures: Option<EngineFiguresFuture>,
}

impl ReadySignal {
    /// The ready time, context and figures read for the launch line; the figures only once.
    fn take(
        &mut self,
    ) -> (
        SystemTime,
        Option<StartedContext>,
        Option<EngineFiguresFuture>,
    ) {
        (self.at, self.started_context, self.figures.take())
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
    Started { at: SystemTime },
    Rediscovered,
}

/// Everything a launch's task needs, fixed when the launch begins.
struct LaunchPlan {
    /// Deployment and lifecycle generation.
    key: (String, u64),
    origin: Origin,
    execution_target_id: String,
    workload_id: WorkloadId,
    facts: LaunchFacts,
}

/// Launch line facts known when a launch begins, and how its readings are taken.
struct LaunchFacts {
    eligibility: Eligibility,
    build: Build,
    inputs: dotcore_proto::dotcore::telemetry::record::v1::LaunchInputs,
    machine: Machine,
    gpu_scope: AttributedScope,
    source: AttributionSource,
    gpus: Vec<ReadingGpu>,
    host_scope: HostScope,
    host_used_before_start: Option<u64>,
}

/// Shared by every launch's task: the recording, the runtime port and the start numbers.
struct RecordingContext {
    recording: LaunchRecording,
    runtime: Option<Arc<dyn ProcessMemoryPort>>,

    /// Highest engine start number per deployment and generation keyed in this process.
    starts: Mutex<BTreeMap<(String, u64), u64>>,

    /// Launch lines on disk, read once when the first launch task needs them.
    disk: OnceCell<DiskLaunches>,

    /// Done once the latest launch to begin is keyed. Each task keys after the one begun before
    /// it, so start numbers follow the order engines started in, whichever task runs first.
    keying: Mutex<Option<oneshot::Receiver<()>>>,
}

impl RecordingContext {
    async fn disk(&self) -> &DiskLaunches {
        self.disk
            .get_or_init(|| async {
                let sink = Arc::clone(&self.recording.sink);
                // Reading back every day file is blocking file I/O, kept off the executor.
                let lines = tokio::task::spawn_blocking(move || sink.recorded_launches())
                    .await
                    .unwrap_or_default();
                DiskLaunches::index(lines)
            })
            .await
    }

    /// Takes the next engine start number of a deployment's generation, after every one keyed
    /// in this process or found on disk.
    fn next_start(&self, key: &(String, u64), disk: &DiskLaunches) -> u64 {
        let mut starts = self
            .starts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = starts
            .get(key)
            .copied()
            .unwrap_or(0)
            .max(disk.highest_start(key))
            + 1;
        starts.insert(key.clone(), next);
        next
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

/// Launch lines on disk by deployment and lifecycle generation.
#[derive(Default)]
struct DiskLaunches {
    launches: BTreeMap<(String, u64), Vec<RecordedLine>>,
}

impl DiskLaunches {
    fn index(lines: Vec<RecordedLine>) -> Self {
        let mut index = Self::default();
        for recorded in lines {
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

    fn highest_start(&self, key: &(String, u64)) -> u64 {
        self.launches
            .get(key)
            .into_iter()
            .flatten()
            .filter_map(|recorded| recorded.line.key.as_ref())
            .map(|key| key.engine_start)
            .max()
            .unwrap_or(0)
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
    peak: PeakReadings,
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
    let mut launch = tokio::select! {
        () = cancellation.cancelled() => return,
        launch = async {
            if let Some(previous) = turn.previous {
                // A launch dropped before keying ends its turn too.
                let _ = previous.await;
            }
            key_launch(&context, &plan, &shared).await
        } => launch,
    };
    let _ = turn.keyed.send(());
    shared.signals().identity = Some(launch.identity());
    let timing = context.recording.timing;
    let clock = Arc::clone(&context.recording.clock);
    let mut next_reading = clock.now();
    let mut pending: Option<PendingReady> = None;
    loop {
        let figures = tokio::select! {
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
            (signals.end.clone(), ready)
        };
        if let Some((ready_at, started_context, figures)) = ready {
            // An engine that already ended can't be read any more: its ready reading is unknown.
            let reading = match end {
                Some(_) => None,
                None => {
                    let reading = read(&context, &plan, &shared).await;
                    launch
                        .peak
                        .add(&reading, offset(launch.started_at, ready_at));
                    Some(reading.reading)
                }
            };
            launch.ready_at = launch.started_at.map(|_| ready_at);
            shared.signals().identity = Some(launch.identity());
            let ready = PendingReady {
                startup: Startup {
                    outcome: StartupOutcome::Ready.into(),
                    duration_ms: offset(launch.started_at, ready_at),
                    start_peak: launch
                        .started_at
                        .and_then(|_| launch.peak.peak(timing.startup_reading_interval)),
                    ready: reading,
                    started_context,
                    failure: None,
                    engine_figures: None,
                },
                at: clock.wall_now(),
                figures: figures.map(|figures| {
                    let expiry = clock.sleep(FIGURES_TIMEOUT);
                    Box::pin(async move {
                        tokio::select! {
                            figures = figures => figures,
                            () = expiry => None,
                        }
                    }) as EngineFiguresFuture
                }),
            };
            if ready.figures.is_some() {
                pending = Some(ready);
            } else {
                write_ready(&context, &plan, &shared, &mut launch, ready, None).await;
            }
            next_reading = clock.now() + timing.ready_reading_interval;
        }
        if let Some(end) = end {
            finish(
                &context,
                &plan,
                &shared,
                &mut launch,
                pending,
                &end,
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
        let reading = read(&context, &plan, &shared).await;
        let wall = clock.wall_now();
        if !launch.startup_ended() && pending.is_none() {
            launch.peak.add(&reading, offset(launch.started_at, wall));
        }
        if let Some(written) = &launch.written_day
            && *written != record_day(wall)
        {
            launch.written_day = Some(context.write(launch.record.clone(), wall).await);
        }
        let interval = if launch.startup_ended() || pending.is_some() {
            timing.ready_reading_interval
        } else {
            timing.startup_reading_interval
        };
        next_reading = (next_reading + interval).max(clock.now());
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
async fn pending_figures(pending: &mut Option<PendingReady>) -> Option<EngineFigures> {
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
    figures: Option<EngineFigures>,
) {
    let startup = Startup {
        engine_figures: figures,
        ..ready.startup
    };
    let line = launch_line(plan, launch, shared, startup);
    launch.record = line.clone();
    launch.written_day = Some(context.write(line, ready.at).await);
}

/// Writes how a launch's startup ended once its engine ended: a ready line still waiting for its
/// figures gets them first, within their bound, and a startup that never became ready is failed
/// or stopped.
async fn finish(
    context: &RecordingContext,
    plan: &LaunchPlan,
    shared: &LaunchShared,
    launch: &mut RecordedLaunch,
    mut pending: Option<PendingReady>,
    end: &LaunchEnd,
    cancellation: &CancellationToken,
) {
    if pending.is_some() {
        let figures = tokio::select! {
            () = cancellation.cancelled() => return,
            figures = pending_figures(&mut pending) => figures,
        };
        let ready = pending.take().expect("pending ready line");
        write_ready(context, plan, shared, launch, ready, figures).await;
    } else if !launch.startup_ended() {
        let ended_at = context.recording.clock.wall_now();
        let line = launch_line(
            plan,
            launch,
            shared,
            ended_startup(
                launch,
                end,
                ended_at,
                context.recording.timing.startup_reading_interval,
            ),
        );
        context.write(line, ended_at).await;
    }
    debug!(
        event_kind = "telemetry_launch_ended",
        deployment_id = %plan.key.0,
        end = ?end,
        "engine start recording ended"
    );
}

/// Keys a launch: a started engine takes the next start number, and a rediscovered one continues
/// its launch line on disk when one matches its workload instance.
async fn key_launch(
    context: &RecordingContext,
    plan: &LaunchPlan,
    shared: &LaunchShared,
) -> RecordedLaunch {
    let disk = context.disk().await;
    let instance = WorkloadInstance {
        workload_id: plan.workload_id.0.clone(),
        process: shared.signals().process.clone(),
    };
    let found = match plan.origin {
        Origin::Rediscovered => disk.find(&plan.key, &instance.recorded()),
        Origin::Started { .. } => None,
    };
    if let Some(found) = found
        && let Some(Line::Launch(line)) = &found.line.line
    {
        let start = found.line.key.as_ref().map_or(0, |key| key.engine_start);
        context.note_start(&plan.key, start);
        let started_at = line
            .started_at_unix_ms
            .map(|started_at| UNIX_EPOCH + Duration::from_millis(started_at));
        let ready = line
            .startup
            .as_ref()
            .filter(|startup| startup.outcome() == StartupOutcome::Ready);
        debug!(
            event_kind = "telemetry_launch_continued",
            deployment_id = %plan.key.0,
            engine_start = start,
            "rediscovered engine continues its recorded launch"
        );
        return RecordedLaunch {
            record: found.line.clone(),
            written_day: Some(found.last_day.clone()),
            started_at,
            ready_at: started_at.zip(ready).map(|(started_at, startup)| {
                started_at + Duration::from_millis(startup.duration_ms)
            }),
            peak: PeakReadings::default(),
        };
    }
    let start = context.next_start(&plan.key, disk);
    RecordedLaunch {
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
            Origin::Started { at } => Some(at),
            Origin::Rediscovered => None,
        },
        ready_at: None,
        peak: PeakReadings::default(),
    }
}

/// One reading pass of a launch, with the host method the runtime's answer names.
struct Reading {
    reading: MemoryReading,
    host_method: Option<HostMemoryMethod>,
}

/// Takes one reading of the launch: the node's memory sample and the runtime's answer, read
/// together and each bounded.
async fn read(context: &RecordingContext, plan: &LaunchPlan, shared: &LaunchShared) -> Reading {
    let memory = Arc::clone(&context.recording.memory);
    let sample = async {
        match real_time::bound(
            READ_TIMEOUT,
            tokio::task::spawn_blocking(move || memory.sample_memory()),
        )
        .await
        {
            Ok(Ok(sample)) => Some(sample),
            _ => None,
        }
    };
    let runtime = async {
        let port = context.runtime.as_ref()?;
        real_time::bound(
            READ_TIMEOUT,
            port.read(&plan.execution_target_id, &plan.workload_id),
        )
        .await
        .ok()
        .flatten()
    };
    let (sample, runtime) = tokio::join!(sample, runtime);
    let identities = shared
        .signals()
        .process
        .clone()
        .into_iter()
        .collect::<BTreeSet<_>>();
    let (process, host) = match runtime {
        Some(ProcessMemoryObservation { memory, host, .. }) => (memory, host),
        None => (ProcessMemory::NotReported, HostMemory::NotMeasured),
    };
    let Some(sample) = sample else {
        return Reading {
            reading: MemoryReading::default(),
            host_method: None,
        };
    };
    reading_of(&plan.facts, &identities, &sample, &process, &host)
}

fn reading_of(
    facts: &LaunchFacts,
    identities: &BTreeSet<HostProcessIdentity>,
    sample: &MemorySample,
    process: &ProcessMemory,
    host: &HostMemory,
) -> Reading {
    Reading {
        reading: memory_reading(&ReadingPass {
            source: facts.source,
            gpus: &facts.gpus,
            identities,
            sample,
            process,
            host,
            host_scope: facts.host_scope,
            host_used_before_start: facts.host_used_before_start,
        }),
        host_method: host_memory_method(facts.host_scope, host),
    }
}

/// The startup of a launch whose engine ended before it was ready.
fn ended_startup(
    launch: &RecordedLaunch,
    end: &LaunchEnd,
    ended_at: SystemTime,
    interval: Duration,
) -> Startup {
    let (outcome, failure) = match end {
        LaunchEnd::Stopped => (StartupOutcome::Stopped, None),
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
        duration_ms: offset(launch.started_at, ended_at),
        start_peak: launch.started_at.and_then(|_| launch.peak.peak(interval)),
        ready: None,
        started_context: None,
        failure,
        engine_figures: None,
    }
}

/// A failed start's typed reason and figures: an out-of-memory kill, whatever the engine printed
/// before it, else the refusal the engine printed; an engine that printed none exited without a
/// recognized reason.
fn startup_failure(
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
            memory_method: Some(MemoryMethod {
                host: launch
                    .peak
                    .host_method
                    .unwrap_or(HostMemoryMethod::Unspecified)
                    .into(),
                gpu_scope: facts.gpu_scope.into(),
            }),
            startup: Some(startup),
            development: None,
            workload_instance_id: instance.recorded(),
        })),
        ..launch.record.clone()
    }
}

/// The highest readings over a stretch: each value its own maximum, the total the highest sum
/// taken at one instant, and the host method the readings named.
#[derive(Default)]
struct PeakReadings {
    highest: MemoryReading,
    highest_total_offset_ms: u64,
    reading_count: u32,
    host_method: Option<HostMemoryMethod>,
}

impl PeakReadings {
    fn add(&mut self, reading: &Reading, offset_ms: u64) {
        let reading_value = &reading.reading;
        self.reading_count = self.reading_count.saturating_add(1);
        self.host_method = self.host_method.or(reading.host_method);
        let highest = &mut self.highest;
        if highest.gpus.is_empty() {
            highest.gpus.clone_from(&reading_value.gpus);
        } else if highest.gpus.len() == reading_value.gpus.len() {
            for (highest, gpu) in highest.gpus.iter_mut().zip(&reading_value.gpus) {
                *highest = GpuReading {
                    bytes: highest.bytes.max(gpu.bytes),
                    others_bytes: max(highest.others_bytes, gpu.others_bytes),
                    device_used_bytes: max(highest.device_used_bytes, gpu.device_used_bytes),
                };
            }
        }
        if reading_value.total_bytes > highest.total_bytes {
            highest.total_bytes = reading_value.total_bytes;
            self.highest_total_offset_ms = offset_ms;
        }
        highest.host_bytes = max(highest.host_bytes, reading_value.host_bytes);
        highest.host_used_increase_bytes = max(
            highest.host_used_increase_bytes,
            reading_value.host_used_increase_bytes,
        );
        highest.others_host_bytes = max(highest.others_host_bytes, reading_value.others_host_bytes);
    }

    /// The peak of the readings taken, or `None` before the first one.
    fn peak(&self, interval: Duration) -> Option<MemoryPeak> {
        (self.reading_count > 0).then(|| MemoryPeak {
            highest: Some(self.highest.clone()),
            highest_total_offset_ms: self.highest_total_offset_ms,
            reading_count: self.reading_count,
            interval_ms: u32::try_from(interval.as_millis()).unwrap_or(u32::MAX),
        })
    }
}

/// Builds the facts of a launch line known when the launch begins, from the resolved launch, the
/// node's latest hardware collection before the engine started and the execution target.
fn launch_facts(
    recording: &LaunchRecording,
    launch: &ResolvedModelLaunch,
    collection: &HardwareCollection,
    engine_cache: Option<EngineCacheState>,
    target: &ExecutionTarget,
    source: AttributionSource,
) -> LaunchFacts {
    let snapshot = &launch.snapshot;
    let node = dotcore_domain::SiteNodeId::parse(&target.site_node_id).ok();
    let hardware = node
        .as_ref()
        .and_then(|node| collection.entry(node))
        .and_then(|entry| entry.snapshot.as_ref());
    let host = hardware.and_then(host_facts);
    let devices = ResolvedAccelerators::resolve(&target.accelerator_device_ids, hardware).ids;
    let facts = devices
        .iter()
        .map(|device_id| {
            hardware
                .into_iter()
                .flat_map(accelerator_facts)
                .find(|facts| facts.device_id == *device_id)
        })
        .collect::<Vec<_>>();
    let platform = target.platform.as_ref();
    let operating_system = platform.map_or("", |platform| platform.operating_system.as_str());
    let gpu_scope = match attributed_memory_scope(target) {
        AttributedMemoryScope::ProcessTree => AttributedScope::ProcessTree,
        _ => AttributedScope::Accelerator,
    };
    // Each dedicated GPU's free memory, listed only when every GPU has its own, and the host's
    // available memory.
    let gpu_free = facts
        .iter()
        .map(|facts| {
            let facts = facts.filter(|facts| !unified(facts))?;
            Some(
                facts
                    .total_memory_bytes?
                    .saturating_sub(facts.used_memory_bytes?),
            )
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    let mut inputs = launch.launch_inputs();
    // Only an engine whose launch keeps a cache waits for the state its start saw.
    if let Some(engine_cache) = engine_cache
        && inputs.engine_cache() == EngineCacheState::Unspecified
    {
        inputs.engine_cache = engine_cache.into();
    }
    inputs.free_before_start = Some(PoolBytes {
        gpu_bytes: gpu_free,
        host_bytes: host.map(|host| host.available_memory_bytes),
    });
    LaunchFacts {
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
            os_version: host
                .map_or_else(String::new, |host| host.operating_system_or_kernel.clone()),
            kernel_version: host.map_or_else(String::new, |host| host.kernel_version.clone()),
            host_memory_bytes: host.map(|host| host.total_memory_bytes),
            gpus: devices
                .iter()
                .zip(&facts)
                .map(|(device_id, facts)| gpu(device_id, *facts))
                .collect(),
        },
        gpu_scope,
        source,
        gpus: devices
            .iter()
            .zip(&facts)
            .map(|(device_id, facts)| ReadingGpu {
                device_id: device_id.clone(),
                unified: facts.is_some_and(unified),
            })
            .collect(),
        host_scope: HostScope::for_operating_system(operating_system),
        host_used_before_start: host.map(|host| {
            host.total_memory_bytes
                .saturating_sub(host.available_memory_bytes)
        }),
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

fn max(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    left.max(right)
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

/// Reads an engine's startup figures: those it printed, from its deployment's workload output
/// through its execution target's runtime, else those its `service` reports; none for an engine
/// with neither.
pub(super) fn engine_figures_future(
    registry: Arc<EngineIntegrationRegistry>,
    runtimes: RuntimeTargetMap,
    snapshot: ResolvedLocalModelDeploymentSnapshot,
    service: Option<WorkloadServiceAccess>,
    execution_target_id: String,
    workload_id: WorkloadId,
) -> EngineFiguresFuture {
    Box::pin(async move {
        let Some(extractor) = registry.startup_fact_extractor(&snapshot) else {
            let reported =
                service.and_then(|service| registry.reported_figures(&snapshot, &service));
            return reported?.await;
        };
        let output = WorkloadOutput {
            runtimes,
            execution_target_id,
            workload_id,
        };
        let (execution_target_id, workload_id) = (&output.execution_target_id, &output.workload_id);
        let read = read_startup_facts(extractor, |query| output.read_page(query))
            .await
            .inspect_err(|error| {
                warn!(
                    event_kind = "workload_telemetry_engine_facts_unavailable",
                    execution_target_id = %execution_target_id,
                    workload_id = %workload_id.0,
                    error = %format!("{error:#}"),
                    "engine startup facts could not be read"
                );
            })
            .ok()
            .flatten()?;
        // Lines a log store dropped never come back, so an incomplete read is reported, not retried.
        if !read.extracted.complete() {
            warn!(
                event_kind = "workload_telemetry_engine_facts_incomplete",
                execution_target_id = %execution_target_id,
                workload_id = %workload_id.0,
                missing = ?read.extracted.missing,
                read_end = ?read.end,
                skipped_crowded_second = read.skipped_crowded_second,
                "engine startup facts are incomplete"
            );
        }
        Some(read.extracted.facts)
    })
}

/// The output of one model workload, read through its execution target's runtime.
pub(super) struct WorkloadOutput {
    pub(super) runtimes: RuntimeTargetMap,
    pub(super) execution_target_id: String,
    pub(super) workload_id: WorkloadId,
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
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use dotcore_domain::{
        SiteNodeId,
        clock::VirtualClock,
        hardware_observation::{
            AcceleratorProcessObservation, AcceleratorSample, AcceleratorVendorProcessObservation,
            AcceleratorVendorProcessResult, HardwareSample, HostMemorySample,
            NodeHardwareObservation,
        },
    };
    use dotcore_proto::dotcore::{
        catalog::v1::{OciPlatform, StorageBinding, StorageKind, StoragePlacement},
        model::v1::{
            ModelDeploymentDesiredState,
            model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
        },
        observation::v1::{
            AcceleratorFactsSet, AcceleratorObservation, AcceleratorVendor, HostObservation,
            ObservationUnavailable,
        },
        telemetry::record::v1::{
            LaunchInputs, MemoryMode, OptionValues, ParameterValue, VllmFigures, parameter_value,
        },
    };
    use dotcore_runtime::{ProcessMemoryUnavailable, RuntimeBackendId, WorkloadCorrelation};
    use dotcore_site::node::hardware_inventory::{
        HardwareInventoryEntry, HardwareInventoryPublisher, HardwareInventorySource,
    };

    use super::*;
    use crate::model::realizer::accelerator_memory::{
        RuntimeMemoryReading,
        tests::{identity, process, target, timestamp},
    };

    const MIB: u64 = 1024 * 1024;

    /// 2026-12-16 23:59:00 UTC.
    const T0_SECONDS: u64 = 1_797_465_540;

    #[tokio::test]
    async fn a_ready_start_keeps_its_start_peak_above_the_ready_reading() {
        let node = Node::new(None);
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);

        records.started(
            node.mark(&records),
            &desired(),
            &docker_target(),
            &engine(41, 700),
        );
        node.reading(1).await;
        node.set_engine((41, 700), 3_000, 200);
        node.advance(Duration::from_millis(250));
        node.reading(2).await;
        node.set_engine((41, 700), 2_000, 150);
        node.advance(Duration::from_millis(100));
        records.ready("deployment", Some(context(32_768, 8_192)), no_figures);
        let lines = node.lines(1).await;

        let (record_id, day) = (lines[0].0.record_id.clone(), lines[0].1.clone());
        assert_eq!(day, "2026-12-16");
        assert_eq!(
            lines[0].0,
            RecordLine {
                record_id,
                key: Some(key(1)),
                line: Some(Line::Launch(LaunchLine {
                    started_at_unix_ms: Some(T0_SECONDS * 1_000),
                    eligibility: Some(Eligibility {
                        source: LaunchSource::Deployment.into(),
                        // The test snapshot names no catalog source, which is never the master.
                        catalog_origin: CatalogOrigin::Unspecified.into(),
                        simulated: false,
                    }),
                    build: Some(Build {
                        node_revision: String::new(),
                        development_build: true,
                        catalog_revision: String::new(),
                    }),
                    inputs: Some(inputs()),
                    machine: Some(machine()),
                    memory_method: Some(MemoryMethod {
                        host: HostMemoryMethod::CgroupChargedLessPageCache.into(),
                        gpu_scope: AttributedScope::Accelerator.into(),
                    }),
                    startup: Some(Startup {
                        outcome: StartupOutcome::Ready.into(),
                        duration_ms: 350,
                        start_peak: Some(MemoryPeak {
                            highest: Some(MemoryReading {
                                gpus: vec![GpuReading {
                                    bytes: 3_000 * MIB,
                                    others_bytes: Some(500 * MIB),
                                    device_used_bytes: Some(4_000 * MIB),
                                }],
                                host_bytes: Some(200 * MIB),
                                total_bytes: Some(3_200 * MIB),
                                host_used_increase_bytes: None,
                                // Host used is 24,000 MiB at every reading.
                                others_host_bytes: Some(23_900 * MIB),
                            }),
                            highest_total_offset_ms: 250,
                            reading_count: 3,
                            interval_ms: 250,
                        }),
                        ready: Some(reading(2_000, 150)),
                        started_context: Some(StartedContext {
                            total_context_tokens: Some(32_768),
                            context_tokens_per_request: Some(8_192),
                        }),
                        failure: None,
                        engine_figures: None,
                    }),
                    development: None,
                    workload_instance_id: "workload-a#41-700".to_owned(),
                })),
            }
        );
        assert_eq!(
            records.identity("deployment"),
            Some(LaunchIdentity {
                key: key(1),
                ready_at: Some(t0() + Duration::from_millis(350)),
            })
        );
    }

    #[tokio::test]
    async fn an_engine_that_ends_right_after_ready_is_recorded_ready() {
        let node = Node::new(None);
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);

        // Both signals wait for the task, as when a reading or the disk load is slow.
        records.started(
            node.mark(&records),
            &desired(),
            &docker_target(),
            &engine(41, 700),
        );
        node.advance(Duration::from_millis(300));
        records.ready("deployment", Some(context(32_768, 8_192)), no_figures);
        records.ended(
            "deployment",
            LaunchEnd::Exited {
                exit_status: Some(137),
                refusal: None,
                out_of_memory_killed: false,
            },
        );
        let lines = node.lines(1).await;

        let Some(Line::Launch(launch)) = &lines[0].0.line else {
            panic!("launch line expected");
        };
        assert_eq!(
            launch.startup,
            Some(Startup {
                outcome: StartupOutcome::Ready.into(),
                duration_ms: 300,
                // The engine ended before any reading, so neither is known.
                start_peak: None,
                ready: None,
                started_context: Some(StartedContext {
                    total_context_tokens: Some(32_768),
                    context_tokens_per_request: Some(8_192),
                }),
                failure: None,
                engine_figures: None,
            })
        );
    }

    #[tokio::test]
    async fn readings_go_on_while_the_figures_are_read_and_an_end_waits_for_them() {
        let node = Node::new(None);
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);
        let (figures, read_figures) = tokio::sync::oneshot::channel();

        records.started(
            node.mark(&records),
            &desired(),
            &docker_target(),
            &engine(41, 700),
        );
        node.reading(1).await;
        node.set_engine((41, 700), 2_000, 150);
        records.ready("deployment", None, move || {
            Box::pin(async move { read_figures.await.ok() })
        });
        // The ready reading is taken at ready, before the figures arrive.
        node.reading(2).await;
        node.set_engine((41, 700), 5_000, 150);
        node.advance(Duration::from_secs(1));
        node.reading(3).await;
        node.advance(Duration::from_secs(1));
        node.reading(4).await;
        records.ended(
            "deployment",
            LaunchEnd::Exited {
                exit_status: Some(137),
                refusal: None,
                out_of_memory_killed: false,
            },
        );
        let written_before_figures = node.written().len();
        let _ = figures.send(EngineFigures::Vllm(VllmFigures {
            extractor_version: 1,
            kv_cache_token_capacity: Some(172_480),
            ..VllmFigures::default()
        }));
        let lines = node.lines(1).await;

        assert_eq!(written_before_figures, 0);
        let Some(Line::Launch(launch)) = &lines[0].0.line else {
            panic!("launch line expected");
        };
        let startup = launch.startup.clone().expect("startup");
        assert_eq!(
            (
                startup.outcome(),
                startup.ready,
                startup.start_peak.map(|peak| peak.reading_count),
                startup.engine_figures,
            ),
            (
                StartupOutcome::Ready,
                Some(reading(2_000, 150)),
                Some(2),
                Some(EngineFigures::Vllm(VllmFigures {
                    extractor_version: 1,
                    kv_cache_token_capacity: Some(172_480),
                    ..VllmFigures::default()
                })),
            )
        );
    }

    #[tokio::test]
    async fn a_figures_read_that_never_answers_leaves_the_ready_line_without_figures() {
        let node = Node::new(None);
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);

        records.started(
            node.mark(&records),
            &desired(),
            &docker_target(),
            &engine(41, 700),
        );
        node.reading(1).await;
        records.ready("deployment", Some(context(32_768, 8_192)), || {
            Box::pin(std::future::pending())
        });
        node.reading(2).await;
        assert_eq!(node.written().len(), 0, "the line waits for the figures");
        node.advance(FIGURES_TIMEOUT);
        let lines = node.lines(1).await;

        let Some(Line::Launch(launch)) = &lines[0].0.line else {
            panic!("launch line expected");
        };
        let startup = launch.startup.clone().expect("startup");
        assert_eq!(
            (startup.outcome(), startup.ready, startup.engine_figures),
            (StartupOutcome::Ready, Some(reading(1_000, 100)), None)
        );
    }

    #[tokio::test]
    async fn a_blocked_sink_never_holds_up_the_hooks_reconciliation_calls() {
        let sink = Arc::new(BlockedSink::default());
        let node = Node::new(Some(Arc::clone(&sink) as Arc<dyn TelemetrySink>));
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);

        // The disk load and every write block until released; each hook still returns at once.
        let calls = tokio::task::spawn_blocking(move || {
            records.started(
                node.mark(&records),
                &desired(),
                &docker_target(),
                &engine(41, 700),
            );
            records.ready("deployment", None, no_figures);
            records.ended("deployment", LaunchEnd::Stopped);
            records.started(
                node.mark(&records),
                &desired(),
                &docker_target(),
                &engine(42, 900),
            );
            records.ended("deployment", LaunchEnd::Stopped);
            (node, records)
        });
        let (node, _records) = real_time::bound(Duration::from_secs(10), calls)
            .await
            .expect("hooks return while the sink is blocked")
            .expect("hooks run");
        sink.release();
        let lines = node.lines(2).await;
        let mut starts = lines
            .iter()
            .map(|(line, _)| {
                let Some(Line::Launch(launch)) = &line.line else {
                    panic!("launch line expected");
                };
                (
                    line.key.clone().expect("key").engine_start,
                    launch.startup.as_ref().expect("startup").outcome(),
                )
            })
            .collect::<Vec<_>>();
        // The two launches write from their own tasks, in either order.
        starts.sort();

        assert_eq!(
            starts,
            [(1, StartupOutcome::Ready), (2, StartupOutcome::Stopped)]
        );
    }

    #[tokio::test]
    async fn a_crash_restart_is_a_new_launch_with_its_own_started_context() {
        let node = Node::new(None);
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);

        records.started(
            node.mark(&records),
            &desired(),
            &docker_target(),
            &engine(41, 700),
        );
        node.reading(1).await;
        records.ready("deployment", Some(context(32_768, 8_192)), vllm_figures);
        node.lines(1).await;
        records.ended(
            "deployment",
            LaunchEnd::Exited {
                exit_status: Some(137),
                refusal: None,
                out_of_memory_killed: false,
            },
        );
        node.advance(Duration::from_secs(5));
        node.set_engine((42, 900), 1_000, 100);
        records.started(
            node.mark(&records),
            &desired(),
            &docker_target(),
            &engine(42, 900),
        );
        node.reading(3).await;
        records.ready("deployment", Some(context(16_384, 4_096)), no_figures);
        let lines = node.lines(2).await;

        let launches = lines
            .iter()
            .map(|(line, _)| {
                let Some(Line::Launch(launch)) = &line.line else {
                    panic!("launch line expected: {line:?}");
                };
                let startup = launch.startup.clone().expect("startup");
                (
                    line.key.clone().expect("key"),
                    launch.started_at_unix_ms,
                    launch.workload_instance_id.clone(),
                    startup.started_context,
                    startup.engine_figures,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            launches,
            vec![
                (
                    key(1),
                    Some(T0_SECONDS * 1_000),
                    "workload-a#41-700".to_owned(),
                    Some(StartedContext {
                        total_context_tokens: Some(32_768),
                        context_tokens_per_request: Some(8_192),
                    }),
                    Some(EngineFigures::Vllm(VllmFigures {
                        extractor_version: 1,
                        kv_cache_token_capacity: Some(172_480),
                        ..VllmFigures::default()
                    })),
                ),
                (
                    key(2),
                    Some((T0_SECONDS + 5) * 1_000),
                    "workload-a#42-900".to_owned(),
                    Some(StartedContext {
                        total_context_tokens: Some(16_384),
                        context_tokens_per_request: Some(4_096),
                    }),
                    None,
                ),
            ]
        );
        assert_ne!(lines[0].0.record_id, lines[1].0.record_id);
    }

    #[tokio::test]
    async fn a_failed_start_keeps_its_typed_reason_and_figures() {
        let node = Node::new(None);
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);

        records.started(
            node.mark(&records),
            &desired(),
            &docker_target(),
            &engine(41, 700),
        );
        node.reading(1).await;
        node.advance(Duration::from_millis(400));
        node.reading(2).await;
        records.ended(
            "deployment",
            LaunchEnd::Exited {
                exit_status: Some(1),
                refusal: Some(StartupRefusal::InsufficientFreeMemory {
                    needed_bytes: 30_000 * MIB,
                    free_bytes: 28_000 * MIB,
                    line: "free memory on device is less than desired".to_owned(),
                }),
                out_of_memory_killed: false,
            },
        );
        let lines = node.lines(1).await;

        let Some(Line::Launch(launch)) = &lines[0].0.line else {
            panic!("launch line expected");
        };
        assert_eq!(
            launch.startup,
            Some(Startup {
                outcome: StartupOutcome::Failed.into(),
                duration_ms: 400,
                start_peak: Some(MemoryPeak {
                    highest: Some(reading(1_000, 100)),
                    highest_total_offset_ms: 0,
                    reading_count: 2,
                    interval_ms: 250,
                }),
                ready: None,
                started_context: None,
                failure: Some(StartupFailure {
                    reason: StartupFailureReason::InsufficientFreeMemory.into(),
                    needed_bytes: Some(30_000 * MIB),
                    available_bytes: Some(28_000 * MIB),
                    context_tokens: None,
                    exit_code: Some(1),
                }),
                engine_figures: None,
            })
        );
        assert_eq!(records.identity("deployment"), None, "the launch ended");
    }

    #[tokio::test]
    async fn an_out_of_memory_kill_is_the_failed_starts_reason_over_what_the_engine_printed() {
        let node = Node::new(None);
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);

        records.started(
            node.mark(&records),
            &desired(),
            &docker_target(),
            &engine(41, 700),
        );
        node.reading(1).await;
        records.ended(
            "deployment",
            LaunchEnd::Exited {
                exit_status: Some(137),
                out_of_memory_killed: true,
                refusal: Some(StartupRefusal::InsufficientFreeMemory {
                    needed_bytes: 30_000 * MIB,
                    free_bytes: 28_000 * MIB,
                    line: "free memory on device is less than desired".to_owned(),
                }),
            },
        );
        let lines = node.lines(1).await;

        let Some(Line::Launch(launch)) = &lines[0].0.line else {
            panic!("launch line expected");
        };
        let startup = launch.startup.as_ref().expect("startup");
        assert_eq!(startup.outcome(), StartupOutcome::Failed);
        assert_eq!(
            startup.failure,
            Some(StartupFailure {
                reason: StartupFailureReason::OutOfMemoryKill.into(),
                needed_bytes: None,
                available_bytes: None,
                context_tokens: None,
                exit_code: Some(137),
            })
        );
    }

    #[tokio::test]
    async fn an_engine_cache_takes_the_state_its_start_saw_and_an_engine_without_one_keeps_none() {
        let cached = desired_with_engine_cache();
        let cases = [
            (
                &cached,
                Some(EngineCacheState::Cold),
                EngineCacheState::Cold,
            ),
            (
                &cached,
                Some(EngineCacheState::Existing),
                EngineCacheState::Existing,
            ),
            (&cached, None, EngineCacheState::Unspecified),
            (
                &desired(),
                Some(EngineCacheState::Cold),
                EngineCacheState::None,
            ),
        ];
        for (desired, seen, expected) in cases {
            let node = Node::new(None);
            let records = node.records();
            node.set_engine((41, 700), 1_000, 100);

            records.started(
                node.mark(&records).with_engine_cache(seen),
                desired,
                &docker_target(),
                &engine(41, 700),
            );
            node.reading(1).await;
            records.ended("deployment", LaunchEnd::Stopped);
            let lines = node.lines(1).await;

            let Some(Line::Launch(launch)) = &lines[0].0.line else {
                panic!("launch line expected");
            };
            let inputs = launch.inputs.as_ref().expect("inputs");
            assert_eq!(inputs.engine_cache(), expected, "{seen:?}");
        }
    }

    #[tokio::test]
    async fn an_unavailable_reading_is_recorded_as_empty_never_as_zero() {
        let node = Node::new(None);
        let records = node.records();
        node.set_unavailable();

        records.started(
            node.mark(&records),
            &desired(),
            &docker_target(),
            &engine(41, 700),
        );
        node.reading(1).await;
        records.ready("deployment", None, no_figures);
        let lines = node.lines(1).await;

        let Some(Line::Launch(launch)) = &lines[0].0.line else {
            panic!("launch line expected");
        };
        let startup = launch.startup.clone().expect("startup");
        assert_eq!(startup.ready, Some(MemoryReading::default()));
        assert_eq!(startup.start_peak.map(|peak| peak.reading_count), Some(2));
        assert_eq!(
            launch.memory_method,
            Some(MemoryMethod {
                host: HostMemoryMethod::Unspecified.into(),
                gpu_scope: AttributedScope::Accelerator.into(),
            })
        );
    }

    #[tokio::test]
    async fn a_running_launch_repeats_its_line_with_the_same_identity_in_each_day_file() {
        let node = Node::new(None);
        let records = node.records();
        node.set_engine((41, 700), 1_000, 100);

        records.started(
            node.mark(&records),
            &desired(),
            &docker_target(),
            &engine(41, 700),
        );
        node.reading(1).await;
        records.ready("deployment", None, no_figures);
        node.lines(1).await;
        node.advance(Duration::from_secs(61));
        let lines = node.lines(2).await;

        assert_eq!(lines[0].1, "2026-12-16");
        assert_eq!(lines[1], (lines[0].0.clone(), "2026-12-17".to_owned()));
    }

    #[tokio::test]
    async fn after_a_backend_restart_the_same_engine_keeps_its_start_number_and_ready_time() {
        let directory = crate::test_support::canonical_tempdir().expect("temporary directory");
        let sink: Arc<dyn TelemetrySink> = Arc::new(crate::telemetry::FileTelemetrySink::new(
            directory.path().to_path_buf(),
        ));
        let node = Node::new(Some(Arc::clone(&sink)));
        let before = node.records();
        node.set_engine((41, 700), 1_000, 100);
        before.started(
            node.mark(&before),
            &desired(),
            &docker_target(),
            &engine(41, 700),
        );
        node.reading(1).await;
        node.advance(Duration::from_millis(300));
        before.ready("deployment", None, no_figures);
        node.lines(1).await;
        drop(before);
        // A damaged line from the interrupted backend is skipped.
        std::fs::OpenOptions::new()
            .append(true)
            .open(directory.path().join("records/2026-12-16.jsonl"))
            .and_then(|mut file| std::io::Write::write_all(&mut file, b"{damaged\n"))
            .expect("damage appends");

        let after = node.records();
        node.advance(Duration::from_secs(10));
        after.observed(
            &node.collection(),
            &desired(),
            &docker_target(),
            &engine(41, 700),
        );
        let continued = node.identity(&after).await;
        // The engine crashed while the backend was down: its restart numbers after it.
        after.ended(
            "deployment",
            LaunchEnd::Exited {
                exit_status: None,
                refusal: None,
                out_of_memory_killed: false,
            },
        );
        after.started(
            node.mark(&after),
            &desired(),
            &docker_target(),
            &engine(42, 900),
        );
        let restarted = node.identity(&after).await;
        // An engine the backend never saw start, with no line on disk, is numbered after them.
        let other = node.records();
        other.observed(
            &node.collection(),
            &desired(),
            &docker_target(),
            &engine(43, 100),
        );
        let unknown = node.identity(&other).await;

        assert_eq!(
            continued,
            LaunchIdentity {
                key: key(1),
                ready_at: Some(t0() + Duration::from_millis(300)),
            }
        );
        assert_eq!(
            restarted,
            LaunchIdentity {
                key: key(2),
                ready_at: None,
            }
        );
        assert_eq!(
            unknown,
            LaunchIdentity {
                key: key(2),
                ready_at: None,
            },
            "the restart's line isn't written before it is ready"
        );
        assert_eq!(
            node.lines(1).await.len(),
            1,
            "the continued line isn't rewritten"
        );
    }

    #[test]
    fn a_rediscovered_engine_is_matched_only_by_its_own_instance() {
        let line = |start: u64, instance: &str| RecordedLine {
            line: RecordLine {
                record_id: format!("record-{start}"),
                key: Some(key(start)),
                line: Some(Line::Launch(LaunchLine {
                    workload_instance_id: instance.to_owned(),
                    ..LaunchLine::default()
                })),
            },
            last_day: "2026-12-16".to_owned(),
        };
        let disk = DiskLaunches::index(vec![
            line(1, "workload-a#41-700"),
            line(2, "workload-a#42-900"),
        ]);
        let generation = ("deployment".to_owned(), 3);

        assert_eq!(disk.highest_start(&generation), 2);
        assert_eq!(
            disk.find(&generation, "workload-a#41-700")
                .map(|found| found.line.record_id.as_str()),
            Some("record-1")
        );
        assert_eq!(disk.find(&generation, "workload-a#43-100"), None);
        assert_eq!(disk.highest_start(&("deployment".to_owned(), 4)), 0);
    }

    /// A node's clock, memory and runtime, and the records its launches write.
    struct Node {
        clock: VirtualClock,
        sink: Arc<dyn TelemetrySink>,
        lines: Option<Arc<MemorySink>>,
        memory: Arc<FakeMemory>,
        port: Arc<FakePort>,
        inventory: HardwareInventoryPublisher,
        source: Arc<dyn HardwareInventorySource>,
    }

    impl Node {
        /// A node recording to `sink`, or to memory without one.
        fn new(sink: Option<Arc<dyn TelemetrySink>>) -> Self {
            let lines = sink.is_none().then(|| Arc::new(MemorySink::default()));
            let sink = sink.unwrap_or_else(|| {
                Arc::clone(lines.as_ref().expect("memory sink")) as Arc<dyn TelemetrySink>
            });
            let (inventory, source) = HardwareInventoryPublisher::new();
            inventory.publish(&SiteNodeId::for_test("node-a"), collected());
            Self {
                clock: VirtualClock::starting_at(t0()),
                sink,
                lines,
                memory: Arc::new(FakeMemory::default()),
                port: Arc::new(FakePort::default()),
                inventory,
                source: Arc::new(source),
            }
        }

        /// Launch records of a backend process on this node.
        fn records(&self) -> LaunchRecords {
            LaunchRecords::new(
                LaunchRecording {
                    sink: Arc::clone(&self.sink),
                    memory: Arc::clone(&self.memory)
                        as Arc<dyn HardwareSnapshotSource + Send + Sync>,
                    node_revision: None,
                    timing: TelemetryTiming {
                        startup_reading_interval: Duration::from_millis(250),
                        ready_reading_interval: Duration::from_secs(1),
                    },
                    clock: Arc::new(self.clock.clone()),
                },
                Some(Arc::clone(&self.port) as Arc<dyn ProcessMemoryPort>),
            )
        }

        fn collection(&self) -> HardwareCollection {
            let _ = &self.inventory;
            self.source.collection()
        }

        fn mark(&self, records: &LaunchRecords) -> EngineStartMark {
            records.start_mark(self.collection())
        }

        fn advance(&self, by: Duration) {
            self.clock.advance(by);
        }

        /// The engine process `(id, start token)` holds `gpu` MiB on its GPU and `host` MiB of
        /// host memory.
        fn set_engine(&self, engine: (u32, u64), gpu: u64, host: u64) {
            *self.memory.sample.lock().expect("sample") = sample(engine, Some(gpu * MIB));
            *self.port.host.lock().expect("host") = Some(host * MIB);
        }

        /// Neither the GPU rows nor the host memory can be read.
        fn set_unavailable(&self) {
            let mut unavailable = sample((41, 700), None);
            unavailable.accelerator_processes =
                AcceleratorProcessObservation::Unavailable(ObservationUnavailable {
                    code: "PROCESS_OBSERVATION_UNAVAILABLE".to_owned(),
                    message: "unavailable".to_owned(),
                });
            *self.memory.sample.lock().expect("sample") = unavailable;
            *self.port.host.lock().expect("host") = None;
        }

        /// Waits until `count` readings were taken.
        async fn reading(&self, count: usize) {
            wait("readings", || {
                self.memory.reads.load(Ordering::SeqCst) >= count
            })
            .await;
        }

        /// Waits for `count` lines and returns them with their day.
        async fn lines(&self, count: usize) -> Vec<(RecordLine, String)> {
            wait("record lines", || self.written().len() >= count).await;
            self.written()
        }

        fn written(&self) -> Vec<(RecordLine, String)> {
            match &self.lines {
                Some(lines) => lines.lines.lock().expect("lines").clone(),
                None => self
                    .sink
                    .recorded_launches()
                    .into_iter()
                    .map(|recorded| (recorded.line, recorded.last_day))
                    .collect(),
            }
        }

        async fn identity(&self, records: &LaunchRecords) -> LaunchIdentity {
            wait("launch identity", || {
                records.identity("deployment").is_some()
            })
            .await;
            records.identity("deployment").expect("identity")
        }
    }

    async fn wait(what: &str, done: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(tokio::time::Instant::now() < deadline, "{what} never came");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Record lines kept in memory with their day.
    #[derive(Default)]
    struct MemorySink {
        lines: Mutex<Vec<(RecordLine, String)>>,
    }

    impl TelemetrySink for MemorySink {
        fn record_line(&self, line: &RecordLine, day: &str) {
            self.lines
                .lock()
                .expect("lines")
                .push((line.clone(), day.to_owned()));
        }

        fn recorded_launches(&self) -> Vec<RecordedLine> {
            Vec::new()
        }
    }

    /// A sink whose reads and writes block until released, as a stalled disk does.
    #[derive(Default)]
    struct BlockedSink {
        released: Mutex<bool>,
        changed: std::sync::Condvar,
        lines: MemorySink,
    }

    impl BlockedSink {
        fn release(&self) {
            *self.released.lock().expect("gate") = true;
            self.changed.notify_all();
        }

        fn wait(&self) {
            let released = self.released.lock().expect("gate");
            let _released = self
                .changed
                .wait_while(released, |released| !*released)
                .expect("gate");
        }
    }

    impl TelemetrySink for BlockedSink {
        fn record_line(&self, line: &RecordLine, day: &str) {
            self.wait();
            self.lines.record_line(line, day);
        }

        fn recorded_launches(&self) -> Vec<RecordedLine> {
            self.wait();
            self.lines
                .lines
                .lock()
                .expect("lines")
                .iter()
                .map(|(line, day)| RecordedLine {
                    line: line.clone(),
                    last_day: day.clone(),
                })
                .collect()
        }
    }

    /// The node's memory, counting each light read.
    struct FakeMemory {
        sample: Mutex<MemorySample>,
        reads: AtomicUsize,
    }

    impl Default for FakeMemory {
        fn default() -> Self {
            Self {
                sample: Mutex::new(sample((41, 700), None)),
                reads: AtomicUsize::new(0),
            }
        }
    }

    impl HardwareSnapshotSource for FakeMemory {
        fn collect_snapshot(&self) -> HardwareSnapshot {
            HardwareSnapshot::default()
        }

        fn sample(&self) -> HardwareSample {
            HardwareSample::default()
        }

        fn sample_memory(&self) -> MemorySample {
            let sample = self.sample.lock().expect("sample").clone();
            self.reads.fetch_add(1, Ordering::SeqCst);
            sample
        }
    }

    /// The runtime's host memory answer: a control group figure, or unavailable without one.
    #[derive(Default)]
    struct FakePort {
        host: Mutex<Option<u64>>,
    }

    impl ProcessMemoryPort for FakePort {
        fn observe<'a>(
            &'a self,
            _: &'a str,
            _: &'a WorkloadId,
            _: Option<&'a HostProcessIdentity>,
        ) -> Pin<Box<dyn Future<Output = RuntimeMemoryReading> + Send + 'a>> {
            Box::pin(std::future::ready(RuntimeMemoryReading::NotReported))
        }

        fn read<'a>(
            &'a self,
            _: &'a str,
            _: &'a WorkloadId,
        ) -> Pin<Box<dyn Future<Output = Option<ProcessMemoryObservation>> + Send + 'a>> {
            let host = match *self.host.lock().expect("host") {
                Some(bytes) => HostMemory::ControlGroup { bytes },
                None => HostMemory::Unavailable(ProcessMemoryUnavailable::Read(anyhow::anyhow!(
                    "unreadable"
                ))),
            };
            Box::pin(std::future::ready(Some(ProcessMemoryObservation {
                observed_at: UNIX_EPOCH,
                memory: ProcessMemory::NotReported,
                host,
                process: None,
            })))
        }
    }

    /// A memory sample with the engine process's row at `bytes`, another workload's at 500 MiB,
    /// 4,000 MiB used on the device and 24,000 of 64,000 MiB used on the host.
    fn sample((process_id, start_token): (u32, u64), bytes: Option<u64>) -> MemorySample {
        MemorySample {
            host: Some(HostMemorySample {
                total_bytes: 64_000 * MIB,
                available_bytes: 40_000 * MIB,
                cached_bytes: None,
            }),
            accelerators: vec![AcceleratorSample {
                memory_total_bytes: Some(32_000 * MIB),
                memory_used_bytes: Some(4_000 * MIB),
                ..AcceleratorSample::new("GPU-a".to_owned())
            }],
            accelerator_processes: AcceleratorProcessObservation::Observed(vec![
                AcceleratorVendorProcessObservation {
                    vendor: AcceleratorVendor::Nvidia,
                    result: AcceleratorVendorProcessResult::Observed(
                        bytes
                            .map(|bytes| process("GPU-a", process_id, start_token, Some(bytes)))
                            .into_iter()
                            .chain([process("GPU-a", 99, 1, Some(500 * MIB))])
                            .collect(),
                    ),
                },
            ]),
        }
    }

    fn reading(gpu: u64, host: u64) -> MemoryReading {
        MemoryReading {
            gpus: vec![GpuReading {
                bytes: gpu * MIB,
                others_bytes: Some(500 * MIB),
                device_used_bytes: Some(4_000 * MIB),
            }],
            host_bytes: Some(host * MIB),
            total_bytes: Some((gpu + host) * MIB),
            host_used_increase_bytes: None,
            others_host_bytes: Some((24_000 - host) * MIB),
        }
    }

    /// The node's collection before the engine starts: 2,000 of 32,000 MiB used on its GPU.
    fn collected() -> HardwareInventoryEntry {
        HardwareInventoryEntry::succeeded(
            NodeHardwareObservation {
                snapshot: HardwareSnapshot {
                    observed_at: Some(timestamp(10)),
                    host: Some(HostObservation {
                        result: Some(host_observation::Result::Facts(HostFacts {
                            operating_system_or_kernel: "Linux 24.04 Ubuntu".to_owned(),
                            kernel_version: "6.12.0-55-generic".to_owned(),
                            total_memory_bytes: 64_000 * MIB,
                            available_memory_bytes: 41_000 * MIB,
                            ..HostFacts::default()
                        })),
                    }),
                    accelerators: vec![AcceleratorObservation {
                        vendor: AcceleratorVendor::Nvidia.into(),
                        result: Some(accelerator_observation::Result::Facts(
                            AcceleratorFactsSet {
                                facts: vec![AcceleratorFacts {
                                    vendor: AcceleratorVendor::Nvidia.into(),
                                    model: "NVIDIA GeForce RTX 5090".to_owned(),
                                    memory_architecture: AcceleratorMemoryArchitecture::Dedicated
                                        .into(),
                                    total_memory_bytes: Some(32_000 * MIB),
                                    driver_or_runtime_version: "580.95".to_owned(),
                                    cuda_driver_version: "13.0".to_owned(),
                                    device_id: "GPU-a".to_owned(),
                                    vendor_index: Some(0),
                                    used_memory_bytes: Some(2_000 * MIB),
                                    working_set_limit_bytes: None,
                                    supported_signals: Vec::new(),
                                }],
                            },
                        )),
                    }],
                },
                accelerator_processes: AcceleratorProcessObservation::Observed(Vec::new()),
            },
            timestamp(11),
        )
    }

    fn inputs() -> LaunchInputs {
        let unsigned = |parameter_id: &str, value: u64| ParameterValue {
            parameter_id: parameter_id.to_owned(),
            value: Some(parameter_value::Value::UnsignedInteger(value)),
        };
        LaunchInputs {
            model_id: "fixture-model".to_owned(),
            configuration_id: "fixture-configuration".to_owned(),
            hardware_class_id: "nvidia".to_owned(),
            model_artifact_id: "fixture-artifact".to_owned(),
            auxiliary_artifact_ids: Vec::new(),
            engine_release_id: "fixture-engine".to_owned(),
            engine_artifact_id: "fixture-linux".to_owned(),
            engine_parameter_values: vec![
                unsigned("prompt-cache-memory-mib", 0),
                unsigned("total-context", 32_768),
                unsigned("parallel-requests", 4),
                unsigned("context-per-request", 32_768),
            ],
            option_values: Vec::<OptionValues>::new(),
            memory_mode: MemoryMode::ByContext.into(),
            maximum_context_tokens: Some(32_768),
            estimate: None,
            whole_pool_claim: None,
            free_before_start: Some(PoolBytes {
                gpu_bytes: vec![30_000 * MIB],
                host_bytes: Some(41_000 * MIB),
            }),
            engine_cache: dotcore_proto::dotcore::telemetry::record::v1::EngineCacheState::None
                .into(),
            launch_argument_tokens: [
                "<engine>",
                "--model",
                "<artifact:model>",
                "--alias",
                "fixture-model",
                "--host",
                "<host:http>",
                "--port",
                "<port:http>",
                "--ctx-size",
                "32768",
                "--n-gpu-layers",
                "0",
                "--cache-ram",
                "0",
                "-np",
                "4",
                "--kv-unified",
            ]
            .map(str::to_owned)
            .to_vec(),
            custom_argument_tokens: Vec::new(),
        }
    }

    fn machine() -> Machine {
        Machine {
            node_id: SiteNodeId::for_test("node-a").to_string(),
            os: "linux".to_owned(),
            architecture: "amd64".to_owned(),
            os_version: "Linux 24.04 Ubuntu".to_owned(),
            kernel_version: "6.12.0-55-generic".to_owned(),
            host_memory_bytes: Some(64_000 * MIB),
            gpus: vec![Gpu {
                device_id: "GPU-a".to_owned(),
                model: "NVIDIA GeForce RTX 5090".to_owned(),
                memory_architecture: MemoryArchitecture::Dedicated.into(),
                memory_bytes: Some(32_000 * MIB),
                driver_version: "580.95".to_owned(),
                cuda_driver_version: "13.0".to_owned(),
                working_set_limit_bytes: None,
            }],
        }
    }

    fn desired() -> ModelDeploymentDeclaration {
        ModelDeploymentDeclaration {
            lifecycle_generation: 3,
            ..crate::model::test_support::test_desired_deployment(
                "fixture-model",
                ModelDeploymentDesiredState::Present,
            )
        }
    }

    /// The test deployment, on an engine that keeps a cache shared by its artifact's deployments.
    fn desired_with_engine_cache() -> ModelDeploymentDeclaration {
        let mut desired = desired();
        let Some(ModelDeploymentSnapshotSource::Local(local)) = desired
            .snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.source.as_mut())
        else {
            panic!("local snapshot expected");
        };
        local
            .engine_artifact
            .as_mut()
            .expect("engine artifact")
            .storage_bindings
            .push(StorageBinding {
                binding_name: "engine-cache".to_owned(),
                mount_path: "/var/cache/dotcore-engine".to_owned(),
                kind: StorageKind::Cache.into(),
                placements: vec![StoragePlacement::EngineArtifact.into()],
                ..StorageBinding::default()
            });
        desired
    }

    fn docker_target() -> ExecutionTarget {
        ExecutionTarget {
            platform: Some(OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: "amd64".to_owned(),
                variant: None,
            }),
            ..target()
        }
    }

    fn engine(process_id: u32, process_start_token: u64) -> ObservedWorkload {
        ObservedWorkload {
            workload_id: WorkloadId("workload-a".to_owned()),
            correlation: WorkloadCorrelation {
                owner_id: "deployment".to_owned(),
                reconcile_generation: 3,
            },
            backend_id: RuntimeBackendId("docker".to_owned()),
            loopback_endpoints: Vec::new(),
            services: Vec::new(),
            host_process: Some(identity("node-a", process_id, process_start_token)),
        }
    }

    fn key(engine_start: u64) -> LaunchKey {
        LaunchKey {
            deployment_id: "deployment".to_owned(),
            lifecycle_generation: 3,
            engine_start,
        }
    }

    fn context(total: u64, per_request: u64) -> DeploymentStartedContext {
        DeploymentStartedContext {
            total_context_tokens: Some(total),
            context_tokens_per_request: Some(per_request),
            overcommit: None,
        }
    }

    fn no_figures() -> EngineFiguresFuture {
        Box::pin(std::future::ready(None))
    }

    fn vllm_figures() -> EngineFiguresFuture {
        Box::pin(std::future::ready(Some(EngineFigures::Vllm(VllmFigures {
            extractor_version: 1,
            kv_cache_token_capacity: Some(172_480),
            ..VllmFigures::default()
        }))))
    }

    fn t0() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(T0_SECONDS)
    }
}
