//! Measures the public inference requests the site manager routes, per inference route and
//! request kind: how many end in each outcome, how many are in progress, total duration, and
//! fallbacks to a later group. Time to first token is per route only, since only streamed chat
//! has a first token. A request held while a sleeping route member wakes has its hold measured
//! apart, and its duration and time to first token start once the hold ends. Each dispatch to a
//! model deployment is measured as an attempt, with its token usage and its decode and prefill
//! speeds. A decision's input tokens count as prompt tokens.
//!
//! Each request whose route resolved is also followed in the recent request history: one row for
//! the request on its route and one per attempt on its deployment, updated at lifecycle steps
//! with the same measurements as the metrics.
//!
//! A chat attempt on a node-hosted deployment is also counted running on its deployment and, when
//! telemetry records are kept, reported to the request batches of the engine start that served
//! it: its size, its timing on the router's clock, the most attempts running at once beside it
//! and how it ended, never its content, caller or route. An attempt whose engine start was unknown
//! when it was dispatched, or changed before it ended, is left out of every batch and only counted.
//!
//! Measuring never waits or changes a response: samples and row updates go to non-blocking
//! recorders, and samples are observed at completion on the manager wall clock. These records
//! are lossy operational telemetry, never usage accounting.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use dotcore_domain::{
    background_loop::log_unexpected_loop_end,
    clock::{Clock, next_boundary},
};
use dotcore_observability::{
    METRIC_BUCKET_WIDTH, MetricDescriptor, MetricDimension, MetricKind, MetricProvenance,
    MetricRecord, MetricRecorder, MetricUnit, RecentRequest, RecentRequestKey,
    RecentRequestRecorder, RecentRequestState, TrackedRow,
    labels::{self, LabelSet},
};
use dotcore_proto::dotcore::catalog::v1::InferenceRequestKind;
use dotcore_proto::dotcore::{
    inference::v1::{
        ChatStreamEvent, DecisionUsage, TokenUsage, chat_stream_event::Event, chat_text_delta,
    },
    telemetry::record::v1::{
        DraftCounts, LaunchKey, RequestOutcome as RecordedOutcome, RequestSample,
    },
};
use tokio::{task::JoinHandle, time::Instant};

use super::{
    concurrency::{DeploymentConcurrency, RunningAttempt},
    selection::SelectedInferenceTarget,
};
use crate::{
    route_manager::RouteManager,
    serving_state::{NodeTransport, ServedLaunch, ServingTargetsSource},
    telemetry::{RequestLaunch, RequestRecords},
};

/// Requests that ended, by route and outcome; rejections before a route is known carry no route.
pub(crate) const REQUESTS: &str = "router.requests";

/// Admitted requests in progress per route, sampled every second.
pub(crate) const REQUEST_IN_FLIGHT: &str = "router.request.in_flight";

/// Time from the start of route handling, once the request is read and any hold ended, to the
/// first text, reasoning or tool-call delta of its stream, including any failed attempt before a
/// fallback.
pub(crate) const REQUEST_TTFT: &str = "router.request.ttft";

/// Time from the start of route handling, once the request is read and any hold ended, until its
/// response ends, by route and outcome.
pub(crate) const REQUEST_DURATION: &str = "router.request.duration";

/// Time a request was held while a sleeping route member woke, by route and how the hold ended.
pub(crate) const REQUEST_WAIT: &str = "router.request.wait";

/// Fallbacks to a later group of the route after a target refused before dispatch.
pub(crate) const REQUEST_FALLBACKS: &str = "router.request.fallbacks";

/// Attempts that ended, by deployment and outcome; an unsuccessful one names its failure stage.
pub(crate) const ATTEMPTS: &str = "router.attempts";

/// Time from an attempt's dispatch to its first text, reasoning or tool-call delta, excluding
/// earlier attempts of the request.
pub(crate) const ATTEMPT_TTFT: &str = "router.attempt.ttft";

/// Time from an attempt's dispatch until it answers, or until its stream ends.
pub(crate) const ATTEMPT_DURATION: &str = "router.attempt.duration";

/// Generation speed of a streamed attempt: its decode tokens divided by its decode time.
pub(crate) const ATTEMPT_DECODE_RATE: &str = "router.attempt.decode_rate";

/// Tokens a streamed attempt generated during its decode time: its completion tokens after the
/// first. Recorded with the decode rate only.
pub(crate) const ATTEMPT_DECODE_TOKENS: &str = "router.attempt.decode_tokens";

/// Seconds a streamed attempt spent generating: from the first event of its stream, which arrives
/// with the first token, until the stream reports the response finished. It covers generated
/// tokens the stream never shows as content. Recorded with the decode rate only.
pub(crate) const ATTEMPT_DECODE_TIME: &str = "router.attempt.decode_time";

/// Effective prompt processing speed of a streamed attempt: prompt tokens not served from the
/// prompt cache, divided by the attempt's time to first token, engine queueing included.
pub(crate) const ATTEMPT_PREFILL_RATE: &str = "router.attempt.prefill_rate";

/// Prompt tokens of attempts, as their usage reports.
pub(crate) const TOKENS_PROMPT: &str = "router.tokens.prompt";

/// Generated completion tokens of attempts, as their usage reports.
pub(crate) const TOKENS_COMPLETION: &str = "router.tokens.completion";

/// Prompt tokens served from the engine's prompt cache, for attempts whose engine reports them.
pub(crate) const TOKENS_CACHED_PROMPT: &str = "router.tokens.cached_prompt";

/// Successful attempts whose response reported no token usage.
pub(crate) const USAGE_MISSING: &str = "router.usage.missing";

/// Request metering shared by every clone of one router; its in-flight sampler stops when the
/// last clone is dropped.
#[derive(Clone)]
pub(crate) struct RouterMetrics {
    shared: Arc<Shared>,
    _sampler: Arc<SamplerTask>,
}

impl RouterMetrics {
    /// Starts metering requests and following their lifecycles. Samples in-flight requests on
    /// every declared route, including idle ones. Reports node-hosted chat attempts to request
    /// batches when configured. Must run inside a Tokio runtime.
    pub(crate) fn start(
        recorder: Arc<dyn MetricRecorder>,
        requests: Arc<dyn RecentRequestRecorder>,
        clock: Arc<dyn Clock>,
        routes: Option<RouteManager>,
        request_telemetry: Option<RequestTelemetry>,
    ) -> Self {
        let shared = Arc::new(Shared {
            recorder,
            requests,
            clock,
            next_request: AtomicU64::new(1),
            in_flight: Mutex::default(),
            concurrency: DeploymentConcurrency::default(),
            request_telemetry,
        });
        let sampler = tokio::spawn(log_unexpected_loop_end(
            "router_in_flight_sampler",
            sample_in_flight(Arc::clone(&shared), routes),
        ));
        Self {
            shared,
            _sampler: Arc::new(SamplerTask(sampler)),
        }
    }

    /// The request batches attempts are reported to, if any.
    pub(crate) fn request_records(&self) -> Option<RequestRecords> {
        self.shared
            .request_telemetry
            .as_ref()
            .map(|telemetry| telemetry.records.clone())
    }

    /// A meter for one request of `kind`, answered as a stream when `streaming`, whose route
    /// handling starts now.
    pub(crate) fn meter(&self, kind: InferenceRequestKind, streaming: bool) -> RequestMeter {
        RequestMeter {
            started: self.shared.clock.now(),
            shared: Some(Arc::clone(&self.shared)),
            kind,
            streaming,
            route: None,
            rows: None,
            held: None,
            admitted: false,
            first_content: None,
            fallbacks: 0,
            attempt: None,
            finished: false,
        }
    }
}

/// Where attempts on node-hosted deployments are reported: the request batches, and the engine
/// starts the hosting nodes report beside the serving targets.
#[derive(Clone)]
pub(crate) struct RequestTelemetry {
    pub(crate) records: RequestRecords,
    pub(crate) launches: ServingTargetsSource,
}

