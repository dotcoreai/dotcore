//! Model-scheduler-scoped access to scheduling rules in the site store, with the checks a rule
//! passes before it is accepted.
//!
//! Every change runs as one site transaction: a rule is created, replaced or deleted only when it
//! is well formed, targets existing local deployments that aren't being torn down, and leaves each
//! deployment with at most one rule of each kind. Replacing and deleting apply only to the
//! generation the caller read, so concurrent edits never overwrite each other.

use dotcore_domain::scheduling_rule::{SchedulingRuleShapeError, validate_rule_shape};
use dotcore_proto::dotcore::{
    model::v1::ModelDeploymentDesiredState,
    scheduling::v1::{SchedulingRule, scheduling_rule::Kind},
    site::v1::Site,
};
use dotcore_site::repository::{
    SchedulingSiteTransaction, ScopedSiteMutationError, SiteRepository, SiteRepositoryError,
};

use super::lifecycle::LifecycleError;
use crate::model::controller::is_upstream_deployment;

/// Scheduling rule access to the shared site store.
#[derive(Clone)]
pub(super) struct SchedulingRuleRepository {
    site: SiteRepository,
}

impl SchedulingRuleRepository {
    pub(super) fn new(site: SiteRepository) -> Self {
        Self { site }
    }

    /// Returns the rules the site holds now.
    pub(super) fn rules(&self) -> Result<Vec<SchedulingRule>, SchedulingRuleError> {
        self.site
            .with_site(|site| site.scheduling_rules.clone())
            .map_err(site_error)
    }

    /// Calls `observer` with every accepted site, synchronously with its acceptance.
    pub(super) fn observe_changes(&self, observer: impl Fn(&Site) + Send + Sync + 'static) {
        self.site
            .register_change_observer(std::sync::Arc::new(observer));
    }

    /// Accepts a new rule with a newly allocated identity and generation one.
    pub(super) fn create(
        &self,
        display_name: String,
        model_deployment_ids: Vec<String>,
        kind: Option<Kind>,
    ) -> Result<SchedulingRule, SchedulingRuleError> {
        self.site
            .mutate_scheduling_rules(|transaction| {
                let rule = SchedulingRule {
                    scheduling_rule_id: transaction.allocate_rule_id(),
                    display_name,
                    model_deployment_ids,
                    kind,
                    generation: 1,
                };
                validate_rule(transaction, &rule)?;
                transaction.rules.push(rule.clone());
                Ok(rule)
            })
            .map_err(scoped_error)
    }

    /// Replaces a rule's name, targets and settings at its exact generation; its kind stays.
    pub(super) fn replace(
        &self,
        rule_id: &str,
        expected_generation: u64,
        display_name: String,
        model_deployment_ids: Vec<String>,
        kind: Option<Kind>,
    ) -> Result<SchedulingRule, SchedulingRuleError> {
        self.site
            .mutate_scheduling_rules(|transaction| {
                let index = rule_at_generation(transaction, rule_id, expected_generation)?;
                let rule = SchedulingRule {
                    scheduling_rule_id: rule_id.to_owned(),
                    display_name,
                    model_deployment_ids,
                    kind,
                    generation: expected_generation.saturating_add(1),
                };
                validate_rule(transaction, &rule)?;
                transaction.rules[index] = rule.clone();
                Ok(rule)
            })
            .map_err(scoped_error)
    }

    /// Deletes a rule at its exact generation.
    pub(super) fn delete(
        &self,
        rule_id: &str,
        expected_generation: u64,
    ) -> Result<(), SchedulingRuleError> {
        self.site
            .mutate_scheduling_rules(|transaction| {
                let index = rule_at_generation(transaction, rule_id, expected_generation)?;
                transaction.rules.remove(index);
                Ok(())
            })
            .map_err(scoped_error)
    }
}

