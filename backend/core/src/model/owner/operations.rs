//! Implements the lifecycle operations the model service exposes for model
//! deployments.
//!
//! Loading, unloading, pausing, and resuming a model and updating its
//! metadata each validate the request, apply the accepted mutation through
//! the desired-state boundary, record the accepted intent, and return the
//! projected deployment. Accepted mutations stay authoritative in memory; the
//! hosting node performs the runtime work from its next desired view, and the
//! upstream reconciler is woken for upstream deployments. It also gathers the
//! inputs of the planning reads the model service runs.

use std::{collections::BTreeSet, time::Duration};

use dotcore_domain::diagnostic::diagnostic_chain;
use dotcore_proto::dotcore::model::v1::{
    CreateUpstreamModelDeploymentRequest, CurrentModelDeployment, ModelDeployment,
    ModelDeploymentDeclaration, ModelDeploymentDesiredState, ModelDeploymentState,
    ModelDeploymentStatus, ModelWorkloadProcess, OpenAiCompatibleEndpointConfiguration,
    SharingSiteConnection, SharingSiteObservation, UpstreamModelDesiredConfiguration,
    model_deployment_secret::Secret,
};
use dotcore_site::{
    node::target_inventory::TargetCapabilityInventory,
    repository::{ModelSiteSnapshot, SiteRepositoryError},
    validation::EndpointProblem,
};
use futures_util::future::BoxFuture;
use tracing::{Instrument, Span, debug_span, error, field, info, info_span, warn};

use crate::model::declaration_error::ModelDeclarationError;
use crate::model::deployment_state::{
    current_error, desired_error, loading_state, partial_current_error, pausing_state,
    resuming_state, start_requested_state, unloading_state, validate_id,
};
use crate::model::deployment_state::{desired_state, is_absent};
use crate::model::domain::ModelDeploymentExposureIntent;
use crate::model::lifecycle::{
    AddedShare, ModelLifecycleController, ModelLifecycleError, ModelPlanningInputs, PlanningRead,
    SharedModelAdd, SharedModelCheck, UpstreamUpdateRefusal, record_operation_result,
};
use crate::model::memory_evidence::ProjectedDeployment;
use crate::model::owner::{
    ModelOwner,
    secrets::{is_friend_model, reveal, secret_name},
};
use crate::model::planner::PlanningInputs;
use crate::model::shared_model::{AddedShareKey, shared_name};
use crate::model::upstream_verification::{
    ProbeClassification, VerificationTarget, sharing_site_message,
};
use crate::upstream_endpoint::{InvalidEndpoint, TunnelReachError, UpstreamEndpoint};
use dotcore_domain::deployment::ModelDeploymentId;

use crate::access::{SHARE_INTENT_ADD, SHARE_INTENT_HEADER};

impl ModelLifecycleController for crate::model::owner::InferenceController {
    fn list_deployments(&self) -> BoxFuture<'_, Result<Vec<ModelDeployment>, ModelLifecycleError>> {
        let inner = self.inner.clone();
        let span = debug_span!(
            "model_list_deployments",
            operation = "model_list_deployments",
            deployment_count = field::Empty,
            outcome = field::Empty,
            error_kind = field::Empty,
        );
        let operation_span = span.clone();
        Box::pin(
            async move {
                let result = execute_list_deployments(&inner).await;
                if let Ok(deployments) = &result {
                    operation_span.record("deployment_count", deployments.len());
                }
                record_operation_result(&operation_span, &result);
                result
            }
            .instrument(span),
        )
    }

    fn load_model(
        &self,
        model_id: dotcore_catalog::CatalogModelId,
        profile_id: String,
        placement: dotcore_proto::dotcore::deployment::v1::ExactPlacement,
        configuration: dotcore_proto::dotcore::model::v1::LocalModelDeploymentConfiguration,
        exposure: ModelDeploymentExposureIntent,
        name: Option<String>,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>> {
        let inner = self.inner.clone();
        let model_id = model_id.0;
        let span = info_span!(
            "model_load",
            operation = "model_load",
            model_id = %model_id,
            deployment_id = field::Empty,
            outcome = field::Empty,
            error_kind = field::Empty,
        );
        let operation_span = span.clone();
        Box::pin(
            async move {
                let result = execute_load(
                    &inner,
                    &model_id,
                    &profile_id,
                    &placement,
                    &configuration,
                    &exposure,
                    name.as_deref(),
                )
                .await;
                if let Ok(deployment) = &result {
                    operation_span.record("deployment_id", deployment.model_deployment_id.as_str());
                }
                record_operation_result(&operation_span, &result);
                result
            }
            .instrument(span),
        )
    }

    fn load_upstream_model(
        &self,
        request: CreateUpstreamModelDeploymentRequest,
        exposure: ModelDeploymentExposureIntent,
        name: Option<String>,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>> {
        let inner = self.inner.clone();
        let template_id = request.upstream_model_template_id.clone();
        let (exposure_kind, route_name) = exposure_fields(&exposure);
        let span = info_span!(
            "model_load_upstream",
            operation = "model_load_upstream",
            template_id = %template_id,
            exposure = exposure_kind,
            route_name,
            deployment_id = field::Empty,
            outcome = field::Empty,
            error_kind = field::Empty,
            request_url = field::Empty,
            http_status = field::Empty,
        );
        let operation_span = span.clone();
        Box::pin(
            async move {
                let result =
                    execute_load_upstream(&inner, &request, &exposure, name.as_deref()).await;
                if let Ok(deployment) = &result {
                    operation_span.record("deployment_id", deployment.model_deployment_id.as_str());
                }
                record_upstream_operation_result(&operation_span, &result);
                result
            }
            .instrument(span),
        )
    }

    fn add_shared_model(
        &self,
        request: CreateUpstreamModelDeploymentRequest,
        exposure: Option<ModelDeploymentExposureIntent>,
        name: Option<String>,
    ) -> BoxFuture<'_, Result<SharedModelAdd, ModelLifecycleError>> {
        let inner = self.inner.clone();
        let span = info_span!(
            "model_add_shared",
            operation = "model_add_shared",
            template_id = %request.upstream_model_template_id,
            deployment_id = field::Empty,
            outcome = field::Empty,
            error_kind = field::Empty,
            request_url = field::Empty,
            http_status = field::Empty,
        );
        let operation_span = span.clone();
        Box::pin(
            async move {
                let result = execute_add_shared(&inner, &request, exposure, name.as_deref()).await;
                if let Ok(
                    SharedModelAdd::Added(deployment)
                    | SharedModelAdd::AlreadyAdded(AddedShare { deployment, .. }),
                ) = &result
                {
                    operation_span.record("deployment_id", deployment.model_deployment_id.as_str());
                }
                record_upstream_operation_result(&operation_span, &result);
                result
            }
            .instrument(span),
        )
    }

    fn check_shared_model(
        &self,
        request: CreateUpstreamModelDeploymentRequest,
    ) -> BoxFuture<'_, Result<SharedModelCheck, ModelLifecycleError>> {
        let inner = self.inner.clone();
        let span = info_span!(
            "model_check_shared",
            operation = "model_check_shared",
            template_id = %request.upstream_model_template_id,
            outcome = field::Empty,
            error_kind = field::Empty,
            request_url = field::Empty,
            http_status = field::Empty,
        );
        let operation_span = span.clone();
        Box::pin(
            async move {
                let result = execute_check_shared(&inner, &request).await;
                record_upstream_operation_result(&operation_span, &result);
                result
            }
            .instrument(span),
        )
    }

    fn update_metadata(
        &self,
        deployment_id: ModelDeploymentId,
        patch: dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>> {
        let inner = self.inner.clone();
        let deployment_id = deployment_id.0;
        let span = info_span!(
            "model_update_metadata",
            operation = "model_update_metadata",
            deployment_id = %deployment_id,
            outcome = field::Empty,
            error_kind = field::Empty,
        );
        let operation_span = span.clone();
        Box::pin(async move {
            let result = execute_update_metadata(&inner, &deployment_id, &patch).await;
            if result.is_ok() {
                info!(event_kind = "model_mutation_accepted", operation = "update_metadata", deployment_id = %deployment_id, "model deployment metadata mutation accepted");
            }
            record_operation_result(&operation_span, &result);
            result
        }
        .instrument(span))
    }

    fn reveal_secret(
        &self,
        deployment_id: ModelDeploymentId,
        secret: Secret,
    ) -> BoxFuture<'_, Result<String, ModelLifecycleError>> {
        let inner = self.inner.clone();
        let deployment_id = deployment_id.0;
        let span = info_span!(
            "model_reveal_secret",
            operation = "model_reveal_secret",
            deployment_id = %deployment_id,
            outcome = field::Empty,
            error_kind = field::Empty,
        );
        let operation_span = span.clone();
        Box::pin(
            async move {
                let result = execute_reveal_secret(&inner, &deployment_id, &secret);
                if result.is_ok() {
                    info!(event_kind = "model_secret_revealed", deployment_id = %deployment_id, secret = secret_name(&secret), "model deployment secret revealed");
                }
                record_operation_result(&operation_span, &result);
                result
            }
            .instrument(span),
        )
    }

    fn update_upstream_model(
        &self,
        deployment_id: ModelDeploymentId,
        replacement: UpstreamModelDesiredConfiguration,
        remove_api_key: bool,
        confirmed_open_routes: std::collections::HashMap<String, u64>,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>> {
        let inner = self.inner.clone();
        let deployment_id = deployment_id.0;
        let span = info_span!(
            "model_update_upstream",
            operation = "model_update_upstream",
            deployment_id = %deployment_id,
            outcome = field::Empty,
            error_kind = field::Empty,
            request_url = field::Empty,
            http_status = field::Empty,
        );
        let operation_span = span.clone();
        Box::pin(async move {
            let result = execute_update_upstream(&inner, &deployment_id, replacement, remove_api_key, confirmed_open_routes).await;
            if result.is_ok() {
                info!(parent: &operation_span, event_kind = "model_mutation_accepted", operation = "update_upstream", deployment_id = %deployment_id, "model deployment mutation accepted");
            }
            record_upstream_operation_result(&operation_span, &result);
            result
        }
        .instrument(span))
    }

    fn unload_model(
        &self,
        deployment_id: ModelDeploymentId,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>> {
        let inner = self.inner.clone();
        let deployment_id = deployment_id.0;
        let span = info_span!(
            "model_unload",
            operation = "model_unload",
            deployment_id = %deployment_id,
            outcome = field::Empty,
            error_kind = field::Empty,
        );
        let operation_span = span.clone();
        Box::pin(async move {
            let result = execute_unload(&inner, &deployment_id).await;
            if result.is_ok() {
                info!(parent: &operation_span, event_kind = "model_mutation_accepted", operation = "unload", deployment_id = %deployment_id, desired_state = "teardown", "model deployment mutation accepted");
            }
            record_operation_result(&operation_span, &result);
            result
        }
        .instrument(span))
    }

    fn pause_model(
        &self,
        deployment_id: ModelDeploymentId,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>> {
        let inner = self.inner.clone();
        let deployment_id = deployment_id.0;
        let span = info_span!(
            "model_pause",
            operation = "model_pause",
            deployment_id = %deployment_id,
            outcome = field::Empty,
            error_kind = field::Empty,
        );
        let operation_span = span.clone();
        Box::pin(async move {
            let result = execute_pause(&inner, &deployment_id).await;
            if result.is_ok() {
                info!(parent: &operation_span, event_kind = "model_mutation_accepted", operation = "pause", deployment_id = %deployment_id, desired_state = "paused", "model deployment mutation accepted");
            }
            record_operation_result(&operation_span, &result);
            result
        }
        .instrument(span))
    }

    fn resume_model(
        &self,
        deployment_id: ModelDeploymentId,
    ) -> BoxFuture<'_, Result<ModelDeployment, ModelLifecycleError>> {
        let inner = self.inner.clone();
        let deployment_id = deployment_id.0;
        let span = info_span!(
            "model_resume",
            operation = "model_resume",
            deployment_id = %deployment_id,
            outcome = field::Empty,
            error_kind = field::Empty,
        );
        let operation_span = span.clone();
        Box::pin(async move {
            let result = execute_resume(&inner, &deployment_id).await;
            if result.is_ok() {
                info!(parent: &operation_span, event_kind = "model_mutation_accepted", operation = "resume", deployment_id = %deployment_id, desired_state = "present", "model deployment mutation accepted");
            }
            record_operation_result(&operation_span, &result);
            result
        }
        .instrument(span))
    }
}

impl ModelPlanningInputs for crate::model::owner::InferenceController {
    fn planning_inputs(
        &self,
        read: PlanningRead,
    ) -> BoxFuture<'_, Result<PlanningInputs, ModelLifecycleError>> {
        Box::pin(gather_planning_inputs(&self.inner, read))
    }
}

async fn execute_list_deployments(
    inner: &ModelOwner,
) -> Result<Vec<dotcore_proto::dotcore::model::v1::ModelDeployment>, ModelLifecycleError> {
    let _operation = inner.operation.lock().await;
    inner.public_projection()
}

/// Gathers the planning inputs of one read. A preview and an estimate on a target need fresh
/// target observations and count every lane's memory; a preview also waits for the operation
/// lock, so it sees what creations before it accepted. Compatibility and recommendations read
/// without the lock or a retained inventory write, so polling never serializes with create and
/// delete, and go on without observations.
async fn gather_planning_inputs(
    inner: &ModelOwner,
    read: PlanningRead,
) -> Result<PlanningInputs, ModelLifecycleError> {
    match read {
        PlanningRead::Preview => {
            let inventory = inner
                .target_capabilities
                .observe()
                .await
                .map_err(ModelLifecycleError::configuration_source)?;
            let _operation = inner.operation.lock().await;
            site_planning_inputs(inner, inventory)
        }
        PlanningRead::EstimateOnTarget => {
            let inventory = inner
                .target_capabilities
                .observe()
                .await
                .map_err(ModelLifecycleError::configuration_source)?;
            site_planning_inputs(inner, inventory)
        }
        PlanningRead::Compatibility => {
            let inventory = inner
                .target_capabilities
                .observe()
                .await
                .inspect_err(|error| {
                    warn!(
                        error = %diagnostic_chain(error),
                        "target observations are unavailable; profile compatibility reads every target as unknown"
                    );
                })
                .ok();
            lane_planning_inputs(inner, inventory)
        }
        PlanningRead::Recommendations => {
            let inventory = inner
                .target_capabilities
                .observe()
                .await
                .inspect_err(|error| {
                    warn!(
                        error = %diagnostic_chain(error),
                        "target observations are unavailable; model recommendations list nothing"
                    );
                })
                .ok();
            lane_planning_inputs(inner, inventory)
        }
    }
}