/// Measures one request from the start of its route handling, and each of its attempts, and
/// follows them in the recent request history; dropping it unfinished records the request and
/// its open attempt as cancelled, so every path that abandons a request releases its in-flight
/// count and ends its rows.
pub(crate) struct RequestMeter {
    shared: Option<Arc<Shared>>,
    started: Instant,
    kind: InferenceRequestKind,
    streaming: bool,
    route: Option<String>,

    /// The request's rows in the recent request history, from the moment its route resolved.
    rows: Option<RequestRows>,

    /// When the request's hold for a waking route member started, while it lasts.
    held: Option<Instant>,
    admitted: bool,
    first_content: Option<Instant>,
    fallbacks: u64,
    attempt: Option<AttemptMeter>,
    finished: bool,
}

impl RequestMeter {
    /// A meter that records nothing, for tests whose requests are not measured.
    #[cfg(test)]
    pub(crate) fn unmetered(kind: InferenceRequestKind) -> Self {
        Self {
            shared: None,
            started: Instant::now(),
            kind,
            streaming: false,
            route: None,
            rows: None,
            held: None,
            admitted: false,
            first_content: None,
            fallbacks: 0,
            attempt: None,
            finished: false,
        }
    }

    /// Associates the request with its resolved route. Publishes its waiting row before admission.
    pub(crate) fn resolved(&mut self, route_id: &str) {
        self.route = Some(route_id.to_owned());
        if let Some(shared) = &self.shared {
            let request_id = shared.next_request.fetch_add(1, Ordering::Relaxed);
            self.rows = Some(RequestRows {
                request: TrackedRow::new(RecentRequest::new(
                    RecentRequestKey {
                        request_id: format!("{request_id:016x}"),
                        attempt: 0,
                    },
                    RecentRequestState::Waiting,
                    self.streaming,
                    shared.clock.wall_now(),
                    route_id.to_owned(),
                )),
                attempt: None,
            });
            self.publish(false);
        }
    }

    /// Starts measuring the request's hold while a sleeping member of its resolved route wakes.
    pub(crate) fn hold_started(&mut self) {
        if let Some(shared) = &self.shared {
            self.held = Some(shared.clock.now());
        }
    }

    /// Records the request's hold, which ended with `outcome`; the request's duration and time
    /// to first token start now.
    pub(crate) fn hold_ended(&mut self, outcome: HoldOutcome) {
        let (Some(shared), Some(held)) = (&self.shared, self.held.take()) else {
            return;
        };
        let now = shared.clock.now();
        self.started = now;
        let waited = now.saturating_duration_since(held);
        if let Some(rows) = &mut self.rows {
            rows.request.row.waited = Some(waited);
        }
        let labels = self
            .route
            .as_ref()
            .map(|route| LabelSet::new().with(labels::ROUTE, route.clone()))
            .unwrap_or_default()
            .with(REQUEST_KIND, kind_label(self.kind))
            .with(OUTCOME, outcome.as_str());
        shared.recorder.record(vec![MetricRecord::distribution(
            REQUEST_WAIT,
            labels,
            shared.clock.wall_now(),
            waited.as_secs_f64(),
        )]);
    }

    /// Counts the request in progress on its resolved route until it finishes.
    pub(crate) fn admitted(&mut self) {
        let (Some(shared), Some(route)) = (&self.shared, &self.route) else {
            return;
        };
        if !self.admitted {
            self.admitted = true;
            *shared
                .in_flight()
                .entry((route.clone(), self.kind))
                .or_default() += 1;
        }
    }

    /// Counts one fallback to a later group of the route.
    pub(crate) fn fallback(&mut self) {
        self.fallbacks += 1;
    }

    /// Starts measuring an attempt dispatched now to `target`, on the resolved route, of a
    /// request carrying `images` images.
    pub(crate) fn start_attempt(&mut self, target: &SelectedInferenceTarget, images: u32) {
        let (Some(shared), Some(route)) = (&self.shared, &self.route) else {
            return;
        };
        let labels = LabelSet::new()
            .with(labels::ROUTE, route.clone())
            .with(REQUEST_KIND, kind_label(self.kind))
            .with(labels::DEPLOYMENT, target.deployment_id());
        let labels = match target {
            SelectedInferenceTarget::Peer(target) => labels
                .with(labels::MODEL, target.model_id.0.clone())
                .with(labels::NODE, target.site_node_id.clone())
                .with(TARGET_KIND, "local"),
            SelectedInferenceTarget::Upstream(_) => labels.with(TARGET_KIND, "upstream"),
        };
        self.attempt = Some(AttemptMeter {
            labels,
            usage_labels: LabelSet::new()
                .with(labels::ROUTE, route.clone())
                .with(REQUEST_KIND, kind_label(self.kind))
                .with(labels::DEPLOYMENT, target.deployment_id()),
            started: shared.clock.now(),
            first_event: None,
            first_content: None,
            first_output: None,
            finished: None,
            usage: None,
            memory_refused: false,
            request: AttemptRequest::start(shared, self.kind, target, images),
        });
        if let Some(rows) = &mut self.rows {
            let request = &mut rows.request.row;
            request.attempt_count += 1;
            request.state = RecentRequestState::Processing;
            request.model_deployment_id = Some(target.deployment_id().to_owned());
            let attempt = RecentRequest {
                model_deployment_id: request.model_deployment_id.clone(),
                ..RecentRequest::new(
                    RecentRequestKey {
                        request_id: request.key.request_id.clone(),
                        attempt: request.attempt_count,
                    },
                    RecentRequestState::Processing,
                    self.streaming,
                    shared.clock.wall_now(),
                    route.clone(),
                )
            };
            // The request's measurements are its current attempt's, none yet.
            carry_attempt_measurements(request, &attempt);
            rows.attempt = Some(TrackedRow::new(attempt));
        }
        self.publish(true);
    }

    /// Notes the generation times and token usage among the stream events handed to the client
    /// writer, before any filtering.
    pub(crate) fn observe(&mut self, event: &ChatStreamEvent) {
        let Some(shared) = &self.shared else {
            return;
        };
        if let Some(Event::Usage(usage)) = &event.event {
            self.observe_usage(usage);
            return;
        }
        let now = shared.clock.now();
        let content = is_content(event);
        if content {
            self.first_content.get_or_insert(now);
        }
        let mut first_content = false;
        if let Some(attempt) = &mut self.attempt {
            attempt.first_event.get_or_insert(now);
            if content && attempt.first_content.is_none() {
                attempt.first_content = Some(now);
                first_content = true;
            }
            let finished = matches!(event.event, Some(Event::Finished(_)));
            if content || finished {
                attempt.first_output.get_or_insert(now);
            }
            if finished {
                attempt.finished = Some(now);
            }
        }
        if first_content {
            self.generating();
        }
    }

    /// Notes the token usage the current attempt reported.
    pub(crate) fn observe_usage(&mut self, usage: &TokenUsage) {
        if let Some(attempt) = &mut self.attempt {
            attempt.usage = Some(*usage);
        }
    }

    /// Notes the usage of the current decision attempt, whose input tokens are its prompt and
    /// which generates no completion tokens.
    pub(crate) fn observe_decision_usage(&mut self, usage: &DecisionUsage) {
        self.observe_usage(&TokenUsage {
            prompt_tokens: usage.input_tokens,
            completion_tokens: 0,
            total_tokens: usage.input_tokens,
            cached_prompt_tokens: None,
            reasoning_tokens: None,
            draft_tokens: None,
            accepted_draft_tokens: None,
        });
    }

    /// Notes that the engine refused or failed the current attempt for lack of memory, so its
    /// request telemetry records a failure as a memory refusal rather than an engine error.
    pub(crate) fn memory_refused(&mut self) {
        if let Some(attempt) = &mut self.attempt {
            attempt.memory_refused = true;
        }
    }

