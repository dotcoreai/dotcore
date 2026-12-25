//! The parameters of one application deployment, as rows an operator can read, and the secret ones
//! filled in when the operator asks for them.

use dotcore_proto::dotcore::{
    application::v1::{ApplicationDeployment, RevealApplicationDeploymentSecretRequest},
    catalog::v1::{ParameterValue, parameter_value},
};

use crate::{
    management::{DeploymentGroup, ManagementError, Manager, call_failed},
    parameters::{ParameterInput, ParameterRow, retained},
};

/// The deployment's retained parameters in catalog order. A parameter without a retained value,
/// such as one its switch disabled, is left out; a set secret the manager left out shows masked.
pub(super) fn rows(deployment: &ApplicationDeployment) -> Vec<ParameterRow> {
    let Some(snapshot) = deployment.snapshot.as_ref() else {
        return Vec::new();
    };
    let Some(graph) = snapshot.graph.as_ref() else {
        return Vec::new();
    };

    graph
        .parameters
        .iter()
        .filter_map(|definition| {
            ParameterInput {
                definition,
                value: retained(&snapshot.parameter_values, &definition.parameter_id),
                default: None,
                secret_set: deployment
                    .set_secret_parameter_ids
                    .contains(&definition.parameter_id),
            }
            .row()
        })
        .collect()
}

/// Asks the manager for each secret the deployment holds and puts its value among the
/// deployment's parameters.
pub(super) async fn reveal_secrets(
    manager: &Manager,
    deployment: &mut ApplicationDeployment,
) -> Result<(), ManagementError> {
    let mut client = manager.applications();
    for parameter_id in &deployment.set_secret_parameter_ids {
        let value = client
            .reveal_application_deployment_secret(RevealApplicationDeploymentSecretRequest {
                application_deployment_id: deployment.application_deployment_id.clone(),
                parameter_id: parameter_id.clone(),
            })
            .await
            .map_err(call_failed(
                DeploymentGroup::Application,
                "reveal the application deployment's secrets",
            ))?
            .into_inner()
            .value;
        if let Some(snapshot) = deployment.snapshot.as_mut() {
            snapshot.parameter_values.push(ParameterValue {
                parameter_id: parameter_id.clone(),
                value: Some(parameter_value::Value::String(value)),
            });
        }
    }
    Ok(())
}
