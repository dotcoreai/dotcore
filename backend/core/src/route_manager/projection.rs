//! Immutable desired-route snapshots and transient availability projection.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use dotcore_catalog::shared_parameters::CONTEXT_PER_REQUEST_PARAMETER_ID;
use dotcore_domain::deployment::{
    ModelDeploymentId,
    declaration::{declared_image_support, declared_request_kinds, declared_text_support},
};
use dotcore_proto::dotcore::{
    catalog::v1::{InferenceRequestKind, ModelInputModality},
    inference::v1::{
        FallbackGroupAvailability, InferenceRoute, InferenceRouteAvailability,
        InferenceRouteMemberAvailability, InferenceRouteMemberExclusionReason,
        InferenceRouteUnavailabilityReason,
    },
    model::v1::{ModelDeploymentDeclaration, model_deployment_snapshot::Source},
};

use crate::serving_state::{
    ServingTarget, ServingTargetEligibility, ServingTargetsSource, wake::WakeableDeployments,
};

/// One complete immutable set of compiled desired route declarations, with the request kinds,
/// input modalities and context per request each route's members declare.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CompiledRouteSnapshot {
    routes: Arc<[InferenceRoute]>,

    // Carried across accepted snapshots only while a route ID remains present.
    continuity: BTreeMap<String, Arc<()>>,
    anonymous: BTreeMap<String, Arc<()>>,

    /// What each route member declares it serves, keyed by deployment id, whether or not it is
    /// ready.
    members: Arc<BTreeMap<String, DeclaredMember>>,

    /// Request kinds any member of a route declares, keyed by route id, whether or not the
    /// member is ready.
    request_kinds: Arc<BTreeMap<String, BTreeSet<InferenceRequestKind>>>,

    /// Smallest context per request a route's members declare, keyed by route id, whether or not
    /// the member is ready. A route none of whose members declares one has no entry.
    context_per_request: Arc<BTreeMap<String, u64>>,

    /// Context per request each declared deployment resolved, keyed by deployment id. A
    /// deployment that declares none has no entry.
    member_context_per_request: Arc<BTreeMap<String, u64>>,
}

impl CompiledRouteSnapshot {
    /// Compiles all accepted desired declarations into one immutable snapshot, taking member
    /// request kinds and context per request from the declared model deployments.
    pub(crate) fn new(
        mut routes: Vec<InferenceRoute>,
        deployments: &[ModelDeploymentDeclaration],
    ) -> Self {
        routes.sort_by(|left, right| left.name.cmp(&right.name));
        let deployments = deployments
            .iter()
            .map(|deployment| (deployment.model_deployment_id.as_str(), deployment))
            .collect::<BTreeMap<_, _>>();
        let members = |route: &InferenceRoute| {
            route
                .fallback_groups
                .iter()
                .flat_map(|group| &group.model_deployment_ids)
                .filter_map(|model_deployment_id| deployments.get(model_deployment_id.as_str()))
                .copied()
                .collect::<Vec<_>>()
        };
        let mut request_kinds = BTreeMap::new();
        let mut context_per_request = BTreeMap::new();
        let mut declared = BTreeMap::new();
        for route in &routes {
            let members = members(route);
            for deployment in &members {
                declared.insert(
                    deployment.model_deployment_id.clone(),
                    DeclaredMember {
                        lifecycle_generation: deployment.lifecycle_generation,
                        request_kinds: declared_request_kinds(deployment),
                        supports_text: declared_text_support(deployment),
                        supports_image: declared_image_support(deployment),
                        local: deployment.snapshot.as_ref().is_some_and(|snapshot| {
                            matches!(snapshot.source, Some(Source::Local(_)))
                        }),
                    },
                );
            }
            let kinds = members
                .iter()
                .flat_map(|deployment| declared_request_kinds(deployment))
                .collect();
            request_kinds.insert(route.inference_route_id.clone(), kinds);
            if let Some(context) = members
                .iter()
                .filter_map(|deployment| declared_context_per_request(deployment))
                .min()
            {
                context_per_request.insert(route.inference_route_id.clone(), context);
            }
        }
        let member_context_per_request = deployments
            .iter()
            .filter_map(|(deployment_id, deployment)| {
                declared_context_per_request(deployment)
                    .map(|context| ((*deployment_id).to_owned(), context))
            })
            .collect();
        Self {
            anonymous: routes
                .iter()
                .filter(|r| r.enabled && r.allow_anonymous)
                .map(|r| (r.inference_route_id.clone(), Arc::new(())))
                .collect(),
            continuity: routes
                .iter()
                .map(|route| (route.inference_route_id.clone(), Arc::new(())))
                .collect(),
            routes: Arc::from(routes),
            members: Arc::new(declared),
            request_kinds: Arc::new(request_kinds),
            context_per_request: Arc::new(context_per_request),
            member_context_per_request: Arc::new(member_context_per_request),
        }
    }

