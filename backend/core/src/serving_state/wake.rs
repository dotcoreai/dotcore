//! Wake signals from the router, and the handles through which held requests follow a wake.
//!
//! The router signals a wake with the route members that could serve a request, in fallback
//! order, and gets a handle back at once: it never waits on the model scheduler or the inference
//! controller. The scheduler picks the member to wake and resumes it once however many signals
//! name it; the handle ends when that member is ready, when the wake fails or is withdrawn, or
//! when the wait limit passes. Held requests are bounded per deployment and in total, and a
//! request over the bound is answered at once. The scheduler also publishes which deployments a
//! wake could bring back, so discovery and route availability can show sleeping models without
//! reading rules.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard},
};

use dotcore_domain::{clock::Clock, deployment::ModelDeploymentId, timing::SchedulingTiming};
use tokio::{
    sync::{Notify, mpsc, oneshot, watch},
    time::Instant,
};
use tracing::debug;

/// Creates the wake channel: the router's end and the scheduler's end, which share what is
/// waking and how many requests wait.
pub(crate) fn wake_channel(
    clock: Arc<dyn Clock>,
    timing: SchedulingTiming,
) -> (WakeSignals, WakeInbox) {
    // Held requests have a channel of their own, so background signals never take their room.
    // It holds every request that may wait, and as many whose wait ended before the scheduler
    // read their signal.
    let (held, held_receiver) = mpsc::channel(timing.waiting_requests_total.saturating_mul(2));
    let (background, background_receiver) = mpsc::channel(timing.waiting_requests_total);
    let board = Arc::new(WakeBoard::default());
    (
        WakeSignals {
            held,
            background,
            board: Arc::clone(&board),
            clock,
            timing,
        },
        WakeInbox {
            receivers: WakeReceivers {
                held: held_receiver,
                background: background_receiver,
            },
            board,
        },
    )
}

/// The router's end of the wake channel; clones share it.
#[derive(Clone)]
pub(crate) struct WakeSignals {
    held: mpsc::Sender<WakeSignal>,
    background: mpsc::Sender<WakeSignal>,
    board: Arc<WakeBoard>,
    clock: Arc<dyn Clock>,
    timing: SchedulingTiming,
}

impl WakeSignals {
    /// Signals a wake of the first wakeable deployment among `candidates`, in fallback order,
    /// for a request that waits for it. Returns at once; the handle ends at once when too many
    /// requests already wait.
    pub(crate) fn wake(&self, candidates: Vec<ModelDeploymentId>) -> WakeHandle {
        let deadline = self.clock.now() + self.timing.wait_limit;
        let ended = |end| WakeHandle {
            progress: Progress::Ended(end),
            slot: None,
            clock: Arc::clone(&self.clock),
            deadline,
            per_deployment: self.timing.waiting_requests_per_deployment,
        };
        let Some(slot) = WaitSlot::reserve(&self.board, self.timing.waiting_requests_total) else {
            return ended(WakeEnd::WaitingFull);
        };
        let (reply, answer) = oneshot::channel();
        let signal = WakeSignal {
            candidates,
            reply: Some(reply),
            deadline,
        };
        if self.held.try_send(signal).is_err() {
            return ended(WakeEnd::WaitingFull);
        }
        WakeHandle {
            progress: Progress::Answer(answer),
            slot: Some(slot),
            ..ended(WakeEnd::WaitingFull)
        }
    }

    /// Counts a request waiting for friend verification against the same limits as scheduler
    /// waits. This reserves a slot without signalling the scheduler.
    pub(crate) fn reserve_refresh(
        &self,
        deployment_id: &ModelDeploymentId,
    ) -> Option<RefreshWaitSlot> {
        let mut slot = WaitSlot::reserve(&self.board, self.timing.waiting_requests_total)?;
        if !slot.assign(deployment_id, self.timing.waiting_requests_per_deployment) {
            return None;
        }
        Some(RefreshWaitSlot {
            _slot: slot,
            clock: Arc::clone(&self.clock),
            deadline: self.clock.now() + self.timing.wait_limit,
        })
    }

