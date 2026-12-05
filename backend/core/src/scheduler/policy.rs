//! What the scheduling rules ask of each deployment they target, resolved from every rule at once.
//!
//! The scheduler resolves the rules each time they change, so its decisions and its status reads
//! look up one deployment's policy instead of scanning rules of every kind. A deployment no rule
//! targets has no policy, and is never paused or woken by the scheduler.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use dotcore_proto::dotcore::scheduling::v1::{
    SchedulingRule, SwapGroupBackgroundWake, scheduling_rule::Kind,
};

use super::idle::pause_after_idle;

/// The policy of every deployment a rule targets, by identity.
#[derive(Debug, Default, PartialEq)]
pub(super) struct SchedulingPolicy {
    deployments: BTreeMap<String, DeploymentPolicy>,
}

impl SchedulingPolicy {
    /// Resolves `rules` into one policy per targeted deployment. Accepted rules target a
    /// deployment with at most one rule of each kind; should two, the first declared applies.
    pub(super) fn resolve(rules: &[SchedulingRule]) -> Self {
        let mut deployments = BTreeMap::<String, DeploymentPolicy>::new();
        let mut idle_targets = BTreeSet::new();
        for rule in rules {
            let Some(kind) = &rule.kind else {
                continue;
            };
            for deployment_id in &rule.model_deployment_ids {
                let policy = deployments.entry(deployment_id.clone()).or_default();
                match kind {
                    Kind::Idle(idle) => {
                        if idle_targets.insert(deployment_id) {
                            policy.idle_time = pause_after_idle(idle);
                            policy.wakes_on_request |= idle.wake_on_request;
                        }
                    }
                    Kind::SwapGroup(swap) => {
                        if policy.swap_group.is_none() {
                            policy.swap_group = Some(rule.scheduling_rule_id.clone());
                            policy.background_wake = BackgroundWake::from(swap.background_wake());
                            policy.wakes_on_request = true;
                        }
                    }
                }
            }
        }
        Self { deployments }
    }

    /// The policy of `deployment_id`; none when no rule targets it.
    pub(super) fn deployment(&self, deployment_id: &str) -> Option<&DeploymentPolicy> {
        self.deployments.get(deployment_id)
    }

    /// Whether a rule wakes `deployment_id` when a request needs it.
    pub(super) fn wakes_on_request(&self, deployment_id: &str) -> bool {
        self.deployment(deployment_id)
            .is_some_and(|policy| policy.wakes_on_request)
    }

    /// The idle time after which `deployment_id` pauses; none when no rule pauses it.
    pub(super) fn idle_time(&self, deployment_id: &str) -> Option<Duration> {
        self.deployment(deployment_id)
            .and_then(|policy| policy.idle_time)
    }

    /// The swap group `deployment_id` belongs to, by rule identity; none outside every group.
    pub(super) fn swap_group(&self, deployment_id: &str) -> Option<&str> {
        self.deployment(deployment_id)
            .and_then(|policy| policy.swap_group.as_deref())
    }

    /// Every member of the swap group `group`, by identity.
    pub(super) fn swap_group_members<'a>(
        &'a self,
        group: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        self.deployments
            .iter()
            .filter(move |(_, policy)| policy.swap_group.as_deref() == Some(group))
            .map(|(deployment_id, _)| deployment_id.as_str())
    }

    /// How far a wake of `deployment_id` that no request waits for may go.
    pub(super) fn background_wake(&self, deployment_id: &str) -> BackgroundWake {
        self.deployment(deployment_id)
            .map(|policy| policy.background_wake)
            .unwrap_or_default()
    }

    /// Every deployment a rule pauses once idle, with its idle time.
    pub(super) fn idle_times(&self) -> impl Iterator<Item = (&str, Duration)> {
        self.deployments
            .iter()
            .filter_map(|(deployment_id, policy)| Some((deployment_id.as_str(), policy.idle_time?)))
    }

    /// Every deployment a rule wakes when a request needs it.
    pub(super) fn woken_on_request(&self) -> impl Iterator<Item = &str> {
        self.deployments
            .iter()
            .filter(|(_, policy)| policy.wakes_on_request)
            .map(|(deployment_id, _)| deployment_id.as_str())
    }
}

/// What the rules targeting one deployment ask of the scheduler.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct DeploymentPolicy {
    /// The idle time after which the deployment pauses; none when no rule pauses it.
    pub(super) idle_time: Option<Duration>,

    /// Whether a request for the deployment while it's paused wakes it: an idle rule that wakes
    /// on request, or membership in a swap group.
    pub(super) wakes_on_request: bool,

    /// The swap group the deployment belongs to, by rule identity.
    pub(super) swap_group: Option<String>,

    /// How far a wake that no request waits for may go.
    pub(super) background_wake: BackgroundWake,
}

/// How far a wake that no request waits for may go, from least to most. A deployment in no swap
/// group never pauses anyone to wake, so either step wakes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum BackgroundWake {
    /// Wake only when the deployment fits without pausing anyone.
    #[default]
    WhenItFits,

    /// Wake and pause other swap group members to make room.
    Swap,
}

