//! Group transition of the application reconcile pass: what the pass does with a deployment's
//! workload group.
//!
//! From the deployment's intent, whether it is bound to an inference route and what the runtime
//! observed of its group, the transition decides whether the pass replaces a stale group, creates,
//! starts or stops one, or only reports a state. It only decides: it calls no runtime, takes no
//! lock, writes no state and logs nothing. Whether stopped units start again spends crash budget,
//! so the pass asks the crash rule for it.

use dotcore_runtime::{ObservedWorkloadGroup, WorkloadUnitName, WorkloadUnitState};

use super::observation::ExactOwnedObservation;

/// What a deployment the pass realizes asks of its group; a torn-down deployment never reaches
/// the group transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RetainedIntent {
    Present,
    Paused,
}

/// What the pass knows about a deployment's group before it acts.
pub(super) struct GroupTransitionInput<'a> {
    pub(super) intent: RetainedIntent,

    /// Whether the deployment is bound to an inference route, whose stale group is replaced even
    /// while paused.
    pub(super) route_bound: bool,
    pub(super) evidence: GroupEvidence<'a>,
}

/// The runtime's evidence of one deployment's group.
pub(super) enum GroupEvidence<'a> {
    /// No group on the node matches the deployment.
    Missing,

    /// One group matches the deployment.
    Matched {
        /// The group, when it is this deployment's own and runs an older launch.
        stale: Option<&'a ObservedWorkloadGroup>,

        /// The group as an exact match of the desired launch, `None` when it is not one.
        recognized: Option<ExactOwnedObservation<'a>>,

        /// Whether the runtime could not tell what the group is, even after inspecting it.
        unknown: bool,
    },
}