    /// Signals a wake of the first wakeable deployment among `candidates` that no request waits
    /// for, such as a sleeping primary while a fallback serves. Only candidates the scheduler
    /// published as wakeable are signalled, and none when the first of them already wakes, so
    /// requests served while a primary is down or waking send nothing. A signal that finds its
    /// channel full is dropped; the next request signals again.
    pub(crate) fn wake_in_background(&self, candidates: Vec<ModelDeploymentId>) {
        let wakeable = Arc::clone(&self.board.wakeable.borrow());
        let candidates = candidates
            .into_iter()
            .filter(|candidate| wakeable.contains(candidate))
            .collect::<Vec<_>>();
        match candidates.first() {
            None => return,
            Some(first) if self.board.is_waking(first) => return,
            Some(_) => {}
        }
        let signal = WakeSignal {
            candidates,
            reply: None,
            deadline: self.clock.now() + self.timing.wait_limit,
        };
        if self.background.try_send(signal).is_err() {
            debug!(
                event_kind = "scheduler_background_wake_dropped",
                "background wake signal dropped while the scheduler is busy"
            );
        }
    }

    /// Whether `deployment_id` is waking now.
    pub(crate) fn is_waking(&self, deployment_id: &ModelDeploymentId) -> bool {
        self.board.is_waking(deployment_id)
    }

    /// The deployments a wake signal may pick, as the model scheduler publishes them.
    pub(crate) fn wakeable(&self) -> WakeableDeployments {
        WakeableDeployments(self.board.wakeable.subscribe())
    }

    /// Publishes `deployment_ids` as wakeable, as the model scheduler would.
    #[cfg(test)]
    pub(crate) fn publish_wakeable_for_test(&self, deployment_ids: &[&str]) {
        self.board.publish_wakeable(
            deployment_ids
                .iter()
                .map(|deployment_id| super::deployment_id_for_test(deployment_id))
                .collect(),
        );
    }
}

/// The deployments a request can still reach by waking them, as the model scheduler publishes
/// them: paused, pausing, waking or swap-closed deployments that a rule wakes on request. Clones
/// follow the same publication.
#[derive(Clone)]
pub(crate) struct WakeableDeployments(watch::Receiver<Arc<BTreeSet<ModelDeploymentId>>>);

impl WakeableDeployments {
    /// The deployments published now.
    pub(crate) fn current(&self) -> Arc<BTreeSet<ModelDeploymentId>> {
        Arc::clone(&self.0.borrow())
    }

    /// Waits until the published deployments satisfy `condition` and returns them; none once the
    /// scheduler is gone.
    #[cfg(test)]
    pub(crate) async fn until(
        &mut self,
        mut condition: impl FnMut(&BTreeSet<ModelDeploymentId>) -> bool,
    ) -> Option<Arc<BTreeSet<ModelDeploymentId>>> {
        self.0
            .wait_for(|current| condition(current))
            .await
            .ok()
            .map(|current| Arc::clone(&current))
    }
}

/// A held refresh's place among waiting requests. Dropping it doesn't cancel verification.
pub(crate) struct RefreshWaitSlot {
    _slot: WaitSlot,
    clock: Arc<dyn Clock>,
    deadline: Instant,
}

impl RefreshWaitSlot {
    /// Ends the request's wait at the shared admission wait limit.
    pub(crate) async fn timed_out(&self) {
        self.clock.sleep_until(self.deadline).await;
    }
}

/// A held request's view of one wake; dropping it ends the request's wait, never the wake.
pub(crate) struct WakeHandle {
    progress: Progress,

    /// The request's place among waiting requests, released when the handle drops.
    slot: Option<WaitSlot>,
    clock: Arc<dyn Clock>,

    /// When the wait limit passes.
    deadline: Instant,
    per_deployment: usize,
}

/// How a wake ended for a request held on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WakeEnd {
    /// The woken deployment is ready.
    Ready,

    /// No candidate is a paused deployment that a rule wakes on request.
    NotWakeable,

    /// Too many requests already wait.
    WaitingFull,

    /// The inference controller refused the resume.
    Refused,

    /// The deployment failed while it woke.
    Failed,

    /// The deployment was torn down or paused by hand while it woke.
    Withdrawn,

    /// The request waited as long as the wait limit allows.
    WaitLimit,
}

impl WakeHandle {
    /// Waits until the wake ends or the wait limit passes, and returns how. Safe to cancel and
    /// call again; once ended it returns the same end at once.
    pub(crate) async fn ended(&mut self) -> WakeEnd {
        let wait_limit = self.clock.sleep_until(self.deadline);
        let end = tokio::select! {
            biased;
            end = self.progress() => end,
            () = wait_limit => WakeEnd::WaitLimit,
        };
        self.progress = Progress::Ended(end);
        end
    }