    pub(crate) fn matches_upstream(&self, id: &str, generation: u64) -> bool {
        self.members
            .get(id)
            .is_some_and(|m| !m.local && m.lifecycle_generation == generation)
    }

    // Snapshot equality compares the declaration, not the address of a continuity token.
    pub(super) fn inherit_continuity(&mut self, previous: &Self) {
        for (id, token) in &mut self.anonymous {
            if let Some(previous) = previous.anonymous.get(id) {
                *token = Arc::clone(previous);
            }
        }
        for (id, token) in &mut self.continuity {
            if let Some(previous) = previous.continuity.get(id) {
                *token = Arc::clone(previous);
            }
        }
    }

    /// Identifies one uninterrupted period of anonymous access to a route.
    pub(crate) fn anonymous_access(&self, id: &str) -> Option<&Arc<()>> {
        self.anonymous.get(id)
    }

    /// Whether the route has been present in every accepted snapshot since `previous`.
    pub(crate) fn continues_route(&self, previous: &Self, route_id: &str) -> bool {
        self.continuity
            .get(route_id)
            .zip(previous.continuity.get(route_id))
            .is_some_and(|(now, then)| Arc::ptr_eq(now, then))
    }

    /// Returns routes in callable-name order for management projection.
    pub(crate) fn routes(&self) -> &[InferenceRoute] {
        &self.routes
    }

    /// Finds one route by its opaque management identity.
    pub(crate) fn by_id(&self, inference_route_id: &str) -> Option<&InferenceRoute> {
        self.routes
            .iter()
            .find(|route| route.inference_route_id == inference_route_id)
    }