    /// Records the current attempt's end with `outcome` and, when unsuccessful, the failure
    /// `stage`.
    pub(crate) fn end_attempt(&mut self, outcome: RequestOutcome, stage: Option<&'static str>) {
        let (Some(shared), Some(mut attempt)) = (&self.shared, self.attempt.take()) else {
            return;
        };
        let observed_at = shared.clock.wall_now();
        let measured = attempt.measure(shared.clock.now());
        if let (Some(telemetry), Some(request)) =
            (&shared.request_telemetry, attempt.request.take())
        {
            request.end(telemetry, &attempt, outcome);
        }
        if let Some(rows) = &mut self.rows
            && let Some(mut row) = rows.attempt.take()
        {
            row.row.state = outcome.finished_state();
            row.row.finished_at = Some(observed_at);
            measured.write_to(&mut row.row);
            carry_attempt_measurements(&mut rows.request.row, &row.row);
            // The attempt's row closes once its last update is handed over.
            shared
                .requests
                .publish(vec![row.update(), rows.request.update()]);
        }
        shared
            .recorder
            .record(attempt.records(&measured, observed_at, outcome, stage));
    }

    /// Records the request's end with `outcome`.
    pub(crate) fn finish(mut self, outcome: RequestOutcome) {
        self.record_end(outcome);
    }

    /// Records the request's end; an attempt still open ends with the request's outcome.
    fn record_end(&mut self, outcome: RequestOutcome) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.hold_ended(HoldOutcome::Cancelled);
        self.end_attempt(outcome, None);
        let Some(shared) = &self.shared else {
            return;
        };
        let ended = shared.clock.now();
        let observed_at = shared.clock.wall_now();
        let elapsed = ended.saturating_duration_since(self.started);
        let first_token_latency = self
            .first_content
            .map(|first_content| first_content.saturating_duration_since(self.started));
        // The request's row closes once its last update is handed over.
        if let Some(mut rows) = self.rows.take() {
            let row = &mut rows.request.row;
            row.state = outcome.finished_state();
            row.finished_at = Some(observed_at);
            row.elapsed = Some(elapsed);
            row.first_token_latency = first_token_latency;
            shared.requests.publish(vec![rows.request.update()]);
        }
        let route = self
            .route
            .as_ref()
            .map(|route| LabelSet::new().with(labels::ROUTE, route.clone()));
        let kind = kind_label(self.kind);

        let mut records = vec![MetricRecord::counter(
            REQUESTS,
            route
                .clone()
                .unwrap_or_default()
                .with(REQUEST_KIND, kind)
                .with(OUTCOME, outcome.as_str()),
            observed_at,
            1.0,
        )];
        if let (true, Some(route)) = (self.admitted, route) {
            records.push(MetricRecord::distribution(
                REQUEST_DURATION,
                route
                    .clone()
                    .with(REQUEST_KIND, kind)
                    .with(OUTCOME, outcome.as_str()),
                observed_at,
                elapsed.as_secs_f64(),
            ));
            if let Some(first_token_latency) = first_token_latency {
                records.push(MetricRecord::distribution(
                    REQUEST_TTFT,
                    route.clone(),
                    observed_at,
                    first_token_latency.as_secs_f64(),
                ));
            }
            if self.fallbacks > 0 {
                records.push(MetricRecord::counter(
                    REQUEST_FALLBACKS,
                    route.with(REQUEST_KIND, kind),
                    observed_at,
                    self.fallbacks as f64,
                ));
            }
            shared.release(self.route.as_deref().unwrap_or_default(), self.kind);
        }
        shared.recorder.record(records);
    }

    /// Moves the request and its attempt to generating at the attempt's first content, with
    /// their times to first token.
    fn generating(&mut self) {
        let (Some(rows), Some(attempt)) = (&mut self.rows, &self.attempt) else {
            return;
        };
        let request = &mut rows.request.row;
        request.state = RecentRequestState::Generating;
        request.first_token_latency = self
            .first_content
            .map(|first_content| first_content.saturating_duration_since(self.started));
        if let Some(row) = &mut rows.attempt {
            row.row.state = RecentRequestState::Generating;
            row.row.first_token_latency = attempt
                .first_content
                .map(|first_content| first_content.saturating_duration_since(attempt.started));
        }
        self.publish(true);
    }

    /// Hands the history the request's row as it stands, and its open attempt's when `attempt`.
    fn publish(&mut self, attempt: bool) {
        let (Some(shared), Some(rows)) = (&self.shared, &mut self.rows) else {
            return;
        };
        let mut updates = Vec::with_capacity(2);
        if attempt && let Some(row) = &mut rows.attempt {
            updates.push(row.update());
        }
        updates.push(rows.request.update());
        shared.requests.publish(updates);
    }
}

impl Drop for RequestMeter {
    fn drop(&mut self) {
        self.record_end(RequestOutcome::Cancelled);
    }
}

/// How a request or an attempt ended, the `outcome` label of request and attempt metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestOutcome {
    /// A successful response or a complete stream.
    Success,

    /// An error response, a failed stream, or exhausted fallbacks.
    Failed,

    /// The client disconnected, the request timed out, or its route was revoked.
    Cancelled,

    /// Refused at admission: an invalid request, an unknown route, or no eligible target.
    Rejected,

    /// Held while a sleeping route member woke until the wait limit passed.
    TimedOutWaiting,
}

impl RequestOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Rejected => "rejected",
            Self::TimedOutWaiting => "timed_out_waiting",
        }
    }

    /// The finished state of a request or attempt row that ended with this outcome.
    fn finished_state(self) -> RecentRequestState {
        match self {
            Self::Success => RecentRequestState::Succeeded,
            Self::Failed => RecentRequestState::Failed,
            Self::Cancelled => RecentRequestState::Cancelled,
            Self::Rejected => RecentRequestState::Rejected,
            Self::TimedOutWaiting => RecentRequestState::TimedOutWaiting,
        }
    }
}

/// How a request's hold for a waking route member ended, the `outcome` label of its hold time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HoldOutcome {
    /// A member became ready and the request was admitted.
    Admitted,

    /// The wake ended without a ready member, or the request was refused once one was ready.
    Unavailable,

    /// The wait limit passed without a ready member.
    TimedOut,

    /// The hold for a sleeping member ended without it, and a ready member of a later group of
    /// the route was admitted instead.
    Fallback,

    /// The client went away or the request ran out of time while held.
    Cancelled,
}

impl HoldOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Unavailable => "unavailable",
            Self::TimedOut => "timed_out",
            Self::Fallback => "fallback",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Measures one dispatch to a model deployment, from the time it was dispatched.
struct AttemptMeter {
    /// Route, deployment, and target labels shared by the attempt's metrics.
    labels: LabelSet,

    /// Route and deployment labels of a missing-usage count.
    usage_labels: LabelSet,
    started: Instant,

    /// When the first event of the attempt's stream arrived, of any kind.
    first_event: Option<Instant>,
    first_content: Option<Instant>,

    /// When the stream first carried generated output: content, or a choice finishing without
    /// any. Engines that open their stream before prefill ends send other events earlier.
    first_output: Option<Instant>,

    /// When the stream last reported a choice finished.
    finished: Option<Instant>,
    usage: Option<TokenUsage>,

    /// Whether the engine refused or failed the attempt for lack of memory.
    memory_refused: bool,

    /// The attempt as a request of a node-hosted deployment's engine start, while telemetry
    /// records are kept.
    request: Option<AttemptRequest>,
}

impl AttemptMeter {
    /// What the attempt measured by `ended`: its duration, its time to first token when it
    /// streamed content, and its usage and speeds when it reported usage.
    fn measure(&self, ended: Instant) -> AttemptMeasurements {
        let first_token_latency = self
            .first_content
            .map(|first| first.saturating_duration_since(self.started));
        let speed = |count: u64, elapsed: Duration| {
            (count > 0 && !elapsed.is_zero()).then_some(count as f64 / elapsed.as_secs_f64())
        };
        // The first token arrives at the end of prefill, so decoding covers the tokens after it.
        // It is timed over the whole stream rather than between content deltas: an engine also
        // generates tokens it never streams as content, such as a tool call's framing.
        let decode = match (self.usage, self.first_event, self.finished) {
            (Some(usage), Some(first), Some(finished)) => {
                let tokens = usage.completion_tokens.saturating_sub(1);
                let time = finished.saturating_duration_since(first);
                speed(tokens, time).map(|rate| Decode { tokens, time, rate })
            }
            _ => None,
        };
        let prefill_rate = self
            .usage
            .zip(first_token_latency)
            .and_then(|(usage, ttft)| {
                speed(
                    usage
                        .prompt_tokens
                        .saturating_sub(usage.cached_prompt_tokens.unwrap_or(0)),
                    ttft,
                )
            });
        AttemptMeasurements {
            duration: ended.saturating_duration_since(self.started),
            first_token_latency,
            usage: self.usage,
            decode,
            prefill_rate,
        }
    }

