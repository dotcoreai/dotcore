//! The log sources of an application deployment. The owner and the node-side realizer both use
//! them, so neither imports the other.

use anyhow::anyhow;
use dotcore_artifact::PreparationStep;
use dotcore_proto::dotcore::application::v1::ApplicationDeploymentDeclaration;
use dotcore_runtime::RuntimeLogSource;

use crate::{deployment_logs::service_steps, management_logs::DeploymentLogError};

/// Returns the workload source of each declared service, in graph order.
pub(super) fn service_sources(
    deployment: &ApplicationDeploymentDeclaration,
) -> Result<Vec<RuntimeLogSource>, DeploymentLogError> {
    Ok(deployment
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.graph.as_ref())
        .ok_or_else(|| DeploymentLogError::configuration(anyhow!("Application graph is missing")))?
        .services
        .iter()
        .map(|service| RuntimeLogSource {
            name: service.service_name.clone(),
            label: service.service_name.clone(),
        })
        .collect())
}

/// Returns the preparation steps the services may run, service by service.
pub(super) fn step_sources(services: &[RuntimeLogSource]) -> Vec<PreparationStep> {
    services
        .iter()
        .flat_map(|service| service_steps(&service.name))
        .collect()
}
