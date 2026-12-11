//! Node-side application deployment logs.
//!
//! The node serves the output of each preparation step it ran for the deployment's services,
//! resolves its own group from the installed assignment and its pinned launch identities,
//! exactly as it launches it, and redacts the secret attachment values and the secret parameter
//! values from both before any entry leaves it, so a secret is redacted in its plain form as
//! well as in the form its service receives.

use std::{net::Ipv4Addr, sync::Arc};

use anyhow::anyhow;
use dotcore_artifact::PreparationStep;
use dotcore_catalog::typed_parameters::{canonical_value_text, is_secret};
use dotcore_proto::dotcore::application::v1::{
    ApplicationDeploymentDeclaration, ApplicationDeploymentDesiredState,
};
use dotcore_runtime::{
    RuntimeBackendError, RuntimeLogSource, RuntimeLogSourceHistory, RuntimeLogSourceSelection,
    RuntimeLogSourceStream, WorkloadGroupLaunch,
};
use dotcore_site::view::fencing::AcceptedApplicationOwnerInput;

use super::{
    launch::workload_group_launch, node::classify_application_assignment,
    realization::NodeRealizationRecords, reconciliation::with_launch_identities,
};
use crate::application::controller::{ApplicationLifecycleError, InferenceRouteResolver};
use crate::application::log_sources::{select_sources, service_sources, step_sources};
use crate::{
    deployment_logs::{
        DeploymentLogOwner, DeploymentLogOwnerFuture, OwnerLogSources, PreparationLogs,
        PreparationOwner, WorkloadLifecycle, step_from_source_name,
    },
    dispatch::application::ApplicationRuntimeMap,
    management_logs::{
        DeploymentLogError, DeploymentLogFollowQuery, DeploymentLogReadQuery, ProtectedLogValues,
    },
};

/// Node-side log owner for the application deployments assigned in the node's installed
/// view.
///
/// It serves the preparation steps the node retains for a deployment's services ahead of its
/// workloads, and compiles each group from the installed assignment, with the launch identities
/// this node pinned and the route name the view projects, exactly as the node's realizer
/// launches it. A deployment this node has not started realizing, one assigned for teardown, or
/// one whose assignment is invalid for this node reads as not created, while its steps stay
/// readable. A follow of every source also receives the workload changes the realizer
/// publishes, so it can announce each container again.
pub(crate) struct NodeApplicationLogs {
    input: AcceptedApplicationOwnerInput,
    records: Arc<dyn NodeRealizationRecords>,
    routes: Arc<dyn InferenceRouteResolver>,
    runtimes: ApplicationRuntimeMap,
    publication_host: Ipv4Addr,
    preparation: PreparationLogs,
    lifecycle: WorkloadLifecycle,
}

impl NodeApplicationLogs {
    pub(in crate::application) fn new(
        input: AcceptedApplicationOwnerInput,
        records: Arc<dyn NodeRealizationRecords>,
        routes: Arc<dyn InferenceRouteResolver>,
        runtimes: ApplicationRuntimeMap,
        publication_host: Ipv4Addr,
        preparation: PreparationLogs,
        lifecycle: WorkloadLifecycle,
    ) -> Self {
        Self {
            input,
            records,
            routes,
            runtimes,
            publication_host,
            preparation,
            lifecycle,
        }
    }

