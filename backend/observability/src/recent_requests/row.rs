//! Rows of the recent request history: one per public request on its inference route, and one per
//! attempt on its model deployment, with the lifecycle state and measurements of each.
//!
//! A writer keeps each row it describes in a tracked row and hands the history a copy at every
//! lifecycle step. The tracked row tells the history whether its request or attempt is still
//! going, so a row whose last update was lost can still be ended.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

/// The inference route or model deployment whose rows a read covers.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RecentRequestScope {
    /// Public requests of one inference route, by its identity.
    Route(String),

    /// Attempts dispatched to one model deployment, by its identity.
    Deployment(String),
}

/// Stable identity of a row: its request, and the attempt's ordinal on deployment rows.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RecentRequestKey {
    /// Identity the router gave the request when its route resolved.
    pub request_id: String,

    /// Ordinal of the attempt within its request, from 1; zero on route rows.
    pub attempt: u32,
}

/// Lifecycle state of a request or an attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecentRequestState {
    /// Resolved to its route and not dispatched yet, such as while a sleeping member wakes.
    Waiting,

    /// Dispatched, with no generated content yet.
    Processing,

    /// Generated content is arriving.
    Generating,

    /// Finished with a complete response.
    Succeeded,

    /// Finished with an error response, a failed stream or exhausted fallbacks.
    Failed,

    /// Finished because the client went away, the request timed out or its target was revoked.
    Cancelled,

    /// Refused after its route resolved, with no attempt.
    Rejected,

    /// Held while a sleeping member woke until the wait limit passed.
    TimedOutWaiting,

    /// Ended by the history because its last update never arrived.
    Unknown,
}

impl RecentRequestState {
    /// Whether the request or attempt is over; nothing but removal follows a finished state.
    pub fn is_finished(self) -> bool {
        !matches!(self, Self::Waiting | Self::Processing | Self::Generating)
    }
}

/// One request on its route, or one attempt on its deployment, as last recorded. Measurements
/// stay absent until known, and absent for good when the request or attempt never produced them.
/// Never holds request content, credentials, headers, failure text or caller identity.
#[derive(Clone, Debug, PartialEq)]
pub struct RecentRequest {
    pub key: RecentRequestKey,
    pub state: RecentRequestState,

    /// Whether the response streams.
    pub streaming: bool,

    /// When the route resolved the request, or when the attempt was dispatched, by wall clock.
    pub started_at: SystemTime,

    /// When the request or attempt finished, by wall clock.
    pub finished_at: Option<SystemTime>,

    pub inference_route_id: String,

    /// Deployment of the attempt, or of a request's current or last attempt.
    pub model_deployment_id: Option<String>,

    /// Attempts a request dispatched so far; zero on attempt rows.
    pub attempt_count: u32,

    /// Time a request was held while a sleeping route member woke.
    pub waited: Option<Duration>,

    /// Time from the start, after any wait, until the end.
    pub elapsed: Option<Duration>,

    /// Time from the start, after any wait, until the first generated content.
    pub first_token_latency: Option<Duration>,

    /// Prompt tokens of the attempt, or of a request's last attempt, cached ones included.
    pub input_tokens: Option<u64>,

    /// Prompt tokens served from the engine's prompt cache, when the engine reports them.
    pub cached_input_tokens: Option<u64>,

    /// Generated tokens of the attempt, or of a request's last attempt.
    pub output_tokens: Option<u64>,

    /// Prompt processing speed, in tokens per second.
    pub prompt_tokens_per_second: Option<f64>,

    /// Generation speed, in tokens per second.
    pub generation_tokens_per_second: Option<f64>,
}

impl RecentRequest {
    /// A row starting at `started_at` in `state`, on route `inference_route_id`, with no
    /// measurement yet.
    pub fn new(
        key: RecentRequestKey,
        state: RecentRequestState,
        streaming: bool,
        started_at: SystemTime,
        inference_route_id: String,
    ) -> Self {
        Self {
            key,
            state,
            streaming,
            started_at,
            finished_at: None,
            inference_route_id,
            model_deployment_id: None,
            attempt_count: 0,
            waited: None,
            elapsed: None,
            first_token_latency: None,
            input_tokens: None,
            cached_input_tokens: None,
            output_tokens: None,
            prompt_tokens_per_second: None,
            generation_tokens_per_second: None,
        }
    }

    /// The scope keeping the row: its route for a request, its deployment for an attempt.
    pub(super) fn scope(&self) -> RecentRequestScope {
        match self.key.attempt {
            0 => RecentRequestScope::Route(self.inference_route_id.clone()),
            _ => {
                RecentRequestScope::Deployment(self.model_deployment_id.clone().unwrap_or_default())
            }
        }
    }
}

/// A row a writer keeps for one request or attempt while it lasts. Dropping it tells the history
/// the request or attempt is over, so the history ends the row itself if its last update was lost.
#[derive(Debug)]
pub struct TrackedRow {
    pub row: RecentRequest,

    /// Updates handed out so far; the history ignores an update older than one it applied.
    step: u32,
    tracker: Arc<RowTracker>,
}

impl TrackedRow {
    /// Starts tracking `row`.
    pub fn new(row: RecentRequest) -> Self {
        Self {
            row,
            step: 0,
            tracker: Arc::new(RowTracker {
                open: AtomicBool::new(true),
                recorded: AtomicBool::new(false),
            }),
        }
    }

    /// The row as it stands now, as the update of the next lifecycle step.
    pub fn update(&mut self) -> RecentRequestUpdate {
        self.step += 1;
        RecentRequestUpdate {
            row: self.row.clone(),
            step: self.step,
            tracker: Arc::clone(&self.tracker),
        }
    }
}

impl Drop for TrackedRow {
    fn drop(&mut self) {
        self.tracker.open.store(false, Ordering::Release);
    }
}

/// One row as it stood after a lifecycle step of its request or attempt.
#[derive(Clone, Debug)]
pub struct RecentRequestUpdate {
    pub(super) row: RecentRequest,
    pub(super) step: u32,
    pub(super) tracker: Arc<RowTracker>,
}

impl RecentRequestUpdate {
    /// The row this update carries.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn row(&self) -> &RecentRequest {
        &self.row
    }
}

/// What a writer and the history share about one row.
#[derive(Debug)]
pub(super) struct RowTracker {
    /// Whether the writer still tracks the row, so more updates may come.
    open: AtomicBool,

    /// Whether the history ever recorded the row; a row is recorded at most once, so an update
    /// arriving after the row finished, fell out or its scope was retired never brings it back.
    recorded: AtomicBool,
}

impl RowTracker {
    pub(super) fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    /// Marks the row recorded, and tells whether it already was.
    pub(super) fn mark_recorded(&self) -> bool {
        self.recorded.swap(true, Ordering::AcqRel)
    }

    /// Forgets a recording the history could not keep, so a later update may record the row.
    pub(super) fn unmark_recorded(&self) {
        self.recorded.store(false, Ordering::Release);
    }
}
