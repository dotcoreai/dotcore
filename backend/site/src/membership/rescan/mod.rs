//! The target re-scan of one existing node: derives its whole replacement target set and checks it.
//!
//! The replacement is classified against the committed targets and refused when a changed or
//! removed target has a deployment on it. Nothing is written here; the caller owns the write, and
//! a replacement equal to the committed set is a no-op.

use std::{collections::BTreeSet, fmt};

use dotcore_proto::dotcore::{
    application::v1::{ApplicationDeploymentDeclaration, ApplicationDeploymentDesiredState},
    model::v1::{ModelDeploymentDeclaration, ModelDeploymentDesiredState},
    node::v1::NodeObservationConfiguration,
    site::v1::{ExecutionTarget, Site, SiteNode},
};

use crate::{
    membership::removal::DeploymentKind,
    node::observation_configuration::{
        NodeObservationConfigurationDigest, NodeObservationConfigurationError,
        node_observation_configuration,
    },
    repository::SiteRepositoryError,
    validation::{SiteDeclarationRules, validate_site},
};

mod client;
mod commit;
mod host;
mod installation;
mod management;
mod manager_node;
mod registry;
mod scan;
#[cfg(test)]
mod test_fixtures;
#[cfg(test)]
mod tests;

pub use client::{NodeRescan, NodeRescanError, NodeRescanOutcome};
pub(crate) use commit::{ReplacementRole, record_replacement};
pub use commit::{RescanCommitError, RescanSiteWriter};
pub use installation::RescanInstallError;
pub use management::RescanManagementService;
pub use manager_node::{ManagerNodeRescan, ManagerNodeRescanError, ManagerRescanOutcome};
pub use registry::RescanRegistry;
pub use scan::{
    GpuChoices, RescanCapability, RescanScan, RescanScanError, gpu_choices, scan_request,
};

/// The whole-node base approved for a rescan: the node as the site declares it, its committed
/// targets and the observation configuration derived from them.
#[derive(Clone, Debug, PartialEq)]
pub struct RescanBase {
    /// The SiteNode the replacement is approved for.
    pub node: SiteNode,

    /// The node's committed targets at approval time.
    pub targets: Vec<ExecutionTarget>,

    /// The committed observation configuration derived from the node's committed targets.
    pub observation: NodeObservationConfiguration,
}

/// Derives the whole-node base of `node_id` from `site`.
pub fn rescan_base(site: &Site, node_id: &str) -> Result<RescanBase, RescanError> {
    let node = site
        .nodes
        .iter()
        .find(|node| node.node_id == node_id)
        .ok_or_else(|| RescanError::NodeNotDeclared {
            node_id: node_id.to_owned(),
        })?;
    let targets = site
        .execution_targets
        .iter()
        .filter(|target| target.site_node_id == node_id)
        .cloned()
        .collect();
    let observation = node_observation_configuration(site, node_id)?;
    Ok(RescanBase {
        node: node.clone(),
        targets,
        observation,
    })
}

/// What a replacement changes relative to the committed targets.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RescanClassification {
    /// Targets in the replacement whose identity is absent from the committed targets.
    pub added: Vec<ExecutionTarget>,

    /// Targets whose identity is unchanged but whose full declaration differs.
    pub changed: Vec<ExecutionTarget>,

    /// Committed targets absent from the replacement, as their committed declarations.
    pub removed: Vec<ExecutionTarget>,

    /// Targets whose full declaration is identical to the committed one.
    pub unchanged: Vec<ExecutionTarget>,
}

impl RescanClassification {
    /// Classifies a replacement against the committed targets of one node. The same node and
    /// target identity with the full declaration equal is unchanged; the same identity with a
    /// declaration difference is changed; differing identity is added or removed.
    pub fn classify(committed: &[ExecutionTarget], replacement: &[ExecutionTarget]) -> Self {
        let committed_by_id = committed
            .iter()
            .map(|target| (target.execution_target_id.as_str(), target))
            .collect::<std::collections::HashMap<_, _>>();
        let replacement_by_id = replacement
            .iter()
            .map(|target| (target.execution_target_id.as_str(), target))
            .collect::<std::collections::HashMap<_, _>>();
        let mut classification = Self::default();
        for target in replacement {
            match committed_by_id.get(target.execution_target_id.as_str()) {
                Some(committed) if **committed == *target => {
                    classification.unchanged.push((*target).clone());
                }
                Some(_) => classification.changed.push((*target).clone()),
                None => classification.added.push((*target).clone()),
            }
        }
        for target in committed {
            if !replacement_by_id.contains_key(target.execution_target_id.as_str()) {
                classification.removed.push((*target).clone());
            }
        }
        let by_id = |left: &ExecutionTarget, right: &ExecutionTarget| {
            left.execution_target_id.cmp(&right.execution_target_id)
        };
        classification.added.sort_by(by_id);
        classification.changed.sort_by(by_id);
        classification.removed.sort_by(by_id);
        classification.unchanged.sort_by(by_id);
        classification
    }

