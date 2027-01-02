//! Cross-checks the private inputs against the declarations that authorize them.
//!
//! Every enabled binding must have exactly one value, and every value must have an owner.
//! The same checks apply when a hosting node accepts its subset of the site.

use std::collections::BTreeSet;

use anyhow::{Context, ensure};
use dotcore_catalog::{
    parameter_groups::enabled_parameters,
    typed_parameters::{check_value, is_secret},
};
use dotcore_proto::dotcore::{
    application::{
        private::v1::{ApplicationRedactionValue, ApplicationSecretAttachment},
        v1::ApplicationDeploymentDeclaration,
    },
    catalog::v1::{
        ParameterDefinition, ParameterValue, application_secret_binding::Source,
        parameter_value::Value,
    },
    model::{
        private::v1::{EngineSecret, ModelLaunchInputs},
        v1::{
            ModelDeploymentDeclaration, model_deployment_snapshot,
            portable_model_launch_argument_token,
        },
    },
    site::{manager::v1::SiteSecrets, v1::Site},
};

pub(crate) fn validate_pair(site: &Site, secrets: &SiteSecrets) -> anyhow::Result<()> {
    ensure!(
        site.secret_generation.is_some() == (secrets != &SiteSecrets::default()),
        "invalid private generation selector"
    );
    if let Some(token) = &secrets.hugging_face_token {
        ensure!(
            crate::validation::valid_hugging_face_token(token),
            "invalid Hugging Face token"
        );
    }
    let mut ids = BTreeSet::new();
    for record in &secrets.models {
        ensure!(
            ids.insert(&record.deployment_id)
                && site
                    .model_deployments
                    .iter()
                    .any(|m| m.model_deployment_id == record.deployment_id)
                && (record.upstream.is_some()
                    || !record.parameters.is_empty()
                    || !record.profile_defaults.is_empty()
                    || record.launch_inputs.is_some()),
            "invalid private model owner"
        );
    }
    for record in &secrets.applications {
        ensure!(
            ids.insert(&record.deployment_id)
                && site
                    .application_deployments
                    .iter()
                    .any(|a| a.application_deployment_id == record.deployment_id)
                && (!record.parameters.is_empty() || !record.attachments.is_empty()),
            "invalid private application owner"
        );
    }
    for model in &site.model_deployments {
        let record = secrets
            .models
            .iter()
            .find(|m| m.deployment_id == model.model_deployment_id);
        if let Some(config) = &model.upstream_desired_configuration {
            let shared = config.endpoint.as_ref().is_some_and(|e| e.shared);
            let credentials = record.and_then(|m| m.upstream.as_ref());
            ensure!(
                matches!(
                    model.snapshot.as_ref().and_then(|s| s.source.as_ref()),
                    Some(model_deployment_snapshot::Source::Upstream(_))
                ) && config.credential_revision.len() == 32
                    && config
                        .credential_revision
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit())
                    && (!shared || config.has_api_key)
                    && record.is_some() == config.has_api_key
                    && credentials.is_some() == config.has_api_key
                    && record.is_none_or(|r| r.parameters.is_empty()
                        && r.profile_defaults.is_empty()
                        && r.launch_inputs.is_none())
                    && credentials.is_none_or(|c| c.revision == config.credential_revision
                        && c.api_key.as_ref().is_some_and(|s| !s.is_empty())
                        && c.tailcat_address.is_some() == shared
                        && c.tailcat_address.as_ref().is_none_or(|s| !s.is_empty()
                            && s.trim() == s
                            && !s.chars().any(char::is_control))),
                "invalid upstream credential binding"
            );
        } else {
            ensure!(
                record.is_none_or(|r| r.upstream.is_none()),
                "unexpected provider credentials"
            );
            validate_model_inputs(
                model,
                record.map_or(&[], |m| m.parameters.as_slice()),
                record.and_then(|m| m.launch_inputs.as_ref()),
                Some(record.map_or(&[], |m| m.profile_defaults.as_slice())),
            )?;
        }
    }
    for app in &site.application_deployments {
        let record = secrets
            .applications
            .iter()
            .find(|a| a.deployment_id == app.application_deployment_id);
        validate_application_inputs(
            app,
            record.map_or(&[], |a| a.parameters.as_slice()),
            record.map_or(&[], |a| a.attachments.as_slice()),
        )?;
    }
    Ok(())
}

