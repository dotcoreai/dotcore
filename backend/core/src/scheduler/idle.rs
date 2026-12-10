//! When an idle rule pauses each deployment it targets.
//!
//! A deployment's idle time counts from the latest of its last finished request, the moment it
//! became ready and the scheduler's start. It pauses once that idle time reaches its rule's, but
//! only while it is ready, nothing is in flight and no pause is already under way.

use std::time::Duration;

use dotcore_proto::dotcore::scheduling::v1::IdleRule;
use tokio::time::Instant;

use crate::serving_state::activity::DeploymentActivity;

/// When a deployment with `activity` pauses after `idle_time`, counting from no earlier than
/// `started`; none while it isn't ready, has a request in flight or is closed for a pause.
pub(super) fn pause_deadline(
    activity: &DeploymentActivity,
    idle_time: Duration,
    started: Instant,
) -> Option<Instant> {
    let ready_since = activity.ready_since?;
    if activity.in_flight > 0 || activity.is_closed() {
        return None;
    }
    let idle_since = [Some(ready_since), activity.last_finished, Some(started)]
        .into_iter()
        .flatten()
        .max()?;
    Some(idle_since + idle_time)
}

/// The idle time after which `idle`'s deployments pause; none when it never pauses. An accepted
/// rule's idle time is positive; one that isn't never pauses.
pub(super) fn pause_after_idle(idle: &IdleRule) -> Option<Duration> {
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
    fn no_deadline_while_not_ready_busy_or_closed() {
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
                    closed_by: [crate::serving_state::activity::CloseOwner::Swap].into(),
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