/// Planning inputs counting what every lane's workloads hold of each node's memory, as
/// [`estimate_workloads`] reads them.
fn site_planning_inputs(
    inner: &ModelOwner,
    inventory: TargetCapabilityInventory,
) -> Result<PlanningInputs, ModelLifecycleError> {
    let deployments = inner.projected_deployments()?;
    let workloads = estimate_workloads(inner.site_workloads.as_ref(), &inventory, || {
        Ok(deployments.clone())
    })?;
    Ok(PlanningInputs {
        site: planning_site(inner)?,
        inventory: Some(inventory),
        deployments,
        workloads,
    })
}

/// Planning inputs counting only this lane's deployments in each node's memory.
fn lane_planning_inputs(
    inner: &ModelOwner,
    inventory: Option<TargetCapabilityInventory>,
) -> Result<PlanningInputs, ModelLifecycleError> {
    // Deployments still starting claim their estimate, so memory they are about to take never
    // reads as free.
    let deployments = inner.projected_deployments()?;
    // TODO: these advisory reads count only this lane's memory, while preview, estimate and
    // creation count every lane's; whether they should count every lane is an open product
    // question.
    let workloads = crate::model::compatibility::node_workloads(&deployments, inventory.as_ref());
    Ok(PlanningInputs {
        site: planning_site(inner)?,
        inventory,
        deployments,
        workloads,
    })
}

/// The site's model declarations and execution targets a planning read sees.
fn planning_site(inner: &ModelOwner) -> Result<ModelSiteSnapshot, ModelLifecycleError> {
    inner
        .desired
        .declaration_snapshot()
        .map_err(|error| ModelLifecycleError::from_declaration(ModelDeclarationError::Site(error)))
}

/// What each node's deployments hold of its memory for an estimate or a creation: every lane's,
/// from the site's workload source, else, when it can't answer, this controller's own
/// `deployments`, with the memory of other lanes left as other use. Either way the verdicts are
/// the same; the source only names more of the measured use.
fn estimate_workloads(
    site_workloads: &dyn crate::capacity::workloads::SiteWorkloadSource,
    inventory: &TargetCapabilityInventory,
    deployments: impl FnOnce() -> Result<Vec<ProjectedDeployment>, ModelLifecycleError>,
) -> Result<crate::capacity::NodeWorkloads, ModelLifecycleError> {
    match site_workloads.node_workloads(Some(inventory)) {
        Ok(workloads) => return Ok(workloads),
        Err(error) => warn!(
            error = %diagnostic_chain(&error),
            "site workloads are unavailable; the estimate counts other lanes' memory as other use"
        ),
    }
    Ok(crate::model::compatibility::node_workloads(
        &deployments()?,
        Some(inventory),
    ))
}

async fn execute_load(
    inner: &ModelOwner,
    model_id: &str,
    profile_id: &str,
    placement: &dotcore_proto::dotcore::deployment::v1::ExactPlacement,
    configuration: &dotcore_proto::dotcore::model::v1::LocalModelDeploymentConfiguration,
    exposure: &ModelDeploymentExposureIntent,
    name: Option<&str>,
) -> Result<dotcore_proto::dotcore::model::v1::ModelDeployment, ModelLifecycleError> {
    validate_id(model_id)?;
    let inventory = inner
        .target_capabilities
        .observe_for_admission(&placement.execution_target_id)
        .await
        .map_err(ModelLifecycleError::configuration_source)?;
    let _operation = inner.operation.lock().await;
    // A claim resolved here takes only what deployments created before this one leave, even
    // those still starting.
    let inputs = site_planning_inputs(inner, inventory)?;
    let created = inner
        .desired
        .reserve_deployment_id(&[model_id])
        .and_then(|deployment_id| {
            // A reserved ID stays used even when the resolution then fails.
            let snapshot = inner.planner.resolve_creation(
                &inputs,
                model_id,
                profile_id,
                placement,
                configuration,
                inner.secrets.as_ref(),
            )?;
            inner
                .desired
                .accept_local(deployment_id, placement, snapshot, exposure, name)
        });
    let desired = match created {
        Ok(desired) => desired,
        Err(error) => {
            inner.notify_reconciliation();
            return Err(ModelLifecycleError::from_declaration(error));
        }
    };
    let state = record_load_intent(inner, &desired)?;
    inner.project_deployment(&desired, state)
}

async fn execute_load_upstream(
    inner: &ModelOwner,
    request: &CreateUpstreamModelDeploymentRequest,
    exposure: &ModelDeploymentExposureIntent,
    name: Option<&str>,
) -> Result<ModelDeployment, ModelLifecycleError> {
    let configuration = validated_configuration(request)?;
    preflight_upstream_candidate(inner, configuration, Intent::Add).await?;
    let _operation = inner.operation.lock().await;
    save_upstream(inner, request, configuration, exposure, name)
}

async fn execute_add_shared(
    inner: &ModelOwner,
    request: &CreateUpstreamModelDeploymentRequest,
    exposure: Option<ModelDeploymentExposureIntent>,
    name: Option<&str>,
) -> Result<SharedModelAdd, ModelLifecycleError> {
    let configuration = validated_configuration(request)?;
    // An added share answers before the sharing site is asked, so it also answers while that
    // site is away.
    if let Some(added) = already_added(inner, configuration)? {
        return Ok(added);
    }
    preflight_upstream_candidate(inner, configuration, Intent::Add).await?;
    let _operation = inner.operation.lock().await;
    // Another add of the same share may have finished while this one waited for the sharing site.
    if let Some(added) = already_added(inner, configuration)? {
        return Ok(added);
    }
    let exposure = match exposure {
        Some(exposure) => exposure,
        None => ModelDeploymentExposureIntent::Direct {
            route_name: free_shared_route_name(inner, configuration)?,
            allow_anonymous: false,
            confirm_anonymous_upstream: false,
        },
    };
    save_upstream(inner, request, configuration, &exposure, name).map(SharedModelAdd::Added)
}

async fn execute_check_shared(
    inner: &ModelOwner,
    request: &CreateUpstreamModelDeploymentRequest,
) -> Result<SharedModelCheck, ModelLifecycleError> {
    let configuration = validated_configuration(request)?;
    if let Some(added) = find_added_share(inner, configuration)? {
        return Ok(SharedModelCheck::AlreadyAdded(Box::new(added)));
    }
    preflight_upstream_candidate(inner, configuration, Intent::Check).await?;
    Ok(SharedModelCheck::Addable {
        proposed_route_name: free_shared_route_name(inner, configuration)?,
    })
}

/// The upstream configuration of a creation request, whose template ID is checked first.
fn validated_configuration(
    request: &CreateUpstreamModelDeploymentRequest,
) -> Result<&UpstreamModelDesiredConfiguration, ModelLifecycleError> {
    validate_id(&request.upstream_model_template_id)?;
    request
        .desired_configuration
        .as_ref()
        .ok_or(ModelLifecycleError::InvalidArgument)
}

/// Saves an upstream deployment and records its load intent. The caller holds the operation lock.
fn save_upstream(
    inner: &ModelOwner,
    request: &CreateUpstreamModelDeploymentRequest,
    configuration: &UpstreamModelDesiredConfiguration,
    exposure: &ModelDeploymentExposureIntent,
    name: Option<&str>,
) -> Result<ModelDeployment, ModelLifecycleError> {
    // An unknown template fails before an ID is reserved.
    let created = inner
        .planner
        .upstream_snapshot(&request.upstream_model_template_id)
        .and_then(|snapshot| {
            // The upstream model name reads best; the template names deployments of unnamed
            // models.
            let deployment_id = inner.desired.reserve_deployment_id(&[
                &configuration.upstream_model_id,
                &request.upstream_model_template_id,
            ])?;
            inner.desired.accept_upstream(
                deployment_id,
                snapshot,
                Some(configuration),
                exposure,
                name,
            )
        });
    let desired = match created {
        Ok(desired) => desired,
        Err(error) => {
            inner.notify_reconciliation();
            return Err(ModelLifecycleError::from_declaration(error));
        }
    };
    let state = record_load_intent(inner, &desired)?;
    inner.project_deployment(&desired, state)
}

/// The answer to an add of a share the site already added, if it did.
fn already_added(
    inner: &ModelOwner,
    configuration: &UpstreamModelDesiredConfiguration,
) -> Result<Option<SharedModelAdd>, ModelLifecycleError> {
    Ok(find_added_share(inner, configuration)?.map(SharedModelAdd::AlreadyAdded))
}

/// The friend's model this site already added from the share `candidate` comes from, with the
/// route serving it when one does. A model being torn down is no longer added.
fn find_added_share(
    inner: &ModelOwner,
    candidate: &UpstreamModelDesiredConfiguration,
) -> Result<Option<AddedShare>, ModelLifecycleError> {
    let Some(share) = AddedShareKey::of(candidate) else {
        return Ok(None);
    };
    let declarations = inner.desired.model_deployments().map_err(desired_error)?;
    let mut matched = None;
    for declaration in &declarations {
        if declaration.desired_state() != ModelDeploymentDesiredState::Teardown
            && declaration
                .upstream_desired_configuration
                .as_ref()
                .and_then(|c| c.endpoint.as_ref())
                .is_some_and(|e| e.shared)
        {
            let input = inner
                .desired
                .upstream_input(declaration)
                .map_err(desired_error)?;
            if AddedShareKey::of(&input).is_some_and(|stored| stored.is_same_share(&share)) {
                matched = Some(declaration);
                break;
            }
        }
    }
    let Some(declaration) = matched else {
        return Ok(None);
    };
    // A model removed since the declarations were read is not added.
    let Some(deployment) = inner
        .public_projection()?
        .into_iter()
        .find(|deployment| deployment.model_deployment_id == declaration.model_deployment_id)
    else {
        return Ok(None);
    };
    let route_name = inner
        .desired
        .inference_routes()
        .map_err(ModelLifecycleError::from_declaration)?
        .into_iter()
        .find(|route| {
            route.fallback_groups.iter().any(|group| {
                group
                    .model_deployment_ids
                    .contains(&deployment.model_deployment_id)
            })
        })
        .map(|route| route.name);
    Ok(Some(AddedShare {
        deployment,
        route_name,
    }))
}

/// A route name free on this site for the friend's model `configuration` declares: its shared
/// name, suffixed when taken.
fn free_shared_route_name(
    inner: &ModelOwner,
    configuration: &UpstreamModelDesiredConfiguration,
) -> Result<String, ModelLifecycleError> {
    Ok(free_route_name(
        shared_name(configuration),
        &declared_route_names(inner)?,
    ))
}

/// The names of the inference routes declared on this site.
fn declared_route_names(inner: &ModelOwner) -> Result<BTreeSet<String>, ModelLifecycleError> {
    inner
        .desired
        .inference_routes()
        .map(|routes| routes.into_iter().map(|route| route.name).collect())
        .map_err(ModelLifecycleError::from_declaration)
}

async fn execute_update_metadata(
    inner: &ModelOwner,
    deployment_id: &str,
    patch: &dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
) -> Result<ModelDeployment, ModelLifecycleError> {
    validate_id(deployment_id)?;
    let _operation = inner.operation.lock().await;
    let desired = inner
        .desired
        .update_metadata(deployment_id, patch)
        .map_err(ModelLifecycleError::from_declaration)?;
    let state = inner
        .state
        .snapshot()
        .map_err(current_error)?
        .model_deployments
        .into_iter()
        .find(|record| record.model_deployment_id == deployment_id)
        .and_then(|record| record.state)
        .ok_or_else(|| {
            ModelLifecycleError::configuration("desired deployment has no current-state record")
        })?;
    inner.project_deployment(&desired, state)
}

fn execute_reveal_secret(
    inner: &ModelOwner,
    deployment_id: &str,
    secret: &Secret,
) -> Result<String, ModelLifecycleError> {
    validate_id(deployment_id)?;
    let declaration = find_desired(inner, deployment_id)?;
    let private = inner
        .desired
        .private_values(&declaration)
        .map_err(desired_error)?;
    reveal(&declaration, &private, secret)
}

async fn execute_update_upstream(
    inner: &ModelOwner,
    deployment_id: &str,
    replacement: UpstreamModelDesiredConfiguration,
    remove_api_key: bool,
    confirmed_open_routes: std::collections::HashMap<String, u64>,
) -> Result<ModelDeployment, ModelLifecycleError> {
    validate_id(deployment_id)?;
    let _operation = inner.operation.lock().await;
    let existing = find_desired(inner, deployment_id)?;
    if !crate::model::lifecycle::is_upstream_deployment(&existing) {
        return Err(ModelLifecycleError::FailedPrecondition);
    }
    let saved = inner
        .desired
        .upstream_input(&existing)
        .map_err(desired_error)?;
    let updated = updated_upstream_configuration(saved, replacement, remove_api_key)?;
    preflight_upstream_candidate(inner, &updated, Intent::Check).await?;
    let desired =
        match inner
            .desired
            .update_upstream_model(deployment_id, &updated, &confirmed_open_routes)
        {
            Ok(desired) => desired,
            Err(error) if replacement_persistence_failed(&error) => {
                let desired = find_desired(inner, deployment_id)?;
                inner
                    .serving_targets_publisher
                    .withdraw_deployment(&ModelDeploymentId(deployment_id.to_owned()));
                record_load_intent(inner, &desired)?;
                return Err(ModelLifecycleError::desired_persistence(error));
            }
            Err(error) => {
                inner.notify_reconciliation();
                return Err(ModelLifecycleError::from_declaration(error));
            }
        };
    inner
        .serving_targets_publisher
        .withdraw_deployment(&ModelDeploymentId(deployment_id.to_owned()));
    inner.upstream.cancel_health(deployment_id).await;
    let state = record_load_intent(inner, &desired)?;
    inner.project_deployment(&desired, state)
}

