//! Follows one model or application deployment until it runs or fails, for example right after a
//! deploy, showing its start steps as they change.
//!
//! The wait first decides from a direct read of the deployment, then follows the manager's resource
//! watch, which sends every deployment of the kind whenever they change, and decides again from
//! each of its reads. Ready ends the wait with a summary line, or the deployment's document when
//! asked for YAML; a failure, a pause, a teardown or a removal ends it with a failure, and anything
//! else keeps it waiting. A new watch can start from a read older than the direct one, such as the
//! paused deployment from before a resume, so a watch read of the deployment older than the newest
//! read the wait accepted is skipped, and a removal counts only once a watch read held the
//! deployment. A watch the manager ends as worth retrying is opened again a few times; a silent or
//! broken one ends the wait. An optional time limit ends it with its own exit code, and an
//! interrupt stops following and leaves the deployment as it is.

use std::{fmt, str::FromStr, time::Duration};

use anyhow::Context;
use clap::Args;
use dotcore_domain::{
    real_time,
    timing::{Timing, WatchTiming},
};
use dotcore_proto::{
    dotcore::watch::v1::{
        ResourceSubscription, WatchResourcesRequest, keyed_resource, resource_subscription,
        watch_resources_response,
    },
    google::protobuf::Timestamp,
};
use tokio::time::Instant;
use tonic::{Code, Status};

use super::{
    DeploymentDocument, DeploymentGroup, ManagedDeployment, Manager, ManagerArgs, NodeNames,
    find_deployment, single_line,
};
use crate::{
    output::{LazyTerminal, OutputFormat, present_on, write_yaml},
    terminal::{BlockContent, BlockEnd, LiveBlock, Message, PromptError, Terminal},
};

/// The key naming the one subscription of a wait's watch.
const WATCH_KEY: &str = "deployments";

/// Times in a row a watch is opened again after the manager ended it as worth retrying, without
/// a read in between, before the wait gives up on the manager.
const MAX_REOPENS: u32 = 3;

/// Arguments of a deployment's wait command.
#[derive(Debug, Args)]
pub(crate) struct WaitArgs {
    /// Name or ID of the deployment.
    #[arg(value_name = "DEPLOYMENT")]
    reference: String,

    /// Stop waiting after this long, such as 90s, 30m or 2h, and exit with code 124.
    #[arg(long, value_name = "DURATION")]
    timeout: Option<WaitTimeout>,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Follows the referenced deployment until it is ready or ends otherwise.
pub(crate) async fn deployment_wait<T: WaitedDeployment>(
    arguments: WaitArgs,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let deployment = find_deployment::<T>(&manager, &arguments.reference).await?;
    wait_for(
        &manager,
        &mut LazyTerminal::new(),
        deployment,
        arguments.timeout.as_ref(),
        format,
    )
    .await
}

/// Follows `deployment` on `terminal`'s progress block until it is ready, then prints its summary
/// line, or its document when asked for YAML. Any other end is an error: a [`WaitError`], or an
/// operator cancel on an interrupt.
pub(crate) async fn wait_for<T: WaitedDeployment>(
    manager: &Manager,
    terminal: &mut dyn Terminal,
    deployment: T,
    timeout: Option<&WaitTimeout>,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let subject = Subject::of(&deployment);
    let timing = Timing::for_process().watch;
    let deadline = timeout.map(|timeout| Instant::now() + timeout.duration);
    // Names only decorate the title; past the time limit the wait goes on to time out at once.
    let nodes = match bounded(deadline, timing.watcher_silence, manager.node_names()).await {
        Bounded::Done(nodes) => nodes,
        Bounded::Expired => NodeNames::default(),
        Bounded::Interrupted => return Err(PromptError::Cancelled.into()),
    };
    let title = match deployment.placement() {
        Some(placement) => format!(
            "Waiting for {} ({}) on {}",
            subject.name,
            subject.id,
            single_line(nodes.display(&placement.site_node_id))
        ),
        None => format!("Waiting for {} ({})", subject.name, subject.id),
    };
    let mut tracker = Tracker::<T>::new(&subject.id);

    let stop = {
        let mut block = terminal.live_block(&title);
        let stop = match tracker.accept(deployment) {
            Observation::Ended(outcome) => Stop::Ended(outcome),
            observation => {
                if let Observation::Starting(content) = observation {
                    // Progress only; a closed stderr doesn't stop the wait.
                    let _ = block.show(&content);
                }
                tokio::select! {
                    stop = follow(manager, &mut tracker, block.as_mut(), timing) => stop,
                    _ = tokio::signal::ctrl_c() => Stop::Interrupted,
                    () = until(deadline) => Stop::TimedOut,
                }
            }
        };
        // Progress only; a closed stderr leaves the outcome to stdout and the exit code.
        if matches!(stop, Stop::Ended(Outcome::Ready)) && tracker.showed_status {
            // The status word shown last no longer holds, and the end would tick it.
            let _ = block.show(&BlockContent::Status("Ready".to_owned()));
        }
        let _ = block.finish(stop.block_end());
        stop
    };

    let outcome = match stop {
        Stop::Ended(outcome) => outcome,
        Stop::Interrupted => return Err(PromptError::Cancelled.into()),
        Stop::TimedOut => {
            return Err(WaitError::TimedOut {
                last: tracker.last_state(),
                timeout: timeout.map_or_else(String::new, |timeout| timeout.text.clone()),
                subject,
            }
            .into());
        }
        Stop::Lost(reason) => return Err(WaitError::Lost { subject, reason }.into()),
    };
    let error = match outcome {
        Outcome::Ready => {
            let ready = tracker
                .last
                .context("a ready outcome follows a read of the deployment")?;
            return report_ready(manager, terminal, ready, &nodes, deadline, timing, format).await;
        }
        Outcome::Failed(failure) => WaitError::Failed { subject, failure },
        Outcome::Paused => WaitError::Paused { subject },
        Outcome::TornDown => WaitError::TornDown { subject },
        Outcome::Removed => WaitError::Removed { subject },
    };
    Err(error.into())
}

/// A kind of deployment a wait follows, implemented by the model and the application deployment
/// messages. Each kind owns its step labels, state words and the rules for when it is ready.
pub(crate) trait WaitedDeployment: ManagedDeployment {
    /// The watch subscription that streams every deployment of the kind.
    fn subscription() -> resource_subscription::Kind;

