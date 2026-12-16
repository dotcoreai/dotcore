//! The words shown for a model deployment's name and state, matching the web console, for
//! example "Tearing down" as soon as a teardown is requested.
//!
//! The manager reports the observed status and the requested desired state separately; the state
//! word combines them the way the console does, so a requested pause or teardown shows before the
//! workload catches up. The words are copied from the console and can drift from it.

use dotcore_proto::dotcore::model::v1::{
    ModelDeployment, ModelDeploymentDesiredState, ModelDeploymentProgress, ModelDeploymentState,
    ModelDeploymentStatus, ModelDeploymentStep, SharingSiteConnection, model_deployment_snapshot,
};

use crate::{
    management::{DeploymentFailure, WaitState, WaitView, elapsed},
    reference::Referable,
    terminal::{BlockContent, StepProgress},
};

/// The status the operator sees: a requested teardown reads as unloading, and a requested pause
/// reads as pausing until the workload is paused or unavailable.
pub(crate) fn effective_status(deployment: &ModelDeployment) -> ModelDeploymentStatus {
    let desired = deployment.desired_state();
    if desired == ModelDeploymentDesiredState::Teardown {
        return ModelDeploymentStatus::Unloading;
    }

    let status = deployment
        .state
        .as_ref()
        .map_or(ModelDeploymentStatus::Unspecified, |state| state.status());
    let paused = matches!(
        status,
        ModelDeploymentStatus::Pausing
            | ModelDeploymentStatus::Paused
            | ModelDeploymentStatus::Unavailable
    );
    if desired == ModelDeploymentDesiredState::Paused && !paused {
        return ModelDeploymentStatus::Pausing;
    }

    status
}

/// Whether a requested teardown or pause replaces the observed status, so text the workload
/// reported about that status no longer describes the shown state.
pub(crate) fn state_overridden(deployment: &ModelDeployment) -> bool {
    let observed = deployment
        .state
        .as_ref()
        .map_or(ModelDeploymentStatus::Unspecified, |state| state.status());

    effective_status(deployment) != observed
}

/// The state word of the deployment, for example `Pausing`.
pub(crate) fn state_label(deployment: &ModelDeployment) -> &'static str {
    status_label(effective_status(deployment))
}

/// The word for one status; unspecified and unknown values read `Unknown`.
pub(crate) fn status_label(status: ModelDeploymentStatus) -> &'static str {
    match status {
        ModelDeploymentStatus::Queued => "Queued",
        ModelDeploymentStatus::Preparing => "Preparing",
        ModelDeploymentStatus::Downloading => "Downloading",
        ModelDeploymentStatus::Loading => "Loading",
        ModelDeploymentStatus::WarmingUp => "Warming up",
        ModelDeploymentStatus::Ready => "Ready",
        ModelDeploymentStatus::Unloading => "Tearing down",
        ModelDeploymentStatus::Pausing => "Pausing",
        ModelDeploymentStatus::Paused => "Paused",
        ModelDeploymentStatus::Failed => "Failed",
        ModelDeploymentStatus::Unavailable => "Unavailable",
        ModelDeploymentStatus::Unspecified => "Unknown",
    }
}

/// The word for the desired state the manager drives the deployment toward.
pub(crate) fn desired_state_label(desired: ModelDeploymentDesiredState) -> &'static str {
    match desired {
        ModelDeploymentDesiredState::Present => "Present",
        ModelDeploymentDesiredState::Paused => "Paused",
        ModelDeploymentDesiredState::Teardown => "Teardown",
        ModelDeploymentDesiredState::Unspecified => "Unspecified",
    }
}

