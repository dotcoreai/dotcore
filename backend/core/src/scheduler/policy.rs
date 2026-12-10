//! What the scheduling rules ask of each deployment they target, resolved from every rule at once.
//!
//! The scheduler resolves the rules each time they change, so its decisions and its status reads
//! look up one deployment's policy instead of scanning rules of every kind. A deployment no rule
//! targets has no policy, and is never paused or woken by the scheduler.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::scheduling::v1::{SchedulingRule, scheduling_rule::Kind};

use super::idle::pause_after_idle;

/// The policy of every deployment a rule targets, by identity.
#[derive(Debug, Default, PartialEq)]
pub(super) struct SchedulingPolicy {
    deployments: BTreeMap<ModelDeploymentId, DeploymentPolicy>,
}

impl SchedulingPolicy {
    /// Resolves `rules` into one policy per targeted deployment. Accepted rules target a
    /// deployment with at most one rule of each kind; should two, the first declared applies.
    pub(super) fn resolve(rules: &[SchedulingRule]) -> Self {
        let mut deployments = BTreeMap::<ModelDeploymentId, DeploymentPolicy>::new();
        let mut idle_targets = BTreeSet::new();
        for rule in rules {
            let Some(kind) = &rule.kind else {
                continue;
            };
            let targets = rule.model_deployment_ids.iter().cloned();
            for deployment_id in targets.map(ModelDeploymentId) {
                let policy = deployments.entry(deployment_id.clone()).or_default();
                match kind {
                    Kind::Idle(idle) => {
                        if idle_targets.insert(deployment_id) {
                            policy.idle_time = pause_after_idle(idle);
                            policy.wakes_on_request |= idle.wake_on_request;
                        }
                    }
                    Kind::SwapGroup(_) => {
                        if policy.swap_group.is_none() {
                            policy.swap_group = Some(rule.scheduling_rule_id.clone());
                            policy.wakes_on_request = true;
                        }
                    }
                }
            }
        }
        Self { deployments }
    }

    /// The policy of `deployment_id`; none when no rule targets it.
    pub(super) fn deployment(
        &self,
        deployment_id: &ModelDeploymentId,
    ) -> Option<&DeploymentPolicy> {
        self.deployments.get(deployment_id)
    }

    /// Whether a rule wakes `deployment_id` when a request needs it.
    pub(super) fn wakes_on_request(&self, deployment_id: &ModelDeploymentId) -> bool {
        self.deployment(deployment_id)
            .is_some_and(|policy| policy.wakes_on_request)
    }

    /// The idle time after which `deployment_id` pauses; none when no rule pauses it.
    pub(super) fn idle_time(&self, deployment_id: &ModelDeploymentId) -> Option<Duration> {
        self.deployment(deployment_id)
            .and_then(|policy| policy.idle_time)
    }

    /// The swap group `deployment_id` belongs to, by rule identity; none outside every group.
    pub(super) fn swap_group(&self, deployment_id: &ModelDeploymentId) -> Option<&str> {
        self.deployment(deployment_id)
            .and_then(|policy| policy.swap_group.as_deref())
    }

    /// Every member of the swap group `group`, by identity.
    pub(super) fn swap_group_members<'a>(
        &'a self,
        group: &'a str,
    ) -> impl Iterator<Item = &'a ModelDeploymentId> {
        self.deployments
            .iter()
            .filter(move |(_, policy)| policy.swap_group.as_deref() == Some(group))
            .map(|(deployment_id, _)| deployment_id)
    }

    /// Every deployment a rule pauses once idle, with its idle time.
    pub(super) fn idle_times(&self) -> impl Iterator<Item = (&ModelDeploymentId, Duration)> {
        self.deployments
            .iter()
            .filter_map(|(deployment_id, policy)| Some((deployment_id, policy.idle_time?)))
    }

    /// Every deployment a rule wakes when a request needs it.
    pub(super) fn woken_on_request(&self) -> impl Iterator<Item = &ModelDeploymentId> {
        self.deployments
            .iter()
            .filter(|(_, policy)| policy.wakes_on_request)
            .map(|(deployment_id, _)| deployment_id)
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
}

