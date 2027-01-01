//! The secrets a model deployment holds: what its public projection withholds, and the one read that
//! returns a value.
//!
//! Ordinary declarations hold binding identities. Only the explicitly authorized reveal path
//! reads their values, and it cannot reveal credentials received from a sharing site.

use dotcore_proto::dotcore::{
    model::v1::{
        ModelDeployment, ModelDeploymentDeclaration, ModelDeploymentSecret,
        UpstreamModelDesiredConfiguration, UpstreamModelSecret, model_deployment_secret::Secret,
        model_deployment_snapshot::Source,
    },
    site::manager::v1::ModelSecrets,
};

use crate::model::{engine::resolved_launch::project_arguments, lifecycle::ModelLifecycleError};

pub(super) fn project(
    deployment: &mut ModelDeployment,
    desired: &ModelDeploymentDeclaration,
    private: &ModelSecrets,
) {
    let mut set = Vec::new();
    if let Some(Source::Local(local)) = deployment.snapshot.as_mut().and_then(|s| s.source.as_mut())
    {
        deployment.custom_argument_preview = project_arguments(local, private);
        set.extend(
            local
                .engine_parameter_schema
                .iter()
                .flat_map(|s| &s.parameters)
                .filter(|d| dotcore_catalog::typed_parameters::is_secret(d))
                .map(|d| Secret::EngineParameterId(d.parameter_id.clone())),
        );
    } else if let Some(config) = &desired.upstream_desired_configuration {
        deployment.friend_model = config.endpoint.as_ref().is_some_and(|e| e.shared);
        if config.has_api_key {
            set.push(Secret::Upstream(UpstreamModelSecret::ApiKey as i32));
        }
        if deployment.friend_model {
            set.push(Secret::Upstream(UpstreamModelSecret::TailcatAddress as i32));
        }
    }
    deployment.set_secrets = set
        .into_iter()
        .map(|secret| ModelDeploymentSecret {
            secret: Some(secret),
        })
        .collect();
}

pub(super) fn reveal(
    declaration: &ModelDeploymentDeclaration,
    private: &ModelSecrets,
    secret: &Secret,
) -> Result<String, ModelLifecycleError> {
    if declaration
        .upstream_desired_configuration
        .as_ref()
        .and_then(|c| c.endpoint.as_ref())
        .is_some_and(|e| e.shared)
    {
        return Err(ModelLifecycleError::FriendsSecret);
    }
    let value = match secret {
        Secret::EngineParameterId(id) => private
            .parameters
            .iter()
            .find(|p| p.parameter_id == *id)
            .map(|p| p.value.clone()),
        Secret::Upstream(field)
            if UpstreamModelSecret::try_from(*field) == Ok(UpstreamModelSecret::ApiKey) =>
        {
            private.upstream.as_ref().and_then(|c| c.api_key.clone())
        }
        _ => None,
    };
    value.ok_or(ModelLifecycleError::SecretNotSet)
}

/// The name of a secret, never its value, for the log.
pub(super) fn secret_name(secret: &Secret) -> &str {
    match secret {
        Secret::EngineParameterId(parameter_id) => parameter_id,
        Secret::Upstream(field) => UpstreamModelSecret::try_from(*field)
            .unwrap_or_default()
            .as_str_name(),
    }
}

