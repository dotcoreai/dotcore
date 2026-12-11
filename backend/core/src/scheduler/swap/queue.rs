//! The swap of each node, one at a time, and the wakes waiting for their turn.
//!
//! A wake of a swap group member waits for its node's turn, then is planned against the node's
//! memory as it is then. Its swap closes the members to pause, lets their admitted requests
//! finish, pauses each, and resumes the member once all of them stopped; a refused or failed pause
//! never holds it. The swap ends when that wake ends, or at its earliest held request's deadline
//! before the resume. Every member a swap closed is reopened when it ends, before the next wake on
//! its node starts, and a member closed by a running swap is woken only after it.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::Duration,
};

use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::model::v1::ModelDeploymentDesiredState;
use tokio::{sync::watch, time::Instant};
use tracing::{debug, info, warn};

use super::plan::{GroupMember, MemberRole, Recency, WakePlan, plan};
use crate::{
    scheduler::{
        CapacitySnapshot, SchedulerCapacity, lifecycle::DeploymentState, policy::SchedulingPolicy,
    },
    serving_state::{
        activity::{ActivityTracker, CloseOwner},
        wake::{WakeBoard, WakeEnd},
    },
};

/// The swap running on each node and the wakes waiting there, in arrival order.
#[derive(Default)]
pub(in crate::scheduler) struct SwapQueues {
    nodes: BTreeMap<String, NodeQueue>,

    /// Members with a swap's pause request in flight. Their close is released only once the
    /// pause settles, even when their swap ended meanwhile, so a pause never cuts off a request.
    pausing: BTreeSet<ModelDeploymentId>,
}

/// What a swap's next step reads, taken once per decision.
pub(in crate::scheduler) struct SwapContext<'a> {
    pub(in crate::scheduler) activity: &'a ActivityTracker,
    pub(in crate::scheduler) wakes: &'a WakeBoard,
    pub(in crate::scheduler) capacity: &'a dyn SchedulerCapacity,
    pub(in crate::scheduler) policy: &'a SchedulingPolicy,
    pub(in crate::scheduler) states: &'a BTreeMap<ModelDeploymentId, DeploymentState>,

    /// Deployments with a pause request in flight, for an idle pause or a swap.
    pub(in crate::scheduler) pausing: &'a BTreeSet<ModelDeploymentId>,
    pub(in crate::scheduler) now: Instant,

    /// How long a request waits for a wake; a resumed member slower than this is logged.
    pub(in crate::scheduler) wait_limit: Duration,
}

/// A lifecycle request a swap needs the decision task to make.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::scheduler) enum SwapAction {
    /// Pause a drained member.
    Pause(ModelDeploymentId),

    /// Resume the member every pause made room for.
    Resume(ModelDeploymentId),
}

impl SwapQueues {
    /// Whether no swap runs, no wake waits and no woken member waits for its requests' admission.
    pub(in crate::scheduler) fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The node whose running swap closed `deployment_id`.
    pub(in crate::scheduler) fn closing_node(
        &self,
        deployment_id: &ModelDeploymentId,
    ) -> Option<String> {
        self.nodes
            .iter()
            .find(|(_, queue)| {
                queue
                    .active
                    .as_ref()
                    .is_some_and(|swap| swap.members.contains_key(deployment_id))
            })
            .map(|(node, _)| node.clone())
    }

    /// Whether a running swap still makes room for `deployment_id`, before its resume.
    pub(in crate::scheduler) fn awaits_resume(&self, deployment_id: &ModelDeploymentId) -> bool {
        self.active(deployment_id)
            .is_some_and(|swap| swap.resumed_at.is_none())
    }

    /// Whether a wake of `deployment_id` waits for its node's turn.
    pub(in crate::scheduler) fn is_queued(&self, deployment_id: &ModelDeploymentId) -> bool {
        self.nodes.values().any(|queue| {
            queue
                .waiting
                .iter()
                .any(|wake| wake.deployment_id == *deployment_id)
        })
    }

    /// Whether `deployment_id` takes part in a swap or waits for one, so no idle pause touches
    /// it.
    pub(in crate::scheduler) fn involves(&self, deployment_id: &ModelDeploymentId) -> bool {
        self.closing_node(deployment_id).is_some()
            || self.active(deployment_id).is_some()
            || self.is_queued(deployment_id)
    }

    /// Whether a swap asked for the pause of `deployment_id` now in flight.
    pub(in crate::scheduler) fn owns_pause(&self, deployment_id: &ModelDeploymentId) -> bool {
        self.pausing.contains(deployment_id)
    }

    /// Queues a wake of `deployment_id` for `node`'s turn, or joins the one already waiting, and
    /// returns the outcome its requests watch. A wake no request waits for (`held` false) waits
    /// until `deadline`; one with held requests until the earliest of theirs.
    pub(in crate::scheduler) fn enqueue(
        &mut self,
        node: &str,
        deployment_id: &ModelDeploymentId,
        deadline: Instant,
        held: bool,
    ) -> watch::Receiver<Option<WakeEnd>> {
        let waiting = self
            .nodes
            .values_mut()
            .flat_map(|queue| queue.waiting.iter_mut())
            .find(|wake| wake.deployment_id == *deployment_id);
        if let Some(wake) = waiting {
            wake.deadlines.join(deadline, held);
            return wake.outcome.subscribe();
        }
        let mut deadlines = Deadlines::default();
        deadlines.join(deadline, held);
        let wake = QueuedWake {
            deployment_id: deployment_id.clone(),
            outcome: watch::Sender::new(None),
            deadlines,
        };
        let outcome = wake.outcome.subscribe();
        let queue = self.nodes.entry(node.to_owned()).or_default();
        info!(
            event_kind = "scheduler_wake_queued",
            deployment_id = deployment_id.as_str(),
            node_id = node,
            ahead = queue.waiting.len() + usize::from(queue.active.is_some()),
            held,
            "swap group member wake waits for its node's turn"
        );
        queue.waiting.push_back(wake);
        outcome
    }

    /// Counts one more request on the wake a running swap makes room for, so its deadline
    /// follows the earliest held request.
    pub(in crate::scheduler) fn join(
        &mut self,
        deployment_id: &ModelDeploymentId,
        deadline: Instant,
        held: bool,
    ) {
        if let Some(swap) = self
            .nodes
            .values_mut()
            .filter_map(|queue| queue.active.as_mut())
            .find(|swap| swap.deployment_id == *deployment_id && swap.resumed_at.is_none())
        {
            swap.deadlines.join(deadline, held);
        }
    }