    /// The records of the attempt that ended with `outcome` and `measured`: its count and
    /// duration, its time to first token, and its tokens and speeds when it reported usage. A
    /// successful attempt without usage counts as missing usage instead.
    fn records(
        self,
        measured: &AttemptMeasurements,
        observed_at: SystemTime,
        outcome: RequestOutcome,
        stage: Option<&'static str>,
    ) -> Vec<MetricRecord> {
        let counted = self.labels.clone().with(OUTCOME, outcome.as_str());
        let mut records = vec![
            MetricRecord::counter(
                ATTEMPTS,
                match stage {
                    Some(stage) => counted.clone().with(STAGE, stage),
                    None => counted.clone(),
                },
                observed_at,
                1.0,
            ),
            MetricRecord::distribution(
                ATTEMPT_DURATION,
                counted,
                observed_at,
                measured.duration.as_secs_f64(),
            ),
        ];
        if let Some(ttft) = measured.first_token_latency {
            records.push(MetricRecord::distribution(
                ATTEMPT_TTFT,
                self.labels.clone(),
                observed_at,
                ttft.as_secs_f64(),
            ));
        }

        let Some(usage) = measured.usage else {
            if outcome == RequestOutcome::Success {
                records.push(MetricRecord::counter(
                    USAGE_MISSING,
                    self.usage_labels,
                    observed_at,
                    1.0,
                ));
            }
            return records;
        };
        let tokens = |metric, count: u64| {
            MetricRecord::counter(metric, self.labels.clone(), observed_at, count as f64)
        };
        let speed = |metric, rate: f64| {
            MetricRecord::distribution(metric, self.labels.clone(), observed_at, rate)
        };
        records.push(tokens(TOKENS_PROMPT, usage.prompt_tokens));
        records.push(tokens(TOKENS_COMPLETION, usage.completion_tokens));
        if let Some(cached) = usage.cached_prompt_tokens {
            records.push(tokens(TOKENS_CACHED_PROMPT, cached));
        }
        if let Some(decode) = &measured.decode {
            records.push(speed(ATTEMPT_DECODE_RATE, decode.rate));
            records.push(tokens(ATTEMPT_DECODE_TOKENS, decode.tokens));
            records.push(MetricRecord::counter(
                ATTEMPT_DECODE_TIME,
                self.labels.clone(),
                observed_at,
                decode.time.as_secs_f64(),
            ));
        }
        if let Some(rate) = measured.prefill_rate {
            records.push(speed(ATTEMPT_PREFILL_RATE, rate));
        }
        records
    }
}

/// What one attempt measured, by the rules its metrics and its recent request row share.
struct AttemptMeasurements {
    /// Time from dispatch until the attempt answered, or until its stream ended.
    duration: Duration,

    /// Time from dispatch to the first generated content.
    first_token_latency: Option<Duration>,
    usage: Option<TokenUsage>,

    /// Generation timing of a streamed attempt that generated more than its first token.
    decode: Option<Decode>,

    /// Effective prompt processing speed, in tokens per second.
    prefill_rate: Option<f64>,
}

impl AttemptMeasurements {
    /// Writes the measurements onto the attempt's row.
    fn write_to(&self, row: &mut RecentRequest) {
        row.elapsed = Some(self.duration);
        row.first_token_latency = self.first_token_latency;
        row.input_tokens = self.usage.map(|usage| usage.prompt_tokens);
        row.cached_input_tokens = self.usage.and_then(|usage| usage.cached_prompt_tokens);
        row.output_tokens = self.usage.map(|usage| usage.completion_tokens);
        row.prompt_tokens_per_second = self.prefill_rate;
        row.generation_tokens_per_second = self.decode.as_ref().map(|decode| decode.rate);
    }
}

/// Tokens an attempt generated after its first, the time it took, and their rate per second.
struct Decode {
    tokens: u64,
    time: Duration,
    rate: f64,
}

/// A request's rows in the recent request history while it lasts: its own and its open
/// attempt's.
struct RequestRows {
    request: TrackedRow,
    attempt: Option<TrackedRow>,
}

/// Copies the token counts and speeds of `attempt` onto `request`, whose row shows its last
/// attempt's.
fn carry_attempt_measurements(request: &mut RecentRequest, attempt: &RecentRequest) {
    request.input_tokens = attempt.input_tokens;
    request.cached_input_tokens = attempt.cached_input_tokens;
    request.output_tokens = attempt.output_tokens;
    request.prompt_tokens_per_second = attempt.prompt_tokens_per_second;
    request.generation_tokens_per_second = attempt.generation_tokens_per_second;
}

/// A chat attempt on a node-hosted deployment, counted running on it until it ends or drops.
struct AttemptRequest {
    running: RunningAttempt,
    deployment_id: String,

    /// The engine start the hosting node reported when the attempt was dispatched, when it had
    /// reported one with its ready time.
    launch: Option<RequestLaunch>,
    via_peer: bool,
    images: u32,

    /// When the attempt was dispatched, on the router's wall clock.
    started_at: SystemTime,
}

impl AttemptRequest {
    /// Counts a chat attempt dispatched now to a node-hosted `target`, and reports its start to
    /// the batch of the engine start serving it; nothing for other kinds and targets.
    fn start(
        shared: &Shared,
        kind: InferenceRequestKind,
        target: &SelectedInferenceTarget,
        images: u32,
    ) -> Option<Self> {
        let (Some(requests), SelectedInferenceTarget::Peer(target), InferenceRequestKind::Chat) =
            (&shared.request_telemetry, target, kind)
        else {
            return None;
        };
        let deployment_id = target.deployment_id.0.clone();
        let running = shared.concurrency.start(&deployment_id);
        let via_peer = matches!(target.dispatch().transport, NodeTransport::Remote { .. });
        let launch = requests
            .launches
            .launch(&deployment_id)
            .and_then(|launch| request_launch(&deployment_id, launch, via_peer));
        if let Some(launch) = &launch {
            requests
                .records
                .request_started(launch, running.running_at_start());
        }
        Some(Self {
            running,
            deployment_id,
            launch,
            via_peer,
            images,
            started_at: shared.clock.wall_now(),
        })
    }

    /// Ends the attempt and reports its sample to the batch of the engine start that served it:
    /// the one reported at dispatch, when the node still reports it now. Otherwise the start that
    /// served it can't be told, and the attempt is only counted as left out.
    fn end(self, requests: &RequestTelemetry, attempt: &AttemptMeter, outcome: RequestOutcome) {
        let overlap = self.running.end();
        let current = requests.launches.launch(&self.deployment_id);
        let Some(launch) = self.launch.as_ref().filter(|launch| {
            current.is_some_and(|current| {
                current.lifecycle_generation == launch.key.lifecycle_generation
                    && current.engine_start == launch.key.engine_start
            })
        }) else {
            // A single known endpoint scopes the uncertainty, not the request's load.
            let scope = self
                .launch
                .or_else(|| request_launch(&self.deployment_id, current?, self.via_peer));
            requests
                .records
                .request_left_out(&self.deployment_id, scope.as_ref());
            return;
        };
        let usage = attempt.usage;
        let sample = RequestSample {
            offset_ms: 0,
            prompt_tokens: usage.map(|usage| saturating_u32(usage.prompt_tokens)),
            cached_tokens: usage
                .and_then(|usage| usage.cached_prompt_tokens)
                .map(saturating_u32),
            completion_tokens: usage.map(|usage| saturating_u32(usage.completion_tokens)),
            images: self.images,
            prefill_ms: attempt
                .first_output
                .map(|first| milliseconds(first.saturating_duration_since(attempt.started))),
            decode_ms: attempt
                .first_output
                .zip(attempt.finished)
                .map(|(first, finished)| milliseconds(finished.saturating_duration_since(first))),
            most_at_once: overlap.most_at_once,
            outcome: recorded_outcome(outcome, attempt.memory_refused) as i32,
        };
        let drafts = usage.and_then(|usage| {
            Some(DraftCounts {
                proposed_tokens: usage.draft_tokens?,
                accepted_tokens: usage.accepted_draft_tokens?,
            })
        });
        requests.records.request_finished(
            launch,
            overlap.running_before_end,
            self.started_at,
            sample,
            drafts,
        );
    }
}

