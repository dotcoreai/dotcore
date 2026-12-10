//! Builders of the serving targets the inference controller publishes: the local targets built
//! from READY runtime evidence and the upstream targets built from upstream declarations.

use dotcore_domain::deployment::ModelDeploymentId;
use dotcore_proto::dotcore::{
    catalog::v1::UpstreamWireProtocol,
    model::v1::{
        ModelDeploymentDeclaration, UpstreamModelDeploymentSnapshot,
        UpstreamModelDesiredConfiguration, model_deployment_snapshot::Source,
    },
    site::v1::ExecutionTarget,
};
use dotcore_runtime::ObservedWorkload;
use prost::Message;
use sha2::{Digest, Sha256};

use super::{
    ModelLifecycleError,
    state::{catalog_configuration, configuration},
};
use crate::{
    inference::EngineBinding,
    model::engine::resolved_launch::ResolvedModelLaunch,
    serving_state::{
        LocalServingTarget, ServingTarget, UpstreamDispatch, UpstreamServingTarget,
        declared_request_kinds,
    },
};

const HTTP_ENDPOINT_NAME: &str = "http";

/// Builds all READY routes before one atomic publication at reconciliation end.
pub(super) fn serving_targets<'a>(
    ready: impl IntoIterator<Item = ReadyServingTarget<'a>>,
) -> Result<Vec<LocalServingTarget>, ModelLifecycleError> {
    let mut targets = Vec::new();
    for target in ready {
        let resolved = ResolvedModelLaunch::from_declaration(target.deployment)
            .map_err(catalog_configuration)?;
        let model_id = resolved.model_id.clone();
        let deployment_id = ModelDeploymentId(target.deployment.model_deployment_id.clone());
        let service = target
            .workload
            .services
            .iter()
            .find(|service| service.reference.service_name == HTTP_ENDPOINT_NAME)
            .ok_or_else(|| configuration("READY runtime evidence has no http service binding"))?;
        let binding_identity = target.binding.identity().clone();
        if binding_identity.deployment_id() != deployment_id.0
            || binding_identity.realization_id() != service.reference.realization_id
            || binding_identity.service_name() != service.reference.service_name
            || binding_identity.revision() != service.reference.revision
        {
            return Err(configuration(
                "engine binding identity does not match READY runtime evidence",
            ));
        }
        targets.push(LocalServingTarget {
            model_id,
            deployment_id,
            lifecycle_generation: target.deployment.lifecycle_generation,
            reconcile_generation: target.workload.correlation.reconcile_generation,
            engine_kind: resolved.engine.kind as i32,
            binding_identity,
            image_capacity: resolved.input_capabilities.image.clone(),
            request_kinds: declared_request_kinds(target.deployment),
            started_context: target.binding.started_context().flatten(),
            binding: target.binding,
        });
    }
    Ok(targets)
}

/// Builds one eligible generic remote route from generation-scoped declarations.
pub(super) fn upstream_serving_targets(
    deployment: &ModelDeploymentDeclaration,
) -> Result<Vec<ServingTarget>, ModelLifecycleError> {
    let upstream = deployment
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.source.as_ref())
        .and_then(|source| match source {
            Source::Upstream(upstream) => Some(upstream),
            Source::Local(_) => None,
        })
        .ok_or_else(|| {
            configuration("desired deployment has no immutable upstream model snapshot")
        })?;
    let template = upstream
        .upstream_model_template
        .as_ref()
        .ok_or_else(|| configuration("Upstream model snapshot has no upstream model template"))?;
    let desired = deployment
        .upstream_desired_configuration
        .as_ref()
        .ok_or_else(|| configuration("Upstream model has no desired configuration"))?;
    let endpoint = desired
        .endpoint
        .as_ref()
        .ok_or_else(|| configuration("Upstream model has no endpoint configuration"))?;
    let boundary = desired
        .boundary
        .clone()
        .ok_or_else(|| configuration("Upstream model has no data-boundary metadata"))?;
    let input = desired
        .input_capabilities
        .as_ref()
        .ok_or_else(|| configuration("Upstream model has no declared input capabilities"))?;
    let wire_protocol = UpstreamWireProtocol::try_from(template.wire_protocol)
        .map_err(|_| configuration("Upstream wire protocol is invalid"))?;
    let base_url = url::Url::parse(&endpoint.base_url)
        .map_err(|_| configuration("Upstream model dispatch URL is invalid"))?;
    let target = UpstreamServingTarget {
        deployment_id: ModelDeploymentId(deployment.model_deployment_id.clone()),
        reconcile_generation: upstream_reconcile_generation(deployment),
        upstream_model_template_id: template.upstream_model_template_id.clone(),
        wire_protocol,
        supports_text: input.supports_text,
        supports_image: input.supports_image,
        boundary,
        dispatch: UpstreamDispatch {
            base_url,
            upstream_model_id: desired.upstream_model_id.clone(),
            api_key: desired.api_key.clone(),
        },
    };
    Ok(vec![ServingTarget::Upstream(target)])
}