    /// Returns the request kinds any member of the route declares, ready or not; empty for an
    /// unknown route.
    pub(crate) fn request_kinds(&self, inference_route_id: &str) -> BTreeSet<InferenceRequestKind> {
        self.request_kinds
            .get(inference_route_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether route member `deployment_id` declares that it serves `kind`, with image input when
    /// `requires_image`, ready or not; false for a deployment no route names.
    pub(crate) fn member_declares(
        &self,
        deployment_id: &str,
        kind: InferenceRequestKind,
        requires_image: bool,
    ) -> bool {
        self.members.get(deployment_id).is_some_and(|member| {
            member.request_kinds.contains(&kind) && (!requires_image || member.supports_image)
        })
    }

    /// Whether this member runs on one of the site's own nodes.
    pub(crate) fn member_is_local(&self, deployment_id: &str) -> bool {
        self.members
            .get(deployment_id)
            .is_some_and(|member| member.local)
    }

    /// Returns the largest context one request may use on the route, in tokens: the smallest
    /// context per request its members declare, ready or not. None when no member declares one
    /// or the route is unknown.
    pub(crate) fn context_per_request(&self, inference_route_id: &str) -> Option<u64> {
        self.context_per_request.get(inference_route_id).copied()
    }

    /// Returns the context per request one declared deployment resolved, in tokens. None when it
    /// declares none or isn't declared.
    pub(crate) fn member_context_per_request(&self, model_deployment_id: &str) -> Option<u64> {
        self.member_context_per_request
            .get(model_deployment_id)
            .copied()
    }

    /// Returns the input modalities route member `deployment_id` declares, ready or not; empty for
    /// a deployment no route names.
    fn member_modalities(&self, deployment_id: &str) -> Vec<i32> {
        self.members
            .get(deployment_id)
            .map(|member| modalities(member.supports_text, member.supports_image))
            .unwrap_or_default()
    }
}

/// What one route member's declaration says it serves.
#[derive(Clone, Debug, PartialEq)]
struct DeclaredMember {
    lifecycle_generation: u64,
    request_kinds: BTreeSet<InferenceRequestKind>,
    supports_text: bool,
    supports_image: bool,
    local: bool,
}

/// Returns the context per request a local deployment's snapshot resolved, in tokens. Upstream
/// deployments and engines without a context per request declare none.
fn declared_context_per_request(declaration: &ModelDeploymentDeclaration) -> Option<u64> {
    let Some(Source::Local(local)) = declaration
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.source.as_ref())
    else {
        return None;
    };
    crate::inference::unsigned_parameter_value(
        local.engine_parameter_values.as_ref()?,
        CONTEXT_PER_REQUEST_PARAMETER_ID,
    )
}

/// Private source for controller-published READY target capability evidence, and for the
/// sleeping members the model scheduler publishes.
#[derive(Clone)]
pub(crate) struct RouteAvailabilityTargetsSource {
    source: ServingTargetsSource,

    /// Deployments a request still reaches by waking them, when the model scheduler runs.
    sleeping: Option<WakeableDeployments>,
}

impl RouteAvailabilityTargetsSource {
    /// Creates a read-only target evidence source from the inference controller.
    pub(crate) fn new(source: ServingTargetsSource) -> Self {
        Self {
            source,
            sleeping: None,
        }
    }

    /// Shows members in `sleeping` that aren't ready as sleeping, waking on request.
    pub(crate) fn with_sleeping_members(mut self, sleeping: WakeableDeployments) -> Self {
        self.sleeping = Some(sleeping);
        self
    }

