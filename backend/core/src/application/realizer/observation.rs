//! Apps-controller classification of runtime workload-group observations.
//!
//! It tells whether a group the runtime reports on a target is exactly the deployment's desired
//! launch, its own group running an older launch, or neither. It reads only the observation, the
//! launch and the runtime identity the caller expects on the target.

use dotcore_runtime::{
    ObservedWorkloadGroup, RuntimeBackendId, WorkloadGroupLaunch, WorkloadGroupObservation,
};

use crate::dispatch::application::TargetWorkloadGroupObservation;

/// Ownership-safe runtime evidence classified by expected unit coverage and configuration freshness.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ExactOwnedObservation<'a> {
    Complete {
        group: &'a ObservedWorkloadGroup,
        stale: bool,
    },
    Partial {
        group: &'a ObservedWorkloadGroup,
        stale: bool,
    },
    Absent,
}

/// Classifies `candidate` as the desired `launch` on `execution_target_id`, run by the runtime
/// `expected_backend`; `None` when it is not exactly that group.
pub(super) fn exact_owned_observation<'a>(
    candidate: &'a TargetWorkloadGroupObservation,
    launch: &WorkloadGroupLaunch,
    execution_target_id: &str,
    expected_backend: &RuntimeBackendId,
) -> Option<ExactOwnedObservation<'a>> {
    if candidate.execution_target_id != execution_target_id {
        return None;
    }
    match &candidate.observation {
        WorkloadGroupObservation::Observed(group) => {
            exact_owned_group(group, launch, expected_backend, false)
        }
        WorkloadGroupObservation::StaleConfiguration { group, .. } => {
            exact_owned_group(group, launch, expected_backend, true)
        }
        WorkloadGroupObservation::Absent {
            group_id,
            correlation,
            backend_id,
        } => (*group_id == launch.group_id
            && *correlation == launch.correlation
            && backend_id == expected_backend)
            .then_some(ExactOwnedObservation::Absent),
        WorkloadGroupObservation::Unknown { .. } => None,
    }
}

fn exact_owned_group<'a>(
    group: &'a ObservedWorkloadGroup,
    launch: &WorkloadGroupLaunch,
    expected_backend: &RuntimeBackendId,
    stale: bool,
) -> Option<ExactOwnedObservation<'a>> {
    if group.group_id != launch.group_id
        || group.correlation != launch.correlation
        || group.backend_id != *expected_backend
        || !group
            .units
            .keys()
            .all(|name| launch.units.contains_key(name))
    {
        return None;
    }
    if group.units.keys().eq(launch.units.keys()) {
        Some(ExactOwnedObservation::Complete { group, stale })
    } else {
        Some(ExactOwnedObservation::Partial { group, stale })
    }
}

/// Returns an exact-owned retained group whose launch projection is older than the desired launch.
pub(super) fn stale_owned_group<'a>(
    candidate: &'a TargetWorkloadGroupObservation,
    launch: &WorkloadGroupLaunch,
    execution_target_id: &str,
    expected_backend: &RuntimeBackendId,
) -> Option<&'a ObservedWorkloadGroup> {
    if candidate.execution_target_id != execution_target_id {
        return None;
    }
    let group = match &candidate.observation {
        WorkloadGroupObservation::Observed(group)
        | WorkloadGroupObservation::StaleConfiguration { group, .. } => group,
        WorkloadGroupObservation::Absent { .. } | WorkloadGroupObservation::Unknown { .. } => {
            return None;
        }
    };
    (group.group_id == launch.group_id
        && group.backend_id == *expected_backend
        && group.correlation.owner_id == launch.correlation.owner_id
        && group.correlation != launch.correlation
        && group.units.keys().eq(launch.units.keys()))
    .then_some(group)
}

pub(super) fn observation_owner_id(candidate: &TargetWorkloadGroupObservation) -> Option<&str> {
    match &candidate.observation {
        WorkloadGroupObservation::Observed(group)
        | WorkloadGroupObservation::StaleConfiguration { group, .. } => {
            Some(&group.correlation.owner_id)
        }
        WorkloadGroupObservation::Absent { correlation, .. } => Some(&correlation.owner_id),
        WorkloadGroupObservation::Unknown { .. } => None,
    }
}

pub(super) fn observation_matches_group(
    candidate: &TargetWorkloadGroupObservation,
    launch: &WorkloadGroupLaunch,
) -> bool {
    match &candidate.observation {
        WorkloadGroupObservation::Observed(group)
        | WorkloadGroupObservation::StaleConfiguration { group, .. } => {
            group.group_id == launch.group_id
        }
        WorkloadGroupObservation::Absent { group_id, .. }
        | WorkloadGroupObservation::Unknown { group_id, .. } => *group_id == launch.group_id,
    }
}