    fn resolve(
        &self,
        deployment_id: &str,
        requested_sources: &[String],
    ) -> Result<NodeDeploymentSources, DeploymentLogError> {
        let Some(installed) = self.input.installed() else {
            // Without an installed view, as after a manager restart cleared it, this incarnation
            // realizes nothing and knows no service, so only the named sources can be answered:
            // retained steps from the store, the other names as not created. No launch value is
            // known to redact from step lines then.
            if requested_sources.is_empty() {
                return Err(DeploymentLogError::NotFound);
            }
            let (steps, workload): (Vec<_>, Vec<_>) = requested_sources
                .iter()
                .map(|name| match step_from_source_name(name) {
                    Some(step) if step_owner_is_application(&step) => Ok(step),
                    _ => Err(RuntimeLogSource {
                        name: name.clone(),
                        label: name.clone(),
                    }),
                })
                .partition(Result::is_ok);
            return Ok(NodeDeploymentSources {
                steps: steps.into_iter().filter_map(Result::ok).collect(),
                known_steps: Vec::new(),
                workload: NodeGroupSource::NotCreated(
                    RuntimeLogSourceSelection::new(
                        workload.into_iter().filter_map(Result::err).collect(),
                    )
                    .map_err(DeploymentLogError::configuration)?,
                ),
                protected: ProtectedLogValues::default(),
            });
        };
        let (assignment, declaration) = installed
            .assignments
            .iter()
            .find_map(|assignment| {
                assignment
                    .declaration
                    .as_ref()
                    .filter(|declaration| declaration.application_deployment_id == deployment_id)
                    .map(|declaration| (assignment, declaration))
            })
            .ok_or(DeploymentLogError::NotFound)?;
        let services = service_sources(declaration)?;
        let known_steps = step_sources(&services);
        let split = self.preparation.select(
            PreparationOwner::Application,
            deployment_id,
            requested_sources,
            &known_steps,
            services.len(),
        );
        let not_created = |selection| NodeDeploymentSources {
            steps: split.steps.clone(),
            known_steps: known_steps.clone(),
            workload: NodeGroupSource::NotCreated(selection),
            protected: deployment_protected_values(declaration),
        };
        let Some(workload_names) = &split.workload else {
            return Ok(not_created(
                RuntimeLogSourceSelection::new(Vec::new())
                    .map_err(DeploymentLogError::configuration)?,
            ));
        };
        let selection = select_sources(&services, workload_names)?;
        let realizable = classify_application_assignment(
            &installed.node_id,
            &installed.execution_targets,
            assignment,
        )
        .is_ok()
            && declaration.desired_state() != ApplicationDeploymentDesiredState::Teardown;
        let realization = match realizable {
            true => self
                .records
                .realization(deployment_id)
                .map_err(DeploymentLogError::configuration)?,
            false => None,
        };
        let Some(realization) = realization else {
            return Ok(not_created(selection));
        };
        let effective =
            with_launch_identities(declaration, &realization.resolved_launch_identities);
        let local = local_group(
            &effective,
            self.publication_host,
            self.routes.as_ref(),
            selection,
        )?;
        Ok(NodeDeploymentSources {
            steps: split.steps,
            known_steps,
            protected: local.protected.clone(),
            workload: NodeGroupSource::Readable(Box::new(local)),
        })
    }
}

impl DeploymentLogOwner for NodeApplicationLogs {
    fn read_logs<'a>(
        &'a self,
        deployment_id: &'a str,
        query: DeploymentLogReadQuery,
    ) -> DeploymentLogOwnerFuture<'a, OwnerLogSources<RuntimeLogSourceHistory>> {
        Box::pin(async move {
            let resolved = self.resolve(deployment_id, query.source_names())?;
            let mut sources = self
                .preparation
                .read(deployment_id, &resolved.steps, query.history())
                .await?;
            match resolved.workload {
                NodeGroupSource::Readable(local) => {
                    sources.extend(read_group(&self.runtimes, &local, &query).await?);
                }
                NodeGroupSource::NotCreated(selection) => {
                    sources.extend(selection.sources().iter().map(|source| {
                        RuntimeLogSourceHistory {
                            source: source.clone(),
                            result: Err(RuntimeBackendError::workload_not_created()),
                        }
                    }));
                }
            }
            Ok(OwnerLogSources::protected(sources, resolved.protected))
        })
    }

    fn follow_logs<'a>(
        &'a self,
        deployment_id: &'a str,
        query: DeploymentLogFollowQuery,
    ) -> DeploymentLogOwnerFuture<'a, OwnerLogSources<RuntimeLogSourceStream>> {
        Box::pin(async move {
            // Subscribing before resolving the group means no change falls between the two.
            let changes = query
                .source_names()
                .is_empty()
                .then(|| self.lifecycle.subscribe(deployment_id));
            let resolved = self.resolve(deployment_id, query.source_names())?;
            let mut sources = self.preparation.follow(
                deployment_id,
                &resolved.steps,
                query.resume_positions(),
                query.cancellation(),
            );
            // A follow of every source also lists the steps that start while it runs.
            let late = query.source_names().is_empty().then(|| {
                self.preparation.follow_started(
                    PreparationOwner::Application,
                    deployment_id,
                    resolved.known_steps.clone(),
                    &resolved.steps,
                    resolved.workload.source_count(),
                    &query,
                )
            });
            match resolved.workload {
                NodeGroupSource::Readable(local) => {
                    sources.extend(follow_group(&self.runtimes, &local, &query).await?);
                }
                NodeGroupSource::NotCreated(selection) => {
                    sources.extend(selection.sources().iter().map(|source| {
                        RuntimeLogSourceStream {
                            source: source.clone(),
                            result: Err(RuntimeBackendError::workload_not_created()),
                        }
                    }));
                }
            }
            Ok(OwnerLogSources::protected(sources, resolved.protected)
                .with_late(late)
                .with_changes(changes))
        })
    }
}

