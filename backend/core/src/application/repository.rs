//! Owner-facing repositories for application declarations and current deployment state.

use std::collections::{BTreeMap, BTreeSet};

use dotcore_catalog::{
    OciArtifactPolicy, typed_parameters::canonical_value_text, valid_configuration_value,
    valid_environment_variable, validate_application_with_policy,
};
use dotcore_domain::{
    deployment::{
        artifact::validate_retained_launch_identity,
        launch_pin::{PinSource, RetainedArtifact, pin_source},
    },
    valid_id,
};
use dotcore_proto::dotcore::{
    application::private::v1::{ApplicationRedactionValue, ApplicationSecretAttachment},
    application::v1::{
        ApplicationConfigurationAttachment, ApplicationDeploymentDeclaration,
        ApplicationDeploymentDesiredState, ApplicationLifecycleState, ApplicationReadinessState,
        ApplicationServiceLifecycleState, ApplicationStorageAttachment,
        CurrentApplicationDeployment, ResolvedApplicationDeploymentSnapshot,
        ResolvedApplicationServiceSelection,
    },
    catalog::v1::{
        ApplicationSecretForm, StoragePlacement, application_configuration_binding,
        application_secret_binding,
    },
    site::manager::v1::ApplicationSecrets,
    site::store::v1::SiteCurrentState,
};
use dotcore_site::{
    repository::{
        ApplicationSiteSnapshot, ScopedSiteMutationError, SiteRepository, SiteRepositoryError,
    },
    store::{
        CurrentStateStore, RecordMutation, StoreError, StoredCurrentState, remove_record,
        reserve_lifecycle_generation, upsert_record,
    },
};

use super::{
    binding::{configuration_binding_enabled, enabled_parameters, secret_binding_enabled},
    published_port::valid_published_port,
    secret_form::is_bcrypt_hash,
};
use crate::access::application_key_deployment_id;

/// An isolated read view of apps-controller declarations.
#[derive(Clone, Debug, PartialEq)]
pub struct ApplicationDeclarationSnapshot {
    pub site_id: String,
    pub storage_revision: u64,
    pub deployments: Vec<ApplicationDeploymentDeclaration>,
}

/// An isolated read view of apps-controller current records.
#[derive(Clone, Debug, PartialEq)]
pub struct CurrentApplicationSnapshot {
    pub site_id: String,
    pub storage_revision: u64,
    pub deployments: Vec<CurrentApplicationDeployment>,
}

/// Revisions assigned by one successful repository mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApplicationRepositoryMutation {
    pub storage_revision: u64,
    pub record_revision: u64,
}

impl From<RecordMutation> for ApplicationRepositoryMutation {
    fn from(mutation: RecordMutation) -> Self {
        Self {
            storage_revision: mutation.storage_revision,
            record_revision: mutation.record_revision,
        }
    }
}

/// Apps-controller declaration persistence port.
///
/// Lifecycle transitions take a generation reserved through [`ApplicationLifecycleGenerations`]
/// and accept it only when it advances the declaration, so accepted intent never reuses a
/// generation.
pub(crate) trait ApplicationDeclarationRepository: Send + Sync {
    fn private_values(
        &self,
        declaration: &ApplicationDeploymentDeclaration,
    ) -> Result<ApplicationSecrets, ApplicationRepositoryError>;

