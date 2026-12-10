//! Materializes a resolved Basalt model launch into the OCI workload the runtime runs.
//!
//! The workload runs the retained engine image identity with the command materialized from the
//! portable launch plan: the model artifact's folder mounted read-only, named by its pack file, one
//! NVIDIA accelerator, isolated IPC, and the HTTP service port 8080. The deployment's data folder
//! comes from the engine release's storage, which the engine registry adds. Basalt runs only on
//! Linux with NVIDIA, so other engine platforms are rejected.

use std::collections::BTreeMap;

use dotcore_artifact::{ModelArtifactSource, PreparedModelArtifacts};
use dotcore_domain::{ExecutionPlatform, WorkloadArtifactKind};
use dotcore_proto::dotcore::{
    engine::v1::{EngineKind, resolved_engine_model_state::State},
    model::v1::{
        PortableModelLaunchPlan, portable_model_launch_argument_token::Value as ArgumentValue,
    },
};
use dotcore_runtime::{
    ExecutionTarget, WorkloadArtifactBinding, WorkloadExecutable, WorkloadExecutableArtifact,
    WorkloadIpcMode, WorkloadPort, WorkloadSpec, WorkloadValue,
};

use super::{
    SERVICE_PORT,
    plan::{MODEL_BINDING_ID, PLAN_FORMAT_VERSION},
    valid_fixed_settings,
};
use crate::model::engine::resolved_launch::ResolvedModelLaunch;

/// Executable artifact kinds a Basalt engine artifact can provide.
pub(super) const ARTIFACT_KINDS: &[WorkloadArtifactKind] = &[WorkloadArtifactKind::Oci];

/// Container folder holding the model artifact, which holds the pack.
const CONTAINER_MODEL_FOLDER: &str = "/opt/dotcore/models/model";
const SERVICE_PORT_NAME: &str = "http";

/// Builds the literal container workload spec by materializing the stored portable plan.
pub(crate) fn workload(
    model: &ResolvedModelLaunch,
    target: &ExecutionTarget,
    artifacts: &PreparedModelArtifacts,
) -> Result<WorkloadSpec, BasaltWorkloadError> {
    let pack_path = validate_runtime_constraints(model, target)?;
    if !matches!(
        model.artifacts.get(MODEL_BINDING_ID),
        Some(ModelArtifactSource::HuggingFaceSnapshot { .. })
    ) {
        return Err(BasaltWorkloadError::InvalidPlan);
    }
    let (command, mounts) = materialize_plan(&model.plan, pack_path, artifacts)?;
    let required_platform = ExecutionPlatform::normalize(
        &model.engine.platform.operating_system,
        &model.engine.platform.architecture,
    )
    .map_err(|_| BasaltWorkloadError::UnsupportedEngine)?;
    let (executable, arguments) = command
        .split_first()
        .ok_or(BasaltWorkloadError::InvalidPlan)?;
    Ok(WorkloadSpec {
        executable: WorkloadExecutable {
            artifact: WorkloadExecutableArtifact::OciImage(
                model
                    .engine
                    .container_image()
                    .ok_or(BasaltWorkloadError::UnsupportedEngine)?,
            ),
            path: executable.clone(),
        },
        required_platform,
        arguments: arguments.iter().map(WorkloadValue::literal).collect(),
        environment: BTreeMap::new(),
        artifacts: mounts,
        storage: Vec::new(),
        ports: vec![WorkloadPort {
            name: SERVICE_PORT_NAME.to_owned(),
            container_port: SERVICE_PORT,
        }],
        accelerator_device_ids: target.accelerator_device_ids.clone(),
        required_accelerator_device_count: model.hardware.accelerator_device_count(),
        ipc_mode: WorkloadIpcMode::Isolated,
        expected_memory: Default::default(),
    })
}