/// What a wait shows of the deployment and where it stands: ready once its status is, failed when
/// it failed or its sharing site refused the share, ended by a requested pause or teardown, and
/// starting otherwise, including while unavailable or paused by the scheduler.
pub(crate) fn wait_view(deployment: &ModelDeployment) -> WaitView {
    let state = deployment.state.as_ref();
    let status = effective_status(deployment);
    let wait_state = match deployment.desired_state() {
        ModelDeploymentDesiredState::Teardown => WaitState::TornDown,
        ModelDeploymentDesiredState::Paused => WaitState::Paused,
        _ => match status {
            ModelDeploymentStatus::Ready => WaitState::Ready,
            ModelDeploymentStatus::Failed => {
                let failure = state.and_then(|state| state.failure.as_ref());
                WaitState::Failed(failure.map_or_else(
                    || DeploymentFailure::new("", "", &[]),
                    |failure| {
                        DeploymentFailure::new(
                            &failure.code,
                            &failure.message,
                            &failure.diagnostics,
                        )
                    },
                ))
            }
            _ => match share_refusal(state) {
                Some(reason) => WaitState::Failed(DeploymentFailure::new("", &reason, &[])),
                None => WaitState::Starting,
            },
        },
    };

    WaitView {
        content: state
            .and_then(start_steps)
            .unwrap_or_else(|| BlockContent::Status(status_label(status).to_owned())),
        state: wait_state,
        elapsed: state
            .and_then(|state| elapsed(state.started_at.as_ref(), state.updated_at.as_ref())),
    }
}

/// Why a friend's model's sharing site refused the share, the manager's message when it gave one.
/// A revoked share stays revoked and a version mismatch lasts until one of the sites updates
/// Dotcore, so waiting doesn't end either.
fn share_refusal(state: Option<&ModelDeploymentState>) -> Option<String> {
    let state = state?;
    let refusal = match state.sharing_site?.connection() {
        SharingSiteConnection::Revoked => "the share was revoked",
        SharingSiteConnection::VersionMismatch => {
            "the sharing site's Dotcore version can't share with this site"
        }
        _ => return None,
    };

    Some(if state.status_message.is_empty() {
        refusal.to_owned()
    } else {
        state.status_message.clone()
    })
}

/// The deployment's name, else its catalog model's display name, else `Upstream model`.
pub(crate) fn presentation_name(deployment: &ModelDeployment) -> &str {
    if !deployment.model_deployment_name.is_empty() {
        return &deployment.model_deployment_name;
    }
    model_display_name(deployment)
}

/// The catalog model's display name for a local deployment, else `Upstream model`.
pub(crate) fn model_display_name(deployment: &ModelDeployment) -> &str {
    match deployment
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.source.as_ref())
    {
        Some(model_deployment_snapshot::Source::Local(local)) => &local.model_display_name,
        _ => "Upstream model",
    }
}

/// The start steps of a starting deployment, as the console's step bar shows them; `None` once
/// it is no longer starting. The artifact steps carry the artifacts' byte progress.
fn start_steps(state: &ModelDeploymentState) -> Option<BlockContent> {
    let steps = state
        .steps
        .as_ref()
        .filter(|steps| !steps.steps.is_empty())?;
    let current = usize::try_from(steps.current).unwrap_or(usize::MAX);
    let artifact_step = matches!(
        steps.steps().nth(current),
        Some(ModelDeploymentStep::CheckingArtifacts | ModelDeploymentStep::DownloadingArtifacts)
    );

    Some(BlockContent::Steps {
        labels: steps
            .steps()
            .map(|step| step_label(step).to_owned())
            .collect(),
        current,
        progress: state
            .progress
            .as_ref()
            .filter(|_| artifact_step)
            .map(|progress| artifact_progress(progress, state.status())),
    })
}

/// The console's word for one start step.
fn step_label(step: ModelDeploymentStep) -> &'static str {
    match step {
        ModelDeploymentStep::CheckingArtifacts => "Checking artifacts",
        ModelDeploymentStep::DownloadingArtifacts => "Downloading artifacts",
        ModelDeploymentStep::PreparingEngine => "Preparing engine",
        ModelDeploymentStep::LoadingModel => "Loading model",
        ModelDeploymentStep::Starting | ModelDeploymentStep::Unspecified => "Starting",
    }
}

