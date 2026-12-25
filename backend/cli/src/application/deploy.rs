//! Deploys one catalog application step by step on a terminal, or from its defaults with the
//! choices and overrides named on the command line applied on top.
//!
//! A dry run resolves the application, its target and its route, types the overrides, and lists
//! every parameter and storage choice with the value the deployment would take, without creating
//! anything. Applications have no preview: ranges, choices and which parameters are switched on are
//! the server's to check when the deployment is created, and the dry run says so.

use std::io::{self, Write};

use clap::Args;
use dotcore_catalog::{
    parameter_groups::{enabled_parameters, enabler},
    typed_parameters::{canonical_text, is_secret},
};
use dotcore_proto::dotcore::{
    application::v1::{ApplicationDeployment, CreateApplicationDeploymentRequest},
    catalog::v1::{Application, ParameterDefinition, ParameterValue, ParameterVisibility},
};
use serde::Serialize;

use super::{
    payload::{AppPayload, STORAGE_PREFIX, create_request, placement_word, storage_choices},
    selection::{Choices, Selection, select, takes_route},
    site::AppSite,
    wizard::{self, WizardDefaults},
};
use crate::{
    deploy::{Setting, parameter_accepts},
    management::{
        DeploymentDocument, DeploymentGroup, Manager, ManagerArgs, WaitTimeout, call_failed,
        single_line, wait_for,
    },
    output::{LazyTerminal, OutputFormat, present, write_yaml},
    parameters::{SECRET_MASK, mask_secret_values},
    terminal::{
        Message, TerminalCondition, controlling_terminal_condition, notify_stderr, open_terminal,
    },
};

/// Arguments for deploying an application.
#[derive(Debug, Args)]
pub struct ApplicationDeployArgs {
    /// Catalog application: its ID, name, or a unique part of either. Chosen on a terminal when
    /// left out.
    #[arg(value_name = "APP")]
    application: Option<String>,

    /// Node to deploy on; the site's best for the application by default.
    #[arg(long)]
    node: Option<String>,

    /// Execution target on the node, when it has several.
    #[arg(long)]
    target: Option<String>,

    /// Set a parameter, or a storage placement as `storage.<service>.<binding>`; a dry run lists
    /// them.
    #[arg(long = "set", value_name = "ID=VALUE", value_parser = Setting::parse)]
    settings: Vec<Setting>,

    /// Display name of the deployment; the application's name by default.
    #[arg(long)]
    name: Option<String>,

    /// Existing chat inference route to link, by name; none by default.
    #[arg(long)]
    route: Option<String>,

    /// Resolve the deployment and list its parameters without creating it.
    #[arg(long)]
    dry_run: bool,

    /// Wait until the deployment is ready or fails, showing its start steps, as `wait` does.
    #[arg(long, conflicts_with = "dry_run")]
    wait: bool,

    /// With `--wait`, stop waiting after this long, such as 90s, 30m or 2h, and exit with code
    /// 124.
    #[arg(long, value_name = "DURATION", requires = "wait")]
    timeout: Option<WaitTimeout>,

