//! Launch gate of the application reconcile pass: whether a deployment's node record lets the
//! pass launch it.
//!
//! From the deployment's lifecycle generation and the state this node recorded for it, the gate
//! decides whether a failure of this generation stands, the deployment awaits recovery, a newer
//! generation's start is uncertain, or the pass goes on to launch it. It only decides: it calls no
//! runtime, takes no lock, writes no state and logs nothing.

use dotcore_proto::dotcore::application::v1::{
    ApplicationDeploymentDeclaration, ApplicationDeploymentState, ApplicationLifecycleState,
    CurrentApplicationDeployment,
};

use super::crash::failed_state_of_generation;
use crate::application::errors::DeploymentFailureCode;

/// What a deployment's node record lets the pass do, in the order the pass checks it.
#[derive(Debug, PartialEq)]
pub(super) enum LaunchGate<'a> {
    /// The deployment failed in this generation; the failure stands until it is paused and
    /// resumed or deployed again, so the pass reports it without acting.
    FailedStands(&'a ApplicationDeploymentState),

    /// The deployment awaits recovery on this node in this generation.
    RecoveryRequired,

    /// A newer generation, `reconciled`, may have created its group on this node, so this one
    /// cannot launch safely.
    UncertainNewerStart { reconciled: u64 },

    /// Nothing in the record holds the launch back.
    Proceed,
}

/// Decides what the node's `existing` record of `desired` lets the pass do.
pub(super) fn launch_gate<'a>(
    desired: &ApplicationDeploymentDeclaration,
    existing: Option<&'a CurrentApplicationDeployment>,
) -> LaunchGate<'a> {
    if let Some(failed) = failed_state_of_generation(desired, existing) {
        return LaunchGate::FailedStands(failed);
    }
    let Some((reconciled, state)) = existing.and_then(|record| {
        Some((
            record.reconciled_lifecycle_generation?,
            record.state.as_ref()?,
        ))
    }) else {
        return LaunchGate::Proceed;
    };
    if reconciled == desired.lifecycle_generation
        && state
            .failure
            .as_ref()
            .is_some_and(|failure| failure.code == DeploymentFailureCode::RecoveryRequired.code())
    {
        return LaunchGate::RecoveryRequired;
    }
    // A newer generation that prepared its image may have created its group in the same pass, so
    // a Preparing record is as uncertain as a Starting one.
    if reconciled > desired.lifecycle_generation
        && matches!(
            state.lifecycle_state(),
            ApplicationLifecycleState::Preparing | ApplicationLifecycleState::Starting
        )
    {
        return LaunchGate::UncertainNewerStart { reconciled };
    }
    LaunchGate::Proceed
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::application::v1::ApplicationDeploymentFailure;

    use super::*;

    const GENERATION: u64 = 4;

    #[test]
    fn each_record_maps_to_its_launch_gate_in_precedence_order() {
        use ApplicationLifecycleState::{Failed, Preparing, Ready, Starting, Unavailable};

        let recovery = Some(DeploymentFailureCode::RecoveryRequired.code());
        let crashed = Some("CrashedRepeatedly");
        let failed_here = record(GENERATION, Failed, crashed);
        let recovery_failed_here = record(GENERATION, Failed, recovery);
        let recovery_here = record(GENERATION, Unavailable, recovery);
        let failed_before = record(GENERATION - 1, Failed, crashed);
        let recovery_before = record(GENERATION - 1, Unavailable, recovery);
        let preparing_newer = record(GENERATION + 1, Preparing, None);
        let starting_newer = record(GENERATION + 1, Starting, None);
        let ready_newer = record(GENERATION + 1, Ready, None);
        let starting_here = record(GENERATION, Starting, None);
        let mut stateless = record(GENERATION, Failed, crashed);
        stateless.state = None;

        let rows: Vec<(&str, Option<&CurrentApplicationDeployment>, LaunchGate<'_>)> = vec![
            ("no record", None, LaunchGate::Proceed),
            (
                "failed in this generation",
                Some(&failed_here),
                LaunchGate::FailedStands(failed_here.state.as_ref().expect("state")),
            ),
            (
                "a standing failure before recovery",
                Some(&recovery_failed_here),
                LaunchGate::FailedStands(recovery_failed_here.state.as_ref().expect("state")),
            ),
            (
                "awaits recovery in this generation",
                Some(&recovery_here),
                LaunchGate::RecoveryRequired,
            ),
            (
                "failed in an older generation",
                Some(&failed_before),
                LaunchGate::Proceed,
            ),
            (
                "awaited recovery in an older generation",
                Some(&recovery_before),
                LaunchGate::Proceed,
            ),
            (
                "a newer generation preparing",
                Some(&preparing_newer),
                LaunchGate::UncertainNewerStart {
                    reconciled: GENERATION + 1,
                },
            ),
            (
                "a newer generation starting",
                Some(&starting_newer),
                LaunchGate::UncertainNewerStart {
                    reconciled: GENERATION + 1,
                },
            ),
            (
                "a newer generation settled",
                Some(&ready_newer),
                LaunchGate::Proceed,
            ),
            (
                "starting in this generation",
                Some(&starting_here),
                LaunchGate::Proceed,
            ),
            (
                "a record without state",
                Some(&stateless),
                LaunchGate::Proceed,
            ),
        ];

        let desired = ApplicationDeploymentDeclaration {
            application_deployment_id: "app".to_owned(),
            lifecycle_generation: GENERATION,
            ..Default::default()
        };
        for (name, existing, expected) in rows {
            assert_eq!(launch_gate(&desired, existing), expected, "{name}");
        }
    }

    fn record(
        reconciled: u64,
        lifecycle: ApplicationLifecycleState,
        failure: Option<&str>,
    ) -> CurrentApplicationDeployment {
        CurrentApplicationDeployment {
            application_deployment_id: "app".to_owned(),
            record_revision: 1,
            state: Some(ApplicationDeploymentState {
                lifecycle_state: lifecycle as i32,
                failure: failure.map(|code| ApplicationDeploymentFailure {
                    code: code.to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            reconciled_lifecycle_generation: Some(reconciled),
        }
    }
}