    /// The candidate a wake picks among `wakeable` ones, in fallback order: the first, unless a
    /// later one in its swap group, sharing its memory, already wakes or waits for its turn, so
    /// waking the first would only pause it again.
    pub(in crate::scheduler) fn preferred<'c>(
        &self,
        wakeable: &[&'c ModelDeploymentId],
        policy: &SchedulingPolicy,
        wakes: &WakeBoard,
        snapshot: Option<&dyn CapacitySnapshot>,
    ) -> Option<&'c ModelDeploymentId> {
        let first = *wakeable.first()?;
        let underway = |deployment_id: &ModelDeploymentId| {
            wakes.is_waking(deployment_id) || self.is_queued(deployment_id)
        };
        let (Some(group), Some(snapshot)) = (policy.swap_group(first), snapshot) else {
            return Some(first);
        };
        let Some(pools) = snapshot.drawn_pools(first).filter(|_| !underway(first)) else {
            return Some(first);
        };
        let preferred = wakeable[1..].iter().copied().find(|candidate| {
            underway(candidate)
                && policy.swap_group(candidate) == Some(group)
                && snapshot
                    .drawn_pools(candidate)
                    .is_some_and(|other| other.shares(&pools))
        });
        Some(preferred.unwrap_or(first))
    }

    /// Applies a settled swap pause of `deployment_id`. An accepted one waits for the member to
    /// stop; a refused one ends the wait for it and reopens it, as does any pause whose swap
    /// already ended.
    pub(in crate::scheduler) fn pause_settled(
        &mut self,
        deployment_id: &ModelDeploymentId,
        accepted: bool,
        activity: &ActivityTracker,
    ) {
        self.pausing.remove(deployment_id);
        let phase = self
            .nodes
            .values_mut()
            .filter_map(|queue| queue.active.as_mut())
            .find_map(|swap| swap.members.get_mut(deployment_id))
            .filter(|phase| **phase == MemberPhase::Pausing);
        match (phase, accepted) {
            (Some(phase), true) => *phase = MemberPhase::Stopping,
            (Some(phase), false) => {
                *phase = MemberPhase::Done;
                activity.reopen(deployment_id, CloseOwner::Swap);
            }
            (None, _) => activity.reopen(deployment_id, CloseOwner::Swap),
        }
    }

    /// Moves every swap as far as it can go now: drops waiting wakes no request waits for any
    /// more, pauses drained members, resumes members whose room is made, ends finished swaps and
    /// starts the next wake on their node once the requests the last one held were admitted.
    /// Returns the lifecycle requests to make.
    pub(in crate::scheduler) fn advance(&mut self, context: &SwapContext<'_>) -> Vec<SwapAction> {
        let mut actions = Vec::new();
        let queued = self
            .nodes
            .values()
            .flat_map(|queue| queue.waiting.iter().map(|wake| wake.deployment_id.clone()))
            .collect::<BTreeSet<_>>();
        for (node, queue) in &mut self.nodes {
            queue
                .waiting
                .retain(|wake| wake.is_live(context.now) || wake.drop_expired(node));
            loop {
                if let Some(swap) = &mut queue.active {
                    let Some(end) = swap.advance(context, &mut self.pausing, &mut actions) else {
                        break;
                    };
                    let swap = queue.active.take().expect("running swap");
                    queue.admitting = Some(swap.deployment_id.clone());
                    swap.finish(end, node, context.activity, &self.pausing);
                }
                // A member just woken keeps the node until the router admitted the requests it
                // held, so the next swap never closes it before it served them.
                if queue
                    .admitting
                    .as_ref()
                    .is_some_and(|member| context.wakes.waiting(member) > 0)
                {
                    break;
                }
                queue.admitting = None;
                let Some(wake) = queue.waiting.pop_front() else {
                    break;
                };
                queue.active = start(wake, node, context, &queued);
            }
        }
        self.nodes.retain(|_, queue| {
            queue.active.is_some() || !queue.waiting.is_empty() || queue.admitting.is_some()
        });
        actions
    }

    /// When the earliest running swap or waiting wake reaches its deadline.
    pub(in crate::scheduler) fn next_deadline(&self) -> Option<Instant> {
        let running = self
            .nodes
            .values()
            .filter_map(|queue| queue.active.as_ref())
            .filter(|swap| swap.resumed_at.is_none())
            .map(|swap| swap.deadlines.swap_deadline());
        let waiting = self
            .nodes
            .values()
            .flat_map(|queue| queue.waiting.iter())
            .map(|wake| wake.deadlines.swap_deadline());
        running.chain(waiting).flatten().min()
    }

    /// The running swap that makes room for `deployment_id`.
    fn active(&self, deployment_id: &ModelDeploymentId) -> Option<&Swap> {
        self.nodes
            .values()
            .filter_map(|queue| queue.active.as_ref())
            .find(|swap| swap.deployment_id == *deployment_id)
    }
}

/// One node's running swap and the wakes waiting for their turn.
#[derive(Default)]
struct NodeQueue {
    active: Option<Swap>,
    waiting: VecDeque<QueuedWake>,

    /// The member of the last swap, while requests it held wait for their admission.
    admitting: Option<ModelDeploymentId>,
}

/// A wake waiting for its node's turn, with the outcome its held requests watch. It is not
/// waking yet, so no plan treats it as one.
struct QueuedWake {
    deployment_id: ModelDeploymentId,
    outcome: watch::Sender<Option<WakeEnd>>,
    deadlines: Deadlines,
}

impl QueuedWake {
    /// Whether a request still waits for the wake: a held one, or a background wake before its
    /// deadline.
    fn is_live(&self, now: Instant) -> bool {
        let waited = self.outcome.receiver_count() > 0 || self.deadlines.background.is_some();
        waited
            && self
                .deadlines
                .swap_deadline()
                .is_none_or(|deadline| deadline > now)
    }

    /// Ends a wake no request waits for any more; always false, for use in a retain.
    fn drop_expired(&self, node: &str) -> bool {
        self.outcome.send_replace(Some(WakeEnd::WaitLimit));
        debug!(
            event_kind = "scheduler_wake_dropped",
            deployment_id = self.deployment_id.as_str(),
            node_id = node,
            "waiting wake dropped: no request waits for it any more"
        );
        false
    }
}

/// The deadlines of the requests on one wake.
#[derive(Clone, Copy, Debug, Default)]
struct Deadlines {
    /// The earliest held request's.
    held: Option<Instant>,

    /// The earliest background signal's wait limit.
    background: Option<Instant>,
}

impl Deadlines {
    fn join(&mut self, deadline: Instant, held: bool) {
        let earliest = if held {
            &mut self.held
        } else {
            &mut self.background
        };
        *earliest = Some(earliest.map_or(deadline, |earliest| earliest.min(deadline)));
    }

    /// When a swap for these requests gives up: the earliest held request's deadline, or the
    /// wait limit of a background wake.
    fn swap_deadline(&self) -> Option<Instant> {
        self.held.or(self.background)
    }
}

/// The swap running on one node: the member it makes room for, the members it closed and how
/// far each is from stopped.
struct Swap {
    deployment_id: ModelDeploymentId,
    members: BTreeMap<ModelDeploymentId, MemberPhase>,

    /// Members already pausing, counted as released; the resume waits for them too.
    releasing: BTreeSet<ModelDeploymentId>,
    deadlines: Deadlines,

    /// When the member's resume was asked for; the swap then lasts until its wake ends.
    resumed_at: Option<Instant>,

    /// Whether the member was logged as still waking past the wait limit after its resume.
    slow_logged: bool,
}

/// How far one member a swap closed is from stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MemberPhase {
    /// Closed, with admitted requests still in flight.
    Draining,

    /// Its pause request is in flight.
    Pausing,

    /// Its pause was accepted; it hasn't reported paused yet.
    Stopping,

    /// Paused, failed, gone, or its pause was refused.
    Done,
}

/// Why a swap ended.
#[derive(Clone, Debug)]
enum SwapEnd {
    /// The wake it made room for ended: ready, failed, refused or withdrawn.
    WakeEnded,

    /// The member it made room for was torn down first.
    Withdrawn,

    /// Its earliest held request's deadline passed before the resume, with the members whose
    /// memory it still waited for.
    Deadline { blocking: Vec<ModelDeploymentId> },

    /// The member it made room for needed none any more: it was resumed by hand or left its
    /// swap group.
    Unneeded,
}