    /// Deploy without asking for confirmation.
    #[arg(long)]
    yes: bool,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Deploys step by step on a terminal, else from the defaults and overrides, or reports what a
/// deploy would send on a dry run.
pub(crate) async fn application_deploy(
    arguments: ApplicationDeployArgs,
    format: OutputFormat,
) -> anyhow::Result<()> {
    if guided(&arguments, format, controlling_terminal_condition())? {
        let manager = arguments.manager.connect().await?;
        let deployment = wizard::run(
            &manager,
            open_terminal().as_mut(),
            WizardDefaults {
                application: arguments.application,
                node: arguments.node,
                target: arguments.target,
                route: arguments.route,
                name: arguments.name,
                settings: arguments.settings,
            },
        )
        .await?;
        // Separates the wizard's answers from the wait that follows.
        let _ = writeln!(io::stderr().lock());
        return wait_for(
            &manager,
            &mut LazyTerminal::new(),
            deployment,
            arguments.timeout.as_ref(),
            format,
        )
        .await;
    }

    let Some(application) = arguments.application.as_deref() else {
        anyhow::bail!("deploying needs an application; pass <app>");
    };
    let manager = arguments.manager.connect().await?;
    let selection = select(
        &manager,
        &Choices {
            application,
            node: arguments.node.as_deref(),
            target: arguments.target.as_deref(),
            route: arguments.route.as_deref(),
        },
    )
    .await?;
    let mut payload = AppPayload::from_settings(&selection.application, &arguments.settings)?;
    payload.name.clone_from(&arguments.name);

    if let Some(warning) = &selection.defaults.warning {
        notify_stderr(
            &[Message::Warning(warning.clone())],
            &format!("Warning: {warning}"),
        );
    }
    if arguments.dry_run {
        return report_dry_run(&selection, &payload, format);
    }

    let name = deployment_name(&selection, &payload);
    let deployment = manager
        .create(create_request(&selection, &payload))
        .await
        .map_err(call_failed(
            DeploymentGroup::Application,
            format!("deploy {name}"),
        ))?;
    if arguments.wait {
        return wait_for(
            &manager,
            &mut LazyTerminal::new(),
            deployment,
            arguments.timeout.as_ref(),
            format,
        )
        .await;
    }
    report_deployed(&manager, deployment, &name, format).await
}

/// Whether the deploy is asked for step by step: on a terminal, without `--yes` or a dry run.
/// Fails, never prompting, when nothing else says what to deploy.
fn guided(
    arguments: &ApplicationDeployArgs,
    format: OutputFormat,
    condition: TerminalCondition,
) -> anyhow::Result<bool> {
    let named = arguments.application.is_some();
    if arguments.yes || arguments.dry_run {
        if !named {
            anyhow::bail!("deploying needs an application; pass <app>");
        }
        return Ok(false);
    }
    match (format, condition, named) {
        (OutputFormat::Yaml, _, true) => anyhow::bail!(
            "deploying needs confirmation, which --yaml never asks for; pass --yes to deploy"
        ),
        (OutputFormat::Yaml, _, false) => anyhow::bail!(
            "deploying needs an application, which --yaml never asks for; pass <app> with --yes"
        ),
        (_, TerminalCondition::NonInteractive, true) => anyhow::bail!(
            "deploying needs a terminal to ask for each choice; pass --yes to deploy the defaults"
        ),
        (_, TerminalCondition::NonInteractive, false) => anyhow::bail!(
            "deploying needs an application; pass <app> with --yes, or run in a terminal to \
             choose one"
        ),
        (_, TerminalCondition::Interactive, _) => Ok(true),
    }
}

/// The name a deployment is shown by: the payload's, else the application's.
pub(super) fn deployment_name(selection: &Selection, payload: &AppPayload) -> String {
    payload
        .name
        .clone()
        .unwrap_or_else(|| selection.application.display_name.clone())
}

/// Prints the created deployment: its YAML document, or one line with its name, `name` when the
/// manager returned none, and its ID.
pub(super) async fn report_deployed(
    manager: &Manager,
    deployment: ApplicationDeployment,
    name: &str,
    format: OutputFormat,
) -> anyhow::Result<()> {
    if format == OutputFormat::Yaml {
        let nodes = manager.node_names().await;
        return write_yaml(&DeploymentDocument::new(deployment, &nodes));
    }
    present(&[Message::Success(format!(
        "Deploying {} ({})",
        if deployment.application_deployment_name.is_empty() {
            name
        } else {
            &deployment.application_deployment_name
        },
        deployment.application_deployment_id
    ))])
}

/// The YAML document of a dry run: the request a deploy would send and the catalog application,
/// secrets masked, with the names of the chosen target and route.
#[derive(Serialize)]
struct DryRunDocument<'a> {
    request: CreateApplicationDeploymentRequest,

    application: &'a Application,

    node: &'a str,

    target: &'a str,

    route: Option<&'a str>,
}

/// Prints the dry run's report: the request as YAML, or what the deployment would be and every
/// value an override can set.
fn report_dry_run(
    selection: &Selection,
    payload: &AppPayload,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let definitions = parameter_definitions(&selection.application);
    if format == OutputFormat::Yaml {
        let mut request = create_request(selection, payload);
        mask_secret_values(definitions, &mut request.parameter_values);
        return write_yaml(&DryRunDocument {
            request,
            application: &selection.application,
            node: &selection.target.node_name,
            target: &selection.target.target_name,
            route: selection.route.as_ref().map(|route| route.name.as_str()),
        });
    }

    let mut messages = vec![Message::KeyValues(summary(selection, payload))];
    messages.extend(parameter_table(selection, payload));
    messages.extend(storage_table(&selection.application, payload));
    messages.push(Message::Info(
        "The manager checks these values when the deployment is created.".to_owned(),
    ));
    present(&messages)
}