/// The batch identity of `launch` on `deployment_id`, once its node reported its ready time.
fn request_launch(
    deployment_id: &str,
    launch: ServedLaunch,
    via_peer: bool,
) -> Option<RequestLaunch> {
    Some(RequestLaunch {
        key: LaunchKey {
            deployment_id: deployment_id.to_owned(),
            lifecycle_generation: launch.lifecycle_generation,
            engine_start: launch.engine_start,
        },
        ready_at: launch.ready_at?,
        via_peer,
    })
}

/// How an attempt that ended with `outcome` is recorded: a failure the engine named a refusal
/// for lack of memory is a memory refusal, any other failure is an engine error, and a request
/// refused as the caller's mistake or held past the wake limit is neither.
fn recorded_outcome(outcome: RequestOutcome, memory_refused: bool) -> RecordedOutcome {
    match outcome {
        RequestOutcome::Success => RecordedOutcome::Success,
        RequestOutcome::Cancelled => RecordedOutcome::Cancelled,
        RequestOutcome::Failed if memory_refused => RecordedOutcome::MemoryRefusal,
        RequestOutcome::Failed => RecordedOutcome::EngineError,
        RequestOutcome::Rejected => RecordedOutcome::Rejected,
        RequestOutcome::TimedOutWaiting => RecordedOutcome::TimedOutWaiting,
    }
}

fn saturating_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn milliseconds(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

/// Dimension naming how a request or attempt ended.
const OUTCOME: &str = "outcome";

/// Dimension naming the stage an attempt failed in.
const STAGE: &str = "stage";

/// Dimension naming the inference request kind of a request or attempt, such as `chat`.
const REQUEST_KIND: &str = "request_kind";

/// Dimension telling whether an attempt targeted a local deployment or an upstream endpoint.
const TARGET_KIND: &str = "target_kind";

/// Histogram scale of latency distributions: percentiles within about 4.4%.
const LATENCY_SCALE: i8 = 3;

/// Histogram scale of token speed distributions: percentiles within about 9%.
const SPEED_SCALE: i8 = 2;

/// Declarations of the request and attempt metrics the router records.
pub(crate) fn router_metric_descriptors() -> Vec<MetricDescriptor> {
    let descriptor = |name: &str, kind, unit, dimensions: Vec<MetricDimension>| MetricDescriptor {
        name: name.to_owned(),
        kind,
        unit,
        dimensions,
        provenance: MetricProvenance::Manager,
        sample_interval: matches!(kind, MetricKind::Gauge).then_some(METRIC_BUCKET_WIDTH),
        reporting_delay: None,
    };
    let route = || MetricDimension::required(labels::ROUTE);
    let outcome = || MetricDimension::required(OUTCOME);
    let kind = || MetricDimension::required(REQUEST_KIND);
    let latency = MetricKind::Distribution {
        scale: LATENCY_SCALE,
    };
    let speed = MetricKind::Distribution { scale: SPEED_SCALE };
    // Upstream targets have no hosting node or catalog model.
    let attempt = |extra: &[MetricDimension]| {
        let mut dimensions = vec![
            route(),
            kind(),
            MetricDimension::required(labels::DEPLOYMENT),
            MetricDimension::optional(labels::MODEL),
            MetricDimension::optional(labels::NODE),
            MetricDimension::required(TARGET_KIND),
        ];
        dimensions.extend_from_slice(extra);
        dimensions
    };
    vec![
        descriptor(
            REQUESTS,
            MetricKind::Counter,
            MetricUnit::Requests,
            vec![MetricDimension::optional(labels::ROUTE), kind(), outcome()],
        ),
        descriptor(
            REQUEST_IN_FLIGHT,
            MetricKind::Gauge,
            MetricUnit::Requests,
            vec![route(), kind()],
        ),
        descriptor(REQUEST_TTFT, latency, MetricUnit::Seconds, vec![route()]),
        descriptor(
            REQUEST_DURATION,
            latency,
            MetricUnit::Seconds,
            vec![route(), kind(), outcome()],
        ),
        descriptor(
            REQUEST_WAIT,
            latency,
            MetricUnit::Seconds,
            vec![route(), kind(), outcome()],
        ),
        descriptor(
            REQUEST_FALLBACKS,
            MetricKind::Counter,
            MetricUnit::Requests,
            vec![route(), kind()],
        ),
        descriptor(
            ATTEMPTS,
            MetricKind::Counter,
            MetricUnit::Requests,
            attempt(&[outcome(), MetricDimension::optional(STAGE)]),
        ),
        descriptor(ATTEMPT_TTFT, latency, MetricUnit::Seconds, attempt(&[])),
        descriptor(
            ATTEMPT_DURATION,
            latency,
            MetricUnit::Seconds,
            attempt(&[outcome()]),
        ),
        descriptor(
            ATTEMPT_DECODE_RATE,
            speed,
            MetricUnit::TokensPerSecond,
            attempt(&[]),
        ),
        descriptor(
            ATTEMPT_DECODE_TOKENS,
            MetricKind::Counter,
            MetricUnit::Tokens,
            attempt(&[]),
        ),
        descriptor(
            ATTEMPT_DECODE_TIME,
            MetricKind::Counter,
            MetricUnit::Seconds,
            attempt(&[]),
        ),
        descriptor(
            ATTEMPT_PREFILL_RATE,
            speed,
            MetricUnit::TokensPerSecond,
            attempt(&[]),
        ),
        descriptor(
            TOKENS_PROMPT,
            MetricKind::Counter,
            MetricUnit::Tokens,
            attempt(&[]),
        ),
        descriptor(
            TOKENS_COMPLETION,
            MetricKind::Counter,
            MetricUnit::Tokens,
            attempt(&[]),
        ),
        descriptor(
            TOKENS_CACHED_PROMPT,
            MetricKind::Counter,
            MetricUnit::Tokens,
            attempt(&[]),
        ),
        descriptor(
            USAGE_MISSING,
            MetricKind::Counter,
            MetricUnit::Requests,
            vec![
                route(),
                kind(),
                MetricDimension::required(labels::DEPLOYMENT),
            ],
        ),
    ]
}

/// The `request_kind` label value of an inference request kind.
fn kind_label(kind: InferenceRequestKind) -> &'static str {
    match kind {
        InferenceRequestKind::Chat => "chat",
        InferenceRequestKind::Decision => "decision",
        InferenceRequestKind::Unspecified => "unspecified",
    }
}

struct Shared {
    recorder: Arc<dyn MetricRecorder>,
    requests: Arc<dyn RecentRequestRecorder>,
    clock: Arc<dyn Clock>,

    /// Identity of the next request whose route resolves; never reused within the process.
    next_request: AtomicU64,

    /// Admitted requests in progress by route id and request kind; an entry leaves the map when
    /// it reaches zero.
    in_flight: Mutex<BTreeMap<(String, InferenceRequestKind), u64>>,

    /// Chat attempts running on each node-hosted deployment, counted while request telemetry is
    /// kept.
    concurrency: DeploymentConcurrency,
    request_telemetry: Option<RequestTelemetry>,
}

impl Shared {
    fn in_flight(
        &self,
    ) -> std::sync::MutexGuard<'_, BTreeMap<(String, InferenceRequestKind), u64>> {
        self.in_flight
            .lock()
            .unwrap_or_else(|value| value.into_inner())
    }

    fn release(&self, route: &str, kind: InferenceRequestKind) {
        let mut in_flight = self.in_flight();
        let key = (route.to_owned(), kind);
        if let Some(count) = in_flight.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                in_flight.remove(&key);
            }
        }
    }
}

/// Aborts the in-flight sampler when dropped.
struct SamplerTask(JoinHandle<()>);