/// What the pass does with a deployment's group, in the order the pass checks it.
#[derive(Debug, PartialEq)]
pub(super) enum GroupTransition<'a> {
    /// The group runs an older launch: it is removed, then the desired one is created.
    ReplaceStale(&'a ObservedWorkloadGroup),

    /// A paused route-bound deployment's group runs an older launch: it is removed, the desired
    /// one is created so the route sees the current launch, then stopped.
    ReplaceStalePaused(&'a ObservedWorkloadGroup),

    /// The group is created; `stage` names the step in a failure.
    Create { stage: &'static str },

    /// The complete group runs a stale configuration: it is removed, then created again.
    RecreateStaleConfiguration,

    /// Units stopped on their own: they start again unless the crash rule fails the deployment.
    Stopped(StoppedUnits<'a>),

    /// Every unit of the group exists and none stopped: the pass reads its readiness.
    Running(&'a ObservedWorkloadGroup),

    /// A paused deployment's group still has a unit active or unavailable: it is stopped.
    Stop,

    /// A paused deployment's group is stopping.
    Pausing,

    /// A paused deployment's complete group is stopped.
    Paused,

    /// The pass reports the deployment unavailable with `stage`, without acting.
    Unavailable(&'static str),

    /// A paused deployment's group could not be verified as its own, so it is left untouched.
    OwnershipUnverified,

    /// A paused deployment's group does not match it, so it is left untouched and the pass fails.
    OwnershipMismatch,
}

/// A group with units that stopped on their own.
#[derive(Debug, PartialEq)]
pub(super) struct StoppedUnits<'a> {
    pub(super) group: &'a ObservedWorkloadGroup,

    /// The first unit that stopped, whose exit and output a crash failure records.
    pub(super) unit: &'a WorkloadUnitName,
    pub(super) exit_status: Option<i64>,

    /// Whether every unit stopped, so the group starts again in place; otherwise it is
    /// recreated, and a failure stops the units still running.
    pub(super) all_stopped: bool,
}

/// Unavailable stage of a present deployment whose group matches it but not exactly.
const PRESENT_INCONCLUSIVE: &str = "Application runtime group is stale or inconclusive";

/// Unavailable stage of a paused deployment whose group is missing, partial or not cleanly
/// stopped.
const PAUSED_UNAVAILABLE: &str = "Application runtime group is unavailable while paused";

/// Decides what the pass does with one deployment's group.
pub(super) fn group_transition(input: GroupTransitionInput<'_>) -> GroupTransition<'_> {
    let GroupTransitionInput {
        intent,
        route_bound,
        evidence,
    } = input;
    let GroupEvidence::Matched {
        stale,
        recognized,
        unknown,
    } = evidence
    else {
        return match intent {
            RetainedIntent::Present => GroupTransition::Create {
                stage: "runtime-creation",
            },
            RetainedIntent::Paused => GroupTransition::Unavailable(PAUSED_UNAVAILABLE),
        };
    };
    match intent {
        RetainedIntent::Present => match stale {
            Some(group) => GroupTransition::ReplaceStale(group),
            None => present_transition(recognized),
        },
        RetainedIntent::Paused => match stale {
            Some(group) if route_bound => GroupTransition::ReplaceStalePaused(group),
            _ => paused_transition(recognized, unknown),
        },
    }
}

/// A present deployment's group that is not stale.
fn present_transition(recognized: Option<ExactOwnedObservation<'_>>) -> GroupTransition<'_> {
    match recognized {
        None => GroupTransition::Unavailable(PRESENT_INCONCLUSIVE),
        Some(ExactOwnedObservation::Absent) => GroupTransition::Create {
            stage: "runtime-creation",
        },
        Some(ExactOwnedObservation::Partial { .. }) => GroupTransition::Create {
            stage: "runtime-recovery-creation",
        },
        Some(ExactOwnedObservation::Complete { stale: true, .. }) => {
            GroupTransition::RecreateStaleConfiguration
        }
        Some(ExactOwnedObservation::Complete {
            group,
            stale: false,
        }) => {
            if any_unit(group, |state| state == WorkloadUnitState::Absent) {
                return GroupTransition::Create {
                    stage: "runtime-recovery-creation",
                };
            }
            match stopped_units(group) {
                Some(stopped) => GroupTransition::Stopped(stopped),
                None => GroupTransition::Running(group),
            }
        }
    }
}

/// A paused deployment's group that is not replaced.
fn paused_transition(
    recognized: Option<ExactOwnedObservation<'_>>,
    unknown: bool,
) -> GroupTransition<'_> {
    let (group, complete, stale) = match recognized {
        // Inspection resolves ownership, so an unknown group here is only an inconclusive answer
        // from the runtime, unlike a group that verifiably does not match this deployment.
        None if unknown => return GroupTransition::OwnershipUnverified,
        None => return GroupTransition::OwnershipMismatch,
        Some(ExactOwnedObservation::Absent) => {
            return GroupTransition::Unavailable(PAUSED_UNAVAILABLE);
        }
        Some(ExactOwnedObservation::Complete { group, stale }) => (group, true, stale),
        Some(ExactOwnedObservation::Partial { group, stale }) => (group, false, stale),
    };
    if any_unit(group, |state| {
        matches!(
            state,
            WorkloadUnitState::Starting
                | WorkloadUnitState::Running
                | WorkloadUnitState::Unavailable
        )
    }) {
        return GroupTransition::Stop;
    }
    if any_unit(group, |state| state == WorkloadUnitState::Stopping) {
        return GroupTransition::Pausing;
    }
    if complete && !stale && !any_unit(group, |state| !state.is_stopped()) {
        return GroupTransition::Paused;
    }
    GroupTransition::Unavailable(PAUSED_UNAVAILABLE)
}

/// The group's stopped units, `None` when no unit stopped.
fn stopped_units(group: &ObservedWorkloadGroup) -> Option<StoppedUnits<'_>> {
    let (unit, exit_status) = group
        .units
        .iter()
        .find_map(|(name, unit)| match unit.state {
            WorkloadUnitState::Stopped { exit_status } => Some((name, exit_status)),
            _ => None,
        })?;
    Some(StoppedUnits {
        group,
        unit,
        exit_status,
        all_stopped: !any_unit(group, |state| !state.is_stopped()),
    })
}

fn any_unit(group: &ObservedWorkloadGroup, matches: impl Fn(WorkloadUnitState) -> bool) -> bool {
    group.units.values().any(|unit| matches(unit.state))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use dotcore_runtime::{
        RuntimeBackendId, WorkloadCorrelation, WorkloadGroupId, WorkloadUnitObservation,
    };

    use super::*;

    type Row<'a> = (
        &'static str,
        RetainedIntent,
        bool,
        GroupEvidence<'a>,
        GroupTransition<'a>,
    );

    #[test]
    fn each_intent_and_observation_maps_to_its_transition_in_precedence_order() {
        use RetainedIntent::{Paused, Present};
        use WorkloadUnitState::{Running, Starting, Stopping};

        let stopped = WorkloadUnitState::Stopped {
            exit_status: Some(3),
        };
        let unavailable = WorkloadUnitState::Unavailable;
        let absent = WorkloadUnitState::Absent;
        let older = group(&[("web", Running)]);
        let running = group(&[("web", Running), ("worker", Starting)]);
        let all_stopped = group(&[("web", stopped), ("worker", stopped)]);
        let some_stopped = group(&[("web", Running), ("worker", stopped)]);
        let absent_and_stopped = group(&[("web", absent), ("worker", stopped)]);
        let stopping = group(&[("web", Stopping), ("worker", stopped)]);
        let active_and_stopping = group(&[("web", unavailable), ("worker", Stopping)]);
        let worker = WorkloadUnitName("worker".to_owned());
        let web = WorkloadUnitName("web".to_owned());

        let rows: Vec<Row<'_>> = vec![
            (
                "present, nothing observed",
                Present,
                false,
                GroupEvidence::Missing,
                GroupTransition::Create {
                    stage: "runtime-creation",
                },
            ),
            (
                "present, stale before what it is",
                Present,
                false,
                matched(Some(&older), complete(&running, false), false),
                GroupTransition::ReplaceStale(&older),
            ),
            (
                "present, confirmed absent",
                Present,
                false,
                matched(None, Some(ExactOwnedObservation::Absent), false),
                GroupTransition::Create {
                    stage: "runtime-creation",
                },
            ),
            (
                "present, partial",
                Present,
                false,
                matched(None, partial(&running, false), false),
                GroupTransition::Create {
                    stage: "runtime-recovery-creation",
                },
            ),
            (
                "present, stale configuration before its units",
                Present,
                true,
                matched(None, complete(&all_stopped, true), false),
                GroupTransition::RecreateStaleConfiguration,
            ),
            (
                "present, an absent unit before a stopped one",
                Present,
                false,
                matched(None, complete(&absent_and_stopped, false), false),
                GroupTransition::Create {
                    stage: "runtime-recovery-creation",
                },
            ),
            (
                "present, every unit stopped",
                Present,
                false,
                matched(None, complete(&all_stopped, false), false),
                GroupTransition::Stopped(StoppedUnits {
                    group: &all_stopped,
                    unit: &web,
                    exit_status: Some(3),
                    all_stopped: true,
                }),
            ),
            (
                "present, a unit stopped beside a running one",
                Present,
                false,
                matched(None, complete(&some_stopped, false), false),
                GroupTransition::Stopped(StoppedUnits {
                    group: &some_stopped,
                    unit: &worker,
                    exit_status: Some(3),
                    all_stopped: false,
                }),
            ),
            (
                "present, running",
                Present,
                false,
                matched(None, complete(&running, false), false),
                GroupTransition::Running(&running),
            ),
            (
                "present, not an exact match",
                Present,
                false,
                matched(None, None, false),
                GroupTransition::Unavailable(PRESENT_INCONCLUSIVE),
            ),
            (
                "present, unknown after inspection",
                Present,
                false,
                matched(None, None, true),
                GroupTransition::Unavailable(PRESENT_INCONCLUSIVE),
            ),
            (
                "paused, nothing observed",
                Paused,
                true,
                GroupEvidence::Missing,
                GroupTransition::Unavailable(PAUSED_UNAVAILABLE),
            ),
            (
                "paused route-bound, stale",
                Paused,
                true,
                matched(Some(&older), None, false),
                GroupTransition::ReplaceStalePaused(&older),
            ),
            (
                "paused unbound, stale is left to ownership",
                Paused,
                false,
                matched(Some(&older), None, false),
                GroupTransition::OwnershipMismatch,
            ),
            (
                "paused, unknown after inspection",
                Paused,
                false,
                matched(None, None, true),
                GroupTransition::OwnershipUnverified,
            ),
            (
                "paused, confirmed absent",
                Paused,
                false,
                matched(None, Some(ExactOwnedObservation::Absent), false),
                GroupTransition::Unavailable(PAUSED_UNAVAILABLE),
            ),
            (
                "paused, a partial group with an active unit",
                Paused,
                false,
                matched(None, partial(&running, false), false),
                GroupTransition::Stop,
            ),
            (
                "paused, an unavailable unit before a stopping one",
                Paused,
                false,
                matched(None, complete(&active_and_stopping, false), false),
                GroupTransition::Stop,
            ),
            (
                "paused, stopping",
                Paused,
                false,
                matched(None, complete(&stopping, false), false),
                GroupTransition::Pausing,
            ),
            (
                "paused, complete and stopped",
                Paused,
                false,
                matched(None, complete(&all_stopped, false), false),
                GroupTransition::Paused,
            ),
            (
                "paused, stopped with a stale configuration",
                Paused,
                false,
                matched(None, complete(&all_stopped, true), false),
                GroupTransition::Unavailable(PAUSED_UNAVAILABLE),
            ),
            (
                "paused, partial and stopped",
                Paused,
                false,
                matched(None, partial(&all_stopped, false), false),
                GroupTransition::Unavailable(PAUSED_UNAVAILABLE),
            ),
        ];

        for (name, intent, route_bound, evidence, expected) in rows {
            assert_eq!(
                group_transition(GroupTransitionInput {
                    intent,
                    route_bound,
                    evidence,
                }),
                expected,
                "{name}"
            );
        }
    }

    fn matched<'a>(
        stale: Option<&'a ObservedWorkloadGroup>,
        recognized: Option<ExactOwnedObservation<'a>>,
        unknown: bool,
    ) -> GroupEvidence<'a> {
        GroupEvidence::Matched {
            stale,
            recognized,
            unknown,
        }
    }

    fn complete(group: &ObservedWorkloadGroup, stale: bool) -> Option<ExactOwnedObservation<'_>> {
        Some(ExactOwnedObservation::Complete { group, stale })
    }

    fn partial(group: &ObservedWorkloadGroup, stale: bool) -> Option<ExactOwnedObservation<'_>> {
        Some(ExactOwnedObservation::Partial { group, stale })
    }

    fn group(units: &[(&str, WorkloadUnitState)]) -> ObservedWorkloadGroup {
        ObservedWorkloadGroup {
            group_id: WorkloadGroupId("app".to_owned()),
            correlation: WorkloadCorrelation {
                owner_id: "app".to_owned(),
                reconcile_generation: 1,
            },
            backend_id: RuntimeBackendId("runtime/test".to_owned()),
            units: units
                .iter()
                .map(|(name, state)| {
                    (
                        WorkloadUnitName((*name).to_owned()),
                        WorkloadUnitObservation {
                            state: *state,
                            ready_launch_gate: None,
                            host_process: None,
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>(),
            assigned_endpoint: None,
        }
    }
}