/// Checks the launch runs Basalt's state on one safe NVIDIA device of a Linux engine, and returns
/// the pack's path within the model artifact.
fn validate_runtime_constraints<'a>(
    model: &'a ResolvedModelLaunch,
    target: &ExecutionTarget,
) -> Result<&'a str, BasaltWorkloadError> {
    let fixed = model
        .snapshot
        .resolved_engine_state
        .as_ref()
        .filter(|state| {
            EngineKind::try_from(model.engine.kind) == Ok(EngineKind::Basalt)
                && state.engine_kind() == EngineKind::Basalt
                && state.semantics_version == super::realization::SEMANTICS_VERSION
        })
        .and_then(|state| match state.state.as_ref() {
            Some(State::Basalt(state)) => state.fixed_settings.as_ref(),
            _ => None,
        })
        .filter(|fixed| valid_fixed_settings(fixed));
    let Some(fixed) = fixed else {
        return Err(BasaltWorkloadError::UnsupportedEngine);
    };
    if model.engine.platform.operating_system != "linux"
        || model.engine.platform.accelerator != "nvidia"
    {
        return Err(BasaltWorkloadError::UnsupportedEngine);
    }
    let [requirement] = model.hardware.accelerator_requirements.as_slice() else {
        return Err(BasaltWorkloadError::InvalidAcceleratorRequirement);
    };
    if requirement.vendor != "nvidia"
        || requirement.minimum_count != 1
        || target.accelerator_device_ids.len() > requirement.minimum_count as usize
        || target
            .accelerator_device_ids
            .iter()
            .any(|device| !valid_device_id(device))
    {
        return Err(BasaltWorkloadError::UnsafeAcceleratorDevice);
    }
    Ok(&fixed.pack_path)
}

