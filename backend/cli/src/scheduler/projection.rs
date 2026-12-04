//! The words and documents shown for a scheduling rule: its idle time, its targets by deployment
//! name, and the live status of each target.
//!
//! A YAML document is the manager's own rule view with the display names of the targeted model
//! deployments added beside it.

use std::collections::{BTreeMap, HashMap};

use dotcore_proto::{
    dotcore::{
        model::v1::ModelDeployment,
        scheduling::v1::{
            IdleRule, SchedulingRule, SchedulingRuleMemberStatus, SchedulingRuleView,
            SwapGroupBackgroundWake, scheduling_rule::Kind,
        },
    },
    google::protobuf::Duration as ProtoDuration,
};
use serde::Serialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{management::single_line, reference::Referable};

/// Model deployment display names by id, so a rule shows its targets by name.
#[derive(Debug, Default)]
pub(super) struct DeploymentNames {
    names: HashMap<String, String>,
}

impl DeploymentNames {
    /// Collects the names of the deployments.
    pub(super) fn of(deployments: &[ModelDeployment]) -> Self {
        Self {
            names: deployments
                .iter()
                .map(|deployment| {
                    (
                        deployment.model_deployment_id.clone(),
                        deployment.name().to_owned(),
                    )
                })
                .collect(),
        }
    }

    /// The deployment's name when the deployment is known.
    fn known(&self, id: &str) -> Option<&str> {
        self.names.get(id).map(String::as_str)
    }

    /// The deployment's name, or its id when the deployment is not known.
    pub(super) fn display<'a>(&'a self, id: &'a str) -> &'a str {
        self.names.get(id).map_or(id, String::as_str)
    }
}

/// One rule view as the manager returns it, with the names of the model deployments it targets.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RuleDocument {
    #[serde(flatten)]
    view: SchedulingRuleView,

    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    model_deployment_display_names: BTreeMap<String, String>,
}

impl RuleDocument {
    /// Wraps a view with the names of the targets the site knows by name.
    pub(super) fn new(view: SchedulingRuleView, names: &DeploymentNames) -> Self {
        let targeted = view
            .rule
            .iter()
            .flat_map(|rule| &rule.model_deployment_ids)
            .chain(
                view.members
                    .iter()
                    .map(|member| &member.model_deployment_id),
            );
        let model_deployment_display_names = targeted
            .filter_map(|id| Some((id.clone(), names.known(id)?.to_owned())))
            .collect();
        Self {
            view,
            model_deployment_display_names,
        }
    }
}

/// The rules of the site, shaped as the manager's list response.
#[derive(Debug, Serialize)]
pub(super) struct RuleListDocument {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    rules: Vec<RuleDocument>,
}

impl RuleListDocument {
    /// Lists the views in the manager's order.
    pub(super) fn new(views: Vec<SchedulingRuleView>, names: &DeploymentNames) -> Self {
        Self {
            rules: views
                .into_iter()
                .map(|view| RuleDocument::new(view, names))
                .collect(),
        }
    }
}

impl Referable for SchedulingRuleView {
    fn id(&self) -> &str {
        self.rule
            .as_ref()
            .map_or("", |rule| rule.scheduling_rule_id.as_str())
    }

    fn name(&self) -> &str {
        self.rule
            .as_ref()
            .map_or("", |rule| rule.display_name.as_str())
    }
}

/// The idle settings of a rule, or `None` for another kind.
pub(super) fn idle_of(rule: &SchedulingRule) -> Option<&IdleRule> {
    match rule.kind.as_ref()? {
        Kind::Idle(idle) => Some(idle),
        Kind::SwapGroup(_) => None,
    }
}

/// How a swap group's background wake reads, or `None` for another kind.
pub(super) fn background_wake_label(rule: &SchedulingRule) -> Option<&'static str> {
    match rule.kind.as_ref()? {
        Kind::SwapGroup(group) => Some(
            if group.background_wake() == SwapGroupBackgroundWake::Swap {
                "swap"
            } else {
                "if it fits"
            },
        ),
        Kind::Idle(_) => None,
    }
}

