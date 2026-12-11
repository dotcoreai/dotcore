//! Which swap group members pause so a sleeping member can wake.
//!
//! A plan is made once, before any pause, from one snapshot of the node's memory: it adds the
//! members that share a memory pool with the requested one, least recently used first, until the
//! capacity component says the requested member fits as if they released what they hold. Fit only
//! chooses who pauses: when nothing makes the member fit, or fit is unknown, every sharing member
//! pauses and the wake goes on.

use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::deployment::v1::MemoryFit;
use tokio::time::Instant;

use crate::scheduler::CapacitySnapshot;

/// What a wake does before its deployment resumes.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct WakePlan {
    /// Members to close, drain and pause, in the order the plan added them.
    pub(super) pause: Vec<ModelDeploymentId>,

    /// Members already pausing, which the plan counts as released; the resume waits for them too.
    pub(super) releasing: Vec<ModelDeploymentId>,
}

/// Another member of the requested member's swap group, as the plan sees it.
#[derive(Clone, Debug)]
pub(super) struct GroupMember {
    pub(super) deployment_id: ModelDeploymentId,
    pub(super) role: MemberRole,
}

/// What a plan may do with one other member.
#[derive(Clone, Copy, Debug)]
pub(super) enum MemberRole {
    /// Ready and running: it may pause to make room.
    Running(Recency),

    /// Already pausing, such as for its idle rule: it counts as released without pausing again.
    Releasing,

    /// Waking, with held requests, or not running: never paused for this wake.
    Kept,
}

/// How recently a running member served requests, for least recently used order.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Recency {
    /// Requests it serves now; a member serving any counts as the most recently used.
    pub(super) in_flight: usize,

    /// When its last request ended; none when it served none since the scheduler started.
    pub(super) last_finished: Option<Instant>,

    /// Since when it has been ready.
    pub(super) ready_since: Option<Instant>,
}

