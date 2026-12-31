//! Shows what an operator needs to manage one model deployment, for example its state, node,
//! model, download progress or failure message.
//!
//! It prints labeled values for what is known, on the terminal or as plain text without one. Asked
//! for YAML, it prints the deployment as the manager returns it, with the secret values it leaves
//! out filled in when asked.

use clap::Args;
use dotcore_proto::dotcore::model::v1::{
    ModelDeployment, SharedModelState, SharingSiteConnection, SharingSiteObservation,
    model_deployment_snapshot,
};

use super::{
    context::overcommit_label,
    memory::memory_mode_label,
    node_of, parameters,
    projection::{
        desired_state_label, model_display_name, presentation_name, state_label, state_overridden,
    },
};
use crate::{
    hardware::gib,
    management::{
        DeploymentDocument, ManagedDeployment, ManagerArgs, NodeNames, find_deployment, single_line,
    },
    output::{OutputFormat, present, write_yaml},
    parameters::{ParameterRow, parameter_messages},
    terminal::Message,
};

/// Arguments selecting the model deployment to show.
#[derive(Debug, Args)]
pub struct ModelShowArgs {
    /// Name or ID of the model deployment.
    #[arg(value_name = "DEPLOYMENT")]
    reference: String,

    /// Print secret parameter values instead of masking them.
    #[arg(long)]
    reveal_secrets: bool,

    #[command(flatten)]
    manager: ManagerArgs,
}

/// Shows the deployment as YAML when asked, else as labeled values.
pub(crate) async fn model_show(
    arguments: ModelShowArgs,
    format: OutputFormat,
) -> anyhow::Result<()> {
    let manager = arguments.manager.connect().await?;
    let mut deployment = find_deployment::<ModelDeployment>(&manager, &arguments.reference).await?;
    if arguments.reveal_secrets {
        parameters::reveal_secrets(&manager, &mut deployment).await?;
    }
    let nodes = manager.node_names().await;

    if format == OutputFormat::Yaml {
        return write_yaml(&DeploymentDocument::new(deployment, &nodes));
    }

    let details = Details::of(&deployment, &nodes);

    let mut messages = vec![
        Message::Heading(format!("Model deployment {}", details.name)),
        Message::KeyValues(details.pairs()),
    ];
    messages.extend(parameter_messages(&details.parameters));
    present(&messages)
}

/// The shown facts of one deployment; absent facts are empty.
struct Details {
    id: String,
    name: String,
    state: &'static str,
    desired_state: &'static str,
    node: String,
    execution_target: String,
    execution_target_name: String,
    model: String,
    profile: String,
    engine: String,
    memory_mode: &'static str,
    memory_label: &'static str,
    memory: String,
    total_context: String,
    context_per_request: String,
    overcommit: String,
    shared_context: &'static str,
    advisory: String,
    progress: String,
    failure: String,
    message: String,
    shared_by: String,
    sharing_site: String,
    image_input: &'static str,
    parameters: Vec<ParameterRow>,
}

