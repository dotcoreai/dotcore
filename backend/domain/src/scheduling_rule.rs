//! Shared rules over scheduling rule declarations: the shape a rule must have and what removing
//! model deployments does to the rules that target them.
//!
//! The rules are pure value checks over declarations, so the model scheduler applying a rule
//! mutation and the site validating, tearing down or withdrawing deployments reach the same
//! answer.

use std::collections::BTreeSet;

use dotcore_proto::dotcore::scheduling::v1::{
    IdleRule, SchedulingRule, SwapGroupBackgroundWake, SwapGroupRule, scheduling_rule::Kind,
};

use crate::valid_id;

const MAX_DISPLAY_NAME_CHARS: usize = 128;

/// Checks the identity, display name, targets and settings of one rule declaration.
///
/// A rule has a valid identity, a positive generation, a display name of 1 to 128 characters
/// without control characters, no repeated target, and a kind. An idle rule must pause or wake,
/// and its idle time, when set, is positive. A swap group's background wake is one it knows.
pub fn validate_rule_shape(rule: &SchedulingRule) -> Result<(), SchedulingRuleShapeError> {
    if !valid_id(&rule.scheduling_rule_id) {
        return Err(SchedulingRuleShapeError::RuleId);
    }
    if rule.generation == 0 {
        return Err(SchedulingRuleShapeError::Generation);
    }
    let name = rule.display_name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_DISPLAY_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(SchedulingRuleShapeError::DisplayName);
    }

    let mut targets = BTreeSet::new();
    for deployment_id in &rule.model_deployment_ids {
        if !valid_id(deployment_id) {
            return Err(SchedulingRuleShapeError::TargetId);
        }
        if !targets.insert(deployment_id) {
            return Err(SchedulingRuleShapeError::DuplicateTarget(
                deployment_id.clone(),
            ));
        }
    }

    match &rule.kind {
        Some(Kind::Idle(idle)) => validate_idle_rule(idle),
        Some(Kind::SwapGroup(swap)) => validate_swap_group(swap),
        None => Err(SchedulingRuleShapeError::Kind),
    }
}

/// Removes every given deployment from the rules that target it and raises the generation of each
/// rule that changed. A rule left without targets stays.
///
/// Returns the identities of the changed rules.
pub fn remove_deployments(
    rules: &mut [SchedulingRule],
    deployment_ids: &BTreeSet<&str>,
) -> Vec<String> {
    let mut changed = Vec::new();
    for rule in rules {
        let before = rule.model_deployment_ids.len();
        rule.model_deployment_ids
            .retain(|id| !deployment_ids.contains(id.as_str()));
        if rule.model_deployment_ids.len() != before {
            rule.generation = rule.generation.saturating_add(1);
            changed.push(rule.scheduling_rule_id.clone());
        }
    }
    changed
}

/// Why a scheduling rule declaration is invalid.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SchedulingRuleShapeError {
    #[error("scheduling rule ID must match [a-z][a-z0-9-]{{0,62}}")]
    RuleId,

    #[error("scheduling rule generation must be positive")]
    Generation,

    #[error("scheduling rule display name must have 1 to 128 characters and no control characters")]
    DisplayName,

    #[error("scheduling rule target must be a model deployment ID")]
    TargetId,

    #[error("scheduling rule targets model deployment {0:?} more than once")]
    DuplicateTarget(String),

    #[error("scheduling rule must have a kind")]
    Kind,

    #[error("idle rule must pause after an idle time, wake on request, or both")]
    IdleRuleDoesNothing,

    #[error("idle rule idle time must be positive")]
    IdleTime,

    #[error("swap group background wake {0} is unknown")]
    BackgroundWake(i32),
}

fn validate_idle_rule(idle: &IdleRule) -> Result<(), SchedulingRuleShapeError> {
    match &idle.pause_after_idle {
        Some(duration) => {
            let valid = duration.seconds >= 0
                && (0..1_000_000_000).contains(&duration.nanos)
                && (duration.seconds > 0 || duration.nanos > 0);
            if valid {
                Ok(())
            } else {
                Err(SchedulingRuleShapeError::IdleTime)
            }
        }
        None if idle.wake_on_request => Ok(()),
        None => Err(SchedulingRuleShapeError::IdleRuleDoesNothing),
    }
}

fn validate_swap_group(swap: &SwapGroupRule) -> Result<(), SchedulingRuleShapeError> {
    SwapGroupBackgroundWake::try_from(swap.background_wake)
        .map(|_| ())
        .map_err(|_| SchedulingRuleShapeError::BackgroundWake(swap.background_wake))
}

#[cfg(test)]
mod tests {
    use dotcore_proto::google::protobuf::Duration;

    use super::*;