pub(crate) fn validate_model_inputs(
    model: &ModelDeploymentDeclaration,
    parameters: &[EngineSecret],
    launch: Option<&ModelLaunchInputs>,
    defaults: Option<&[EngineSecret]>,
) -> anyhow::Result<()> {
    let Some(model_deployment_snapshot::Source::Local(local)) =
        model.snapshot.as_ref().and_then(|s| s.source.as_ref())
    else {
        ensure!(
            parameters.is_empty() && launch.is_none() && defaults.is_none_or(<[_]>::is_empty),
            "unexpected model inputs"
        );
        return Ok(());
    };
    let definitions = local
        .engine_parameter_schema
        .as_ref()
        .map_or(&[][..], |s| s.parameters.as_slice());
    let required: BTreeSet<_> = definitions
        .iter()
        .filter(|d| is_secret(d))
        .map(|d| d.parameter_id.as_str())
        .collect();
    for values in local
        .engine_parameter_values
        .iter()
        .chain(&local.profile_engine_parameter_defaults)
    {
        public_values(&values.values, &required)?;
    }
    let expected: BTreeSet<_> = local
        .private_profile_default_ids
        .iter()
        .map(String::as_str)
        .collect();
    ensure!(
        expected.len() == local.private_profile_default_ids.len() && expected.is_subset(&required),
        "invalid profile secret bindings"
    );
    if let Some(defaults) = defaults {
        private_values(
            definitions,
            expected,
            defaults.iter().map(|p| (&p.parameter_id, &p.value)),
        )?;
    }
    private_values(
        definitions,
        required,
        parameters.iter().map(|p| (&p.parameter_id, &p.value)),
    )?;

    let mut custom = 0;
    let mut literals = 0;
    for (position, token) in local
        .desired_launch_plan
        .iter()
        .flat_map(|p| &p.arguments)
        .enumerate()
    {
        use portable_model_launch_argument_token::Value;
        match token.value.as_ref() {
            Some(Value::CustomArgumentIndex(index)) => {
                ensure!(*index as usize == custom, "invalid custom argument order");
                custom += 1;
            }
            Some(Value::PrivateLiteral(_)) => {
                ensure!(
                    launch
                        .and_then(|l| l.literals.get(literals))
                        .is_some_and(|l| l.position as usize == position),
                    "missing private launch literal"
                );
                literals += 1;
            }
            _ => {}
        }
    }
    ensure!(
        launch.is_some() == (custom + literals != 0)
            && launch
                .is_none_or(|l| l.custom_arguments.len() == custom && l.literals.len() == literals),
        "incorrect private launch inputs"
    );
    Ok(())
}

/// Checks a node's private application inputs against its ordinary graph and enabled parameters.
/// Each service receives exactly the forms named by its enabled bindings.
pub fn validate_application_inputs(
    app: &ApplicationDeploymentDeclaration,
    parameters: &[ApplicationRedactionValue],
    attachments: &[ApplicationSecretAttachment],
) -> anyhow::Result<()> {
    let Some((snapshot, graph)) = app
        .snapshot
        .as_ref()
        .and_then(|s| Some((s, s.graph.as_ref()?)))
    else {
        ensure!(
            parameters.is_empty() && attachments.is_empty(),
            "unexpected application inputs"
        );
        return Ok(());
    };
    let enabled = enabled_parameters(
        &graph.parameters,
        &graph.parameter_groups,
        &snapshot.parameter_values,
    )
    .context("missing application switch")?;
    let mut required = graph
        .parameters
        .iter()
        .filter(|d| is_secret(d))
        .map(|d| d.parameter_id.as_str())
        .collect::<BTreeSet<_>>();
    public_values(&snapshot.parameter_values, &required)?;
    required.retain(|id| enabled.contains(id));
    private_values(
        &graph.parameters,
        required,
        parameters.iter().map(|p| (&p.parameter_id, &p.value)),
    )?;
    let mut expected = BTreeSet::new();
    for service in &graph.services {
        for binding in &service.secret_bindings {
            if let Some(Source::ParameterId(id)) = &binding.source
                && !enabled.contains(id.as_str())
            {
                continue;
            }
            ensure!(
                expected.insert((
                    &service.service_name,
                    &binding.binding_name,
                    &binding.environment_variable
                )),
                "duplicate service binding"
            );
        }
    }
    for a in attachments {
        ensure!(
            !a.value.is_empty()
                && expected.remove(&(&a.service_name, &a.binding_name, &a.environment_variable)),
            "unexpected private service attachment"
        );
    }
    ensure!(expected.is_empty(), "missing private service attachment");
    Ok(())
}

fn public_values(values: &[ParameterValue], private: &BTreeSet<&str>) -> anyhow::Result<()> {
    ensure!(
        values
            .iter()
            .all(|v| !private.contains(v.parameter_id.as_str())),
        "private parameter in ordinary declaration"
    );
    Ok(())
}

fn private_values<'a>(
    definitions: &[ParameterDefinition],
    mut expected: BTreeSet<&str>,
    values: impl Iterator<Item = (&'a String, &'a String)>,
) -> anyhow::Result<()> {
    for (id, value) in values {
        let definition = definitions
            .iter()
            .find(|d| d.parameter_id == *id)
            .context("unknown secret parameter")?;
        ensure!(
            expected.remove(id.as_str())
                && !value.is_empty()
                && check_value(definition, &Value::String(value.clone())).is_ok(),
            "invalid private parameter value"
        );
    }
    ensure!(expected.is_empty(), "missing private parameter");
    Ok(())
}