/// Parses an idle time such as `90s`, `30m` or `1h30m` into a positive duration.
pub(super) fn parse_idle_time(text: &str) -> Result<ProtoDuration, String> {
    let mut seconds = 0u64;
    let mut digits = String::new();
    for character in text.chars() {
        if character.is_ascii_digit() {
            digits.push(character);
            continue;
        }
        let unit = match character {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => {
                return Err(format!(
                    "{text:?} is not an idle time such as 90s, 30m or 1h30m"
                ));
            }
        };
        let count = digits
            .parse::<u64>()
            .map_err(|_| format!("{text:?} is not an idle time such as 90s, 30m or 1h30m"))?;
        digits.clear();
        seconds = count
            .checked_mul(unit)
            .and_then(|added| seconds.checked_add(added))
            .ok_or_else(|| format!("{text:?} is too long"))?;
    }
    if !digits.is_empty() || seconds == 0 {
        return Err(format!(
            "{text:?} is not an idle time such as 90s, 30m or 1h30m; it must be above zero"
        ));
    }
    let seconds = i64::try_from(seconds).map_err(|_| format!("{text:?} is too long"))?;
    Ok(ProtoDuration { seconds, nanos: 0 })
}

/// The idle time as the operator types it, for example `1h30m`; empty when the rule never
/// pauses.
pub(super) fn idle_time_label(idle: Option<&IdleRule>) -> String {
    let Some(duration) = idle.and_then(|idle| idle.pause_after_idle.as_ref()) else {
        return String::new();
    };
    let seconds = u64::try_from(duration.seconds).unwrap_or(0);
    let mut label = String::new();
    for (unit, count) in [
        ("h", seconds / 3600),
        ("m", seconds % 3600 / 60),
        ("s", seconds % 60),
        ("ms", u64::try_from(duration.nanos / 1_000_000).unwrap_or(0)),
    ] {
        if count > 0 {
            label.push_str(&format!("{count}{unit}"));
        }
    }
    label
}

/// The status word of one target.
pub(super) fn member_state(member: &SchedulingRuleMemberStatus) -> &'static str {
    if member.draining {
        "Draining"
    } else if member.waking {
        "Waking"
    } else if member.sleeping {
        "Sleeping"
    } else {
        "Awake"
    }
}

/// When the target next pauses by rule, as a UTC time; empty when none is pending.
pub(super) fn pauses_at_label(member: &SchedulingRuleMemberStatus) -> String {
    member
        .pauses_at
        .as_ref()
        .and_then(|at| {
            OffsetDateTime::from_unix_timestamp(at.seconds)
                .ok()?
                .format(&Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

/// The kind word of a rule.
pub(super) fn kind_label(rule: &SchedulingRule) -> &'static str {
    match rule.kind {
        Some(Kind::Idle(_)) => "Idle",
        Some(Kind::SwapGroup(_)) => "Swap group",
        None => "Unknown",
    }
}

/// The target names of a rule, joined for one table cell.
pub(super) fn target_names(rule: &SchedulingRule, names: &DeploymentNames) -> String {
    rule.model_deployment_ids
        .iter()
        .map(|id| single_line(names.display(id)))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(text: &str) -> Result<i64, String> {
        parse_idle_time(text).map(|duration| duration.seconds)
    }

    fn idle(seconds: i64, nanos: i32) -> IdleRule {
        IdleRule {
            pause_after_idle: Some(ProtoDuration { seconds, nanos }),
            wake_on_request: false,
        }
    }

    #[test]
    fn idle_times_parse_hours_minutes_and_seconds() {
        assert_eq!(seconds("90s"), Ok(90));
        assert_eq!(seconds("30m"), Ok(1800));
        assert_eq!(seconds("1h30m"), Ok(5400));
        assert_eq!(seconds("2h5m10s"), Ok(7510));
    }

    #[test]
    fn idle_times_without_a_positive_whole_value_are_refused() {
        for text in ["", "0s", "0h0m", "30", "m", "1d", "1.5h", "-5m", "1h 30m"] {
            assert!(seconds(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn idle_times_show_as_typed_and_empty_when_the_rule_never_pauses() {
        assert_eq!(idle_time_label(Some(&idle(5400, 0))), "1h30m");
        assert_eq!(idle_time_label(Some(&idle(45, 0))), "45s");
        assert_eq!(idle_time_label(Some(&idle(3600, 500_000_000))), "1h500ms");
        assert_eq!(idle_time_label(Some(&IdleRule::default())), "");
        assert_eq!(idle_time_label(None), "");
    }
}
