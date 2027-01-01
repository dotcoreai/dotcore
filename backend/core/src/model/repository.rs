//! The model owner's declaration repository: the port through which it accepts and changes model
//! deployment declarations, and its implementation over the site.
//!
//! Mutating operations read the shared site transaction, apply the model-owned rules, and write
//! the accepted declaration back to the site. Lifecycle generations are reserved durably before
//! the site accepts the intent they number.

use std::{collections::BTreeSet, sync::Arc};

use dotcore_proto::dotcore::{
    catalog::v1::ModelParallelShape,
    deployment::v1::ExactPlacement,
    inference::v1::InferenceRoute,
    model::v1::{
        ModelDeploymentDeclaration, ModelDeploymentDesiredState,
        ModelDeploymentLifecycleTransition, ModelDeploymentSnapshot,
        ResolvedLocalModelDeploymentSnapshot, UpstreamModelDesiredConfiguration,
        model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
    },
    model::v1::{
        OpenAiCompatibleEndpointConfiguration, StoredUpstreamConfiguration, StoredUpstreamEndpoint,
    },
    site::manager::v1::{ModelSecrets, UpstreamCredentials},
};
use dotcore_site::{
    repository::{
        DeploymentTeardownIdentity, ModelSiteSnapshot, ModelUnloadAcceptanceError,
        ScopedSiteMutationError, SiteRepository, SiteRepositoryError,
    },
    store::FileCurrentState,
};
use tokio::sync::Notify;

use super::{
    declaration_error::ModelDeclarationError, domain::ModelDeploymentExposureIntent,
    lifecycle::ModelLifecycleError, realizer::ModelRealizationInput,
};
use crate::route_manager::{RouteRepositoryError, expose_deployment};

