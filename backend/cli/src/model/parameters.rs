//! The parameters and secrets of one model deployment, as rows an operator can read, and the
//! secret ones filled in when the operator asks for them.

use dotcore_catalog::{
    shared_parameters::{CONTEXT_PER_REQUEST_PARAMETER_ID, TOTAL_CONTEXT_PARAMETER_ID},
    typed_parameters::default_value,
};
use dotcore_proto::dotcore::{
    catalog::v1::{ParameterDefinition, ParameterValue, ParameterVisibility, parameter_value},
    model::v1::{
        ModelDeployment, ResolvedLocalModelDeploymentSnapshot, RevealModelDeploymentSecretRequest,
        StartedContext, UpstreamModelSecret, deployment_memory_mode,
        model_deployment_secret::Secret, model_deployment_snapshot,
    },
};

use crate::management::{DeploymentGroup, ManagementError, Manager, call_failed, single_line};
use crate::parameters::{ParameterInput, ParameterRow, retained, secret_row};

const UPSTREAM_API_KEY_NAME: &str = "API key";
const ENGINE_DECIDES: &str = "engine decides";

/// The deployment's parameters in engine schema order. Hidden parameters, by the profile's
/// visibility override else the engine's, are left out as in the console; a parameter without a
/// retained value shows its default, and one with neither is left out. In full GPU, a parameter
/// the engine sizes itself and nothing sets shows the value the engine started with, marked as
/// the engine's, or that the engine decides until it has started. An upstream deployment shows
/// its API key, when it has one, as a secret row. A set secret the manager left out shows masked.
pub(super) fn rows(deployment: &ModelDeployment) -> Vec<ParameterRow> {
    match deployment
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.source.as_ref())
    {
        Some(model_deployment_snapshot::Source::Local(local)) => {
            let Some(schema) = local.engine_parameter_schema.as_ref() else {
                return Vec::new();
            };
            let values = local
                .engine_parameter_values
                .as_ref()
                .map_or(&[][..], |values| &values.values);
            let defaults = local
                .profile_engine_parameter_defaults
                .as_ref()
                .map_or(&[][..], |values| &values.values);

            let full_gpu = matches!(
                local
                    .memory_mode
                    .as_ref()
                    .and_then(|mode| mode.mode.as_ref()),
                Some(deployment_memory_mode::Mode::FullGpu(_))
            );

            schema
                .parameters
                .iter()
                .filter(|definition| {
                    effective_visibility(local, definition) != ParameterVisibility::Hidden
                })
                .filter_map(|definition| {
                    let id = definition.parameter_id.as_str();
                    let profile_default = retained(defaults, id).cloned();
                    let engine_sized = full_gpu
                        && (id == CONTEXT_PER_REQUEST_PARAMETER_ID
                            || id == TOTAL_CONTEXT_PARAMETER_ID
                            || schema
                                .engine_sized_parameter_ids
                                .iter()
                                .any(|sized| sized == id));
                    if engine_sized && retained(values, id).is_none() && profile_default.is_none() {
                        return Some(engine_row(definition, deployment.started_context.as_ref()));
                    }

                    ParameterInput {
                        definition,
                        value: retained(values, id),
                        default: profile_default.or_else(|| default_value(definition)),
                        secret_set: is_set(deployment, &Secret::EngineParameterId(id.to_owned())),
                    }
                    .row()
                })
                .collect()
        }
        Some(model_deployment_snapshot::Source::Upstream(_)) | None => {
            upstream_api_key(deployment).into_iter().collect()
        }
    }
}

/// Asks the manager for each secret the deployment holds and puts its value where the deployment
/// carries it. A friend's model keeps its secrets left out: the manager never reveals them.
pub(super) async fn reveal_secrets(
    manager: &Manager,
    deployment: &mut ModelDeployment,
) -> Result<(), ManagementError> {
    if deployment.friend_model {
        return Ok(());
    }

    let mut client = manager.models();
    for secret in deployment.set_secrets.clone() {
        let value = client
            .reveal_model_deployment_secret(RevealModelDeploymentSecretRequest {
                model_deployment_id: deployment.model_deployment_id.clone(),
                secret: Some(secret.clone()),
            })
            .await
            .map_err(call_failed(
                DeploymentGroup::Model,
                "reveal the model deployment's secrets",
            ))?
            .into_inner()
            .value;
        match secret.secret {
            Some(Secret::EngineParameterId(parameter_id)) => {
                if let Some(model_deployment_snapshot::Source::Local(local)) = deployment
                    .snapshot
                    .as_mut()
                    .and_then(|snapshot| snapshot.source.as_mut())
                {
                    local
                        .engine_parameter_values
                        .get_or_insert_default()
                        .values
                        .push(ParameterValue {
                            parameter_id,
                            value: Some(parameter_value::Value::String(value)),
                        });
                }
            }
            Some(Secret::Upstream(_)) => {
                if let Some(configuration) = deployment.upstream_desired_configuration.as_mut() {
                    configuration.api_key = value;
                }
            }
            None => {}
        }
    }
    Ok(())
}

/// The visibility a parameter shows with: the profile's override when it has one, else the
/// engine's own visibility.
fn effective_visibility(
    local: &ResolvedLocalModelDeploymentSnapshot,
    definition: &ParameterDefinition,
) -> ParameterVisibility {
    local
        .profile_engine_parameter_visibility_overrides
        .iter()
        .find(|entry| entry.parameter_id == definition.parameter_id)
        .map_or(definition.visibility(), |entry| entry.visibility())
}

