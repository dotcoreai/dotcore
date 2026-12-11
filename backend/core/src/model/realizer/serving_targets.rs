//! Builder of the local serving targets the realizer publishes from READY runtime evidence.

use dotcore_domain::deployment::{ModelDeploymentId, declaration::declared_request_kinds};
use dotcore_proto::dotcore::{model::v1::ModelDeploymentDeclaration, site::v1::ExecutionTarget};
use dotcore_runtime::ObservedWorkload;

use crate::model::deployment_state::{catalog_configuration, configuration};
use crate::model::lifecycle::ModelLifecycleError;

use crate::{
    inference::EngineBinding, model::engine::resolved_launch::ResolvedModelLaunch,
    serving_state::LocalServingTarget,
};

const HTTP_ENDPOINT_NAME: &str = "http";

/// Builds all READY routes before one atomic publication at reconciliation end.
pub(in crate::model) fn serving_targets<'a>(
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

/// Validated READY evidence used only until the complete snapshot is published.
pub(in crate::model) struct ReadyServingTarget<'a> {
    pub(in crate::model) deployment: &'a ModelDeploymentDeclaration,
    pub(in crate::model) target: &'a ExecutionTarget,
    pub(in crate::model) workload: ObservedWorkload,
    pub(in crate::model) binding: EngineBinding,
}

#[cfg(test)]
mod tests {

    use dotcore_proto::dotcore::{
        catalog::v1::ModelParallelShape,
        model::v1::{
            ModelDeploymentDeclaration, ModelDeploymentDesiredState, ModelDeploymentSnapshot,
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
    use crate::serving_state::{LocalServingTargetsPublisher, LocalServingTargetsSource};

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
        let live_binding = crate::model::test_support::test_engine_binding(&live, &live_workload);
        let simulated_binding =
            crate::model::test_support::test_engine_binding(&simulated, &simulated_workload);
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
    fn serving_projection_uses_binding_evidence_without_runtime_adapter_checks() {
        let deployment = deployment("simulated-deployment");
        let target = simulated_target("simulated-target");
        let workload = workload("simulated-deployment", 1, vec![endpoint(8080)]);
        let binding = crate::model::test_support::test_engine_binding(&deployment, &workload);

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
        let binding = crate::model::test_support::test_engine_binding(&deployment, &workload);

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