impl Details {
    fn of(deployment: &ModelDeployment, nodes: &NodeNames) -> Self {
        let state = state_label(deployment);
        let observed = deployment.state.as_ref();
        let (profile, engine) = match deployment
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.source.as_ref())
        {
            Some(model_deployment_snapshot::Source::Local(local)) => (
                local.profile_id.as_str(),
                local
                    .engine_artifact
                    .as_ref()
                    .map_or("", |artifact| artifact.engine_release_id.as_str()),
            ),
            _ => ("", ""),
        };
        let local = match deployment
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.source.as_ref())
        {
            Some(model_deployment_snapshot::Source::Local(local)) => Some(local),
            _ => None,
        };
        let memory_mode = local
            .and_then(|local| local.memory_mode.as_ref())
            .and_then(|mode| mode.mode.as_ref())
            .map_or("", memory_mode_label);
        let sizing = local.and_then(|local| local.sizing.as_ref());
        let started = deployment.started_context.as_ref();
        let tokens = |value: Option<u64>| value.map_or_else(String::new, |value| value.to_string());
        let failure = observed
            .and_then(|state| state.failure.as_ref())
            .map_or_else(String::new, |failure| {
                let text = if failure.message.is_empty() {
                    &failure.code
                } else {
                    &failure.message
                };
                single_line(text)
            });
        let message = observed
            .filter(|_| !state_overridden(deployment))
            .map(|state| single_line(&state.status_message))
            .filter(|message| !message.eq_ignore_ascii_case(state))
            .unwrap_or_default();
        let sharing_site = observed.and_then(|state| state.sharing_site.as_ref());
        let shared_by = deployment
            .upstream_desired_configuration
            .as_ref()
            .filter(|_| deployment.friend_model)
            .and_then(|configuration| configuration.boundary.as_ref())
            .map_or_else(String::new, |boundary| single_line(&boundary.trust_domain));
        let connected = sharing_site
            .is_some_and(|observed| observed.connection() == SharingSiteConnection::Connected);
        let progress = observed
            .and_then(|state| state.progress.as_ref())
            .and_then(|progress| progress.percent)
            .map_or_else(String::new, |percent| format!("{percent}%"));

        Self {
            id: single_line(&deployment.model_deployment_id),
            name: single_line(presentation_name(deployment)),
            state,
            desired_state: desired_state_label(deployment.desired_state()),
            node: single_line(node_of(deployment, nodes).unwrap_or("")),
            execution_target: deployment
                .placement()
                .map_or_else(String::new, |placement| {
                    single_line(&placement.execution_target_id)
                }),
            execution_target_name: deployment
                .placement()
                .map_or_else(String::new, |placement| {
                    single_line(
                        nodes.target_display(
                            &placement.site_node_id,
                            &placement.execution_target_id,
                        ),
                    )
                }),
            model: single_line(model_display_name(deployment)),
            profile: single_line(profile),
            engine: single_line(engine),
            memory_mode,
            memory_label: if sizing.is_some_and(|sizing| sizing.whole_pool_claim) {
                "memory claim"
            } else {
                "memory estimate"
            },
            memory: sizing
                .and_then(|sizing| sizing.accelerator_memory_bytes)
                .map_or_else(String::new, gib),
            total_context: tokens(started.and_then(|started| started.total_context_tokens)),
            context_per_request: tokens(
                started
                    .and_then(|started| started.context_tokens_per_request)
                    .or_else(|| sharing_site.and_then(|observed| observed.context_per_request)),
            ),
            shared_context: if started.is_some_and(|started| started.shared_context_contention) {
                super::context::SHARED_CONTEXT_WARNING
            } else {
                ""
            },
            overcommit: started
                .and_then(|started| started.overcommit.as_ref())
                .and_then(overcommit_label)
                .map_or_else(String::new, |label| {
                    format!("once the total context is full, {label}")
                }),
            advisory: deployment.started_context_advisory.as_ref().map_or_else(
                String::new,
                |advisory| {
                    format!(
                        "started with less total context than the {} tokens resolved",
                        advisory.resolved_total_context_tokens
                    )
                },
            ),
            progress,
            failure,
            message,
            shared_by,
            sharing_site: sharing_site.map_or_else(String::new, |observed| {
                sharing_site_label(observed).to_owned()
            }),
            image_input: match (connected, sharing_site) {
                (true, Some(observed)) if observed.image_input => "yes",
                (true, Some(_)) => "no",
                _ => "",
            },
            parameters: parameters::rows(deployment),
        }
    }

    /// The labeled values for a terminal, without the ones that are absent.
    fn pairs(&self) -> Vec<(String, String)> {
        [
            ("name", self.name.as_str()),
            ("id", &self.id),
            ("state", self.state),
            ("desired", self.desired_state),
            ("node", &self.node),
            ("target", &self.execution_target_name),
            ("target id", &self.execution_target),
            ("model", &self.model),
            ("profile", &self.profile),
            ("engine", &self.engine),
            ("memory mode", self.memory_mode),
            (self.memory_label, &self.memory),
            ("total context", &self.total_context),
            ("context per request", &self.context_per_request),
            ("overcommitted", &self.overcommit),
            ("shared context", self.shared_context),
            ("advisory", &self.advisory),
            ("progress", &self.progress),
            ("failure", &self.failure),
            ("message", &self.message),
            ("shared by", &self.shared_by),
            ("on the sharing site", &self.sharing_site),
            ("image input", self.image_input),
        ]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(label, value)| (label.to_owned(), value.to_owned()))
        .collect()
    }
}

/// A friend's model as its sharing site showed it: the model's state there once connected, else
/// why the sharing site can't serve it.
fn sharing_site_label(observed: &SharingSiteObservation) -> &'static str {
    match observed.connection() {
        SharingSiteConnection::Connected => match observed.shared_model_state() {
            SharedModelState::Ready => "ready",
            SharedModelState::Sleeping => "sleeping",
            SharedModelState::Starting => "starting",
            SharedModelState::Unavailable | SharedModelState::Unspecified => "unavailable",
        },
        SharingSiteConnection::Connecting => "connecting",
        SharingSiteConnection::Offline => "offline",
        SharingSiteConnection::Revoked => "share revoked",
        SharingSiteConnection::VersionMismatch => "Dotcore versions don't match",
        SharingSiteConnection::Failed | SharingSiteConnection::Unspecified => "error",
    }
}
