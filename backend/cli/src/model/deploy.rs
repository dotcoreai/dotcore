//! Deploys one local model step by step on a terminal, or from its starting values after
//! confirmation.
//!
//! On a terminal without an agreement beforehand, a guided flow asks for each choice. Otherwise
//! the model's starting values are deployed, with the choices and overrides named on the command
//! line applied on top. Both ways build the same payload and send the same request. A dry run has
//! the server estimate the result and creates nothing: it reports the fit, how full each memory
//! would be, the bounds and largest fits, the values sizing derives, every parameter an override
//! can set with its value and what it accepts, and any reason a launch would reject the values.
//! Only an invalid override or a launch rejection fails it.

use std::io::{self, Write};

use clap::Args;
use dotcore_catalog::typed_parameters::canonical_text;
use dotcore_proto::dotcore::{
    catalog::v1::ParameterValues,
    model::v1::{
        CreateLocalModelDeploymentRequest, CreateModelDeploymentRequest, DeploymentMemoryMode,
        EstimateLocalModelResourcesResponse, LocalModelDeploymentAdvisory, ModelDeployment,
        create_model_deployment_request, deployment_memory_mode::Mode,
    },
};
use serde::Serialize;

use super::{
    context::rejected,
    estimate::estimate,
    memory::{engine_decided, memory_block, memory_mode_line},
    payload::{ModelPayload, PayloadError},
    release::{self, release_messages},
    selection::{Choices, Selection, select},
    site::DeploySite,
    view::{ParameterView, ViewParameter},
    wizard::{self, WizardDefaults},
};
use crate::{
    deploy::{PlainValue, Setting},
    management::{
        DeploymentDocument, DeploymentGroup, Manager, ManagerArgs, WaitTimeout, call_failed,
        wait_for,
    },
    output::{LazyTerminal, OutputFormat, present, require_consent, write_yaml},
    terminal::{
        ConfirmPrompt, Message, PromptError, TerminalCondition, controlling_terminal_condition,
        open_terminal,
    },
};

/// Arguments for deploying a model.
#[derive(Debug, Args)]
pub struct ModelDeployArgs {
    /// Catalog model: its ID, name, or a unique part of either. Chosen on a terminal when left
    /// out.
    #[arg(value_name = "MODEL")]
    model: Option<String>,

    /// Profile ID or name; the first that fits the target by default.
    #[arg(long)]
    profile: Option<String>,

    /// Node to deploy on; the first where a profile fits by default.
    #[arg(long)]
    node: Option<String>,

    /// Execution target on the node, when it has several.
    #[arg(long)]
    target: Option<String>,

    /// Set a parameter, or an option parameter as `option.<option-id>.<parameter-id>`; a dry run
    /// lists them.
    #[arg(long = "set", value_name = "ID=VALUE", value_parser = Setting::parse)]
    settings: Vec<Setting>,

    /// Engine release to run instead of the one the server picks; a dry run lists the releases to
    /// choose from.
    #[arg(long, value_name = "RELEASE")]
    engine_release: Option<String>,

    /// Let the engine size itself to the whole memory pool.
    #[arg(long)]
    full_gpu: bool,

    /// Size memory by context instead of using the server's default mode.
    #[arg(long, conflicts_with = "full_gpu")]
    by_context: bool,

    /// Display name of the deployment.
    #[arg(long)]
    name: Option<String>,

    /// Name of the route created with the deployment.
    #[arg(long)]
    route: Option<String>,

    /// Let anyone who can reach this site use the new route and wake its model.
    #[arg(long)]
    allow_anonymous: bool,