    #[test]
    fn accepts_idle_rules_that_pause_wake_or_both() {
        for (pause, wake) in [(Some(60), false), (None, true), (Some(60), true)] {
            let rule = rule("rule-1", &["model-a"], pause, wake);
            assert_eq!(validate_rule_shape(&rule), Ok(()), "{pause:?} {wake}");
        }
    }

    #[test]
    fn accepts_swap_groups_with_a_known_background_wake() {
        for background_wake in [
            SwapGroupBackgroundWake::Unspecified,
            SwapGroupBackgroundWake::Swap,
        ] {
            let rule = swap_group("rule-1", &["model-a", "model-b"], background_wake as i32);
            assert_eq!(validate_rule_shape(&rule), Ok(()), "{background_wake:?}");
        }
        assert_eq!(
            validate_rule_shape(&swap_group("rule-1", &[], 0)),
            Ok(()),
            "a swap group left without members stays valid"
        );
    }

    #[test]
    fn rejects_swap_groups_with_invalid_shape() {
        assert_eq!(
            validate_rule_shape(&swap_group("rule-1", &["model-a"], 7)),
            Err(SchedulingRuleShapeError::BackgroundWake(7))
        );
        assert_eq!(
            validate_rule_shape(&swap_group("rule-1", &["model-a", "model-a"], 0)),
            Err(SchedulingRuleShapeError::DuplicateTarget(
                "model-a".to_owned()
            ))
        );
    }

    #[test]
    fn rejects_rules_with_invalid_shape() {
        let mut no_effect = rule("rule-1", &["model-a"], None, false);
        assert_eq!(
            validate_rule_shape(&no_effect),
            Err(SchedulingRuleShapeError::IdleRuleDoesNothing)
        );
        no_effect.kind = None;
        assert_eq!(
            validate_rule_shape(&no_effect),
            Err(SchedulingRuleShapeError::Kind)
        );
        assert_eq!(
            validate_rule_shape(&rule("rule-1", &["model-a"], Some(0), true)),
            Err(SchedulingRuleShapeError::IdleTime)
        );
        assert_eq!(
            validate_rule_shape(&rule("rule-1", &["model-a", "model-a"], None, true)),
            Err(SchedulingRuleShapeError::DuplicateTarget(
                "model-a".to_owned()
            ))
        );
        assert_eq!(
            validate_rule_shape(&rule("Rule 1", &[], None, true)),
            Err(SchedulingRuleShapeError::RuleId)
        );
        let mut unnamed = rule("rule-1", &[], None, true);
        unnamed.display_name = "  ".to_owned();
        assert_eq!(
            validate_rule_shape(&unnamed),
            Err(SchedulingRuleShapeError::DisplayName)
        );
    }

    #[test]
    fn removal_changes_only_rules_that_target_the_deployments() {
        let mut rules = vec![
            rule("rule-1", &["model-a", "model-b"], None, true),
            rule("rule-2", &["model-a"], None, true),
            rule("rule-3", &["model-b"], None, true),
            swap_group("rule-4", &["model-a", "model-c"], 0),
        ];

        let changed = remove_deployments(&mut rules, &BTreeSet::from(["model-a"]));

        assert_eq!(changed, ["rule-1", "rule-2", "rule-4"]);
        assert_eq!(rules[0].model_deployment_ids, ["model-b"]);
        assert_eq!(rules[0].generation, 2);
        assert!(rules[1].model_deployment_ids.is_empty());
        assert_eq!(rules[1].generation, 2);
        assert_eq!(rules[2].model_deployment_ids, ["model-b"]);
        assert_eq!(rules[2].generation, 1);
        assert_eq!(rules[3].model_deployment_ids, ["model-c"]);
        assert_eq!(rules[3].generation, 2);
    }

    fn rule(
        id: &str,
        targets: &[&str],
        pause_seconds: Option<i64>,
        wake_on_request: bool,
    ) -> SchedulingRule {
        SchedulingRule {
            scheduling_rule_id: id.to_owned(),
            display_name: format!("Rule {id}"),
            model_deployment_ids: targets.iter().map(|id| (*id).to_owned()).collect(),
            kind: Some(Kind::Idle(IdleRule {
                pause_after_idle: pause_seconds.map(|seconds| Duration { seconds, nanos: 0 }),
                wake_on_request,
            })),
            generation: 1,
        }
    }

    fn swap_group(id: &str, targets: &[&str], background_wake: i32) -> SchedulingRule {
        SchedulingRule {
            scheduling_rule_id: id.to_owned(),
            display_name: format!("Group {id}"),
            model_deployment_ids: targets.iter().map(|id| (*id).to_owned()).collect(),
            kind: Some(Kind::SwapGroup(SwapGroupRule { background_wake })),
            generation: 1,
        }
    }
}