    /// The deployments a watch read holds, or `None` for a read of another kind.
    fn deployments(payload: keyed_resource::Payload) -> Option<Vec<Self>>;

    /// What the deployment shows while it starts, and where it stands.
    fn wait_view(&self) -> WaitView;

    /// When the manager last updated the deployment's state, when known. Reads of one deployment
    /// are ordered by it: a read with an earlier time predates one with a later time.
    fn updated_at(&self) -> Option<&Timestamp>;

    /// What the ready line names after the deployment, such as the route callers use, when
    /// there is something to name.
    async fn ready_detail(&self, manager: &Manager) -> Option<String>;
}

/// One read of a followed deployment: what to show and where it stands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WaitView {
    /// Its start steps, or its state word when it has none.
    pub(crate) content: BlockContent,

    pub(crate) state: WaitState,

    /// How long it had been starting when the manager last updated its state, when known.
    pub(crate) elapsed: Option<Duration>,
}

/// Where a followed deployment stands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WaitState {
    /// Not ready yet, and nothing ends the wait: starting, queued, unavailable or unknown.
    Starting,

    Ready,

    Failed(DeploymentFailure),

    /// Asked to pause, so it won't become ready.
    Paused,

    /// Asked to tear down, so it won't become ready.
    TornDown,
}

/// Why the manager says a deployment failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DeploymentFailure {
    /// The failure message, or its code when the manager gave no message.
    pub(crate) message: String,

    /// The manager's diagnostic details, one per line.
    pub(crate) diagnostics: Vec<String>,
}

impl DeploymentFailure {
    /// The failure from the manager's code, message and diagnostics, each collapsed to one line.
    pub(crate) fn new(code: &str, message: &str, diagnostics: &[String]) -> Self {
        let message = if message.is_empty() { code } else { message };
        Self {
            message: single_line(message),
            diagnostics: diagnostics
                .iter()
                .map(|diagnostic| single_line(diagnostic))
                .filter(|diagnostic| !diagnostic.is_empty())
                .collect(),
        }
    }
}

impl fmt::Display for DeploymentFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            formatter.write_str("the manager gave no reason")?;
        } else {
            formatter.write_str(&self.message)?;
        }
        if !self.diagnostics.is_empty() {
            write!(formatter, " ({})", self.diagnostics.join("; "))?;
        }
        Ok(())
    }
}

/// How long a deployment had been starting when its state was last updated, from the manager's
/// own timestamps; `None` when either is missing or they are out of order.
pub(crate) fn elapsed(
    started: Option<&Timestamp>,
    updated: Option<&Timestamp>,
) -> Option<Duration> {
    let span = instant(updated?) - instant(started?);
    u64::try_from(span).ok().map(Duration::from_nanos)
}

/// How long to wait at most, as the operator wrote it: a whole number followed by `ms`, `s`, `m`
/// or `h`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WaitTimeout {
    duration: Duration,
    text: String,
}

impl FromStr for WaitTimeout {
    type Err = TimeoutError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || TimeoutError {
            text: text.to_owned(),
        };
        let split = text
            .find(|character: char| !character.is_ascii_digit())
            .ok_or_else(invalid)?;
        let (count, unit) = text.split_at(split);
        let count = count.parse::<u64>().map_err(|_| invalid())?;
        let unit = match unit {
            "ms" => Duration::from_millis(1),
            "s" => Duration::from_secs(1),
            "m" => Duration::from_secs(60),
            "h" => Duration::from_secs(60 * 60),
            _ => return Err(invalid()),
        };
        let duration = u32::try_from(count)
            .ok()
            .and_then(|count| unit.checked_mul(count))
            .filter(|duration| !duration.is_zero())
            .ok_or_else(invalid)?;
        Ok(Self {
            duration,
            text: text.to_owned(),
        })
    }
}