    async fn progress(&mut self) -> WakeEnd {
        loop {
            self.progress = match &mut self.progress {
                Progress::Ended(end) => return *end,
                Progress::Answer(answer) => match answer.await {
                    Ok(WakeAnswer::Waking {
                        deployment_id,
                        outcome,
                    }) => {
                        let assigned = self
                            .slot
                            .as_mut()
                            .is_some_and(|slot| slot.assign(&deployment_id, self.per_deployment));
                        if assigned {
                            Progress::Waking(outcome)
                        } else {
                            // A request that doesn't wait leaves its place to others at once.
                            self.slot = None;
                            Progress::Ended(WakeEnd::WaitingFull)
                        }
                    }
                    // A scheduler that stopped answers no wake.
                    Ok(WakeAnswer::NotWakeable) | Err(_) => Progress::Ended(WakeEnd::NotWakeable),
                },
                Progress::Waking(outcome) => {
                    let end = match outcome.wait_for(Option::is_some).await {
                        Ok(end) => end.unwrap_or(WakeEnd::NotWakeable),
                        Err(_) => WakeEnd::NotWakeable,
                    };
                    Progress::Ended(end)
                }
            };
        }
    }
}

impl WakeEnd {
    /// The end as a stable log value.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::NotWakeable => "not_wakeable",
            Self::WaitingFull => "waiting_full",
            Self::Refused => "refused",
            Self::Failed => "failed",
            Self::Withdrawn => "withdrawn",
            Self::WaitLimit => "wait_limit",
        }
    }
}

/// The scheduler's end of the wake channel.
pub(crate) struct WakeInbox {
    receivers: WakeReceivers,
    board: Arc<WakeBoard>,
}

impl WakeInbox {
    /// Splits the inbox into the board the scheduler shares with the router's handles and the
    /// receivers its decision task reads signals from.
    pub(crate) fn into_parts(self) -> (Arc<WakeBoard>, WakeReceivers) {
        (self.board, self.receivers)
    }

    /// Answers the next held request's signal by waking its first candidate, as the scheduler
    /// would, and returns the signal's candidates; none when no held signal waits.
    #[cfg(test)]
    pub(crate) fn wake_next_held_for_test(&mut self) -> Option<Vec<ModelDeploymentId>> {
        let signal = self.receivers.held.try_recv().ok()?;
        let deployment_id = signal.candidates.first().expect("a candidate").clone();
        let outcome = self.board.begin(&deployment_id);
        let sent = signal
            .reply
            .expect("a held signal")
            .send(WakeAnswer::Waking {
                deployment_id,
                outcome,
            });
        assert!(sent.is_ok(), "held request still waiting");
        Some(signal.candidates)
    }

    /// Ends the wake of `deployment_id` with `end`, as the scheduler would.
    #[cfg(test)]
    pub(crate) fn end_wake_for_test(&self, deployment_id: &ModelDeploymentId, end: WakeEnd) {
        self.board.end(deployment_id, end);
    }

    /// Takes the background wake signals received so far and returns their candidates.
    #[cfg(test)]
    pub(crate) fn background_for_test(&mut self) -> Vec<Vec<ModelDeploymentId>> {
        std::iter::from_fn(|| self.receivers.background.try_recv().ok())
            .map(|signal| signal.candidates)
            .collect()
    }
}

/// The wake signals of held requests and background ones, received apart.
pub(crate) struct WakeReceivers {
    held: mpsc::Receiver<WakeSignal>,
    background: mpsc::Receiver<WakeSignal>,
}

impl WakeReceivers {
    /// Receives the next signal, held or background; none once both channels closed. Safe to
    /// cancel: a signal not returned stays queued.
    pub(crate) async fn recv(&mut self) -> Option<WakeSignal> {
        tokio::select! {
            Some(signal) = self.held.recv() => Some(signal),
            Some(signal) = self.background.recv() => Some(signal),
            else => None,
        }
    }

    /// Receivers no signal ever reaches.
    pub(crate) fn closed() -> Self {
        Self {
            held: mpsc::channel(1).1,
            background: mpsc::channel(1).1,
        }
    }
}

/// One wake signal from the router.
pub(crate) struct WakeSignal {
    /// Route members that could serve the request, in fallback order.
    candidates: Vec<ModelDeploymentId>,

    /// Where the scheduler answers a held request; none for a background wake.
    reply: Option<oneshot::Sender<WakeAnswer>>,

    /// When the held request's wait limit passes, or a background wake's would.
    deadline: Instant,
}

impl WakeSignal {
    /// Route members that could serve the request, in fallback order.
    pub(crate) fn candidates(&self) -> &[ModelDeploymentId] {
        &self.candidates
    }