impl Swap {
    /// Moves the swap one step; returns how it ended once it did.
    fn advance(
        &mut self,
        context: &SwapContext<'_>,
        pausing: &mut BTreeSet<ModelDeploymentId>,
        actions: &mut Vec<SwapAction>,
    ) -> Option<SwapEnd> {
        if let Some(resumed_at) = self.resumed_at {
            if !context.wakes.is_waking(&self.deployment_id) {
                return Some(SwapEnd::WakeEnded);
            }
            // The node's next wake waits for this one, so a member that never gets ready is shown.
            if !self.slow_logged && context.now >= resumed_at + context.wait_limit {
                self.slow_logged = true;
                warn!(
                    event_kind = "scheduler_swap_resume_slow",
                    deployment_id = self.deployment_id.as_str(),
                    "resumed swap group member isn't ready past the wait limit; its node's next \
                     wake waits for it"
                );
            }
            return None;
        }
        if gone(context.states.get(&self.deployment_id)) {
            context.wakes.end(&self.deployment_id, WakeEnd::Withdrawn);
            return Some(SwapEnd::Withdrawn);
        }
        if self
            .deadlines
            .swap_deadline()
            .is_some_and(|deadline| deadline <= context.now)
        {
            context.wakes.end(&self.deployment_id, WakeEnd::WaitLimit);
            return Some(SwapEnd::Deadline {
                blocking: self.blocking(context),
            });
        }
        if let Some(end) = self.stop_making_room(context, actions) {
            return Some(end);
        }

        for (member, phase) in &mut self.members {
            let state = context.states.get(member);
            match phase {
                MemberPhase::Draining if stopped(state) => *phase = MemberPhase::Done,
                MemberPhase::Draining if context.activity.activity(member).in_flight == 0 => {
                    pausing.insert(member.clone());
                    actions.push(SwapAction::Pause(member.clone()));
                    *phase = MemberPhase::Pausing;
                }
                // A member resumed by hand meanwhile won't stop; the wake goes on.
                MemberPhase::Stopping if stopped(state) || running_by_intent(state) => {
                    *phase = MemberPhase::Done;
                }
                _ => {}
            }
        }
        let members_stopped = self
            .members
            .values()
            .all(|phase| *phase == MemberPhase::Done);
        let released = self
            .releasing
            .iter()
            .all(|member| released(member, context));
        if members_stopped && released {
            self.resumed_at = Some(context.now);
            info!(
                event_kind = "scheduler_swap_resuming",
                deployment_id = self.deployment_id.as_str(),
                "swap group members stopped; the requested member resumes"
            );
            actions.push(SwapAction::Resume(self.deployment_id.clone()));
        }
        None
    }

    /// The members whose memory the swap still waits for: closed ones not stopped yet, and
    /// pausing ones not released yet.
    fn blocking(&self, context: &SwapContext<'_>) -> Vec<ModelDeploymentId> {
        let closed = self
            .members
            .iter()
            .filter(|(_, phase)| **phase != MemberPhase::Done)
            .map(|(member, _)| member);
        let pausing = self
            .releasing
            .iter()
            .filter(|member| !released(member, context));
        closed.chain(pausing).cloned().collect()
    }

    /// Ends the swap once the requested member needs no room: it was resumed by hand, or it left
    /// its swap group and then wakes as any other deployment. Members that left the group stop
    /// draining and are reopened.
    fn stop_making_room(
        &mut self,
        context: &SwapContext<'_>,
        actions: &mut Vec<SwapAction>,
    ) -> Option<SwapEnd> {
        let group = context.policy.swap_group(&self.deployment_id);
        self.members.retain(|member, phase| {
            let left = group.is_none_or(|group| context.policy.swap_group(member) != Some(group));
            let reopened = left && *phase == MemberPhase::Draining;
            if reopened {
                context.activity.reopen(member, CloseOwner::Swap);
            }
            !reopened
        });

        // A member whose pause is in flight still stops, so only an open one runs by hand.
        let resumed_by_hand = running_by_intent(context.states.get(&self.deployment_id))
            && !context.pausing.contains(&self.deployment_id)
            && !context.activity.activity(&self.deployment_id).is_closed();
        if resumed_by_hand {
            return Some(SwapEnd::Unneeded);
        }
        if group.is_none() {
            actions.push(SwapAction::Resume(self.deployment_id.clone()));
            return Some(SwapEnd::Unneeded);
        }
        None
    }

    /// Reopens every member the swap closed, except those whose pause is still in flight, which
    /// reopen once it settles.
    fn finish(
        self,
        end: SwapEnd,
        node: &str,
        activity: &ActivityTracker,
        pausing: &BTreeSet<ModelDeploymentId>,
    ) {
        for member in self.members.keys() {
            if !pausing.contains(member) {
                activity.reopen(member, CloseOwner::Swap);
            }
        }
        let (outcome, blocking) = match end {
            SwapEnd::WakeEnded => ("wake_ended", Vec::new()),
            SwapEnd::Withdrawn => ("withdrawn", Vec::new()),
            SwapEnd::Deadline { blocking } => ("deadline", blocking),
            SwapEnd::Unneeded => ("unneeded", Vec::new()),
        };
        info!(
            event_kind = "scheduler_swap_ended",
            deployment_id = self.deployment_id.as_str(),
            node_id = node,
            outcome,
            blocking = ?blocking.iter().map(ModelDeploymentId::as_str).collect::<Vec<_>>(),
            "swap ended; the members it closed are open again"
        );
    }
}

/// Starts the turn of `wake` on `node`: answers it at once when its member is gone or ready, and
/// otherwise plans it, closes the members to pause and starts its swap.
fn start(
    wake: QueuedWake,
    node: &str,
    context: &SwapContext<'_>,
    queued: &BTreeSet<ModelDeploymentId>,
) -> Option<Swap> {
    let deployment_id = wake.deployment_id.clone();
    let state = context.states.get(&deployment_id);
    if gone(state) {
        wake.outcome.send_replace(Some(WakeEnd::Withdrawn));
        return None;
    }
    let activity = context.activity.activity(&deployment_id);
    // A member whose pause is in flight still stops, so it wakes as a paused one: its resume
    // follows that pause.
    let paused = !running_by_intent(state)
        || context.pausing.contains(&deployment_id)
        || activity.is_closed();
    if !paused && activity.ready_since.is_some() {
        wake.outcome.send_replace(Some(WakeEnd::Ready));
        return None;
    }

    // A member running by intent, such as one resumed by hand, needs no room: its wake follows it.
    let plan = if paused {
        let held = wake.deadlines.held.is_some();
        let Some(plan) = plan_wake(&deployment_id, context, queued, held) else {
            wake.outcome.send_replace(Some(WakeEnd::WaitLimit));
            return None;
        };
        plan
    } else {
        WakePlan::default()
    };
    let mut members = BTreeMap::new();
    for member in plan.pause {
        match context.activity.close(&member, CloseOwner::Swap) {
            Ok(()) => {
                members.insert(member, MemberPhase::Draining);
            }
            Err(refusal) => debug!(
                event_kind = "scheduler_swap_member_skipped",
                deployment_id = member.as_str(),
                reason = %refusal,
                "swap group member can't be closed to requests; it isn't paused"
            ),
        }
    }
    info!(
        event_kind = "scheduler_swap_started",
        deployment_id = deployment_id.as_str(),
        node_id = node,
        pausing = ?members.keys().map(ModelDeploymentId::as_str).collect::<Vec<_>>(),
        releasing = ?plan.releasing.iter().map(ModelDeploymentId::as_str).collect::<Vec<_>>(),
        "swap group member wake started"
    );
    context.wakes.adopt(&deployment_id, wake.outcome);
    Some(Swap {
        deployment_id,
        members,
        releasing: plan.releasing.into_iter().collect(),
        deadlines: wake.deadlines,
        resumed_at: (!paused).then_some(context.now),
        slow_logged: false,
    })
}