/// A time limit that is not a positive whole number with a unit.
#[derive(Debug, thiserror::Error)]
#[error("{text:?} is not a duration; pass a positive whole number with ms, s, m or h, such as 90s")]
pub(crate) struct TimeoutError {
    text: String,
}

/// A wait that ended without the deployment being ready.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WaitError {
    #[error("{subject} failed: {failure}")]
    Failed {
        subject: Subject,
        failure: DeploymentFailure,
    },

    #[error("{subject} was paused before it was ready")]
    Paused { subject: Subject },

    #[error("{subject} is being torn down")]
    TornDown { subject: Subject },

    #[error("{subject} was removed")]
    Removed { subject: Subject },

    #[error("{subject} is not ready after {timeout}; its last state is {last}")]
    TimedOut {
        subject: Subject,
        timeout: String,
        last: String,
    },

    #[error("lost the site manager while waiting for {subject}: {reason}")]
    Lost {
        subject: Subject,
        reason: LostReason,
    },
}

impl WaitError {
    /// The deployment the wait followed.
    pub(crate) fn subject(&self) -> &Subject {
        match self {
            Self::Failed { subject, .. }
            | Self::Paused { subject }
            | Self::TornDown { subject }
            | Self::Removed { subject }
            | Self::TimedOut { subject, .. }
            | Self::Lost { subject, .. } => subject,
        }
    }

    /// The process exit code: the one `timeout` uses when the time limit passed, else none of its
    /// own.
    pub(crate) fn exit_code(&self) -> Option<u8> {
        matches!(self, Self::TimedOut { .. }).then_some(124)
    }
}

/// The deployment a wait follows, named for the operator.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Subject {
    pub(crate) group: DeploymentGroup,
    pub(crate) name: String,
    pub(crate) id: String,
}

impl Subject {
    fn of<T: ManagedDeployment>(deployment: &T) -> Self {
        Self {
            group: T::GROUP,
            name: single_line(deployment.name()),
            id: deployment.id().to_owned(),
        }
    }
}

impl fmt::Display for Subject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} {} ({})",
            self.group.noun(),
            self.name,
            self.id
        )
    }
}

/// Why a wait stopped hearing from the manager.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum LostReason {
    /// The manager ended the watch without an error.
    Ended,

    /// Nothing came, not even a heartbeat, for this long.
    Silent(Duration),

    /// The manager ended the watch, or refused it, with this status.
    Status { code: Code, message: String },
}

impl fmt::Display for LostReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ended => formatter.write_str("the watch ended"),
            Self::Silent(silence) => {
                write!(formatter, "nothing came for {}", format_duration(*silence))
            }
            Self::Status { code, message } => {
                write!(formatter, "the manager returned {code:?}: {message}")
            }
        }
    }
}

/// How following ended.
#[derive(Debug)]
enum Stop {
    Ended(Outcome),
    Lost(LostReason),
    TimedOut,
    Interrupted,
}

impl Stop {
    /// How the progress block settles.
    fn block_end(&self) -> BlockEnd {
        match self {
            Self::Ended(Outcome::Ready) => BlockEnd::Done,
            Self::Ended(Outcome::Failed(_)) => BlockEnd::Failed,
            _ => BlockEnd::Stopped,
        }
    }
}

/// The final state a read showed.
#[derive(Debug, Eq, PartialEq)]
enum Outcome {
    Ready,
    Failed(DeploymentFailure),
    Paused,
    TornDown,
    Removed,
}

/// What one read says about the followed deployment.
#[derive(Debug, Eq, PartialEq)]
enum Observation {
    /// The read doesn't hold it, and no read held it yet.
    Unseen,

    /// The read holds it as it was before the newest read the wait accepted.
    Stale,

    /// Still on its way, showing this.
    Starting(BlockContent),

    Ended(Outcome),
}

/// The followed deployment across reads: whether a watch read held it yet, the last read the wait
/// accepted, and when the manager last updated it in the newest accepted read.
struct Tracker<T> {
    id: String,
    seen: bool,
    last: Option<T>,
    updated_at: Option<Timestamp>,

    /// Whether the last content shown was a status word rather than steps.
    showed_status: bool,
}