    /// Returns whether the replacement declares the same targets, identically, as the committed ones.
    pub fn is_unchanged(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }

    /// Returns every changed or removed target identity: the targets the deployment guard refuses
    /// when any of them has a deployment.
    fn guarded_target_ids(&self) -> BTreeSet<&str> {
        self.changed
            .iter()
            .chain(self.removed.iter())
            .map(|target| target.execution_target_id.as_str())
            .collect()
    }
}

/// One deployment placed on a changed or removed target, including one pending teardown.
#[derive(Clone, Debug, PartialEq)]
pub struct RescanDeploymentImpact {
    /// Owner that declared the deployment.
    pub kind: DeploymentKind,

    /// Model or application deployment identity.
    pub deployment_id: String,

    /// Display name of the deployment, or the model when a model deployment has none.
    pub name: String,

    /// Execution target the deployment is placed on.
    pub execution_target_id: String,

    /// Whether the deployment is being torn down.
    pub tearing_down: bool,
}

impl fmt::Display for RescanDeploymentImpact {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} {} ({}, {})",
            self.name,
            self.kind,
            self.execution_target_id,
            if self.tearing_down {
                "teardown"
            } else {
                "present"
            }
        )
    }
}

/// Why a replacement was refused.
#[derive(Debug, thiserror::Error)]
pub enum RescanError {
    /// The node is not declared in the site.
    #[error("node {node_id:?} is not declared in this site")]
    NodeNotDeclared { node_id: String },

    /// The replacement declares a target owned by another node.
    #[error("execution target {target_id:?} does not belong to node {node_id:?}")]
    ForeignTarget { target_id: String, node_id: String },

    /// The replacement declares one execution target more than once.
    #[error("the replacement declares execution target {target_id:?} more than once")]
    DuplicateTarget { target_id: String },

    /// The whole-node base this replacement was approved against no longer matches the durable
    /// declaration; the rescan must be started again.
    #[error("the node's base no longer matches the durable declaration; start the rescan again")]
    StaleBase,

    /// The site with the replacement would be invalid.
    #[error("the site with the replacement would be invalid")]
    InvalidSite(#[source] SiteRepositoryError),

    /// The replacement removes or changes a target with deployments placed on it, including one
    /// pending teardown, so the whole replacement is refused.
    #[error(
        "the replacement would remove or change targets with deployments placed on them:{}\nthe whole replacement is refused",
        deployment_guard_lines(.impacts)
    )]
    DeploymentGuard {
        impacts: Vec<RescanDeploymentImpact>,
    },

    /// The node's replacement targets could not be derived or validated.
    #[error("the replacement could not be derived")]
    Derivation(#[source] NodeObservationConfigurationError),
}

impl From<NodeObservationConfigurationError> for RescanError {
    fn from(error: NodeObservationConfigurationError) -> Self {
        RescanError::Derivation(error)
    }
}

fn deployment_guard_lines(impacts: &[RescanDeploymentImpact]) -> String {
    impacts
        .iter()
        .map(|impact| format!("\n  - {impact}"))
        .collect()
}

/// A validated replacement for one existing node.
#[derive(Clone, Debug, PartialEq)]
pub struct RescanReplacement {
    /// The node the replacement is approved for, unchanged.
    node: SiteNode,

    /// The whole replacement target set.
    targets: Vec<ExecutionTarget>,

    /// The refreshed observation configuration for the replacement.
    observation: NodeObservationConfiguration,

    /// Canonical lowercase SHA-256 digest of the refreshed observation configuration.
    observation_configuration_sha256: String,

    /// The classification of the replacement against the committed targets.
    classification: RescanClassification,

    /// Whether the whole projection is equal to the committed one.
    is_noop: bool,
}

impl RescanReplacement {
    /// Returns the node the replacement is approved for.
    pub fn node(&self) -> &SiteNode {
        &self.node
    }

    /// Returns the whole replacement target set.
    pub fn targets(&self) -> &[ExecutionTarget] {
        &self.targets
    }

    /// Returns the refreshed observation configuration.
    pub fn observation(&self) -> &NodeObservationConfiguration {
        &self.observation
    }

    /// Returns the canonical digest of the refreshed observation configuration.
    pub fn observation_configuration_sha256(&self) -> &str {
        &self.observation_configuration_sha256
    }

    /// Returns the classification of the replacement.
    pub fn classification(&self) -> &RescanClassification {
        &self.classification
    }

    /// Returns whether the whole projection is exactly equal to the committed one: the target set,
    /// the refreshed observation configuration and its digest. A no-op writes nothing and needs no
    /// restart.
    pub fn is_noop(&self) -> bool {
        self.is_noop
    }
}