    /// When the held request's wait limit passes, or a background wake's would.
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Whether a request waits for this wake; a background wake has none.
    pub(crate) fn is_held(&self) -> bool {
        self.reply.is_some()
    }

    /// Tells a held request that `deployment_id` wakes and that `outcome` ends its wait.
    pub(crate) fn answer_waking(
        self,
        deployment_id: ModelDeploymentId,
        outcome: watch::Receiver<Option<WakeEnd>>,
    ) {
        self.answer(WakeAnswer::Waking {
            deployment_id,
            outcome,
        });
    }

    /// Tells a held request that none of its candidates wakes on request.
    pub(crate) fn answer_not_wakeable(self) {
        self.answer(WakeAnswer::NotWakeable);
    }

    fn answer(self, answer: WakeAnswer) {
        // A background wake has nobody to answer, and a request that stopped waiting needs none.
        if let Some(reply) = self.reply {
            let _ = reply.send(answer);
        }
    }
}

/// The scheduler's answer to one held request's wake signal.
enum WakeAnswer {
    /// The named deployment wakes; its outcome ends the wait.
    Waking {
        deployment_id: ModelDeploymentId,
        outcome: watch::Receiver<Option<WakeEnd>>,
    },

    NotWakeable,
}

/// What is waking and how many requests wait, shared by the router's handles, the scheduler's
/// decision task and its reads, with the deployments a wake could bring back.
#[derive(Default)]
pub(crate) struct WakeBoard {
    state: Mutex<BoardState>,

    /// The deployments a wake signal may pick, as the decision task last published them.
    wakeable: watch::Sender<Arc<BTreeSet<ModelDeploymentId>>>,

    /// Tells the decision task that the last request waiting for a deployment went away.
    unwaited: Notify,
}

impl WakeBoard {
    /// Publishes the deployments a wake signal may pick, telling readers only when they changed.
    pub(crate) fn publish_wakeable(&self, deployment_ids: BTreeSet<ModelDeploymentId>) {
        self.wakeable.send_if_modified(|current| {
            if **current == deployment_ids {
                return false;
            }
            *current = Arc::new(deployment_ids);
            true
        });
    }

    /// Starts a wake of `deployment_id` and returns its outcome; a wake already in progress
    /// keeps its outcome.
    pub(crate) fn begin(
        &self,
        deployment_id: &ModelDeploymentId,
    ) -> watch::Receiver<Option<WakeEnd>> {
        let mut state = self.state();
        let outcomes = state.wakes.entry(deployment_id.clone()).or_default();
        if outcomes.is_empty() {
            outcomes.push(watch::Sender::new(None));
        }
        outcomes[0].subscribe()
    }

    /// Starts a wake of `deployment_id` whose requests already watch `outcome`, such as a wake
    /// that waited for its turn; a wake already in progress ends both alike.
    pub(crate) fn adopt(
        &self,
        deployment_id: &ModelDeploymentId,
        outcome: watch::Sender<Option<WakeEnd>>,
    ) {
        self.state()
            .wakes
            .entry(deployment_id.clone())
            .or_default()
            .push(outcome);
    }

    /// Ends the wake of `deployment_id`, telling every request waiting on it.
    pub(crate) fn end(&self, deployment_id: &ModelDeploymentId, end: WakeEnd) {
        let outcomes = self.state().wakes.remove(deployment_id);
        for outcome in outcomes.into_iter().flatten() {
            outcome.send_replace(Some(end));
        }
    }

    /// Whether `deployment_id` is waking.
    pub(crate) fn is_waking(&self, deployment_id: &ModelDeploymentId) -> bool {
        self.state().wakes.contains_key(deployment_id)
    }

    /// The deployments waking now.
    pub(crate) fn waking(&self) -> Vec<ModelDeploymentId> {
        self.state().wakes.keys().cloned().collect()
    }

    /// How many requests wait for `deployment_id`.
    pub(crate) fn waiting(&self, deployment_id: &ModelDeploymentId) -> usize {
        self.state()
            .waiting
            .get(deployment_id)
            .copied()
            .unwrap_or_default()
    }

    /// Completes once the last request waiting for some deployment went away since the previous
    /// call, such as the requests a wake held once the router admitted them.
    pub(crate) async fn unwaited(&self) {
        self.unwaited.notified().await;
    }

    fn state(&self) -> MutexGuard<'_, BoardState> {
        self.state.lock().unwrap_or_else(|value| value.into_inner())
    }
}