    /// Estimate the deployment, list its parameters and report its fit without creating it.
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

impl ModelDeployArgs {
    fn memory_mode(&self) -> Option<DeploymentMemoryMode> {
        let mode = if self.by_context {
            Mode::ByContext(Default::default())
        } else if self.full_gpu {
            Mode::FullGpu(Default::default())
        } else {
            return None;
        };
        Some(DeploymentMemoryMode { mode: Some(mode) })
    }
}

/// Deploys step by step on a terminal, else the starting values, or reports their estimate on a
/// dry run.
pub(crate) async fn model_deploy(
    arguments: ModelDeployArgs,
    format: OutputFormat,
) -> anyhow::Result<()> {
    if guided(&arguments, format, controlling_terminal_condition())? {
        let manager = arguments.manager.connect().await?;
        let deployed = wizard::run(
            &manager,
            open_terminal().as_mut(),
            WizardDefaults {
                memory_mode: arguments.memory_mode(),
                model: arguments.model,
                profile: arguments.profile,
                node: arguments.node,
                target: arguments.target,
                name: arguments.name,
                route: arguments.route,
                protected_site: manager
                    .protected_site()
                    .await
                    .map_err(call_failed(DeploymentGroup::Model, "read sign-in status"))?,
                allow_anonymous: arguments.allow_anonymous,
                settings: arguments.settings,
                engine_release: arguments.engine_release,
            },
        )
        .await?;
        // Separates the wizard's answers from the wait that follows.
        let _ = writeln!(io::stderr().lock());
        return wait_for(
            &manager,
            &mut LazyTerminal::new(),
            deployed,
            arguments.timeout.as_ref(),
            format,
        )
        .await;
    }

    let manager = arguments.manager.connect().await?;
    let (selection, payload) = starting_selection(&manager, &arguments).await?;

    if arguments.dry_run {
        let estimate = estimate(&manager, &selection, &payload).await?;
        return report_dry_run(&selection, &payload, estimate, format);
    }

    require_consent(
        arguments.yes,
        format,
        "deploying needs a terminal to confirm; run in a terminal or pass --yes",
        "deploying needs confirmation, which --yaml never asks for; pass --yes to deploy",
    )?;
    let name = deployment_name(&selection, &payload);
    if !arguments.yes {
        let question = format!(
            "Deploy {name} ({}) on {} {}?",
            selection.profile.profile_id, selection.node_name, selection.target_name
        );
        if !open_terminal().confirm(&ConfirmPrompt::new(question, true))? {
            return Err(PromptError::Cancelled.into());
        }
    }

    let deployment = manager
        .create(create_request(&selection, &payload)?)
        .await
        .map_err(call_failed(
            DeploymentGroup::Model,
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

/// The payload of an untouched deployment of the selection: its model, profile, target, name and
/// a route named after the model, with no parameter changed.
pub(super) fn starting_payload(selection: &Selection) -> ModelPayload {
    ModelPayload {
        model: selection.model.model_id.clone(),
        profile: Some(selection.profile.profile_id.clone()),
        node: Some(selection.node_name.clone()),
        target: selection
            .shared_node
            .then(|| selection.placement.execution_target_id.clone()),
        name: Some(selection.model.display_name.clone()),
        route: Some(selection.model.model_id.clone()),
        ..ModelPayload::default()
    }
}

/// The request creating the payload's deployment of the selection; every deploy sends this one.
pub(super) fn create_request(
    selection: &Selection,
    payload: &ModelPayload,
) -> Result<CreateModelDeploymentRequest, PayloadError> {
    Ok(CreateModelDeploymentRequest {
        source: Some(create_model_deployment_request::Source::Local(
            local_request(selection, payload)?,
        )),
        exposure: Some(payload.exposure()),
        model_deployment_name: payload.name.clone(),
    })
}

/// What to run where: the selection's model, profile and target with the payload's values.
pub(super) fn local_request(
    selection: &Selection,
    payload: &ModelPayload,
) -> Result<CreateLocalModelDeploymentRequest, PayloadError> {
    Ok(CreateLocalModelDeploymentRequest {
        model_id: selection.model.model_id.clone(),
        profile_id: selection.profile.profile_id.clone(),
        placement: Some(selection.placement.clone()),
        configuration: Some(payload.configuration(&selection.schema())?),
    })
}

/// The name a deployment is shown by: the payload's, else the model's.
pub(super) fn deployment_name(selection: &Selection, payload: &ModelPayload) -> String {
    payload
        .name
        .clone()
        .unwrap_or_else(|| selection.model.display_name.clone())
}

/// The operator words of the preview's advisories that need them.
pub(super) fn advisories_words(selection: &Selection) -> Vec<&'static str> {
    selection
        .advisories
        .iter()
        .filter_map(|advisory| match advisory {
            LocalModelDeploymentAdvisory::HostKvOffloadSharesMemory => {
                Some("Host KV cache offload adds no memory on a target that shares host memory")
            }
            LocalModelDeploymentAdvisory::UnifiedMemoryPoolBelowDeviceMinimum => {
                Some("The target's shared memory is below the model's per-device memory minimum")
            }
            LocalModelDeploymentAdvisory::Unspecified => None,
        })
        .collect()
}

/// Resolves the command line's choices on the site, then applies its name, route and overrides
/// to the selection's starting payload.
async fn starting_selection(
    site: &dyn DeploySite,
    arguments: &ModelDeployArgs,
) -> anyhow::Result<(Selection, ModelPayload)> {
    let mut selection = select(
        site,
        &Choices {
            model: arguments.model.as_deref().unwrap_or_default(),
            profile: arguments.profile.as_deref(),
            node: arguments.node.as_deref(),
            target: arguments.target.as_deref(),
        },
    )
    .await?;
    let mut payload = starting_payload(&selection);
    if arguments.name.is_some() {
        payload.name.clone_from(&arguments.name);
    }
    payload.allow_anonymous = arguments.allow_anonymous;
    if arguments.route.is_some() {
        payload.route.clone_from(&arguments.route);
    }
    payload.memory_mode = arguments.memory_mode();
    // The release comes first: the parameters the overrides name are the chosen release's.
    if let Some(release) = &arguments.engine_release {
        payload.engine_release = override_of(site, &selection, &payload, release).await?;
        if let Some(release) = &payload.engine_release {
            selection = selection.on_release(site, Some(release)).await?;
        }
    }
    payload.apply(&arguments.settings)?;
    payload.configuration(&selection.schema())?;
    Ok((selection, payload))
}

/// The release to send for a named one: none when it is the release the server picks anyway,
/// which is no override.
async fn override_of(
    site: &dyn DeploySite,
    selection: &Selection,
    payload: &ModelPayload,
    release: &str,
) -> anyhow::Result<Option<String>> {
    let estimate = estimate(site, selection, payload).await?;
    Ok((release::picked(&estimate) != Some(release)).then(|| release.to_owned()))
}

/// Whether the deploy is asked for step by step: on a terminal, without `--yes` or a dry run.
/// Fails, never prompting, when nothing else says what to deploy.
fn guided(
    arguments: &ModelDeployArgs,
    format: OutputFormat,
    condition: TerminalCondition,
) -> anyhow::Result<bool> {
    let named = arguments.model.is_some();
    if arguments.yes || arguments.dry_run {
        if !named {
            anyhow::bail!("deploying needs a model; pass <model>");
        }
        return Ok(false);
    }
    match (format, condition, named) {
        (OutputFormat::Yaml, _, true) => anyhow::bail!(
            "deploying needs confirmation, which --yaml never asks for; pass --yes to deploy the \
             starting values"
        ),
        (OutputFormat::Yaml, _, false) => anyhow::bail!(
            "deploying needs a model, which --yaml never asks for; pass <model> with --yes"
        ),
        (_, TerminalCondition::NonInteractive, true) => anyhow::bail!(
            "deploying needs a terminal to ask for each choice; pass --yes to deploy the starting \
             values"
        ),
        (_, TerminalCondition::NonInteractive, false) => anyhow::bail!(
            "deploying needs a model; pass <model> with --yes, or run in a terminal to choose one"
        ),
        (_, TerminalCondition::Interactive, _) => Ok(true),
    }
}

/// Prints the created deployment: its YAML document, or one line with its name, `name` when the
/// manager returned none, and its ID.
async fn report_deployed(
    manager: &Manager,
    deployment: ModelDeployment,
    name: &str,
    format: OutputFormat,
) -> anyhow::Result<()> {
    if format == OutputFormat::Yaml {
        let nodes = manager.node_names().await;
        return write_yaml(&DeploymentDocument::new(deployment, &nodes));
    }
    present(&[Message::Success(format!(
        "Deploying {} ({})",
        if deployment.model_deployment_name.is_empty() {
            name
        } else {
            &deployment.model_deployment_name
        },
        deployment.model_deployment_id
    ))])
}

/// The YAML document of a dry run: the request a deploy would send, with every choice resolved,
/// the values sizing derived, the estimate as returned and the preview's advisories.
#[derive(Serialize)]
struct DryRunDocument<'a> {
    request: CreateModelDeploymentRequest,

    derived: Vec<String>,

    estimate: &'a EstimateLocalModelResourcesResponse,

    advisories: Vec<String>,
}

/// Prints the dry run's report, failing when a launch would reject the values.
fn report_dry_run(
    selection: &Selection,
    payload: &ModelPayload,
    estimate: EstimateLocalModelResourcesResponse,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let derived = estimate
        .hardware_class_estimates
        .iter()
        .flat_map(|entry| entry.derived_engine_parameter_values.iter())
        .flat_map(|values: &ParameterValues| values.values.iter())
        .filter_map(|value| {
            Some((
                value.parameter_id.as_str(),
                canonical_text(value.value.as_ref()?),
            ))
        })
        .collect::<Vec<_>>();
    let advisories = selection
        .advisories
        .iter()
        .map(|advisory| advisory.as_str_name().to_owned())
        .collect::<Vec<_>>();
    let rejection = rejected(&estimate);

    if format == OutputFormat::Yaml {
        write_yaml(&DryRunDocument {
            request: create_request(selection, payload)?,
            derived: derived.iter().map(|(id, _)| (*id).to_owned()).collect(),
            estimate: &estimate,
            advisories,
        })?;
    } else {
        let mut messages =
            dry_run_messages(selection, &estimate, payload, &advisories_words(selection));
        messages.extend(parameter_table(
            selection,
            payload,
            engine_decided(&estimate, payload.memory_mode.as_ref()),
            &derived,
        ));
        present(&messages)?;
    }
    match rejection {
        Some(rejected) => anyhow::bail!("a launch would reject these values: {}", rejected.text),
        None => Ok(()),
    }
}

/// The parameters an override can set, each with the value the deployment would take and what it
/// accepts; without the `engine_decided` ones, which the memory mode leaves to the engine.
fn parameter_table(
    selection: &Selection,
    payload: &ModelPayload,
    engine_decided: &[String],
    derived: &[(&str, String)],
) -> Vec<Message> {
    let view = ParameterView::new(
        &selection.model,
        &selection.snapshot,
        selection.compatibility.as_ref(),
        engine_decided,
    );
    if view.parameters.is_empty() {
        return Vec::new();
    }
    let rows = view
        .parameters
        .iter()
        .map(|parameter| {
            let (key, set) = match parameter.key.split_once('.').filter(|_| parameter.option) {
                Some((option, name)) => (
                    format!("option.{}", parameter.key),
                    payload
                        .options
                        .get(option)
                        .and_then(|values| values.get(name)),
                ),
                None => (
                    parameter.key.clone(),
                    payload.parameters.get(&parameter.key),
                ),
            };
            vec![
                key,
                parameter_value(parameter, set, derived),
                parameter_accepts(parameter),
            ]
        })
        .collect();
    vec![
        Message::Heading("Parameters, set with --set <parameter>=<value>".to_owned()),
        Message::Table {
            header: vec![
                "Parameter".to_owned(),
                "Value".to_owned(),
                "Accepts".to_owned(),
            ],
            rows,
        },
    ]
}

/// Explicit values take precedence over mode-specific defaults returned by the server.
fn parameter_value(
    parameter: &ViewParameter,
    set: Option<&PlainValue>,
    derived: &[(&str, String)],
) -> String {
    match set {
        Some(PlainValue::Boolean(value)) => value.to_string(),
        Some(PlainValue::Number(value)) => value.to_string(),
        Some(PlainValue::Text(text)) => text.clone(),
        None if parameter.secret => "secret".to_owned(),
        None if parameter.follows => "follows".to_owned(),
        None => derived
            .iter()
            .find(|(id, _)| *id == parameter.key)
            .map(|(_, text)| text.clone())
            .or_else(|| parameter.starting.clone())
            .unwrap_or_else(|| "unset".to_owned()),
    }
}

/// What a parameter accepts, marking the advanced ones.
fn parameter_accepts(parameter: &ViewParameter) -> String {
    if parameter.advanced {
        format!("{}, advanced", parameter.accepts)
    } else {
        parameter.accepts.clone()
    }
}

fn dry_run_messages(
    selection: &Selection,
    estimate: &EstimateLocalModelResourcesResponse,
    payload: &ModelPayload,
    advisories: &[&str],
) -> Vec<Message> {
    use dotcore_proto::dotcore::deployment::v1::MemoryFit;

    let place = format!(
        "{} ({}) on {} {}",
        selection.model.display_name,
        selection.profile.profile_id,
        selection.node_name,
        selection.target_name
    );
    let mut messages = vec![match estimate
        .placement_preview
        .as_ref()
        .map(|preview| preview.free_memory_fit())
    {
        Some(MemoryFit::Fits) => Message::Success(format!("{place} fits now")),
        Some(MemoryFit::Exceeds) => Message::Warning(format!("{place} exceeds the free memory")),
        _ => Message::Info(format!("{place}: fit unknown")),
    }];
    messages.extend(memory_mode_line(estimate, payload.memory_mode.as_ref()));
    messages.extend(memory_block(estimate));
    messages.extend(release_messages(estimate));
    messages.extend(
        advisories
            .iter()
            .map(|advisory| Message::Warning((*advisory).to_owned())),
    );
    messages
}