/// The artifacts' byte progress as the console words it: bytes downloaded, or verified while the
/// deployment is loading, out of the total with a percentage once the total is known.
fn artifact_progress(
    progress: &ModelDeploymentProgress,
    status: ModelDeploymentStatus,
) -> StepProgress {
    let verb = if status == ModelDeploymentStatus::Loading {
        "verified"
    } else {
        "downloaded"
    };
    let completed = format_bytes(progress.completed);
    match (progress.total, progress.percent) {
        (Some(total), Some(percent)) => StepProgress {
            text: format!("{completed} / {} {verb} · {percent}%", format_bytes(total)),
            percent: Some(u8::try_from(percent.min(100)).unwrap_or(100)),
        },
        _ => StepProgress {
            text: format!("{completed} {verb}"),
            percent: None,
        },
    }
}

/// A byte count in the console's binary units: the largest unit that keeps the value at least 1,
/// with at most one decimal and grouped thousands, such as `3.1 GiB` or `1,023 bytes`.
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KiB", "MiB", "GiB", "TiB"];

    #[expect(
        clippy::cast_precision_loss,
        reason = "one decimal of a byte count is shown, as the console does"
    )]
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }

    let tenths = format!("{value:.1}");
    let (whole, fraction) = tenths.split_once('.').unwrap_or((&tenths, "0"));
    let mut grouped = String::new();
    for (index, digit) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    if fraction != "0" {
        grouped.push('.');
        grouped.push_str(fraction);
    }
    let unit = if unit == 0 && bytes == 1 {
        "byte"
    } else {
        UNITS[unit]
    };
    format!("{grouped} {unit}")
}

impl Referable for ModelDeployment {
    fn id(&self) -> &str {
        &self.model_deployment_id
    }

    fn name(&self) -> &str {
        presentation_name(self)
    }

    fn aliases(&self) -> Vec<&str> {
        vec![&self.model_deployment_name]
    }
}

#[cfg(test)]
mod tests {
    use dotcore_proto::{
        dotcore::model::v1::{
            ModelDeploymentProgressUnit, ModelDeploymentSnapshot, ModelDeploymentSteps,
            ResolvedLocalModelDeploymentSnapshot, SharingSiteObservation,
            UpstreamModelDeploymentSnapshot,
        },
        google::protobuf::Timestamp,
    };

    use super::*;

    const EVERY_STATUS: [(ModelDeploymentStatus, &str); 12] = [
        (ModelDeploymentStatus::Unspecified, "Unknown"),
        (ModelDeploymentStatus::Queued, "Queued"),
        (ModelDeploymentStatus::Preparing, "Preparing"),
        (ModelDeploymentStatus::Downloading, "Downloading"),
        (ModelDeploymentStatus::Loading, "Loading"),
        (ModelDeploymentStatus::WarmingUp, "Warming up"),
        (ModelDeploymentStatus::Ready, "Ready"),
        (ModelDeploymentStatus::Unloading, "Tearing down"),
        (ModelDeploymentStatus::Pausing, "Pausing"),
        (ModelDeploymentStatus::Paused, "Paused"),
        (ModelDeploymentStatus::Failed, "Failed"),
        (ModelDeploymentStatus::Unavailable, "Unavailable"),
    ];

    fn deployment(status: i32, desired: ModelDeploymentDesiredState) -> ModelDeployment {
        ModelDeployment {
            state: Some(ModelDeploymentState {
                status,
                ..Default::default()
            }),
            desired_state: desired as i32,
            ..Default::default()
        }
    }

    #[test]
    fn present_deployments_show_their_observed_status() {
        for (status, label) in EVERY_STATUS {
            assert_eq!(
                state_label(&deployment(
                    status as i32,
                    ModelDeploymentDesiredState::Present
                )),
                label,
                "{status:?}"
            );
        }
        assert_eq!(
            state_label(&deployment(99, ModelDeploymentDesiredState::Present)),
            "Unknown",
            "a status from a newer manager"
        );
        assert_eq!(
            state_label(&ModelDeployment::default()),
            "Unknown",
            "no state reported yet"
        );
    }

    #[test]
    fn a_requested_teardown_shows_tearing_down_whatever_the_status() {
        for (status, _) in EVERY_STATUS {
            assert_eq!(
                state_label(&deployment(
                    status as i32,
                    ModelDeploymentDesiredState::Teardown
                )),
                "Tearing down",
                "{status:?}"
            );
        }
    }