impl<T: WaitedDeployment> Tracker<T> {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            seen: false,
            last: None,
            updated_at: None,
            showed_status: false,
        }
    }

    /// Picks the followed deployment from one watch read and says where it stands.
    fn observe(&mut self, deployments: Vec<T>) -> Observation {
        let Some(deployment) = deployments
            .into_iter()
            .find(|deployment| deployment.id() == self.id)
        else {
            return if self.seen {
                Observation::Ended(Outcome::Removed)
            } else {
                Observation::Unseen
            };
        };
        if let (Some(read), Some(accepted)) = (deployment.updated_at(), &self.updated_at)
            && instant(read) < instant(accepted)
        {
            return Observation::Stale;
        }
        self.seen = true;
        self.accept(deployment)
    }

    /// Takes a read of the deployment as its latest state and says where it stands. The direct
    /// read the wait starts from goes here without counting as seen, since a watch read older than
    /// it may not hold a deployment just created.
    fn accept(&mut self, deployment: T) -> Observation {
        if let Some(read) = deployment.updated_at() {
            self.updated_at = Some(*read);
        }
        let view = deployment.wait_view();
        self.last = Some(deployment);

        match view.state {
            WaitState::Starting => {
                self.showed_status = matches!(view.content, BlockContent::Status(_));
                Observation::Starting(view.content)
            }
            WaitState::Ready => Observation::Ended(Outcome::Ready),
            WaitState::Failed(failure) => Observation::Ended(Outcome::Failed(failure)),
            WaitState::Paused => Observation::Ended(Outcome::Paused),
            WaitState::TornDown => Observation::Ended(Outcome::TornDown),
        }
    }

    /// The last state a read showed, as one line.
    fn last_state(&self) -> String {
        self.last.as_ref().map_or_else(
            || "unknown: no read held it yet".to_owned(),
            |deployment| deployment.wait_view().content.line(),
        )
    }
}

/// How a watch ended before an outcome.
#[derive(Debug)]
enum StreamEnd {
    /// Worth opening again: the manager shut down or the watch fell behind. `delivered` tells
    /// whether a read came before.
    Retry {
        status: Status,
        delivered: bool,
    },

    Lost(LostReason),
}

impl StreamEnd {
    /// Sorts the status that ended or refused a watch.
    fn from_status(status: Status, delivered: bool) -> Self {
        match status.code() {
            Code::Unavailable | Code::Aborted => Self::Retry { status, delivered },
            code => Self::Lost(LostReason::Status {
                code,
                message: status.message().to_owned(),
            }),
        }
    }
}

/// Prints the ready deployment: its document when asked for YAML, else one line with how long it
/// took to start and what the kind names after it.
async fn report_ready<T: WaitedDeployment>(
    manager: &Manager,
    terminal: &mut dyn Terminal,
    mut ready: T,
    nodes: &NodeNames,
    deadline: Option<Instant>,
    timing: WatchTiming,
    format: OutputFormat,
) -> anyhow::Result<()> {
    if format == OutputFormat::Yaml {
        ready.mask_secrets();
        return write_yaml(&DeploymentDocument::new(ready, nodes));
    }

    let elapsed = ready
        .wait_view()
        .elapsed
        .map_or_else(String::new, |elapsed| {
            format!(" ({})", format_duration(elapsed))
        });
    // The detail only decorates the line, which a stalled read or an interrupt leaves without it.
    let detail = match bounded(
        deadline,
        timing.watcher_silence,
        ready.ready_detail(manager),
    )
    .await
    {
        Bounded::Done(Some(detail)) => format!(" · {detail}"),
        _ => String::new(),
    };
    present_on(
        terminal,
        &[Message::Success(format!(
            "{} is ready{elapsed}{detail}",
            single_line(ready.name())
        ))],
    )
}

/// Follows the deployment through watches until a read ends the wait or the manager is lost.
async fn follow<T: WaitedDeployment>(
    manager: &Manager,
    tracker: &mut Tracker<T>,
    block: &mut dyn LiveBlock,
    timing: WatchTiming,
) -> Stop {
    let mut reopens = 0;
    loop {
        let (status, delivered) =
            match watch_once(manager, tracker, block, timing.watcher_silence).await {
                Ok(outcome) => return Stop::Ended(outcome),
                Err(StreamEnd::Lost(reason)) => return Stop::Lost(reason),
                Err(StreamEnd::Retry { status, delivered }) => (status, delivered),
            };
        if delivered {
            reopens = 0;
        }
        if reopens == MAX_REOPENS {
            return Stop::Lost(LostReason::Status {
                code: status.code(),
                message: status.message().to_owned(),
            });
        }
        reopens += 1;
        tracing::debug!(
            code = ?status.code(),
            message = status.message(),
            reopens,
            "reopening the deployment watch"
        );
        real_time::pause(timing.watcher_reopen_delay).await;
    }
}