    /// Derives the current availability of one immutable desired route, taking a sleeping
    /// member's input modalities from what it declares in `routes`.
    pub(crate) fn availability(
        &self,
        route: &InferenceRoute,
        routes: &CompiledRouteSnapshot,
    ) -> InferenceRouteAvailability {
        let snapshot = self.source.snapshot();
        let targets = snapshot
            .targets
            .iter()
            .map(ServingTarget::route_eligibility)
            .collect::<Vec<_>>();
        let sleeping = self
            .sleeping
            .as_ref()
            .map(WakeableDeployments::current)
            .unwrap_or_default();
        availability_for_eligible_targets(route, &targets, &sleeping, routes)
    }
}

/// A route is available when it is enabled and a text-capable member is ready, or sleeps and wakes
/// on request. Members report only what they serve now, so a sleeping member stays ineligible.
fn availability_for_eligible_targets(
    route: &InferenceRoute,
    targets: &[ServingTargetEligibility],
    sleeping: &BTreeSet<ModelDeploymentId>,
    routes: &CompiledRouteSnapshot,
) -> InferenceRouteAvailability {
    let eligible = eligible_modalities(targets);
    let fallback_groups = route
        .fallback_groups
        .iter()
        .enumerate()
        .map(|(index, group)| FallbackGroupAvailability {
            fallback_group_index: u32::try_from(index)
                .expect("validated route group count fits u32"),
            members: group
                .model_deployment_ids
                .iter()
                .map(|model_deployment_id| {
                    member_availability(
                        model_deployment_id,
                        eligible.get(model_deployment_id),
                        sleeping.contains(&ModelDeploymentId(model_deployment_id.clone())),
                    )
                })
                .collect(),
        })
        .collect::<Vec<_>>();
    let available_input_modalities = route_modalities(route, &eligible, sleeping, routes);
    let has_text = available_input_modalities.contains(&(ModelInputModality::Text as i32));
    let exclusion_reasons = if !route.enabled {
        vec![InferenceRouteUnavailabilityReason::Disabled as i32]
    } else if !has_text {
        vec![InferenceRouteUnavailabilityReason::NoEligibleTextMember as i32]
    } else {
        Vec::new()
    };
    InferenceRouteAvailability {
        available: route.enabled && has_text,
        available_input_modalities,
        exclusion_reasons,
        fallback_groups,
    }
}

fn eligible_modalities(targets: &[ServingTargetEligibility]) -> BTreeMap<String, Vec<i32>> {
    targets
        .iter()
        .filter(|target| target.eligible)
        .map(|target| {
            (
                target.deployment_id.0.clone(),
                modalities(target.supports_text, target.supports_image),
            )
        })
        .collect()
}

/// One member's availability: eligible when it has a ready target, otherwise excluded as sleeping
/// when a request wakes it, or as not ready.
fn member_availability(
    model_deployment_id: &str,
    modalities: Option<&Vec<i32>>,
    sleeping: bool,
) -> InferenceRouteMemberAvailability {
    match modalities {
        Some(available_input_modalities) => InferenceRouteMemberAvailability {
            model_deployment_id: model_deployment_id.to_owned(),
            eligible: true,
            available_input_modalities: available_input_modalities.clone(),
            exclusion_reasons: Vec::new(),
        },
        None => InferenceRouteMemberAvailability {
            model_deployment_id: model_deployment_id.to_owned(),
            eligible: false,
            available_input_modalities: Vec::new(),
            exclusion_reasons: vec![if sleeping {
                InferenceRouteMemberExclusionReason::SleepingWakesOnRequest as i32
            } else {
                InferenceRouteMemberExclusionReason::ModelDeploymentNotReady as i32
            }],
        },
    }
}

/// The input modalities the route serves now or by waking a member: what its ready members serve
/// and what its sleeping members declare, in member order.
fn route_modalities(
    route: &InferenceRoute,
    eligible: &BTreeMap<String, Vec<i32>>,
    sleeping: &BTreeSet<ModelDeploymentId>,
    routes: &CompiledRouteSnapshot,
) -> Vec<i32> {
    let mut available = Vec::new();
    for model_deployment_id in route
        .fallback_groups
        .iter()
        .flat_map(|group| &group.model_deployment_ids)
    {
        let member = match eligible.get(model_deployment_id) {
            Some(modalities) => modalities.clone(),
            None if sleeping.contains(&ModelDeploymentId(model_deployment_id.clone())) => {
                routes.member_modalities(model_deployment_id)
            }
            None => Vec::new(),
        };
        for modality in member {
            if !available.contains(&modality) {
                available.push(modality);
            }
        }
    }
    available
}

fn modalities(supports_text: bool, supports_image: bool) -> Vec<i32> {
    let mut modalities = Vec::new();
    if supports_text {
        modalities.push(ModelInputModality::Text as i32);
    }
    if supports_image {
        modalities.push(ModelInputModality::Image as i32);
    }
    modalities
}

#[cfg(test)]
mod tests {
    use dotcore_domain::deployment::ModelDeploymentId;
    use dotcore_proto::dotcore::{
        catalog::v1::parameter_value,
        inference::v1::{FallbackGroup, FallbackGroupSelection, InferenceRoute},
        model::v1::{
            ModelDeploymentSnapshot, UpstreamModelDesiredConfiguration,
            UpstreamModelInputCapabilities,
        },
    };
    use dotcore_runtime::LoopbackEndpoint;

    use super::*;
    use crate::serving_state::ServingTargetEligibility;
    use crate::serving_state::deployment_id_for_test;