/// The configuration that replaces `saved`: `replacement`, with each part it leaves out kept, and
/// the saved API key too unless `remove_api_key` is set or a new key is given. It is refused when
/// that would send the saved key to another scheme, host or port.
fn updated_upstream_configuration(
    saved: UpstreamModelDesiredConfiguration,
    replacement: UpstreamModelDesiredConfiguration,
    remove_api_key: bool,
) -> Result<UpstreamModelDesiredConfiguration, ModelLifecycleError> {
    if is_friend_model(&saved) {
        return Err(UpstreamUpdateRefusal::FriendsModel.into());
    }
    if is_friend_model(&replacement) {
        return Err(UpstreamUpdateRefusal::TailcatAddress.into());
    }

    let saved_origin = endpoint_origin(saved.endpoint.as_ref())?;
    let endpoint = replacement.endpoint.or(saved.endpoint);
    let origin = endpoint_origin(endpoint.as_ref())?;

    let api_key = if !replacement.api_key.trim().is_empty() {
        replacement.api_key
    } else if remove_api_key {
        String::new()
    } else if saved.api_key.is_empty() || origin == saved_origin {
        saved.api_key
    } else {
        return Err(UpstreamUpdateRefusal::KeySavedForAnotherAddress.into());
    };

    Ok(UpstreamModelDesiredConfiguration {
        upstream_model_id: if replacement.upstream_model_id.is_empty() {
            saved.upstream_model_id
        } else {
            replacement.upstream_model_id
        },
        api_key,
        input_capabilities: replacement.input_capabilities.or(saved.input_capabilities),
        endpoint,
        boundary: replacement.boundary.or(saved.boundary),
    })
}

/// The scheme, host and port of an upstream base URL, which a credential saved for it is bound to.
fn endpoint_origin(
    endpoint: Option<&OpenAiCompatibleEndpointConfiguration>,
) -> Result<url::Origin, ModelLifecycleError> {
    let endpoint = endpoint.ok_or_else(|| {
        invalid_preflight_error("", "The upstream endpoint configuration has no endpoint.")
    })?;
    match UpstreamEndpoint::from_configuration(endpoint) {
        Ok(UpstreamEndpoint::BaseUrl(url)) => Ok(url.origin()),
        _ => Err(invalid_endpoint_preflight_error(endpoint)),
    }
}

/// Why an upstream endpoint is checked: to add its model, which a sharing site learns from the
/// request, or only to see whether it could be added.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Add,
    Check,
}

/// `name`, or the first of `name-2`, `name-3`, ... not in `taken`, kept within the route name
/// length. `name` is a route name, so it is ASCII.
fn free_route_name(name: &str, taken: &BTreeSet<String>) -> String {
    if !taken.contains(name) {
        return name.to_owned();
    }
    (2_u32..)
        .map(|number| {
            let suffix = format!("-{number}");
            let base_len = name.len().min(63 - suffix.len());
            format!("{}{suffix}", &name[..base_len])
        })
        .find(|candidate| !taken.contains(candidate))
        .expect("an unbounded sequence has a free name")
}

/// Checks that an upstream configuration's endpoint answers model discovery with its credential.
/// For a friend's model it first waits for the tunnel to the sharing site, and an add tells the
/// sharing site through its request.
async fn preflight_upstream_candidate(
    inner: &ModelOwner,
    configuration: &UpstreamModelDesiredConfiguration,
    intent: Intent,
) -> Result<(), ModelLifecycleError> {
    let endpoint = configuration.endpoint.as_ref().ok_or_else(|| {
        invalid_preflight_error("", "The upstream endpoint configuration has no endpoint.")
    })?;
    let target = VerificationTarget::of_configuration(configuration)
        .map_err(|_| invalid_endpoint_preflight_error(endpoint))?;
    let share = target.endpoint().is_share();
    // A tailcat address is a credential, so errors name the sharing site instead.
    let request_label = match target.endpoint() {
        UpstreamEndpoint::Tailcat(_) => SHARE_REQUEST_LABEL.to_owned(),
        UpstreamEndpoint::BaseUrl(base) => target
            .request(base)
            .map_err(|cause| {
                invalid_preflight_error_with_source(
                    &endpoint.base_url,
                    "The upstream endpoint URL cannot accept the /models path.",
                    anyhow::anyhow!(cause),
                )
            })?
            .url
            .to_string(),
    };
    let boundary = configuration.boundary.as_ref().ok_or_else(|| {
        invalid_preflight_error(
            &request_label,
            "The upstream endpoint configuration has no trust boundary.",
        )
    })?;
    if boundary.trust_domain.trim().is_empty() {
        return Err(invalid_preflight_error(
            &request_label,
            "The upstream endpoint trust domain is blank.",
        ));
    }
    let connect_within = if share {
        inner.timing.upstream_connect_wait
    } else {
        Duration::ZERO
    };
    let base = inner
        .upstream
        .reach(target.endpoint(), connect_within)
        .await
        .map_err(|unreachable| unreachable_preflight_error(unreachable, &request_label))?;
    let mut request = target.request(&base).map_err(|_| {
        invalid_preflight_error(
            &request_label,
            "The upstream endpoint URL cannot accept the /models path.",
        )
    })?;
    if share && intent == Intent::Add {
        request
            .headers
            .push((SHARE_INTENT_HEADER, SHARE_INTENT_ADD.to_owned()));
    }
    let result = inner.upstream.verify(request).await;
    let (classification, sharing_site) = target.classify(result.clone());
    match result {
        Ok(_) if classification == ProbeClassification::Success => Ok(()),
        Ok(observation) if (200..300).contains(&observation.status) => {
            Err(ModelLifecycleError::upstream_preflight(
                "The sharing site does not list the shared model",
                "shared model missing from the model list",
                request_label,
                Some(u32::from(observation.status)),
                None,
            ))
        }
        Ok(observation) => Err(ModelLifecycleError::upstream_preflight(
            rejection_summary(sharing_site.as_ref()),
            "HTTP response received",
            request_label,
            Some(u32::from(observation.status)),
            None,
        )),
        Err(error) => {
            let (summary, primary_cause) = preflight_failure_message(&error);
            let source =
                anyhow::Error::new(error).context("Upstream endpoint preflight GET /models failed");
            Err(ModelLifecycleError::upstream_preflight(
                summary,
                primary_cause,
                request_label,
                None,
                Some(source),
            ))
        }
    }
}

/// What errors call a friend's model's model discovery request, in place of its address.
const SHARE_REQUEST_LABEL: &str = "the sharing site's model list";

/// The preflight error of an endpoint configuration that names no single valid endpoint.
fn invalid_endpoint_preflight_error(
    endpoint: &OpenAiCompatibleEndpointConfiguration,
) -> ModelLifecycleError {
    let cause = match UpstreamEndpoint::from_configuration(endpoint) {
        Err(InvalidEndpoint(EndpointProblem::BothAddresses)) => {
            "The upstream endpoint names both a tailcat address and a base URL."
        }
        Err(InvalidEndpoint(EndpointProblem::TailcatAddress)) => {
            "The upstream endpoint tailcat address is invalid."
        }
        Err(InvalidEndpoint(EndpointProblem::InsecureHttp)) => {
            "The upstream endpoint URL or transport security configuration is invalid."
        }
        _ => "The upstream endpoint URL is invalid.",
    };
    let source = url::Url::parse(&endpoint.base_url)
        .err()
        .map(|error| anyhow::Error::new(error).context("Upstream endpoint URL parsing failed"));
    invalid_preflight_error_with_optional_source(&endpoint.base_url, cause, source)
}

/// The preflight error of an endpoint the transport can't reach.
fn unreachable_preflight_error(
    unreachable: TunnelReachError,
    request_label: &str,
) -> ModelLifecycleError {
    let (summary, primary_cause) = match unreachable {
        TunnelReachError::Connecting => (
            "The tunnel to the sharing site did not connect in time",
            "tunnel still connecting",
        ),
        TunnelReachError::Offline => ("The sharing site is offline", "sharing site offline"),
        TunnelReachError::InvalidAddress => (
            "The share's tailcat address is invalid",
            "invalid tailcat address",
        ),
    };
    ModelLifecycleError::upstream_preflight(
        summary,
        primary_cause,
        request_label,
        None,
        Some(anyhow::Error::new(unreachable)),
    )
}

/// The summary of an endpoint's refusal: why a sharing site refused, else a generic rejection.
fn rejection_summary(sharing_site: Option<&SharingSiteObservation>) -> &'static str {
    sharing_site
        .filter(|observation| {
            matches!(
                observation.connection(),
                SharingSiteConnection::Revoked | SharingSiteConnection::VersionMismatch
            )
        })
        .and_then(sharing_site_message)
        .unwrap_or("The endpoint rejected the verification request")
}

fn invalid_preflight_error(request_label: &str, cause: &'static str) -> ModelLifecycleError {
    invalid_preflight_error_with_optional_source(request_label, cause, None)
}

fn invalid_preflight_error_with_source(
    request_label: &str,
    cause: &'static str,
    source: anyhow::Error,
) -> ModelLifecycleError {
    invalid_preflight_error_with_optional_source(request_label, cause, Some(source))
}

fn invalid_preflight_error_with_optional_source(
    request_label: &str,
    cause: &'static str,
    source: Option<anyhow::Error>,
) -> ModelLifecycleError {
    ModelLifecycleError::upstream_preflight(
        "The endpoint configuration is invalid",
        cause,
        request_label,
        None,
        source,
    )
}

fn preflight_failure_message(
    error: &crate::model::upstream_verification::VerificationTransportError,
) -> (&'static str, &'static str) {
    use crate::model::upstream_verification::{TlsFailure, VerificationTransportError};

    match error {
        VerificationTransportError::Cancelled => (
            "Upstream endpoint verification was cancelled",
            "verification cancelled",
        ),
        VerificationTransportError::Timeout => (
            "The endpoint did not respond before the verification timeout",
            "verification timed out",
        ),
        VerificationTransportError::Dns => (
            "The endpoint host could not be resolved",
            "DNS resolution failed",
        ),
        VerificationTransportError::Tls(TlsFailure::CertificateIdentity) => (
            "The endpoint TLS certificate does not match its hostname",
            "TLS certificate identity check failed",
        ),
        VerificationTransportError::Tls(TlsFailure::Other) => (
            "TLS verification of the endpoint failed",
            "TLS verification failed",
        ),
        VerificationTransportError::Network => (
            "The endpoint could not be reached",
            "network connection failed",
        ),
        VerificationTransportError::BodyTooLarge => (
            "The endpoint response exceeded the verification limit",
            "response body exceeded the verification limit",
        ),
        VerificationTransportError::InvalidResponse => (
            "The endpoint returned an invalid response",
            "invalid provider response",
        ),
    }
}

/// Moves a deployment to teardown under the operation fence. Its hosting node, or the upstream
/// reconciler for an upstream deployment, completes the teardown from the changed intent.
async fn execute_unload(
    inner: &ModelOwner,
    deployment_id: &str,
) -> Result<ModelDeployment, ModelLifecycleError> {
    validate_id(deployment_id)?;
    let _operation = inner.operation.lock().await;
    let withdraw = || {
        inner
            .serving_targets_publisher
            .withdraw_deployment(&ModelDeploymentId(deployment_id.to_owned()))
    };
    if let Some(desired) = inner.retryable_unload(deployment_id)? {
        withdraw();
        let state = record_unload_intent(inner, deployment_id)?;
        return inner.project_deployment(&desired, state);
    }
    let upstream =
        crate::model::lifecycle::is_upstream_deployment(&find_desired(inner, deployment_id)?);
    let desired = match inner.desired.unload_model(deployment_id) {
        Ok(desired) => desired,
        Err(error) => {
            let lifecycle_error = ModelLifecycleError::from_declaration(error);
            if find_desired(inner, deployment_id)
                .and_then(|desired| desired_state(&desired))
                .is_ok_and(|state| state == ModelDeploymentDesiredState::Teardown)
            {
                withdraw();
            }
            inner.notify_reconciliation();
            return Err(lifecycle_error);
        }
    };
    withdraw();
    if upstream {
        inner.upstream.cancel_health(deployment_id).await;
    }
    let state = record_unload_intent(inner, deployment_id)?;
    inner.project_deployment(&desired, state)
}

async fn execute_pause(
    inner: &ModelOwner,
    deployment_id: &str,
) -> Result<ModelDeployment, ModelLifecycleError> {
    validate_id(deployment_id)?;
    let _operation = inner.operation.lock().await;
    let desired = find_desired(inner, deployment_id)?;
    match desired_state(&desired)? {
        ModelDeploymentDesiredState::Paused => {
            return record_existing_pause_intent(inner, &desired);
        }
        ModelDeploymentDesiredState::Present => {}
        ModelDeploymentDesiredState::Teardown | ModelDeploymentDesiredState::Unspecified => {
            return Err(ModelLifecycleError::FailedPrecondition);
        }
    }
    let (desired, persistence_error) = match inner.desired.pause_model(deployment_id) {
        Ok(desired) => (desired, None),
        Err(error) => {
            let persistence_error = ModelLifecycleError::from_declaration(error);
            let desired = find_desired(inner, deployment_id)?;
            if desired_state(&desired)? != ModelDeploymentDesiredState::Paused {
                inner.notify_reconciliation();
                return Err(persistence_error);
            }
            (desired, Some(persistence_error))
        }
    };
    accept_pause_intent(inner, &desired, true)?;
    if let Some(error) = persistence_error {
        return Err(error);
    }
    let state = pause_state(inner, &desired)?;
    inner.project_deployment(&desired, state)
}

async fn execute_resume(
    inner: &ModelOwner,
    deployment_id: &str,
) -> Result<ModelDeployment, ModelLifecycleError> {
    validate_id(deployment_id)?;
    let _operation = inner.operation.lock().await;
    let existing = find_desired(inner, deployment_id)?;
    match desired_state(&existing)? {
        ModelDeploymentDesiredState::Present => {
            if resume_current_record_requires_repair(inner, &existing)? {
                let state = record_resume_intent(inner, &existing)?;
                return inner.project_deployment(&existing, state);
            }
            return project_existing(inner, &existing);
        }
        ModelDeploymentDesiredState::Teardown | ModelDeploymentDesiredState::Unspecified => {
            return Err(ModelLifecycleError::FailedPrecondition);
        }
        ModelDeploymentDesiredState::Paused => {}
    }
    let (desired, persistence_error) = match inner.desired.resume_model(deployment_id) {
        Ok(desired) => (desired, None),
        Err(error) => {
            let persistence_error = ModelLifecycleError::from_declaration(error);
            let desired = find_desired(inner, deployment_id)?;
            if desired_state(&desired)? != ModelDeploymentDesiredState::Present {
                inner.notify_reconciliation();
                return Err(persistence_error);
            }
            (desired, Some(persistence_error))
        }
    };
    let state = record_resume_intent(inner, &desired);
    if let Some(error) = persistence_error {
        return Err(error);
    }
    let state = state?;
    inner.project_deployment(&desired, state)
}