/// Plans the wake of `deployment_id` from one snapshot of its node's memory. When the snapshot
/// can't be read, a held wake pauses no one and a background wake, which nobody waits for, is
/// skipped (none).
fn plan_wake(
    deployment_id: &ModelDeploymentId,
    context: &SwapContext<'_>,
    queued: &BTreeSet<ModelDeploymentId>,
    held: bool,
) -> Option<WakePlan> {
    match context.capacity.node_snapshot(deployment_id) {
        Ok(Some(snapshot)) => Some(plan(
            deployment_id,
            &group_members(deployment_id, context, queued),
            snapshot.as_ref(),
        )),
        Ok(None) => {
            warn!(
                event_kind = "scheduler_swap_capacity_unknown",
                deployment_id = deployment_id.as_str(),
                reason = "not_placed",
                "swap group member wake can't measure memory: its node is unknown"
            );
            // A background wake could resume next to running members it can't measure; a
            // later signal retries it.
            held.then(WakePlan::default)
        }
        Err(error) => {
            warn!(
                event_kind = "scheduler_swap_capacity_unknown",
                deployment_id = deployment_id.as_str(),
                reason = "capacity_unreadable",
                error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
                "swap group member wake can't measure memory: memory capacity can't be read"
            );
            held.then(WakePlan::default)
        }
    }
}

/// The other members of `deployment_id`'s swap group, with what a plan may do with each.
fn group_members(
    deployment_id: &ModelDeploymentId,
    context: &SwapContext<'_>,
    queued: &BTreeSet<ModelDeploymentId>,
) -> Vec<GroupMember> {
    let Some(group) = context.policy.swap_group(deployment_id) else {
        return Vec::new();
    };
    context
        .policy
        .swap_group_members(group)
        .filter(|member| *member != deployment_id)
        .map(|member| GroupMember {
            deployment_id: member.clone(),
            role: role(member, context, queued),
        })
        .collect()
}

/// What a plan may do with `deployment_id`. Requests are held only on a wake in progress or
/// waiting for its turn, so those keep it; requests whose wake already ended are being served.
fn role(
    deployment_id: &ModelDeploymentId,
    context: &SwapContext<'_>,
    queued: &BTreeSet<ModelDeploymentId>,
) -> MemberRole {
    if context.wakes.is_waking(deployment_id) || queued.contains(deployment_id) {
        return MemberRole::Kept;
    }
    let activity = context.activity.activity(deployment_id);
    if context.pausing.contains(deployment_id)
        || activity.closed_by.contains(&CloseOwner::IdlePause)
    {
        return MemberRole::Releasing;
    }
    if activity.ready_since.is_some()
        && !activity.is_closed()
        && running_by_intent(context.states.get(deployment_id))
    {
        return MemberRole::Running(Recency {
            in_flight: activity.in_flight,
            last_finished: activity.last_finished,
            ready_since: activity.ready_since,
        });
    }
    MemberRole::Kept
}

/// Whether a pausing member no longer holds memory the swap waits for: stopped, or resumed by
/// hand once its pause settled.
fn released(member: &ModelDeploymentId, context: &SwapContext<'_>) -> bool {
    let state = context.states.get(member);
    stopped(state) || (!context.pausing.contains(member) && running_by_intent(state))
}

/// Whether a deployment no longer holds memory a swap waits for: its node confirmed its process
/// stopped, or its removal, which ends the deployment. A confirmation stays true when the node
/// goes silent.
fn stopped(state: Option<&DeploymentState>) -> bool {
    state.is_none_or(|state| state.stopped)
}

/// Whether a deployment is torn down or no longer exists.
fn gone(state: Option<&DeploymentState>) -> bool {
    state.is_none_or(|state| state.desired == ModelDeploymentDesiredState::Teardown)
}