/// Plans the wake of `requested` against the other members of its swap group, from `snapshot`,
/// the memory of the node it is placed on. Members on other nodes, or drawing from no pool it
/// draws from, are left alone.
pub(super) fn plan(
    requested: &ModelDeploymentId,
    members: &[GroupMember],
    snapshot: &dyn CapacitySnapshot,
) -> WakePlan {
    let Some(requested_pools) = snapshot.drawn_pools(requested) else {
        return WakePlan::default();
    };
    let sharing = members
        .iter()
        .filter(|member| member.deployment_id != *requested)
        .filter(|member| {
            snapshot
                .drawn_pools(&member.deployment_id)
                .is_some_and(|pools| pools.shares(&requested_pools))
        });
    let mut releasing = Vec::new();
    let mut running = Vec::new();
    for member in sharing {
        match member.role {
            MemberRole::Running(recency) => running.push((&member.deployment_id, recency)),
            MemberRole::Releasing => releasing.push(member.deployment_id.clone()),
            MemberRole::Kept => {}
        }
    }
    running.sort_by_key(|(deployment_id, recency)| {
        (
            recency.in_flight > 0,
            recency.last_finished,
            recency.ready_since,
            *deployment_id,
        )
    });

    let mut released = releasing.clone();
    let fits = |released: &[ModelDeploymentId]| {
        snapshot.fit_if_released(requested, released) == MemoryFit::Fits
    };
    let mut pause = Vec::new();
    if !fits(&released) {
        // Without a fit along the way, this adds every running sharing member.
        for (deployment_id, _) in running {
            pause.push(deployment_id.clone());
            released.push(deployment_id.clone());
            if fits(&released) {
                break;
            }
        }
    }
    WakePlan { pause, releasing }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, time::Duration};

    use super::*;
    use crate::serving_state::deployment_id_for_test;
    use crate::{
        capacity::{DrawnPools, PoolIdentity},
        scheduler::{SchedulerCapacity, capacity::fake::FakeCapacity},
    };

    const GIB: u64 = 1 << 30;

    #[test]
    fn least_recently_used_members_pause_until_the_requested_one_fits() {
        let capacity = gpu_node(
            GIB,
            &[("requested", 4), ("a", 2), ("b", 2), ("c", 2), ("d", 2)],
        );
        let base = Instant::now();
        let at = |seconds| Some(base + Duration::from_secs(seconds));
        let members = [
            running("a", 0, at(30), at(1)),
            // Never used: least recently used, earliest ready first, then identity.
            running("b", 0, None, at(5)),
            running("c", 0, None, at(2)),
            running("d", 0, None, at(2)),
        ];

        assert_eq!(
            plan(
                &deployment_id_for_test("requested"),
                &members,
                snapshot(&capacity, "requested").as_ref()
            ),
            WakePlan {
                pause: vec![deployment_id_for_test("c"), deployment_id_for_test("d")],
                releasing: Vec::new(),
            }
        );
    }

    #[test]
    fn a_busy_member_pauses_last() {
        let capacity = gpu_node(0, &[("requested", 4), ("busy", 4), ("idle", 2)]);
        let base = Instant::now();
        let members = [
            running("busy", 1, None, Some(base)),
            running("idle", 0, Some(base + Duration::from_secs(60)), Some(base)),
        ];

        assert_eq!(
            plan(
                &deployment_id_for_test("requested"),
                &members,
                snapshot(&capacity, "requested").as_ref()
            )
            .pause,
            ids(&["idle", "busy"])
        );
    }

    #[test]
    fn waking_members_and_members_with_held_requests_are_never_chosen() {
        let capacity = gpu_node(0, &[("requested", 4), ("kept", 8), ("running", 2)]);
        let members = [
            GroupMember {
                deployment_id: deployment_id_for_test("kept"),
                role: MemberRole::Kept,
            },
            running("running", 0, None, None),
        ];

        assert_eq!(
            plan(
                &deployment_id_for_test("requested"),
                &members,
                snapshot(&capacity, "requested").as_ref()
            )
            .pause,
            ids(&["running"])
        );
    }

    #[test]
    fn a_member_already_pausing_counts_as_released() {
        let capacity = gpu_node(0, &[("requested", 4), ("pausing", 4), ("running", 4)]);
        let members = [
            GroupMember {
                deployment_id: deployment_id_for_test("pausing"),
                role: MemberRole::Releasing,
            },
            running("running", 0, None, None),
        ];

        assert_eq!(
            plan(
                &deployment_id_for_test("requested"),
                &members,
                snapshot(&capacity, "requested").as_ref()
            ),
            WakePlan {
                pause: Vec::new(),
                releasing: vec![deployment_id_for_test("pausing")],
            }
        );
    }

    #[test]
    fn every_sharing_member_pauses_when_nothing_fits_or_fit_is_unknown() {
        let too_large = gpu_node(0, &[("requested", 64), ("a", 2), ("b", 2)]);
        let members = [running("a", 0, None, None), running("b", 0, None, None)];
        assert_eq!(
            plan(
                &deployment_id_for_test("requested"),
                &members,
                snapshot(&too_large, "requested").as_ref()
            )
            .pause,
            ids(&["a", "b"])
        );

        let unknown = FakeCapacity::default();
        unknown.set_free("node-1", gpu(), None);
        for member in ["requested", "a", "b"] {
            unknown.place(member, "node-1", pools(&[gpu()]), Some(GIB));
        }
        let unknown_plan = plan(
            &deployment_id_for_test("requested"),
            &members,
            snapshot(&unknown, "requested").as_ref(),
        );
        assert_eq!(unknown_plan.pause, ids(&["a", "b"]));
    }

    #[test]
    fn members_on_other_pools_or_nodes_are_left_alone() {
        let capacity = gpu_node(0, &[("requested", 4)]);
        capacity.set_free("node-1", PoolIdentity::Device("gpu-1".to_owned()), Some(0));
        capacity.place(
            "other-gpu",
            "node-1",
            pools(&[PoolIdentity::Device("gpu-1".to_owned())]),
            Some(4 * GIB),
        );
        capacity.set_free("node-2", gpu(), Some(0));
        capacity.place("other-node", "node-2", pools(&[gpu()]), Some(4 * GIB));
        let members = [
            running("other-gpu", 0, None, None),
            running("other-node", 0, None, None),
        ];

        assert_eq!(
            plan(
                &deployment_id_for_test("requested"),
                &members,
                snapshot(&capacity, "requested").as_ref()
            ),
            WakePlan::default()
        );
    }

    fn running(
        deployment_id: &str,
        in_flight: usize,
        last_finished: Option<Instant>,
        ready_since: Option<Instant>,
    ) -> GroupMember {
        GroupMember {
            deployment_id: deployment_id_for_test(deployment_id),
            role: MemberRole::Running(Recency {
                in_flight,
                last_finished,
                ready_since,
            }),
        }
    }

    /// One node whose GPU has `free` bytes free, holding `deployments` of so many GiB each.
    fn gpu_node(free: u64, deployments: &[(&str, u64)]) -> FakeCapacity {
        let capacity = FakeCapacity::default();
        capacity.set_free("node-1", gpu(), Some(free));
        for (deployment, gib) in deployments {
            capacity.place(deployment, "node-1", pools(&[gpu()]), Some(gib * GIB));
        }
        capacity
    }

    fn snapshot(capacity: &FakeCapacity, deployment_id: &str) -> Box<dyn CapacitySnapshot> {
        capacity
            .node_snapshot(&deployment_id_for_test(deployment_id))
            .expect("capacity")
            .expect("placed deployment")
    }

    fn ids(names: &[&str]) -> Vec<ModelDeploymentId> {
        names.iter().copied().map(deployment_id_for_test).collect()
    }

    fn gpu() -> PoolIdentity {
        PoolIdentity::Device("gpu-0".to_owned())
    }

    fn pools(pools: &[PoolIdentity]) -> DrawnPools {
        DrawnPools::Known(pools.iter().cloned().collect::<BTreeSet<_>>())
    }
}