impl From<SwapGroupBackgroundWake> for BackgroundWake {
    fn from(value: SwapGroupBackgroundWake) -> Self {
        match value {
            SwapGroupBackgroundWake::Unspecified => Self::WhenItFits,
            SwapGroupBackgroundWake::Swap => Self::Swap,
        }
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::{
        dotcore::scheduling::v1::{IdleRule, SwapGroupRule},
        google::protobuf,
    };

    use super::*;

    #[test]
    fn a_swap_group_member_with_no_idle_rule_wakes_on_request_and_never_idles() {
        let policy = SchedulingPolicy::resolve(&[swap_group("rule-1", &["model-a"], false)]);

        assert_eq!(
            policy.deployment("model-a"),
            Some(&DeploymentPolicy {
                idle_time: None,
                wakes_on_request: true,
                swap_group: Some("rule-1".to_owned()),
                background_wake: BackgroundWake::WhenItFits,
            })
        );
        assert_eq!(policy.idle_times().count(), 0);
        assert_eq!(policy.woken_on_request().collect::<Vec<_>>(), ["model-a"]);
    }

    #[test]
    fn group_members_are_found_by_their_swap_group() {
        let policy = SchedulingPolicy::resolve(&[
            swap_group("rule-1", &["model-a", "model-b"], true),
            swap_group("rule-2", &["model-c"], false),
            idle("rule-3", &["model-d"], Some(60), true),
        ]);

        assert_eq!(policy.swap_group("model-b"), Some("rule-1"));
        assert_eq!(policy.swap_group("model-d"), None);
        assert_eq!(
            policy.swap_group_members("rule-1").collect::<Vec<_>>(),
            ["model-a", "model-b"]
        );
        assert_eq!(policy.background_wake("model-a"), BackgroundWake::Swap);
        assert_eq!(
            policy.background_wake("model-c"),
            BackgroundWake::WhenItFits
        );
        assert_eq!(
            policy.background_wake("model-d"),
            BackgroundWake::WhenItFits
        );
    }

    #[test]
    fn an_idle_rule_adds_its_idle_time_to_a_swap_group_member() {
        let policy = SchedulingPolicy::resolve(&[
            idle("rule-1", &["model-a", "model-b"], Some(60), false),
            swap_group("rule-2", &["model-a"], true),
        ]);

        assert_eq!(
            policy.deployment("model-a"),
            Some(&DeploymentPolicy {
                idle_time: Some(Duration::from_secs(60)),
                wakes_on_request: true,
                swap_group: Some("rule-2".to_owned()),
                background_wake: BackgroundWake::Swap,
            })
        );
        assert_eq!(
            policy.deployment("model-b"),
            Some(&DeploymentPolicy {
                idle_time: Some(Duration::from_secs(60)),
                wakes_on_request: false,
                swap_group: None,
                background_wake: BackgroundWake::WhenItFits,
            })
        );
        assert_eq!(
            policy.idle_times().collect::<Vec<_>>(),
            [
                ("model-a", Duration::from_secs(60)),
                ("model-b", Duration::from_secs(60))
            ]
        );
        assert_eq!(policy.woken_on_request().collect::<Vec<_>>(), ["model-a"]);
    }

    #[test]
    fn idle_rules_resolve_as_declared_and_untargeted_deployments_have_no_policy() {
        let policy = SchedulingPolicy::resolve(&[
            idle("rule-1", &["pauses"], Some(30), false),
            idle("rule-2", &["wakes"], None, true),
            idle("rule-3", &["pauses"], Some(90), true),
        ]);

        assert_eq!(policy.idle_time("pauses"), Some(Duration::from_secs(30)));
        assert!(!policy.wakes_on_request("pauses"));
        assert_eq!(policy.idle_time("wakes"), None);
        assert!(policy.wakes_on_request("wakes"));
        assert_eq!(policy.deployment("untargeted"), None);
        assert!(!policy.wakes_on_request("untargeted"));
    }

    fn idle(
        id: &str,
        targets: &[&str],
        pause_seconds: Option<i64>,
        wake_on_request: bool,
    ) -> SchedulingRule {
        rule(
            id,
            targets,
            Kind::Idle(IdleRule {
                pause_after_idle: pause_seconds
                    .map(|seconds| protobuf::Duration { seconds, nanos: 0 }),
                wake_on_request,
            }),
        )
    }

    fn swap_group(id: &str, targets: &[&str], background_swaps: bool) -> SchedulingRule {
        let background_wake = if background_swaps {
            SwapGroupBackgroundWake::Swap
        } else {
            SwapGroupBackgroundWake::Unspecified
        };
        rule(
            id,
            targets,
            Kind::SwapGroup(SwapGroupRule {
                background_wake: background_wake as i32,
            }),
        )
    }

    fn rule(id: &str, targets: &[&str], kind: Kind) -> SchedulingRule {
        SchedulingRule {
            scheduling_rule_id: id.to_owned(),
            display_name: format!("Rule {id}"),
            model_deployment_ids: targets.iter().map(|id| (*id).to_owned()).collect(),
            kind: Some(kind),
            generation: 1,
        }
    }
}