impl Drop for SamplerTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Records every declared route's in-flight count for each request kind its members declare,
/// at each wall-clock multiple of the metric bucket width, plus any deleted route or kind still
/// serving requests. Waiting for the next multiple, rather than one bucket width after the last
/// sample, keeps samples on the same second boundaries as every other writer.
async fn sample_in_flight(shared: Arc<Shared>, routes: Option<RouteManager>) {
    loop {
        let wall = shared.clock.wall_now();
        let boundary = next_boundary(wall, METRIC_BUCKET_WIDTH);
        shared
            .clock
            .sleep(boundary.duration_since(wall).unwrap_or_default())
            .await;
        // Counts read after the sample time, so a sample never predates the counts it holds.
        let observed_at = shared.clock.wall_now();
        let mut counts = BTreeMap::new();
        if let Some(routes) = &routes {
            let snapshot = routes.snapshot();
            for route in snapshot.routes() {
                for kind in snapshot.request_kinds(&route.inference_route_id) {
                    counts.insert((route.inference_route_id.clone(), kind), 0);
                }
            }
        }
        counts.extend(shared.in_flight().clone());
        shared.recorder.record(
            counts
                .into_iter()
                .map(|((route, kind), count)| {
                    MetricRecord::gauge(
                        REQUEST_IN_FLIGHT,
                        LabelSet::new()
                            .with(labels::ROUTE, route)
                            .with(REQUEST_KIND, kind_label(kind)),
                        observed_at,
                        count as f64,
                    )
                })
                .collect(),
        );
    }
}