    #[test]
    fn a_requested_pause_shows_pausing_until_paused_or_unavailable() {
        for (status, _) in EVERY_STATUS {
            let expected = match status {
                ModelDeploymentStatus::Paused => "Paused",
                ModelDeploymentStatus::Unavailable => "Unavailable",
                _ => "Pausing",
            };
            assert_eq!(
                state_label(&deployment(
                    status as i32,
                    ModelDeploymentDesiredState::Paused
                )),
                expected,
                "{status:?}"
            );
        }
    }

    #[test]
    fn desired_states_have_console_words() {
        assert_eq!(
            [
                ModelDeploymentDesiredState::Unspecified,
                ModelDeploymentDesiredState::Present,
                ModelDeploymentDesiredState::Paused,
                ModelDeploymentDesiredState::Teardown,
            ]
            .map(desired_state_label),
            ["Unspecified", "Present", "Paused", "Teardown"]
        );
    }

    #[test]
    fn the_name_falls_back_to_the_model_then_to_upstream() {
        let local = |name: &str| ModelDeployment {
            model_deployment_id: "model-1".to_owned(),
            model_deployment_name: name.to_owned(),
            snapshot: Some(ModelDeploymentSnapshot {
                source: Some(model_deployment_snapshot::Source::Local(
                    ResolvedLocalModelDeploymentSnapshot {
                        model_display_name: "Gemma 4 E4B".to_owned(),
                        ..Default::default()
                    },
                )),
            }),
            ..Default::default()
        };
        let upstream = ModelDeployment {
            snapshot: Some(ModelDeploymentSnapshot {
                source: Some(model_deployment_snapshot::Source::Upstream(
                    UpstreamModelDeploymentSnapshot::default(),
                )),
            }),
            ..Default::default()
        };

        assert_eq!(local("Chat").name(), "Chat");
        assert_eq!(local("").name(), "Gemma 4 E4B");
        assert_eq!(local("").id(), "model-1");
        assert_eq!(upstream.name(), "Upstream model");
    }