fn replacement_persistence_failed(
    error: &crate::model::declaration_error::ModelDeclarationError,
) -> bool {
    matches!(
        error,
        crate::model::declaration_error::ModelDeclarationError::Site(SiteRepositoryError::Storage(
            _
        ))
    )
}

fn find_desired(
    inner: &ModelOwner,
    deployment_id: &str,
) -> Result<ModelDeploymentDeclaration, ModelLifecycleError> {
    inner
        .desired
        .model_deployments()
        .map_err(desired_error)?
        .into_iter()
        .find(|deployment| deployment.model_deployment_id == deployment_id)
        .ok_or(ModelLifecycleError::NotFound)
}

fn project_existing(
    inner: &ModelOwner,
    desired: &ModelDeploymentDeclaration,
) -> Result<ModelDeployment, ModelLifecycleError> {
    let state = inner
        .state
        .snapshot()
        .map_err(current_error)?
        .model_deployments
        .into_iter()
        .find(|record| record.model_deployment_id == desired.model_deployment_id)
        .and_then(|record| record.state)
        .ok_or_else(|| {
            ModelLifecycleError::configuration("desired deployment has no current-state record")
        })?;
    inner.project_deployment(desired, state)
}

fn resume_current_record_requires_repair(
    inner: &ModelOwner,
    desired: &ModelDeploymentDeclaration,
) -> Result<bool, ModelLifecycleError> {
    let lifecycle = inner
        .state
        .snapshot()
        .map_err(current_error)?
        .model_deployments
        .into_iter()
        .find(|record| record.model_deployment_id == desired.model_deployment_id)
        .and_then(|record| record.state)
        .and_then(|state| ModelDeploymentStatus::try_from(state.status).ok());
    Ok(matches!(
        lifecycle,
        Some(ModelDeploymentStatus::Pausing | ModelDeploymentStatus::Paused)
    ))
}

fn record_existing_pause_intent(
    inner: &ModelOwner,
    desired: &ModelDeploymentDeclaration,
) -> Result<ModelDeployment, ModelLifecycleError> {
    accept_pause_intent(inner, desired, false)?;
    let state = pause_state(inner, desired)?;
    inner.project_deployment(desired, state)
}

fn accept_pause_intent(
    inner: &ModelOwner,
    desired: &ModelDeploymentDeclaration,
    force_current_record: bool,
) -> Result<(), ModelLifecycleError> {
    inner
        .serving_targets_publisher
        .withdraw_deployment(&ModelDeploymentId(desired.model_deployment_id.clone()));
    let result = if force_current_record || pause_current_record_required(inner, desired)? {
        record_pause_intent(inner, desired).map(|_| ())
    } else {
        Ok(())
    };
    inner.notify_reconciliation();
    result
}

fn pause_current_record_required(
    inner: &ModelOwner,
    desired: &ModelDeploymentDeclaration,
) -> Result<bool, ModelLifecycleError> {
    let existing = inner
        .state
        .snapshot()
        .map_err(current_error)?
        .model_deployments
        .into_iter()
        .find(|record| record.model_deployment_id == desired.model_deployment_id)
        .and_then(|record| record.state);
    Ok(!existing.is_some_and(|state| {
        matches!(
            dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::try_from(state.status),
            Ok(
                dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Pausing
                    | dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Paused
                    | dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Unavailable
            )
        )
    }))
}

fn pause_state(
    inner: &ModelOwner,
    desired: &ModelDeploymentDeclaration,
) -> Result<dotcore_proto::dotcore::model::v1::ModelDeploymentState, ModelLifecycleError> {
    inner
        .state
        .snapshot()
        .map_err(current_error)?
        .model_deployments
        .into_iter()
        .find(|record| record.model_deployment_id == desired.model_deployment_id)
        .and_then(|record| record.state)
        .ok_or_else(|| {
            ModelLifecycleError::configuration(
                "paused desired deployment has no current-state record",
            )
        })
}

fn exposure_fields(exposure: &ModelDeploymentExposureIntent) -> (&'static str, &str) {
    match exposure {
        ModelDeploymentExposureIntent::Direct { route_name, .. } => ("direct", route_name),
        ModelDeploymentExposureIntent::Hidden => ("hidden", ""),
    }
}

fn record_upstream_operation_result<T>(span: &Span, result: &Result<T, ModelLifecycleError>) {
    let Err(ModelLifecycleError::UpstreamPreflight {
        summary,
        primary_cause,
        request_url,
        http_status,
        source,
    }) = result
    else {
        record_operation_result(span, result);
        return;
    };
    span.record("outcome", "failed");
    span.record("error_kind", "upstream_preflight");
    span.record("request_url", request_url.as_ref());
    if let Some(status) = http_status {
        span.record("http_status", status);
    }
    error!(
        parent: span,
        event_kind = "upstream_preflight_failed",
        error_kind = "upstream_preflight",
        request_url = %request_url,
        http_status = ?http_status,
        summary,
        primary_cause,
        source = ?source,
        "upstream model preflight failed"
    );
}

fn record_load_intent(
    inner: &ModelOwner,
    desired: &ModelDeploymentDeclaration,
) -> Result<ModelDeploymentState, ModelLifecycleError> {
    // An upstream deployment has no local start, so it reports no start steps.
    let requested = if crate::model::lifecycle::is_upstream_deployment(desired) {
        loading_state()
    } else {
        start_requested_state()
    };
    let state = record_intent(inner, &desired.model_deployment_id, "Load", |_| {
        (requested.clone(), true)
    })?;
    info!(
        event_kind = "model_mutation_accepted",
        operation = "load",
        deployment_id = %desired.model_deployment_id,
        desired_state = "present",
        "model deployment mutation accepted",
    );
    inner.notify_reconciliation();
    Ok(state)
}

fn record_pause_intent(
    inner: &ModelOwner,
    desired: &ModelDeploymentDeclaration,
) -> Result<ModelDeploymentState, ModelLifecycleError> {
    record_intent(inner, &desired.model_deployment_id, "Pause", |existing| {
        (pausing_state(existing), true)
    })
}

fn record_resume_intent(
    inner: &ModelOwner,
    desired: &ModelDeploymentDeclaration,
) -> Result<ModelDeploymentState, ModelLifecycleError> {
    let result = record_intent(inner, &desired.model_deployment_id, "Resume", |_| {
        (resuming_state(desired.lifecycle_generation), true)
    });
    inner.notify_reconciliation();
    result
}

fn record_unload_intent(
    inner: &ModelOwner,
    deployment_id: &str,
) -> Result<ModelDeploymentState, ModelLifecycleError> {
    let state = record_intent(inner, deployment_id, "Unload", |existing| {
        let unloading =
            existing.is_some_and(|value| value.status() == ModelDeploymentStatus::Unloading);
        (unloading_state(existing), !unloading)
    })?;
    inner.notify_reconciliation();
    Ok(state)
}

/// Records one accepted lifecycle intent in its deployment's current record.
///
/// The latest record is read and conditionally replaced under the declaration guard, the guard
/// under which node status acceptance and teardown finalization also write current records, so
/// neither can land between the read and the write. `intent` maps the latest recorded state to
/// the state to report and whether to write it; a deployment no longer declared gets no record.
fn record_intent(
    inner: &ModelOwner,
    deployment_id: &str,
    operation: &str,
    intent: impl Fn(Option<&ModelDeploymentState>) -> (ModelDeploymentState, bool),
) -> Result<ModelDeploymentState, ModelLifecycleError> {
    let mut recorded = None;
    inner
        .desired
        .with_declared_deployment_ids(&mut |declared| {
            let existing = inner
                .state
                .snapshot()
                .map_err(current_error)?
                .model_deployments
                .into_iter()
                .find(|record| record.model_deployment_id == deployment_id);
            let (state, write) = intent(existing.as_ref().and_then(|record| record.state.as_ref()));
            if write && declared.contains(deployment_id) {
                inner
                    .state
                    .upsert(
                        CurrentModelDeployment {
                            model_deployment_id: deployment_id.to_owned(),
                            reconciled_lifecycle_generation: None,
                            record_revision: 0,
                            recovery_barrier: None,
                            state: Some(state.clone()),
                            workload_process: ModelWorkloadProcess::Unspecified as i32,
                        },
                        existing.map(|record| record.record_revision),
                    )
                    .map_err(|error| partial_current_error(operation, error))?;
            }
            recorded = Some(state);
            Ok(())
        })?;
    recorded.ok_or_else(|| {
        ModelLifecycleError::configuration("the declaration guard did not run its read")
    })
}