/// Manager-owned model declaration acceptance and mutation authority.
///
/// Implementations persist accepted declarations in the authoritative site. Node-local
/// reconciliation receives only [`ModelRealizationInput`] and cannot call these methods.
pub(crate) trait ModelDeclarationRepository: ModelRealizationInput {
    fn private_values(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<ModelSecrets, SiteRepositoryError>;

    fn upstream_input(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<UpstreamModelDesiredConfiguration, SiteRepositoryError> {
        let config = declaration
            .upstream_desired_configuration
            .as_ref()
            .ok_or(SiteRepositoryError::Unavailable)?;
        let mut input = public_upstream(config);
        if config.has_api_key {
            let credentials = self
                .private_values(declaration)?
                .upstream
                .filter(|c| c.revision == config.credential_revision)
                .ok_or(SiteRepositoryError::Unavailable)?;
            input.api_key = credentials
                .api_key
                .ok_or(SiteRepositoryError::Unavailable)?;
            if let Some(endpoint) = &mut input.endpoint {
                endpoint.tailcat_address = credentials.tailcat_address.unwrap_or_default();
            }
        }
        Ok(input)
    }

    /// Runs `read` with every declared deployment ID while holding the declaration guard, so no
    /// declaration mutation can interleave with it.
    fn with_declared_deployment_ids(
        &self,
        read: &mut DeclaredDeploymentIds<'_>,
    ) -> Result<(), ModelLifecycleError>;

    /// The site's inference routes.
    fn inference_routes(&self) -> Result<Vec<InferenceRoute>, ModelDeclarationError>;

    /// Reserves a new deployment ID named after the first of `names` that gives one; a
    /// reserved ID is never reused, even when the creation then fails.
    fn reserve_deployment_id(&self, names: &[&str]) -> Result<String, ModelDeclarationError>;

    /// Accepts a local deployment of the resolved `snapshot` on `placement` under its reserved ID.
    fn accept_local(
        &self,
        deployment_id: String,
        placement: &ExactPlacement,
        snapshot: (ResolvedLocalModelDeploymentSnapshot, ModelSecrets),
        exposure: &ModelDeploymentExposureIntent,
        name: Option<&str>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError>;

    /// Accepts an upstream deployment of `snapshot` under its reserved ID, with its private
    /// endpoint `configuration`.
    fn accept_upstream(
        &self,
        deployment_id: String,
        snapshot: ModelDeploymentSnapshot,
        configuration: Option<&UpstreamModelDesiredConfiguration>,
        exposure: &ModelDeploymentExposureIntent,
        name: Option<&str>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError>;

    fn update_metadata(
        &self,
        deployment_id: &str,
        patch: &dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError>;

    /// Saves `configuration` as an upstream deployment's complete private configuration.
    fn update_upstream_model(
        &self,
        deployment_id: &str,
        configuration: &UpstreamModelDesiredConfiguration,
        confirmed_open_routes: &std::collections::HashMap<String, u64>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError>;

    fn unload_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError>;

    fn pause_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError>;

    fn resume_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError>;

    /// Removes a deployment whose teardown is finalized only while its declaration still matches
    /// that exact teardown; no path removes a deployment by identity alone.
    fn finalize_teardown(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<(), ModelDeclarationError>;
}

/// Receives every deployment ID declared by the complete authoritative intent.
pub(crate) type DeclaredDeploymentIds<'a> =
    dyn FnMut(&BTreeSet<String>) -> Result<(), ModelLifecycleError> + 'a;

/// The model declaration repository over the authoritative site, reserving each deployment's
/// lifecycle generations in the owner's current state.
#[derive(Clone)]
pub struct SiteModelDeclarationRepository {
    site: SiteRepository,
    open_site: bool,
    lifecycle: FileCurrentState,
}

impl SiteModelDeclarationRepository {
    /// Creates the repository over the site, reserving lifecycle generations in the owner's
    /// current state.
    pub(crate) fn new(site: SiteRepository, lifecycle: FileCurrentState) -> Self {
        Self {
            site,
            lifecycle,
            open_site: false,
        }
    }

    pub(crate) fn with_site_access(mut self, open_site: bool) -> Self {
        self.open_site = open_site;
        self
    }

    pub(crate) fn snapshot(&self) -> Result<ModelSiteSnapshot, SiteRepositoryError> {
        self.site.model_snapshot()
    }

    fn reserve_initial_generation(
        &self,
        deployment_id: &str,
    ) -> Result<u64, ModelDeclarationError> {
        self.lifecycle
            .reserve_lifecycle_generation(
                dotcore_domain::deployment::DeploymentOwner::Model,
                deployment_id,
            )
            .map(|record| record.generation_high_water)
            .map_err(|error| ModelDeclarationError::LifecycleState(error.into()))
    }

    fn transition_model(
        &self,
        deployment_id: &str,
        target: ModelDeploymentDesiredState,
        operation: &'static str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let current = self.declared_deployment(deployment_id)?;
        if current.desired_state() == target {
            return Ok(current);
        }
        let generation = self.reserve_next_generation(&current)?;
        self.site
            .mutate_model_deployments(|transaction| {
                transition_desired_state(
                    transaction.deployments,
                    deployment_id,
                    target,
                    operation,
                    generation,
                )
            })
            .map_err(scoped_error)
    }

    fn declared_deployment(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        self.snapshot()?
            .deployments
            .into_iter()
            .find(|deployment| deployment.model_deployment_id == deployment_id)
            .ok_or_else(|| ModelDeclarationError::DeploymentNotFound(deployment_id.to_owned()))
    }

    /// Reserves the next lifecycle generation from the durable high-water, which stays above
    /// every generation ever reserved even when its site write later failed.
    fn reserve_next_generation(
        &self,
        current: &ModelDeploymentDeclaration,
    ) -> Result<u64, ModelDeclarationError> {
        self.lifecycle
            .reserve_lifecycle_generation(
                dotcore_domain::deployment::DeploymentOwner::Model,
                &current.model_deployment_id,
            )
            .map(|record| record.generation_high_water)
            .map_err(|error| ModelDeclarationError::LifecycleState(error.into()))
    }

    /// Writes a new deployment with the route its exposure asks for, in one site mutation.
    fn accept_exposed(
        &self,
        deployment: ModelDeploymentDeclaration,
        private: Option<ModelSecrets>,
        exposure: &ModelDeploymentExposureIntent,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        self.site
            .accept_model_deployment_exposure(deployment.clone(), private, |transaction| {
                match exposure {
                    ModelDeploymentExposureIntent::Direct {
                        route_name,
                        allow_anonymous,
                        confirm_anonymous_upstream,
                    } => expose_deployment(
                        transaction,
                        route_name.clone(),
                        deployment.model_deployment_id.clone(),
                        self.open_site,
                        *allow_anonymous,
                        *confirm_anonymous_upstream,
                    ),
                    ModelDeploymentExposureIntent::Hidden => Ok(()),
                }
            })
            .map_err(exposure_error)?;
        Ok(deployment)
    }
}

impl ModelDeclarationRepository for SiteModelDeclarationRepository {
    fn private_values(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<ModelSecrets, SiteRepositoryError> {
        Ok(self.site.model_secrets(declaration)?.unwrap_or_default())
    }

    fn inference_routes(&self) -> Result<Vec<InferenceRoute>, ModelDeclarationError> {
        self.site
            .snapshot()
            .map(|site| site.inference_routes)
            .map_err(ModelDeclarationError::Site)
    }

    fn with_declared_deployment_ids(
        &self,
        read: &mut DeclaredDeploymentIds<'_>,
    ) -> Result<(), ModelLifecycleError> {
        self.site
            .with_model_deployments(|deployments| {
                read(
                    &deployments
                        .iter()
                        .map(|deployment| deployment.model_deployment_id.clone())
                        .collect(),
                )
            })
            .map_err(ModelLifecycleError::SiteRepository)?
    }

    /// Reserves a new deployment ID named after the first of `names` that gives one; a
    /// reserved ID is never reused, even when the creation then fails.
    fn reserve_deployment_id(&self, names: &[&str]) -> Result<String, ModelDeclarationError> {
        Ok(self.site.reserve_deployment_id(names)?)
    }

    /// Accepts a local deployment of the resolved `snapshot` on `placement` under its reserved ID:
    /// it gets its first lifecycle generation, its display name and its exposure route.
    fn accept_local(
        &self,
        deployment_id: String,
        placement: &ExactPlacement,
        snapshot: (ResolvedLocalModelDeploymentSnapshot, ModelSecrets),
        exposure: &ModelDeploymentExposureIntent,
        name: Option<&str>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let (snapshot, mut private) = snapshot;
        let private = (private != ModelSecrets::default()).then(|| {
            private.deployment_id = deployment_id.clone();
            private
        });
        let lifecycle_generation = self.reserve_initial_generation(&deployment_id)?;
        let deployment = ModelDeploymentDeclaration {
            model_deployment_id: deployment_id,
            model_deployment_name: dotcore_domain::deployment::name::normalize_or_default(
                name,
                &snapshot.model_display_name,
            )
            .map_err(ModelDeclarationError::InvalidName)?,
            placement: Some(placement.clone()),
            requested_parallel_shape: ModelParallelShape::One as i32,
            snapshot: Some(ModelDeploymentSnapshot {
                source: Some(ModelDeploymentSnapshotSource::Local(snapshot)),
            }),
            desired_state: ModelDeploymentDesiredState::Present as i32,
            lifecycle_generation,
            lifecycle_transition: ModelDeploymentLifecycleTransition::Create as i32,
            ..Default::default()
        };
        self.accept_exposed(deployment, private, exposure)
    }

    /// Accepts an upstream deployment of `snapshot` under its reserved ID, with its private
    /// endpoint `configuration`.
    fn accept_upstream(
        &self,
        deployment_id: String,
        snapshot: ModelDeploymentSnapshot,
        configuration: Option<&UpstreamModelDesiredConfiguration>,
        exposure: &ModelDeploymentExposureIntent,
        name: Option<&str>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let (configuration, private) = upstream_parts(
            &deployment_id,
            configuration.ok_or(ModelDeclarationError::InvalidState(
                "missing upstream configuration",
            ))?,
            None,
        )?;
        let lifecycle_generation = self.reserve_initial_generation(&deployment_id)?;
        let deployment = ModelDeploymentDeclaration {
            model_deployment_id: deployment_id,
            model_deployment_name: dotcore_domain::deployment::name::normalize_or_default(
                name,
                "Upstream model",
            )
            .map_err(ModelDeclarationError::InvalidName)?,
            placement: None,
            requested_parallel_shape: ModelParallelShape::Unspecified as i32,
            snapshot: Some(snapshot),
            desired_state: ModelDeploymentDesiredState::Present as i32,
            upstream_desired_configuration: Some(configuration),
            lifecycle_generation,
            lifecycle_transition: ModelDeploymentLifecycleTransition::Create as i32,
            lifecycle_recovery_required: false,
            node_resolved_launch_identities: Vec::new(),
        };
        self.accept_exposed(deployment, private, exposure)
    }

    fn update_upstream_model(
        &self,
        deployment_id: &str,
        configuration: &UpstreamModelDesiredConfiguration,
        confirmed_open_routes: &std::collections::HashMap<String, u64>,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let current = self.declared_deployment(deployment_id)?;
        let generation = self.reserve_next_generation(&current)?;
        let previous = self.private_values(&current)?;
        let (stored, private) =
            upstream_parts(deployment_id, configuration, Some((&current, &previous)))?;
        self.site
            .mutate_model_configuration(Some((deployment_id, private)), |transaction| {
                let deployment = transaction
                    .deployments
                    .iter_mut()
                    .find(|deployment| deployment.model_deployment_id == deployment_id)
                    .ok_or_else(|| {
                        ModelDeclarationError::DeploymentNotFound(deployment_id.to_owned())
                    })?;
                if !matches!(
                    deployment
                        .snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.source.as_ref()),
                    Some(ModelDeploymentSnapshotSource::Upstream(_))
                ) {
                    return Err(ModelDeclarationError::NotUpstreamDeployment(
                        deployment_id.to_owned(),
                    ));
                }
                for route in transaction.routes {
                    if route.enabled
                        && (self.open_site || route.allow_anonymous)
                        && route.fallback_groups.iter().any(|group| {
                            group
                                .model_deployment_ids
                                .iter()
                                .any(|id| id == deployment_id)
                        })
                        && confirmed_open_routes.get(&route.inference_route_id)
                            != Some(&route.generation)
                    {
                        return Err(ModelDeclarationError::ExposureRoute(
                            RouteRepositoryError::AnonymousConfirmationRequired,
                        ));
                    }
                }
                deployment.lifecycle_generation = generation;
                deployment.upstream_desired_configuration = Some(stored);
                Ok(deployment.clone())
            })
            .map_err(scoped_error)
    }

    fn update_metadata(
        &self,
        deployment_id: &str,
        patch: &dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        self.site
            .mutate_model_deployment_metadata(|transaction| {
                let deployment = transaction
                    .deployments
                    .iter_mut()
                    .find(|deployment| deployment.model_deployment_id == deployment_id)
                    .ok_or_else(|| {
                        ModelDeclarationError::DeploymentNotFound(deployment_id.to_owned())
                    })?;
                if deployment.desired_state() == ModelDeploymentDesiredState::Teardown {
                    return Err(ModelDeclarationError::InvalidTransition {
                        deployment_id: deployment_id.to_owned(),
                        operation: "update metadata",
                    });
                }
                deployment.model_deployment_name = patch.display_name().to_owned();
                Ok(deployment.clone())
            })
            .map_err(scoped_error)
    }

    /// Accepts teardown intent for one deployment. A deployment already in teardown is returned
    /// unchanged, so repeated unloads never allocate a generation or rewrite the site. Route and
    /// application blockers are rejected before a generation is reserved.
    fn unload_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        let current = self.declared_deployment(deployment_id)?;
        if current.desired_state() == ModelDeploymentDesiredState::Teardown {
            return Ok(current);
        }
        self.site
            .check_model_deployment_unload(deployment_id)
            .map_err(unload_acceptance_error)?;
        let generation = self.reserve_next_generation(&current)?;
        self.site
            .accept_model_deployment_unload(deployment_id, generation)
            .map_err(unload_acceptance_error)
    }

    fn pause_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        self.transition_model(deployment_id, ModelDeploymentDesiredState::Paused, "pause")
    }

    fn resume_model(
        &self,
        deployment_id: &str,
    ) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
        self.transition_model(
            deployment_id,
            ModelDeploymentDesiredState::Present,
            "resume",
        )
    }

    /// Removes a deployment whose teardown is finalized, but only while its declaration still
    /// matches the exact teardown identity, generation, and placement node; the removal is then
    /// made durable and only then is its lifecycle record pruned. An already-removed deployment
    /// only has any earlier failed site write flushed, and a declaration that no longer matches
    /// is left untouched.
    fn finalize_teardown(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<(), ModelDeclarationError> {
        let teardown = DeploymentTeardownIdentity::of_model(declaration);
        self.site
            .with_deployment_teardowns(|teardowns| {
                if !teardowns.remove_teardown(&teardown)
                    && teardowns.model_deployment(teardown.deployment_id).is_some()
                {
                    return Err(ModelDeclarationError::TeardownMismatch(
                        teardown.deployment_id.to_owned(),
                    ));
                }
                teardowns
                    .make_durable()
                    .map_err(ModelDeclarationError::Site)?;
                self.lifecycle
                    .prune_lifecycle_records(
                        dotcore_domain::deployment::DeploymentOwner::Model,
                        &BTreeSet::from([teardown.deployment_id]),
                    )
                    .map_err(|error| ModelDeclarationError::LifecycleState(error.into()))
            })
            .map_err(ModelDeclarationError::Site)?
    }
}

impl ModelRealizationInput for SiteModelDeclarationRepository {
    fn assignment(
        &self,
        declaration: &ModelDeploymentDeclaration,
    ) -> Result<dotcore_proto::dotcore::model::private::v1::ModelAssignment, SiteRepositoryError>
    {
        let private = self.private_values(declaration)?;
        Ok(
            dotcore_proto::dotcore::model::private::v1::ModelAssignment {
                declaration: Some(declaration.clone()),
                launch_inputs: private.launch_inputs,
                redaction: private.parameters,
            },
        )
    }

    fn declaration_snapshot(&self) -> Result<ModelSiteSnapshot, SiteRepositoryError> {
        self.snapshot()
    }

    fn model_deployments(&self) -> Result<Vec<ModelDeploymentDeclaration>, SiteRepositoryError> {
        Ok(self.snapshot()?.deployments)
    }

    fn register_change_listener(&self) -> Arc<Notify> {
        self.site.register_change_listener()
    }
}

pub(crate) fn upstream_parts(
    deployment_id: &str,
    input: &UpstreamModelDesiredConfiguration,
    previous: Option<(&ModelDeploymentDeclaration, &ModelSecrets)>,
) -> Result<(StoredUpstreamConfiguration, Option<ModelSecrets>), ModelDeclarationError> {
    let endpoint = input.endpoint.as_ref();
    let tailcat_address = endpoint
        .map(|e| e.tailcat_address.clone())
        .filter(|a| !a.is_empty());
    let api_key = (!input.api_key.is_empty()).then(|| input.api_key.clone());
    let unchanged = previous.and_then(|(deployment, private)| {
        let stored = deployment.upstream_desired_configuration.as_ref()?;
        let old = private.upstream.as_ref();
        (old.and_then(|c| c.api_key.as_ref()) == api_key.as_ref()
            && old.and_then(|c| c.tailcat_address.as_ref()) == tailcat_address.as_ref())
        .then(|| stored.credential_revision.clone())
    });
    let revision = if let Some(revision) = unchanged {
        revision
    } else {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|source| {
            SiteRepositoryError::InvalidSite(
                anyhow::Error::new(source).context("allocate upstream credential revision"),
            )
        })?;
        hex::encode(nonce)
    };
    let stored = StoredUpstreamConfiguration {
        upstream_model_id: input.upstream_model_id.clone(),
        credential_revision: revision.clone(),
        has_api_key: api_key.is_some(),
        input_capabilities: input.input_capabilities,
        boundary: input.boundary.clone(),
        endpoint: endpoint.map(|e| StoredUpstreamEndpoint {
            base_url: e.base_url.clone(),
            allow_insecure_http: e.allow_insecure_http,
            shared: tailcat_address.is_some(),
        }),
    };
    let private = (api_key.is_some() || tailcat_address.is_some()).then(|| ModelSecrets {
        deployment_id: deployment_id.to_owned(),
        upstream: Some(UpstreamCredentials {
            revision,
            api_key,
            tailcat_address,
        }),
        ..Default::default()
    });
    Ok((stored, private))
}

pub(super) fn public_upstream(
    stored: &StoredUpstreamConfiguration,
) -> UpstreamModelDesiredConfiguration {
    UpstreamModelDesiredConfiguration {
        upstream_model_id: stored.upstream_model_id.clone(),
        api_key: String::new(),
        input_capabilities: stored.input_capabilities,
        boundary: stored.boundary.clone(),
        endpoint: stored
            .endpoint
            .as_ref()
            .map(|e| OpenAiCompatibleEndpointConfiguration {
                base_url: e.base_url.clone(),
                allow_insecure_http: e.allow_insecure_http,
                tailcat_address: String::new(),
            }),
    }
}

fn scoped_error(error: ScopedSiteMutationError<ModelDeclarationError>) -> ModelDeclarationError {
    match error {
        ScopedSiteMutationError::Owner(error) => error,
        ScopedSiteMutationError::Repository(error) => ModelDeclarationError::Site(error),
    }
}

fn exposure_error(error: ScopedSiteMutationError<RouteRepositoryError>) -> ModelDeclarationError {
    match error {
        ScopedSiteMutationError::Owner(error) => ModelDeclarationError::ExposureRoute(error),
        ScopedSiteMutationError::Repository(SiteRepositoryError::InvalidSite(error)) => {
            ModelDeclarationError::ExposureConflict(error)
        }
        ScopedSiteMutationError::Repository(error) => ModelDeclarationError::Site(error),
    }
}

fn unload_acceptance_error(error: ModelUnloadAcceptanceError) -> ModelDeclarationError {
    match error {
        ModelUnloadAcceptanceError::Site(error) => ModelDeclarationError::Site(error),
        ModelUnloadAcceptanceError::DeploymentNotFound(id) => {
            ModelDeclarationError::DeploymentNotFound(id)
        }
        ModelUnloadAcceptanceError::SharedRouteReferences(names) => {
            ModelDeclarationError::SharedRouteReferences(names)
        }
        ModelUnloadAcceptanceError::ApplicationRouteReferences(references) => {
            ModelDeclarationError::ApplicationRouteReferences(references)
        }
    }
}

fn transition_desired_state(
    deployments: &mut [ModelDeploymentDeclaration],
    deployment_id: &str,
    target: ModelDeploymentDesiredState,
    operation: &'static str,
    reserved_generation: u64,
) -> Result<ModelDeploymentDeclaration, ModelDeclarationError> {
    let deployment = deployments
        .iter_mut()
        .find(|deployment| deployment.model_deployment_id == deployment_id)
        .ok_or_else(|| ModelDeclarationError::DeploymentNotFound(deployment_id.to_owned()))?;
    let current =
        ModelDeploymentDesiredState::try_from(deployment.desired_state).map_err(|_| {
            ModelDeclarationError::InvalidState("deployment has an invalid desired state")
        })?;
    match (operation, current, target) {
        ("pause", ModelDeploymentDesiredState::Present, ModelDeploymentDesiredState::Paused)
        | ("resume", ModelDeploymentDesiredState::Paused, ModelDeploymentDesiredState::Present) => {
            if reserved_generation <= deployment.lifecycle_generation {
                return Err(ModelDeclarationError::InvalidState(
                    "reserved lifecycle generation does not advance accepted intent",
                ));
            }
            deployment.lifecycle_generation = reserved_generation;
            deployment.lifecycle_transition = match operation {
                "pause" => ModelDeploymentLifecycleTransition::Pause as i32,
                "resume" => ModelDeploymentLifecycleTransition::Resume as i32,
                _ => unreachable!("validated lifecycle operation"),
            };
            deployment.lifecycle_recovery_required = false;
            deployment.desired_state = target as i32;
        }
        (_, current, target) if current == target => {}
        _ => {
            return Err(ModelDeclarationError::InvalidTransition {
                deployment_id: deployment_id.to_owned(),
                operation,
            });
        }
    }
    Ok(deployment.clone())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, sync::Arc};

    use dotcore_proto::dotcore::{
        application::v1::{
            ApplicationDeploymentDeclaration, ApplicationDeploymentDesiredState,
            ResolvedApplicationDeploymentSnapshot,
        },
        catalog::v1::OciPlatform,
        deployment::v1::ExactPlacement,
        inference::v1::{FallbackGroup, FallbackGroupSelection, InferenceRoute},
        model::{
            private::v1::ModelAssignment,
            v1::{
                ModelDeploymentDeclaration, ModelDeploymentDesiredState,
                ModelDeploymentLifecycleTransition,
                model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
            },
        },
    };
    use dotcore_site::{
        persistence::SiteStorageError,
        repository::{
            ModelUnloadAcceptanceError, SiteRepository, SiteRepositoryError, SiteWriteFault,
        },
        store::FileCurrentState,
        view::fencing::NodeViewProjection,
    };
    use prost::Message;

    use super::{
        ModelDeclarationError, ModelDeclarationRepository, SiteModelDeclarationRepository,
        transition_desired_state, unload_acceptance_error,
    };
    use crate::model::{
        ModelTeardownApplicationRouteBlocker,
        domain::ModelDeploymentExposureIntent,
        test_support::{
            PlanningFixture, engine_values, fixture_catalog_with_upstream_template,
            fixture_target_capabilities, owner_state, test_directory, two_node_target_capabilities,
            upstream_request,
        },
    };

    #[test]
    fn revision_tracks_only_the_credential_not_the_request_or_global_site_version() {
        use dotcore_proto::dotcore::model::v1::{
            OpenAiCompatibleEndpointConfiguration, UpstreamModelDesiredConfiguration,
        };
        let mut input = UpstreamModelDesiredConfiguration {
            api_key: "share-token".into(),
            endpoint: Some(OpenAiCompatibleEndpointConfiguration {
                tailcat_address: "private-address-one".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (stored, record) = super::upstream_parts("friend", &input, None).unwrap();
        let record = record.unwrap();
        let mut declaration = crate::model::test_support::valid_upstream_desired_deployment();
        declaration.model_deployment_id = "friend".into();
        declaration.upstream_desired_configuration = Some(stored.clone());
        let replace = |input: &UpstreamModelDesiredConfiguration| {
            super::upstream_parts("friend", input, Some((&declaration, &record))).unwrap()
        };
        input.upstream_model_id = "another-model".into();
        let (unchanged, retained) = replace(&input);
        assert_eq!(unchanged.credential_revision, stored.credential_revision);
        assert_eq!(retained.as_ref(), Some(&record));
        input.endpoint.as_mut().unwrap().tailcat_address = "private-address-two".into();
        let (replacement, new_record) = replace(&input);
        assert_ne!(replacement.credential_revision, stored.credential_revision);
        let credentials = new_record.unwrap().upstream.unwrap();
        assert_eq!(credentials.revision, replacement.credential_revision);
        assert_eq!(
            credentials.tailcat_address.as_deref(),
            Some("private-address-two")
        );
        assert_eq!(credentials.api_key.as_deref(), Some("share-token"));
    }

    #[test]
    fn unload_acceptance_error_preserves_application_route_blockers() {
        let blockers = vec![ModelTeardownApplicationRouteBlocker {
            application_deployment_id: "application-one".to_owned(),
            application_deployment_name: "Open WebUI".to_owned(),
            inference_route_id: "route-one".to_owned(),
            inference_route_name: "Gemma route".to_owned(),
        }];

        let error = unload_acceptance_error(
            ModelUnloadAcceptanceError::ApplicationRouteReferences(blockers.clone()),
        );

        assert!(matches!(
            error,
            ModelDeclarationError::ApplicationRouteReferences(actual)
                if actual == blockers
        ));
    }

    #[test]
    fn pause_and_resume_repository_transitions_are_legal_and_idempotent() {
        let mut recovery = deployment(ModelDeploymentDesiredState::Present);
        recovery.lifecycle_recovery_required = true;
        let mut deployments = vec![recovery];
        let paused = transition_desired_state(
            &mut deployments,
            "deployment",
            ModelDeploymentDesiredState::Paused,
            "pause",
            2,
        )
        .expect("pause");
        assert_eq!(
            paused.desired_state,
            ModelDeploymentDesiredState::Paused as i32
        );
        assert_eq!(paused.lifecycle_generation, 2);
        assert!(!paused.lifecycle_recovery_required);
        assert_eq!(
            paused.lifecycle_transition,
            ModelDeploymentLifecycleTransition::Pause as i32
        );
        let repeated_pause = transition_desired_state(
            &mut deployments,
            "deployment",
            ModelDeploymentDesiredState::Paused,
            "pause",
            3,
        )
        .expect("idempotent pause");
        assert_eq!(repeated_pause, paused);
        let resumed = transition_desired_state(
            &mut deployments,
            "deployment",
            ModelDeploymentDesiredState::Present,
            "resume",
            3,
        )
        .expect("resume");
        assert_eq!(
            resumed.desired_state,
            ModelDeploymentDesiredState::Present as i32
        );
        assert_eq!(resumed.lifecycle_generation, 3);
        assert!(!resumed.lifecycle_recovery_required);
        assert_eq!(
            resumed.lifecycle_transition,
            ModelDeploymentLifecycleTransition::Resume as i32
        );
    }

    #[test]
    fn teardown_finalization_removes_only_the_exact_durable_teardown() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let catalog = Arc::new(crate::test_support::upstream_template_catalog());
        let planning = PlanningFixture::new(
            site.clone(),
            catalog,
            fixture_target_capabilities(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );
        let repository = &planning.repository;
        let created = planning
            .create_upstream(
                &upstream_request("endpoint.example"),
                &ModelDeploymentExposureIntent::Hidden,
                None,
            )
            .expect("accepted upstream deployment");
        let teardown = repository
            .unload_model(&created.model_deployment_id)
            .expect("accepted teardown");
        let accepted_bytes = fs::read(&site_path).expect("accepted site.yaml");
        let mut other_generation = teardown.clone();
        other_generation.lifecycle_generation += 1;
        let mut other_node = teardown.clone();
        other_node.placement = Some(dotcore_proto::dotcore::deployment::v1::ExactPlacement {
            site_node_id: "worker-one".to_owned(),
            execution_target_id: "target-one".to_owned(),
        });

        for mismatched in [&created, &other_generation, &other_node] {
            assert!(matches!(
                repository.finalize_teardown(mismatched),
                Err(ModelDeclarationError::TeardownMismatch(id))
                    if id == created.model_deployment_id
            ));
        }
        assert_eq!(
            fs::read(&site_path).expect("unchanged site.yaml"),
            accepted_bytes
        );
        assert_eq!(
            site.snapshot().expect("unchanged site").model_deployments,
            std::slice::from_ref(&teardown)
        );

        repository
            .finalize_teardown(&teardown)
            .expect("exact teardown finalization");
        let finalized_bytes = fs::read(&site_path).expect("finalized site.yaml");
        repository
            .finalize_teardown(&teardown)
            .expect("repeated finalization of an absent teardown");

        assert!(
            site.snapshot()
                .expect("finalized site")
                .model_deployments
                .is_empty()
        );
        assert!(
            SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
                .expect("restarted site")
                .snapshot()
                .expect("restarted site snapshot")
                .model_deployments
                .is_empty()
        );
        assert_eq!(
            fs::read(&site_path).expect("clean site.yaml"),
            finalized_bytes
        );
        assert!(!site.is_dirty());
    }

    #[test]
    fn recovered_resume_projects_without_authorization_after_later_transitions_fail() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/two-node-site");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("two-node site fixture");
        let current = FileCurrentState::open(&site_path, "two-node-fixture-site")
            .expect("manager current state");
        let catalog = Arc::new(fixture_catalog_with_upstream_template());
        let initial_site =
            SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
                .expect("initial site");
        let initial = PlanningFixture::new(
            initial_site.clone(),
            Arc::clone(&catalog),
            two_node_target_capabilities(),
            current.clone(),
            crate::test_support::test_secret_generator(),
        );
        let created = initial
            .create(
                "fixture-model",
                "fixture-profile",
                &dotcore_proto::dotcore::deployment::v1::ExactPlacement {
                    site_node_id: "worker-node".to_owned(),
                    execution_target_id: "worker-target".to_owned(),
                },
                &dotcore_proto::dotcore::model::v1::LocalModelDeploymentConfiguration {
                    model_artifact_binding_id: "fixture-artifact".to_owned(),
                    engine_parameter_values: Some(engine_values(30_000)),
                    ..Default::default()
                },
                &ModelDeploymentExposureIntent::Hidden,
                None,
                &crate::capacity::NodeWorkloads::new(),
            )
            .expect("accepted node deployment");
        initial
            .repository
            .pause_model(&created.model_deployment_id)
            .expect("accepted pause");
        let resumed = initial
            .repository
            .resume_model(&created.model_deployment_id)
            .expect("durable Resume");
        assert_eq!(resumed.lifecycle_generation, 3);
        drop(initial);
        drop(initial_site);

        let failing_site = SiteRepository::load_with_mutation_failure_for_test(&site_path)
            .expect("failure-injected site");
        let failing = SiteModelDeclarationRepository::new(failing_site, current.clone());
        assert!(failing.pause_model(&created.model_deployment_id).is_err());
        assert!(failing.resume_model(&created.model_deployment_id).is_err());
        drop(failing);
        drop(current);

        let reopened = FileCurrentState::open(&site_path, "two-node-fixture-site")
            .expect("manager current state after restart");
        let recovered =
            SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
                .expect("Site after restart")
                .snapshot()
                .expect("recovered site");
        let projection = NodeViewProjection::for_site_node(&recovered, "worker-node")
            .expect("recovered Resume projects");
        let encoded = ModelAssignment {
            declaration: Some(resumed.clone()),
            ..Default::default()
        }
        .encode_to_vec();

        assert_eq!(
            projection.model_deployments(),
            std::slice::from_ref(&resumed)
        );
        assert_eq!(
            resumed.lifecycle_transition,
            ModelDeploymentLifecycleTransition::Resume as i32
        );
        assert_eq!(
            reopened
                .lifecycle_high_water(
                    dotcore_domain::deployment::DeploymentOwner::Model,
                    &created.model_deployment_id
                )
                .expect("lifecycle high-water"),
            Some(5)
        );
        assert_eq!(
            ModelAssignment::decode(encoded.as_slice()).expect("assignment codec"),
            ModelAssignment {
                declaration: Some(resumed),
                ..Default::default()
            }
        );
        assert_eq!(
            encoded,
            ModelAssignment {
                declaration: projection.model_deployments().first().cloned(),
                ..Default::default()
            }
            .encode_to_vec()
        );
    }

    #[test]
    fn unload_allocates_teardown_above_burned_high_water_and_repeats_idempotently() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let current =
            FileCurrentState::open(&site_path, "fixture-site").expect("manager current state");
        let catalog = Arc::new(crate::test_support::upstream_template_catalog());
        let initial_site =
            SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
                .expect("initial site");
        let created = PlanningFixture::new(
            initial_site.clone(),
            Arc::clone(&catalog),
            fixture_target_capabilities(),
            current.clone(),
            crate::test_support::test_secret_generator(),
        )
        .create_upstream(
            &upstream_request("endpoint.example"),
            &ModelDeploymentExposureIntent::Hidden,
            None,
        )
        .expect("accepted deployment");
        drop(initial_site);

        let failing_site = SiteRepository::load_with_mutation_failure_for_test(&site_path)
            .expect("failure-injected site");
        assert!(matches!(
            SiteModelDeclarationRepository::new(failing_site.clone(), current.clone(),)
                .pause_model(&created.model_deployment_id),
            Err(ModelDeclarationError::Site(SiteRepositoryError::Storage(
                SiteStorageError::Storage(_)
            )))
        ));
        drop(failing_site);
        drop(current);
        assert_eq!(
            lifecycle_high_water(&site_path, &created.model_deployment_id),
            2
        );

        let reopened = FileCurrentState::open(&site_path, "fixture-site")
            .expect("manager current state after restart");
        let restarted_site =
            SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
                .expect("Site after restart");
        assert_eq!(
            restarted_site
                .snapshot()
                .expect("recovered site")
                .model_deployments[0]
                .lifecycle_generation,
            1
        );
        let restarted = SiteModelDeclarationRepository::new(restarted_site, reopened);
        let teardown = restarted
            .unload_model(&created.model_deployment_id)
            .expect("accepted teardown");

        assert_eq!(teardown.lifecycle_generation, 3);
        assert_eq!(
            teardown.lifecycle_transition,
            ModelDeploymentLifecycleTransition::Teardown as i32
        );
        assert_eq!(
            lifecycle_high_water(&site_path, &created.model_deployment_id),
            3
        );
        let site_bytes = fs::read(&site_path).expect("Site after teardown");

        let repeated = restarted
            .unload_model(&created.model_deployment_id)
            .expect("repeated teardown");

        assert_eq!(repeated, teardown);
        assert_eq!(fs::read(&site_path).expect("Site after repeat"), site_bytes);
        assert_eq!(
            lifecycle_high_water(&site_path, &created.model_deployment_id),
            3
        );
    }

    #[test]
    fn route_blocked_unload_rejects_without_reserving_a_generation_or_writing_state() {
        for blocker in [
            UnloadBlocker::SharedRoute,
            UnloadBlocker::ApplicationBinding,
        ] {
            let directory = test_directory();
            let site_path = directory.path().join("site.yaml");
            let fixture_root =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
            fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
            let current =
                FileCurrentState::open(&site_path, "fixture-site").expect("manager current state");
            let catalog = Arc::new(crate::test_support::upstream_template_catalog());
            let site =
                SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
                    .expect("Site");
            let planning = PlanningFixture::new(
                site.clone(),
                catalog,
                fixture_target_capabilities(),
                current.clone(),
                crate::test_support::test_secret_generator(),
            );
            let repository = &planning.repository;
            let created = planning
                .create_upstream(
                    &upstream_request("endpoint.example"),
                    &ModelDeploymentExposureIntent::Direct {
                        route_name: "sole-route".to_owned(),
                        allow_anonymous: false,
                        confirm_anonymous_upstream: false,
                    },
                    None,
                )
                .expect("accepted deployment");
            let deployment_id = created.model_deployment_id.clone();
            blocker.install(&planning, &site, &deployment_id);
            let site_before = fs::read(&site_path).expect("Site before unload");
            let state_path = site_path.with_file_name("state.pb");
            let state_before = fs::read(&state_path).expect("state before unload");
            let high_water_before = lifecycle_high_water(&site_path, &deployment_id);

            let result = repository.unload_model(&deployment_id);

            match (blocker, &result) {
                (
                    UnloadBlocker::SharedRoute,
                    Err(ModelDeclarationError::SharedRouteReferences(names)),
                ) => assert_eq!(names, &["shared-route"]),
                (
                    UnloadBlocker::ApplicationBinding,
                    Err(ModelDeclarationError::ApplicationRouteReferences(blockers)),
                ) => assert_eq!(
                    blockers,
                    &[ModelTeardownApplicationRouteBlocker {
                        application_deployment_id: "application-one".to_owned(),
                        application_deployment_name: "Bound application".to_owned(),
                        inference_route_id: blockers[0].inference_route_id.clone(),
                        inference_route_name: "sole-route".to_owned(),
                    }]
                ),
                (blocker, other) => panic!("{blocker:?} unload returned {other:?}"),
            }
            assert_eq!(
                lifecycle_high_water(&site_path, &deployment_id),
                high_water_before
            );
            assert_eq!(
                fs::read(&state_path).expect("state after unload"),
                state_before
            );
            assert_eq!(
                fs::read(&site_path).expect("Site after unload"),
                site_before
            );
        }
    }

    #[test]
    fn durable_teardown_finalization_prunes_the_lifecycle_record_without_identity_reuse() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site");
        fs::copy(fixture_root.join("site.yaml"), &site_path).expect("simulated site fixture");
        let current =
            FileCurrentState::open(&site_path, "fixture-site").expect("manager current state");
        let catalog = Arc::new(crate::test_support::upstream_template_catalog());
        let (site, faults) =
            SiteRepository::load_with_write_faults_for_test(&site_path).expect("Site");
        let planning = PlanningFixture::new(
            site.clone(),
            Arc::clone(&catalog),
            fixture_target_capabilities(),
            current.clone(),
            crate::test_support::test_secret_generator(),
        );
        let repository = &planning.repository;
        let created = planning
            .create_upstream(
                &upstream_request("endpoint.example"),
                &ModelDeploymentExposureIntent::Hidden,
                None,
            )
            .expect("accepted deployment");
        let deployment_id = created.model_deployment_id.clone();
        repository.pause_model(&deployment_id).expect("pause");
        let teardown = repository.unload_model(&deployment_id).expect("teardown");
        assert_eq!(teardown.lifecycle_generation, 3);

        faults.push(SiteWriteFault::Storage);
        assert!(matches!(
            repository.finalize_teardown(&teardown),
            Err(ModelDeclarationError::Site(SiteRepositoryError::Storage(
                SiteStorageError::Storage(_)
            )))
        ));
        assert_eq!(lifecycle_high_water(&site_path, &deployment_id), 3);

        repository
            .finalize_teardown(&teardown)
            .expect("durable teardown finalization");

        assert!(!site.is_dirty());
        assert_eq!(
            current
                .lifecycle_high_water(
                    dotcore_domain::deployment::DeploymentOwner::Model,
                    &deployment_id
                )
                .expect("pruned high-water"),
            None
        );
        for operation in [
            SiteModelDeclarationRepository::pause_model,
            SiteModelDeclarationRepository::resume_model,
            SiteModelDeclarationRepository::unload_model,
        ] {
            assert!(matches!(
                operation(repository, &deployment_id),
                Err(ModelDeclarationError::DeploymentNotFound(id)) if id == deployment_id
            ));
        }
        let replacement = planning
            .create_upstream(
                &upstream_request("endpoint.example"),
                &ModelDeploymentExposureIntent::Hidden,
                None,
            )
            .expect("replacement deployment");
        assert_ne!(replacement.model_deployment_id, deployment_id);
        drop((planning, site, current));

        let restarted = FileCurrentState::open_at_startup(
            &site_path,
            &crate::test_support::site_declaration_rules(),
        )
        .expect("restart resynchronizes declared deployments only");
        assert_eq!(
            restarted
                .lifecycle_high_water(
                    dotcore_domain::deployment::DeploymentOwner::Model,
                    &deployment_id
                )
                .expect("pruned high-water after restart"),
            None
        );
        assert_eq!(
            restarted
                .lifecycle_high_water(
                    dotcore_domain::deployment::DeploymentOwner::Model,
                    &replacement.model_deployment_id
                )
                .expect("replacement high-water"),
            Some(1)
        );
        let restarted_site =
            SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
                .expect("Site after restart");
        assert_ne!(
            restarted_site
                .reserve_deployment_id(&["fixture-model"])
                .expect("next identity"),
            deployment_id
        );
    }

    #[test]
    fn upstream_load_accepts_duplicate_provider_model_ids_for_distinct_deployments() {
        let directory = test_directory();
        let site_path = directory.path().join("site.yaml");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/simulated-site/site.yaml"),
            &site_path,
        )
        .expect("simulated site fixture");
        let site = SiteRepository::load(&site_path, crate::test_support::site_declaration_rules())
            .expect("validated simulated site");
        let catalog = Arc::new(crate::test_support::upstream_template_catalog());
        let planning = PlanningFixture::new(
            site.clone(),
            catalog,
            fixture_target_capabilities(),
            owner_state(&site_path),
            crate::test_support::test_secret_generator(),
        );
        let first = planning
            .create_upstream(
                &upstream_request("endpoint-one.example"),
                &ModelDeploymentExposureIntent::Hidden,
                None,
            )
            .expect("first upstream model deployment");
        let second = planning
            .create_upstream(
                &upstream_request("endpoint-two.example"),
                &ModelDeploymentExposureIntent::Hidden,
                None,
            )
            .expect("second upstream model deployment");
        let snapshot = site.snapshot().expect("updated site authority");

        assert_ne!(first.model_deployment_id, second.model_deployment_id);
        assert_eq!(
            first
                .upstream_desired_configuration
                .as_ref()
                .expect("first configuration")
                .upstream_model_id,
            "shared-provider-model"
        );
        assert_eq!(
            second
                .upstream_desired_configuration
                .as_ref()
                .expect("second configuration")
                .upstream_model_id,
            "shared-provider-model"
        );
        assert!(matches!(
            first.snapshot.as_ref().and_then(|snapshot| snapshot.source.as_ref()),
            Some(ModelDeploymentSnapshotSource::Upstream(upstream))
                if upstream.upstream_model_template.is_some()
        ));
        assert_eq!(
            snapshot
                .inference_routes
                .iter()
                .filter(|route| route.fallback_groups.iter().any(|group| {
                    group.model_deployment_ids.iter().any(|id| {
                        id == &first.model_deployment_id || id == &second.model_deployment_id
                    })
                }))
                .count(),
            0
        );
    }

    #[test]
    fn teardown_never_reverses_or_accepts_pause_resume() {
        let mut deployments = vec![deployment(ModelDeploymentDesiredState::Teardown)];
        for (target, operation) in [
            (ModelDeploymentDesiredState::Paused, "pause"),
            (ModelDeploymentDesiredState::Present, "resume"),
        ] {
            assert!(matches!(
                transition_desired_state(&mut deployments, "deployment", target, operation, 2),
                Err(ModelDeclarationError::InvalidTransition { .. })
            ));
        }
        assert_eq!(
            deployments[0].desired_state,
            ModelDeploymentDesiredState::Teardown as i32
        );
    }

    fn deployment(desired_state: ModelDeploymentDesiredState) -> ModelDeploymentDeclaration {
        ModelDeploymentDeclaration {
            model_deployment_id: "deployment".to_owned(),
            desired_state: desired_state as i32,
            lifecycle_generation: 1,
            lifecycle_transition: ModelDeploymentLifecycleTransition::Create as i32,
            lifecycle_recovery_required: false,
            ..Default::default()
        }
    }

    /// Route dependency that must block a model deployment's unload.
    #[derive(Clone, Copy, Debug)]
    enum UnloadBlocker {
        SharedRoute,

        ApplicationBinding,
    }

    impl UnloadBlocker {
        /// Adds the blocker around a deployment already exposed through its own sole-member route.
        fn install(self, planning: &PlanningFixture, site: &SiteRepository, deployment_id: &str) {
            let sole_route_id = site
                .snapshot()
                .expect("Site with exposure route")
                .inference_routes
                .into_iter()
                .find(|route| route.name == "sole-route")
                .expect("sole-member exposure route")
                .inference_route_id;
            match self {
                Self::SharedRoute => {
                    let other = planning
                        .create_upstream(
                            &upstream_request("other.example"),
                            &ModelDeploymentExposureIntent::Hidden,
                            None,
                        )
                        .expect("second deployment");
                    site.mutate_inference_routes(|transaction| {
                        transaction.routes.push(InferenceRoute {
                            inference_route_id: "route-shared".to_owned(),
                            name: "shared-route".to_owned(),
                            enabled: true,
                            fallback_groups: vec![FallbackGroup {
                                selection: FallbackGroupSelection::RoundRobin as i32,
                                model_deployment_ids: vec![
                                    deployment_id.to_owned(),
                                    other.model_deployment_id,
                                ],
                            }],
                            generation: 1,
                            ..Default::default()
                        });
                        Ok::<(), std::convert::Infallible>(())
                    })
                    .expect("shared route");
                }
                Self::ApplicationBinding => {
                    let placement = ExactPlacement {
                        site_node_id: "fixture-node".to_owned(),
                        execution_target_id: "fixture-application-target".to_owned(),
                    };
                    site.mutate_application_deployments(|deployments| {
                        deployments.push(ApplicationDeploymentDeclaration {
                            lifecycle_generation: 1,
                            application_deployment_id: "application-one".to_owned(),
                            application_deployment_name: "Bound application".to_owned(),
                            placement: Some(placement.clone()),
                            snapshot: Some(ResolvedApplicationDeploymentSnapshot {
                                placement: Some(placement),
                                platform: Some(OciPlatform {
                                    operating_system: "linux".to_owned(),
                                    architecture: "amd64".to_owned(),
                                    variant: None,
                                }),
                                ..Default::default()
                            }),
                            desired_state: ApplicationDeploymentDesiredState::Present as i32,
                            inference_route_id: Some(sole_route_id),
                            ..Default::default()
                        });
                        Ok::<(), std::convert::Infallible>(())
                    })
                    .expect("route-bound application");
                }
            }
        }
    }

    fn lifecycle_high_water(site_path: &Path, deployment_id: &str) -> u64 {
        use prost::Message as _;

        let state_path = site_path.with_file_name("state.pb");
        dotcore_proto::dotcore::site::store::v1::SiteCurrentState::decode(
            fs::read(state_path).expect("retained state").as_slice(),
        )
        .expect("decoded state")
        .manager_model_lifecycle_records
        .into_iter()
        .find(|record| record.deployment_id == deployment_id)
        .expect("lifecycle record")
        .generation_high_water
    }
}