fn upstream_reconcile_generation(deployment: &ModelDeploymentDeclaration) -> u64 {
    let projection = UpstreamServingGenerationProjection {
        deployment_id: deployment.model_deployment_id.clone(),
        snapshot: deployment.snapshot.as_ref().and_then(|snapshot| {
            match snapshot.source.as_ref() {
                Some(Source::Upstream(upstream)) => Some(upstream.clone()),
                Some(Source::Local(_)) | None => None,
            }
        }),
        desired_configuration: deployment.upstream_desired_configuration.clone(),
    };
    let digest = Sha256::digest(projection.encode_to_vec());
    u64::from_be_bytes(
        digest[..8]
            .try_into()
            .expect("SHA-256 prefix has eight bytes"),
    )
}

/// Canonical serving-relevant projection for one upstream model deployment.
///
/// Presentation metadata is deliberately absent so name-only mutations preserve
/// the private serving target generation.
#[derive(Clone, Message)]
struct UpstreamServingGenerationProjection {
    #[prost(string, tag = "1")]
    deployment_id: String,

    #[prost(message, optional, tag = "2")]
    snapshot: Option<UpstreamModelDeploymentSnapshot>,

    #[prost(message, optional, tag = "3")]
    desired_configuration: Option<UpstreamModelDesiredConfiguration>,
}