impl ModelOwner {
    fn retryable_unload(
        &self,
        deployment_id: &str,
    ) -> Result<Option<ModelDeploymentDeclaration>, ModelLifecycleError> {
        let deployments = self.desired.model_deployments().map_err(desired_error)?;
        Ok(deployments
            .into_iter()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
            .filter(is_absent))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::free_route_name;

    use dotcore_catalog::CatalogModelId;
    use dotcore_domain::{
        clock::SystemClock,
        test_support::tracing::{Record, capture_records, capture_records_async},
        timing::Timing,
    };
    use dotcore_proto::dotcore::{
        inference::v1::{FallbackGroup, InferenceRoute},
        model::v1::{
            CreateUpstreamModelDeploymentRequest, ModelDeploymentDeclaration,
            ModelDeploymentDesiredState, ModelDeploymentStatus, ModelWorkloadProcess,
            OpenAiCompatibleEndpointConfiguration, UpstreamModelDesiredConfiguration,
        },
    };

    use dotcore_domain::deployment::ModelDeploymentId;

    use crate::model::deployment_state::pausing_state;
    use crate::model::lifecycle::{
        AddedShare, ModelLifecycleController, ModelLifecycleError, ModelPlanningInputs,
        PlanningRead, SharedModelAdd, SharedModelCheck, UpstreamUpdateRefusal,
    };
    use crate::model::owner::InferenceController;
    use crate::model::realizer::ModelRealizationInput;
    use crate::model::upstream_reach::UpstreamReach;
    use crate::model::{
        current_state::CurrentStateRepository,
        domain::ModelDeploymentExposureIntent,
        owner::test_support::{
            FRIEND_ADDRESS, FRIEND_TOKEN, friend_configuration, friend_desired_deployment,
            share_listing, upstream_desired_deployment,
        },
        test_support::{
            TestCurrent, TestDesired, TestFailure, assert_result, current_deployment,
            test_placement,
        },
        upstream_verification::{
            ScriptedVerificationHttp, VerificationObservation, VerificationTransportError,
        },
    };
    use crate::serving_state::{ServingTarget, node_target_for_test};
    use crate::upstream_endpoint::{FakeTunnel, FakeTunnelReach};

    #[test]
    fn an_estimate_counts_every_lane_from_the_site_workloads() {
        use std::cell::Cell;

        use dotcore_domain::MemoryArchitecture;
        use dotcore_site::node::target_inventory::TargetCapabilityInventory;

        use crate::capacity::{
            Estimate, NodeWorkloads, Workload, WorkloadKey, WorkloadPhase,
            workloads::{SiteWorkloadSource, SiteWorkloadsError},
        };

        struct Fixed(Option<NodeWorkloads>);

        impl SiteWorkloadSource for Fixed {
            fn node_workloads(
                &self,
                _inventory: Option<&TargetCapabilityInventory>,
            ) -> Result<NodeWorkloads, SiteWorkloadsError> {
                self.0
                    .clone()
                    .ok_or_else(|| SiteWorkloadsError::new("applications unreadable"))
            }
        }

        let application = NodeWorkloads::from([(
            "node-one".to_owned(),
            vec![Workload {
                key: WorkloadKey::applications("app"),
                phase: WorkloadPhase::Other,
                expects_use: true,
                claim_while_running: false,
                memory_architecture: MemoryArchitecture::Dedicated,
                device_ids: vec!["GPU-a".to_owned()],
                estimate: Estimate::default(),
                attributed: Some([("GPU-a".to_owned(), 1024)].into()),
            }],
        )]);
        let inventory = TargetCapabilityInventory::empty_now();
        let own_reads = Cell::new(0);
        let estimate_workloads = |source: &dyn SiteWorkloadSource| {
            super::estimate_workloads(source, &inventory, || {
                own_reads.set(own_reads.get() + 1);
                Ok(Vec::new())
            })
            .expect("estimate workloads")
        };

        assert_eq!(
            estimate_workloads(&Fixed(Some(application.clone()))),
            application
        );
        assert_eq!(own_reads.get(), 0);
        // A source that can't answer leaves the estimate to this controller's deployments.
        assert_eq!(estimate_workloads(&Fixed(None)), NodeWorkloads::new());
        assert_eq!(own_reads.get(), 1);
    }

    #[test]
    fn operation_failure_records_the_cause_for_every_category() {
        let cases = [
            (
                ModelLifecycleError::ModelProfileNotFound {
                    model_id: "fixture-model".to_owned(),
                    profile_id: "fixture-profile".to_owned(),
                },
                "request",
                "WARN",
                "Catalog model \"fixture-model\" has no profile \"fixture-profile\"",
            ),
            (
                ModelLifecycleError::ModelRepository(
                    crate::model::declaration_error::ModelDeclarationError::InvalidState(
                        "profile \"nvfp4-text\" requires complete engine parameter defaults",
                    ),
                ),
                "configuration",
                "ERROR",
                "Catalog model state is invalid: profile \"nvfp4-text\" requires complete engine parameter defaults",
            ),
            (
                ModelLifecycleError::OutcomeUncertain(anyhow::anyhow!("persistence uncertain")),
                "outcome_uncertain",
                "ERROR",
                "Model lifecycle outcome is uncertain: persistence uncertain",
            ),
        ];

        for (error, error_kind, level, expected_cause) in cases {
            let ((), records, _) = capture_records(|| {
                let span = tracing::info_span!(
                    "model_load",
                    operation = "model_load",
                    outcome = tracing::field::Empty,
                    error_kind = tracing::field::Empty,
                );
                super::record_operation_result(&span, &Err::<(), _>(error));
            });

            let failure_events = failure_events(&records);
            assert_eq!(failure_events.len(), 1, "{error_kind}: {records:#?}");
            assert!(
                matches!(
                    failure_events.as_slice(),
                    [Record::Event { level: recorded_level, fields }]
                        if fields.get("error_kind") == Some(&format!("\"{error_kind}\""))
                            && recorded_level.as_str() == level
                            && fields.get("error") == Some(&expected_cause.to_owned())
                ),
                "{error_kind}: {failure_events:#?}"
            );
        }
    }

    fn failure_events(records: &[Record]) -> Vec<&Record> {
        records
            .iter()
            .filter(|record| {
                matches!(
                    record,
                    Record::Event { fields, .. }
                        if fields.contains_key("error_kind") && fields.contains_key("error")
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn planning_reads_gather_without_changing_desired_or_current_state() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let current = TestCurrent::new(calls.clone());
        let controller = InferenceController::for_test(
            desired.clone(),
            current.clone(),
            crate::model::test_support::test_target_capability_source(),
            Timing::test().model,
            Arc::new(SystemClock),
        )
        .expect("controller");
        let desired_before = desired.state.lock().expect("desired state").clone();
        let current_before = current.state.snapshot().expect("current state");

        for read in PLANNING_READS {
            let inputs = controller
                .planning_inputs(read)
                .await
                .expect("planning inputs");

            assert_eq!(
                inputs.site,
                desired.declaration_snapshot().expect("site"),
                "{read:?}"
            );
            assert!(
                inputs
                    .inventory
                    .as_ref()
                    .and_then(|inventory| inventory.for_target("target-one"))
                    .is_some(),
                "{read:?}"
            );
        }
        assert_eq!(
            *desired.state.lock().expect("desired state"),
            desired_before
        );
        assert_eq!(
            current.state.snapshot().expect("current state"),
            current_before
        );
    }

    #[tokio::test]
    async fn only_a_preview_waits_for_the_operation_lock() {
        use futures_util::FutureExt;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let controller = InferenceController::for_test(
            TestDesired::new(calls.clone()),
            TestCurrent::new(calls),
            crate::model::test_support::test_target_capability_source(),
            Timing::test().model,
            Arc::new(SystemClock),
        )
        .expect("controller");
        let operation = controller.inner.operation.lock().await;

        for read in [
            PlanningRead::EstimateOnTarget,
            PlanningRead::Compatibility,
            PlanningRead::Recommendations,
        ] {
            assert!(
                matches!(controller.planning_inputs(read).now_or_never(), Some(Ok(_))),
                "{read:?}"
            );
        }
        let mut preview = controller.planning_inputs(PlanningRead::Preview);
        assert!((&mut preview).now_or_never().is_none());

        drop(operation);
        preview.await.expect("preview inputs after the lock");
    }

    #[tokio::test]
    async fn unavailable_observations_fail_previews_and_target_estimates_but_not_advisory_reads() {
        struct Unobservable;

        impl dotcore_site::node::target_inventory::TargetCapabilitySource for Unobservable {
            fn observe(
                &self,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                dotcore_site::node::target_inventory::TargetCapabilityInventory,
                                dotcore_site::node::target_inventory::TargetCapabilitySourceError,
                            >,
                        > + Send
                        + '_,
                >,
            > {
                Box::pin(std::future::ready(Err(
                    dotcore_site::node::target_inventory::TargetCapabilitySourceError::Observation(
                        anyhow::anyhow!("observations failed"),
                    ),
                )))
            }
        }

        let calls = Arc::new(Mutex::new(Vec::new()));
        let controller = InferenceController::for_test(
            TestDesired::new(calls.clone()),
            TestCurrent::new(calls),
            Arc::new(Unobservable),
            Timing::test().model,
            Arc::new(SystemClock),
        )
        .expect("controller");

        for read in [PlanningRead::Preview, PlanningRead::EstimateOnTarget] {
            assert!(
                matches!(
                    controller.planning_inputs(read).await,
                    Err(ModelLifecycleError::Configuration(_))
                ),
                "{read:?}"
            );
        }
        for (read, warning) in [
            (
                PlanningRead::Compatibility,
                "target observations are unavailable; profile compatibility reads every target as unknown",
            ),
            (
                PlanningRead::Recommendations,
                "target observations are unavailable; model recommendations list nothing",
            ),
        ] {
            let (inputs, records, _) =
                capture_records_async(|| controller.planning_inputs(read)).await;

            assert_eq!(inputs.expect("advisory inputs").inventory, None, "{read:?}");
            let warnings = records
                .iter()
                .filter(|record| {
                    matches!(
                        record,
                        Record::Event { level, fields }
                            if level.as_str() == "WARN"
                                && fields.get("message") == Some(&warning.to_owned())
                    )
                })
                .count();
            assert_eq!(warnings, 1, "{read:?}: {records:#?}");
        }
    }

    const PLANNING_READS: [PlanningRead; 4] = [
        PlanningRead::Preview,
        PlanningRead::EstimateOnTarget,
        PlanningRead::Compatibility,
        PlanningRead::Recommendations,
    ];

    #[tokio::test]
    async fn upstream_http_preflight_failure_stays_source_less() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let current = TestCurrent::new(calls);
        let controller = InferenceController::new_with_verification(
            desired,
            current,
            Arc::new(ScriptedVerificationHttp::new([Ok(
                VerificationObservation {
                    status: 503,
                    minimum_retry: None,
                    body: b"temporarily unavailable".to_vec(),
                },
            )])),
        )
        .expect("controller");
        let configuration = crate::model::repository::public_upstream(
            &upstream_desired_deployment()
                .upstream_desired_configuration
                .unwrap(),
        );

        let (result, records, _) = capture_records_async(|| {
            controller.load_upstream_model(
                CreateUpstreamModelDeploymentRequest {
                    upstream_model_template_id: "openai-compatible".to_owned(),
                    desired_configuration: Some(configuration),
                },
                ModelDeploymentExposureIntent::Direct {
                    route_name: "external".to_owned(),
                    allow_anonymous: false,
                    confirm_anonymous_upstream: false,
                },
                None,
            )
        })
        .await;

        let Err(ModelLifecycleError::UpstreamPreflight {
            summary,
            request_url,
            http_status,
            source,
            ..
        }) = result
        else {
            panic!("HTTP preflight failure")
        };
        assert_eq!(summary, "The endpoint rejected the verification request");
        assert_eq!(request_url.as_ref(), "https://upstream.test/v1/models");
        assert_eq!(http_status, Some(503));
        assert!(source.is_none());
        assert!(
            records.iter().any(|record| matches!(
                record,
                Record::Event { fields, .. }
                    if fields.get("event_kind") == Some(&"\"upstream_preflight_failed\"".to_owned())
                        && fields.get("http_status") == Some(&"Some(503)".to_owned())
            )),
            "{records:#?}"
        );
        assert!(!format!("{records:?}").contains("temporarily unavailable"));
    }

    #[tokio::test]
    async fn adding_a_friends_model_waits_for_its_tunnel_and_keeps_none_of_its_listing() {
        let desired = TestDesired::new(Arc::new(Mutex::new(Vec::new())));
        let transport = FakeTunnelReach::default();
        transport.set(FRIEND_ADDRESS, FakeTunnel::Connecting);
        let verification = Arc::new(ScriptedVerificationHttp::new([Ok(
            VerificationObservation {
                status: 200,
                minimum_retry: None,
                body: share_listing("sleeping"),
            },
        )]));
        let controller =
            friend_controller_on(desired.clone(), verification.clone(), transport.clone());

        let (added, ()) = tokio::join!(
            controller.load_upstream_model(
                friend_request(),
                ModelDeploymentExposureIntent::Direct {
                    route_name: "gemma".to_owned(),
                    allow_anonymous: false,
                    confirm_anonymous_upstream: false,
                },
                None,
            ),
            async {
                // The add is waiting on the tunnel by now; connecting it lets the add go on.
                tokio::task::yield_now().await;
                transport.set(
                    FRIEND_ADDRESS,
                    FakeTunnel::Connected("http://127.0.0.1:9/v1".parse().expect("tunnel URL")),
                );
            },
        );

        let added = added.expect("friend's model added");
        assert_eq!(
            desired
                .state
                .lock()
                .expect("saved site")
                .model_deployments
                .iter()
                .find(|saved| saved.model_deployment_id == added.model_deployment_id)
                .map(
                    |saved| crate::model::repository::ModelDeclarationRepository::upstream_input(
                        &desired, saved
                    )
                    .unwrap()
                ),
            Some(friend_configuration())
        );
        assert_eq!(
            verification
                .requests()
                .iter()
                .map(|request| (request.url.to_string(), request.headers.clone()))
                .collect::<Vec<_>>(),
            [(
                "http://127.0.0.1:9/v1/models".to_owned(),
                vec![
                    ("dotcore-share-version", "1".to_owned()),
                    ("dotcore-share-intent", "add".to_owned())
                ]
            )]
        );
        assert_eq!(desired.model_deployments().expect("declared").len(), 1);
    }

    #[tokio::test]
    async fn checking_a_friends_model_stores_nothing_and_keeps_the_add_marker_off_its_request() {
        let desired = TestDesired::new(Arc::new(Mutex::new(Vec::new())));
        desired
            .state
            .lock()
            .expect("desired state")
            .inference_routes = ["gemma", "gemma-2"]
            .map(|name| InferenceRoute {
                name: name.to_owned(),
                ..Default::default()
            })
            .to_vec();
        let verification = ready_verification();
        let controller = friend_controller(desired.clone(), verification.clone());

        let checked = controller
            .check_shared_model(friend_request())
            .await
            .expect("checked");

        assert_eq!(proposed_route_name(&checked), Some("gemma-3"));
        assert_eq!(
            verification
                .requests()
                .iter()
                .map(|request| request.headers.clone())
                .collect::<Vec<_>>(),
            [vec![("dotcore-share-version", "1".to_owned())]]
        );
        assert_eq!(desired.model_deployments().expect("declared"), []);
    }

    #[tokio::test]
    async fn a_share_whose_model_was_removed_meanwhile_counts_as_not_added() {
        let desired = TestDesired::new(Arc::new(Mutex::new(Vec::new())));
        declare_routed(&desired, friend_desired_deployment(), "gemma");
        let removed = desired.clone();
        desired.after_next_declarations_read(move || {
            removed
                .state
                .lock()
                .expect("desired state")
                .model_deployments
                .clear();
        });
        let verification = ready_verification();
        let controller = friend_controller(desired.clone(), verification.clone());

        let checked = controller
            .check_shared_model(friend_request())
            .await
            .expect("checked");

        assert_eq!(proposed_route_name(&checked), Some("gemma-2"));
        assert_eq!(verification.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_plain_upstream_model_is_never_taken_for_an_added_share() {
        let desired = TestDesired::new(Arc::new(Mutex::new(Vec::new())));
        let mut plain = friend_desired_deployment();
        plain
            .upstream_desired_configuration
            .as_mut()
            .expect("upstream configuration")
            .endpoint = None;
        declare_routed(&desired, plain, "gemma");
        let verification = ready_verification();
        let controller = friend_controller(desired, verification.clone());

        let checked = controller
            .check_shared_model(friend_request())
            .await
            .expect("checked");

        assert_eq!(proposed_route_name(&checked), Some("gemma-2"));
        assert_eq!(verification.requests().len(), 1);
    }

    #[tokio::test]
    async fn an_added_share_is_answered_with_its_route_without_asking_the_sharing_site() {
        let desired = TestDesired::new(Arc::new(Mutex::new(Vec::new())));
        declare_routed(&desired, friend_desired_deployment(), "friend-gemma");
        let verification = ready_verification();
        let controller = friend_controller(desired, verification.clone());

        let checked = controller
            .check_shared_model(friend_request())
            .await
            .expect("checked");

        assert_eq!(
            already_added(&checked),
            Some(("friend", Some("friend-gemma")))
        );
        assert_eq!(verification.requests().len(), 0);
    }

    #[tokio::test]
    async fn an_added_share_on_no_route_is_still_added_and_named_by_its_model() {
        let desired = TestDesired::new(Arc::new(Mutex::new(Vec::new())));
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(friend_desired_deployment());
        let verification = ready_verification();
        let controller = friend_controller(desired.clone(), verification.clone());

        let checked = controller
            .check_shared_model(friend_request())
            .await
            .expect("checked");
        let added = controller
            .add_shared_model(friend_request(), None, None)
            .await
            .expect("added");

        assert_eq!(already_added(&checked), Some(("friend", None)));
        let SharedModelAdd::AlreadyAdded(AddedShare {
            deployment,
            route_name,
        }) = added
        else {
            panic!("the share was added again");
        };
        assert_eq!(
            (deployment.model_deployment_id.as_str(), route_name),
            ("friend", None)
        );
        assert_eq!(declared_ids(&desired), ["friend"]);
        assert_eq!(
            desired
                .state
                .lock()
                .expect("desired state")
                .inference_routes,
            []
        );
        assert_eq!(verification.requests().len(), 0);
    }

    #[tokio::test]
    async fn an_added_share_asked_for_another_route_answers_its_own_route_and_saves_nothing() {
        let desired = TestDesired::new(Arc::new(Mutex::new(Vec::new())));
        declare_routed(&desired, friend_desired_deployment(), "gemma");
        let verification = ready_verification();
        let controller = friend_controller(desired.clone(), verification.clone());

        let added = controller
            .add_shared_model(
                friend_request(),
                Some(ModelDeploymentExposureIntent::Direct {
                    route_name: "other".to_owned(),
                    allow_anonymous: false,
                    confirm_anonymous_upstream: false,
                }),
                None,
            )
            .await
            .expect("added");

        let SharedModelAdd::AlreadyAdded(AddedShare {
            deployment,
            route_name,
        }) = added
        else {
            panic!("the share was added again");
        };
        assert_eq!(
            (
                deployment.model_deployment_id.as_str(),
                route_name.as_deref()
            ),
            ("friend", Some("gemma"))
        );
        assert_eq!(declared_ids(&desired), ["friend"]);
        assert_eq!(
            desired
                .state
                .lock()
                .expect("desired state")
                .inference_routes
                .iter()
                .map(|route| route.name.as_str())
                .collect::<Vec<_>>(),
            ["gemma"]
        );
        assert_eq!(verification.requests().len(), 0);
    }

    #[test]
    fn a_taken_route_name_gets_the_first_free_suffix_within_the_name_length() {
        let taken = |names: &[&str]| -> std::collections::BTreeSet<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        let long = "a".repeat(63);

        assert_eq!(free_route_name("gemma", &taken(&[])), "gemma");
        assert_eq!(free_route_name("gemma", &taken(&["gemma"])), "gemma-2");
        assert_eq!(
            free_route_name("gemma", &taken(&["gemma", "gemma-2", "gemma-4"])),
            "gemma-3"
        );
        assert_eq!(
            free_route_name(&long, &taken(&[&long])),
            format!("{}-2", "a".repeat(61))
        );
    }

    #[tokio::test]
    async fn a_friends_model_that_cant_be_added_saves_nothing_and_never_shows_its_credentials() {
        let version_refusal = r#"{"error":{"message":"The sharing site runs an older version of Dotcore; ask its owner to update Dotcore.","code":"share_version_mismatch"}}"#;
        let refusal = |status: u16, body: &str| {
            Ok(VerificationObservation {
                status,
                minimum_retry: None,
                body: body.as_bytes().to_vec(),
            })
        };
        let cases: [(FakeTunnel, _, &str); 5] = [
            (
                FakeTunnel::Offline,
                None,
                "Upstream endpoint preflight failed: The sharing site is offline; request URL: \
                 the sharing site's model list; cause: sharing site offline",
            ),
            (
                FakeTunnel::Connecting,
                None,
                "Upstream endpoint preflight failed: The tunnel to the sharing site did not \
                 connect in time; request URL: the sharing site's model list; cause: tunnel \
                 still connecting",
            ),
            (
                FakeTunnel::Invalid,
                None,
                "Upstream endpoint preflight failed: The share's tailcat address is invalid; \
                 request URL: the sharing site's model list; cause: invalid tailcat address",
            ),
            (
                FakeTunnel::Connected("http://127.0.0.1:9/v1".parse().expect("tunnel URL")),
                Some(refusal(
                    401,
                    r#"{"error":{"message":"The share token is not valid.","code":"invalid_share_token"}}"#,
                )),
                "Upstream endpoint preflight failed: The share was revoked; request URL: the \
                 sharing site's model list; HTTP status: 401",
            ),
            (
                FakeTunnel::Connected("http://127.0.0.1:9/v1".parse().expect("tunnel URL")),
                Some(refusal(400, version_refusal)),
                "Upstream endpoint preflight failed: The sharing site runs a Dotcore version \
                 this site can't share with; request URL: the sharing site's model list; HTTP \
                 status: 400",
            ),
        ];

        for (tunnel, answer, message) in cases {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let desired = TestDesired::new(calls.clone());
            let fake = FakeTunnelReach::default();
            fake.set(FRIEND_ADDRESS, tunnel);
            let reach = UpstreamReach::new(Arc::new(fake));
            let controller = InferenceController::new_with_upstream(
                desired.clone(),
                TestCurrent::new(calls),
                Arc::new(ScriptedVerificationHttp::new(answer)),
                reach,
                Arc::new(SystemClock),
            )
            .expect("controller");

            let (result, records, _) = capture_records_async(|| {
                controller.load_upstream_model(
                    friend_request(),
                    ModelDeploymentExposureIntent::Direct {
                        route_name: "gemma".to_owned(),
                        allow_anonymous: false,
                        confirm_anonymous_upstream: false,
                    },
                    None,
                )
            })
            .await;

            let error = result.expect_err("refused add");
            assert_eq!(
                error.upstream_preflight_message().as_deref(),
                Some(message),
                "{message}"
            );
            let shown = format!("{error:?} {records:?}");
            assert!(!shown.contains(FRIEND_ADDRESS), "{shown}");
            assert!(!shown.contains(FRIEND_TOKEN), "{shown}");
            assert_eq!(desired.model_deployments().expect("declared"), []);
        }
    }

    #[tokio::test]
    async fn invalid_upstream_endpoint_retains_its_url_parse_error() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let current = TestCurrent::new(calls);
        let controller = InferenceController::new_with_verification(
            desired,
            current,
            Arc::new(ScriptedVerificationHttp::new([])),
        )
        .expect("controller");
        let mut configuration = crate::model::repository::public_upstream(
            &upstream_desired_deployment()
                .upstream_desired_configuration
                .unwrap(),
        );
        configuration.endpoint.as_mut().expect("endpoint").base_url =
            "https://[not-an-ipv6-address\n\r\twith control whitespace".to_owned();

        let result = controller
            .load_upstream_model(
                CreateUpstreamModelDeploymentRequest {
                    upstream_model_template_id: "openai-compatible".to_owned(),
                    desired_configuration: Some(configuration),
                },
                ModelDeploymentExposureIntent::Direct {
                    route_name: "external".to_owned(),
                    allow_anonymous: false,
                    confirm_anonymous_upstream: false,
                },
                None,
            )
            .await;

        let Err(ModelLifecycleError::UpstreamPreflight {
            primary_cause,
            request_url,
            source,
            ..
        }) = result
        else {
            panic!("invalid endpoint must fail preflight")
        };
        assert_eq!(primary_cause, "The upstream endpoint URL is invalid.");
        assert_eq!(
            request_url.as_ref(),
            "https://[not-an-ipv6-address with control whitespace"
        );
        let source = source.expect("URL parse source");
        assert_eq!(source.to_string(), "Upstream endpoint URL parsing failed");
        assert!(
            source
                .source()
                .expect("URL parse leaf")
                .is::<url::ParseError>()
        );
    }

    #[tokio::test]
    async fn upstream_create_failure_records_one_complete_operation_event() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let current = TestCurrent::new(calls);
        let controller = InferenceController::new_with_verification(
            desired,
            current,
            Arc::new(ScriptedVerificationHttp::new([Err(
                VerificationTransportError::Network,
            )])),
        )
        .expect("controller");
        let configuration = crate::model::repository::public_upstream(
            &upstream_desired_deployment()
                .upstream_desired_configuration
                .unwrap(),
        );

        let (result, records, _) = capture_records_async(|| {
            controller.load_upstream_model(
                CreateUpstreamModelDeploymentRequest {
                    upstream_model_template_id: "openai-compatible".to_owned(),
                    desired_configuration: Some(configuration),
                },
                ModelDeploymentExposureIntent::Direct {
                    route_name: "external".to_owned(),
                    allow_anonymous: false,
                    confirm_anonymous_upstream: false,
                },
                None,
            )
        })
        .await;

        assert!(matches!(
            result,
            Err(ModelLifecycleError::UpstreamPreflight { .. })
        ));
        let failure_events = records
            .iter()
            .filter(|record| {
                matches!(
                    record,
                    Record::Event { fields, .. }
                        if fields.get("event_kind")
                            == Some(&"\"upstream_preflight_failed\"".to_owned())
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(failure_events.len(), 1);
        assert!(
            matches!(
                failure_events.as_slice(),
                [Record::Event { fields, .. }]
                    if fields.get("error_kind") == Some(&"\"upstream_preflight\"".to_owned())
                        && fields.get("request_url")
                            == Some(&"https://upstream.test/v1/models".to_owned())
                        && fields.get("http_status") == Some(&"None".to_owned())
                        && fields.get("summary")
                            == Some(&"\"The endpoint could not be reached\"".to_owned())
                        && fields.get("primary_cause")
                            == Some(&"\"network connection failed\"".to_owned())
            ),
            "{failure_events:#?}"
        );
        assert!(records.iter().any(|record| matches!(
            record,
            Record::SpanClosed { name, fields }
                if name == "model_load_upstream"
                    && fields.get("operation") == Some(&"\"model_load_upstream\"".to_owned())
                    && fields.get("outcome") == Some(&"\"failed\"".to_owned())
                    && fields.get("request_url")
                        == Some(&"\"https://upstream.test/v1/models\"".to_owned())
        )));
    }

    #[tokio::test]
    async fn upstream_update_failure_records_one_complete_operation_event() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(upstream_desired_deployment());
        let current = TestCurrent::new(calls);
        let controller = InferenceController::new_with_verification(
            desired,
            current,
            Arc::new(ScriptedVerificationHttp::new([Err(
                VerificationTransportError::Network,
            )])),
        )
        .expect("controller");

        let (result, records, _) = capture_records_async(|| {
            controller.update_upstream_model(
                ModelDeploymentId("deployment".to_owned()),
                UpstreamModelDesiredConfiguration::default(),
                false,
                Default::default(),
            )
        })
        .await;

        assert!(matches!(
            result,
            Err(ModelLifecycleError::UpstreamPreflight { .. })
        ));
        let failure_events = records
            .iter()
            .filter(|record| {
                matches!(
                    record,
                    Record::Event { fields, .. }
                        if fields.get("event_kind")
                            == Some(&"\"upstream_preflight_failed\"".to_owned())
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(failure_events.len(), 1);
        assert!(
            matches!(
                failure_events.as_slice(),
                [Record::Event { fields, .. }]
                    if fields.get("error_kind") == Some(&"\"upstream_preflight\"".to_owned())
                        && fields.get("request_url")
                            == Some(&"https://upstream.test/v1/models".to_owned())
                        && fields.get("http_status") == Some(&"None".to_owned())
                        && fields.get("summary")
                            == Some(&"\"The endpoint could not be reached\"".to_owned())
                        && fields.get("primary_cause")
                            == Some(&"\"network connection failed\"".to_owned())
            ),
            "{failure_events:#?}"
        );
        assert!(records.iter().any(|record| matches!(
            record,
            Record::SpanClosed { name, fields }
                if name == "model_update_upstream"
                    && fields.get("operation") == Some(&"\"model_update_upstream\"".to_owned())
                    && fields.get("deployment_id") == Some(&"deployment".to_owned())
                    && fields.get("outcome") == Some(&"\"failed\"".to_owned())
                    && fields.get("request_url")
                        == Some(&"\"https://upstream.test/v1/models\"".to_owned())
        )));
    }

    #[tokio::test]
    async fn successful_upstream_update_records_success_without_a_failure_event() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(upstream_desired_deployment());
        let current = TestCurrent::new(calls);
        let controller = InferenceController::new_with_verification(
            desired,
            current,
            Arc::new(ScriptedVerificationHttp::new([Ok(
                VerificationObservation {
                    status: 200,
                    minimum_retry: None,
                    body: Vec::new(),
                },
            )])),
        )
        .expect("controller");

        let (result, records, _) = capture_records_async(|| {
            controller.update_upstream_model(
                ModelDeploymentId("deployment".to_owned()),
                UpstreamModelDesiredConfiguration::default(),
                false,
                Default::default(),
            )
        })
        .await;

        assert_eq!(
            result
                .expect("successful upstream update")
                .model_deployment_id,
            "deployment"
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(
                    record,
                    Record::Event { fields, .. }
                        if fields.get("event_kind")
                            == Some(&"\"upstream_preflight_failed\"".to_owned())
                ))
                .count(),
            0
        );
        assert!(
            records.iter().any(|record| matches!(
                record,
                Record::SpanClosed { name, fields }
                    if name == "model_update_upstream"
                        && fields.get("operation")
                            == Some(&"\"model_update_upstream\"".to_owned())
                        && fields.get("deployment_id") == Some(&"deployment".to_owned())
                        && fields.get("outcome") == Some(&"\"success\"".to_owned())
            )),
            "{records:#?}"
        );
    }

    #[tokio::test]
    async fn update_rejects_local_deployment_without_withdrawing_its_route() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired.persist_present("model");
        let current = TestCurrent::new(calls);
        let controller = test_controller(desired, current);
        publish_serving_target(&controller);

        assert!(matches!(
            controller
                .update_upstream_model(
                    ModelDeploymentId("deployment".to_owned()),
                    UpstreamModelDesiredConfiguration::default(),
                    false,
                    Default::default(),
                )
                .await,
            Err(ModelLifecycleError::FailedPrecondition)
        ));
        assert_eq!(controller.serving_targets().snapshot().targets.len(), 1);
    }

    #[tokio::test]
    async fn updates_of_a_friends_model_or_to_a_tailcat_address_are_refused_and_send_nothing() {
        let to_provider = UpstreamModelDesiredConfiguration {
            api_key: "key-for-the-provider".to_owned(),
            endpoint: Some(OpenAiCompatibleEndpointConfiguration {
                base_url: "https://elsewhere.test/v1".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let cases = [
            (
                friend_desired_deployment(),
                to_provider,
                UpstreamUpdateRefusal::FriendsModel,
            ),
            (
                friend_desired_deployment(),
                UpstreamModelDesiredConfiguration::default(),
                UpstreamUpdateRefusal::FriendsModel,
            ),
            (
                upstream_desired_deployment(),
                friend_configuration(),
                UpstreamUpdateRefusal::TailcatAddress,
            ),
        ];

        for (deployment, replacement, expected) in cases {
            let desired = TestDesired::new(Arc::new(Mutex::new(Vec::new())));
            desired
                .state
                .lock()
                .expect("desired state")
                .model_deployments
                .push(deployment.clone());
            let verification = ready_verification();
            let controller = friend_controller(desired.clone(), verification.clone());

            for remove_api_key in [false, true] {
                let refused = controller
                    .update_upstream_model(
                        ModelDeploymentId(deployment.model_deployment_id.clone()),
                        replacement.clone(),
                        remove_api_key,
                        Default::default(),
                    )
                    .await;

                assert!(
                    matches!(
                        &refused,
                        Err(ModelLifecycleError::UpstreamUpdateRefused(refusal))
                            if *refusal == expected
                    ),
                    "{refused:?}"
                );
            }
            assert_eq!(verification.requests().len(), 0);
            assert_eq!(
                desired.model_deployments().expect("declared"),
                std::slice::from_ref(&deployment)
            );
        }
    }

    #[tokio::test]
    async fn accepted_upstream_replacement_persistence_failure_withdraws_and_records_reverification()
     {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments
            .push(upstream_desired_deployment());
        let current = TestCurrent::new(calls.clone());
        let controller = test_controller(desired.clone(), current.clone());
        publish_serving_target(&controller);
        calls.lock().expect("calls").clear();
        desired.fail_next(TestFailure::Write);
        let replacement = UpstreamModelDesiredConfiguration {
            api_key: "replacement-key".to_owned(),
            ..Default::default()
        };

        assert!(matches!(
            controller
                .update_upstream_model(
                    ModelDeploymentId("deployment".to_owned()),
                    replacement,
                    false,
                    Default::default(),
                )
                .await,
            Err(ModelLifecycleError::DesiredPersistence(_))
        ));
        assert_eq!(
            crate::model::repository::ModelDeclarationRepository::upstream_input(
                &desired,
                &desired.state.lock().unwrap().model_deployments[0]
            )
            .unwrap()
            .api_key,
            "replacement-key"
        );
        assert_eq!(
            current.snapshot().expect("current state").model_deployments[0]
                .state
                .as_ref()
                .expect("loading state")
                .status,
            ModelDeploymentStatus::Loading as i32
        );
        assert!(controller.serving_targets().snapshot().targets.is_empty());
        assert_eq!(
            calls.lock().expect("calls").as_slice(),
            ["desired update", "current upsert"]
        );
    }

    #[tokio::test]
    async fn an_unknown_upstream_template_reserves_no_deployment_id() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let current = TestCurrent::new(calls.clone());
        let controller = test_controller(desired.clone(), current);
        let configuration = crate::model::repository::public_upstream(
            &upstream_desired_deployment()
                .upstream_desired_configuration
                .unwrap(),
        );

        let result = controller
            .load_upstream_model(
                CreateUpstreamModelDeploymentRequest {
                    upstream_model_template_id: "unknown-template".to_owned(),
                    desired_configuration: Some(configuration),
                },
                ModelDeploymentExposureIntent::Hidden,
                None,
            )
            .await;

        assert!(
            matches!(
                &result,
                Err(ModelLifecycleError::ModelRepository(
                    crate::model::declaration_error::ModelDeclarationError::UpstreamModelTemplateNotFound(
                        template_id
                    )
                )) if template_id == "unknown-template"
            ),
            "{result:?}"
        );
        assert_eq!(desired.reservations(), Vec::<String>::new());
        assert!(
            desired
                .model_deployments()
                .expect("declarations")
                .is_empty()
        );

        // A local creation on the same owner reserves its ID, named after its model.
        controller
            .load_model(
                CatalogModelId("fixture-model".to_owned()),
                "fixture-profile".to_owned(),
                test_placement(),
                crate::test_support::local_model_configuration(),
                ModelDeploymentExposureIntent::Hidden,
                None,
            )
            .await
            .expect("local creation");
        assert_eq!(desired.reservations(), ["fixture-model"]);
    }

    #[tokio::test]
    async fn accepted_load_records_intent_and_emits_mutation_event() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let current = TestCurrent::new(calls);
        let controller = test_controller(desired.clone(), current);

        let (result, records, _) = capture_records_async(|| {
            controller.load_model(
                CatalogModelId("fixture-model".to_owned()),
                "fixture-profile".to_owned(),
                test_placement(),
                crate::test_support::local_model_configuration(),
                ModelDeploymentExposureIntent::Hidden,
                None,
            )
        })
        .await;

        assert_eq!(
            result.expect("accepted load").model_deployment_id,
            "deployment"
        );
        assert_eq!(
            desired
                .model_deployments()
                .expect("manager declarations")
                .iter()
                .map(|deployment| deployment.model_deployment_id.as_str())
                .collect::<Vec<_>>(),
            ["deployment"]
        );
        assert!(records.iter().any(|record| matches!(
            record,
            Record::Event { level, fields }
                if level == "INFO"
                    && fields.get("event_kind") == Some(&"\"model_mutation_accepted\"".to_owned())
                    && fields.get("operation") == Some(&"\"load\"".to_owned())
                    && fields.get("deployment_id") == Some(&"deployment".to_owned())
        )), "{records:#?}");
    }

    #[tokio::test]
    async fn load_and_unload_write_interleavings_have_defined_outcomes() {
        for failure in [TestFailure::Write, TestFailure::Sync] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let desired = TestDesired::new(calls.clone());
            let current = TestCurrent::new(calls.clone());
            desired.fail_next(failure);
            let result = test_controller(desired, current)
                .load_model(
                    CatalogModelId("fixture-model".to_owned()),
                    "fixture-profile".to_owned(),
                    test_placement(),
                    crate::test_support::local_model_configuration(),
                    ModelDeploymentExposureIntent::Hidden,
                    None,
                )
                .await;
            assert_result(failure, result);
            assert_eq!(calls.lock().expect("calls").as_slice(), ["desired load"]);
        }

        for failure in [TestFailure::Current, TestFailure::CurrentUncertain] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let desired = TestDesired::new(calls.clone());
            let current = TestCurrent::new(calls.clone());
            let controller = test_controller(desired, current.clone());
            current.fail_next(failure);
            let result = controller
                .load_model(
                    CatalogModelId("fixture-model".to_owned()),
                    "fixture-profile".to_owned(),
                    test_placement(),
                    crate::test_support::local_model_configuration(),
                    ModelDeploymentExposureIntent::Hidden,
                    None,
                )
                .await;
            assert!(matches!(
                result,
                Err(ModelLifecycleError::OutcomeUncertain(_))
            ));
            assert_eq!(
                calls.lock().expect("calls").as_slice(),
                ["desired load", "current upsert"]
            );
        }
    }

    #[tokio::test]
    async fn retry_completes_load_and_unload_after_current_state_write_failure() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let current = TestCurrent::new(calls.clone());
        let controller = test_controller(desired.clone(), current.clone());
        current.fail_next(TestFailure::Current);

        assert!(matches!(
            controller
                .load_model(
                    CatalogModelId("fixture-model".to_owned()),
                    "fixture-profile".to_owned(),
                    test_placement(),
                    crate::test_support::local_model_configuration(),
                    ModelDeploymentExposureIntent::Hidden,
                    None,
                )
                .await,
            Err(ModelLifecycleError::OutcomeUncertain(_))
        ));
        let loaded = controller
            .load_model(
                CatalogModelId("fixture-model".to_owned()),
                "fixture-profile".to_owned(),
                test_placement(),
                crate::test_support::local_model_configuration(),
                ModelDeploymentExposureIntent::Hidden,
                None,
            )
            .await
            .expect("Load retry");
        assert_eq!(loaded.model_deployment_id, "deployment");
        assert_eq!(
            calls
                .lock()
                .expect("calls")
                .iter()
                .filter(|call| **call == "desired load")
                .count(),
            2
        );

        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        let current = TestCurrent::new(calls.clone());
        let controller = test_controller(desired.clone(), current.clone());
        desired.persist_present("model");
        current
            .upsert(current_deployment("deployment"), None)
            .expect("existing current state");
        current.fail_next(TestFailure::Current);

        assert!(matches!(
            controller
                .unload_model(ModelDeploymentId("deployment".to_owned()))
                .await,
            Err(ModelLifecycleError::OutcomeUncertain(_))
        ));
        let unloaded = controller
            .unload_model(ModelDeploymentId("deployment".to_owned()))
            .await
            .expect("Unload retry");
        assert_eq!(
            ModelDeploymentDesiredState::try_from(unloaded.desired_state),
            Ok(ModelDeploymentDesiredState::Teardown)
        );
        assert_eq!(
            calls
                .lock()
                .expect("calls")
                .iter()
                .filter(|call| **call == "desired unload")
                .count(),
            1
        );
    }

    /// Builds a controller running `target-one`, with a node-local image store when `docker`.
    fn test_controller(desired: TestDesired, current: TestCurrent) -> InferenceController {
        InferenceController::new_with_verification(
            desired,
            current,
            Arc::new(
                crate::model::upstream_verification::ScriptedVerificationHttp::new((0..1_024).map(
                    |_| {
                        Ok(
                            crate::model::upstream_verification::VerificationObservation {
                                status: 204,
                                minimum_retry: None,
                                body: Vec::new(),
                            },
                        )
                    },
                )),
            ),
        )
        .expect("controller")
    }

    #[tokio::test]
    async fn pause_acceptance_projects_pausing_and_persists_current_state() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired.persist_present("model");
        let current = TestCurrent::new(calls.clone());
        current
            .upsert(current_deployment("deployment"), None)
            .expect("current deployment");
        let controller = test_controller(desired.clone(), current.clone());
        calls.lock().expect("calls").clear();

        let paused = controller
            .pause_model(ModelDeploymentId("deployment".to_owned()))
            .await
            .expect("pause acceptance");

        assert_eq!(
            ModelDeploymentDesiredState::try_from(paused.desired_state),
            Ok(ModelDeploymentDesiredState::Paused)
        );
        assert_eq!(
            paused.state.expect("pause state").status,
            dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Pausing as i32
        );
        assert_eq!(
            calls.lock().expect("calls").as_slice(),
            ["desired pause", "current upsert"]
        );
    }

    #[tokio::test]
    async fn pause_with_desired_write_rename_or_sync_fault_withdraws_serving_and_records_intent() {
        for failure in [TestFailure::Write, TestFailure::Rename, TestFailure::Sync] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let desired = TestDesired::new(calls.clone());
            desired.persist_present("model");
            let wakeup = desired.listener();
            let current = TestCurrent::new(calls.clone());
            current
                .upsert(current_deployment("deployment"), None)
                .expect("current deployment");
            let controller = test_controller(desired.clone(), current.clone());
            publish_serving_target(&controller);
            calls.lock().expect("calls").clear();
            desired.fail_next(failure);

            assert_result(
                failure,
                controller
                    .pause_model(ModelDeploymentId("deployment".to_owned()))
                    .await,
            );

            assert_eq!(
                ModelDeploymentDesiredState::try_from(
                    desired
                        .state
                        .lock()
                        .expect("desired state")
                        .model_deployments[0]
                        .desired_state,
                ),
                Ok(ModelDeploymentDesiredState::Paused)
            );
            assert_eq!(
                current.snapshot().expect("current state").model_deployments[0]
                    .state
                    .as_ref()
                    .expect("pause state")
                    .status,
                ModelDeploymentStatus::Pausing as i32
            );
            assert!(controller.serving_targets().snapshot().targets.is_empty());
            assert!(controller.serving_targets().snapshot().targets.is_empty());
            assert_eq!(
                calls.lock().expect("calls").as_slice(),
                ["desired pause", "current upsert"]
            );
            tokio::time::timeout(std::time::Duration::from_secs(1), wakeup.notified())
                .await
                .expect("pause wakes reconciliation after desired persistence fault");
        }
    }

    #[tokio::test]
    async fn pause_current_state_fault_withdraws_serving_then_retry_converges_without_second_mutation()
     {
        for failure in [TestFailure::Current, TestFailure::CurrentUncertain] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let desired = TestDesired::new(calls.clone());
            desired.persist_present("model");
            let wakeup = desired.listener();
            let current = TestCurrent::new(calls.clone());
            current
                .upsert(current_deployment("deployment"), None)
                .expect("current deployment");
            let controller = test_controller(desired.clone(), current.clone());
            publish_serving_target(&controller);
            calls.lock().expect("calls").clear();
            current.fail_next(failure);

            assert!(matches!(
                controller
                    .pause_model(ModelDeploymentId("deployment".to_owned()))
                    .await,
                Err(ModelLifecycleError::OutcomeUncertain(_))
            ));
            assert!(controller.serving_targets().snapshot().targets.is_empty());
            assert!(controller.serving_targets().snapshot().targets.is_empty());
            tokio::time::timeout(std::time::Duration::from_secs(1), wakeup.notified())
                .await
                .expect("pause wakes reconciliation after current-state fault");

            let retried = controller
                .pause_model(ModelDeploymentId("deployment".to_owned()))
                .await
                .expect("pause retry");

            assert_eq!(
                retried.state.expect("retry state").status,
                ModelDeploymentStatus::Pausing as i32
            );
            assert_eq!(
                calls
                    .lock()
                    .expect("calls")
                    .iter()
                    .filter(|call| **call == "desired pause")
                    .count(),
                1
            );
            assert_eq!(
                calls
                    .lock()
                    .expect("calls")
                    .iter()
                    .filter(|call| **call == "current upsert")
                    .count(),
                2
            );
        }
    }

    #[tokio::test]
    async fn list_sanitizes_stale_ready_state_for_paused_and_teardown_intent() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired.persist_present("model");
        let mut teardown = desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments[0]
            .clone();
        teardown.model_deployment_id = "teardown".to_owned();
        teardown.desired_state = ModelDeploymentDesiredState::Teardown as i32;
        {
            let mut deployments = desired.state.lock().expect("desired state");
            deployments.model_deployments[0].desired_state =
                ModelDeploymentDesiredState::Paused as i32;
            deployments.model_deployments.push(teardown);
        }
        let current = TestCurrent::new(calls);
        let mut ready = current_deployment("deployment");
        ready.state.as_mut().expect("state").status = ModelDeploymentStatus::Ready as i32;
        current.upsert(ready, None).expect("paused stale state");
        let mut teardown_ready = current_deployment("teardown");
        teardown_ready.state.as_mut().expect("state").status = ModelDeploymentStatus::Ready as i32;
        current
            .upsert(teardown_ready, None)
            .expect("teardown stale state");
        let controller = test_controller(desired.clone(), current.clone());
        // The hosting node's evidence is current, so each retained record stands for it.
        let records = current
            .snapshot()
            .expect("retained records")
            .model_deployments;
        let deployments = desired
            .model_deployments()
            .expect("declarations")
            .iter()
            .zip(records)
            .map(|(declaration, record)| {
                controller
                    .inner
                    .project_deployment(declaration, record.state.expect("retained state"))
                    .expect("safe projection")
            })
            .collect::<Vec<_>>();

        assert_eq!(
            deployments[0].state.as_ref().expect("paused state").status,
            ModelDeploymentStatus::Pausing as i32
        );
        assert_eq!(
            deployments[1]
                .state
                .as_ref()
                .expect("teardown state")
                .status,
            ModelDeploymentStatus::Unloading as i32
        );
    }