    #[test]
    fn route_policy_uses_identical_ready_data_from_generic_targets_with_opaque_dispatch() {
        let route = InferenceRoute {
            inference_route_id: "route-id".to_owned(),
            name: "route".to_owned(),
            enabled: true,
            fallback_groups: vec![FallbackGroup {
                selection: FallbackGroupSelection::Single as i32,
                model_deployment_ids: vec!["deployment".to_owned()],
            }],
            generation: 7,
            ..Default::default()
        };
        let docker_dispatch = FakeReadyTarget {
            ready: ready_target(),
            dispatch: LoopbackEndpoint {
                port_name: "http".to_owned(),
                host_port: 8080,
            },
        };
        let simulated_dispatch = FakeReadyTarget {
            ready: ready_target(),
            dispatch: "simulated dispatch detail".to_owned(),
        };

        let docker = availability_for(&route, &[docker_dispatch]);
        let simulated = availability_for(&route, &[simulated_dispatch]);

        assert_eq!(docker, simulated);
        assert!(docker.available);
    }

    #[test]
    fn route_policy_excludes_ineligible_deployment_members() {
        let route = InferenceRoute {
            inference_route_id: "route-id".to_owned(),
            name: "route".to_owned(),
            enabled: true,
            fallback_groups: vec![FallbackGroup {
                selection: FallbackGroupSelection::Single as i32,
                model_deployment_ids: vec!["deployment".to_owned()],
            }],
            generation: 7,
            ..Default::default()
        };
        let availability = availability_for_eligible_targets(
            &route,
            &[ServingTargetEligibility {
                deployment_id: ModelDeploymentId("deployment".to_owned()),
                eligible: false,
                supports_text: true,
                supports_image: true,
            }],
            &BTreeSet::new(),
            &CompiledRouteSnapshot::default(),
        );

        assert!(!availability.available);
        assert!(!availability.fallback_groups[0].members[0].eligible);
    }

    #[test]
    fn members_that_wake_on_request_show_as_sleeping_until_ready() {
        let route = route("route", &[&["ready", "sleeping"], &["stopped"]]);
        let ready = ServingTargetEligibility {
            deployment_id: ModelDeploymentId("ready".to_owned()),
            ..ready_target()
        };
        let routes = snapshot(
            &route,
            [
                local_deployment("ready", 4_096),
                local_deployment("sleeping", 4_096),
                local_deployment("stopped", 4_096),
            ],
        );
        let sleeping = BTreeSet::from(["sleeping", "ready"].map(deployment_id_for_test));

        let availability = availability_for_eligible_targets(&route, &[ready], &sleeping, &routes);

        let text = vec![ModelInputModality::Text as i32];
        assert_eq!(
            availability,
            InferenceRouteAvailability {
                available: true,
                available_input_modalities: text.clone(),
                exclusion_reasons: Vec::new(),
                fallback_groups: vec![
                    FallbackGroupAvailability {
                        fallback_group_index: 0,
                        members: vec![
                            InferenceRouteMemberAvailability {
                                model_deployment_id: "ready".to_owned(),
                                eligible: true,
                                available_input_modalities: text,
                                exclusion_reasons: Vec::new(),
                            },
                            excluded(
                                "sleeping",
                                InferenceRouteMemberExclusionReason::SleepingWakesOnRequest
                            ),
                        ],
                    },
                    FallbackGroupAvailability {
                        fallback_group_index: 1,
                        members: vec![excluded(
                            "stopped",
                            InferenceRouteMemberExclusionReason::ModelDeploymentNotReady
                        )],
                    },
                ],
            }
        );
    }