/// Whether the configuration reaches another Dotcore site's shared model.
pub(super) fn is_friend_model(configuration: &UpstreamModelDesiredConfiguration) -> bool {
    configuration
        .endpoint
        .as_ref()
        .is_some_and(|endpoint| !endpoint.tailcat_address.is_empty())
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::model::v1::{
        ModelDeploymentDesiredState, PortableModelLaunchArgumentToken,
        ResolvedLocalModelDeploymentSnapshot, portable_model_launch_argument_token::Value,
    };
    use prost::Message as _;

    use super::*;
    use crate::model::{
        engine::test_support::strata::API_KEY_PARAMETER_ID,
        owner::{
            projection::desired_deployment,
            test_support::{FRIEND_ADDRESS, FRIEND_TOKEN, friend_configuration},
        },
        test_support::{
            current_deployment, test_desired_deployment,
            test_strata_desired_deployment_with_api_key, valid_upstream_desired_deployment,
        },
    };

    const ENGINE_KEY: &str = "engine-key-do-not-return";
    const CUSTOM_KEY: &str = "custom-key-do-not-return";

    #[test]
    fn a_local_deployment_withholds_its_engine_secrets_from_values_and_arguments() {
        let (mut declaration, mut private) =
            test_strata_desired_deployment_with_api_key("local", ENGINE_KEY);
        let local = local_mut(&mut declaration.snapshot);
        let custom_arguments = [
            "--api-key",
            CUSTOM_KEY,
            "second-custom",
            "-hft",
            "short-custom",
            "--seed",
            "7",
            "--copy=second-custom",
        ]
        .map(str::to_owned)
        .to_vec();
        let arguments = &mut local.desired_launch_plan.as_mut().expect("plan").arguments;
        let planned = arguments.len();
        use dotcore_proto::dotcore::model::private::v1::{ModelLaunchInputs, PrivateLaunchLiteral};
        let literals = vec![PrivateLaunchLiteral {
            position: planned as u32,
            value: format!("--engine={ENGINE_KEY}"),
        }];
        arguments.push(PortableModelLaunchArgumentToken {
            value: Some(Value::PrivateLiteral(Default::default())),
        });
        arguments.extend((0..custom_arguments.len() as u32).map(|i| {
            PortableModelLaunchArgumentToken {
                value: Some(Value::CustomArgumentIndex(i)),
            }
        }));
        arguments.extend(
            [
                Value::Literal("-hft".into()),
                Value::ServiceHost("host".into()),
                Value::Literal("after-symbol".into()),
            ]
            .map(|value| PortableModelLaunchArgumentToken { value: Some(value) }),
        );
        private.launch_inputs = Some(ModelLaunchInputs {
            custom_arguments,
            literals,
        });
        let state = current_deployment(&declaration.model_deployment_id)
            .state
            .unwrap();
        let mut deployment =
            super::super::projection::projected_deployment(&declaration, state, &private).unwrap();

        assert_eq!(
            deployment.set_secrets,
            [secret(Secret::EngineParameterId(
                API_KEY_PARAMETER_ID.to_owned()
            ))]
        );
        assert!(!deployment.friend_model);
        assert_absent(
            &deployment,
            &[
                ENGINE_KEY,
                CUSTOM_KEY,
                "second-custom",
                "short-custom",
                "second-plan",
                "short-plan",
            ],
        );
        let projected = local_mut(&mut deployment.snapshot);
        assert_eq!(
            deployment.custom_argument_preview,
            [
                "--api-key",
                "<redacted>",
                "<redacted>",
                "-hft",
                "<redacted>",
                "--seed",
                "7",
                "--copy=[REDACTED]",
            ]
        );
        let arguments = &projected
            .desired_launch_plan
            .as_ref()
            .expect("plan")
            .arguments;
        assert_eq!(
            arguments[..planned],
            local_mut(&mut declaration.snapshot)
                .desired_launch_plan
                .as_ref()
                .expect("plan")
                .arguments[..planned],
            "arguments without a secret stay as they are"
        );
        assert_eq!(
            arguments[planned..]
                .iter()
                .map(|argument| argument.value.clone().expect("argument"))
                .collect::<Vec<_>>(),
            [
                Value::Literal("<redacted>".into()),
                Value::Literal("--api-key".into()),
                Value::Literal("<redacted>".into()),
                Value::Literal("<redacted>".into()),
                Value::Literal("-hft".into()),
                Value::Literal("<redacted>".into()),
                Value::Literal("--seed".into()),
                Value::Literal("7".into()),
                Value::Literal("--copy=[REDACTED]".into()),
                Value::Literal("-hft".into()),
                Value::ServiceHost("host".into()),
                Value::Literal("after-symbol".into()),
            ]
        );
        assert_eq!(
            reveal(
                &declaration,
                &private,
                &Secret::EngineParameterId(API_KEY_PARAMETER_ID.to_owned())
            )
            .expect("engine secret"),
            ENGINE_KEY
        );
        assert!(matches!(
            reveal(
                &declaration,
                &private,
                &Secret::EngineParameterId("total-context".to_owned())
            ),
            Err(ModelLifecycleError::SecretNotSet)
        ));
    }

    #[test]
    fn an_upstream_deployment_names_its_key_and_reveals_it() {
        let mut declaration = valid_upstream_desired_deployment();
        let key = "provider-key-do-not-return";
        let mut input = crate::model::repository::public_upstream(
            declaration.upstream_desired_configuration.as_ref().unwrap(),
        );
        input.api_key = key.to_owned();
        let (stored, private) = crate::model::repository::upstream_parts(
            &declaration.model_deployment_id,
            &input,
            None,
        )
        .unwrap();
        declaration.upstream_desired_configuration = Some(stored);
        let private = private.unwrap();
        let api_key = Secret::Upstream(UpstreamModelSecret::ApiKey as i32);

        let deployment = projected(&declaration);

        assert_eq!(deployment.set_secrets, [secret(api_key.clone())]);
        assert!(!deployment.friend_model);
        assert_absent(&deployment, &[key]);
        assert_eq!(
            reveal(&declaration, &private, &api_key).expect("provider key"),
            key
        );

        declaration
            .upstream_desired_configuration
            .as_mut()
            .unwrap()
            .has_api_key = false;
        assert_eq!(projected(&declaration).set_secrets, []);
        assert!(matches!(
            reveal(&declaration, &ModelSecrets::default(), &api_key),
            Err(ModelLifecycleError::SecretNotSet)
        ));
    }

    #[test]
    fn a_friends_model_never_reveals_its_token_or_address() {
        let mut declaration = valid_upstream_desired_deployment();
        let (config, private) = crate::model::repository::upstream_parts(
            &declaration.model_deployment_id,
            &friend_configuration(),
            None,
        )
        .unwrap();
        declaration.upstream_desired_configuration = Some(config);
        let secrets = [
            Secret::Upstream(UpstreamModelSecret::ApiKey as i32),
            Secret::Upstream(UpstreamModelSecret::TailcatAddress as i32),
        ];

        let deployment = projected(&declaration);

        assert!(deployment.friend_model);
        assert_eq!(deployment.set_secrets, secrets.clone().map(secret));
        assert_absent(&deployment, &[FRIEND_TOKEN, FRIEND_ADDRESS]);
        for secret in &secrets {
            assert!(matches!(
                reveal(&declaration, private.as_ref().unwrap(), secret),
                Err(ModelLifecycleError::FriendsSecret)
            ));
        }
    }

    #[test]
    fn a_deployment_without_secrets_lists_none() {
        let deployment = projected(&test_desired_deployment(
            "local",
            ModelDeploymentDesiredState::Present,
        ));

        assert_eq!(deployment.set_secrets, []);
        assert!(!deployment.friend_model);
    }

    fn projected(declaration: &ModelDeploymentDeclaration) -> ModelDeployment {
        let state = current_deployment(&declaration.model_deployment_id)
            .state
            .expect("current state");
        desired_deployment(declaration, state).expect("deployment projection")
    }

    fn secret(secret: Secret) -> ModelDeploymentSecret {
        ModelDeploymentSecret {
            secret: Some(secret),
        }
    }

    fn assert_absent(deployment: &ModelDeployment, secrets: &[&str]) {
        let bytes = deployment.encode_to_vec();
        for secret in secrets {
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "{secret} is in {deployment:#?}"
            );
        }
    }

    fn local_mut(
        snapshot: &mut Option<dotcore_proto::dotcore::model::v1::ModelDeploymentSnapshot>,
    ) -> &mut ResolvedLocalModelDeploymentSnapshot {
        let Some(Source::Local(local)) = snapshot.as_mut().and_then(|value| value.source.as_mut())
        else {
            panic!("a local snapshot");
        };
        local
    }
}