/// Resolves binding tokens to container paths and returns the command and the read-only model
/// mount. The model binding's token names the pack file inside the mounted folder.
fn materialize_plan(
    plan: &PortableModelLaunchPlan,
    pack_path: &str,
    artifacts: &PreparedModelArtifacts,
) -> Result<(Vec<String>, Vec<WorkloadArtifactBinding>), BasaltWorkloadError> {
    if plan.format_version != PLAN_FORMAT_VERSION {
        return Err(BasaltWorkloadError::UnsupportedPlan);
    }
    let [binding] = plan.artifact_bindings.as_slice() else {
        return Err(BasaltWorkloadError::InvalidPlan);
    };
    if binding.binding_id != MODEL_BINDING_ID || !binding.read_only || binding.artifact.is_none() {
        return Err(BasaltWorkloadError::InvalidPlan);
    }
    let source = artifacts
        .artifacts
        .get(MODEL_BINDING_ID)
        .ok_or(BasaltWorkloadError::MissingPreparedArtifact)?;
    if artifacts.artifacts.len() != 1 {
        return Err(BasaltWorkloadError::UnexpectedPreparedArtifact);
    }
    let pack = format!("{CONTAINER_MODEL_FOLDER}/{pack_path}");
    let command = plan
        .arguments
        .iter()
        .map(|argument| match argument.value.as_ref() {
            Some(ArgumentValue::Literal(value)) => Ok(value.clone()),
            Some(ArgumentValue::ArtifactBindingId(id)) if id == MODEL_BINDING_ID => {
                Ok(pack.clone())
            }
            _ => Err(BasaltWorkloadError::InvalidPlan),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if command.first().is_none_or(String::is_empty) {
        return Err(BasaltWorkloadError::InvalidPlan);
    }
    let mount = WorkloadArtifactBinding {
        name: MODEL_BINDING_ID.to_owned(),
        source: source.clone(),
        destination: CONTAINER_MODEL_FOLDER.to_owned(),
        read_only: true,
    };
    Ok((command, vec![mount]))
}

fn valid_device_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.chars().all(|character| {
            !character.is_control() && !character.is_whitespace() && character != ','
        })
}

/// Indicates the stored plan cannot safely materialize into a Basalt workload.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum BasaltWorkloadError {
    #[error("Basalt model profile requires a Linux NVIDIA engine artifact")]
    UnsupportedEngine,

    #[error("Basalt model profile requires one NVIDIA accelerator")]
    InvalidAcceleratorRequirement,

    #[error("Basalt model profile has an unsafe accelerator device identity")]
    UnsafeAcceleratorDevice,

    #[error("Basalt workload has an unsupported desired-plan format")]
    UnsupportedPlan,

    #[error("Basalt workload has corrupt desired-plan bindings or arguments")]
    InvalidPlan,

    #[error("Basalt workload has no prepared artifact for a plan binding")]
    MissingPreparedArtifact,

    #[error("Basalt workload has an unexpected prepared artifact binding")]
    UnexpectedPreparedArtifact,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dotcore_domain::SiteNodeId;

    use super::*;

    const IMAGE_ID: &str =
        "sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

    #[test]
    fn workload_runs_the_server_under_init_on_one_device_naming_the_pack_in_its_mounted_folder() {
        let mut model = resolved();
        model.engine.source =
            crate::model::engine::resolved_launch::ResolvedEngineSource::OciImage {
                reference: "dotcore/basalt:84cc024".to_owned(),
            };
        model.engine.launch_identity = IMAGE_ID.to_owned();

        let workload = workload(&model, &target(&["GPU-0"]), &prepared()).expect("workload");

        assert_eq!(
            workload,
            WorkloadSpec {
                executable: WorkloadExecutable {
                    artifact: WorkloadExecutableArtifact::OciImage(IMAGE_ID.to_owned()),
                    path: "tini".to_owned(),
                },
                required_platform: ExecutionPlatform::linux_amd64(),
                arguments: [
                    "--",
                    "basalt",
                    "serve",
                    "--model",
                    "/opt/dotcore/models/model/Fixture-NVFP4.basalt",
                    "--alias",
                    "qwen4-35b-a3b",
                    "--host",
                    "0.0.0.0",
                    "--port",
                    "8080",
                    "--max-context",
                    "65536",
                    "--max-running",
                    "4",
                    "--vision",
                    "off",
                    "--kv",
                    "int8",
                    "--spec",
                    "0",
                ]
                .map(WorkloadValue::literal)
                .to_vec(),
                environment: BTreeMap::new(),
                artifacts: vec![WorkloadArtifactBinding {
                    name: "model".to_owned(),
                    source: PathBuf::from("/cache/basalt-pack"),
                    destination: "/opt/dotcore/models/model".to_owned(),
                    read_only: true,
                }],
                storage: Vec::new(),
                ports: vec![WorkloadPort {
                    name: "http".to_owned(),
                    container_port: 8080,
                }],
                accelerator_device_ids: vec!["GPU-0".to_owned()],
                required_accelerator_device_count: 1,
                ipc_mode: WorkloadIpcMode::Isolated,
                expected_memory: Default::default(),
            }
        );
    }

    #[test]
    fn workload_rejects_other_engines_and_multiple_devices() {
        let mut apple = resolved();
        apple.engine.platform.accelerator = "apple".to_owned();
        assert_eq!(
            workload(&apple, &target(&["GPU-0"]), &prepared()).expect_err("apple engine"),
            BasaltWorkloadError::UnsupportedEngine
        );

        assert_eq!(
            workload(&resolved(), &target(&["GPU-0", "GPU-1"]), &prepared())
                .expect_err("two devices"),
            BasaltWorkloadError::UnsafeAcceleratorDevice
        );
    }

    #[test]
    fn workload_fails_closed_on_missing_or_unexpected_prepared_artifacts() {
        assert_eq!(
            workload(
                &resolved(),
                &target(&["GPU-0"]),
                &PreparedModelArtifacts {
                    artifacts: BTreeMap::new(),
                },
            )
            .expect_err("missing artifact"),
            BasaltWorkloadError::MissingPreparedArtifact
        );

        let mut extra = prepared();
        extra
            .artifacts
            .insert("extra".to_owned(), PathBuf::from("/cache/extra"));
        assert_eq!(
            workload(&resolved(), &target(&["GPU-0"]), &extra).expect_err("extra artifact"),
            BasaltWorkloadError::UnexpectedPreparedArtifact
        );
    }

    fn resolved() -> ResolvedModelLaunch {
        ResolvedModelLaunch::from_snapshot(&crate::test_support::basalt::local_model_snapshot(
            "qwen4-35b-a3b",
        ))
        .expect("resolved Basalt launch")
    }

    fn target(devices: &[&str]) -> ExecutionTarget {
        ExecutionTarget {
            managed_node_id: SiteNodeId::for_test("node"),
            accelerator_device_ids: devices.iter().map(|device| (*device).to_owned()).collect(),
        }
    }

    fn prepared() -> PreparedModelArtifacts {
        PreparedModelArtifacts {
            artifacts: BTreeMap::from([("model".to_owned(), PathBuf::from("/cache/basalt-pack"))]),
        }
    }
}