/// What a node serves for one assigned deployment: its selected preparation steps, its
/// workload sources, and the secret values redacted from both.
struct NodeDeploymentSources {
    steps: Vec<PreparationStep>,

    /// Every step the deployment's services may run.
    known_steps: Vec<PreparationStep>,
    workload: NodeGroupSource,
    protected: ProtectedLogValues,
}

/// How a node reads one assigned deployment's workload logs.
enum NodeGroupSource {
    /// Its group may exist, so the exact local runtime is read.
    Readable(Box<LocalGroup>),

    /// No group can exist on this node, so every selected source reads as not created.
    NotCreated(RuntimeLogSourceSelection),
}

impl NodeGroupSource {
    /// Number of workload sources selected.
    fn source_count(&self) -> usize {
        match self {
            Self::Readable(local) => local.selection.sources().len(),
            Self::NotCreated(selection) => selection.sources().len(),
        }
    }
}

/// The exact local group, selected sources, and protected secret values of one deployment.
struct LocalGroup {
    execution_target_id: String,
    group: WorkloadGroupLaunch,
    selection: RuntimeLogSourceSelection,
    protected: ProtectedLogValues,
}

/// Compiles the exact group of a deployment hosted on this node.
fn local_group(
    deployment: &ApplicationDeploymentDeclaration,
    publication_host: Ipv4Addr,
    inference_route_resolver: &dyn InferenceRouteResolver,
    selection: RuntimeLogSourceSelection,
) -> Result<LocalGroup, DeploymentLogError> {
    let execution_target_id = deployment
        .placement
        .as_ref()
        .ok_or_else(|| {
            DeploymentLogError::configuration(anyhow!("Application exact placement is missing"))
        })?
        .execution_target_id
        .clone();
    let group = workload_group_launch(deployment, publication_host, inference_route_resolver)
        .map_err(map_lifecycle_error)?;
    let protected = deployment_protected_values(deployment);
    Ok(LocalGroup {
        execution_target_id,
        group,
        selection,
        protected,
    })
}

async fn read_group(
    runtimes: &ApplicationRuntimeMap,
    local: &LocalGroup,
    query: &DeploymentLogReadQuery,
) -> Result<Vec<RuntimeLogSourceHistory>, DeploymentLogError> {
    runtimes
        .read_workload_group_logs(
            &local.execution_target_id,
            &local.group,
            &local.selection,
            query.history(),
        )
        .await
        .map_err(DeploymentLogError::configuration)
}

async fn follow_group(
    runtimes: &ApplicationRuntimeMap,
    local: &LocalGroup,
    query: &DeploymentLogFollowQuery,
) -> Result<Vec<RuntimeLogSourceStream>, DeploymentLogError> {
    let follow = query
        .group_query(&local.selection)
        .map_err(DeploymentLogError::configuration)?;
    runtimes
        .follow_workload_group_logs(
            &local.execution_target_id,
            &local.group,
            &local.selection,
            follow,
        )
        .await
        .map_err(DeploymentLogError::configuration)
}

/// Whether a step is one an application service runs.
fn step_owner_is_application(step: &PreparationStep) -> bool {
    matches!(
        step,
        PreparationStep::ServiceBuild { .. } | PreparationStep::ServiceImage { .. }
    )
}

/// Returns the secret values of `deployment` that no log or recorded failure text may reveal: its
/// secret attachments and its secret parameter values. A secret bound in a derived form, such as a
/// hash, never appears among the launch values as typed, yet stays protected.
///
/// Credentials reach an application only as secret parameters or secret attachments, so every
/// other launch value is shown as is.
pub(in crate::application) fn deployment_protected_values(
    deployment: &ApplicationDeploymentDeclaration,
) -> ProtectedLogValues {
    ProtectedLogValues::new(
        deployment
            .secret_attachments
            .iter()
            .map(|attachment| attachment.value.clone())
            .chain(secret_parameter_values(deployment)),
    )
}

/// Returns the retained values of the deployment's secret parameters.
fn secret_parameter_values(
    deployment: &ApplicationDeploymentDeclaration,
) -> impl Iterator<Item = String> {
    deployment.snapshot.iter().flat_map(|snapshot| {
        snapshot
            .graph
            .iter()
            .flat_map(|graph| &graph.parameters)
            .filter(|definition| is_secret(definition))
            .filter_map(|definition| {
                canonical_value_text(&snapshot.parameter_values, &definition.parameter_id)
            })
    })
}

fn map_lifecycle_error(error: ApplicationLifecycleError) -> DeploymentLogError {
    match error {
        ApplicationLifecycleError::NotFound => DeploymentLogError::NotFound,
        other => DeploymentLogError::configuration(other),
    }
}