/// Why a scheduling rule change or read was refused or failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SchedulingRuleError {
    #[error("scheduling rule {0:?} was not found")]
    NotFound(String),

    #[error(transparent)]
    InvalidShape(#[from] SchedulingRuleShapeError),

    #[error("model deployment {0:?} does not exist; target an existing local model deployment")]
    UnknownDeployment(String),

    #[error(
        "model deployment {0:?} is an upstream deployment; scheduling rules target local model \
         deployments only"
    )]
    UpstreamDeployment(String),

    #[error("model deployment {0:?} is being torn down and can't be targeted")]
    TearingDown(String),

    #[error(
        "model deployment {deployment_id:?} is already targeted by {kind} {rule_id:?}; remove it \
         from that rule first"
    )]
    AlreadyTargeted {
        deployment_id: String,
        kind: &'static str,
        rule_id: String,
    },

    #[error("scheduling rule expected generation must be positive")]
    MissingGeneration,

    #[error(
        "scheduling rule {rule_id:?} is at generation {current}, not {expected}; read it again and \
         retry"
    )]
    StaleGeneration {
        rule_id: String,
        expected: u64,
        current: u64,
    },

    #[error("scheduling rule change was accepted but writing the site failed")]
    Persistence(#[source] SiteRepositoryError),

    #[error("the site store is unavailable")]
    Unavailable,

    #[error("the site repository failed")]
    Repository(#[source] SiteRepositoryError),

    #[error("model deployment states could not be read")]
    Lifecycle(#[source] LifecycleError),
}

/// Finds the rule `rule_id` and checks it is at `expected_generation`.
fn rule_at_generation(
    transaction: &SchedulingSiteTransaction<'_>,
    rule_id: &str,
    expected_generation: u64,
) -> Result<usize, SchedulingRuleError> {
    if expected_generation == 0 {
        return Err(SchedulingRuleError::MissingGeneration);
    }
    let index = transaction
        .rules
        .iter()
        .position(|rule| rule.scheduling_rule_id == rule_id)
        .ok_or_else(|| SchedulingRuleError::NotFound(rule_id.to_owned()))?;
    let current = transaction.rules[index].generation;
    if current != expected_generation {
        return Err(SchedulingRuleError::StaleGeneration {
            rule_id: rule_id.to_owned(),
            expected: expected_generation,
            current,
        });
    }
    Ok(index)
}

/// Checks `rule`'s shape and targets against the site, ignoring the rule it replaces.
fn validate_rule(
    transaction: &SchedulingSiteTransaction<'_>,
    rule: &SchedulingRule,
) -> Result<(), SchedulingRuleError> {
    validate_rule_shape(rule)?;
    for deployment_id in &rule.model_deployment_ids {
        let deployment = transaction
            .deployments
            .iter()
            .find(|deployment| deployment.model_deployment_id == *deployment_id)
            .ok_or_else(|| SchedulingRuleError::UnknownDeployment(deployment_id.clone()))?;
        if is_upstream_deployment(deployment) {
            return Err(SchedulingRuleError::UpstreamDeployment(
                deployment_id.clone(),
            ));
        }
        if deployment.desired_state == ModelDeploymentDesiredState::Teardown as i32 {
            return Err(SchedulingRuleError::TearingDown(deployment_id.clone()));
        }
        if let Some((other, kind)) = transaction.rules.iter().find_map(|other| {
            let kind = same_kind(other, rule)?;
            (other.scheduling_rule_id != rule.scheduling_rule_id
                && other.model_deployment_ids.contains(deployment_id))
            .then_some((other, kind))
        }) {
            return Err(SchedulingRuleError::AlreadyTargeted {
                deployment_id: deployment_id.clone(),
                kind: kind_name(kind),
                rule_id: other.scheduling_rule_id.clone(),
            });
        }
    }
    Ok(())
}

/// The kind both rules share; none when they differ or either has none.
fn same_kind<'a>(left: &'a SchedulingRule, right: &SchedulingRule) -> Option<&'a Kind> {
    let (left_kind, right_kind) = (left.kind.as_ref()?, right.kind.as_ref()?);
    (std::mem::discriminant(left_kind) == std::mem::discriminant(right_kind)).then_some(left_kind)
}

/// The kind's name in operator words.
fn kind_name(kind: &Kind) -> &'static str {
    match kind {
        Kind::Idle(_) => "idle rule",
        Kind::SwapGroup(_) => "swap group",
    }
}

fn scoped_error(error: ScopedSiteMutationError<SchedulingRuleError>) -> SchedulingRuleError {
    match error {
        ScopedSiteMutationError::Owner(error) => error,
        ScopedSiteMutationError::Repository(error) => site_error(error),
    }
}

fn site_error(error: SiteRepositoryError) -> SchedulingRuleError {
    match error {
        SiteRepositoryError::Storage(error) => {
            SchedulingRuleError::Persistence(SiteRepositoryError::Storage(error))
        }
        SiteRepositoryError::Unavailable => SchedulingRuleError::Unavailable,
        error => SchedulingRuleError::Repository(error),
    }
}
