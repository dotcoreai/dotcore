//! Identifies the exact strings the manager keeps outside its ordinary declaration.
//!
//! The retained parameter definitions, not today's catalog, decide which values are secret.
//! Both directions visit the same slots in declaration order, including repeated argument copies.

use dotcore_catalog::{sensitive_argument_values, typed_parameters::is_secret};
use dotcore_proto::dotcore::{
    catalog::v1::{ParameterDefinition, ParameterValue, parameter_value},
    model::v1::{
        PortableModelLaunchPlan, model_deployment_snapshot::Source,
        portable_model_launch_argument_token::Value,
    },
    site::v1::Site,
};

use super::{Entry, Field, Location, REFERENCE};

type Slot<'a> = (Location, &'a mut String);

pub(super) fn split(site: &mut Site) -> anyhow::Result<Vec<Entry>> {
    Ok(slots(site, false)?
        .into_iter()
        .enumerate()
        .map(|(index, (location, value))| Entry {
            location,
            value: std::mem::replace(value, format!("{REFERENCE}{index}")),
        })
        .collect())
}

pub(super) fn join(site: &mut Site, entries: &[Entry]) -> anyhow::Result<()> {
    let stored = slots(site, true)?;
    anyhow::ensure!(
        stored.len() == entries.len(),
        "site has inline secrets or missing private references"
    );
    for (index, ((location, value), entry)) in stored.into_iter().zip(entries).enumerate() {
        anyhow::ensure!(
            location == entry.location && *value == format!("{REFERENCE}{index}"),
            "site contains an inline secret or mismatched private reference"
        );
        value.clone_from(&entry.value);
    }
    // Only the restored literals reveal which flags and repeated values require protection.
    let expected = slots(site, false)?;
    anyhow::ensure!(
        expected.len() == entries.len()
            && expected
                .into_iter()
                .zip(entries)
                .all(|((location, value), entry)| location == entry.location
                    && *value == entry.value),
        "site contains inline secrets or unexpected private references"
    );
    Ok(())
}

fn slots(site: &mut Site, stored: bool) -> anyhow::Result<Vec<Slot<'_>>> {
    let mut result = Vec::new();
    if let Some(token) = &mut site.hugging_face_token {
        result.push((
            Location {
                deployment: None,
                field: Field::HuggingFaceToken,
            },
            token,
        ));
    }
    for model in &mut site.model_deployments {
        let id = &model.model_deployment_id;
        if let Some(config) = &mut model.upstream_desired_configuration {
            if !config.api_key.is_empty() {
                result.push(slot(id, Field::UpstreamKey, &mut config.api_key));
            }
            if let Some(endpoint) = &mut config.endpoint
                && !endpoint.tailcat_address.is_empty()
            {
                result.push(slot(
                    id,
                    Field::TailcatAddress,
                    &mut endpoint.tailcat_address,
                ));
            }
        }
        if let Some(Source::Local(local)) = model
            .snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.source.as_mut())
        {
            let schema = local
                .engine_parameter_schema
                .as_ref()
                .map_or(&[][..], |s| s.parameters.as_slice());
            let start = result.len();
            for (values, kind) in [
                (
                    &mut local.engine_parameter_values,
                    Field::EngineParameter as fn(String) -> Field,
                ),
                (
                    &mut local.profile_engine_parameter_defaults,
                    Field::ProfileDefault,
                ),
            ] {
                if let Some(values) = values {
                    parameters(&mut result, id, schema, &mut values.values, kind)?;
                }
            }
            let secrets = result[start..]
                .iter()
                .map(|(_, value)| value.to_string())
                .collect();
            arguments(
                &mut result,
                id,
                &mut local.custom_argument_tokens,
                local.desired_launch_plan.as_mut(),
                secrets,
                stored,
            );
        }
    }
    for app in &mut site.application_deployments {
        let id = &app.application_deployment_id;
        if let Some(snapshot) = &mut app.snapshot {
            let schema = snapshot
                .graph
                .as_ref()
                .map_or(&[][..], |graph| graph.parameters.as_slice());
            parameters(
                &mut result,
                id,
                schema,
                &mut snapshot.parameter_values,
                Field::ApplicationParameter,
            )?;
        }
        for attachment in &mut app.secret_attachments {
            result.push(slot(
                id,
                Field::SecretAttachment {
                    service: attachment.service_name.clone(),
                    binding: attachment.binding_name.clone(),
                    environment: attachment.environment_variable.clone(),
                },
                &mut attachment.value,
            ));
        }
    }
    Ok(result)
}

fn slot<'a>(deployment: &str, field: Field, value: &'a mut String) -> Slot<'a> {
    (
        Location {
            deployment: Some(deployment.to_owned()),
            field,
        },
        value,
    )
}

fn parameters<'a>(
    result: &mut Vec<Slot<'a>>,
    id: &str,
    schema: &[ParameterDefinition],
    values: &'a mut [ParameterValue],
    field: fn(String) -> Field,
) -> anyhow::Result<()> {
    for value in values {
        if schema.iter().any(|definition| {
            definition.parameter_id == value.parameter_id && is_secret(definition)
        }) {
            let Some(parameter_value::Value::String(secret)) = &mut value.value else {
                anyhow::bail!("secret parameter requires a string value");
            };
            result.push(slot(id, field(value.parameter_id.clone()), secret));
        }
    }
    Ok(())
}

fn arguments<'a>(
    result: &mut Vec<Slot<'a>>,
    id: &str,
    custom: &'a mut [String],
    plan: Option<&'a mut PortableModelLaunchPlan>,
    mut secrets: Vec<String>,
    stored: bool,
) {
    let literals = plan
        .into_iter()
        .flat_map(|plan| &mut plan.arguments)
        .map(|argument| match &mut argument.value {
            Some(Value::Literal(value)) => Some(value),
            _ => None,
        })
        .collect::<Vec<_>>();
    let custom = custom.iter_mut().map(Some).collect::<Vec<_>>();
    let lists = [
        (custom, Field::CustomArgument as fn(usize) -> Field),
        (literals, Field::LaunchLiteral),
    ];
    if !stored {
        for (tokens, _) in &lists {
            let values = sensitive_argument_values(
                tokens
                    .iter()
                    .map(|token| token.as_deref().map_or("", String::as_str)),
            );
            secrets.extend(values.flatten().map(str::to_owned));
        }
    }
    for (tokens, field) in lists {
        for (index, token) in tokens.into_iter().enumerate() {
            if let Some(value) = token
                && (value.starts_with(REFERENCE)
                    || !stored
                        && secrets
                            .iter()
                            .any(|secret| !secret.is_empty() && value.contains(secret)))
            {
                result.push(slot(id, field(index), value));
            }
        }
    }
}