/// The facts of the deployment, as the console's summary shows them.
fn summary(selection: &Selection, payload: &AppPayload) -> Vec<(String, String)> {
    let application = &selection.application;
    let mut facts = vec![(
        "Application".to_owned(),
        single_line(&format!(
            "{} ({})",
            application.display_name, application.application_id
        )),
    )];
    if takes_route(application) || selection.route.is_some() {
        facts.push((
            "Inference route".to_owned(),
            selection
                .route
                .as_ref()
                .map_or_else(|| "None".to_owned(), |route| single_line(&route.name)),
        ));
    }
    facts.push((
        "Machine".to_owned(),
        single_line(&format!(
            "{} · {}",
            selection.target.node_name, selection.target.target_name
        )),
    ));
    facts.push((
        "GPU devices".to_owned(),
        if selection.target.devices.is_empty() {
            "none".to_owned()
        } else {
            single_line(&selection.target.devices.join(", "))
        },
    ));
    facts.push((
        "Deployment name".to_owned(),
        single_line(&deployment_name(selection, payload)),
    ));
    facts
}

/// The parameters an override can set, each with the value the deployment would take, what it
/// accepts, and whether it is advanced or off until another parameter switches it on.
fn parameter_table(selection: &Selection, payload: &AppPayload) -> Vec<Message> {
    let application = &selection.application;
    let definitions = parameter_definitions(application);
    if definitions.is_empty() {
        return Vec::new();
    }
    let groups = application
        .graph
        .as_ref()
        .map(|graph| graph.parameter_groups.as_slice())
        .unwrap_or_default();
    let values = taken_values(selection, definitions, payload);
    let enabled = enabled_parameters(definitions, groups, &values);
    let rows = definitions
        .iter()
        .map(|definition| {
            let off = enabled
                .as_ref()
                .is_some_and(|enabled| !enabled.contains(definition.parameter_id.as_str()));
            let mut accepts = parameter_accepts(definition);
            if definition.visibility() == ParameterVisibility::Advanced {
                accepts.push_str(", advanced");
            }
            if off && let Some(enabler) = enabler(definition, groups) {
                accepts.push_str(&format!(", off until {enabler} is true"));
            }
            vec![
                single_line(&definition.parameter_id),
                if off {
                    "off".to_owned()
                } else {
                    shown_value(definition, &values)
                },
                single_line(&accepts),
            ]
        })
        .collect();
    vec![
        Message::Heading("Parameters, set with --set <parameter>=<value>".to_owned()),
        Message::Table {
            header: ["Parameter", "Value", "Accepts"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            rows,
        },
    ]
}

/// The storage bindings an override can place, each with the placement the deployment would take
/// and the placements it accepts.
fn storage_table(application: &Application, payload: &AppPayload) -> Vec<Message> {
    let choices = storage_choices(application);
    if choices.is_empty() {
        return Vec::new();
    }
    let rows = choices
        .iter()
        .map(|choice| {
            let picked = payload
                .storage
                .iter()
                .find(|set| {
                    set.service_name == choice.service
                        && set.binding_name == choice.binding.binding_name
                })
                .map(|set| set.placement())
                .or_else(|| choice.binding.placements().next())
                .map_or("unset", placement_word);
            vec![
                single_line(&format!("{STORAGE_PREFIX}{}", choice.key())),
                picked.to_owned(),
                choice
                    .binding
                    .placements()
                    .map(placement_word)
                    .collect::<Vec<_>>()
                    .join(" or "),
            ]
        })
        .collect();
    vec![
        Message::Heading(
            "Storage, set with --set storage.<service>.<binding>=<placement>".to_owned(),
        ),
        Message::Table {
            header: ["Storage", "Placement", "Accepts"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            rows,
        },
    ]
}

/// The values the deployment would take: each parameter's default, replaced by the payload's
/// value when it sets one.
fn taken_values(
    selection: &Selection,
    definitions: &[ParameterDefinition],
    payload: &AppPayload,
) -> Vec<ParameterValue> {
    definitions
        .iter()
        .filter_map(|definition| {
            payload
                .parameters
                .iter()
                .find(|value| value.parameter_id == definition.parameter_id)
                .cloned()
                .or_else(|| {
                    selection
                        .parameter_default(definition)
                        .map(|value| ParameterValue {
                            parameter_id: definition.parameter_id.clone(),
                            value: Some(value),
                        })
                })
        })
        .collect()
}

/// A parameter's value as the dry run shows it: masked when secret, `generated` for a secret
/// left out, `unset` without a value.
fn shown_value(definition: &ParameterDefinition, values: &[ParameterValue]) -> String {
    let value = values
        .iter()
        .find(|value| value.parameter_id == definition.parameter_id)
        .and_then(|value| value.value.as_ref());
    match value {
        Some(_) if is_secret(definition) => SECRET_MASK.to_owned(),
        Some(value) => single_line(&canonical_text(value)),
        None if is_secret(definition) => "generated".to_owned(),
        None => "unset".to_owned(),
    }
}

fn parameter_definitions(application: &Application) -> &[ParameterDefinition] {
    application
        .graph
        .as_ref()
        .map(|graph| graph.parameters.as_slice())
        .unwrap_or_default()
}