/// Opens one watch and reads it until a read ends the wait or the watch ends.
async fn watch_once<T: WaitedDeployment>(
    manager: &Manager,
    tracker: &mut Tracker<T>,
    block: &mut dyn LiveBlock,
    silence: Duration,
) -> Result<Outcome, StreamEnd> {
    let request = WatchResourcesRequest {
        subscriptions: vec![ResourceSubscription {
            key: WATCH_KEY.to_owned(),
            kind: Some(T::subscription()),
        }],
    };
    let mut stream = match real_time::bound(silence, manager.watch().watch_resources(request)).await
    {
        Err(_) => return Err(StreamEnd::Lost(LostReason::Silent(silence))),
        Ok(Err(status)) => return Err(StreamEnd::from_status(status, false)),
        Ok(Ok(response)) => response.into_inner(),
    };

    let mut delivered = false;
    loop {
        let response = match real_time::bound(silence, stream.message()).await {
            Err(_) => return Err(StreamEnd::Lost(LostReason::Silent(silence))),
            Ok(Err(status)) => return Err(StreamEnd::from_status(status, delivered)),
            Ok(Ok(None)) => return Err(StreamEnd::Lost(LostReason::Ended)),
            Ok(Ok(Some(response))) => response,
        };
        let Some(watch_resources_response::Event::Resource(resource)) = response.event else {
            continue;
        };
        let Some(deployments) = resource
            .payload
            .filter(|_| resource.key == WATCH_KEY)
            .and_then(T::deployments)
        else {
            continue;
        };
        delivered = true;

        match tracker.observe(deployments) {
            Observation::Unseen | Observation::Stale => {}
            Observation::Starting(content) => {
                // Progress only; a closed stderr doesn't stop the wait.
                let _ = block.show(&content);
            }
            Observation::Ended(outcome) => return Ok(outcome),
        }
    }
}

/// How a bounded side read ended.
enum Bounded<T> {
    Done(T),

    /// The time limit or the read's own bound passed first.
    Expired,

    Interrupted,
}

/// Runs a read the wait needs besides the watch, bounded by `limit` and the wait's `deadline`,
/// and ended by an interrupt, so neither a stalled manager nor Ctrl-C is ignored there.
async fn bounded<F: Future>(
    deadline: Option<Instant>,
    limit: Duration,
    read: F,
) -> Bounded<F::Output> {
    let limit = Instant::now() + limit;
    let at = deadline.map_or(limit, |deadline| deadline.min(limit));
    tokio::select! {
        output = real_time::bound_until(at, read) => match output {
            Ok(output) => Bounded::Done(output),
            Err(_) => Bounded::Expired,
        },
        _ = tokio::signal::ctrl_c() => Bounded::Interrupted,
    }
}

/// Completes at `deadline`, or never without one.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => real_time::deadline(deadline).await,
        None => std::future::pending().await,
    }
}

/// A timestamp as nanoseconds since the Unix epoch, which orders timestamps.
fn instant(timestamp: &Timestamp) -> i128 {
    i128::from(timestamp.seconds) * 1_000_000_000 + i128::from(timestamp.nanos)
}