#[derive(Default)]
struct BoardState {
    /// Requests holding a wait slot, whether or not the scheduler answered them yet.
    waiting_total: usize,

    /// Requests waiting for each deployment the scheduler named.
    waiting: HashMap<ModelDeploymentId, usize>,

    /// Wakes in progress by deployment, each with the outcomes its requests watch: one, or more
    /// when a wake that waited for its turn joins one already in progress.
    wakes: HashMap<ModelDeploymentId, Vec<watch::Sender<Option<WakeEnd>>>>,
}

enum Progress {
    /// Waiting for the scheduler to answer the signal.
    Answer(oneshot::Receiver<WakeAnswer>),

    /// Waiting for the named deployment's wake to end.
    Waking(watch::Receiver<Option<WakeEnd>>),

    Ended(WakeEnd),
}

/// One request's place among waiting requests, counted in total from the signal on and against
/// a deployment once the scheduler names it.
struct WaitSlot {
    board: Arc<WakeBoard>,
    deployment_id: Option<ModelDeploymentId>,
}

impl WaitSlot {
    /// Takes a place when fewer than `total` requests wait.
    fn reserve(board: &Arc<WakeBoard>, total: usize) -> Option<Self> {
        let mut state = board.state();
        if state.waiting_total >= total {
            return None;
        }
        state.waiting_total += 1;
        Some(Self {
            board: Arc::clone(board),
            deployment_id: None,
        })
    }

    /// Counts the request against `deployment_id` when fewer than `per_deployment` wait for it.
    fn assign(&mut self, deployment_id: &ModelDeploymentId, per_deployment: usize) -> bool {
        let mut state = self.board.state();
        let waiting = state.waiting.entry(deployment_id.clone()).or_default();
        if *waiting >= per_deployment {
            return false;
        }
        *waiting += 1;
        self.deployment_id = Some(deployment_id.clone());
        true
    }
}

impl Drop for WaitSlot {
    fn drop(&mut self) {
        let mut state = self.board.state();
        state.waiting_total = state.waiting_total.saturating_sub(1);
        if let Some(deployment_id) = &self.deployment_id
            && let Some(waiting) = state.waiting.get_mut(deployment_id)
        {
            *waiting = waiting.saturating_sub(1);
            if *waiting == 0 {
                state.waiting.remove(deployment_id);
                self.board.unwaited.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use dotcore_domain::{clock::VirtualClock, timing::Timing};
    use tokio::sync::mpsc::error::TryRecvError;

    use super::*;
    use crate::serving_state::deployment_id_for_test;

    #[test]
    fn background_signals_never_take_the_room_of_held_requests() {
        let (signals, mut inbox) = wake_channel(
            Arc::new(VirtualClock::starting_at(std::time::UNIX_EPOCH)),
            SchedulingTiming {
                waiting_requests_per_deployment: 1,
                waiting_requests_total: 2,
                ..Timing::test().scheduling
            },
        );
        let background = &mut inbox.receivers.background;

        // Requests served while a primary nobody wakes is down signal nothing.
        for _ in 0..10 {
            signals.wake_in_background(vec![deployment_id_for_test("down")]);
        }
        assert!(matches!(background.try_recv(), Err(TryRecvError::Empty)));

        // Requests served while a primary sleeps fill only the background channel.
        signals.publish_wakeable_for_test(&["sleeping"]);
        for _ in 0..10 {
            signals.wake_in_background(vec![
                deployment_id_for_test("down"),
                deployment_id_for_test("sleeping"),
            ]);
        }
        let held = signals.wake(vec![deployment_id_for_test("other")]);
        assert!(matches!(held.progress, Progress::Answer(_)));
        let signal = inbox.receivers.held.try_recv().expect("held signal");
        assert_eq!(
            (signal.candidates, signal.reply.is_some()),
            (vec![deployment_id_for_test("other")], true)
        );
        let background = &mut inbox.receivers.background;
        for _ in 0..2 {
            let signal = background.try_recv().expect("background signal");
            assert_eq!(
                (signal.candidates, signal.reply.is_some()),
                (vec![deployment_id_for_test("sleeping")], false)
            );
        }
        assert!(matches!(background.try_recv(), Err(TryRecvError::Empty)));

        // Once the primary wakes, its background signals stop.
        let _outcome = inbox.board.begin(&deployment_id_for_test("sleeping"));
        signals.wake_in_background(vec![deployment_id_for_test("sleeping")]);
        assert!(matches!(background.try_recv(), Err(TryRecvError::Empty)));
    }
}