/// Whether `event` carries generated content: non-empty text or reasoning, or a tool call.
fn is_content(event: &ChatStreamEvent) -> bool {
    match &event.event {
        Some(Event::TextDelta(delta)) => matches!(
            &delta.content,
            Some(chat_text_delta::Content::TextContent(text)) if !text.is_empty()
        ),
        Some(Event::ReasoningDelta(delta)) => !delta.reasoning.is_empty(),
        Some(Event::ToolCallDelta(_)) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use dotcore_domain::clock::{ManualClock, VirtualClock};
    use dotcore_observability::{
        RecordValue,
        test_support::{CapturingRecorder, CapturingRequestRecorder},
    };
    use dotcore_proto::dotcore::inference::v1::{
        ChatReasoningDelta, ChatStreamStarted, ChatTextDelta, ChatToolCallDelta,
    };

    use dotcore_proto::dotcore::telemetry::record::v1::{
        RecordLine, RequestContinuity, RequestLoad, record_line::Line,
    };

    use super::*;
    use crate::serving_state::node_target_for_test;

    #[test]
    fn router_metrics_are_valid_declarations() {
        for descriptor in router_metric_descriptors() {
            assert_eq!(descriptor.validate(), Ok(()), "{}", descriptor.name);
        }
    }

    #[tokio::test]
    async fn a_resolved_request_publishes_its_waiting_row_before_admission_or_dispatch() {
        let start = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let requests = Arc::new(CapturingRequestRecorder::default());
        let metrics = RouterMetrics::start(
            Arc::new(CapturingRecorder::default()),
            Arc::clone(&requests) as Arc<dyn RecentRequestRecorder>,
            Arc::new(VirtualClock::starting_at(start)),
            None,
            None,
        );
        let mut meter = metrics.meter(InferenceRequestKind::Chat, true);
        assert_eq!(requests.rows(), []);

        meter.resolved("route-id");

        assert_eq!(
            requests.rows(),
            [RecentRequest::new(
                RecentRequestKey {
                    request_id: "0000000000000001".to_owned(),
                    attempt: 0,
                },
                RecentRequestState::Waiting,
                true,
                start,
                "route-id".to_owned(),
            )]
        );
    }

    #[tokio::test]
    async fn in_flight_samples_land_on_wall_clock_seconds() {
        let start = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // Started 0.4s into a second, the sampler still samples on whole seconds.
        let clock = VirtualClock::starting_at(start + Duration::from_millis(400));
        let recorder = Arc::new(CapturingRecorder::default());
        let metrics = RouterMetrics::start(
            Arc::clone(&recorder) as Arc<dyn MetricRecorder>,
            Arc::new(CapturingRequestRecorder::default()),
            Arc::new(clock.clone()),
            None,
            None,
        );
        let mut meter = metrics.meter(InferenceRequestKind::Chat, true);
        meter.resolved("route-id");
        meter.admitted();

        for second in 1..=3 {
            clock.advance_to_next_wake().await;
            let batch = recorder.next_batch().await;
            assert_eq!(
                batch
                    .iter()
                    .map(|record| (record.metric.as_str(), record.observed_at))
                    .collect::<Vec<_>>(),
                vec![(REQUEST_IN_FLIGHT, start + Duration::from_secs(second))],
                "sample {second}"
            );
        }
    }

    #[tokio::test]
    async fn decision_samples_carry_their_kind_and_count_input_tokens_as_prompt_tokens() {
        let recorder = Arc::new(CapturingRecorder::default());
        let metrics = RouterMetrics::start(
            Arc::clone(&recorder) as Arc<dyn MetricRecorder>,
            Arc::new(CapturingRequestRecorder::default()),
            Arc::new(ManualClock::new()),
            None,
            None,
        );
        let mut meter = metrics.meter(InferenceRequestKind::Decision, false);
        meter.resolved("route-id");
        meter.admitted();
        meter.start_attempt(
            &SelectedInferenceTarget::Peer(node_target_for_test("deployment", &"b".repeat(64))),
            0,
        );
        meter.observe_decision_usage(&DecisionUsage { input_tokens: 42 });
        meter.end_attempt(RequestOutcome::Success, None);
        meter.finish(RequestOutcome::Success);

        let request = [("route", "route-id"), ("request_kind", "decision")];
        let attempt = [
            ("route", "route-id"),
            ("request_kind", "decision"),
            ("deployment", "deployment"),
            ("model", "fixture-model"),
            ("node", "worker-one"),
            ("target_kind", "local"),
        ];
        let sample = |metric: &str, labels: &[(&str, &str)], outcome: bool, value| {
            let mut labels = labels
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect::<BTreeMap<_, _>>();
            if outcome {
                labels.insert("outcome".to_owned(), "success".to_owned());
            }
            (metric.to_owned(), labels, value)
        };
        // Durations follow the real clock, so only their series are asserted.
        assert_eq!(
            samples(&recorder),
            vec![
                sample(ATTEMPTS, &attempt, true, Some(1.0)),
                sample(ATTEMPT_DURATION, &attempt, true, None),
                sample(TOKENS_PROMPT, &attempt, false, Some(42.0)),
                sample(TOKENS_COMPLETION, &attempt, false, Some(0.0)),
                sample(REQUESTS, &request, true, Some(1.0)),
                sample(REQUEST_DURATION, &request, true, None),
            ]
        );
    }

    #[tokio::test]
    async fn a_hold_is_measured_apart_from_request_duration_and_first_token_time() {
        let clock = VirtualClock::starting_at(std::time::UNIX_EPOCH);
        let recorder = Arc::new(CapturingRecorder::default());
        let metrics = RouterMetrics::start(
            Arc::clone(&recorder) as Arc<dyn MetricRecorder>,
            Arc::new(CapturingRequestRecorder::default()),
            Arc::new(clock.clone()),
            None,
            None,
        );
        let mut held = metrics.meter(InferenceRequestKind::Chat, true);
        held.resolved("route-id");
        held.hold_started();
        clock.advance(Duration::from_secs(30));
        held.hold_ended(HoldOutcome::Admitted);
        held.admitted();
        held.start_attempt(
            &SelectedInferenceTarget::Peer(node_target_for_test("deployment", &"b".repeat(64))),
            0,
        );
        clock.advance(Duration::from_secs(1));
        held.observe(&ChatStreamEvent {
            event: Some(Event::TextDelta(ChatTextDelta {
                content: Some(chat_text_delta::Content::TextContent("Hi".to_owned())),
                ..Default::default()
            })),
        });
        clock.advance(Duration::from_secs(1));
        held.finish(RequestOutcome::Success);
        let mut timed_out = metrics.meter(InferenceRequestKind::Chat, true);
        timed_out.resolved("route-id");
        timed_out.hold_started();
        clock.advance(Duration::from_secs(20));
        timed_out.hold_ended(HoldOutcome::TimedOut);
        timed_out.finish(RequestOutcome::TimedOutWaiting);

        let request = |metric: &str| {
            recorder
                .records()
                .iter()
                .filter(|record| record.metric == metric)
                .map(|record| {
                    (
                        record.labels.get("outcome").map(str::to_owned),
                        record.value.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let outcome = |outcome: &str| Some(outcome.to_owned());
        assert_eq!(
            request(REQUEST_WAIT),
            [
                (outcome("admitted"), RecordValue::Distribution(30.0)),
                (outcome("timed_out"), RecordValue::Distribution(20.0)),
            ]
        );
        assert_eq!(
            request(REQUEST_TTFT),
            [(None, RecordValue::Distribution(1.0))]
        );
        assert_eq!(
            request(REQUEST_DURATION),
            [(outcome("success"), RecordValue::Distribution(2.0))]
        );
        assert_eq!(
            request(REQUESTS),
            [
                (outcome("success"), RecordValue::Counter(1.0)),
                (outcome("timed_out_waiting"), RecordValue::Counter(1.0)),
            ]
        );
    }

    #[test]
    fn only_generated_content_starts_the_first_token() {
        let text = |content: &str| {
            Event::TextDelta(ChatTextDelta {
                content: Some(chat_text_delta::Content::TextContent(content.to_owned())),
                ..Default::default()
            })
        };
        let reasoning = |reasoning: &str| {
            Event::ReasoningDelta(ChatReasoningDelta {
                choice_index: 0,
                reasoning: reasoning.to_owned(),
            })
        };
        let cases = [
            (Event::Started(ChatStreamStarted::default()), false),
            (text(""), false),
            (Event::TextDelta(ChatTextDelta::default()), false),
            (reasoning(""), false),
            (text("Hi"), true),
            (reasoning("Thinking"), true),
            (Event::ToolCallDelta(ChatToolCallDelta::default()), true),
        ];

        for (event, content) in cases {
            assert_eq!(
                is_content(&ChatStreamEvent {
                    event: Some(event.clone())
                }),
                content,
                "{event:?}"
            );
        }
    }

    #[tokio::test]
    async fn overlapping_chat_attempts_on_a_node_report_their_exact_samples_and_others_nothing() {
        let telemetry = Telemetered::start();
        let first = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        let mut second = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        // Neither a decision on the same deployment, an attempt on another deployment, nor an
        // upstream attempt counts toward the overlap or reaches a batch.
        let mut decision = telemetry.attempt(InferenceRequestKind::Decision, "deployment");
        let elsewhere = telemetry.attempt(InferenceRequestKind::Chat, "other");
        let mut upstream = telemetry.metrics.meter(InferenceRequestKind::Chat, false);
        upstream.resolved("route-id");
        upstream.admitted();
        upstream.start_attempt(
            &SelectedInferenceTarget::Upstream(crate::serving_state::upstream_target_for_test(
                "upstream",
            )),
            0,
        );
        decision.observe_decision_usage(&DecisionUsage { input_tokens: 9 });
        decision.finish(RequestOutcome::Success);
        elsewhere.finish(RequestOutcome::Success);
        upstream.finish(RequestOutcome::Success);

        telemetry.clock.advance(Duration::from_millis(1_200));
        second.observe(&text("Hi"));
        telemetry.clock.advance(Duration::from_millis(3_000));
        second.observe(&finished());
        let mut drafted = usage(30, Some(10), 61);
        if let Some(Event::Usage(usage)) = &mut drafted.event {
            usage.draft_tokens = Some(20);
            usage.accepted_draft_tokens = Some(9);
        }
        second.observe(&drafted);
        second.finish(RequestOutcome::Success);
        first.finish(RequestOutcome::Cancelled);

        assert_eq!(
            telemetry.batches().await,
            vec![batch(
                1,
                0,
                RequestLoad {
                    started: 2,
                    succeeded: 1,
                    cancelled: 1,
                    most_at_once: 2,
                    largest_context_tokens: 91,
                    prompt_tokens: 30,
                    completion_tokens: 61,
                    drafts: Some(DraftCounts {
                        proposed_tokens: 20,
                        accepted_tokens: 9,
                    }),
                    ..RequestLoad::default()
                },
                vec![
                    RequestSample {
                        prompt_tokens: Some(30),
                        cached_tokens: Some(10),
                        completion_tokens: Some(61),
                        images: 1,
                        prefill_ms: Some(1_200),
                        decode_ms: Some(3_000),
                        most_at_once: 2,
                        outcome: RecordedOutcome::Success as i32,
                        ..RequestSample::default()
                    },
                    RequestSample {
                        images: 1,
                        most_at_once: 2,
                        outcome: RecordedOutcome::Cancelled as i32,
                        ..RequestSample::default()
                    },
                ],
            )]
        );
    }

    #[tokio::test]
    async fn prefill_ends_at_the_first_generated_output_not_at_an_earlier_event() {
        use dotcore_proto::dotcore::telemetry::record::v1::record_line::Line;

        let telemetry = Telemetered::start();
        let role = ChatStreamEvent {
            event: Some(Event::TextDelta(ChatTextDelta {
                role: Some(
                    dotcore_proto::dotcore::inference::v1::ChatMessageRole::Assistant as i32,
                ),
                ..Default::default()
            })),
        };
        let started = ChatStreamEvent {
            event: Some(Event::Started(ChatStreamStarted::default())),
        };
        // An engine opening its stream with an empty role chunk before prefill, as oMLX, ninfer
        // and Basalt do, then generating its first token.
        let mut early = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        early.observe(&started);
        early.observe(&role);
        telemetry.clock.advance(Duration::from_millis(1_500));
        early.observe(&text("Hi"));
        telemetry.clock.advance(Duration::from_millis(2_000));
        early.observe(&finished());
        early.finish(RequestOutcome::Success);
        // A choice that finishes without any content ends its prefill when it finishes.
        let mut empty = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        empty.observe(&started);
        telemetry.clock.advance(Duration::from_millis(700));
        empty.observe(&finished());
        empty.finish(RequestOutcome::Success);

        let [line] = telemetry.batches().await.try_into().expect("one batch");
        let Some(Line::Requests(batch)) = line.line else {
            panic!("a request batch");
        };
        assert_eq!(
            batch
                .samples
                .iter()
                .map(|sample| (sample.prefill_ms, sample.decode_ms))
                .collect::<Vec<_>>(),
            [(Some(1_500), Some(2_000)), (Some(700), Some(0))]
        );
    }

    #[tokio::test]
    async fn a_dropped_meter_is_a_cancel_and_only_a_failure_is_an_engine_error() {
        let telemetry = Telemetered::start();
        drop(telemetry.attempt(InferenceRequestKind::Chat, "deployment"));
        let mut failed = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        failed.end_attempt(RequestOutcome::Failed, Some("engine_error"));
        failed.finish(RequestOutcome::Failed);
        let mut refused = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        refused.memory_refused();
        refused.end_attempt(RequestOutcome::Failed, Some("engine_error"));
        refused.finish(RequestOutcome::Failed);
        // A refusal the caller cancelled anyway counts as cancelled.
        let mut cancelled = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        cancelled.memory_refused();
        cancelled.finish(RequestOutcome::Cancelled);
        // The caller's mistake and a wake held too long are kept apart from engine errors.
        let mut rejected = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        rejected.end_attempt(RequestOutcome::Rejected, Some("validation"));
        rejected.finish(RequestOutcome::Rejected);
        let timed_out = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        timed_out.finish(RequestOutcome::TimedOutWaiting);

        let sample = |outcome: RecordedOutcome| RequestSample {
            images: 1,
            most_at_once: 1,
            outcome: outcome as i32,
            ..RequestSample::default()
        };
        assert_eq!(
            telemetry.batches().await,
            vec![batch(
                1,
                0,
                RequestLoad {
                    started: 6,
                    cancelled: 2,
                    memory_refused: 1,
                    other_errors: 1,
                    rejected: 1,
                    timed_out_waiting: 1,
                    most_at_once: 1,
                    ..RequestLoad::default()
                },
                vec![
                    sample(RecordedOutcome::Cancelled),
                    sample(RecordedOutcome::EngineError),
                    sample(RecordedOutcome::MemoryRefusal),
                    sample(RecordedOutcome::Cancelled),
                    sample(RecordedOutcome::Rejected),
                    sample(RecordedOutcome::TimedOutWaiting),
                ],
            )]
        );
    }

    #[tokio::test]
    async fn a_request_spanning_a_restart_or_starting_on_an_unknown_start_is_left_out() {
        let telemetry = Telemetered::start();
        // The engine restarts while a request runs on its first start.
        let across_restart = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        telemetry.serve(None);
        // Dispatched while the node reports no start number, ended once it reports the second.
        let unknown_start = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        telemetry.serve(Some(2));
        across_restart.finish(RequestOutcome::Failed);
        unknown_start.finish(RequestOutcome::Success);
        let served = telemetry.attempt(InferenceRequestKind::Chat, "deployment");
        served.finish(RequestOutcome::Success);

        // The first start counts the request it started; neither left-out request finishes in
        // any batch, and the second start's request ran alone.
        assert_eq!(
            telemetry.batches().await,
            vec![
                batch(
                    1,
                    1,
                    RequestLoad {
                        started: 1,
                        most_at_once: 1,
                        ..RequestLoad::default()
                    },
                    Vec::new(),
                ),
                batch(
                    2,
                    1,
                    RequestLoad {
                        started: 1,
                        succeeded: 1,
                        most_at_once: 1,
                        ..RequestLoad::default()
                    },
                    vec![RequestSample {
                        images: 1,
                        most_at_once: 1,
                        outcome: RecordedOutcome::Success as i32,
                        ..RequestSample::default()
                    }],
                ),
            ]
        );
    }

    /// One recorded sample: its metric, labels, and the value of a counter.
    type Sample = (String, BTreeMap<String, String>, Option<f64>);

    /// Every sample `recorder` kept except in-flight samples, whose timing the sampler owns.
    fn samples(recorder: &CapturingRecorder) -> Vec<Sample> {
        recorder
            .records()
            .iter()
            .filter(|record| record.metric != REQUEST_IN_FLIGHT)
            .map(|record| {
                let value = match record.value {
                    RecordValue::Counter(value) => Some(value),
                    _ => None,
                };
                (
                    record.metric.clone(),
                    record
                        .labels
                        .iter()
                        .map(|(name, value)| (name.to_owned(), value.to_owned()))
                        .collect(),
                    value,
                )
            })
            .collect()
    }

    /// Router metrics reporting chat attempts on node-hosted deployments to request batches, on a
    /// virtual clock, with the engine start the node reports for `deployment`.
    struct Telemetered {
        metrics: RouterMetrics,
        publisher: crate::serving_state::ServingTargetsPublisher,
        sink: Arc<LinesSink>,
        clock: VirtualClock,
    }

    impl Telemetered {
        fn start() -> Self {
            let clock = VirtualClock::starting_at(
                std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            );
            let (publisher, launches) = crate::serving_state::ServingTargetsPublisher::new();
            let sink = Arc::new(LinesSink::default());
            let records = RequestRecords::for_test(
                Arc::clone(&sink) as Arc<dyn crate::telemetry::TelemetrySink>,
                Arc::new(clock.clone()),
            );
            let metrics = RouterMetrics::start(
                Arc::new(CapturingRecorder::default()),
                Arc::new(CapturingRequestRecorder::default()),
                Arc::new(clock.clone()),
                None,
                Some(RequestTelemetry { records, launches }),
            );
            let telemetry = Self {
                metrics,
                publisher,
                sink,
                clock,
            };
            telemetry.serve(Some(1));
            telemetry
        }

        /// The node reports `engine_start` for `deployment`, ready a minute before the clock
        /// started, or no start number.
        fn serve(&self, engine_start: Option<u64>) {
            self.publisher.replace_launches(
                engine_start
                    .map(|engine_start| {
                        (
                            "deployment".to_owned(),
                            ServedLaunch {
                                lifecycle_generation: 1,
                                engine_start,
                                ready_at: Some(
                                    std::time::UNIX_EPOCH + Duration::from_secs(1_699_999_940),
                                ),
                            },
                        )
                    })
                    .into_iter()
                    .collect(),
            );
        }

        /// A request of `kind` with one image whose attempt is dispatched now to the node target
        /// of `deployment_id`.
        fn attempt(&self, kind: InferenceRequestKind, deployment_id: &str) -> RequestMeter {
            let mut meter = self.metrics.meter(kind, kind == InferenceRequestKind::Chat);
            meter.resolved("route-id");
            meter.admitted();
            meter.start_attempt(
                &SelectedInferenceTarget::Peer(node_target_for_test(
                    deployment_id,
                    &"b".repeat(64),
                )),
                1,
            );
            meter
        }

        /// Closes the request batches and returns what they wrote, record identities cleared.
        async fn batches(&self) -> Vec<RecordLine> {
            self.metrics
                .request_records()
                .expect("request records")
                .close()
                .await;
            self.sink
                .0
                .lock()
                .expect("lines")
                .iter()
                .cloned()
                .map(|mut line| {
                    line.record_id.clear();
                    let Some(Line::Requests(batch)) = &mut line.line else {
                        panic!("not a request batch");
                    };
                    assert!(batch.continuity.as_mut().unwrap().epoch.take().is_some());
                    line
                })
                .collect()
        }
    }

    /// The batch of `engine_start` written at once on close, a minute after ready.
    fn batch(
        engine_start: u64,
        unmatched: u32,
        load: RequestLoad,
        samples: Vec<RequestSample>,
    ) -> RecordLine {
        use dotcore_proto::dotcore::telemetry::record::v1::{
            RequestBatch, TimingSource, record_line::Line,
        };
        let next = 2 + samples.len() as u64 + u64::from(unmatched);
        RecordLine {
            record_id: String::new(),
            key: Some(LaunchKey {
                deployment_id: "deployment".to_owned(),
                lifecycle_generation: 1,
                engine_start,
            }),
            line: Some(Line::Requests(RequestBatch {
                start_since_ready_ms: 60_000,
                timing_source: TimingSource::Router as i32,
                via_peer: true,
                load: Some(load),
                dropped_samples: 0,
                samples,
                continuity: Some(RequestContinuity {
                    epoch: None,
                    first_attempt_sequence: Some(2),
                    next_attempt_sequence: Some(next),
                    end_since_ready_ms: None,
                    terminal: None,
                    lost_attempts: Some(0),
                    unmatched_attempts: Some(unmatched),
                }),
                clock_uncertainty_ms: None,
            })),
        }
    }

    fn text(content: &str) -> ChatStreamEvent {
        ChatStreamEvent {
            event: Some(Event::TextDelta(ChatTextDelta {
                content: Some(chat_text_delta::Content::TextContent(content.to_owned())),
                ..Default::default()
            })),
        }
    }

    fn finished() -> ChatStreamEvent {
        ChatStreamEvent {
            event: Some(Event::Finished(Default::default())),
        }
    }

    fn usage(prompt: u64, cached: Option<u64>, completion: u64) -> ChatStreamEvent {
        ChatStreamEvent {
            event: Some(Event::Usage(TokenUsage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: prompt + completion,
                cached_prompt_tokens: cached,
                reasoning_tokens: None,
                draft_tokens: None,
                accepted_draft_tokens: None,
            })),
        }
    }

    /// A telemetry sink keeping every line it is handed.
    #[derive(Default)]
    struct LinesSink(Mutex<Vec<RecordLine>>);

    impl crate::telemetry::TelemetrySink for LinesSink {
        fn record_line(&self, line: &RecordLine, _day: &str) {
            self.0.lock().expect("lines").push(line.clone());
        }

        fn recorded_launches_and_memory(&self) -> crate::telemetry::ReadBackLines {
            crate::telemetry::ReadBackLines::default()
        }
    }
}
