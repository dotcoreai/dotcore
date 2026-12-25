//! Apps-controller projection of declarations and observed state.

use std::collections::BTreeSet;

use dotcore_catalog::typed_parameters::is_secret;
use dotcore_proto::dotcore::application::v1::{
    ApplicationDeployment, ApplicationDeploymentDeclaration, ApplicationDeploymentDesiredState,
    ApplicationDeploymentState, ApplicationLifecycleState, ApplicationReadinessState,
    ApplicationSelectedInferenceRoute, ResolvedApplicationDeploymentSnapshot,
};

use super::{ApplicationLifecycleError, desired_state};
use crate::application::secret_parameters::secret_parameters;

/// Projects one declaration with the given state for management answers, its secret parameter
/// values withheld.
pub(super) fn project(
    desired: &ApplicationDeploymentDeclaration,
    state: ApplicationDeploymentState,
    selected_inference_route: Option<ApplicationSelectedInferenceRoute>,
) -> Result<ApplicationDeployment, ApplicationLifecycleError> {
    let desired_state = desired_state(desired)?;
    let mut snapshot = desired.snapshot.clone();
    let set_secret_parameter_ids = withhold_secrets(snapshot.as_mut());
    Ok(ApplicationDeployment {
        application_deployment_id: desired.application_deployment_id.clone(),
        application_deployment_name: desired.application_deployment_name.clone(),
        placement: desired.placement.clone(),
        snapshot,
        desired_state: desired_state as i32,
        state: Some(sanitize_state(desired_state, state)),
        storage_attachments: desired.storage_attachments.clone(),
        selected_inference_route,
        node_resolved_launch_identities: desired.node_resolved_launch_identities.clone(),
        service_accelerator_memory: Vec::new(),
        set_secret_parameter_ids,
    })
}

/// Removes the secret parameter values from a projected snapshot and returns the IDs of the ones
/// that were set, in graph declaration order.
fn withhold_secrets(snapshot: Option<&mut ResolvedApplicationDeploymentSnapshot>) -> Vec<String> {
    let Some(snapshot) = snapshot else {
        return Vec::new();
    };
    let set = secret_parameters(snapshot)
        .map(|(parameter_id, _)| parameter_id.to_owned())
        .collect();
    let secret_ids = snapshot
        .graph
        .iter()
        .flat_map(|graph| &graph.parameters)
        .filter(|definition| is_secret(definition))
        .map(|definition| definition.parameter_id.as_str())
        .collect::<BTreeSet<_>>();
    snapshot
        .parameter_values
        .retain(|value| !secret_ids.contains(value.parameter_id.as_str()));
    set
}

fn sanitize_state(
    desired_state: ApplicationDeploymentDesiredState,
    mut state: ApplicationDeploymentState,
) -> ApplicationDeploymentState {
    match desired_state {
        ApplicationDeploymentDesiredState::Paused => {
            if !matches!(
                ApplicationLifecycleState::try_from(state.lifecycle_state),
                Ok(ApplicationLifecycleState::Pausing
                    | ApplicationLifecycleState::Paused
                    | ApplicationLifecycleState::Unavailable)
            ) {
                state.lifecycle_state = ApplicationLifecycleState::Pausing as i32;
                state.stage = "pausing".to_owned();
                state.steps = None;
            }
            suppress_endpoint_projection(&mut state);
        }
        ApplicationDeploymentDesiredState::Teardown => {
            if !matches!(
                ApplicationLifecycleState::try_from(state.lifecycle_state),
                Ok(ApplicationLifecycleState::Stopping
                    | ApplicationLifecycleState::Stopped
                    | ApplicationLifecycleState::Unavailable)
            ) {
                state.lifecycle_state = ApplicationLifecycleState::Stopping as i32;
                state.stage = "stopping".to_owned();
                state.steps = None;
            }
            suppress_endpoint_projection(&mut state);
        }
        ApplicationDeploymentDesiredState::Present => {
            if matches!(
                ApplicationLifecycleState::try_from(state.lifecycle_state),
                Ok(ApplicationLifecycleState::Pausing | ApplicationLifecycleState::Paused)
            ) {
                state.lifecycle_state = ApplicationLifecycleState::Starting as i32;
                state.stage = "starting".to_owned();
                suppress_endpoint_projection(&mut state);
            }
        }
        ApplicationDeploymentDesiredState::Unspecified => {}
    }
    state
}

fn suppress_endpoint_projection(state: &mut ApplicationDeploymentState) {
    state.readiness_state = ApplicationReadinessState::NotReady as i32;
    state.services.clear();
    state.endpoint = None;
}