    /// A deployment starting with every step, on the step at `current`, reporting `progress`.
    fn starting(
        status: ModelDeploymentStatus,
        current: u32,
        progress: Option<ModelDeploymentProgress>,
    ) -> ModelDeployment {
        ModelDeployment {
            desired_state: ModelDeploymentDesiredState::Present as i32,
            state: Some(ModelDeploymentState {
                status: status as i32,
                progress,
                steps: Some(ModelDeploymentSteps {
                    steps: [
                        ModelDeploymentStep::CheckingArtifacts,
                        ModelDeploymentStep::DownloadingArtifacts,
                        ModelDeploymentStep::PreparingEngine,
                        ModelDeploymentStep::Starting,
                        ModelDeploymentStep::LoadingModel,
                    ]
                    .map(|step| step as i32)
                    .to_vec(),
                    current,
                }),
                started_at: Some(Timestamp {
                    seconds: 1_000,
                    nanos: 0,
                }),
                updated_at: Some(Timestamp {
                    seconds: 1_252,
                    nanos: 0,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn bytes(completed: u64, total: Option<u64>, percent: Option<u32>) -> ModelDeploymentProgress {
        ModelDeploymentProgress {
            percent,
            completed,
            total,
            unit: ModelDeploymentProgressUnit::Bytes as i32,
        }
    }

    fn content(deployment: &ModelDeployment) -> BlockContent {
        wait_view(deployment).content
    }

    fn labels() -> Vec<String> {
        [
            "Checking artifacts",
            "Downloading artifacts",
            "Preparing engine",
            "Starting",
            "Loading model",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    #[test]
    fn a_starting_deployment_shows_its_steps_with_the_byte_progress_of_the_artifact_steps() {
        let gib = 1024 * 1024 * 1024;
        let downloading = starting(
            ModelDeploymentStatus::Downloading,
            1,
            Some(bytes(3_328_599_655, Some(7 * gib + gib / 5), Some(43))),
        );

        assert_eq!(
            wait_view(&downloading),
            WaitView {
                content: BlockContent::Steps {
                    labels: labels(),
                    current: 1,
                    progress: Some(StepProgress {
                        text: "3.1 GiB / 7.2 GiB downloaded · 43%".to_owned(),
                        percent: Some(43),
                    }),
                },
                state: WaitState::Starting,
                elapsed: Some(std::time::Duration::from_secs(252)),
            }
        );
        assert_eq!(
            content(&starting(
                ModelDeploymentStatus::Preparing,
                3,
                Some(bytes(10, Some(10), Some(100)))
            )),
            BlockContent::Steps {
                labels: labels(),
                current: 3,
                progress: None,
            },
            "bytes show on the artifact steps only"
        );
    }

    #[test]
    fn byte_text_follows_the_console_wording() {
        let progress = |deployment: ModelDeployment| match content(&deployment) {
            BlockContent::Steps { progress, .. } => progress,
            BlockContent::Status(status) => panic!("no steps: {status}"),
        };

        assert_eq!(
            progress(starting(
                ModelDeploymentStatus::Downloading,
                1,
                Some(bytes(1_536 * 1024 * 1024, None, None))
            )),
            Some(StepProgress {
                text: "1.5 GiB downloaded".to_owned(),
                percent: None,
            }),
            "unknown total"
        );
        assert_eq!(
            progress(starting(
                ModelDeploymentStatus::Loading,
                0,
                Some(bytes(
                    512 * 1024 * 1024,
                    Some(2 * 1024 * 1024 * 1024),
                    Some(25)
                ))
            )),
            Some(StepProgress {
                text: "512 MiB / 2 GiB verified · 25%".to_owned(),
                percent: Some(25),
            }),
            "checking while loading"
        );
    }

    #[test]
    fn byte_counts_use_the_consoles_binary_units() {
        assert_eq!(
            [
                0,
                1,
                2,
                1_023,
                1_024,
                1_536,
                1024 * 1024 * 1024,
                1_649_267_441_664,
                1024 * 1024 * 1024 * 1024 * 1024,
            ]
            .map(format_bytes),
            [
                "0 bytes",
                "1 byte",
                "2 bytes",
                "1,023 bytes",
                "1 KiB",
                "1.5 KiB",
                "1 GiB",
                "1.5 TiB",
                "1,024 TiB",
            ]
        );
    }

    #[test]
    fn a_deployment_past_its_steps_shows_its_state_word() {
        let mut ready = starting(ModelDeploymentStatus::Ready, 4, None);
        ready.state.as_mut().expect("state").steps = None;

        assert_eq!(
            wait_view(&ready),
            WaitView {
                content: BlockContent::Status("Ready".to_owned()),
                state: WaitState::Ready,
                elapsed: Some(std::time::Duration::from_secs(252)),
            }
        );
    }

    #[test]
    fn a_refused_share_fails_the_wait_and_an_offline_one_keeps_waiting() {
        let unavailable = |connection: SharingSiteConnection, message: &str| ModelDeployment {
            state: Some(ModelDeploymentState {
                status: ModelDeploymentStatus::Unavailable as i32,
                status_message: message.to_owned(),
                sharing_site: Some(SharingSiteObservation {
                    connection: connection as i32,
                    ..SharingSiteObservation::default()
                }),
                ..ModelDeploymentState::default()
            }),
            ..ModelDeployment::default()
        };
        let failed = |message: &str| WaitState::Failed(DeploymentFailure::new("", message, &[]));

        assert_eq!(
            wait_view(&unavailable(
                SharingSiteConnection::Revoked,
                "Share revoked"
            ))
            .state,
            failed("Share revoked")
        );
        assert_eq!(
            wait_view(&unavailable(SharingSiteConnection::VersionMismatch, "")).state,
            failed("the sharing site's Dotcore version can't share with this site")
        );
        assert_eq!(
            wait_view(&unavailable(SharingSiteConnection::Offline, "Offline")).state,
            WaitState::Starting
        );
    }
}