    #[test]
    fn a_route_whose_members_all_sleep_and_wake_on_request_is_available() {
        let route = route("route", &[&["first", "second"]]);
        let routes = snapshot(
            &route,
            [local_deployment("first", 4_096), image_deployment("second")],
        );
        let sleeping = BTreeSet::from(["first", "second"].map(deployment_id_for_test));

        let availability = availability_for_eligible_targets(&route, &[], &sleeping, &routes);

        assert_eq!(
            availability,
            InferenceRouteAvailability {
                available: true,
                available_input_modalities: vec![
                    ModelInputModality::Text as i32,
                    ModelInputModality::Image as i32,
                ],
                exclusion_reasons: Vec::new(),
                fallback_groups: vec![FallbackGroupAvailability {
                    fallback_group_index: 0,
                    members: vec![
                        excluded(
                            "first",
                            InferenceRouteMemberExclusionReason::SleepingWakesOnRequest
                        ),
                        excluded(
                            "second",
                            InferenceRouteMemberExclusionReason::SleepingWakesOnRequest
                        ),
                    ],
                }],
            }
        );
    }

    #[test]
    fn a_route_whose_members_sleep_without_a_wake_rule_is_unavailable() {
        let route = route("route", &[&["paused"]]);
        let routes = snapshot(&route, [local_deployment("paused", 4_096)]);

        let availability =
            availability_for_eligible_targets(&route, &[], &BTreeSet::new(), &routes);

        assert_eq!(
            availability,
            InferenceRouteAvailability {
                available: false,
                available_input_modalities: Vec::new(),
                exclusion_reasons: vec![
                    InferenceRouteUnavailabilityReason::NoEligibleTextMember as i32
                ],
                fallback_groups: vec![FallbackGroupAvailability {
                    fallback_group_index: 0,
                    members: vec![excluded(
                        "paused",
                        InferenceRouteMemberExclusionReason::ModelDeploymentNotReady
                    )],
                }],
            }
        );
    }

    #[test]
    fn a_disabled_route_with_a_member_that_wakes_on_request_stays_unavailable() {
        let route = InferenceRoute {
            enabled: false,
            ..route("route", &[&["sleeping"]])
        };
        let routes = snapshot(&route, [local_deployment("sleeping", 4_096)]);
        let sleeping = BTreeSet::from(["sleeping"].map(deployment_id_for_test));

        let availability = availability_for_eligible_targets(&route, &[], &sleeping, &routes);

        assert_eq!(
            availability,
            InferenceRouteAvailability {
                available: false,
                available_input_modalities: vec![ModelInputModality::Text as i32],
                exclusion_reasons: vec![InferenceRouteUnavailabilityReason::Disabled as i32],
                fallback_groups: vec![FallbackGroupAvailability {
                    fallback_group_index: 0,
                    members: vec![excluded(
                        "sleeping",
                        InferenceRouteMemberExclusionReason::SleepingWakesOnRequest
                    )],
                }],
            }
        );
    }

    #[test]
    fn a_sleeping_member_without_text_input_leaves_the_route_unavailable() {
        let route = route("route", &[&["images"]]);
        let routes = snapshot(&route, [image_deployment("images")]);
        let sleeping = BTreeSet::from(["images"].map(deployment_id_for_test));

        let availability = availability_for_eligible_targets(&route, &[], &sleeping, &routes);

        assert_eq!(
            availability,
            InferenceRouteAvailability {
                available: false,
                available_input_modalities: vec![ModelInputModality::Image as i32],
                exclusion_reasons: vec![
                    InferenceRouteUnavailabilityReason::NoEligibleTextMember as i32
                ],
                fallback_groups: vec![FallbackGroupAvailability {
                    fallback_group_index: 0,
                    members: vec![excluded(
                        "images",
                        InferenceRouteMemberExclusionReason::SleepingWakesOnRequest
                    )],
                }],
            }
        );
    }

    #[test]
    fn a_route_context_per_request_is_the_smallest_its_members_declare() {
        let deployments = [
            local_deployment("large", 32_768),
            local_deployment("small", 16_384),
            upstream_deployment("upstream"),
        ];
        let routes = vec![
            route("mixed", &[&["large", "upstream"], &["small"]]),
            route("upstream-only", &[&["upstream", "undeclared"]]),
        ];

        let snapshot = CompiledRouteSnapshot::new(routes, &deployments);

        assert_eq!(snapshot.context_per_request("mixed-id"), Some(16_384));
        assert_eq!(snapshot.context_per_request("upstream-only-id"), None);
        assert_eq!(snapshot.context_per_request("unknown-id"), None);
    }

