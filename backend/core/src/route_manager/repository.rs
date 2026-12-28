//! Owner-scoped persistence operations for inference route declarations.

use std::sync::Arc;

use dotcore_domain::inference_route::{RouteShapeError, is_valid_route_name, validate_route_shape};
use dotcore_domain::valid_id;
use dotcore_proto::dotcore::{
    inference::v1::{
        CreateRouteRequest, FallbackGroup, FallbackGroupSelection, InferenceRoute,
        ReplaceRouteRequest,
    },
    model::v1::ModelDeploymentDesiredState,
    site::v1::Site,
};
use dotcore_site::{
    repository::{
        RouteSiteTransaction, ScopedSiteMutationError, SiteRepository, SiteRepositoryError,
    },
    validation::ModelShareConflict,
};

use super::CompiledRouteSnapshot;

/// Route-manager-scoped access to the shared site store.
#[derive(Clone)]
pub(crate) struct RouteDeclarationRepository {
    site: SiteRepository,
    open_site: bool,
}

impl RouteDeclarationRepository {
    /// Creates the scoped repository over the shared authoritative site.
    pub(crate) fn new(site: SiteRepository) -> Self {
        Self {
            site,
            open_site: false,
        }
    }

    pub(crate) fn with_site_access(mut self, open_site: bool) -> Self {
        self.open_site = open_site;
        self
    }

    /// Reads a compiled route snapshot without interleaving an accepted site change.
    pub(crate) fn with_compiled_snapshot<T>(
        &self,
        read: impl FnOnce(CompiledRouteSnapshot) -> T,
    ) -> Result<T, RouteRepositoryError> {
        self.site
            .with_site(|site| {
                read(CompiledRouteSnapshot::new(
                    site.inference_routes.clone(),
                    &site.model_deployments,
                ))
            })
            .map_err(site_error)
    }

    /// Registers for accepted site changes so snapshots remain current across owners.
    pub(crate) fn register_change_listener(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.site.register_change_listener()
    }

    #[cfg(test)]
    pub(crate) fn site_state_pointer(&self) -> usize {
        self.site.state_pointer()
    }

    /// Registers an owner projection synchronized with accepted site changes.
    pub(crate) fn register_change_observer(&self, observer: Arc<dyn Fn(&Site) + Send + Sync>) {
        self.site.register_change_observer(observer);
    }

    /// Persists one server-created complete route declaration.
    pub(crate) fn create(
        &self,
        request: CreateRouteRequest,
    ) -> Result<InferenceRoute, RouteRepositoryError> {
        self.site
            .mutate_inference_routes(|transaction| {
                let route = InferenceRoute {
                    inference_route_id: allocate_route_id(transaction)?,
                    name: request.name,
                    enabled: request.enabled,
                    fallback_groups: request.fallback_groups,
                    sleeping_member_policy: request.sleeping_member_policy,
                    generation: 1,
                    allow_anonymous: request.allow_anonymous,
                };
                validate_new_route(transaction, &route)?;
                validate_exposure(
                    transaction,
                    &route,
                    None,
                    self.open_site,
                    &request.confirmed_upstreams,
                )?;
                transaction.routes.push(route.clone());
                Ok(route)
            })
            .map_err(scoped_error)
    }