    fn publish_serving_target(controller: &InferenceController) {
        controller
            .inner
            .serving_targets_publisher
            .publish(vec![ServingTarget::Node(node_target_for_test(
                "deployment",
                &"b".repeat(64),
            ))]);
    }

    #[tokio::test]
    async fn pause_accepts_present_deployments_from_loading_failed_or_unavailable() {
        for lifecycle in [
            dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Loading,
            dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Failed,
            dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Unavailable,
        ] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let desired = TestDesired::new(calls.clone());
            desired.persist_present("model");
            let current = TestCurrent::new(calls.clone());
            current
                .upsert(current_deployment("deployment"), None)
                .expect("current deployment");
            let revision =
                current.snapshot().expect("current state").model_deployments[0].record_revision;
            let mut previous = current.snapshot().expect("current state").model_deployments[0]
                .state
                .clone()
                .expect("loading state");
            previous.status = lifecycle as i32;
            previous.status_message = "current lifecycle".to_owned();
            current
                .upsert(
                    dotcore_proto::dotcore::model::v1::CurrentModelDeployment {
                        model_deployment_id: "deployment".to_owned(),
                        reconciled_lifecycle_generation: None,
                        record_revision: 0,
                        recovery_barrier: None,
                        state: Some(previous),
                        workload_process: ModelWorkloadProcess::Unspecified as i32,
                    },
                    Some(revision),
                )
                .expect("current lifecycle");
            let controller = test_controller(desired, current);
            calls.lock().expect("calls").clear();

            let paused = controller
                .pause_model(ModelDeploymentId("deployment".to_owned()))
                .await
                .expect("pause acceptance");
            assert_eq!(
                paused.state.expect("pause state").status,
                dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Pausing as i32
            );
        }
    }

    #[tokio::test]
    async fn repeated_pause_and_resume_are_projection_only_no_ops() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired.persist_present("model");
        let current = TestCurrent::new(calls.clone());
        current
            .upsert(current_deployment("deployment"), None)
            .expect("current deployment");
        let controller = test_controller(desired.clone(), current.clone());
        controller
            .pause_model(ModelDeploymentId("deployment".to_owned()))
            .await
            .expect("pause acceptance");
        let revision =
            current.snapshot().expect("current state").model_deployments[0].record_revision;
        let previous = current.snapshot().expect("current state").model_deployments[0]
            .state
            .clone()
            .expect("pausing state");
        let mut paused = pausing_state(Some(&previous));
        paused.status = dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Paused as i32;
        paused.status_message = "paused".to_owned();
        current
            .upsert(
                dotcore_proto::dotcore::model::v1::CurrentModelDeployment {
                    model_deployment_id: "deployment".to_owned(),
                    reconciled_lifecycle_generation: None,
                    record_revision: 0,
                    recovery_barrier: None,
                    state: Some(paused),
                    workload_process: ModelWorkloadProcess::Unspecified as i32,
                },
                Some(revision),
            )
            .expect("paused observation");
        calls.lock().expect("calls").clear();

        let repeated_pause = controller
            .pause_model(ModelDeploymentId("deployment".to_owned()))
            .await
            .expect("idempotent pause");
        assert_eq!(
            repeated_pause
                .state
                .as_ref()
                .expect("paused state")
                .status_message,
            "paused"
        );
        assert!(calls.lock().expect("calls").is_empty());

        let resumed = controller
            .resume_model(ModelDeploymentId("deployment".to_owned()))
            .await
            .expect("resume acceptance");
        assert_eq!(
            resumed.state.expect("resume state").status,
            dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Loading as i32
        );
        let calls_after_resume = calls.lock().expect("calls").clone();
        let repeated_resume = controller
            .resume_model(ModelDeploymentId("deployment".to_owned()))
            .await
            .expect("idempotent resume");
        assert_eq!(
            repeated_resume.state.expect("loading state").status,
            dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Loading as i32
        );
        assert_eq!(calls.lock().expect("calls").as_slice(), calls_after_resume);
    }

    #[tokio::test]
    async fn resume_desired_persistence_fault_records_loading_before_returning_the_original_error()
    {
        for failure in [TestFailure::Write, TestFailure::Rename, TestFailure::Sync] {
            for lifecycle in [
                ModelDeploymentStatus::Pausing,
                ModelDeploymentStatus::Paused,
            ] {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let desired = TestDesired::new(calls.clone());
                desired.persist_present("model");
                desired
                    .state
                    .lock()
                    .expect("desired state")
                    .model_deployments[0]
                    .desired_state = ModelDeploymentDesiredState::Paused as i32;
                let wakeup = desired.listener();
                let current = TestCurrent::new(calls.clone());
                let mut paused = current_deployment("deployment");
                paused.state.as_mut().expect("paused state").status = lifecycle as i32;
                paused.state.as_mut().expect("paused state").status_message = "paused".to_owned();
                current.upsert(paused, None).expect("paused current state");
                let controller = test_controller(desired.clone(), current.clone());
                calls.lock().expect("calls").clear();
                desired.fail_next(failure);

                assert_result(
                    failure,
                    controller
                        .resume_model(ModelDeploymentId("deployment".to_owned()))
                        .await,
                );
                let loading =
                    current.snapshot().expect("current state").model_deployments[0].clone();
                assert_eq!(
                    ModelDeploymentDesiredState::try_from(
                        desired
                            .state
                            .lock()
                            .expect("desired state")
                            .model_deployments[0]
                            .desired_state,
                    ),
                    Ok(ModelDeploymentDesiredState::Present)
                );
                assert_eq!(
                    loading.state.as_ref().expect("loading state").status,
                    ModelDeploymentStatus::Loading as i32
                );
                assert_eq!(loading.record_revision, 2);
                tokio::time::timeout(std::time::Duration::from_secs(1), wakeup.notified())
                    .await
                    .expect("Resume wakes reconciliation after desired persistence fault");

                let retried = controller
                    .resume_model(ModelDeploymentId("deployment".to_owned()))
                    .await
                    .expect("Resume retry");
                assert_eq!(retried.state, loading.state);
                assert_eq!(
                    current.snapshot().expect("current state").model_deployments[0],
                    loading
                );
                assert_eq!(
                    calls.lock().expect("calls").as_slice(),
                    ["desired resume", "current upsert"]
                );
            }
        }
    }

    #[tokio::test]
    async fn resume_current_state_fault_retries_stale_paused_lifecycle_without_repeating_desired_mutation()
     {
        for failure in [TestFailure::Current, TestFailure::CurrentUncertain] {
            for lifecycle in [
                ModelDeploymentStatus::Pausing,
                ModelDeploymentStatus::Paused,
            ] {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let desired = TestDesired::new(calls.clone());
                desired.persist_present("model");
                desired
                    .state
                    .lock()
                    .expect("desired state")
                    .model_deployments[0]
                    .desired_state = ModelDeploymentDesiredState::Paused as i32;
                let wakeup = desired.listener();
                let current = TestCurrent::new(calls.clone());
                let mut paused = current_deployment("deployment");
                paused.state.as_mut().expect("paused state").status = lifecycle as i32;
                paused.state.as_mut().expect("paused state").status_message = "paused".to_owned();
                current
                    .upsert(paused.clone(), None)
                    .expect("paused current state");
                let paused =
                    current.snapshot().expect("current state").model_deployments[0].clone();
                let controller = test_controller(desired.clone(), current.clone());
                calls.lock().expect("calls").clear();
                current.fail_next(failure);

                assert!(matches!(
                    controller
                        .resume_model(ModelDeploymentId("deployment".to_owned()))
                        .await,
                    Err(ModelLifecycleError::OutcomeUncertain(_))
                ));
                assert_eq!(
                    current.snapshot().expect("current state").model_deployments[0],
                    paused
                );
                tokio::time::timeout(std::time::Duration::from_secs(1), wakeup.notified())
                    .await
                    .expect("Resume wakes reconciliation after current-state persistence fault");

                let retried = controller
                    .resume_model(ModelDeploymentId("deployment".to_owned()))
                    .await
                    .expect("Resume retry");
                assert_eq!(
                    retried.state.expect("loading state").status,
                    ModelDeploymentStatus::Loading as i32
                );
                let repaired =
                    current.snapshot().expect("current state").model_deployments[0].clone();
                assert_eq!(repaired.record_revision, 2);
                assert_eq!(
                    repaired.state.as_ref().expect("repaired state").status,
                    ModelDeploymentStatus::Loading as i32
                );
                tokio::time::timeout(std::time::Duration::from_secs(1), wakeup.notified())
                    .await
                    .expect("Resume retry wakes reconciliation after repairing stale paused state");
                assert_eq!(
                    calls
                        .lock()
                        .expect("calls")
                        .iter()
                        .filter(|call| **call == "desired resume")
                        .count(),
                    1
                );
                assert_eq!(
                    calls
                        .lock()
                        .expect("calls")
                        .iter()
                        .filter(|call| **call == "current upsert")
                        .count(),
                    2
                );
            }
        }
    }

    #[tokio::test]
    async fn resume_is_an_exact_no_op_for_healthy_present_deployment() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired.persist_present("model");
        let current = TestCurrent::new(calls.clone());
        let mut ready = current_deployment("deployment");
        ready.state.as_mut().expect("ready state").status = ModelDeploymentStatus::Ready as i32;
        ready.state.as_mut().expect("ready state").status_message = "ready".to_owned();
        current
            .upsert(ready.clone(), None)
            .expect("ready current state");
        let ready = current.snapshot().expect("current state").model_deployments[0].clone();
        let controller = test_controller(desired, current.clone());
        calls.lock().expect("calls").clear();

        let resumed = controller
            .resume_model(ModelDeploymentId("deployment".to_owned()))
            .await
            .expect("healthy Resume no-op");

        assert_eq!(resumed.state, ready.state);
        assert_eq!(
            current.snapshot().expect("current state").model_deployments[0],
            ready
        );
        assert!(calls.lock().expect("calls").is_empty());
    }

    #[tokio::test]
    async fn pause_and_resume_reject_teardown_without_mutation() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired.persist_present("model");
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments[0]
            .desired_state = ModelDeploymentDesiredState::Teardown as i32;
        let current = TestCurrent::new(calls.clone());
        current
            .upsert(current_deployment("deployment"), None)
            .expect("current deployment");
        let controller = test_controller(desired, current);
        calls.lock().expect("calls").clear();

        assert!(matches!(
            controller
                .pause_model(ModelDeploymentId("deployment".to_owned()))
                .await,
            Err(ModelLifecycleError::FailedPrecondition)
        ));
        assert!(matches!(
            controller
                .resume_model(ModelDeploymentId("deployment".to_owned()))
                .await,
            Err(ModelLifecycleError::FailedPrecondition)
        ));
        assert!(calls.lock().expect("calls").is_empty());
    }

    #[tokio::test]
    async fn unload_records_its_intent_over_a_status_accepted_during_its_desired_write() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired.persist_present("model");
        let current = TestCurrent::new(calls.clone());
        current
            .upsert(current_deployment("deployment"), None)
            .expect("loading record");
        let controller = test_controller(desired.clone(), current.clone());
        let reporter = current.clone();
        desired.before_next_unload(move || {
            let mut ready = current_deployment("deployment");
            if let Some(state) = ready.state.as_mut() {
                state.status = ModelDeploymentStatus::Ready as i32;
            }
            reporter
                .upsert(ready, Some(1))
                .expect("status accepted during the desired unload");
        });

        let unloaded = controller
            .unload_model(ModelDeploymentId("deployment".to_owned()))
            .await
            .expect("unload over a concurrent status");

        assert_eq!(
            unloaded.state.expect("unload state").status,
            ModelDeploymentStatus::Unloading as i32
        );
        let record = current
            .snapshot()
            .expect("current state")
            .model_deployments
            .into_iter()
            .find(|record| record.model_deployment_id == "deployment")
            .expect("unloading record");
        assert_eq!(record.record_revision, 3);
        assert_eq!(
            record.state.expect("recorded state").status,
            ModelDeploymentStatus::Unloading as i32
        );
    }

    #[tokio::test]
    async fn unload_from_paused_transitions_directly_to_teardown() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let desired = TestDesired::new(calls.clone());
        desired.persist_present("model");
        desired
            .state
            .lock()
            .expect("desired state")
            .model_deployments[0]
            .desired_state = ModelDeploymentDesiredState::Paused as i32;
        let current = TestCurrent::new(calls.clone());
        current
            .upsert(current_deployment("deployment"), None)
            .expect("current deployment");
        let controller = test_controller(desired, current);
        calls.lock().expect("calls").clear();

        let unloaded = controller
            .unload_model(ModelDeploymentId("deployment".to_owned()))
            .await
            .expect("unload from paused");
        assert_eq!(
            ModelDeploymentDesiredState::try_from(unloaded.desired_state),
            Ok(ModelDeploymentDesiredState::Teardown)
        );
        assert_eq!(
            unloaded.state.expect("unload state").status,
            dotcore_proto::dotcore::model::v1::ModelDeploymentStatus::Unloading as i32
        );
    }

    /// Declares `deployment` with a route named `route_name` that serves it.
    fn declare_routed(
        desired: &TestDesired,
        deployment: ModelDeploymentDeclaration,
        route_name: &str,
    ) {
        let mut state = desired.state.lock().expect("desired state");
        state.inference_routes.push(InferenceRoute {
            name: route_name.to_owned(),
            fallback_groups: vec![FallbackGroup {
                model_deployment_ids: vec![deployment.model_deployment_id.clone()],
                ..Default::default()
            }],
            ..Default::default()
        });
        state.model_deployments.push(deployment);
    }

    /// The IDs of the declared model deployments.
    fn declared_ids(desired: &TestDesired) -> Vec<String> {
        desired
            .model_deployments()
            .expect("declared")
            .into_iter()
            .map(|deployment| deployment.model_deployment_id)
            .collect()
    }

    /// The route name a check proposes, when the share isn't added yet.
    fn proposed_route_name(checked: &SharedModelCheck) -> Option<&str> {
        match checked {
            SharedModelCheck::Addable {
                proposed_route_name,
            } => Some(proposed_route_name),
            SharedModelCheck::AlreadyAdded(_) => None,
        }
    }

    /// The model ID and route name a check answers for a share already added.
    fn already_added(checked: &SharedModelCheck) -> Option<(&str, Option<&str>)> {
        match checked {
            SharedModelCheck::Addable { .. } => None,
            SharedModelCheck::AlreadyAdded(added) => Some((
                added.deployment.model_deployment_id.as_str(),
                added.route_name.as_deref(),
            )),
        }
    }

    fn ready_verification() -> Arc<ScriptedVerificationHttp> {
        Arc::new(ScriptedVerificationHttp::new([Ok(
            VerificationObservation {
                status: 200,
                minimum_retry: None,
                body: share_listing("ready"),
            },
        )]))
    }

    /// A controller whose tunnel to the friend's sharing site is connected.
    fn friend_controller(
        desired: TestDesired,
        verification: Arc<ScriptedVerificationHttp>,
    ) -> InferenceController {
        let transport = FakeTunnelReach::default();
        transport.set(
            FRIEND_ADDRESS,
            FakeTunnel::Connected("http://127.0.0.1:9/v1".parse().expect("tunnel URL")),
        );
        friend_controller_on(desired, verification, transport)
    }

    /// A controller reaching the friend's sharing site through `transport`.
    fn friend_controller_on(
        desired: TestDesired,
        verification: Arc<ScriptedVerificationHttp>,
        transport: FakeTunnelReach,
    ) -> InferenceController {
        InferenceController::new_with_upstream(
            desired,
            TestCurrent::new(Arc::new(Mutex::new(Vec::new()))),
            verification,
            UpstreamReach::new(Arc::new(transport)),
            Arc::new(SystemClock),
        )
        .expect("controller")
    }

    /// The upstream request of the friend's model fixture.
    fn friend_request() -> CreateUpstreamModelDeploymentRequest {
        CreateUpstreamModelDeploymentRequest {
            upstream_model_template_id: "openai-compatible".to_owned(),
            desired_configuration: Some(friend_configuration()),
        }
    }
}
