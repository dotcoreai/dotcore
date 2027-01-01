//! The secrets a model deployment holds: what its public projection withholds, and the one read that
//! returns a value.
//!
//! Declarations and node views keep the values; every management answer names the secrets that are
//! set without them. A friend's model holds the sharing site's credentials, which are never
//! returned.

use dotcore_proto::dotcore::model::v1::{
    ModelDeployment, ModelDeploymentDeclaration, ModelDeploymentSecret,
    UpstreamModelDesiredConfiguration, UpstreamModelSecret, model_deployment_secret::Secret,
    model_deployment_snapshot::Source,
};

use crate::model::{
    engine::resolved_launch::{secret_engine_parameter_values, withhold_local_secrets},
    lifecycle::ModelLifecycleError,
};

/// Removes every secret from a projected deployment and records which ones are set, and whether it
/// is a friend's model.
pub(super) fn withhold(deployment: &mut ModelDeployment) {
    let mut set = Vec::new();
    if let Some(Source::Local(local)) = deployment
        .snapshot
        .as_mut()
        .and_then(|snapshot| snapshot.source.as_mut())
    {
        set.extend(
            withhold_local_secrets(local)
                .into_iter()
                .map(Secret::EngineParameterId),
        );
    }
    if let Some(configuration) = deployment.upstream_desired_configuration.as_mut() {
        deployment.friend_model = is_friend_model(configuration);
        if !std::mem::take(&mut configuration.api_key).is_empty() {
            set.push(Secret::Upstream(UpstreamModelSecret::ApiKey as i32));
        }
        if let Some(endpoint) = configuration.endpoint.as_mut()
            && !std::mem::take(&mut endpoint.tailcat_address).is_empty()
        {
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

/// Returns the value of one secret the deployment holds.
pub(super) fn reveal(
    declaration: &ModelDeploymentDeclaration,
    secret: &Secret,
) -> Result<String, ModelLifecycleError> {
    let upstream = declaration.upstream_desired_configuration.as_ref();
    if upstream.is_some_and(is_friend_model) {
        return Err(ModelLifecycleError::FriendsSecret);
    }
    let value = match secret {
        Secret::EngineParameterId(parameter_id) => {
            secret_engine_parameter_values(declaration).remove(parameter_id)
        }
        Secret::Upstream(field) => match UpstreamModelSecret::try_from(*field) {
            Ok(UpstreamModelSecret::ApiKey) => upstream
                .map(|configuration| configuration.api_key.clone())
                .filter(|key| !key.is_empty()),
            // Only a friend's model has an address, and its secrets are never revealed.
            Ok(UpstreamModelSecret::TailcatAddress | UpstreamModelSecret::Unspecified) | Err(_) => {
                None
            }
        },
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
        let mut declaration = test_strata_desired_deployment_with_api_key("local", ENGINE_KEY);
        let local = local_mut(&mut declaration.snapshot);
        local.custom_argument_tokens = [
            "--api-key",
            CUSTOM_KEY,
            "second-custom",
            "-hft",
            "short-custom",
            "--seed",
            "7",
            "--copy=second-plan",
        ]
        .map(str::to_owned)
        .to_vec();
        let arguments = &mut local.desired_launch_plan.as_mut().expect("plan").arguments;
        let planned = arguments.len();
        arguments.extend(
            [
                format!("--engine={ENGINE_KEY}"),
                format!("--hf-token={CUSTOM_KEY}"),
                "--api-key".to_owned(),
                CUSTOM_KEY.to_owned(),
                "second-plan".to_owned(),
                "-hft=short-plan".to_owned(),
                "--copy=short-custom".to_owned(),
                "--repeat=second-custom".to_owned(),
                "--verbose".to_owned(),
            ]
            .map(|literal| PortableModelLaunchArgumentToken {
                value: Some(Value::Literal(literal)),
            }),
        );
        arguments.extend(
            [
                Value::Literal("-hft".into()),
                Value::ServiceHost("host".into()),
                Value::Literal("after-symbol".into()),
            ]
            .map(|value| PortableModelLaunchArgumentToken { value: Some(value) }),
        );

        let mut deployment = projected(&declaration);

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
            projected.custom_argument_tokens,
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
                Value::Literal("--engine=[REDACTED]".into()),
                Value::Literal("--hf-token=<redacted>".into()),
                Value::Literal("--api-key".into()),
                Value::Literal("<redacted>".into()),
                Value::Literal("<redacted>".into()),
                Value::Literal("-hft=<redacted>".into()),
                Value::Literal("--copy=[REDACTED]".into()),
                Value::Literal("--repeat=[REDACTED]".into()),
                Value::Literal("--verbose".into()),
                Value::Literal("-hft".into()),
                Value::ServiceHost("host".into()),
                Value::Literal("after-symbol".into()),
            ]
        );
        assert_eq!(
            reveal(
                &declaration,
                &Secret::EngineParameterId(API_KEY_PARAMETER_ID.to_owned())
            )
            .expect("engine secret"),
            ENGINE_KEY
        );
        assert!(matches!(
            reveal(
                &declaration,
                &Secret::EngineParameterId("total-context".to_owned())
            ),
            Err(ModelLifecycleError::SecretNotSet)
        ));
    }

    #[test]
    fn an_upstream_deployment_names_its_key_and_reveals_it() {
        let mut declaration = valid_upstream_desired_deployment();
        let key = "provider-key-do-not-return";
        configuration_mut(&mut declaration).api_key = key.to_owned();
        let api_key = Secret::Upstream(UpstreamModelSecret::ApiKey as i32);

        let deployment = projected(&declaration);

        assert_eq!(deployment.set_secrets, [secret(api_key.clone())]);
        assert!(!deployment.friend_model);
        assert_absent(&deployment, &[key]);
        assert_eq!(reveal(&declaration, &api_key).expect("provider key"), key);

        configuration_mut(&mut declaration).api_key.clear();
        assert_eq!(projected(&declaration).set_secrets, []);
        assert!(matches!(
            reveal(&declaration, &api_key),
            Err(ModelLifecycleError::SecretNotSet)
        ));
    }

    #[test]
    fn a_friends_model_never_reveals_its_token_or_address() {
        let mut declaration = valid_upstream_desired_deployment();
        *configuration_mut(&mut declaration) = friend_configuration();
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
                reveal(&declaration, secret),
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

    fn configuration_mut(
        declaration: &mut ModelDeploymentDeclaration,
    ) -> &mut UpstreamModelDesiredConfiguration {
        declaration
            .upstream_desired_configuration
            .as_mut()
            .expect("upstream configuration")
    }
}