    /// Replaces a complete mutable route declaration at its exact generation.
    pub(crate) fn replace(
        &self,
        request: ReplaceRouteRequest,
    ) -> Result<InferenceRoute, RouteRepositoryError> {
        let ReplaceRouteRequest {
            inference_route_id,
            expected_generation,
            name,
            enabled,
            fallback_groups,
            sleeping_member_policy,
            allow_anonymous,
            confirmed_upstreams,
        } = request;
        if expected_generation == 0 {
            return Err(RouteRepositoryError::InvalidArgument(
                "expected generation must be positive".to_owned(),
            ));
        }
        self.site
            .mutate_inference_routes(|transaction| {
                let index = transaction
                    .routes
                    .iter()
                    .position(|route| route.inference_route_id == inference_route_id)
                    .ok_or_else(|| RouteRepositoryError::NotFound(inference_route_id.clone()))?;
                let existing = &transaction.routes[index];
                if existing.generation != expected_generation {
                    return Err(RouteRepositoryError::FailedPrecondition(
                        "route generation does not match the current declaration".to_owned(),
                    ));
                }
                let route = InferenceRoute {
                    inference_route_id: existing.inference_route_id.clone(),
                    name,
                    enabled,
                    fallback_groups,
                    sleeping_member_policy,
                    allow_anonymous,
                    generation: existing.generation.checked_add(1).ok_or_else(|| {
                        RouteRepositoryError::FailedPrecondition(
                            "route generation cannot be incremented".to_owned(),
                        )
                    })?,
                };
                validate_replacement_route(transaction, index, &route)?;
                validate_exposure(
                    transaction,
                    &route,
                    Some(existing),
                    self.open_site,
                    &confirmed_upstreams,
                )?;
                transaction.routes[index] = route.clone();
                Ok(route)
            })
            .map_err(scoped_error)
    }

    /// Deletes one route declaration at its exact generation.
    pub(crate) fn delete(
        &self,
        inference_route_id: &str,
        expected_generation: u64,
    ) -> Result<(), RouteRepositoryError> {
        if expected_generation == 0 {
            return Err(RouteRepositoryError::InvalidArgument(
                "expected generation must be positive".to_owned(),
            ));
        }
        self.site
            .mutate_inference_routes(|transaction| {
                let index = transaction
                    .routes
                    .iter()
                    .position(|route| route.inference_route_id == inference_route_id)
                    .ok_or_else(|| RouteRepositoryError::NotFound(inference_route_id.to_owned()))?;
                if transaction.routes[index].generation != expected_generation {
                    return Err(RouteRepositoryError::FailedPrecondition(
                        "route generation does not match the current declaration".to_owned(),
                    ));
                }
                let mut references = transaction
                    .applications
                    .iter()
                    .filter(|application| {
                        application.inference_route_id.as_deref() == Some(inference_route_id)
                    })
                    .map(|application| application.application_deployment_id.clone())
                    .collect::<Vec<_>>();
                references.sort();
                if !references.is_empty() {
                    return Err(RouteRepositoryError::ApplicationReferences(references));
                }
                transaction.routes.remove(index);
                Ok(())
            })
            .map_err(scoped_error)
    }
}

/// Declares the single-member route of a deployment's Direct exposure, inside the site update that
/// accepts the deployment.
pub(crate) fn expose_deployment(
    transaction: &mut RouteSiteTransaction<'_>,
    name: String,
    model_deployment_id: String,
    open_site: bool,
    allow_anonymous: bool,
    confirmed: bool,
) -> Result<(), RouteRepositoryError> {
    let route = InferenceRoute {
        inference_route_id: allocate_route_id(transaction)?,
        name,
        enabled: true,
        fallback_groups: vec![FallbackGroup {
            selection: FallbackGroupSelection::Single as i32,
            model_deployment_ids: vec![model_deployment_id],
        }],
        generation: 1,
        allow_anonymous,
        ..Default::default()
    };
    validate_new_route(transaction, &route)?;
    if open_site && allow_anonymous {
        return invalid("open sites cannot save an anonymous route exception");
    }
    if (open_site || allow_anonymous)
        && !confirmed
        && transaction.deployments.iter().any(|deployment| {
            deployment.model_deployment_id == route.fallback_groups[0].model_deployment_ids[0]
                && deployment.upstream_desired_configuration.is_some()
        })
    {
        return Err(confirmation_required());
    }
    transaction.routes.push(route);
    Ok(())
}

/// Route declaration persistence outcomes exposed to the route manager.
#[derive(Debug, thiserror::Error)]
pub enum RouteRepositoryError {
    #[error("Inference route name already exists: {0}")]
    NameAlreadyExists(String),

    #[error("Inference route ID collided with an existing route: {0}")]
    IdCollision(String),

    #[error("Inference route was not found: {0}")]
    NotFound(String),

    #[error("Invalid inference route: {0}")]
    InvalidArgument(String),