/// Validated READY evidence used only until the complete snapshot is published.
pub(super) struct ReadyServingTarget<'a> {
    pub(super) deployment: &'a ModelDeploymentDeclaration,
    pub(super) target: &'a ExecutionTarget,
    pub(super) workload: ObservedWorkload,
    pub(super) binding: EngineBinding,
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use dotcore_domain::deployment::ModelDeploymentId;
    use dotcore_proto::dotcore::{
        catalog::v1::{
            InferenceRequestKind, ModelParallelShape, UpstreamModelBoundary,
            UpstreamModelDataEgressClass, UpstreamModelLocality, UpstreamModelTemplate,
            UpstreamWireProtocol,
        },
        model::v1::{
            ModelDeploymentDeclaration, ModelDeploymentDesiredState, ModelDeploymentSnapshot,
            OpenAiCompatibleEndpointConfiguration, UpstreamModelDeploymentSnapshot,
            UpstreamModelDesiredConfiguration, UpstreamModelInputCapabilities,
            model_deployment_snapshot::Source as ModelDeploymentSnapshotSource,
        },
        site::v1::{
            DockerRuntimeAdapter, ExecutionTarget, ModelRuntimeBinding, SimulatedRuntimeAdapter,
            SimulatedRuntimeScenario, execution_target, model_runtime_binding,
        },
    };
    use dotcore_runtime::{
        LoopbackEndpoint, RuntimeBackendId, WorkloadCorrelation, WorkloadId, WorkloadServiceBinding,
    };

    use super::*;
    use crate::serving_state::{
        LocalServingTargetsPublisher, LocalServingTargetsSource, ServingTargetsPublisher,
        ServingTargetsRevocationReason, declared_request_kinds, node_target_for_test,
        upstream_target_for_test,
    };

    #[test]
    fn declared_request_kinds_follow_the_snapshot_and_upstreams_serve_chat_only() {
        let local = |kinds: &[InferenceRequestKind]| {
            let mut snapshot = dotcore_domain::test_support::model::local_model_snapshot("model");
            let Some(ModelDeploymentSnapshotSource::Local(local)) = snapshot.source.as_mut() else {
                panic!("local fixture snapshot");
            };
            local.request_kinds = kinds.iter().map(|kind| *kind as i32).collect();
            ModelDeploymentDeclaration {
                snapshot: Some(snapshot),
                ..Default::default()
            }
        };

        assert_eq!(
            declared_request_kinds(&local(&[
                InferenceRequestKind::Decision,
                InferenceRequestKind::Chat
            ])),
            BTreeSet::from([InferenceRequestKind::Chat, InferenceRequestKind::Decision])
        );
        assert_eq!(
            declared_request_kinds(&local(&[InferenceRequestKind::Decision])),
            BTreeSet::from([InferenceRequestKind::Decision])
        );
        assert_eq!(
            declared_request_kinds(&upstream_deployment("test-secret", "upstream-model")),
            BTreeSet::from([InferenceRequestKind::Chat])
        );
        assert_eq!(
            declared_request_kinds(&ModelDeploymentDeclaration::default()),
            BTreeSet::new()
        );
    }

    #[test]
    fn serving_targets_report_the_request_kinds_they_serve() {
        let decision = BTreeSet::from([InferenceRequestKind::Decision]);

        assert_eq!(
            ServingTarget::Node(node_target_for_test("node-model", "token")).request_kinds(),
            BTreeSet::from([InferenceRequestKind::Chat])
        );
        assert_eq!(
            ServingTarget::Node(
                node_target_for_test("node-model", "token").with_request_kinds(decision.clone())
            )
            .request_kinds(),
            decision
        );
        assert_eq!(
            ServingTarget::Upstream(upstream_target_for_test("upstream")).request_kinds(),
            BTreeSet::from([InferenceRequestKind::Chat])
        );
    }

    #[test]
    fn serving_target_change_observers_only_receive_changed_evidence() {
        let (publisher, source) = ServingTargetsPublisher::new();
        let observed = Arc::new(AtomicUsize::new(0));
        let observer_count = Arc::clone(&observed);
        source.register_change_observer(Arc::new(move || {
            observer_count.fetch_add(1, Ordering::SeqCst);
        }));

        let targets =
            upstream_serving_targets(&upstream_deployment("test-secret", "upstream-model"))
                .expect("upstream target");
        publisher.publish(targets);
        publisher.publish(Vec::new());
        publisher.publish(Vec::new());

        assert_eq!(observed.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn upstream_generation_excludes_presentation_name() {
        let deployment = upstream_deployment("test-secret", "upstream-model");
        let generation = upstream_reconcile_generation(&deployment);
        let mut renamed = deployment;
        renamed.model_deployment_name = "Renamed upstream deployment".to_owned();

        assert_eq!(upstream_reconcile_generation(&renamed), generation);
    }

    #[test]
    fn renaming_upstream_deployment_preserves_its_target_generation_and_lease() {
        let deployment = upstream_deployment("test-secret", "upstream-model");
        let (publisher, sources) = ServingTargetsPublisher::new();
        publisher.publish(upstream_serving_targets(&deployment).expect("initial upstream target"));
        let mut initial = sources.snapshot();
        let target = initial.targets.remove(0);
        let lease = sources.lease_for(&target).expect("initial target lease");
        let (epoch, mut revocation) = lease.into_parts();

        let mut renamed = deployment.clone();
        renamed.model_deployment_name = "Renamed deployment".to_owned();
        assert_eq!(
            upstream_reconcile_generation(&renamed),
            upstream_reconcile_generation(&deployment)
        );
        publisher.upsert_deployment(
            &ModelDeploymentId(deployment.model_deployment_id.clone()),
            upstream_serving_targets(&renamed).expect("renamed upstream target"),
        );

        assert_eq!(sources.snapshot().targets, vec![target.clone()]);
        let retained = sources.lease_for(&target).expect("retained target lease");
        assert_eq!(retained.into_parts().0, epoch);
        assert_eq!(*revocation.borrow(), None);

        let mut edited = renamed;
        edited
            .upstream_desired_configuration
            .as_mut()
            .expect("upstream desired configuration")
            .endpoint
            .as_mut()
            .expect("upstream endpoint")
            .base_url = "https://replacement.example/v1".to_owned();
        assert_ne!(
            upstream_reconcile_generation(&edited),
            upstream_reconcile_generation(&deployment)
        );
        publisher.upsert_deployment(
            &ModelDeploymentId(deployment.model_deployment_id),
            upstream_serving_targets(&edited).expect("edited upstream target"),
        );
        assert_eq!(
            *revocation.borrow_and_update(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
    }

    #[test]
    fn upstream_target_carries_complete_metadata_and_redacts_private_dispatch() {
        let deployment = upstream_deployment("test-secret", "upstream-model");
        let targets = upstream_serving_targets(&deployment).expect("upstream target");
        let [ServingTarget::Upstream(target)] = targets.as_slice() else {
            panic!("expected upstream target");
        };

        assert_eq!(target.deployment_id.0, "upstream-deployment");
        assert_eq!(target.upstream_model_template_id, "openai-compatible");
        assert_eq!(target.wire_protocol, UpstreamWireProtocol::OpenaiCompatible);
        assert!(target.supports_text);
        assert!(target.supports_image);
        assert_eq!(target.boundary.trust_domain, "endpoint.example");
        assert_eq!(
            target.dispatch().base_url.as_str(),
            "https://endpoint.example/v1"
        );
        assert_eq!(target.dispatch().upstream_model_id, "upstream-model");
        assert_eq!(target.dispatch().api_key, "test-secret");
        assert!(!format!("{target:?}").contains("test-secret"));
        assert!(!format!("{:?}", target.dispatch()).contains("test-secret"));

        let replacement = upstream_deployment("replacement-secret", "replacement-model");
        let replacement = upstream_serving_targets(&replacement).expect("replacement target");
        let [ServingTarget::Upstream(replacement)] = replacement.as_slice() else {
            panic!("expected replacement upstream target");
        };
        assert_ne!(
            target.reconcile_generation,
            replacement.reconcile_generation
        );
    }

    #[test]
    fn publication_projects_docker_and_simulated_runtime_targets_as_local() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        let mut live = deployment("live-deployment");
        let live_model = live
            .snapshot
            .as_mut()
            .and_then(|snapshot| match snapshot.source.as_mut()? {
                ModelDeploymentSnapshotSource::Local(model) => Some(model),
                ModelDeploymentSnapshotSource::Upstream(_) => None,
            })
            .expect("Local model");
        live_model.model_id = "live-model".to_owned();
        live_model
            .desired_launch_plan
            .as_mut()
            .and_then(|plan| plan.arguments.get_mut(4))
            .expect("Local model alias argument")
            .value = Some(
            dotcore_proto::dotcore::model::v1::portable_model_launch_argument_token::Value::Literal(
                "live-model".to_owned(),
            ),
        );
        let simulated = deployment("simulated-deployment");
        let live_target = docker_target("live-target");
        let simulated_target = simulated_target("simulated-target");
        let live_workload = workload("live-deployment", 3, vec![endpoint(8080)]);
        let simulated_workload = workload("simulated-deployment", 5, Vec::new());
        let live_binding =
            crate::model::controller::test_support::test_engine_binding(&live, &live_workload);
        let simulated_binding = crate::model::controller::test_support::test_engine_binding(
            &simulated,
            &simulated_workload,
        );
        publisher.publish(
            serving_targets([
                ReadyServingTarget {
                    deployment: &live,
                    target: &live_target,
                    workload: live_workload,
                    binding: live_binding,
                },
                ReadyServingTarget {
                    deployment: &simulated,
                    target: &simulated_target,
                    workload: simulated_workload,
                    binding: simulated_binding,
                },
            ])
            .expect("serving paths"),
        );

        assert_eq!(
            published_ids(&sources),
            ["live-deployment", "simulated-deployment"]
        );
        publisher.withdraw_all();

        assert!(sources.snapshot().targets.is_empty());
    }

    #[test]
    fn unified_source_arms_the_selected_deployment_lease_before_withdrawal() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        let local = deployment("local-deployment");
        let simulated = deployment("simulated-deployment");
        publish_both(&publisher, &local, &simulated);

        let source = &sources;
        let (deployment_id, lease) = source
            .admit(|targets| {
                let target = targets
                    .iter()
                    .find(|target| target.deployment_id.0 == "simulated-deployment")
                    .expect("published simulated target")
                    .clone();
                let deployment_id = target.deployment_id.0.clone();
                Ok::<_, ()>((target, deployment_id))
            })
            .expect("selection succeeds")
            .expect("exact target remains published while the source lock is held");
        assert_eq!(deployment_id, "simulated-deployment");

        publisher.withdraw_deployment(&ModelDeploymentId(deployment_id));

        assert_eq!(
            *lease.into_parts().1.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(published_ids(source), ["local-deployment"]);
    }

    #[test]
    fn unified_source_keeps_an_unrelated_deployment_lease_epoch_unchanged() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        let local = deployment("local-deployment");
        let simulated = deployment("simulated-deployment");
        publish_both(&publisher, &local, &simulated);

        let source = &sources;
        let (_, local_lease) = source
            .admit(|targets| {
                let target = targets
                    .iter()
                    .find(|target| target.deployment_id.0 == "local-deployment")
                    .expect("published Local target")
                    .clone();
                Ok::<_, ()>((target, ()))
            })
            .expect("selection succeeds")
            .expect("Local target is published");
        let (epoch, revocation) = local_lease.into_parts();

        publisher.withdraw_deployment(&ModelDeploymentId("simulated-deployment".to_owned()));

        let (_, retained_lease) = source
            .admit(|targets| {
                let target = targets
                    .iter()
                    .find(|target| target.deployment_id.0 == "local-deployment")
                    .expect("retained Local target")
                    .clone();
                Ok::<_, ()>((target, ()))
            })
            .expect("selection succeeds")
            .expect("Local target remains published");
        assert_eq!(retained_lease.into_parts().0, epoch);
        assert_eq!(*revocation.borrow(), None);
    }

    #[test]
    fn serving_projection_uses_binding_evidence_without_runtime_adapter_checks() {
        let deployment = deployment("simulated-deployment");
        let target = simulated_target("simulated-target");
        let workload = workload("simulated-deployment", 1, vec![endpoint(8080)]);
        let binding =
            crate::model::controller::test_support::test_engine_binding(&deployment, &workload);

        let targets = serving_targets([ReadyServingTarget {
            deployment: &deployment,
            target: &target,
            workload,
            binding,
        }])
        .expect("generic serving target");

        assert!(matches!(
            targets.as_slice(),
            [target] if target.deployment_id.0 == "simulated-deployment"
        ));
    }

    #[test]
    fn serving_projection_keeps_binding_revision_independent_of_reconcile_generation() {
        let deployment = deployment("live-deployment");
        let target = docker_target("live-target");
        let mut workload = workload("live-deployment", 3, vec![endpoint(50000)]);
        workload.services = vec![WorkloadServiceBinding::loopback(
            workload.workload_id.0.clone(),
            HTTP_ENDPOINT_NAME,
            50000,
            endpoint(50000),
        )];
        let binding =
            crate::model::controller::test_support::test_engine_binding(&deployment, &workload);

        let targets = serving_targets([ReadyServingTarget {
            deployment: &deployment,
            target: &target,
            workload,
            binding,
        }])
        .expect("exact runtime binding can differ from deployment generation");
        let [target] = targets.as_slice() else {
            panic!("expected one Local serving target");
        };

        assert_eq!(target.reconcile_generation, 3);
        assert_eq!(target.binding_identity.revision(), 50000);
    }

    #[test]
    fn publication_replaces_the_complete_serving_snapshot() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        let deployment = deployment("live-deployment");
        let target = docker_target("live-target");
        let workload = workload("live-deployment", 3, vec![endpoint(8080)]);
        let binding =
            crate::model::controller::test_support::test_engine_binding(&deployment, &workload);
        publisher.publish(
            serving_targets([ReadyServingTarget {
                deployment: &deployment,
                target: &target,
                workload,
                binding,
            }])
            .expect("Local serving path"),
        );

        publisher.withdraw_all();

        assert!(sources.snapshot().targets.is_empty());
    }

    #[test]
    fn changed_publication_revokes_only_its_origin_and_unchanged_publication_keeps_its_epoch() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        let live = deployment("live-deployment");
        let simulated = deployment("simulated-deployment");
        publish_both(&publisher, &live, &simulated);
        let live_target = sources.snapshot().targets[0].clone();
        let simulated_target = sources.snapshot().targets[1].clone();
        let live_lease = sources.lease_for(&live_target).expect("live lease");
        let simulated_lease = sources
            .lease_for(&simulated_target)
            .expect("Simulated lease");
        let (live_epoch, live_revocation) = live_lease.into_parts();
        let (simulated_epoch, simulated_revocation) = simulated_lease.into_parts();

        publish_both(&publisher, &live, &simulated);
        let unchanged_live = sources.lease_for(&live_target).expect("live lease");
        let unchanged_simulated = sources
            .lease_for(&simulated_target)
            .expect("Simulated lease");
        assert_eq!(unchanged_live.into_parts().0, live_epoch);
        assert_eq!(unchanged_simulated.into_parts().0, simulated_epoch);
        assert_eq!(*live_revocation.borrow(), None);
        assert_eq!(*simulated_revocation.borrow(), None);

        publisher.withdraw_deployment(&ModelDeploymentId("live-deployment".to_owned()));

        assert_eq!(
            *live_revocation.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(*simulated_revocation.borrow(), None);
        assert_eq!(published_ids(&sources), ["simulated-deployment"]);
    }

    #[test]
    fn upstream_withdrawal_revokes_only_its_lease_and_preserves_node_continuity() {
        let (publisher, sources) = ServingTargetsPublisher::new();
        let node = ServingTarget::Node(node_target_for_test("node-deployment", &"b".repeat(64)));
        let upstream = upstream_serving_targets(&upstream_deployment("test-key", "gpt-4o"))
            .expect("upstream target")
            .remove(0);
        publisher.publish(vec![node.clone(), upstream.clone()]);
        let node_lease = sources.lease_for(&node).expect("node lease");
        let upstream_lease = sources.lease_for(&upstream).expect("upstream lease");

        publisher.withdraw_deployment(upstream.deployment_id());

        assert_eq!(*node_lease.into_parts().1.borrow(), None);
        assert_eq!(
            *upstream_lease.into_parts().1.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(sources.snapshot().targets, vec![node]);
    }

    #[test]
    fn per_deployment_retain_preserves_unrelated_targets_and_revokes_only_changed_origin() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        let live = deployment("live-deployment");
        let simulated = deployment("simulated-deployment");
        publish_both(&publisher, &live, &simulated);
        let live_target = sources.snapshot().targets[0].clone();
        let simulated_target = sources.snapshot().targets[1].clone();
        let live_lease = sources.lease_for(&live_target).expect("live lease");
        let simulated_lease = sources
            .lease_for(&simulated_target)
            .expect("Simulated lease");
        let (_, live_revocation) = live_lease.into_parts();
        let (_, simulated_revocation) = simulated_lease.into_parts();

        publisher.retain_deployment(&ModelDeploymentId("live-deployment".to_owned()), &[]);

        assert_eq!(published_ids(&sources), ["simulated-deployment"]);
        assert_eq!(
            *live_revocation.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(*simulated_revocation.borrow(), None);
    }

    #[test]
    fn per_deployment_upsert_preserves_unrelated_targets_and_revokes_changed_origin() {
        let (publisher, sources) = LocalServingTargetsPublisher::new();
        let live = deployment("live-deployment");
        let simulated = deployment("simulated-deployment");
        publish_both(&publisher, &live, &simulated);
        let live_target = sources.snapshot().targets[0].clone();
        let simulated_target = sources.snapshot().targets[1].clone();
        let live_lease = sources.lease_for(&live_target).expect("live lease");
        let simulated_lease = sources
            .lease_for(&simulated_target)
            .expect("Simulated lease");
        let (_, live_revocation) = live_lease.into_parts();
        let (_, simulated_revocation) = simulated_lease.into_parts();
        let live_target = docker_target("live-target");
        let replacement_workload = workload("live-deployment", 7, vec![endpoint(9090)]);
        let replacement_binding = crate::model::controller::test_support::test_engine_binding(
            &live,
            &replacement_workload,
        );
        let replacement = serving_targets([ReadyServingTarget {
            deployment: &live,
            target: &live_target,
            workload: replacement_workload,
            binding: replacement_binding,
        }])
        .expect("replacement target");

        publisher.upsert_deployment(
            &ModelDeploymentId("live-deployment".to_owned()),
            replacement,
        );

        let snapshot = sources.snapshot();
        let replaced = snapshot
            .targets
            .iter()
            .find(|target| target.deployment_id.0 == "live-deployment")
            .expect("replaced Local target");
        assert_eq!(replaced.reconcile_generation, 7);
        assert_eq!(sources.snapshot().targets.len(), 2);
        assert_eq!(
            *live_revocation.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(*simulated_revocation.borrow(), None);
    }

    #[test]
    fn node_target_replacement_never_revokes_an_admitted_upstream_lease() {
        let (publisher, sources) = ServingTargetsPublisher::new();
        let upstream = upstream_serving_targets(&upstream_deployment("test-key", "private-model"))
            .expect("upstream target");
        publisher.upsert_deployment(
            &ModelDeploymentId("upstream-deployment".to_owned()),
            upstream,
        );
        let (target, lease) = sources
            .admit(|targets| {
                let [target] = targets else {
                    panic!("expected only the upstream target");
                };
                Ok::<_, ()>((target.clone(), target.clone()))
            })
            .expect("selection succeeds")
            .expect("upstream target is admitted");
        let (epoch, revocation) = lease.into_parts();

        publisher.replace_node_targets(vec![node_target_for_test(
            "node-deployment",
            &"b".repeat(64),
        )]);
        publisher.replace_node_targets(Vec::new());

        assert!(matches!(target, ServingTarget::Upstream(_)));
        assert_eq!(sources.snapshot().targets, vec![target.clone()]);
        let retained = sources.lease_for(&target).expect("retained upstream lease");
        assert_eq!(retained.into_parts().0, epoch);
        assert_eq!(*revocation.borrow(), None);
    }

    #[test]
    fn node_replacement_revokes_only_changed_deployments() {
        let (publisher, sources) = ServingTargetsPublisher::new();
        let kept = node_target_for_test("kept-deployment", &"b".repeat(64));
        let replaced = node_target_for_test("replaced-deployment", &"b".repeat(64));
        publisher.replace_node_targets(vec![kept.clone(), replaced.clone()]);
        let (kept_epoch, kept_revocation) = sources
            .lease_for(&ServingTarget::Node(kept.clone()))
            .expect("kept lease")
            .into_parts();
        let (_, replaced_revocation) = sources
            .lease_for(&ServingTarget::Node(replaced))
            .expect("replaced lease")
            .into_parts();

        let new_token = node_target_for_test("replaced-deployment", &"c".repeat(64));
        publisher.replace_node_targets(vec![kept.clone(), new_token.clone()]);

        assert_eq!(
            sources.snapshot().targets,
            vec![
                ServingTarget::Node(kept.clone()),
                ServingTarget::Node(new_token),
            ]
        );
        assert_eq!(
            *replaced_revocation.borrow(),
            Some(ServingTargetsRevocationReason::RouteRevoked)
        );
        assert_eq!(*kept_revocation.borrow(), None);
        assert_eq!(
            sources
                .lease_for(&ServingTarget::Node(kept))
                .expect("kept lease")
                .into_parts()
                .0,
            kept_epoch
        );
    }

    #[test]
    fn node_target_debug_omits_private_dispatch() {
        let target = node_target_for_test("node-deployment", &"b".repeat(64));
        let rendered = format!("{target:?}");

        assert!(rendered.contains("node-deployment"));
        assert!(!rendered.contains("127.0.0.2"));
        assert!(!rendered.contains("47123"));
        assert!(!rendered.contains(&"b".repeat(64)));
        assert!(!rendered.contains(&"1".repeat(32)));
    }

    fn publish_both(
        publisher: &LocalServingTargetsPublisher,
        live: &ModelDeploymentDeclaration,
        simulated: &ModelDeploymentDeclaration,
    ) {
        let live_target = docker_target("live-target");
        let simulated_target = simulated_target("simulated-target");
        let live_workload = workload(&live.model_deployment_id, 3, vec![endpoint(8080)]);
        let simulated_workload = workload(&simulated.model_deployment_id, 5, Vec::new());
        let live_binding =
            crate::model::controller::test_support::test_engine_binding(live, &live_workload);
        let simulated_binding = crate::model::controller::test_support::test_engine_binding(
            simulated,
            &simulated_workload,
        );
        publisher.publish(
            serving_targets([
                ReadyServingTarget {
                    deployment: live,
                    target: &live_target,
                    workload: live_workload,
                    binding: live_binding,
                },
                ReadyServingTarget {
                    deployment: simulated,
                    target: &simulated_target,
                    workload: simulated_workload,
                    binding: simulated_binding,
                },
            ])
            .expect("serving paths"),
        );
    }

    fn published_ids(sources: &LocalServingTargetsSource) -> Vec<String> {
        sources
            .snapshot()
            .targets
            .into_iter()
            .map(|target| target.deployment_id.0)
            .collect()
    }

    fn endpoint(host_port: u16) -> LoopbackEndpoint {
        LoopbackEndpoint {
            port_name: HTTP_ENDPOINT_NAME.to_owned(),
            host_port,
        }
    }

    fn workload(
        deployment_id: &str,
        generation: u64,
        loopback_endpoints: Vec<LoopbackEndpoint>,
    ) -> ObservedWorkload {
        ObservedWorkload {
            workload_id: WorkloadId(format!("workload-{deployment_id}")),
            correlation: WorkloadCorrelation {
                owner_id: deployment_id.to_owned(),
                reconcile_generation: generation,
            },
            backend_id: RuntimeBackendId("runtime/test".to_owned()),
            services: if loopback_endpoints.is_empty() {
                vec![WorkloadServiceBinding::native(
                    format!("workload-{deployment_id}"),
                    "http",
                    generation,
                )]
            } else {
                loopback_endpoints
                    .iter()
                    .cloned()
                    .map(|endpoint| {
                        WorkloadServiceBinding::loopback(
                            format!("workload-{deployment_id}"),
                            endpoint.port_name.clone(),
                            generation,
                            endpoint,
                        )
                    })
                    .collect()
            },
            loopback_endpoints,
            host_process: None,
        }
    }

    fn upstream_deployment(api_key: &str, upstream_model_id: &str) -> ModelDeploymentDeclaration {
        ModelDeploymentDeclaration {
            model_deployment_id: "upstream-deployment".to_owned(),
            snapshot: Some(ModelDeploymentSnapshot {
                source: Some(ModelDeploymentSnapshotSource::Upstream(
                    UpstreamModelDeploymentSnapshot {
                        upstream_model_template: Some(UpstreamModelTemplate {
                            upstream_model_template_id: "openai-compatible".to_owned(),
                            display_name: "OpenAI-compatible".to_owned(),
                            wire_protocol: UpstreamWireProtocol::OpenaiCompatible as i32,
                        }),
                    },
                )),
            }),
            desired_state: ModelDeploymentDesiredState::Present as i32,
            upstream_desired_configuration: Some(UpstreamModelDesiredConfiguration {
                upstream_model_id: upstream_model_id.to_owned(),
                api_key: api_key.to_owned(),
                input_capabilities: Some(UpstreamModelInputCapabilities {
                    supports_text: true,
                    supports_image: true,
                }),
                endpoint: Some(OpenAiCompatibleEndpointConfiguration {
                    base_url: "https://endpoint.example/v1".to_owned(),
                    allow_insecure_http: false,
                }),
                boundary: Some(UpstreamModelBoundary {
                    locality: UpstreamModelLocality::PublicExternal as i32,
                    trust_domain: "endpoint.example".to_owned(),
                    data_egress_class: UpstreamModelDataEgressClass::PublicInternet as i32,
                }),
            }),
            ..Default::default()
        }
    }

    fn deployment(id: &str) -> ModelDeploymentDeclaration {
        ModelDeploymentDeclaration {
            model_deployment_id: id.to_owned(),
            model_deployment_name: "Model".to_owned(),
            placement: Some(dotcore_proto::dotcore::deployment::v1::ExactPlacement {
                site_node_id: "node-one".to_owned(),
                execution_target_id: "target-one".to_owned(),
            }),
            requested_parallel_shape: ModelParallelShape::One as i32,
            snapshot: Some(snapshot()),
            desired_state: ModelDeploymentDesiredState::Present as i32,
            upstream_desired_configuration: None,
            ..Default::default()
        }
    }

    fn snapshot() -> ModelDeploymentSnapshot {
        crate::test_support::local_model_snapshot("fixture-model")
    }

    fn docker_target(id: &str) -> ExecutionTarget {
        model_target(
            id,
            model_runtime_binding::Adapter::DockerRuntime(DockerRuntimeAdapter::default()),
        )
    }

    fn simulated_target(id: &str) -> ExecutionTarget {
        ExecutionTarget {
            accelerator_device_ids: vec!["GPU-00000000-0000-0000-0000-000000005090".to_owned()],
            ..model_target(
                id,
                model_runtime_binding::Adapter::SimulatedRuntime(SimulatedRuntimeAdapter {
                    default_scenario: Some(SimulatedRuntimeScenario::default()),
                    deployment_scenarios: Vec::new(),
                }),
            )
        }
    }

    fn model_target(id: &str, adapter: model_runtime_binding::Adapter) -> ExecutionTarget {
        ExecutionTarget {
            execution_target_id: id.to_owned(),
            display_name: id.to_owned(),
            site_node_id: "node-one".to_owned(),
            platform: None,
            accelerator_device_ids: Vec::new(),
            runtime_binding: Some(execution_target::RuntimeBinding::ModelRuntime(
                ModelRuntimeBinding {
                    adapter: Some(adapter),
                },
            )),
        }
    }
}
