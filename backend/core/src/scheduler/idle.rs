//! When an idle rule pauses each deployment it targets.
//!
//! A deployment's idle time counts from the latest of its last finished request, the moment it
//! became ready and the scheduler's start. It pauses once that idle time reaches its rule's, but
//! only while it is ready, nothing is in flight and no pause is already under way.

use std::{collections::BTreeMap, time::Duration};

use dotcore_proto::dotcore::scheduling::v1::{IdleRule, SchedulingRule, scheduling_rule::Kind};
use tokio::time::Instant;

use crate::router::activity::DeploymentActivity;

/// The idle time after which each deployment an idle rule targets pauses, by identity; a
/// deployment whose rule never pauses is absent.
pub(super) fn idle_times(rules: &[SchedulingRule]) -> BTreeMap<&str, Duration> {
    rules
        .iter()
        .filter_map(|rule| {
            let idle_time = idle_rule(rule).and_then(pause_after_idle)?;
            Some(
                rule.model_deployment_ids
                    .iter()
                    .map(move |deployment_id| (deployment_id.as_str(), idle_time)),
            )
        })
        .flatten()
        .collect()
}

/// When a deployment with `activity` pauses after `idle_time`, counting from no earlier than
/// `started`; none while it isn't ready, has a request in flight or is fenced for a pause.
pub(super) fn pause_deadline(
    activity: &DeploymentActivity,
    idle_time: Duration,
    started: Instant,
) -> Option<Instant> {
    let ready_since = activity.ready_since?;
    if activity.in_flight > 0 || activity.fenced {
        return None;
    }
    let idle_since = [Some(ready_since), activity.last_finished, Some(started)]
        .into_iter()
        .flatten()
        .max()?;
    Some(idle_since + idle_time)
}

/// Whether an idle rule in `rules` wakes `deployment_id` on request.
pub(super) fn wakes_on_request(rules: &[SchedulingRule], deployment_id: &str) -> bool {
    rules.iter().any(|rule| {
        idle_rule(rule).is_some_and(|idle| idle.wake_on_request)
            && rule
                .model_deployment_ids
                .iter()
                .any(|id| id == deployment_id)
    })
}

fn idle_rule(rule: &SchedulingRule) -> Option<&IdleRule> {
    match &rule.kind {
        Some(Kind::Idle(idle)) => Some(idle),
        None => None,
    }
}

/// An accepted rule's idle time is positive; one that isn't never pauses.
fn pause_after_idle(idle: &IdleRule) -> Option<Duration> {
    let duration = idle.pause_after_idle.as_ref()?;
    let seconds = u64::try_from(duration.seconds).ok()?;
    let nanos = u32::try_from(duration.nanos).ok()?;
    Some(Duration::new(seconds, nanos)).filter(|duration| !duration.is_zero())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_time_counts_from_the_latest_of_finished_ready_and_start() {
        let base = Instant::now();
        let at = |seconds| base + Duration::from_secs(seconds);
        let idle = Duration::from_secs(60);
        let activity = |ready, finished: Option<u64>| DeploymentActivity {
            ready_since: Some(at(ready)),
            last_finished: finished.map(at),
            ..Default::default()
        };

        assert_eq!(
            pause_deadline(&activity(10, Some(20)), idle, at(5)),
            Some(at(80))
        );
        assert_eq!(
            pause_deadline(&activity(30, Some(20)), idle, at(5)),
            Some(at(90))
        );
        assert_eq!(
            pause_deadline(&activity(10, None), idle, at(40)),
            Some(at(100))
        );
    }

    #[test]
    fn no_deadline_while_not_ready_busy_or_fenced() {
        let base = Instant::now();
        let ready = DeploymentActivity {
            ready_since: Some(base),
            ..Default::default()
        };
        let idle = Duration::from_secs(60);

        assert_eq!(
            pause_deadline(&DeploymentActivity::default(), idle, base),
            None
        );
        assert_eq!(
            pause_deadline(
                &DeploymentActivity {
                    in_flight: 1,
                    ..ready.clone()
                },
                idle,
                base
            ),
            None
        );
        assert_eq!(
            pause_deadline(
                &DeploymentActivity {
                    fenced: true,
                    ..ready.clone()
                },
                idle,
                base
            ),
            None
        );
        assert_eq!(
            pause_deadline(&ready, idle, base),
            Some(base + Duration::from_secs(60))
        );
    }
}