/// Derives and validates the whole-target replacement for one existing node.
///
/// `targets` holds the replacement the caller built through the same target-construction path
/// site initialization uses (every target kind). `base` is the
/// whole-node base the proposal was approved against; when given, the durable node must still
/// match it before the replacement is produced. Nothing is written; the caller owns the write.
pub fn derive_replacement(
    site: &Site,
    rules: &SiteDeclarationRules,
    node_id: &str,
    targets: Vec<ExecutionTarget>,
    base: Option<&RescanBase>,
) -> Result<RescanReplacement, RescanError> {
    let declared = site
        .nodes
        .iter()
        .find(|node| node.node_id == node_id)
        .ok_or_else(|| RescanError::NodeNotDeclared {
            node_id: node_id.to_owned(),
        })?
        .clone();

    let committed = site
        .execution_targets
        .iter()
        .filter(|target| target.site_node_id == node_id)
        .cloned()
        .collect::<Vec<_>>();

    if let Some(base) = base
        && *base != rescan_base(site, node_id)?
    {
        return Err(RescanError::StaleBase);
    }

    let mut all_targets = Vec::with_capacity(targets.len());
    let mut seen = BTreeSet::new();
    for target in targets {
        if target.site_node_id != node_id {
            return Err(RescanError::ForeignTarget {
                target_id: target.execution_target_id,
                node_id: node_id.to_owned(),
            });
        }
        if !seen.insert(target.execution_target_id.clone()) {
            return Err(RescanError::DuplicateTarget {
                target_id: target.execution_target_id,
            });
        }
        all_targets.push(target);
    }

    let classification = RescanClassification::classify(&committed, &all_targets);

    let impacts = deployment_impacts(
        &site.model_deployments,
        &site.application_deployments,
        &classification.guarded_target_ids(),
    );
    if !impacts.is_empty() {
        return Err(RescanError::DeploymentGuard { impacts });
    }

    let mut candidate = site.clone();
    candidate
        .execution_targets
        .retain(|target| target.site_node_id != node_id);
    candidate
        .execution_targets
        .extend(all_targets.iter().cloned());
    validate_site(&candidate, rules).map_err(RescanError::InvalidSite)?;

    let observation = node_observation_configuration(&candidate, node_id)?;
    let digest = NodeObservationConfigurationDigest::for_configuration(&observation)?;
    let committed_observation = node_observation_configuration(site, node_id)?;
    let committed_digest =
        NodeObservationConfigurationDigest::for_configuration(&committed_observation)?;

    let is_noop = classification.is_unchanged()
        && committed_observation == observation
        && committed_digest == digest;

    Ok(RescanReplacement {
        node: declared,
        targets: all_targets,
        observation,
        observation_configuration_sha256: digest.as_str().to_owned(),
        classification,
        is_noop,
    })
}

/// Returns the deployments placed on one of `guarded` execution targets, including one pending
/// teardown. Upstream model deployments have no placement and are never counted.
fn deployment_impacts(
    models: &[ModelDeploymentDeclaration],
    applications: &[ApplicationDeploymentDeclaration],
    guarded: &BTreeSet<&str>,
) -> Vec<RescanDeploymentImpact> {
    let mut impacts = Vec::new();
    for deployment in models {
        let Some(placement) = deployment.placement.as_ref() else {
            continue;
        };
        if !guarded.contains(placement.execution_target_id.as_str()) {
            continue;
        }
        impacts.push(RescanDeploymentImpact {
            kind: DeploymentKind::Model,
            deployment_id: deployment.model_deployment_id.clone(),
            name: model_deployment_name(deployment),
            execution_target_id: placement.execution_target_id.clone(),
            tearing_down: deployment.desired_state == ModelDeploymentDesiredState::Teardown as i32,
        });
    }
    for deployment in applications {
        let Some(placement) = deployment.placement.as_ref() else {
            continue;
        };
        if !guarded.contains(placement.execution_target_id.as_str()) {
            continue;
        }
        impacts.push(RescanDeploymentImpact {
            kind: DeploymentKind::Application,
            deployment_id: deployment.application_deployment_id.clone(),
            name: deployment.application_deployment_name.clone(),
            execution_target_id: placement.execution_target_id.clone(),
            tearing_down: deployment.desired_state
                == ApplicationDeploymentDesiredState::Teardown as i32,
        });
    }
    impacts.sort_by(|left, right| {
        left.deployment_id
            .cmp(&right.deployment_id)
            .then(left.kind.to_string().cmp(&right.kind.to_string()))
    });
    impacts
}

/// Returns the deployment's display name, falling back to the model id when a model deployment
/// has none.
fn model_deployment_name(deployment: &ModelDeploymentDeclaration) -> String {
    if !deployment.model_deployment_name.is_empty() {
        return deployment.model_deployment_name.clone();
    }
    deployment
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.source.as_ref())
        .and_then(|source| match source {
            dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source::Local(local) => {
                Some(local.model_id.clone())
            }
            _ => None,
        })
        .unwrap_or_default()
}