    #[error("Invalid inference route shape")]
    InvalidShape(#[from] RouteShapeError),

    #[error("Application deployments reference the inference route: {0:?}")]
    ApplicationReferences(Vec<String>),

    /// The change would remove a route an active model share grants, or give it an upstream
    /// member.
    #[error(transparent)]
    ModelShareConflict(ModelShareConflict),

    #[error("Inference route precondition failed: {0}")]
    FailedPrecondition(String),

    #[error("Confirm anonymous use of the upstream or friend's model on every affected route")]
    AnonymousConfirmationRequired,

    #[error("Inference route was accepted but site persistence failed: {0}")]
    Persistence(#[source] SiteRepositoryError),

    #[error("Inference route site store is unavailable")]
    Unavailable,

    #[error("Inference route site repository failed")]
    Repository(#[source] SiteRepositoryError),
}

fn validate_exposure(
    transaction: &RouteSiteTransaction<'_>,
    route: &InferenceRoute,
    previous: Option<&InferenceRoute>,
    open_site: bool,
    confirmed: &std::collections::HashMap<String, u64>,
) -> Result<(), RouteRepositoryError> {
    if open_site && route.allow_anonymous {
        return invalid("open sites cannot save an anonymous route exception");
    }
    let exposed = |r: &InferenceRoute, id: &String| {
        r.enabled
            && (open_site || r.allow_anonymous)
            && r.fallback_groups
                .iter()
                .any(|g| g.model_deployment_ids.contains(id))
    };
    for deployment in transaction.deployments {
        let id = &deployment.model_deployment_id;
        if deployment.upstream_desired_configuration.is_some()
            && exposed(route, id)
            && !previous.is_some_and(|old| exposed(old, id))
            && confirmed.get(id) != Some(&deployment.lifecycle_generation)
        {
            return Err(confirmation_required());
        }
    }
    Ok(())
}

fn confirmation_required() -> RouteRepositoryError {
    RouteRepositoryError::AnonymousConfirmationRequired
}

fn validate_new_route(
    transaction: &RouteSiteTransaction<'_>,
    route: &InferenceRoute,
) -> Result<(), RouteRepositoryError> {
    if transaction
        .routes
        .iter()
        .any(|existing| existing.inference_route_id == route.inference_route_id)
    {
        return Err(RouteRepositoryError::IdCollision(
            route.inference_route_id.clone(),
        ));
    }
    validate_route(transaction, route, None)
}

fn validate_replacement_route(
    transaction: &RouteSiteTransaction<'_>,
    index: usize,
    route: &InferenceRoute,
) -> Result<(), RouteRepositoryError> {
    validate_route(transaction, route, Some(index))
}

fn validate_route(
    transaction: &RouteSiteTransaction<'_>,
    route: &InferenceRoute,
    replacing_index: Option<usize>,
) -> Result<(), RouteRepositoryError> {
    if !valid_id(&route.inference_route_id) {
        return invalid("route ID must match [a-z][a-z0-9-]{0,62}");
    }
    if !is_valid_route_name(&route.name) {
        return invalid("route name must match [a-z][a-z0-9.-]{0,62}");
    }
    if route.generation == 0 {
        return invalid("route generation must be positive");
    }
    if transaction
        .routes
        .iter()
        .enumerate()
        .any(|(index, existing)| Some(index) != replacing_index && existing.name == route.name)
    {
        return Err(RouteRepositoryError::NameAlreadyExists(route.name.clone()));
    }
    validate_route_shape(route)?;
    for group in &route.fallback_groups {
        for deployment_id in &group.model_deployment_ids {
            let deployment = transaction
                .deployments
                .iter()
                .find(|deployment| deployment.model_deployment_id == *deployment_id)
                .ok_or_else(|| {
                    RouteRepositoryError::InvalidArgument(format!(
                        "Model deployment {deployment_id:?} does not exist"
                    ))
                })?;
            if deployment.desired_state() == ModelDeploymentDesiredState::Teardown {
                return invalid("a tearing-down model deployment cannot be routed");
            }
        }
    }
    Ok(())
}

fn allocate_route_id(
    transaction: &mut RouteSiteTransaction<'_>,
) -> Result<String, RouteRepositoryError> {
    transaction.allocate_route_id().ok_or_else(|| {
        RouteRepositoryError::FailedPrecondition(
            "the site has used all route identities".to_owned(),
        )
    })
}

fn invalid<T>(message: impl Into<String>) -> Result<T, RouteRepositoryError> {
    Err(RouteRepositoryError::InvalidArgument(message.into()))
}

fn scoped_error(error: ScopedSiteMutationError<RouteRepositoryError>) -> RouteRepositoryError {
    match error {
        ScopedSiteMutationError::Owner(error) => error,
        ScopedSiteMutationError::Repository(error) => site_error(error),
    }
}

fn site_error(error: SiteRepositoryError) -> RouteRepositoryError {
    match error {
        SiteRepositoryError::Storage(error) => {
            RouteRepositoryError::Persistence(SiteRepositoryError::Storage(error))
        }
        SiteRepositoryError::Unavailable => RouteRepositoryError::Unavailable,
        SiteRepositoryError::ModelShareConflict(conflict) => {
            RouteRepositoryError::ModelShareConflict(conflict)
        }
        error => RouteRepositoryError::Repository(error),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use anyhow::anyhow;
    use dotcore_proto::dotcore::{
        access::v1::ModelShare,
        application::v1::{
            ApplicationDeploymentDeclaration, ApplicationDeploymentDesiredState,
            ResolvedApplicationDeploymentSnapshot,
        },
        catalog::v1::{ModelParallelShape, OciPlatform},
        deployment::v1::ExactPlacement,
        inference::v1::{
            CreateRouteRequest, FallbackGroup, FallbackGroupSelection, InferenceRoute,
        },
        model::v1::{
            ModelDeploymentDeclaration, ModelDeploymentDesiredState,
            ModelDeploymentLifecycleTransition,
        },
        site::v1::{
            ApplicationRuntimeBinding, ExecutionTarget, ModelRuntimeBinding,
            SimulatedApplicationRuntimeAdapter, SimulatedRuntimeAdapter, SimulatedRuntimeScenario,
            Site, SiteManagerRole, SiteNode, application_runtime_binding, execution_target,
            model_runtime_binding,
        },
    };
    use dotcore_site::{
        persistence::SiteStorageError,
        repository::{RouteSiteTransaction, SiteRepository, SiteRepositoryError, SiteWriteFault},
    };

    use super::{RouteRepositoryError, site_error, validate_route};

    #[test]
    fn site_repository_categories_preserve_expected_route_error_boundaries() {
        let cases = [
            SiteRepositoryError::InvalidSite(anyhow!("internal site validation diagnostic")),
            SiteRepositoryError::Yaml(dotcore_proto::yaml::RestrictedYamlError::DocumentCount {
                count: 2,
                location: None,
            }),
            SiteRepositoryError::SerializeYaml(
                dotcore_proto::yaml::RestrictedYamlError::DocumentCount {
                    count: 2,
                    location: None,
                },
            ),
        ];

        for site in cases {
            let error = site_error(site);
            assert_eq!(error.to_string(), "Inference route site repository failed");
            let source = error.source().expect("retained site repository source");
            assert!(source.downcast_ref::<SiteRepositoryError>().is_some());
            assert!(!error.to_string().contains("internal"));
        }

        let storage = site_error(SiteRepositoryError::Storage(SiteStorageError::Storage(
            anyhow!("internal site persistence diagnostic"),
        )));
        assert!(matches!(storage, RouteRepositoryError::Persistence(_)));
        assert_eq!(
            storage
                .source()
                .expect("retained site persistence source")
                .to_string(),
            "Desired site storage failed: site storage failed: internal site persistence diagnostic"
        );

        let unavailable = site_error(SiteRepositoryError::Unavailable);
        assert!(matches!(unavailable, RouteRepositoryError::Unavailable));
        assert!(unavailable.source().is_none());
    }

    #[test]
    fn route_names_allow_periods_while_route_ids_do_not() {
        assert!(validate_route_fixture(route("route-1", "claude-3.5-sonnet")).is_ok());

        let error = validate_route_fixture(route("route-1", ".claude"))
            .expect_err("a period-leading route name must be rejected");
        assert_eq!(
            error.to_string(),
            "Invalid inference route: route name must match [a-z][a-z0-9.-]{0,62}"
        );

        let error = validate_route_fixture(route("route.1", "claude"))
            .expect_err("a period in the route ID must be rejected");
        assert_eq!(
            error.to_string(),
            "Invalid inference route: route ID must match [a-z][a-z0-9-]{0,62}"
        );
    }

    #[test]
    fn application_binding_persistence_winner_blocks_route_deletion_without_state_delta() {
        let directory = crate::test_support::canonical_tempdir().expect("Site directory");
        let path = directory.path().join("site.yaml");
        let original = routed_site();
        std::fs::write(
            &path,
            dotcore_proto::yaml::to_string(&original).expect("desired site YAML"),
        )
        .expect("desired site fixture");
        let site = SiteRepository::load(&path, crate::test_support::site_declaration_rules())
            .expect("desired site");
        let routes = super::RouteDeclarationRepository::new(site.clone());

        site.mutate_application_deployments(|deployments| {
            deployments.push(route_bound_application("application-two"));
            deployments.push(route_bound_application("application-one"));
            Ok::<(), std::convert::Infallible>(())
        })
        .expect("Application binding persistence wins");
        let before_route_deletion = site.snapshot().expect("Site before route deletion");
        let persisted_before_route_deletion =
            std::fs::read(&path).expect("Site before route deletion");
        let route_deletion = routes.delete("route-one", 1);
        let after_route_deletion = site.snapshot().expect("Site after rejected route deletion");

        assert!(matches!(
            route_deletion,
            Err(RouteRepositoryError::ApplicationReferences(references))
                if references == ["application-one", "application-two"]
        ));
        assert_eq!(after_route_deletion, before_route_deletion);
        assert_eq!(
            std::fs::read(&path).expect("Site after rejected route deletion"),
            persisted_before_route_deletion
        );
    }

    #[test]
    fn an_active_model_share_refuses_deleting_its_route_naming_the_share() {
        let directory = crate::test_support::canonical_tempdir().expect("Site directory");
        let path = directory.path().join("site.yaml");
        let mut original = routed_site();
        original.model_shares = vec![ModelShare {
            model_share_id: "share-1".to_owned(),
            inference_route_id: "route-one".to_owned(),
            shared_name: "shared-model".to_owned(),
            shared_with: "A friend".to_owned(),
            token_sha256: "0".repeat(64),
            created_at: Some(Default::default()),
            ..Default::default()
        }];
        std::fs::write(
            &path,
            dotcore_proto::yaml::to_string(&original).expect("desired site YAML"),
        )
        .expect("desired site fixture");
        let site = SiteRepository::load(&path, crate::test_support::site_declaration_rules())
            .expect("desired site");

        let deletion = super::RouteDeclarationRepository::new(site.clone()).delete("route-one", 1);

        let Err(RouteRepositoryError::ModelShareConflict(conflict)) = deletion else {
            panic!("model share conflict, got {deletion:?}");
        };
        assert_eq!(conflict.model_share_id, "share-1");
        assert_eq!(site.snapshot().expect("site after refusal"), original);
    }

    #[test]
    fn a_recreated_route_gets_a_new_identity_even_after_the_highest_is_deleted_and_reloaded() {
        let directory = crate::test_support::canonical_tempdir().expect("Site directory");
        let path = directory.path().join("site.yaml");
        write_site(&path, &routed_site());
        let routes = load_routes(&path);
        assert_eq!(create_route(&routes, "chat"), "route-1");
        assert_eq!(create_route(&routes, "code"), "route-2");

        routes.delete("route-1", 1).expect("deleted lower route");
        assert_eq!(create_route(&routes, "chat"), "route-3");
        routes.delete("route-3", 1).expect("deleted highest route");
        drop(routes);

        assert_eq!(create_route(&load_routes(&path), "chat"), "route-4");
    }

    #[test]
    fn deleting_a_hand_written_route_never_frees_its_identity() {
        let directory = crate::test_support::canonical_tempdir().expect("Site directory");
        let path = directory.path().join("site.yaml");
        let mut site = routed_site();
        site.inference_routes.push(InferenceRoute {
            inference_route_id: "route-7".to_owned(),
            name: "chat".to_owned(),
            ..site.inference_routes[0].clone()
        });
        write_site(&path, &site);
        load_routes(&path)
            .delete("route-7", 1)
            .expect("deleted hand-written route");

        assert_eq!(create_route(&load_routes(&path), "chat"), "route-8");
    }

    #[test]
    fn failed_route_writes_never_free_an_identity() {
        let directory = crate::test_support::canonical_tempdir().expect("Site directory");
        let path = directory.path().join("site.yaml");
        write_site(&path, &routed_site());
        let (site, faults) =
            SiteRepository::load_with_write_faults_for_test(&path).expect("desired site");
        let routes = super::RouteDeclarationRepository::new(site);

        faults.push(SiteWriteFault::Storage);
        assert!(matches!(
            routes.create(route_request("chat")),
            Err(RouteRepositoryError::Persistence(_))
        ));
        // The failed creation stays accepted in memory, so it can be deleted.
        routes.delete("route-1", 1).expect("deleted unsaved route");
        assert_eq!(create_route(&routes, "chat"), "route-2");

        faults.push(SiteWriteFault::Storage);
        assert!(matches!(
            routes.delete("route-2", 1),
            Err(RouteRepositoryError::Persistence(_))
        ));
        assert_eq!(create_route(&routes, "chat"), "route-3");
        drop(routes);

        assert_eq!(create_route(&load_routes(&path), "code"), "route-4");
    }

    #[test]
    fn anonymous_access_is_opt_in_and_follows_route_identity() {
        let dir = crate::test_support::canonical_tempdir().unwrap();
        let path = dir.path().join("site.yaml");
        write_site(&path, &routed_site());
        let routes = load_routes(&path);
        let request = route_request("private");
        let route = routes.create(request.clone()).unwrap();
        assert!(!route.allow_anonymous);
        let opened = routes
            .replace(super::ReplaceRouteRequest {
                inference_route_id: route.inference_route_id.clone(),
                expected_generation: route.generation,
                name: "open".into(),
                enabled: true,
                fallback_groups: request.fallback_groups,
                allow_anonymous: true,
                ..Default::default()
            })
            .unwrap();
        assert!(opened.allow_anonymous);
        let routes = load_routes(&path);
        routes
            .delete(&route.inference_route_id, opened.generation)
            .unwrap();
        assert!(
            !routes
                .create(route_request("open"))
                .unwrap()
                .allow_anonymous
        );
    }

    fn write_site(path: &std::path::Path, site: &Site) {
        std::fs::write(
            path,
            dotcore_proto::yaml::to_string(site).expect("desired site YAML"),
        )
        .expect("desired site fixture");
    }

    fn load_routes(path: &std::path::Path) -> super::RouteDeclarationRepository {
        super::RouteDeclarationRepository::new(
            SiteRepository::load(path, crate::test_support::site_declaration_rules())
                .expect("desired site"),
        )
    }

    fn create_route(routes: &super::RouteDeclarationRepository, name: &str) -> String {
        routes
            .create(route_request(name))
            .expect("created route")
            .inference_route_id
    }

    fn route_request(name: &str) -> CreateRouteRequest {
        CreateRouteRequest {
            name: name.to_owned(),
            enabled: true,
            fallback_groups: vec![FallbackGroup {
                selection: FallbackGroupSelection::Single as i32,
                model_deployment_ids: vec!["deployment-one".to_owned()],
            }],
            ..Default::default()
        }
    }

    /// A site with one model deployment on a simulated target, the sole-member route serving it,
    /// and an application target for route-bound applications.
    fn routed_site() -> Site {
        let simulated_platform = || OciPlatform {
            operating_system: "linux".to_owned(),
            architecture: "amd64".to_owned(),
            variant: None,
        };
        Site {
            site_id: "site-one".to_owned(),
            nodes: vec![SiteNode {
                node_id: "node-one".to_owned(),
                host: "127.0.0.1".to_owned(),
                display_name: "Node One".to_owned(),
                site_manager: Some(SiteManagerRole {}),
                manager_host: String::new(),
            }],
            deployment_identity_allocator: Some(crate::test_support::identity_allocator()),
            execution_targets: vec![
                ExecutionTarget {
                    execution_target_id: "target-one".to_owned(),
                    display_name: "target-one".to_owned(),
                    site_node_id: "node-one".to_owned(),
                    runtime_binding: Some(execution_target::RuntimeBinding::ModelRuntime(
                        ModelRuntimeBinding {
                            adapter: Some(model_runtime_binding::Adapter::SimulatedRuntime(
                                SimulatedRuntimeAdapter {
                                    default_scenario: Some(SimulatedRuntimeScenario::default()),
                                    deployment_scenarios: Vec::new(),
                                },
                            )),
                        },
                    )),
                    platform: Some(simulated_platform()),
                    accelerator_device_ids: vec![
                        "GPU-00000000-0000-0000-0000-000000005090".to_owned(),
                    ],
                },
                ExecutionTarget {
                    execution_target_id: "application-target".to_owned(),
                    display_name: "application-target".to_owned(),
                    site_node_id: "node-one".to_owned(),
                    runtime_binding: Some(execution_target::RuntimeBinding::ApplicationRuntime(
                        ApplicationRuntimeBinding {
                            adapter: Some(application_runtime_binding::Adapter::SimulatedRuntime(
                                SimulatedApplicationRuntimeAdapter {},
                            )),
                        },
                    )),
                    platform: Some(simulated_platform()),
                    ..Default::default()
                },
            ],
            model_deployments: vec![ModelDeploymentDeclaration {
                model_deployment_id: "deployment-one".to_owned(),
                model_deployment_name: "Model".to_owned(),
                placement: Some(ExactPlacement {
                    site_node_id: "node-one".to_owned(),
                    execution_target_id: "target-one".to_owned(),
                }),
                requested_parallel_shape: ModelParallelShape::One as i32,
                snapshot: Some(crate::test_support::local_model_snapshot("model-one")),
                desired_state: ModelDeploymentDesiredState::Present as i32,
                lifecycle_generation: 1,
                lifecycle_transition: ModelDeploymentLifecycleTransition::Create as i32,
                ..Default::default()
            }],
            inference_routes: vec![InferenceRoute {
                inference_route_id: "route-one".to_owned(),
                name: "route-one".to_owned(),
                enabled: true,
                fallback_groups: vec![FallbackGroup {
                    selection: FallbackGroupSelection::Single as i32,
                    model_deployment_ids: vec!["deployment-one".to_owned()],
                }],
                generation: 1,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn route_bound_application(
        application_deployment_id: &str,
    ) -> ApplicationDeploymentDeclaration {
        let placement = ExactPlacement {
            site_node_id: "node-one".to_owned(),
            execution_target_id: "application-target".to_owned(),
        };
        ApplicationDeploymentDeclaration {
            lifecycle_generation: 1,
            application_deployment_id: application_deployment_id.to_owned(),
            application_deployment_name: format!("Application {application_deployment_id}"),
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
            inference_route_id: Some("route-one".to_owned()),
            ..Default::default()
        }
    }

    fn route(route_id: &str, name: &str) -> InferenceRoute {
        InferenceRoute {
            inference_route_id: route_id.to_owned(),
            name: name.to_owned(),
            enabled: true,
            fallback_groups: vec![FallbackGroup {
                selection: FallbackGroupSelection::Single as i32,
                model_deployment_ids: vec!["dep-1".to_owned()],
            }],
            generation: 1,
            ..Default::default()
        }
    }

    fn validate_route_fixture(route: InferenceRoute) -> Result<(), RouteRepositoryError> {
        let deployments = [ModelDeploymentDeclaration {
            model_deployment_id: "dep-1".to_owned(),
            desired_state: ModelDeploymentDesiredState::Present as i32,
            ..Default::default()
        }];
        let transaction = RouteSiteTransaction {
            site_id: "site",
            deployments: &deployments,
            applications: &[],
            routes: &mut Vec::new(),
            allocator: &mut None,
        };
        validate_route(&transaction, &route, None)
    }
}
