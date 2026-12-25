//! Manager owner of application deployment intent behind the application service.
//!
//! It is the only holder of declaration mutation authority: it reserves a never-reused lifecycle
//! generation before exposing each create, pause, resume, or teardown, projects public status
//! from declarations and current records, and removes a declaration only when it still matches
//! the finalized teardown, for example generation 4 in teardown on SiteNode `node-one`.

mod logs;
mod node_view;
pub(super) mod operations;
mod parameters;
mod projection;
mod remote_status;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use dotcore_catalog::Catalog;
use dotcore_domain::valid_id;
use dotcore_proto::dotcore::{
    application::v1::{
        ApplicationDeployment, ApplicationDeploymentDeclaration, ApplicationDeploymentDesiredState,
        ApplicationDeploymentState, ApplicationSelectedInferenceRoute,
        CreateApplicationDeploymentRequest,
    },
    site::v1::{ExecutionTarget as SiteExecutionTarget, Site},
};
use dotcore_site::{
    node::{
        control::{
            ApplicationStatusEvidence, DeploymentStatusEvidence, ManagerNodeControlCoordinator,
            NodeDeploymentReference,
        },
        target_inventory::TargetCapabilitySource,
    },
    view::desired::view_rejection_message,
};
use futures_util::future::BoxFuture;
use tokio::sync::Mutex as AsyncMutex;

use crate::application::ApplicationLoginDefault;
use crate::application::configuration_sources::ApplicationConfigurationSources;
use crate::application::deployment_state::*;
use crate::application::errors::{
    ApplicationLifecycleError, TargetIneligibility, configuration, configuration_with_source,
};
use crate::application::lifecycle::{
    ApplicationDeploymentLogin, ApplicationLifecycleController, ApplicationPlanningInputs,
    ApplicationTargetInputs,
};
use crate::application::realizer::accelerator_memory::node_hosted_projection;
use crate::application::repository::{
    ApplicationDeclarationRepository, ApplicationLifecycleGenerations, ApplicationRepositoryError,
    CurrentApplicationRepository,
};
use crate::application::route_link::InferenceRouteResolver;
#[cfg(test)]
use crate::application::route_link::{InferenceRouteResolutionError, ResolvedInferenceRoute};
pub use logs::ApplicationDeploymentLogController;
pub(crate) use node_view::ApplicationNodeViewSection;
use operations::{
    create_deployment, pause_deployment, remove_deployment, resume_deployment, reveal_secret,
    target_inputs, update_metadata,
};
use projection::project;

/// Composed controller inputs that are not catalog or site-owned state.
pub struct ApplicationControllerConfiguration {
    pub configuration_sources: ApplicationConfigurationSources,
    pub(crate) login_default: ApplicationLoginDefault,
    pub inference_route_resolver: Arc<dyn InferenceRouteResolver>,
    pub target_capabilities: Arc<dyn TargetCapabilitySource>,
    pub secret_generator: Arc<dyn crate::SecretGenerator>,

    /// The manager's node-control coordinator, the source of node-reported status evidence.
    pub(crate) node_status: ManagerNodeControlCoordinator,

    /// The manager's reader of deployment logs on their hosting nodes.
    pub(crate) node_logs: crate::deployment_logs::NodeDeploymentLogs,
}

/// Apps-controller lifecycle authority on the site manager: the owner of application deployment
/// intent. It holds no runtime; the hosting node realizes each deployment and reports its status.
pub struct ApplicationController {
    owner: Arc<ApplicationOwner>,
}