/// The row of a parameter the engine sizes itself: the started value when the engine has reported
/// one for it, else that the engine decides.
fn engine_row(definition: &ParameterDefinition, started: Option<&StartedContext>) -> ParameterRow {
    let tokens = started.and_then(|started| match definition.parameter_id.as_str() {
        CONTEXT_PER_REQUEST_PARAMETER_ID => started.context_tokens_per_request,
        TOTAL_CONTEXT_PARAMETER_ID => started.total_context_tokens,
        _ => None,
    });

    ParameterRow {
        name: single_line(&definition.display_name),
        value: tokens.map_or_else(
            || ENGINE_DECIDES.to_owned(),
            |tokens| format!("{tokens} tokens (engine)"),
        ),
    }
}

/// The row of the upstream API key, when the deployment holds one.
fn upstream_api_key(deployment: &ModelDeployment) -> Option<ParameterRow> {
    is_set(
        deployment,
        &Secret::Upstream(UpstreamModelSecret::ApiKey.into()),
    )
    .then(|| {
        let revealed = deployment
            .upstream_desired_configuration
            .as_ref()
            .map_or("", |configuration| configuration.api_key.as_str());
        secret_row(UPSTREAM_API_KEY_NAME, revealed)
    })
}

fn is_set(deployment: &ModelDeployment, secret: &Secret) -> bool {
    deployment
        .set_secrets
        .iter()
        .any(|set| set.secret.as_ref() == Some(secret))
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::{
        catalog::v1::{
            EngineParameterSchema, ParameterValues, UnsignedIntegerParameterSchema,
            parameter_definition::ParameterType,
        },
        model::v1::{DeploymentMemoryMode, ModelDeploymentSnapshot},
    };

    use super::*;

    const PER_REQUEST: &str = "context-per-request";

    fn unsigned_definition(id: &str, name: &str, default: u64) -> ParameterDefinition {
        ParameterDefinition {
            parameter_id: id.to_owned(),
            display_name: name.to_owned(),
            parameter_type: Some(ParameterType::UnsignedInteger(
                UnsignedIntegerParameterSchema {
                    unit: "tokens".to_owned(),
                    default_value: Some(default),
                    ..Default::default()
                },
            )),
            ..Default::default()
        }
    }

    fn engine_sized_deployment(
        full_gpu: bool,
        set: Option<u64>,
        started: Option<StartedContext>,
    ) -> ModelDeployment {
        let mode = if full_gpu {
            deployment_memory_mode::Mode::FullGpu(Default::default())
        } else {
            deployment_memory_mode::Mode::ByContext(Default::default())
        };
        let local = ResolvedLocalModelDeploymentSnapshot {
            engine_parameter_schema: Some(EngineParameterSchema {
                parameters: vec![
                    unsigned_definition(PER_REQUEST, "Context per request", 32768),
                    unsigned_definition("threads", "Threads", 8),
                ],
                ..Default::default()
            }),
            engine_parameter_values: set.map(|value| ParameterValues {
                values: vec![ParameterValue {
                    parameter_id: PER_REQUEST.to_owned(),
                    value: Some(parameter_value::Value::UnsignedInteger(value)),
                }],
            }),
            memory_mode: Some(DeploymentMemoryMode { mode: Some(mode) }),
            ..Default::default()
        };

        ModelDeployment {
            snapshot: Some(ModelDeploymentSnapshot {
                source: Some(model_deployment_snapshot::Source::Local(local)),
            }),
            started_context: started,
            ..Default::default()
        }
    }

    fn shown(deployment: &ModelDeployment) -> Vec<(String, String)> {
        rows(deployment)
            .into_iter()
            .map(|row| (row.name, row.value))
            .collect()
    }

    fn started(per_request: u64) -> StartedContext {
        StartedContext {
            total_context_tokens: Some(per_request * 2),
            context_tokens_per_request: Some(per_request),
            ..Default::default()
        }
    }

    #[test]
    fn full_gpu_shows_the_started_value_marked_as_the_engines() {
        let rows = shown(&engine_sized_deployment(true, None, Some(started(262144))));

        assert_eq!(
            rows,
            [
                (
                    "Context per request".to_owned(),
                    "262144 tokens (engine)".to_owned()
                ),
                ("Threads".to_owned(), "8 tokens".to_owned()),
            ]
        );
    }

    #[test]
    fn full_gpu_before_start_shows_that_the_engine_decides() {
        let rows = shown(&engine_sized_deployment(true, None, None));

        assert_eq!(
            rows[0],
            (
                "Context per request".to_owned(),
                "engine decides".to_owned()
            )
        );
    }

    #[test]
    fn a_set_value_shows_as_set() {
        let rows = shown(&engine_sized_deployment(
            true,
            Some(65536),
            Some(started(262144)),
        ));

        assert_eq!(
            rows[0],
            ("Context per request".to_owned(), "65536 tokens".to_owned())
        );
    }

    #[test]
    fn by_context_still_shows_the_schema_default() {
        let rows = shown(&engine_sized_deployment(false, None, Some(started(262144))));

        assert_eq!(
            rows[0],
            ("Context per request".to_owned(), "32768 tokens".to_owned())
        );
    }
}