#[cfg(test)]
mod tests {
    use dotcore_proto::{
        dotcore::scheduling::v1::{IdleRule, SwapGroupRule},
        google::protobuf,
    };

    use super::*;
    use crate::serving_state::deployment_id_for_test;

    #[test]
    fn a_swap_group_member_with_no_idle_rule_wakes_on_request_and_never_idles() {
        let policy = SchedulingPolicy::resolve(&[swap_group("rule-1", &["model-a"])]);

        assert_eq!(
            policy.deployment(&deployment_id_for_test("model-a")),
            Some(&DeploymentPolicy {
                idle_time: None,
                wakes_on_request: true,
                swap_group: Some("rule-1".to_owned()),
            })
        );
        assert_eq!(policy.idle_times().count(), 0);
        assert_eq!(
            policy
                .woken_on_request()
                .map(ModelDeploymentId::as_str)
                .collect::<Vec<_>>(),
            ["model-a"]
        );
    }

    #[test]
    fn group_members_are_found_by_their_swap_group() {
        let policy = SchedulingPolicy::resolve(&[
            swap_group("rule-1", &["model-a", "model-b"]),
            swap_group("rule-2", &["model-c"]),
            idle("rule-3", &["model-d"], Some(60), true),
        ]);

        assert_eq!(
            policy.swap_group(&deployment_id_for_test("model-b")),
            Some("rule-1")
        );
        assert_eq!(policy.swap_group(&deployment_id_for_test("model-d")), None);
        assert_eq!(
            policy
                .swap_group_members("rule-1")
                .map(ModelDeploymentId::as_str)
                .collect::<Vec<_>>(),
            ["model-a", "model-b"]
        );
    }

    #[test]
    fn an_idle_rule_adds_its_idle_time_to_a_swap_group_member() {
        let policy = SchedulingPolicy::resolve(&[
            idle("rule-1", &["model-a", "model-b"], Some(60), false),
            swap_group("rule-2", &["model-a"]),
        ]);

        assert_eq!(
            policy.deployment(&deployment_id_for_test("model-a")),
            Some(&DeploymentPolicy {
                idle_time: Some(Duration::from_secs(60)),
                wakes_on_request: true,
                swap_group: Some("rule-2".to_owned()),
            })
        );
        assert_eq!(
            policy.deployment(&deployment_id_for_test("model-b")),
            Some(&DeploymentPolicy {
                idle_time: Some(Duration::from_secs(60)),
                wakes_on_request: false,
                swap_group: None,
            })
        );
        assert_eq!(
            policy
                .idle_times()
                .map(|(id, idle_time)| (id.as_str(), idle_time))
                .collect::<Vec<_>>(),
            [
                ("model-a", Duration::from_secs(60)),
                ("model-b", Duration::from_secs(60))
            ]
        );
        assert_eq!(
            policy
                .woken_on_request()
                .map(ModelDeploymentId::as_str)
                .collect::<Vec<_>>(),
            ["model-a"]
        );
    }

    #[test]
    fn idle_rules_resolve_as_declared_and_untargeted_deployments_have_no_policy() {
        let policy = SchedulingPolicy::resolve(&[
            idle("rule-1", &["pauses"], Some(30), false),
            idle("rule-2", &["wakes"], None, true),
            idle("rule-3", &["pauses"], Some(90), true),
        ]);

        assert_eq!(
            policy.idle_time(&deployment_id_for_test("pauses")),
            Some(Duration::from_secs(30))
        );
        assert!(!policy.wakes_on_request(&deployment_id_for_test("pauses")));
        assert_eq!(policy.idle_time(&deployment_id_for_test("wakes")), None);
        assert!(policy.wakes_on_request(&deployment_id_for_test("wakes")));
        assert_eq!(
            policy.deployment(&deployment_id_for_test("untargeted")),
            None
        );
        assert!(!policy.wakes_on_request(&deployment_id_for_test("untargeted")));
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

    fn swap_group(id: &str, targets: &[&str]) -> SchedulingRule {
        rule(id, targets, Kind::SwapGroup(SwapGroupRule {}))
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