fn running_by_intent(state: Option<&DeploymentState>) -> bool {
    state.is_some_and(|state| state.desired == ModelDeploymentDesiredState::Present)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, time::Duration};

    use dotcore_domain::{
        test_support::tracing::{Record, capture_records_async},
        timing::Timing,
    };
    use dotcore_proto::dotcore::{
        model::v1::ModelDeploymentStatus,
        scheduling::v1::{DeleteSchedulingRuleRequest, SchedulingRuleMemberStatus},
    };

    use super::*;
    use crate::serving_state::deployment_id_for_test;
    use crate::{
        capacity::{DrawnPools, PoolIdentity},
        scheduler::{
            ModelScheduler,
            test_support::{
                PROGRESS_DEADLINE, SchedulerFixture, candidates, idle_rule_request, join,
                swap_group_request, until, until_member, wait_in_background,
            },
        },
    };

    const GIB: u64 = 1 << 30;

    #[tokio::test]
    async fn least_recently_used_members_pause_until_the_woken_one_fits() {
        let fixture = on_one_gpu(1, &[("wanted", 4)], &[("a", 2), ("b", 2), ("used", 2)]);
        let started = fixture.now();
        drop(
            fixture
                .activity
                .claim_for_test(&deployment_id_for_test("used")),
        );
        let scheduler = group(&fixture, &["wanted", "a", "b", "used"]);
        let _task = scheduler.start();

        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));

        // Never used and ready together: identity breaks the tie.
        assert_eq!(
            fixture.lifecycle.until_resumes(1).await,
            [("wanted".to_owned(), started)]
        );
        assert_eq!(
            fixture.lifecycle.pauses(),
            [("a".to_owned(), started), ("b".to_owned(), started)]
        );
        fixture.ready(&["used", "wanted"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
        assert_eq!(
            fixture.lifecycle.desired("used"),
            Some(ModelDeploymentDesiredState::Present)
        );
        until("the swap reopens the members it closed", || {
            !["a", "b"].iter().any(|member| {
                fixture
                    .activity
                    .activity(&deployment_id_for_test(member))
                    .is_closed()
            })
        })
        .await;
    }

    #[tokio::test]
    async fn the_resume_follows_a_paused_report_without_waiting_for_the_recheck() {
        let fixture = on_one_gpu(0, &[("wanted", 4)], &[("running", 4)]);
        fixture.lifecycle.report_paused(false);
        let started = fixture.now();
        let scheduler = group(&fixture, &["wanted", "running"]);
        let _task = scheduler.start();

        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
        assert_eq!(
            fixture.lifecycle.until_pauses(1).await,
            [("running".to_owned(), started)]
        );
        assert_eq!(
            until_member(&scheduler, "wanted", |member| member.waking).await,
            status(&deployment_id_for_test("wanted"), true, true, 1)
        );
        assert_eq!(fixture.lifecycle.resumes(), []);

        fixture
            .lifecycle
            .set_status("running", ModelDeploymentStatus::Paused);

        assert_eq!(
            fixture.lifecycle.until_resumes(1).await,
            [("wanted".to_owned(), started)]
        );
        fixture.ready(&["wanted"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
    }

    #[tokio::test]
    async fn a_busy_member_drains_and_pauses_last() {
        let fixture = on_one_gpu(0, &[("wanted", 4)], &[("busy", 4), ("idle", 2)]);
        let started = fixture.now();
        let request = fixture
            .activity
            .claim_for_test(&deployment_id_for_test("busy"));
        fixture.clock.advance(Duration::from_secs(5));
        drop(
            fixture
                .activity
                .claim_for_test(&deployment_id_for_test("idle")),
        );
        let scheduler = group(&fixture, &["wanted", "busy", "idle"]);
        let _task = scheduler.start();

        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
        assert_eq!(
            fixture.lifecycle.until_pauses(1).await,
            [("idle".to_owned(), started + Duration::from_secs(5))]
        );
        assert_eq!(
            until_member(&scheduler, "busy", |member| member.draining).await,
            SchedulingRuleMemberStatus {
                draining: true,
                ..status(&deployment_id_for_test("busy"), false, false, 0)
            }
        );
        assert_eq!(fixture.lifecycle.pauses().len(), 1);

        drop(request);

        assert_eq!(fixture.lifecycle.until_pauses(2).await[1].0, "busy");
        assert_eq!(fixture.lifecycle.until_resumes(1).await[0].0, "wanted");
        fixture.ready(&["wanted"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
    }

    #[tokio::test]
    async fn when_nothing_fits_every_sharing_member_pauses_and_the_wake_goes_on() {
        let fixture = SchedulerFixture::new(&["wanted", "a", "b", "elsewhere"]);
        fixture.lifecycle.report_paused(true);
        place(&fixture, "node-1", 0, &[("wanted", 64), ("a", 2), ("b", 2)]);
        place(&fixture, "node-2", 0, &[("elsewhere", 2)]);
        fixture
            .lifecycle
            .set_all(["wanted"], ModelDeploymentDesiredState::Paused);
        fixture.ready(&["a", "b", "elsewhere"]);
        let scheduler = group(&fixture, &["wanted", "a", "b", "elsewhere"]);
        let _task = scheduler.start();

        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));

        assert_eq!(fixture.lifecycle.until_resumes(1).await[0].0, "wanted");
        assert_eq!(names(fixture.lifecycle.pauses()), ["a", "b"]);
        assert!(
            !fixture
                .activity
                .activity(&deployment_id_for_test("elsewhere"))
                .is_closed()
        );
        fixture.ready(&["elsewhere", "wanted"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
    }

    #[tokio::test]
    async fn two_wakes_on_one_node_run_in_order_and_the_second_is_planned_at_its_turn() {
        let fixture = on_one_gpu(0, &[("first", 4), ("second", 4)], &[("running", 4)]);
        let scheduler = group(&fixture, &["first", "second", "running"]);
        let _task = scheduler.start();

        let first = wait_in_background(fixture.signals.wake(candidates(&["first"])));
        assert_eq!(fixture.lifecycle.until_resumes(1).await[0].0, "first");
        let second = wait_in_background(fixture.signals.wake(candidates(&["second"])));
        assert_eq!(
            until_member(&scheduler, "second", |member| member.waiting_requests == 1).await,
            status(&deployment_id_for_test("second"), true, false, 1)
        );
        assert_eq!(names(fixture.lifecycle.pauses()), ["running"]);

        // The first wake ends; the second, planned now, pauses the member just woken.
        fixture.ready(&["first"]);
        assert_eq!(join(first).await, WakeEnd::Ready);

        assert_eq!(
            names(fixture.lifecycle.until_resumes(2).await),
            ["first", "second"]
        );
        assert_eq!(names(fixture.lifecycle.pauses()), ["running", "first"]);
        fixture.ready(&["second"]);
        assert_eq!(join(second).await, WakeEnd::Ready);
    }

    #[tokio::test]
    async fn a_candidate_already_waking_is_preferred_over_one_whose_wake_would_pause_it() {
        let fixture = on_one_gpu(0, &[("waking", 4), ("other", 4)], &[("running", 4)]);
        let scheduler = group(&fixture, &["waking", "other", "running"]);
        let _task = scheduler.start();
        let first = wait_in_background(fixture.signals.wake(candidates(&["waking"])));
        assert_eq!(fixture.lifecycle.until_resumes(1).await[0].0, "waking");

        let second = wait_in_background(fixture.signals.wake(candidates(&["other", "waking"])));
        assert_eq!(
            until_member(&scheduler, "waking", |member| member.waiting_requests == 2).await,
            status(&deployment_id_for_test("waking"), false, true, 2)
        );

        fixture.ready(&["waking"]);
        assert_eq!(join(first).await, WakeEnd::Ready);
        assert_eq!(join(second).await, WakeEnd::Ready);
        assert_eq!(names(fixture.lifecycle.resumes()), ["waking"]);
        assert_eq!(names(fixture.lifecycle.pauses()), ["running"]);
    }

    #[tokio::test]
    async fn a_request_for_a_draining_member_wakes_it_after_the_swap_never_beside_it() {
        let fixture = on_one_gpu(0, &[("wanted", 4)], &[("draining", 4)]);
        let request = fixture
            .activity
            .claim_for_test(&deployment_id_for_test("draining"));
        let scheduler = group(&fixture, &["wanted", "draining"]);
        let mut wakeable = fixture.signals.wakeable();
        let _task = scheduler.start();
        let wanted = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
        until_member(&scheduler, "draining", |member| member.draining).await;
        until_wakeable(&mut wakeable, &["draining", "wanted"]).await;

        let held = wait_in_background(fixture.signals.wake(candidates(&["draining"])));
        assert_eq!(
            until_member(&scheduler, "draining", |member| member.waiting_requests
                == 1)
            .await,
            SchedulingRuleMemberStatus {
                draining: true,
                ..status(&deployment_id_for_test("draining"), false, false, 1)
            }
        );

        // The swap goes on: the draining member pauses and the wanted one wakes.
        drop(request);
        assert_eq!(fixture.lifecycle.until_resumes(1).await[0].0, "wanted");
        fixture.ready(&["wanted"]);
        assert_eq!(join(wanted).await, WakeEnd::Ready);

        // Then its own wake makes room in turn.
        assert_eq!(
            names(fixture.lifecycle.until_resumes(2).await),
            ["wanted", "draining"]
        );
        assert_eq!(names(fixture.lifecycle.pauses()), ["draining", "wanted"]);
        assert_eq!(
            fixture.lifecycle.desired("wanted"),
            Some(ModelDeploymentDesiredState::Paused)
        );
        fixture.ready(&["draining"]);
        assert_eq!(join(held).await, WakeEnd::Ready);
    }

    #[tokio::test]
    async fn a_waiting_wake_whose_requests_all_ended_pauses_nothing() {
        let fixture = on_one_gpu(0, &[("first", 4), ("dropped", 4)], &[("busy", 4)]);
        let recheck = Timing::test().scheduling.recheck_interval;
        let request = fixture
            .activity
            .claim_for_test(&deployment_id_for_test("busy"));
        let scheduler = group(&fixture, &["first", "dropped", "busy"]);
        let _task = scheduler.start();
        let first = wait_in_background(fixture.signals.wake(candidates(&["first"])));
        until_member(&scheduler, "busy", |member| member.draining).await;
        let dropped = wait_in_background(fixture.signals.wake(candidates(&["dropped"])));
        until_member(&scheduler, "dropped", |member| member.waiting_requests == 1).await;
        dropped.abort();
        until_member(&scheduler, "dropped", |member| member.waiting_requests == 0).await;

        drop(request);
        assert_eq!(fixture.lifecycle.until_resumes(1).await[0].0, "first");
        fixture.ready(&["first"]);
        assert_eq!(join(first).await, WakeEnd::Ready);
        fixture.clock.advance_to_next_wake_within(recheck).await;
        // The next wait shows the decision at the recheck is complete.
        fixture.clock.next_wake().await;

        assert_eq!(names(fixture.lifecycle.pauses()), ["busy"]);
        assert_eq!(names(fixture.lifecycle.resumes()), ["first"]);
        assert!(
            !fixture
                .activity
                .activity(&deployment_id_for_test("first"))
                .is_closed()
        );
    }

    #[tokio::test]
    async fn the_deadline_reopens_members_not_yet_paused_and_answers_not_ready() {
        let fixture = on_one_gpu(0, &[("wanted", 4)], &[("busy", 2), ("idle", 2)]);
        let recheck = Timing::test().scheduling.recheck_interval;
        let request = fixture
            .activity
            .claim_for_test(&deployment_id_for_test("busy"));
        let scheduler = group(&fixture, &["wanted", "busy", "idle"]);
        let _task = scheduler.start();
        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
        assert_eq!(names(fixture.lifecycle.until_pauses(1).await), ["idle"]);
        until_member(&scheduler, "busy", |member| member.draining).await;

        fixture.clock.advance(Timing::test().scheduling.wait_limit);

        assert_eq!(join(waiter).await, WakeEnd::WaitLimit);
        until("the swap reopens the member still draining", || {
            !fixture
                .activity
                .activity(&deployment_id_for_test("busy"))
                .is_closed()
        })
        .await;
        assert_eq!(
            until_member(&scheduler, "wanted", |member| !member.waking).await,
            status(&deployment_id_for_test("wanted"), true, false, 0)
        );
        drop(request);
        fixture.clock.advance_to_next_wake_within(recheck).await;
        fixture.clock.next_wake().await;
        assert_eq!(names(fixture.lifecycle.pauses()), ["idle"]);
        assert_eq!(fixture.lifecycle.resumes(), []);
        assert_eq!(
            fixture.lifecycle.desired("busy"),
            Some(ModelDeploymentDesiredState::Present)
        );
    }

    #[tokio::test]
    async fn a_refused_pause_never_holds_the_swap() {
        let fixture = on_one_gpu(0, &[("wanted", 4)], &[("running", 4)]);
        let started = fixture.now();
        fixture.lifecycle.refuse_pauses(true);
        let scheduler = group(&fixture, &["wanted", "running"]);
        let _task = scheduler.start();

        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));

        assert_eq!(
            fixture.lifecycle.until_resumes(1).await,
            [("wanted".to_owned(), started)]
        );
        assert!(
            !fixture
                .activity
                .activity(&deployment_id_for_test("running"))
                .is_closed()
        );
        fixture.ready(&["running", "wanted"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
    }

    #[tokio::test]
    async fn a_member_that_fails_or_whose_removal_is_confirmed_while_pausing_never_holds_the_swap()
    {
        let fixture = on_one_gpu(0, &[("wanted", 8)], &[("failing", 4), ("removed", 4)]);
        let recheck = Timing::test().scheduling.recheck_interval;
        fixture.lifecycle.report_paused(false);
        let started = fixture.now();
        let scheduler = group(&fixture, &["wanted", "failing", "removed"]);
        let _task = scheduler.start();
        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
        assert_eq!(
            names(fixture.lifecycle.until_pauses(2).await),
            ["failing", "removed"]
        );

        // A removal its node hasn't confirmed still holds the member's memory.
        fixture
            .lifecycle
            .set_all(["removed"], ModelDeploymentDesiredState::Teardown);
        fixture
            .lifecycle
            .set_status("failing", ModelDeploymentStatus::Failed);
        let first = fixture.clock.advance_to_next_wake_within(recheck).await;
        // The next recheck is only planned once the decision at the first one is complete.
        let second = fixture.clock.advance_to_next_wake_within(recheck).await;
        assert_eq!(first, started + recheck);
        assert_eq!(second, started + 2 * recheck);
        assert_eq!(fixture.lifecycle.resumes(), []);

        // The node confirms the removal, which ends the deployment.
        fixture.lifecycle.remove("removed");
        fixture
            .lifecycle
            .set_status("failing", ModelDeploymentStatus::Failed);

        assert_eq!(
            fixture.lifecycle.until_resumes(1).await,
            [("wanted".to_owned(), second)]
        );
        fixture.ready(&["wanted"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
    }

    #[tokio::test]
    async fn a_confirmed_pause_releases_its_member_after_its_node_goes_silent() {
        let fixture = on_one_gpu(0, &[("wanted", 4)], &[("running", 4)]);
        fixture.lifecycle.report_paused(false);
        let started = fixture.now();
        let scheduler = group(&fixture, &["wanted", "running"]);
        let _task = scheduler.start();
        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
        assert_eq!(names(fixture.lifecycle.until_pauses(1).await), ["running"]);
        until_member(&scheduler, "wanted", |member| member.waking).await;

        // The node confirms the pause, then goes silent before the swap reads it.
        fixture
            .lifecycle
            .set_status("running", ModelDeploymentStatus::Paused);
        fixture.lifecycle.silence("running");

        assert_eq!(
            fixture.lifecycle.until_resumes(1).await,
            [("wanted".to_owned(), started)]
        );
        fixture.ready(&["wanted"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
    }

    #[tokio::test]
    async fn a_removal_its_silent_node_never_confirms_holds_the_swap_until_the_deadline() {
        let ((), records, _) = capture_records_async(|| async {
            let fixture = on_one_gpu(0, &[("wanted", 4)], &[("removed", 4)]);
            fixture.lifecycle.report_paused(false);
            let scheduler = group(&fixture, &["wanted", "removed"]);
            let _task = scheduler.start();
            let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
            assert_eq!(names(fixture.lifecycle.until_pauses(1).await), ["removed"]);
            until_member(&scheduler, "wanted", |member| member.waking).await;

            fixture
                .lifecycle
                .set_all(["removed"], ModelDeploymentDesiredState::Teardown);
            fixture.lifecycle.silence("removed");
            fixture.clock.advance(Timing::test().scheduling.wait_limit);

            assert_eq!(join(waiter).await, WakeEnd::WaitLimit);
            assert_eq!(fixture.lifecycle.resumes(), []);
        })
        .await;

        let ended = records
            .iter()
            .filter_map(|record| match record {
                Record::Event { fields, .. }
                    if fields.get("event_kind").map(String::as_str)
                        == Some("\"scheduler_swap_ended\"") =>
                {
                    Some((fields["outcome"].as_str(), fields["blocking"].as_str()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(ended, [("\"deadline\"", "[\"removed\"]")]);
    }

    #[tokio::test]
    async fn the_idle_sweep_skips_a_swap_closed_member_and_an_idle_pause_failure_leaves_it_closed()
    {
        let fixture = on_one_gpu(0, &[("wanted", 4)], &[("idling", 2), ("busy", 2)]);
        let started = fixture.now();
        let idle = Duration::from_millis(500);
        let request = fixture
            .activity
            .claim_for_test(&deployment_id_for_test("busy"));
        fixture.lifecycle.settle_pauses(false);
        fixture.lifecycle.refuse_pauses(true);
        let scheduler = group(&fixture, &["wanted", "idling", "busy"]);
        scheduler
            .create(idle_rule_request(
                "Idle",
                &["idling", "busy"],
                Some(idle),
                true,
            ))
            .expect("idle rule");
        let _task = scheduler.start();
        assert_eq!(fixture.clock.advance_to_next_wake().await, started + idle);
        assert_eq!(names(fixture.lifecycle.until_pauses(1).await), ["idling"]);

        // The member already pausing counts as released; the busy one makes up the rest.
        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
        until_member(&scheduler, "busy", |member| member.draining).await;
        fixture.lifecycle.settle_pauses(true);
        until("the refused idle pause reopens its member", || {
            !fixture
                .activity
                .activity(&deployment_id_for_test("idling"))
                .is_closed()
        })
        .await;
        assert_eq!(
            fixture
                .activity
                .activity(&deployment_id_for_test("busy"))
                .closed_by,
            BTreeSet::from([CloseOwner::Swap])
        );

        fixture.lifecycle.refuse_pauses(false);
        drop(request);

        assert_eq!(
            names(fixture.lifecycle.until_pauses(2).await),
            ["idling", "busy"]
        );
        assert_eq!(fixture.lifecycle.until_resumes(1).await[0].0, "wanted");
        fixture.ready(&["idling", "wanted"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
    }

    #[tokio::test]
    async fn a_background_wake_makes_room_like_a_held_one() {
        let fixture = SchedulerFixture::new(&["fits", "kept", "swapped", "making-room"]);
        fixture.lifecycle.report_paused(true);
        place(&fixture, "node-1", 4, &[("fits", 4), ("kept", 4)]);
        place(&fixture, "node-2", 0, &[("swapped", 4), ("making-room", 4)]);
        fixture
            .lifecycle
            .set_all(["fits", "swapped"], ModelDeploymentDesiredState::Paused);
        fixture.ready(&["kept", "making-room"]);
        let scheduler = group(&fixture, &["fits", "kept", "swapped", "making-room"]);
        let mut wakeable = fixture.signals.wakeable();
        let _task = scheduler.start();
        until_wakeable(&mut wakeable, &["fits", "swapped"]).await;

        fixture.signals.wake_in_background(candidates(&["fits"]));
        assert_eq!(names(fixture.lifecycle.until_resumes(1).await), ["fits"]);
        fixture.signals.wake_in_background(candidates(&["swapped"]));
        assert_eq!(
            names(fixture.lifecycle.until_resumes(2).await),
            ["fits", "swapped"]
        );

        assert_eq!(names(fixture.lifecycle.pauses()), ["making-room"]);
    }

    #[tokio::test]
    async fn a_failed_launch_after_a_swap_leaves_the_paused_members_asleep() {
        let fixture = on_one_gpu(0, &[("wanted", 4)], &[("running", 4)]);
        let scheduler = group(&fixture, &["wanted", "running"]);
        let _task = scheduler.start();
        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
        fixture.lifecycle.until_resumes(1).await;
        fixture.ready(&[]);

        fixture
            .lifecycle
            .set_status("wanted", ModelDeploymentStatus::Failed);

        assert_eq!(join(waiter).await, WakeEnd::Failed);
        until("the swap reopens the paused member", || {
            !fixture
                .activity
                .activity(&deployment_id_for_test("running"))
                .is_closed()
        })
        .await;
        assert_eq!(
            fixture.lifecycle.desired("running"),
            Some(ModelDeploymentDesiredState::Paused)
        );
        assert_eq!(names(fixture.lifecycle.resumes()), ["wanted"]);
    }

    #[tokio::test]
    async fn a_resume_by_hand_pauses_no_one() {
        let fixture = on_one_gpu(0, &[("resumed", 4)], &[("running", 4)]);
        let recheck = Timing::test().scheduling.recheck_interval;
        let scheduler = group(&fixture, &["resumed", "running"]);
        let _task = scheduler.start();
        until_member(&scheduler, "resumed", |member| member.sleeping).await;

        fixture
            .lifecycle
            .set_all(["resumed"], ModelDeploymentDesiredState::Present);
        fixture.ready(&["resumed", "running"]);
        fixture.clock.advance_to_next_wake_within(recheck).await;
        fixture.clock.next_wake().await;

        assert_eq!(fixture.lifecycle.pauses(), []);
        assert!(
            !fixture
                .activity
                .activity(&deployment_id_for_test("running"))
                .is_closed()
        );
    }

    #[tokio::test]
    async fn a_wake_while_a_members_idle_pause_is_in_flight_resumes_it_once_the_pause_settles() {
        let fixture = on_one_gpu(8, &[], &[("idling", 4), ("other", 4)]);
        let started = fixture.now();
        let idle = Duration::from_millis(500);
        fixture.lifecycle.settle_pauses(false);
        let scheduler = group(&fixture, &["idling", "other"]);
        scheduler
            .create(idle_rule_request("Idle", &["idling"], Some(idle), true))
            .expect("idle rule");
        let _task = scheduler.start();
        assert_eq!(fixture.clock.advance_to_next_wake().await, started + idle);
        assert_eq!(names(fixture.lifecycle.until_pauses(1).await), ["idling"]);

        let waiter = wait_in_background(fixture.signals.wake(candidates(&["idling"])));
        until_member(&scheduler, "idling", |member| member.waiting_requests == 1).await;
        fixture.lifecycle.settle_pauses(true);

        assert_eq!(names(fixture.lifecycle.until_resumes(1).await), ["idling"]);
        // The accepted pause withdrew the old target, so the wake waits for the resumed one.
        assert_eq!(
            fixture
                .activity
                .activity(&deployment_id_for_test("idling"))
                .ready_since,
            None
        );
        assert!(!waiter.is_finished());
        fixture.ready(&["idling", "other"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
    }

    #[tokio::test]
    async fn a_just_woken_member_is_admitted_to_its_held_requests_before_the_next_swap() {
        let fixture = on_one_gpu(0, &[("woken", 4), ("next", 4)], &[("running", 4)]);
        let recheck = Timing::test().scheduling.recheck_interval;
        let scheduler = group(&fixture, &["woken", "next", "running"]);
        let _task = scheduler.start();
        let mut held = fixture.signals.wake(candidates(&["woken"]));
        assert_eq!(names(fixture.lifecycle.until_resumes(1).await), ["woken"]);
        let next = wait_in_background(fixture.signals.wake(candidates(&["next"])));
        until_member(&scheduler, "next", |member| member.waiting_requests == 1).await;

        fixture.ready(&["woken"]);
        let end = tokio::time::timeout(PROGRESS_DEADLINE, held.ended()).await;
        assert_eq!(end.expect("wake end deadline"), WakeEnd::Ready);
        fixture.clock.advance_to_next_wake_within(recheck).await;
        fixture.clock.next_wake().await;

        // Its held request is not admitted yet, so the next swap leaves it open.
        assert!(
            !fixture
                .activity
                .activity(&deployment_id_for_test("woken"))
                .is_closed()
        );
        assert_eq!(names(fixture.lifecycle.pauses()), ["running"]);

        // Once admitted, the next swap drains it and pauses it.
        let request = fixture
            .activity
            .claim_for_test(&deployment_id_for_test("woken"));
        drop(held);
        until_member(&scheduler, "woken", |member| member.draining).await;
        drop(request);
        assert_eq!(
            names(fixture.lifecycle.until_resumes(2).await),
            ["woken", "next"]
        );
        assert_eq!(names(fixture.lifecycle.pauses()), ["running", "woken"]);
        fixture.ready(&["next"]);
        assert_eq!(join(next).await, WakeEnd::Ready);
    }

    #[tokio::test]
    async fn a_background_wake_for_a_member_a_running_swap_closed_is_dropped() {
        let fixture = on_one_gpu(0, &[("wanted", 4), ("marker", 1)], &[("draining", 4)]);
        let recheck = Timing::test().scheduling.recheck_interval;
        let request = fixture
            .activity
            .claim_for_test(&deployment_id_for_test("draining"));
        let scheduler = group(&fixture, &["wanted", "draining"]);
        scheduler
            .create(idle_rule_request("Marker", &["marker"], None, true))
            .expect("idle rule");
        let mut wakeable = fixture.signals.wakeable();
        let _task = scheduler.start();
        let wanted = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
        until_member(&scheduler, "draining", |member| member.draining).await;
        until_wakeable(&mut wakeable, &["draining", "marker", "wanted"]).await;

        // Background signals are decided in order, so the marker's resume shows the first was.
        fixture
            .signals
            .wake_in_background(candidates(&["draining"]));
        fixture.signals.wake_in_background(candidates(&["marker"]));
        assert_eq!(names(fixture.lifecycle.until_resumes(1).await), ["marker"]);

        drop(request);
        assert_eq!(
            names(fixture.lifecycle.until_resumes(2).await),
            ["marker", "wanted"]
        );
        fixture.ready(&["marker", "wanted"]);
        assert_eq!(join(wanted).await, WakeEnd::Ready);
        fixture.clock.advance_to_next_wake_within(recheck).await;
        fixture.clock.next_wake().await;

        assert_eq!(names(fixture.lifecycle.pauses()), ["draining"]);
        assert_eq!(names(fixture.lifecycle.resumes()), ["marker", "wanted"]);
    }

    #[tokio::test]
    async fn a_resume_by_hand_during_a_swap_ends_it_without_pausing() {
        let fixture = on_one_gpu(0, &[("wanted", 4)], &[("busy", 4)]);
        let recheck = Timing::test().scheduling.recheck_interval;
        let request = fixture
            .activity
            .claim_for_test(&deployment_id_for_test("busy"));
        let scheduler = group(&fixture, &["wanted", "busy"]);
        let _task = scheduler.start();
        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
        until_member(&scheduler, "busy", |member| member.draining).await;

        fixture
            .lifecycle
            .set_all(["wanted"], ModelDeploymentDesiredState::Present);
        fixture.clock.advance_to_next_wake_within(recheck).await;

        until("the swap reopens the member it closed", || {
            !fixture
                .activity
                .activity(&deployment_id_for_test("busy"))
                .is_closed()
        })
        .await;
        drop(request);
        fixture.ready(&["busy", "wanted"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
        fixture.clock.advance_to_next_wake_within(recheck).await;
        fixture.clock.next_wake().await;
        assert_eq!(fixture.lifecycle.pauses(), []);
        assert_eq!(fixture.lifecycle.resumes(), []);
    }

    #[tokio::test]
    async fn a_deleted_swap_group_ends_its_swap_and_the_member_wakes_without_pausing() {
        let fixture = on_one_gpu(0, &[("wanted", 4)], &[("busy", 4)]);
        let recheck = Timing::test().scheduling.recheck_interval;
        let request = fixture
            .activity
            .claim_for_test(&deployment_id_for_test("busy"));
        let scheduler = group(&fixture, &["wanted", "busy"]);
        let rule = scheduler.list().expect("rules")[0]
            .rule
            .clone()
            .expect("rule");
        let _task = scheduler.start();
        let waiter = wait_in_background(fixture.signals.wake(candidates(&["wanted"])));
        until_member(&scheduler, "busy", |member| member.draining).await;

        scheduler
            .delete(DeleteSchedulingRuleRequest {
                scheduling_rule_id: rule.scheduling_rule_id,
                expected_generation: rule.generation,
            })
            .expect("deleted rule");

        assert_eq!(names(fixture.lifecycle.until_resumes(1).await), ["wanted"]);
        assert!(
            !fixture
                .activity
                .activity(&deployment_id_for_test("busy"))
                .is_closed()
        );
        drop(request);
        fixture.ready(&["busy", "wanted"]);
        assert_eq!(join(waiter).await, WakeEnd::Ready);
        fixture.clock.advance_to_next_wake_within(recheck).await;
        fixture.clock.next_wake().await;
        assert_eq!(fixture.lifecycle.pauses(), []);
    }

    /// A fixture whose `paused` and ready `running` deployments share one GPU of one node with
    /// `free` GiB free, each with an estimate of so many GiB; an accepted pause reports paused at
    /// once.
    fn on_one_gpu(free: u64, paused: &[(&str, u64)], running: &[(&str, u64)]) -> SchedulerFixture {
        let fixture = SchedulerFixture::new(&[ids(paused), ids(running)].concat());
        fixture.lifecycle.report_paused(true);
        place(&fixture, "node-1", free, &[paused, running].concat());
        fixture
            .lifecycle
            .set_all(ids(paused), ModelDeploymentDesiredState::Paused);
        fixture.ready(&ids(running));
        fixture
    }

    fn ids<'a>(members: &[(&'a str, u64)]) -> Vec<&'a str> {
        members.iter().map(|(id, _)| *id).collect()
    }

    /// Places `members` on the GPU of `node`, with `free` GiB free there and an estimate of so
    /// many GiB each.
    fn place(fixture: &SchedulerFixture, node: &str, free: u64, members: &[(&str, u64)]) {
        fixture.capacity.set_free(node, gpu(), Some(free * GIB));
        for (member, gib) in members {
            fixture
                .capacity
                .place(member, node, pools(), Some(gib * GIB));
        }
    }

    /// The fixture's scheduler with one swap group over `members`.
    fn group(fixture: &SchedulerFixture, members: &[&str]) -> ModelScheduler {
        let scheduler = fixture.scheduler();
        scheduler
            .create(swap_group_request("Group", members))
            .expect("swap group");
        scheduler
    }

    fn status(
        deployment_id: &ModelDeploymentId,
        sleeping: bool,
        waking: bool,
        waiting_requests: u32,
    ) -> SchedulingRuleMemberStatus {
        SchedulingRuleMemberStatus {
            model_deployment_id: deployment_id.as_str().to_owned(),
            sleeping,
            waking,
            waiting_requests,
            pauses_at: None,
            draining: false,
        }
    }

    fn names(requests: Vec<(String, Instant)>) -> Vec<String> {
        requests.into_iter().map(|(name, _)| name).collect()
    }

    async fn until_wakeable(
        wakeable: &mut crate::serving_state::wake::WakeableDeployments,
        expected: &[&str],
    ) {
        let reached = tokio::time::timeout(
            PROGRESS_DEADLINE,
            wakeable.until(|current| {
                current
                    .iter()
                    .map(ModelDeploymentId::as_str)
                    .eq(expected.iter().copied())
            }),
        )
        .await;
        assert!(
            matches!(reached, Ok(Some(_))),
            "wakeable deployments never were {expected:?}; last: {:?}",
            wakeable.current()
        );
    }

    fn gpu() -> PoolIdentity {
        PoolIdentity::Device("gpu-0".to_owned())
    }

    fn pools() -> DrawnPools {
        DrawnPools::Known(BTreeSet::from([gpu()]))
    }
}