    struct FakeReadyTarget<D> {
        ready: ServingTargetEligibility,
        #[expect(
            dead_code,
            reason = "the contract proves route policy cannot observe opaque dispatch details"
        )]
        dispatch: D,
    }

    fn availability_for<D>(
        route: &InferenceRoute,
        targets: &[FakeReadyTarget<D>],
    ) -> InferenceRouteAvailability {
        availability_for_eligible_targets(
            route,
            &targets
                .iter()
                .map(|target| target.ready.clone())
                .collect::<Vec<_>>(),
            &BTreeSet::new(),
            &CompiledRouteSnapshot::default(),
        )
    }

    fn ready_target() -> ServingTargetEligibility {
        ServingTargetEligibility {
            deployment_id: ModelDeploymentId("deployment".to_owned()),
            eligible: true,
            supports_text: true,
            supports_image: false,
        }
    }

    fn route(name: &str, groups: &[&[&str]]) -> InferenceRoute {
        InferenceRoute {
            inference_route_id: format!("{name}-id"),
            name: name.to_owned(),
            enabled: true,
            fallback_groups: groups
                .iter()
                .map(|members| FallbackGroup {
                    selection: FallbackGroupSelection::Single as i32,
                    model_deployment_ids: members.iter().map(|id| (*id).to_owned()).collect(),
                })
                .collect(),
            generation: 1,
            ..Default::default()
        }
    }

    /// Compiles `route` with the declarations of its members.
    fn snapshot<const N: usize>(
        route: &InferenceRoute,
        deployments: [ModelDeploymentDeclaration; N],
    ) -> CompiledRouteSnapshot {
        CompiledRouteSnapshot::new(vec![route.clone()], &deployments)
    }

    /// A member that isn't ready, excluded for `reason`.
    fn excluded(
        id: &str,
        reason: InferenceRouteMemberExclusionReason,
    ) -> InferenceRouteMemberAvailability {
        InferenceRouteMemberAvailability {
            model_deployment_id: id.to_owned(),
            eligible: false,
            available_input_modalities: Vec::new(),
            exclusion_reasons: vec![reason as i32],
        }
    }

    /// A local deployment whose snapshot resolved `context` tokens of context per request.
    fn local_deployment(id: &str, context: u64) -> ModelDeploymentDeclaration {
        let mut snapshot = dotcore_domain::test_support::model::local_model_snapshot("model");
        let Some(Source::Local(local)) = snapshot.source.as_mut() else {
            panic!("local fixture snapshot");
        };
        let values = local
            .engine_parameter_values
            .as_mut()
            .expect("fixture parameter values");
        for value in &mut values.values {
            if value.parameter_id == CONTEXT_PER_REQUEST_PARAMETER_ID {
                value.value = Some(parameter_value::Value::UnsignedInteger(context));
            }
        }
        ModelDeploymentDeclaration {
            model_deployment_id: id.to_owned(),
            snapshot: Some(snapshot),
            ..Default::default()
        }
    }

    /// An upstream deployment that takes image input but no text.
    fn image_deployment(id: &str) -> ModelDeploymentDeclaration {
        ModelDeploymentDeclaration {
            upstream_desired_configuration: Some(UpstreamModelDesiredConfiguration {
                input_capabilities: Some(UpstreamModelInputCapabilities {
                    supports_text: false,
                    supports_image: true,
                }),
                ..Default::default()
            }),
            ..upstream_deployment(id)
        }
    }

    fn upstream_deployment(id: &str) -> ModelDeploymentDeclaration {
        ModelDeploymentDeclaration {
            model_deployment_id: id.to_owned(),
            snapshot: Some(ModelDeploymentSnapshot {
                source: Some(Source::Upstream(Default::default())),
            }),
            ..Default::default()
        }
    }
}