    #[cfg(test)]
    fn upsert(
        &self,
        deployment: ApplicationDeploymentDeclaration,
        expected: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError> {
        self.upsert_private(deployment, ApplicationSecrets::default(), expected)
    }

    fn snapshot(&self) -> Result<ApplicationDeclarationSnapshot, ApplicationRepositoryError>;

    /// Durably reserves a never-reused identity for a new deployment of `application_id`. A
    /// reserved identity is burned even when the deployment is never accepted.
    fn reserve_deployment_id(
        &self,
        application_id: &str,
    ) -> Result<String, ApplicationRepositoryError>;

    fn upsert_private(
        &self,
        deployment: ApplicationDeploymentDeclaration,
        private: ApplicationSecrets,
        expected_storage_revision: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError>;

    /// Retains the deployment and its canonical name with `TEARDOWN` intent at the reserved
    /// lifecycle generation.
    fn remove(
        &self,
        deployment_id: &str,
        expected_storage_revision: u64,
        reserved_generation: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError>;

    fn pause(
        &self,
        deployment_id: &str,
        expected_storage_revision: u64,
        reserved_generation: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError>;

    fn resume(
        &self,
        deployment_id: &str,
        expected_storage_revision: u64,
        reserved_generation: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError>;

    fn update_metadata(
        &self,
        deployment_id: &str,
        patch: &dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
        expected_storage_revision: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError>;

    fn declaration_snapshot(&self) -> Result<ApplicationSiteSnapshot, ApplicationRepositoryError>;

    /// Runs `read` with every declared deployment ID while holding the declaration guard, so no
    /// declaration mutation or node status acceptance can interleave with it. `read` may take the
    /// current-state lock but never the declaration guard.
    fn with_declared_deployment_ids(
        &self,
        read: &mut dyn FnMut(&BTreeSet<String>),
    ) -> Result<(), ApplicationRepositoryError>;
}

/// Apps-controller lifecycle generation allocator backed by durable manager records.
///
/// A reserved generation is burned even when the site write accepting it later fails, so no
/// generation is ever issued twice for one deployment.
pub(crate) trait ApplicationLifecycleGenerations: Send + Sync {
    fn reserve_lifecycle_generation(
        &self,
        deployment_id: &str,
    ) -> Result<u64, ApplicationRepositoryError>;
}

/// Apps-controller current-state persistence port.
pub trait CurrentApplicationRepository: Send + Sync {
    fn snapshot(&self) -> Result<CurrentApplicationSnapshot, ApplicationRepositoryError>;

    fn upsert(
        &self,
        deployment: CurrentApplicationDeployment,
        expected_record_revision: Option<u64>,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError>;

    fn remove(
        &self,
        deployment_id: &str,
        expected_record_revision: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError>;
}

/// Every site store and node store serves the application records it holds; each mutation
/// validates them before the store commits it.
impl<S: CurrentStateStore> CurrentApplicationRepository for S {
    fn snapshot(&self) -> Result<CurrentApplicationSnapshot, ApplicationRepositoryError> {
        self.read(current_snapshot)?
    }

    fn upsert(
        &self,
        deployment: CurrentApplicationDeployment,
        expected_record_revision: Option<u64>,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError> {
        self.transact(|state| {
            let mutation = upsert_current(state, deployment, expected_record_revision)?;
            validate_current_records(state)?;
            Ok(mutation)
        })
    }

    fn remove(
        &self,
        deployment_id: &str,
        expected_record_revision: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError> {
        self.transact(|state| {
            let mutation = remove_current(state, deployment_id, expected_record_revision)?;
            validate_current_records(state)?;
            Ok(mutation)
        })
    }
}

/// The site store's durable manager lifecycle records allocate application generations.
impl<S: CurrentStateStore<State = SiteCurrentState>> ApplicationLifecycleGenerations for S {
    fn reserve_lifecycle_generation(
        &self,
        deployment_id: &str,
    ) -> Result<u64, ApplicationRepositoryError> {
        self.transact(|state| {
            reserve_lifecycle_generation(
                state,
                dotcore_domain::deployment::DeploymentOwner::Application,
                deployment_id,
            )
            .map(|record| record.generation_high_water)
            .map_err(ApplicationRepositoryError::from)
        })
    }
}

impl ApplicationDeclarationRepository for SiteRepository {
    fn private_values(
        &self,
        declaration: &ApplicationDeploymentDeclaration,
    ) -> Result<ApplicationSecrets, ApplicationRepositoryError> {
        Ok(self
            .application_secrets(declaration)
            .map_err(site_repository_error)?
            .unwrap_or_default())
    }

    fn snapshot(&self) -> Result<ApplicationDeclarationSnapshot, ApplicationRepositoryError> {
        let snapshot = self.application_snapshot().map_err(site_repository_error)?;
        validate_declarations(&snapshot.deployments)?;
        Ok(ApplicationDeclarationSnapshot {
            site_id: snapshot.site_id,
            storage_revision: 0,
            deployments: snapshot.deployments,
        })
    }

    fn reserve_deployment_id(
        &self,
        application_id: &str,
    ) -> Result<String, ApplicationRepositoryError> {
        SiteRepository::reserve_deployment_id(self, &[application_id])
            .map_err(site_repository_error)
    }

    fn upsert_private(
        &self,
        deployment: ApplicationDeploymentDeclaration,
        private: ApplicationSecrets,
        expected_storage_revision: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError> {
        if expected_storage_revision != 0 {
            return Err(ApplicationRepositoryError::RevisionConflict);
        }
        validate_secret_attachments(&deployment, &private.parameters, &private.attachments)?;
        self.create_application(private, |deployments| {
            upsert_declaration(deployments, deployment)
        })
        .map_err(scoped_site_mutation_error)?;
        Ok(ApplicationRepositoryMutation {
            storage_revision: 0,
            record_revision: 0,
        })
    }

    fn remove(
        &self,
        deployment_id: &str,
        expected_storage_revision: u64,
        reserved_generation: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError> {
        if expected_storage_revision != 0 {
            return Err(ApplicationRepositoryError::RevisionConflict);
        }
        self.mutate_application_deployments(|deployments| {
            mark_declaration_for_teardown(deployments, deployment_id, reserved_generation)
        })
        .map_err(scoped_site_mutation_error)?;
        Ok(ApplicationRepositoryMutation {
            storage_revision: 0,
            record_revision: 0,
        })
    }

    fn pause(
        &self,
        deployment_id: &str,
        expected_storage_revision: u64,
        reserved_generation: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError> {
        if expected_storage_revision != 0 {
            return Err(ApplicationRepositoryError::RevisionConflict);
        }
        self.mutate_application_deployments(|deployments| {
            transition_desired_state(
                deployments,
                deployment_id,
                ApplicationDeploymentDesiredState::Paused,
                "pause",
                reserved_generation,
            )
            .map(|_| ())
        })
        .map_err(scoped_site_mutation_error)?;
        Ok(ApplicationRepositoryMutation {
            storage_revision: 0,
            record_revision: 0,
        })
    }

    fn resume(
        &self,
        deployment_id: &str,
        expected_storage_revision: u64,
        reserved_generation: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError> {
        if expected_storage_revision != 0 {
            return Err(ApplicationRepositoryError::RevisionConflict);
        }
        self.mutate_application_deployments(|deployments| {
            transition_desired_state(
                deployments,
                deployment_id,
                ApplicationDeploymentDesiredState::Present,
                "resume",
                reserved_generation,
            )
            .map(|_| ())
        })
        .map_err(scoped_site_mutation_error)?;
        Ok(ApplicationRepositoryMutation {
            storage_revision: 0,
            record_revision: 0,
        })
    }

    fn update_metadata(
        &self,
        deployment_id: &str,
        patch: &dotcore_domain::deployment::metadata::DeploymentMetadataPatch,
        expected_storage_revision: u64,
    ) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError> {
        if expected_storage_revision != 0 {
            return Err(ApplicationRepositoryError::RevisionConflict);
        }
        self.mutate_application_deployment_metadata(|deployments| {
            let deployment = deployments
                .iter_mut()
                .find(|deployment| deployment.application_deployment_id == deployment_id)
                .ok_or(ApplicationRepositoryError::NotFound)?;
            if deployment.desired_state() == ApplicationDeploymentDesiredState::Teardown {
                return Err(ApplicationRepositoryError::InvalidTransition);
            }
            deployment.application_deployment_name = patch.display_name().to_owned();
            Ok(())
        })
        .map_err(scoped_site_mutation_error)?;
        Ok(ApplicationRepositoryMutation {
            storage_revision: 0,
            record_revision: 0,
        })
    }

    fn declaration_snapshot(&self) -> Result<ApplicationSiteSnapshot, ApplicationRepositoryError> {
        self.application_snapshot().map_err(site_repository_error)
    }

    fn with_declared_deployment_ids(
        &self,
        read: &mut dyn FnMut(&BTreeSet<String>),
    ) -> Result<(), ApplicationRepositoryError> {
        self.with_application_deployments(|deployments| {
            read(
                &deployments
                    .iter()
                    .map(|deployment| deployment.application_deployment_id.clone())
                    .collect(),
            )
        })
        .map_err(site_repository_error)
    }
}

fn site_repository_error(error: SiteRepositoryError) -> ApplicationRepositoryError {
    ApplicationRepositoryError::Storage {
        operation: "site.yaml mutation",
        path: "site.yaml".to_owned(),
        source: anyhow::Error::new(error),
    }
}

fn scoped_site_mutation_error(
    error: ScopedSiteMutationError<ApplicationRepositoryError>,
) -> ApplicationRepositoryError {
    match error {
        ScopedSiteMutationError::Owner(error) => error,
        ScopedSiteMutationError::Repository(error) => site_repository_error(error),
    }
}

pub(crate) fn has_inference_route_projection(
    application: &dotcore_proto::dotcore::catalog::v1::Application,
) -> bool {
    application.graph.as_ref().is_some_and(|graph| {
        graph
            .services
            .iter()
            .flat_map(|service| &service.configuration_bindings)
            .any(is_inference_route_projection)
    })
}

pub(crate) fn current_snapshot<S: StoredCurrentState>(
    state: &S,
) -> Result<CurrentApplicationSnapshot, ApplicationRepositoryError> {
    validate_current_records(state)?;
    Ok(CurrentApplicationSnapshot {
        site_id: state.site_id().to_owned(),
        storage_revision: state.storage_revision(),
        deployments: state.application_deployments().to_vec(),
    })
}

pub(crate) fn upsert_declaration(
    deployments: &mut Vec<ApplicationDeploymentDeclaration>,
    deployment: ApplicationDeploymentDeclaration,
) -> Result<(), ApplicationRepositoryError> {
    validate_declaration(&deployment)?;
    let position = deployments.iter().position(|current| {
        current.application_deployment_id == deployment.application_deployment_id
    });
    if position.is_some() {
        return Err(ApplicationRepositoryError::AlreadyExists);
    }
    deployments.push(deployment);
    deployments.sort_by(|left, right| {
        left.application_deployment_id
            .cmp(&right.application_deployment_id)
    });
    Ok(())
}

pub(crate) fn mark_declaration_for_teardown(
    deployments: &mut [ApplicationDeploymentDeclaration],
    deployment_id: &str,
    reserved_generation: u64,
) -> Result<(), ApplicationRepositoryError> {
    let deployment = deployments
        .iter_mut()
        .find(|current| current.application_deployment_id == deployment_id)
        .ok_or(ApplicationRepositoryError::NotFound)?;
    if ApplicationDeploymentDesiredState::try_from(deployment.desired_state)
        == Ok(ApplicationDeploymentDesiredState::Teardown)
    {
        return Err(ApplicationRepositoryError::AlreadyExists);
    }
    advance_lifecycle_generation(deployment, reserved_generation)?;
    deployment.desired_state = ApplicationDeploymentDesiredState::Teardown as i32;
    Ok(())
}

/// Applies a pause or resume at the reserved lifecycle generation; an already reached target is
/// left unchanged.
fn transition_desired_state(
    deployments: &mut [ApplicationDeploymentDeclaration],
    deployment_id: &str,
    target: ApplicationDeploymentDesiredState,
    operation: &'static str,
    reserved_generation: u64,
) -> Result<ApplicationDeploymentDeclaration, ApplicationRepositoryError> {
    let deployment = deployments
        .iter_mut()
        .find(|deployment| deployment.application_deployment_id == deployment_id)
        .ok_or(ApplicationRepositoryError::NotFound)?;
    let current = ApplicationDeploymentDesiredState::try_from(deployment.desired_state)
        .map_err(|_| ApplicationRepositoryError::InvalidState)?;
    match (operation, current, target) {
        (
            "pause",
            ApplicationDeploymentDesiredState::Present,
            ApplicationDeploymentDesiredState::Paused,
        )
        | (
            "resume",
            ApplicationDeploymentDesiredState::Paused,
            ApplicationDeploymentDesiredState::Present,
        ) => {
            advance_lifecycle_generation(deployment, reserved_generation)?;
            deployment.desired_state = target as i32;
        }
        (_, current, target) if current == target => {}
        _ => {
            return Err(ApplicationRepositoryError::InvalidTransition);
        }
    }
    Ok(deployment.clone())
}

fn advance_lifecycle_generation(
    deployment: &mut ApplicationDeploymentDeclaration,
    reserved_generation: u64,
) -> Result<(), ApplicationRepositoryError> {
    if reserved_generation <= deployment.lifecycle_generation {
        return Err(ApplicationRepositoryError::InvalidState);
    }
    deployment.lifecycle_generation = reserved_generation;
    Ok(())
}

pub(crate) fn upsert_current<S: StoredCurrentState>(
    state: &mut S,
    deployment: CurrentApplicationDeployment,
    expected_record_revision: Option<u64>,
) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError> {
    validate_current_deployment(&deployment, false)?;
    Ok(upsert_record(state, deployment, expected_record_revision)?.into())
}

pub(crate) fn remove_current<S: StoredCurrentState>(
    state: &mut S,
    deployment_id: &str,
    expected_record_revision: u64,
) -> Result<ApplicationRepositoryMutation, ApplicationRepositoryError> {
    Ok(remove_record::<_, CurrentApplicationDeployment>(
        state,
        deployment_id,
        expected_record_revision,
    )?
    .into())
}

fn validate_declarations(
    deployments: &[ApplicationDeploymentDeclaration],
) -> Result<(), ApplicationRepositoryError> {
    let mut ids = BTreeSet::new();
    let mut ports = BTreeSet::new();
    for deployment in deployments {
        validate_declaration(deployment)?;
        if !ids.insert(&deployment.application_deployment_id) {
            return Err(ApplicationRepositoryError::Corrupt);
        }
        if !ports.insert(deployment.published_port) {
            return Err(ApplicationRepositoryError::InvalidPublishedPort {
                application_deployment_id: deployment.application_deployment_id.clone(),
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_current_records<S: StoredCurrentState>(
    state: &S,
) -> Result<(), ApplicationRepositoryError> {
    let mut ids = BTreeSet::new();
    for deployment in state.application_deployments() {
        validate_current_deployment(deployment, true)?;
        if !ids.insert(&deployment.application_deployment_id) {
            return Err(ApplicationRepositoryError::Corrupt);
        }
    }
    Ok(())
}

/// Validates one complete application declaration: identity, display name, placement, desired
/// state, resolved snapshot, published host port, storage, route link, and configuration
/// attachments. A
/// local-development selection may leave its launch identity empty for the hosting node to
/// resolve once, and the declaration may project that node's pins back.
pub(crate) fn validate_declaration(
    deployment: &ApplicationDeploymentDeclaration,
) -> Result<(), ApplicationRepositoryError> {
    let desired_state = ApplicationDeploymentDesiredState::try_from(deployment.desired_state)
        .map_err(|_| ApplicationRepositoryError::InvalidState)?;
    let snapshot = deployment
        .snapshot
        .as_ref()
        .ok_or(ApplicationRepositoryError::InvalidState)?;
    if !valid_id(&deployment.application_deployment_id)
        || deployment.lifecycle_generation == 0
        || deployment.application_deployment_id.len() > 40
        || deployment.application_deployment_name.trim().is_empty()
        || deployment.application_deployment_name.chars().count() > 128
        || deployment
            .application_deployment_name
            .chars()
            .any(char::is_control)
        || deployment.placement.as_ref().is_none_or(|placement| {
            !valid_id(&placement.site_node_id) || !valid_id(&placement.execution_target_id)
        })
        || desired_state == ApplicationDeploymentDesiredState::Unspecified
        || validate_resolved_snapshot(snapshot).is_err()
    {
        return Err(ApplicationRepositoryError::InvalidState);
    }
    if !valid_published_port(deployment.published_port) {
        return Err(ApplicationRepositoryError::InvalidPublishedPort {
            application_deployment_id: deployment.application_deployment_id.clone(),
        });
    }
    validate_node_resolved_launch_identities(deployment)?;
    validate_storage_attachments(deployment)?;
    validate_inference_route_binding(deployment)?;
    validate_configuration_attachments(deployment)?;
    Ok(())
}

fn validate_resolved_snapshot(
    snapshot: &ResolvedApplicationDeploymentSnapshot,
) -> Result<(), ApplicationRepositoryError> {
    let application = dotcore_proto::dotcore::catalog::v1::Application {
        application_id: snapshot.application_id.clone(),
        display_name: snapshot.display_name.clone(),
        description: String::new(),
        notes: snapshot.notes.clone(),
        version: snapshot.version.clone(),
        graph: snapshot.graph.clone(),
        use_cases: Vec::new(),
        preferred_accelerators: Vec::new(),
        license: None,
    };
    if !validate_application_with_policy(&application, OciArtifactPolicy::Development).is_empty()
        || snapshot.placement.as_ref().is_none_or(|placement| {
            !valid_id(&placement.site_node_id) || !valid_id(&placement.execution_target_id)
        })
        || snapshot.platform.as_ref().is_none_or(|platform| {
            platform.operating_system != "linux"
                || !matches!(platform.architecture.as_str(), "amd64" | "arm64")
                || platform.variant.is_some()
        })
    {
        return Err(ApplicationRepositoryError::InvalidState);
    }
    let graph = snapshot
        .graph
        .as_ref()
        .ok_or(ApplicationRepositoryError::InvalidState)?;
    let platform = snapshot
        .platform
        .as_ref()
        .ok_or(ApplicationRepositoryError::InvalidState)?;
    let services = graph
        .services
        .iter()
        .map(|service| (service.service_name.as_str(), service))
        .collect::<BTreeMap<_, _>>();
    let mut selected = BTreeSet::new();
    for selection in &snapshot.service_selections {
        let service = services
            .get(selection.service_name.as_str())
            .ok_or(ApplicationRepositoryError::InvalidState)?;
        let artifact = service
            .artifact
            .as_ref()
            .ok_or(ApplicationRepositoryError::InvalidState)?;
        let retained = RetainedArtifact::of_service(artifact)
            .ok_or(ApplicationRepositoryError::InvalidState)?;
        if !selected.insert(selection.service_name.as_str())
            || selection.launch_identity.chars().any(char::is_whitespace)
            || !artifact.supported_platforms.contains(platform)
        {
            return Err(ApplicationRepositoryError::InvalidState);
        }
        if selection.launch_identity.is_empty() {
            if selection_pin_source(snapshot, selection).is_none() {
                return Err(ApplicationRepositoryError::InvalidState);
            }
            continue;
        }
        validate_retained_launch_identity(
            retained,
            selection.preparation_policy,
            &selection.launch_identity,
        )
        .map_err(|_| ApplicationRepositoryError::InvalidState)?;
    }
    if selected.len() != services.len() {
        return Err(ApplicationRepositoryError::InvalidState);
    }
    Ok(())
}

/// Returns what the hosting node resolves for a selection that leaves its launch identity to it:
/// the tag of a local-development image, or the store path of a Docker-delivered Nix artifact.
pub(super) fn selection_pin_source(
    snapshot: &ResolvedApplicationDeploymentSnapshot,
    selection: &ResolvedApplicationServiceSelection,
) -> Option<PinSource> {
    let artifact = snapshot
        .graph
        .as_ref()?
        .services
        .iter()
        .find(|service| service.service_name == selection.service_name)?
        .artifact
        .as_ref()?;
    pin_source(
        RetainedArtifact::of_service(artifact)?,
        selection.preparation_policy,
        &selection.launch_identity,
    )
}

/// Projected node pins must each name a distinct node-resolved selection with an image ID.
fn validate_node_resolved_launch_identities(
    deployment: &ApplicationDeploymentDeclaration,
) -> Result<(), ApplicationRepositoryError> {
    let pins = &deployment.node_resolved_launch_identities;
    let snapshot = deployment
        .snapshot
        .as_ref()
        .expect("Application declaration snapshot was validated");
    let expected_kind = |key: &str| {
        snapshot
            .service_selections
            .iter()
            .find(|selection| selection.service_name == key)
            .and_then(|selection| selection_pin_source(snapshot, selection))
            .map(|source| source.kind())
    };
    if !dotcore_domain::deployment::launch_pin::valid_node_pins(pins, expected_kind) {
        return Err(ApplicationRepositoryError::InvalidState);
    }
    Ok(())
}

fn validate_storage_attachments(
    deployment: &ApplicationDeploymentDeclaration,
) -> Result<(), ApplicationRepositoryError> {
    let snapshot = deployment
        .snapshot
        .as_ref()
        .expect("Application declaration snapshot was validated");
    let graph = snapshot
        .graph
        .as_ref()
        .expect("Application snapshot was validated");
    let allowed = graph
        .services
        .iter()
        .flat_map(|service| {
            service.storage_bindings.iter().map(move |binding| {
                (
                    (service.service_name.as_str(), binding.binding_name.as_str()),
                    binding.placements.as_slice(),
                )
            })
        })
        .collect::<BTreeMap<_, _>>();
    let mut actual = BTreeSet::new();
    let mut storage_names = BTreeSet::new();
    for ApplicationStorageAttachment {
        service_name,
        binding_name,
        storage_name,
        placement,
    } in &deployment.storage_attachments
    {
        let key = (service_name.as_str(), binding_name.as_str());
        let allowed_placement = StoragePlacement::try_from(*placement)
            != Ok(StoragePlacement::Unspecified)
            && allowed
                .get(&key)
                .is_some_and(|placements| placements.contains(placement));
        if !valid_id(service_name)
            || !valid_id(binding_name)
            || !valid_id(storage_name)
            || !allowed_placement
            || !actual.insert(key)
            || !storage_names.insert(storage_name.as_str())
        {
            return Err(ApplicationRepositoryError::InvalidState);
        }
    }
    // Every retained attachment names a known binding, so equal counts mean every binding has one.
    if actual.len() != allowed.len() {
        return Err(ApplicationRepositoryError::InvalidState);
    }
    Ok(())
}

/// Checks that the retained parameter values hold exactly one value per enabled parameter and
/// none for a disabled one, and that every configuration binding reaching its service, except a
/// projected route name, has exactly one attachment carrying its retained value.
fn validate_configuration_attachments(
    deployment: &ApplicationDeploymentDeclaration,
) -> Result<(), ApplicationRepositoryError> {
    let snapshot = deployment
        .snapshot
        .as_ref()
        .expect("Application declaration snapshot was validated");
    let graph = snapshot
        .graph
        .as_ref()
        .expect("Application snapshot was validated");
    let enabled = enabled_parameters(graph, &snapshot.parameter_values)
        .ok_or(ApplicationRepositoryError::InvalidState)?;
    let mut expected = BTreeSet::new();
    for service in &graph.services {
        for binding in &service.configuration_bindings {
            let route_projected =
                deployment.inference_route_id.is_some() && is_inference_route_projection(binding);
            if configuration_binding_enabled(binding, &enabled) && !route_projected {
                expected.insert((
                    (service.service_name.as_str(), binding.binding_name.as_str()),
                    binding.environment_variable.as_str(),
                ));
            }
        }
    }
    let mut actual = BTreeSet::new();
    let mut environment_destinations = BTreeSet::new();
    for ApplicationConfigurationAttachment {
        service_name,
        binding_name,
        environment_variable,
        value,
    } in &deployment.configuration_attachments
    {
        if !valid_id(service_name)
            || !valid_id(binding_name)
            || !valid_environment_variable(environment_variable)
            || !valid_configuration_value(value)
            || !actual.insert((
                (service_name.as_str(), binding_name.as_str()),
                environment_variable.as_str(),
            ))
            || !environment_destinations
                .insert((service_name.as_str(), environment_variable.as_str()))
        {
            return Err(ApplicationRepositoryError::InvalidState);
        }
    }
    if actual != expected {
        return Err(ApplicationRepositoryError::InvalidState);
    }
    // Retained parameter values are authoritative; their attachments must carry the same text.
    for service in &graph.services {
        for binding in &service.configuration_bindings {
            let Some(application_configuration_binding::Source::ParameterId(id)) =
                binding.source.as_ref()
            else {
                continue;
            };
            let key = (service.service_name.as_str(), binding.binding_name.as_str());
            if !expected.contains(&(key, binding.environment_variable.as_str())) {
                continue;
            }
            let attachment = deployment
                .configuration_attachments
                .iter()
                .find(|attachment| {
                    attachment.service_name == service.service_name
                        && attachment.binding_name == binding.binding_name
                })
                .map(|attachment| attachment.value.as_str());
            if attachment != canonical_value_text(&snapshot.parameter_values, id).as_deref() {
                return Err(ApplicationRepositoryError::InvalidState);
            }
        }
    }
    Ok(())
}

/// Checks that enabled secret bindings, and no others, carry the resolved secret in the right
/// form. Every inference key binding must carry the same key naming this deployment.
pub(crate) fn validate_secret_attachments(
    deployment: &ApplicationDeploymentDeclaration,
    parameters: &[ApplicationRedactionValue],
    attachments: &[ApplicationSecretAttachment],
) -> Result<(), ApplicationRepositoryError> {
    let snapshot = deployment
        .snapshot
        .as_ref()
        .ok_or(ApplicationRepositoryError::InvalidState)?;
    let graph = snapshot
        .graph
        .as_ref()
        .ok_or(ApplicationRepositoryError::InvalidState)?;
    let enabled = enabled_parameters(graph, &snapshot.parameter_values)
        .ok_or(ApplicationRepositoryError::InvalidState)?;
    let mut expected = BTreeMap::new();
    for service in &graph.services {
        for binding in &service.secret_bindings {
            if !secret_binding_enabled(binding, &enabled) {
                continue;
            }
            expected.insert(
                (service.service_name.as_str(), binding.binding_name.as_str()),
                binding,
            );
        }
    }
    let mut attached = BTreeSet::new();
    let mut inference_key = None;
    for ApplicationSecretAttachment {
        service_name,
        binding_name,
        environment_variable,
        value: attachment,
    } in attachments
    {
        let key = (service_name.as_str(), binding_name.as_str());
        let carries_its_form = expected.get(&key).is_some_and(|binding| {
            use application_secret_binding::Source;

            &binding.environment_variable == environment_variable
                && match (&binding.source, binding.form()) {
                    (Some(Source::ParameterId(id)), ApplicationSecretForm::Plain) => {
                        parameters
                            .iter()
                            .find(|p| p.parameter_id == *id)
                            .map(|p| &p.value)
                            == Some(attachment)
                    }
                    (Some(Source::ParameterId(_)), ApplicationSecretForm::Bcrypt) => {
                        // The hash is authoritative; verifying it here would recompute bcrypt.
                        is_bcrypt_hash(attachment)
                    }
                    (Some(Source::InferenceApiKey(_)), ApplicationSecretForm::Plain) => {
                        if let Some(key) = inference_key {
                            key == attachment
                        } else {
                            inference_key = Some(attachment);
                            application_key_deployment_id(attachment)
                                == Some(deployment.application_deployment_id.as_str())
                        }
                    }
                    _ => false,
                }
        });
        if !carries_its_form || !valid_configuration_value(attachment) || !attached.insert(key) {
            return Err(ApplicationRepositoryError::InvalidState);
        }
    }
    if attached.len() != expected.len() {
        return Err(ApplicationRepositoryError::InvalidState);
    }
    Ok(())
}

fn validate_inference_route_binding(
    deployment: &ApplicationDeploymentDeclaration,
) -> Result<(), ApplicationRepositoryError> {
    let snapshot = deployment
        .snapshot
        .as_ref()
        .expect("Application declaration snapshot was validated");
    let graph = snapshot
        .graph
        .as_ref()
        .expect("Application snapshot was validated");
    let route_inputs = graph
        .services
        .iter()
        .flat_map(|service| &service.configuration_bindings)
        .filter(|binding| is_inference_route_input(binding))
        .collect::<Vec<_>>();
    if route_inputs
        .iter()
        .any(|binding| !is_inference_route_projection(binding))
    {
        return Err(ApplicationRepositoryError::InvalidState);
    }
    match deployment.inference_route_id.as_deref() {
        Some(inference_route_id) if valid_id(inference_route_id) && !route_inputs.is_empty() => {
            Ok(())
        }
        None => Ok(()),
        _ => Err(ApplicationRepositoryError::InvalidState),
    }
}

fn is_inference_route_input(
    binding: &dotcore_proto::dotcore::catalog::v1::ApplicationConfigurationBinding,
) -> bool {
    matches!(
        binding.input.as_ref().and_then(|input| input.kind.as_ref()),
        Some(
            dotcore_proto::dotcore::catalog::v1::application_deployment_input::Kind::InferenceRoute(
                _
            )
        )
    )
}

fn is_inference_route_projection(
    binding: &dotcore_proto::dotcore::catalog::v1::ApplicationConfigurationBinding,
) -> bool {
    matches!(
        binding
            .input
            .as_ref()
            .and_then(|input| input.kind.as_ref()),
        Some(dotcore_proto::dotcore::catalog::v1::application_deployment_input::Kind::InferenceRoute(input))
            if matches!(
                dotcore_proto::dotcore::catalog::v1::ApplicationInferenceRouteProjection::try_from(input.projection),
                Ok(
                    dotcore_proto::dotcore::catalog::v1::ApplicationInferenceRouteProjection::RouteName
                )
            )
    )
}

fn validate_current_deployment(
    deployment: &CurrentApplicationDeployment,
    persisted: bool,
) -> Result<(), ApplicationRepositoryError> {
    let state = deployment
        .state
        .as_ref()
        .ok_or(ApplicationRepositoryError::InvalidState)?;
    let lifecycle = ApplicationLifecycleState::try_from(state.lifecycle_state)
        .map_err(|_| ApplicationRepositoryError::InvalidState)?;
    let readiness = ApplicationReadinessState::try_from(state.readiness_state)
        .map_err(|_| ApplicationRepositoryError::InvalidState)?;
    if !valid_id(&deployment.application_deployment_id)
        || (persisted && deployment.record_revision == 0)
        || lifecycle == ApplicationLifecycleState::Unspecified
        || readiness == ApplicationReadinessState::Unspecified
        || state.stage.trim().is_empty()
        || state
            .endpoint
            .as_ref()
            .is_some_and(|endpoint| endpoint.url.trim().is_empty())
    {
        return Err(ApplicationRepositoryError::InvalidState);
    }
    let mut service_names = BTreeSet::new();
    for service in &state.services {
        let lifecycle = ApplicationServiceLifecycleState::try_from(service.lifecycle_state)
            .map_err(|_| ApplicationRepositoryError::InvalidState)?;
        let readiness = ApplicationReadinessState::try_from(service.readiness_state)
            .map_err(|_| ApplicationRepositoryError::InvalidState)?;
        if !valid_id(&service.service_name)
            || !service_names.insert(&service.service_name)
            || lifecycle == ApplicationServiceLifecycleState::Unspecified
            || readiness == ApplicationReadinessState::Unspecified
        {
            return Err(ApplicationRepositoryError::InvalidState);
        }
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum ApplicationRepositoryError {
    #[error("Application repository state is invalid")]
    InvalidState,

    #[error("Application deployment already exists")]
    AlreadyExists,

    #[error(
        "Application deployment {application_deployment_id} has a missing, out-of-range or shared published host port; delete the deployment or reset the site"
    )]
    InvalidPublishedPort { application_deployment_id: String },

    #[error("Application deployment name is invalid: {0}")]
    InvalidName(#[source] dotcore_domain::deployment::name::DeploymentNameError),

    #[error("Application deployment was not found")]
    NotFound,

    #[error("Application repository revision does not match")]
    RevisionConflict,

    #[error("Application repository revision is exhausted")]
    RevisionExhausted,

    #[error("Application repository state is corrupt")]
    Corrupt,

    #[error("Application repository state exceeds the storage limit")]
    LimitExceeded,

    #[error("Application repository {operation} failed for {path}: {source}")]
    Storage {
        operation: &'static str,
        path: String,
        #[source]
        source: anyhow::Error,
    },

    #[error("Application repository {operation} has an uncertain outcome for {path}: {source}")]
    OutcomeUncertain {
        operation: &'static str,
        path: String,
        #[source]
        source: anyhow::Error,
    },

    #[error("Application repository durability is uncertain")]
    Poisoned,

    #[error("Application repository is unavailable")]
    Unavailable,

    #[error("Application deployment desired-state transition is invalid")]
    InvalidTransition,

    #[error("Application deployment declaration no longer matches the finalized teardown")]
    TeardownMismatch,
}

impl From<StoreError> for ApplicationRepositoryError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::RevisionExhausted => Self::RevisionExhausted,
            StoreError::AlreadyExists => Self::AlreadyExists,
            StoreError::NotFound => Self::NotFound,
            StoreError::RevisionConflict => Self::RevisionConflict,
            StoreError::LimitExceeded => Self::LimitExceeded,
            StoreError::Poisoned => Self::Poisoned,
            StoreError::Unavailable => Self::Unavailable,
            StoreError::Storage(source) => Self::Storage {
                operation: "persistence",
                path: "state.pb".to_owned(),
                source,
            },
            StoreError::OutcomeUncertain(source) => Self::OutcomeUncertain {
                operation: "persistence",
                path: "state.pb".to_owned(),
                source,
            },
            error => Self::Storage {
                operation: "shared state",
                path: "state.pb".to_owned(),
                source: anyhow::Error::new(error),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use dotcore_domain::test_support::oci::{ServiceArtifactOci as _, digest_artifact};
    use dotcore_proto::dotcore::application::private::v1::ApplicationSecretAttachment;
    use dotcore_proto::dotcore::{
        application::v1::{
            ApplicationConfigurationAttachment, ApplicationDeploymentDeclaration,
            ApplicationDeploymentDesiredState, ApplicationStorageAttachment,
            ResolvedApplicationDeploymentSnapshot, ResolvedApplicationServiceSelection,
        },
        catalog::v1::{
            Application, ApplicationConfigurationBinding, ApplicationEndpointProtocol,
            ApplicationGraph, ApplicationPrimaryEndpoint, ApplicationSecretBinding,
            ApplicationSecretForm, ApplicationService, ApplicationServicePort,
            BooleanParameterSchema, ParameterDefinition, ParameterGroup, ParameterValue,
            ParameterVisibility, SecretParameterSchema, StorageBinding, StorageKind,
            StoragePlacement, StringEnumParameterSchema, TextParameterSchema,
            application_configuration_binding, application_secret_binding,
            parameter_definition::ParameterType, parameter_value,
        },
        deployment::v1::{ArtifactPreparationPolicy, NodeResolvedLaunchIdentity},
    };
    use dotcore_site::store::InMemoryCurrentState;

    use super::{
        ApplicationRepositoryError, CurrentApplicationRepository, mark_declaration_for_teardown,
        transition_desired_state, upsert_declaration, validate_declaration, validate_declarations,
    };

    #[test]
    fn oversized_application_record_is_limit_exceeded_and_leaves_the_state_unchanged() {
        let state = InMemoryCurrentState::new("site-one").expect("memory state");
        state
            .upsert(starting("application-one"), None)
            .expect("application write");
        let before = state.snapshot().expect("application snapshot");
        let mut oversized = starting("application-two");
        oversized.state.as_mut().expect("state").stage = "x".repeat(4 * 1024 * 1024);

        assert!(matches!(
            state.upsert(oversized, None),
            Err(ApplicationRepositoryError::LimitExceeded)
        ));
        assert_eq!(state.snapshot().expect("unchanged snapshot"), before);
    }

    #[test]
    fn declarations_need_a_published_port_in_range_that_no_other_deployment_holds() {
        let with_port = |id: &str, port: u32| {
            let mut deployment = valid_deployment();
            deployment.application_deployment_id = id.to_owned();
            deployment.published_port = port;
            deployment
        };
        let invalid_port = |id: &str| ApplicationRepositoryError::InvalidPublishedPort {
            application_deployment_id: id.to_owned(),
        };

        assert!(
            validate_declarations(&[with_port("first", 30_000), with_port("second", 32_767)])
                .is_ok()
        );
        for port in [0, 29_999, 32_768] {
            let error = validate_declaration(&with_port("first", port)).expect_err("port");
            assert_eq!(error.to_string(), invalid_port("first").to_string());
        }
        let error =
            validate_declarations(&[with_port("first", 31_000), with_port("second", 31_000)])
                .expect_err("shared port");
        assert_eq!(
            error.to_string(),
            "Application deployment second has a missing, out-of-range or shared published host port; delete the deployment or reset the site"
        );
    }

    #[test]
    fn declaration_validation_rejects_snapshot_notes_that_break_the_limit() {
        let with_notes = |notes: String| {
            let mut deployment = valid_deployment();
            deployment.snapshot.as_mut().expect("snapshot").notes = notes;
            deployment
        };

        assert!(validate_declaration(&with_notes("line one\nline two".to_owned())).is_ok());
        assert!(matches!(
            validate_declaration(&with_notes("x".repeat(1001))),
            Err(ApplicationRepositoryError::InvalidState)
        ));
        assert!(matches!(
            validate_declaration(&with_notes("tab\tcharacter".to_owned())),
            Err(ApplicationRepositoryError::InvalidState)
        ));
    }

    #[test]
    fn pause_and_resume_repository_transitions_are_legal_and_idempotent() {
        let mut deployments = vec![deployment(ApplicationDeploymentDesiredState::Present)];
        let paused = transition_desired_state(
            &mut deployments,
            "deployment",
            ApplicationDeploymentDesiredState::Paused,
            "pause",
            2,
        )
        .expect("pause");
        assert_eq!(
            (paused.desired_state, paused.lifecycle_generation),
            (ApplicationDeploymentDesiredState::Paused as i32, 2)
        );
        let repeated = transition_desired_state(
            &mut deployments,
            "deployment",
            ApplicationDeploymentDesiredState::Paused,
            "pause",
            3,
        )
        .expect("idempotent pause");
        assert_eq!(
            (repeated.desired_state, repeated.lifecycle_generation),
            (ApplicationDeploymentDesiredState::Paused as i32, 2)
        );
        let resumed = transition_desired_state(
            &mut deployments,
            "deployment",
            ApplicationDeploymentDesiredState::Present,
            "resume",
            4,
        )
        .expect("resume");
        assert_eq!(
            (resumed.desired_state, resumed.lifecycle_generation),
            (ApplicationDeploymentDesiredState::Present as i32, 4)
        );
    }

    #[test]
    fn lifecycle_transitions_reject_a_reserved_generation_that_does_not_advance() {
        let mut deployments = vec![deployment(ApplicationDeploymentDesiredState::Present)];
        deployments[0].lifecycle_generation = 3;

        assert!(matches!(
            transition_desired_state(
                &mut deployments,
                "deployment",
                ApplicationDeploymentDesiredState::Paused,
                "pause",
                3,
            ),
            Err(ApplicationRepositoryError::InvalidState)
        ));
        assert!(matches!(
            mark_declaration_for_teardown(&mut deployments, "deployment", 2),
            Err(ApplicationRepositoryError::InvalidState)
        ));
        assert_eq!(
            (
                deployments[0].desired_state,
                deployments[0].lifecycle_generation
            ),
            (ApplicationDeploymentDesiredState::Present as i32, 3)
        );

        mark_declaration_for_teardown(&mut deployments, "deployment", 4).expect("teardown");
        assert_eq!(
            (
                deployments[0].desired_state,
                deployments[0].lifecycle_generation
            ),
            (ApplicationDeploymentDesiredState::Teardown as i32, 4)
        );
    }

    #[test]
    fn route_binding_without_projection_is_rejected_on_upsert() {
        let mut deployments = Vec::new();

        assert!(matches!(
            upsert_declaration(&mut deployments, deployment_with_route_but_no_projection()),
            Err(ApplicationRepositoryError::InvalidState)
        ));
        assert_eq!(deployments, Vec::new());
    }

    #[test]
    fn route_binding_without_projection_is_rejected_on_snapshot_validation() {
        assert!(matches!(
            validate_declarations(&[deployment_with_route_but_no_projection()]),
            Err(ApplicationRepositoryError::InvalidState)
        ));
    }

    #[test]
    fn parameter_attachment_must_match_its_retained_value() {
        let with_attachment = |value: &str| {
            let mut deployment = valid_deployment();
            let snapshot = deployment.snapshot.as_mut().expect("snapshot");
            let graph = snapshot.graph.as_mut().expect("graph");
            graph.parameters = vec![ParameterDefinition {
                summary: "Summary.".into(),
                parameter_id: "mode".to_owned(),
                display_name: "Mode".to_owned(),
                description: String::new(),
                parameter_type: Some(ParameterType::StringEnum(StringEnumParameterSchema {
                    values: vec!["auto".to_owned(), "highvram".to_owned()],
                    default_value: Some("auto".to_owned()),
                })),
                visibility: ParameterVisibility::Advanced as i32,
                enabled_by_parameter_id: None,
                group_id: None,
            }];
            graph.services[0].configuration_bindings = vec![ApplicationConfigurationBinding {
                binding_name: "mode".to_owned(),
                environment_variable: "MODE".to_owned(),
                source: Some(application_configuration_binding::Source::ParameterId(
                    "mode".to_owned(),
                )),
                input: None,
            }];
            snapshot.parameter_values = vec![ParameterValue {
                parameter_id: "mode".to_owned(),
                value: Some(parameter_value::Value::String("highvram".to_owned())),
            }];
            deployment.configuration_attachments = vec![ApplicationConfigurationAttachment {
                service_name: "service".to_owned(),
                binding_name: "mode".to_owned(),
                environment_variable: "MODE".to_owned(),
                value: value.to_owned(),
            }];
            deployment
        };

        assert!(validate_declarations(&[with_attachment("highvram")]).is_ok());
        assert!(matches!(
            validate_declarations(&[with_attachment("auto")]),
            Err(ApplicationRepositoryError::InvalidState)
        ));
    }

    #[test]
    fn storage_attachment_retains_one_placement_its_binding_allows() {
        let with_attachments = |attachments: &[(&str, StoragePlacement)]| {
            let mut deployment = valid_deployment();
            let graph = deployment
                .snapshot
                .as_mut()
                .and_then(|snapshot| snapshot.graph.as_mut())
                .expect("graph");
            graph.services[0].storage_bindings = ["data", "models"]
                .map(|name| StorageBinding {
                    binding_name: name.to_owned(),
                    display_name: format!("{name} storage"),
                    description: format!("Holds the {name} files."),
                    mount_path: format!("/{name}"),
                    kind: StorageKind::Data as i32,
                    placements: vec![
                        StoragePlacement::Application as i32,
                        StoragePlacement::Deployment as i32,
                    ],
                    environment: Vec::new(),
                })
                .to_vec();
            graph.services[0].storage_bindings[0].placements =
                vec![StoragePlacement::Deployment as i32];
            deployment.storage_attachments = attachments
                .iter()
                .map(|(name, placement)| ApplicationStorageAttachment {
                    service_name: "service".to_owned(),
                    binding_name: (*name).to_owned(),
                    storage_name: format!("service-{name}"),
                    placement: *placement as i32,
                })
                .collect();
            deployment
        };

        for valid in [
            with_attachments(&[
                ("data", StoragePlacement::Deployment),
                ("models", StoragePlacement::Application),
            ]),
            with_attachments(&[
                ("data", StoragePlacement::Deployment),
                ("models", StoragePlacement::Deployment),
            ]),
        ] {
            assert!(validate_declarations(&[valid]).is_ok());
        }
        for invalid in [
            with_attachments(&[
                ("data", StoragePlacement::Application),
                ("models", StoragePlacement::Application),
            ]),
            with_attachments(&[
                ("data", StoragePlacement::Deployment),
                ("models", StoragePlacement::Unspecified),
            ]),
            with_attachments(&[("data", StoragePlacement::Deployment)]),
            with_attachments(&[
                ("data", StoragePlacement::Deployment),
                ("models", StoragePlacement::Application),
                ("models", StoragePlacement::Deployment),
            ]),
            with_attachments(&[
                ("data", StoragePlacement::Deployment),
                ("models", StoragePlacement::Application),
                ("other", StoragePlacement::Deployment),
            ]),
        ] {
            assert!(matches!(
                validate_declarations(&[invalid]),
                Err(ApplicationRepositoryError::InvalidState)
            ));
        }
    }

    #[test]
    fn secret_attachment_carries_its_form_unless_its_binding_is_disabled() {
        use dotcore_proto::dotcore::{
            application::private::v1::ApplicationRedactionValue,
            site::manager::v1::ApplicationSecrets,
        };

        let with_secret = |attachment_value: &str| {
            let mut deployment = valid_deployment();
            let snapshot = deployment.snapshot.as_mut().expect("snapshot");
            let graph = snapshot.graph.as_mut().expect("graph");
            graph.parameters = vec![
                ParameterDefinition {
                    summary: "Summary.".into(),
                    parameter_id: "username".to_owned(),
                    display_name: "Username".to_owned(),
                    description: String::new(),
                    parameter_type: Some(ParameterType::Text(TextParameterSchema {
                        minimum_length: 1,
                        maximum_length: Some(64),
                        default_value: Some("admin".to_owned()),
                        format: None,
                    })),
                    visibility: ParameterVisibility::Basic as i32,
                    enabled_by_parameter_id: None,
                    group_id: None,
                },
                ParameterDefinition {
                    summary: "Summary.".into(),
                    parameter_id: "password".to_owned(),
                    display_name: "Password".to_owned(),
                    description: String::new(),
                    parameter_type: Some(ParameterType::Secret(SecretParameterSchema {
                        generated_length: 32,
                        minimum_length: 12,
                        maximum_length: Some(72),
                    })),
                    visibility: ParameterVisibility::Basic as i32,
                    enabled_by_parameter_id: None,
                    group_id: None,
                },
            ];
            graph.services[0].configuration_bindings = vec![ApplicationConfigurationBinding {
                binding_name: "username".to_owned(),
                environment_variable: "USERNAME".to_owned(),
                source: Some(application_configuration_binding::Source::ParameterId(
                    "username".to_owned(),
                )),
                input: None,
            }];
            graph.services[0].secret_bindings = vec![ApplicationSecretBinding {
                binding_name: "password".to_owned(),
                environment_variable: "PASSWORD".to_owned(),
                source: Some(application_secret_binding::Source::ParameterId(
                    "password".to_owned(),
                )),
                form: ApplicationSecretForm::Plain as i32,
            }];
            snapshot.parameter_values = vec![ParameterValue {
                parameter_id: "username".to_owned(),
                value: Some(parameter_value::Value::String("admin".to_owned())),
            }];
            deployment.configuration_attachments = vec![ApplicationConfigurationAttachment {
                service_name: "service".to_owned(),
                binding_name: "username".to_owned(),
                environment_variable: "USERNAME".to_owned(),
                value: "admin".to_owned(),
            }];
            let attachments = vec![ApplicationSecretAttachment {
                service_name: "service".to_owned(),
                binding_name: "password".to_owned(),
                environment_variable: "PASSWORD".to_owned(),
                value: attachment_value.to_owned(),
            }];
            let private = ApplicationSecrets {
                deployment_id: deployment.application_deployment_id.clone(),
                parameters: vec![ApplicationRedactionValue {
                    parameter_id: "password".into(),
                    value: "retained-password".into(),
                }],
                attachments,
            };
            (deployment, private)
        };
        let check = |(d, private): (ApplicationDeploymentDeclaration, ApplicationSecrets)| {
            validate_declarations(std::slice::from_ref(&d))?;
            super::validate_secret_attachments(&d, &private.parameters, &private.attachments)
        };

        assert!(check(with_secret("retained-password")).is_ok());
        for invalid in [with_secret("other-password-1"), {
            let mut missing = with_secret("retained-password");
            missing.1.attachments.clear();
            missing
        }] {
            assert!(matches!(
                check(invalid),
                Err(ApplicationRepositoryError::InvalidState)
            ));
        }

        // A bcrypt attachment only needs to be a well-formed hash: this one was computed from
        // another value and still reads back, since reads never verify it.
        let with_hash = |attachment_value: &str| {
            let (mut deployment, private) = with_secret(attachment_value);
            deployment
                .snapshot
                .as_mut()
                .and_then(|snapshot| snapshot.graph.as_mut())
                .expect("graph")
                .services[0]
                .secret_bindings[0]
                .form = ApplicationSecretForm::Bcrypt as i32;
            (deployment, private)
        };
        let foreign_hash = "$2b$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhWy";
        assert!(!bcrypt::verify("retained-password", foreign_hash).expect("verifiable hash"));
        assert!(check(with_hash(foreign_hash)).is_ok());
        for invalid in [
            "retained-password",
            "$2b$10$N9qo8uLOickgx2ZMRZoMyeIjZAgcfl7p92ldGxad68LJZdL17lhW",
        ] {
            assert!(matches!(
                check(with_hash(invalid)),
                Err(ApplicationRepositoryError::InvalidState)
            ));
        }

        // A switched group's members keep a value and an attachment exactly while its switch is on.
        let with_switch = |login: Option<bool>, members_retained: bool, attached: bool| {
            let (mut deployment, mut private) = with_secret("retained-password");
            let snapshot = deployment.snapshot.as_mut().expect("snapshot");
            let graph = snapshot.graph.as_mut().expect("graph");
            graph.parameters.insert(
                0,
                ParameterDefinition {
                    summary: "Summary.".into(),
                    parameter_id: "login".to_owned(),
                    display_name: "Login".to_owned(),
                    description: String::new(),
                    parameter_type: Some(ParameterType::Boolean(BooleanParameterSchema {
                        default_value: Some(false),
                    })),
                    visibility: ParameterVisibility::Basic as i32,
                    group_id: None,
                    enabled_by_parameter_id: None,
                },
            );
            for parameter in &mut graph.parameters {
                parameter.group_id = Some("login".to_owned());
            }
            graph.parameter_groups = vec![ParameterGroup {
                summary: String::new(),
                group_id: "login".to_owned(),
                display_name: String::new(),
                description: String::new(),
                switch_parameter_id: Some("login".to_owned()),
            }];
            graph.services[0]
                .configuration_bindings
                .push(ApplicationConfigurationBinding {
                    binding_name: "login".to_owned(),
                    environment_variable: "LOGIN".to_owned(),
                    source: Some(application_configuration_binding::Source::ParameterId(
                        "login".to_owned(),
                    )),
                    input: None,
                });
            if !members_retained {
                snapshot.parameter_values.clear();
                private.parameters.clear();
            }
            if !attached {
                deployment.configuration_attachments.clear();
                private.attachments.clear();
            }
            if let Some(login) = login {
                snapshot.parameter_values.insert(
                    0,
                    ParameterValue {
                        parameter_id: "login".to_owned(),
                        value: Some(parameter_value::Value::Boolean(login)),
                    },
                );
                deployment
                    .configuration_attachments
                    .push(ApplicationConfigurationAttachment {
                        service_name: "service".to_owned(),
                        binding_name: "login".to_owned(),
                        environment_variable: "LOGIN".to_owned(),
                        value: login.to_string(),
                    });
            }
            (deployment, private)
        };
        assert!(check(with_switch(Some(true), true, true)).is_ok());
        assert!(check(with_switch(Some(false), false, false)).is_ok());
        for (label, invalid) in [
            (
                "disabled members keep values",
                with_switch(Some(false), true, false),
            ),
            (
                "enabled members lost their values",
                with_switch(Some(true), false, true),
            ),
            (
                "enabled members lost their attachments",
                with_switch(Some(true), true, false),
            ),
            (
                "disabled members keep attachments",
                with_switch(Some(false), false, true),
            ),
            ("the switch lost its value", with_switch(None, false, false)),
        ] {
            assert!(
                matches!(
                    check(invalid),
                    Err(ApplicationRepositoryError::InvalidState)
                ),
                "{label}"
            );
        }

        let mut enabled_without_password = with_switch(Some(true), true, true);
        enabled_without_password.1.parameters.clear();
        enabled_without_password.1.attachments.clear();
        assert!(matches!(
            check(enabled_without_password),
            Err(ApplicationRepositoryError::InvalidState)
        ));
    }

    #[test]
    fn resolved_snapshot_validation_rejects_incomplete_or_ambiguous_selection_contracts() {
        let valid = valid_deployment();
        assert!(validate_declarations(std::slice::from_ref(&valid)).is_ok());

        let mutations: [fn(&mut ResolvedApplicationDeploymentSnapshot); 9] = [
            |snapshot| {
                snapshot
                    .placement
                    .as_mut()
                    .expect("placement")
                    .execution_target_id
                    .clear()
            },
            |snapshot| snapshot.platform = None,
            |snapshot| {
                snapshot.platform.as_mut().expect("platform").architecture = "any".to_owned()
            },
            |snapshot| {
                snapshot.platform.as_mut().expect("platform").architecture = "arm64".to_owned()
            },
            |snapshot| snapshot.service_selections[0].preparation_policy = 99,
            |snapshot| snapshot.service_selections[0].launch_identity.clear(),
            |snapshot| snapshot.service_selections.clear(),
            |snapshot| {
                snapshot
                    .service_selections
                    .push(snapshot.service_selections[0].clone())
            },
            |snapshot| snapshot.service_selections[0].service_name = "missing".to_owned(),
        ];
        for mutate in mutations {
            let mut invalid = valid.clone();
            mutate(invalid.snapshot.as_mut().expect("snapshot"));
            assert!(matches!(
                validate_declarations(&[invalid]),
                Err(ApplicationRepositoryError::InvalidState)
            ));
        }
    }

    #[test]
    fn local_development_selection_requires_a_tag_and_immutable_local_image_id() {
        let mut deployment = valid_deployment();
        let snapshot = deployment.snapshot.as_mut().expect("snapshot");
        let graph_reference = snapshot.graph.as_mut().expect("graph").services[0]
            .artifact
            .as_mut()
            .expect("artifact")
            .oci_mut()
            .expect("reference");
        graph_reference.tag = Some("dev".to_owned());
        graph_reference.digest = None;
        snapshot.service_selections[0].preparation_policy =
            ArtifactPreparationPolicy::LocalDevelopment as i32;
        snapshot.service_selections[0].launch_identity =
            "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned();

        assert!(validate_declarations(&[deployment.clone()]).is_ok());

        deployment
            .snapshot
            .as_mut()
            .expect("snapshot")
            .service_selections[0]
            .launch_identity = "dotcore/application:dev".to_owned();
        assert!(matches!(
            validate_declarations(&[deployment]),
            Err(ApplicationRepositoryError::InvalidState)
        ));
    }

    #[test]
    fn only_assigned_declarations_leave_local_development_identities_for_the_node() {
        const IMAGE: &str =
            "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let mut node_resolved = valid_deployment();
        let snapshot = node_resolved.snapshot.as_mut().expect("snapshot");
        let graph_reference = snapshot.graph.as_mut().expect("graph").services[0]
            .artifact
            .as_mut()
            .expect("artifact")
            .oci_mut()
            .expect("reference");
        graph_reference.tag = Some("dev".to_owned());
        graph_reference.digest = None;
        snapshot.service_selections[0].preparation_policy =
            ArtifactPreparationPolicy::LocalDevelopment as i32;
        snapshot.service_selections[0].launch_identity.clear();
        let service = snapshot.service_selections[0].service_name.clone();
        let pin = |selection_key: &str, launch_identity: &str| NodeResolvedLaunchIdentity {
            selection_key: selection_key.to_owned(),
            launch_identity: launch_identity.to_owned(),
        };

        assert!(validate_declaration(&node_resolved).is_ok());
        let mut projected = node_resolved.clone();
        projected.node_resolved_launch_identities = vec![pin(&service, IMAGE)];
        assert!(validate_declaration(&projected).is_ok());
        let mut deployments = Vec::new();
        upsert_declaration(&mut deployments, node_resolved.clone())
            .expect("the hosting node resolves the identity");
        assert_eq!(deployments, [node_resolved.clone()]);

        let mut digest_without_identity = valid_deployment();
        digest_without_identity
            .snapshot
            .as_mut()
            .expect("snapshot")
            .service_selections[0]
            .launch_identity
            .clear();
        for invalid in [
            digest_without_identity,
            ApplicationDeploymentDeclaration {
                node_resolved_launch_identities: vec![pin(&service, "dotcore/app:dev")],
                ..node_resolved.clone()
            },
            ApplicationDeploymentDeclaration {
                node_resolved_launch_identities: vec![pin("missing", IMAGE)],
                ..node_resolved.clone()
            },
            ApplicationDeploymentDeclaration {
                node_resolved_launch_identities: vec![pin(&service, IMAGE), pin(&service, IMAGE)],
                ..node_resolved.clone()
            },
            ApplicationDeploymentDeclaration {
                node_resolved_launch_identities: vec![pin(&service, IMAGE)],
                ..valid_deployment()
            },
        ] {
            assert!(matches!(
                validate_declaration(&invalid),
                Err(ApplicationRepositoryError::InvalidState)
            ));
        }
    }

    #[test]
    fn teardown_never_reverses_or_accepts_pause_resume() {
        let mut deployments = vec![deployment(ApplicationDeploymentDesiredState::Teardown)];
        for (target, operation) in [
            (ApplicationDeploymentDesiredState::Paused, "pause"),
            (ApplicationDeploymentDesiredState::Present, "resume"),
        ] {
            assert!(matches!(
                transition_desired_state(&mut deployments, "deployment", target, operation, 2),
                Err(ApplicationRepositoryError::InvalidTransition)
            ));
        }
        assert_eq!(
            deployments[0].desired_state,
            ApplicationDeploymentDesiredState::Teardown as i32
        );
    }

    fn deployment(
        desired_state: ApplicationDeploymentDesiredState,
    ) -> ApplicationDeploymentDeclaration {
        ApplicationDeploymentDeclaration {
            application_deployment_id: "deployment".to_owned(),
            desired_state: desired_state as i32,
            lifecycle_generation: 1,
            ..Default::default()
        }
    }

    fn valid_deployment() -> ApplicationDeploymentDeclaration {
        let mut deployment = deployment_with_route_but_no_projection();
        deployment.inference_route_id = None;
        deployment
    }

    fn deployment_with_route_but_no_projection() -> ApplicationDeploymentDeclaration {
        ApplicationDeploymentDeclaration {
            lifecycle_generation: 1,
            application_deployment_id: "deployment".to_owned(),
            application_deployment_name: "Deployment".to_owned(),
            placement: Some(dotcore_proto::dotcore::deployment::v1::ExactPlacement {
                site_node_id: "node-one".to_owned(),
                execution_target_id: "application-target".to_owned(),
            }),
            snapshot: Some(resolved_snapshot(Application {
                application_id: "application".to_owned(),
                display_name: "Application".to_owned(),
                description: String::new(),
                notes: String::new(),
                version: "1.0.0".to_owned(),
                use_cases: Vec::new(),
                preferred_accelerators: Vec::new(),
                license: None,
                graph: Some(ApplicationGraph {
                    login: Some(
                        dotcore_proto::dotcore::catalog::v1::application_graph::Login::NoLogin(
                            dotcore_proto::google::protobuf::Empty {},
                        ),
                    ),
                    services: vec![ApplicationService {
                        service_name: "service".to_owned(),
                        artifact: Some(digest_artifact(
                            Some("example.test"),
                            "application",
                            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                            None,
                        )),
                        command: vec!["application".to_owned()],
                        ports: vec![ApplicationServicePort {
                            port_name: "http".to_owned(),
                            port_number: 8080,
                        }],
                        ..Default::default()
                    }],
                    primary_endpoint: Some(ApplicationPrimaryEndpoint {
                        service_name: "service".to_owned(),
                        port_name: "http".to_owned(),
                        protocol: ApplicationEndpointProtocol::Http as i32,
                    }),
                    parameters: Vec::new(),
                    parameter_groups: Vec::new(),
                }),
            })),
            desired_state: ApplicationDeploymentDesiredState::Present as i32,
            inference_route_id: Some("route-id".to_owned()),
            published_port: 30_000,
            ..Default::default()
        }
    }

    fn resolved_snapshot(application: Application) -> ResolvedApplicationDeploymentSnapshot {
        let graph = application.graph.clone().expect("Application graph");
        ResolvedApplicationDeploymentSnapshot {
            application_id: application.application_id,
            display_name: application.display_name,
            version: application.version,
            notes: application.notes,
            graph: Some(graph),
            placement: Some(dotcore_proto::dotcore::deployment::v1::ExactPlacement {
                site_node_id: "node-one".to_owned(),
                execution_target_id: "application-target".to_owned(),
            }),
            platform: Some(dotcore_proto::dotcore::catalog::v1::OciPlatform {
                operating_system: "linux".to_owned(),
                architecture: "amd64".to_owned(),
                variant: None,
            }),
            accelerator_device_ids: Vec::new(),
            service_selections: vec![ResolvedApplicationServiceSelection {
                service_name: "service".to_owned(),
                preparation_policy: ArtifactPreparationPolicy::ImmutableRemote as i32,
                launch_identity: "example.test/application@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            }],
            parameter_values: Vec::new(),
        }
    }

    fn starting(id: &str) -> dotcore_proto::dotcore::application::v1::CurrentApplicationDeployment {
        use dotcore_proto::dotcore::application::v1::{
            ApplicationDeploymentState, ApplicationLifecycleState, ApplicationReadinessState,
            CurrentApplicationDeployment,
        };

        CurrentApplicationDeployment {
            application_deployment_id: id.to_owned(),
            state: Some(ApplicationDeploymentState {
                lifecycle_state: ApplicationLifecycleState::Starting as i32,
                readiness_state: ApplicationReadinessState::NotReady as i32,
                stage: "starting".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}