/// A duration as its largest units, such as `4m12s`, `2h5m` or `300ms`.
fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        0 => format!("{}ms", duration.as_millis()),
        1..60 => format!("{seconds}s"),
        60..3600 => format!("{}m{}s", seconds / 60, seconds % 60),
        _ => format!("{}h{}m", seconds / 3600, seconds % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::{
        application::v1::{
            ApplicationDeployment, ApplicationDeploymentDesiredState, ApplicationDeploymentState,
            ApplicationLifecycleState, ApplicationReadinessState,
        },
        model::v1::{
            ModelDeployment, ModelDeploymentDesiredState, ModelDeploymentFailure,
            ModelDeploymentState, ModelDeploymentStatus,
        },
    };

    use super::*;
    use crate::{failure::Failure, terminal::NextStep};

    fn model(
        id: &str,
        status: ModelDeploymentStatus,
        desired: ModelDeploymentDesiredState,
    ) -> ModelDeployment {
        ModelDeployment {
            model_deployment_id: id.to_owned(),
            desired_state: desired as i32,
            state: Some(ModelDeploymentState {
                status: status as i32,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn present(id: &str, status: ModelDeploymentStatus) -> ModelDeployment {
        model(id, status, ModelDeploymentDesiredState::Present)
    }

    fn application(
        lifecycle: ApplicationLifecycleState,
        readiness: ApplicationReadinessState,
        stale: bool,
    ) -> ApplicationDeployment {
        ApplicationDeployment {
            application_deployment_id: "app-1".to_owned(),
            desired_state: ApplicationDeploymentDesiredState::Present as i32,
            state: Some(ApplicationDeploymentState {
                lifecycle_state: lifecycle as i32,
                readiness_state: readiness as i32,
                observation_stale: stale,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// `deployment` with its state last updated `seconds` after the Unix epoch.
    fn updated(mut deployment: ModelDeployment, seconds: i64) -> ModelDeployment {
        deployment.state.as_mut().expect("state").updated_at =
            Some(Timestamp { seconds, nanos: 0 });
        deployment
    }

    fn status(label: &str) -> Observation {
        Observation::Starting(BlockContent::Status(label.to_owned()))
    }

    /// The observation of each read in turn, by a tracker following `model-1`.
    fn observe_models(reads: Vec<Vec<ModelDeployment>>) -> Vec<Observation> {
        let mut tracker = Tracker::<ModelDeployment>::new("model-1");
        reads
            .into_iter()
            .map(|read| tracker.observe(read))
            .collect()
    }

    #[test]
    fn an_already_ready_deployment_ends_at_the_first_read() {
        assert_eq!(
            observe_models(vec![vec![
                present("other", ModelDeploymentStatus::Failed),
                present("model-1", ModelDeploymentStatus::Ready),
            ]]),
            [Observation::Ended(Outcome::Ready)]
        );
    }

    #[test]
    fn a_deployment_missing_before_it_is_seen_keeps_waiting_until_ready() {
        assert_eq!(
            observe_models(vec![
                vec![],
                vec![present("model-1", ModelDeploymentStatus::Queued)],
                vec![present("model-1", ModelDeploymentStatus::Ready)],
            ]),
            [
                Observation::Unseen,
                status("Queued"),
                Observation::Ended(Outcome::Ready)
            ]
        );
    }

    #[test]
    fn a_deployment_missing_after_it_was_seen_was_removed() {
        assert_eq!(
            observe_models(vec![
                vec![present("model-1", ModelDeploymentStatus::Loading)],
                vec![present("other", ModelDeploymentStatus::Loading)],
            ]),
            [status("Loading"), Observation::Ended(Outcome::Removed)]
        );
    }

    #[test]
    fn the_direct_read_decides_before_any_watch_read() {
        let mut ready = Tracker::<ModelDeployment>::new("model-1");
        let mut paused = Tracker::<ModelDeployment>::new("model-1");
        let mut queued = Tracker::<ModelDeployment>::new("model-1");

        assert_eq!(
            ready.accept(present("model-1", ModelDeploymentStatus::Ready)),
            Observation::Ended(Outcome::Ready)
        );
        assert_eq!(
            paused.accept(model(
                "model-1",
                ModelDeploymentStatus::Paused,
                ModelDeploymentDesiredState::Paused
            )),
            Observation::Ended(Outcome::Paused)
        );
        assert_eq!(
            queued.accept(present("model-1", ModelDeploymentStatus::Queued)),
            status("Queued")
        );
    }

    #[test]
    fn watch_reads_older_than_the_newest_accepted_read_are_skipped() {
        let mut tracker = Tracker::<ModelDeployment>::new("model-1");
        let resuming = updated(present("model-1", ModelDeploymentStatus::Queued), 2_000);
        let before_resume = updated(
            model(
                "model-1",
                ModelDeploymentStatus::Paused,
                ModelDeploymentDesiredState::Paused,
            ),
            1_500,
        );
        let loading = updated(present("model-1", ModelDeploymentStatus::Loading), 2_100);
        let ready_before_loading = updated(present("model-1", ModelDeploymentStatus::Ready), 1_900);
        let unchanged = updated(present("model-1", ModelDeploymentStatus::Loading), 2_100);
        let ready = updated(present("model-1", ModelDeploymentStatus::Ready), 2_200);

        let observations = [
            tracker.accept(resuming),
            tracker.observe(vec![before_resume]),
            tracker.observe(vec![loading]),
            tracker.observe(vec![ready_before_loading]),
            tracker.observe(vec![unchanged]),
            tracker.observe(vec![ready]),
        ];

        assert_eq!(
            observations,
            [
                status("Queued"),
                Observation::Stale,
                status("Loading"),
                Observation::Stale,
                status("Loading"),
                Observation::Ended(Outcome::Ready),
            ]
        );
    }

    #[test]
    fn a_removal_counts_only_once_a_watch_read_held_the_deployment() {
        let mut tracker = Tracker::<ModelDeployment>::new("model-1");

        let observations = [
            tracker.accept(present("model-1", ModelDeploymentStatus::Queued)),
            tracker.observe(vec![]),
            tracker.observe(vec![present("model-1", ModelDeploymentStatus::Loading)]),
            tracker.observe(vec![]),
        ];

        assert_eq!(
            observations,
            [
                status("Queued"),
                Observation::Unseen,
                status("Loading"),
                Observation::Ended(Outcome::Removed),
            ]
        );
    }

    #[test]
    fn unavailable_and_unclassified_states_keep_waiting() {
        let mut no_state = present("model-1", ModelDeploymentStatus::Unspecified);
        no_state.state = None;

        assert_eq!(
            observe_models(vec![
                vec![no_state],
                vec![present("model-1", ModelDeploymentStatus::Unspecified)],
                vec![present("model-1", ModelDeploymentStatus::Unavailable)],
                vec![present("model-1", ModelDeploymentStatus::Pausing)],
                vec![present("model-1", ModelDeploymentStatus::Paused)],
                vec![present("model-1", ModelDeploymentStatus::Unloading)],
                vec![present("model-1", ModelDeploymentStatus::WarmingUp)],
                vec![present("model-1", ModelDeploymentStatus::Ready)],
            ]),
            [
                status("Unknown"),
                status("Unknown"),
                status("Unavailable"),
                status("Pausing"),
                status("Paused"),
                status("Tearing down"),
                status("Warming up"),
                Observation::Ended(Outcome::Ready),
            ]
        );
    }

    #[test]
    fn a_failed_model_ends_with_the_managers_message_and_diagnostics() {
        let mut failed = present("model-1", ModelDeploymentStatus::Failed);
        failed.state.as_mut().expect("state").failure = Some(ModelDeploymentFailure {
            code: "engine_exited".to_owned(),
            message: "the engine exited\nduring load".to_owned(),
            diagnostics: vec!["exit code 137".to_owned(), String::new()],
        });
        let mut silent = present("model-1", ModelDeploymentStatus::Failed);
        silent.state.as_mut().expect("state").failure = Some(ModelDeploymentFailure {
            code: "engine_exited".to_owned(),
            ..Default::default()
        });

        assert_eq!(
            observe_models(vec![vec![failed]]),
            [Observation::Ended(Outcome::Failed(DeploymentFailure {
                message: "the engine exited during load".to_owned(),
                diagnostics: vec!["exit code 137".to_owned()],
            }))]
        );
        assert_eq!(
            observe_models(vec![vec![silent]]),
            [Observation::Ended(Outcome::Failed(DeploymentFailure {
                message: "engine_exited".to_owned(),
                diagnostics: Vec::new(),
            }))]
        );
    }

    #[test]
    fn a_requested_pause_or_teardown_ends_the_wait_whatever_the_status() {
        for status in [
            ModelDeploymentStatus::Loading,
            ModelDeploymentStatus::Ready,
            ModelDeploymentStatus::Failed,
        ] {
            assert_eq!(
                observe_models(vec![vec![model(
                    "model-1",
                    status,
                    ModelDeploymentDesiredState::Paused
                )]]),
                [Observation::Ended(Outcome::Paused)],
                "{status:?}"
            );
            assert_eq!(
                observe_models(vec![vec![model(
                    "model-1",
                    status,
                    ModelDeploymentDesiredState::Teardown
                )]]),
                [Observation::Ended(Outcome::TornDown)],
                "{status:?}"
            );
        }
    }

    #[test]
    fn an_application_is_ready_only_once_it_serves_and_the_manager_confirms_it() {
        use ApplicationLifecycleState::{Failed, Queued, Ready, Running, Unavailable};
        use ApplicationReadinessState::{NotReady, Unspecified};

        let mut tracker = Tracker::<ApplicationDeployment>::new("app-1");
        let observations = [
            application(Queued, Unspecified, false),
            application(Running, Unspecified, false),
            application(Ready, NotReady, false),
            application(Ready, ApplicationReadinessState::Ready, true),
            application(Unavailable, Unspecified, false),
            application(Ready, ApplicationReadinessState::Ready, false),
        ]
        .into_iter()
        .map(|deployment| tracker.observe(vec![deployment]))
        .collect::<Vec<_>>();
        let mut failed = Tracker::<ApplicationDeployment>::new("app-1");

        assert_eq!(
            observations,
            [
                status("Queued"),
                status("Running"),
                status("Not ready"),
                status("Ready (stale)"),
                status("Unavailable"),
                Observation::Ended(Outcome::Ready),
            ]
        );
        assert_eq!(
            failed.observe(vec![application(Failed, Unspecified, false)]),
            Observation::Ended(Outcome::Failed(DeploymentFailure {
                message: String::new(),
                diagnostics: Vec::new(),
            }))
        );
    }

    #[test]
    fn the_tracker_knows_whether_a_status_word_or_steps_were_shown_last() {
        let mut tracker = Tracker::<ModelDeployment>::new("model-1");
        tracker.observe(vec![present("model-1", ModelDeploymentStatus::Unavailable)]);
        assert!(tracker.showed_status);

        let mut steps = present("model-1", ModelDeploymentStatus::Loading);
        steps.state.as_mut().expect("state").steps =
            Some(dotcore_proto::dotcore::model::v1::ModelDeploymentSteps {
                steps: vec![
                    dotcore_proto::dotcore::model::v1::ModelDeploymentStep::LoadingModel as i32,
                ],
                current: 0,
            });
        tracker.observe(vec![steps]);
        assert!(!tracker.showed_status);
    }

    #[test]
    fn the_last_state_is_the_last_read_holding_the_deployment() {
        let mut tracker = Tracker::<ModelDeployment>::new("model-1");
        assert_eq!(tracker.last_state(), "unknown: no read held it yet");

        tracker.observe(vec![present("model-1", ModelDeploymentStatus::Queued)]);
        tracker.observe(vec![]);

        assert_eq!(tracker.last_state(), "Queued");
    }

    #[test]
    fn only_a_shutdown_or_a_watcher_falling_behind_is_worth_reopening() {
        for code in [Code::Unavailable, Code::Aborted] {
            assert!(
                matches!(
                    StreamEnd::from_status(Status::new(code, "closing"), true),
                    StreamEnd::Retry {
                        delivered: true,
                        ..
                    }
                ),
                "{code:?}"
            );
        }
        for code in [
            Code::InvalidArgument,
            Code::ResourceExhausted,
            Code::Unimplemented,
            Code::Internal,
        ] {
            assert!(
                matches!(
                    StreamEnd::from_status(Status::new(code, "no"), false),
                    StreamEnd::Lost(LostReason::Status { code: lost, message })
                        if lost == code && message == "no"
                ),
                "{code:?}"
            );
        }
    }

    #[test]
    fn timeouts_take_a_whole_number_with_a_unit() {
        for (text, duration) in [
            ("200ms", Duration::from_millis(200)),
            ("90s", Duration::from_secs(90)),
            ("30m", Duration::from_secs(30 * 60)),
            ("2h", Duration::from_secs(2 * 60 * 60)),
        ] {
            assert_eq!(
                text.parse::<WaitTimeout>().expect(text),
                WaitTimeout {
                    duration,
                    text: text.to_owned()
                }
            );
        }
        for text in [
            "",
            "30",
            "m",
            "0s",
            "1.5h",
            "-1s",
            "10d",
            "5 m",
            "99999999999h",
        ] {
            assert_eq!(
                text.parse::<WaitTimeout>().expect_err(text).to_string(),
                format!(
                    "{text:?} is not a duration; pass a positive whole number with ms, s, m or h, \
                     such as 90s"
                )
            );
        }
    }

    #[test]
    fn durations_show_their_largest_units() {
        assert_eq!(
            [
                Duration::from_millis(300),
                Duration::from_secs(12),
                Duration::from_secs(4 * 60 + 12),
                Duration::from_secs(2 * 3600 + 5 * 60 + 9),
            ]
            .map(format_duration),
            ["300ms", "12s", "4m12s", "2h5m"]
        );
    }

    #[test]
    fn elapsed_time_runs_from_the_start_to_the_last_update() {
        let at = |seconds, nanos| Timestamp { seconds, nanos };

        assert_eq!(
            elapsed(Some(&at(100, 500_000_000)), Some(&at(352, 500_000_000))),
            Some(Duration::from_secs(252))
        );
        assert_eq!(elapsed(None, Some(&at(352, 0))), None);
        assert_eq!(elapsed(Some(&at(352, 0)), None), None);
        assert_eq!(elapsed(Some(&at(352, 0)), Some(&at(100, 0))), None);
    }

    #[test]
    fn failures_read_as_one_line_naming_the_deployment() {
        let subject = Subject {
            group: DeploymentGroup::Model,
            name: "Qwen".to_owned(),
            id: "qwen-1".to_owned(),
        };

        assert_eq!(
            WaitError::Failed {
                subject: subject.clone(),
                failure: DeploymentFailure {
                    message: "the engine exited".to_owned(),
                    diagnostics: vec!["exit code 137".to_owned(), "out of memory".to_owned()],
                },
            }
            .to_string(),
            "model deployment Qwen (qwen-1) failed: the engine exited (exit code 137; out of memory)"
        );
        assert_eq!(
            WaitError::Lost {
                subject: subject.clone(),
                reason: LostReason::Silent(Duration::from_secs(45)),
            }
            .to_string(),
            "lost the site manager while waiting for model deployment Qwen (qwen-1): nothing came \
             for 45s"
        );
        assert_eq!(
            WaitError::TimedOut {
                subject,
                timeout: "30m".to_owned(),
                last: "Queued".to_owned(),
            }
            .exit_code(),
            Some(124)
        );
    }

    #[test]
    fn failures_on_a_terminal_name_the_next_command_and_a_timeout_exits_124() {
        let subject = Subject {
            group: DeploymentGroup::Application,
            name: "Chat".to_owned(),
            id: "chat-1".to_owned(),
        };
        let failed = anyhow::Error::new(WaitError::Failed {
            subject: subject.clone(),
            failure: DeploymentFailure {
                message: "the image pull failed".to_owned(),
                diagnostics: vec!["manifest unknown".to_owned()],
            },
        });
        let timed_out = anyhow::Error::new(WaitError::TimedOut {
            subject,
            timeout: "2h".to_owned(),
            last: "Preparing image".to_owned(),
        });

        let failure = Failure::from_error(&failed);
        assert_eq!(
            failure.messages(false),
            [
                Message::Error("Chat failed".to_owned()),
                Message::Info("  the image pull failed".to_owned()),
                Message::Info("  manifest unknown".to_owned()),
                Message::Next(vec![
                    NextStep::new("See its logs:").with_command("dotc application logs chat-1")
                ]),
            ]
        );
        assert_eq!(failure.exit_code(), 1);
        let failure = Failure::from_error(&timed_out);
        assert_eq!(
            failure.messages(false),
            [
                Message::Error("Chat is not ready after 2h".to_owned()),
                Message::Info("  Last state: Preparing image".to_owned()),
                Message::Next(vec![
                    NextStep::new("Keep waiting:").with_command("dotc application wait chat-1")
                ]),
            ]
        );
        assert_eq!(failure.exit_code(), 124);
    }
}