#[expect(
    private_bounds,
    reason = "the public constructor takes the crate-private owner repository ports"
)]
impl ApplicationController {
    /// Validates retained declarations against the site and prunes current records left without
    /// a declaration.
    pub fn new(
        catalog: Arc<Catalog>,
        desired: impl ApplicationDeclarationRepository + 'static,
        current: impl CurrentApplicationRepository + ApplicationLifecycleGenerations + 'static,
        controller_configuration: ApplicationControllerConfiguration,
    ) -> Result<Self, ApplicationLifecycleError> {
        let ApplicationControllerConfiguration {
            configuration_sources,
            login_default,
            inference_route_resolver,
            target_capabilities,
            secret_generator,
            node_status,
            node_logs,
        } = controller_configuration;
        // One store serves both the current records and the lifecycle generations.
        let current = Arc::new(current);
        let owner = Arc::new(ApplicationOwner {
            catalog,
            configuration_sources,
            login_default,
            inference_route_resolver,
            target_capabilities,
            secret_generator,
            desired: Arc::new(desired),
            current: Arc::clone(&current) as Arc<dyn CurrentApplicationRepository>,
            generations: current,
            operation: AsyncMutex::new(()),
            node_status,
            node_logs,
        });
        owner.validate_retained_deployments()?;
        owner.prune_undeclared_current_records()?;
        Ok(Self { owner })
    }

    /// Projects every deployment as the list read does, without waiting for a lifecycle operation
    /// in progress. Advisory reads use it so they never serialize with mutations: a deployment
    /// being created or removed may be missing or still listed until the next read.
    pub(crate) fn public_projection(
        &self,
    ) -> Result<Vec<ApplicationDeployment>, ApplicationLifecycleError> {
        self.owner.projection()
    }
}

impl Clone for ApplicationController {
    fn clone(&self) -> Self {
        Self {
            owner: Arc::clone(&self.owner),
        }
    }
}

#[cfg(test)]
impl ApplicationController {
    pub(crate) fn composition_pointers(&self) -> (*const Catalog, Option<usize>) {
        (
            Arc::as_ptr(&self.owner.catalog),
            self.owner
                .inference_route_resolver
                .composition_route_manager_pointer(),
        )
    }

    pub(crate) fn project_route_for_test(
        &self,
        inference_route_id: &str,
    ) -> Result<ResolvedInferenceRoute, InferenceRouteResolutionError> {
        self.owner
            .inference_route_resolver
            .project_current(inference_route_id)
    }
}

impl ApplicationLifecycleController for ApplicationController {
    fn list_deployments(
        &self,
    ) -> BoxFuture<'_, Result<Vec<ApplicationDeployment>, ApplicationLifecycleError>> {
        let owner = Arc::clone(&self.owner);
        Box::pin(async move {
            let _operation = owner.operation.lock().await;
            owner.projection()
        })
    }

    fn get_deployment(
        &self,
        deployment_id: String,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>> {
        let owner = Arc::clone(&self.owner);
        Box::pin(async move {
            validate_id(&deployment_id)?;
            let _operation = owner.operation.lock().await;
            owner
                .projection()?
                .into_iter()
                .find(|deployment| deployment.application_deployment_id == deployment_id)
                .ok_or(ApplicationLifecycleError::NotFound)
        })
    }

    fn reveal_secret(
        &self,
        deployment_id: String,
        parameter_id: String,
    ) -> BoxFuture<'_, Result<String, ApplicationLifecycleError>> {
        let owner = Arc::clone(&self.owner);
        Box::pin(async move { reveal_secret(&owner, &deployment_id, &parameter_id) })
    }

    fn create_deployment(
        &self,
        request: CreateApplicationDeploymentRequest,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>> {
        let owner = Arc::clone(&self.owner);
        Box::pin(async move {
            let _operation = owner.operation.lock().await;
            create_deployment(&owner, request).await
        })
    }

    fn remove_deployment(
        &self,
        deployment_id: String,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>> {
        let owner = Arc::clone(&self.owner);
        Box::pin(async move {
            let _operation = owner.operation.lock().await;
            remove_deployment(&owner, deployment_id)
        })
    }

    fn update_metadata(
        &self,
        deployment_id: String,
        patch: dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>> {
        let owner = Arc::clone(&self.owner);
        Box::pin(async move {
            let _operation = owner.operation.lock().await;
            update_metadata(&owner, deployment_id, patch)
        })
    }

    fn pause_deployment(
        &self,
        deployment_id: String,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>> {
        let owner = Arc::clone(&self.owner);
        Box::pin(async move {
            let _operation = owner.operation.lock().await;
            pause_deployment(&owner, deployment_id)
        })
    }

    fn resume_deployment(
        &self,
        deployment_id: String,
    ) -> BoxFuture<'_, Result<ApplicationDeployment, ApplicationLifecycleError>> {
        let owner = Arc::clone(&self.owner);
        Box::pin(async move {
            let _operation = owner.operation.lock().await;
            resume_deployment(&owner, deployment_id)
        })
    }
}

impl ApplicationPlanningInputs for ApplicationController {
    fn deployment_login(
        &self,
        application_id: &str,
    ) -> Result<ApplicationDeploymentLogin, ApplicationLifecycleError> {
        validate_id(application_id)?;
        let application = operations::resolve_application(&self.owner, application_id)?;
        let graph = application
            .graph
            .as_ref()
            .ok_or(ApplicationLifecycleError::FailedPrecondition)?;
        Ok(parameters::deployment_login(
            graph,
            self.owner.login_default,
        ))
    }
    fn planning_inputs<'a>(
        &'a self,
        application_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<ApplicationTargetInputs>, ApplicationLifecycleError>> {
        Box::pin(target_inputs(&self.owner, application_id))
    }
}

/// Manager owner of application deployment intent.
///
/// It is the only holder of the declaration repository: it accepts and mutates declarations,
/// reserves each lifecycle generation before exposing intent, projects public status, and removes
/// a declaration only through conditional teardown finalization.
struct ApplicationOwner {
    catalog: Arc<Catalog>,
    configuration_sources: ApplicationConfigurationSources,
    login_default: ApplicationLoginDefault,
    inference_route_resolver: Arc<dyn InferenceRouteResolver>,
    target_capabilities: Arc<dyn TargetCapabilitySource>,
    secret_generator: Arc<dyn crate::SecretGenerator>,
    desired: Arc<dyn ApplicationDeclarationRepository>,
    current: Arc<dyn CurrentApplicationRepository>,

    /// Allocator of never-reused lifecycle generations, over the same store as `current`.
    generations: Arc<dyn ApplicationLifecycleGenerations>,

    /// Serializes owner operations and projections.
    operation: AsyncMutex<()>,

    /// Manager node-control authority over node status freshness.
    node_status: ManagerNodeControlCoordinator,

    /// Manager reader of deployment logs on their hosting nodes.
    node_logs: crate::deployment_logs::NodeDeploymentLogs,
}

impl ApplicationOwner {
    /// Reserves the next never-reused lifecycle generation for one deployment.
    fn reserve_lifecycle_generation(
        &self,
        deployment_id: &str,
    ) -> Result<u64, ApplicationLifecycleError> {
        self.generations
            .reserve_lifecycle_generation(deployment_id)
            .map_err(current_error)
    }

    /// Rejects retained non-teardown declarations whose exact placement names no eligible target of this owner; platform and device drift is left to the reconcile pass.
    fn validate_retained_deployments(&self) -> Result<(), ApplicationLifecycleError> {
        let declaration_snapshot = self.desired.snapshot().map_err(declaration_error)?;
        let current_snapshot = self.current.snapshot().map_err(current_error)?;
        let site = self.application_site()?;
        if declaration_snapshot.site_id != site.site_id || current_snapshot.site_id != site.site_id
        {
            return Err(configuration(
                "Application repository site ID does not match desired site",
            ));
        }
        for deployment in &declaration_snapshot.deployments {
            if desired_state(deployment)? != ApplicationDeploymentDesiredState::Teardown {
                let placement = deployment.placement.as_ref().ok_or_else(|| {
                    configuration("Application deployment has no exact placement")
                })?;
                eligible_target(&site, placement)?;
            }
        }
        Ok(())
    }

    /// Removes current records left without a declaration, as after an interrupted teardown
    /// finalization; deployment identities are never reused, so no later declaration needs them.
    fn prune_undeclared_current_records(&self) -> Result<(), ApplicationLifecycleError> {
        let declared = self
            .desired
            .snapshot()
            .map_err(declaration_error)?
            .deployments
            .into_iter()
            .map(|deployment| deployment.application_deployment_id)
            .collect::<BTreeSet<_>>();
        let undeclared = self
            .current
            .snapshot()
            .map_err(current_error)?
            .deployments
            .into_iter()
            .filter(|record| !declared.contains(&record.application_deployment_id))
            .map(|record| record.application_deployment_id);
        for deployment_id in undeclared {
            self.remove_current_record(&deployment_id)?;
        }
        Ok(())
    }

    fn application_site(&self) -> Result<Site, ApplicationLifecycleError> {
        let snapshot = self
            .desired
            .declaration_snapshot()
            .map_err(declaration_error)?;
        Ok(Site {
            site_id: snapshot.site_id,
            nodes: snapshot.nodes,
            execution_targets: snapshot.execution_targets,
            application_deployments: snapshot.deployments,
            ..Default::default()
        })
    }

    fn inference_route_projection(
        &self,
        declaration: &ApplicationDeploymentDeclaration,
    ) -> Result<Option<ApplicationSelectedInferenceRoute>, ApplicationLifecycleError> {
        declaration
            .inference_route_id
            .as_deref()
            .map(|inference_route_id| {
                self.inference_route_resolver
                    .project_current(inference_route_id)
                    .map(|route| ApplicationSelectedInferenceRoute {
                        inference_route_id: route.inference_route_id,
                        route_name: route.route_name,
                    })
                    .map_err(ApplicationLifecycleError::InferenceRoute)
            })
            .transpose()
    }

    /// Projects every declaration with its current record. A deployment keeps its last
    /// observation, marked stale, while its hosting node has no current status, or while that
    /// status does not list it yet and the record came from an earlier report. Unit accelerator
    /// memory comes only from the hosting node's current status, never from the record.
    fn projection(&self) -> Result<Vec<ApplicationDeployment>, ApplicationLifecycleError> {
        let declarations = self
            .desired
            .declaration_snapshot()
            .map_err(declaration_error)?;
        // Status acceptance writes the current record before it records the status, so reading
        // evidence first guarantees that a status seen as current is reflected in the record.
        let evidence = self.status_evidence(&declarations.deployments);
        let states = self
            .current
            .snapshot()
            .map_err(current_error)?
            .deployments
            .into_iter()
            .map(|record| (record.application_deployment_id.clone(), record))
            .collect::<BTreeMap<_, _>>();
        let deployments = declarations
            .deployments
            .iter()
            .filter_map(|deployment| {
                let record = states.get(&deployment.application_deployment_id);
                // Finalization removes the current record only after the declaration is durably
                // gone, so a teardown declaration without a record has already finished.
                if record.is_none()
                    && deployment.desired_state() == ApplicationDeploymentDesiredState::Teardown
                {
                    return None;
                }
                Some((deployment, record))
            })
            .map(|(deployment, record)| {
                let (record, mut state) = record
                    .and_then(|record| Some((record, record.state.clone()?)))
                    .ok_or_else(|| {
                        configuration(
                            "Application deployment declaration has no current-state record",
                        )
                    })?;
                let node = evidence.get(deployment.application_deployment_id.as_str());
                let node_evidence = node.map(|node| node.evidence);
                state.observation_stale = match node_evidence {
                    None | Some(DeploymentStatusEvidence::Current) => false,
                    // Only the record an accepted mutation wrote stands in for the node's
                    // acknowledgement; a record from an earlier report is not evidence.
                    Some(DeploymentStatusEvidence::AcknowledgementPending) => {
                        record.reconciled_lifecycle_generation.is_some()
                    }
                    Some(
                        DeploymentStatusEvidence::Unavailable
                        | DeploymentStatusEvidence::ViewRejected(_),
                    ) => true,
                };
                state.observation_stale_reason = match node_evidence {
                    Some(DeploymentStatusEvidence::ViewRejected(code)) => {
                        view_rejection_message(code).to_owned()
                    }
                    _ => String::new(),
                };
                let mut projected = project(
                    deployment,
                    state,
                    self.inference_route_projection(deployment)?,
                )?;
                projected.service_accelerator_memory = node_hosted_projection(
                    deployment,
                    projected
                        .state
                        .as_ref()
                        .map(ApplicationDeploymentState::lifecycle_state)
                        .unwrap_or_default(),
                    &declarations.execution_targets,
                    node.map(|node| node.accelerator_memory.clone())
                        .unwrap_or_default(),
                );
                Ok(projected)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(deployments)
    }

    /// Classifies each node-hosted deployment against its hosting node's status. Without
    /// node-control authority every node-hosted deployment is unavailable.
    fn status_evidence<'a>(
        &self,
        declarations: &'a [ApplicationDeploymentDeclaration],
    ) -> BTreeMap<&'a str, ApplicationStatusEvidence> {
        let remote = declarations
            .iter()
            .filter_map(|declaration| {
                let placement = declaration.placement.as_ref()?;
                Some(NodeDeploymentReference {
                    node_id: &placement.site_node_id,
                    deployment_id: &declaration.application_deployment_id,
                    lifecycle_generation: declaration.lifecycle_generation,
                })
            })
            .collect::<Vec<_>>();
        if remote.is_empty() {
            return BTreeMap::new();
        }
        let evidence = self.node_status.application_status_evidence(&remote);
        remote
            .iter()
            .map(|deployment| deployment.deployment_id)
            .zip(evidence)
            .collect()
    }

    fn remove_current_record(&self, deployment_id: &str) -> Result<(), ApplicationLifecycleError> {
        let existing = self
            .current
            .snapshot()
            .map_err(current_error)?
            .deployments
            .into_iter()
            .find(|record| record.application_deployment_id == deployment_id);
        if let Some(existing) = existing {
            match self.current.remove(deployment_id, existing.record_revision) {
                Ok(_)
                | Err(
                    ApplicationRepositoryError::NotFound
                    | ApplicationRepositoryError::RevisionConflict,
                ) => {}
                Err(error) => return Err(current_error(error)),
            }
        }
        Ok(())
    }
}

/// Resolves the exact application target a placement names: a declared application target
/// owned by the placement's SiteNode, which realizes it from its node view.
fn eligible_target<'a>(
    site: &'a Site,
    placement: &dotcore_proto::dotcore::deployment::v1::ExactPlacement,
) -> Result<&'a SiteExecutionTarget, ApplicationLifecycleError> {
    let ineligible = |reason| ApplicationLifecycleError::IneligibleTarget {
        site_node_id: placement.site_node_id.clone(),
        execution_target_id: placement.execution_target_id.clone(),
        reason,
    };
    let target = site
        .execution_targets
        .iter()
        .find(|target| target.execution_target_id == placement.execution_target_id)
        .ok_or_else(|| ineligible(TargetIneligibility::Undeclared))?;
    if target.site_node_id != placement.site_node_id {
        return Err(ineligible(TargetIneligibility::OwnedByAnotherNode));
    }
    if !matches!(
        target.runtime_binding,
        Some(
            dotcore_proto::dotcore::site::v1::execution_target::RuntimeBinding::ApplicationRuntime(
                _
            )
        )
    ) {
        return Err(ineligible(TargetIneligibility::NotApplicationTarget));
    }
    Ok(target)
}

fn validate_id(value: &str) -> Result<(), ApplicationLifecycleError> {
    valid_id(value)
        .then_some(())
        .ok_or(ApplicationLifecycleError::InvalidArgument)
}
