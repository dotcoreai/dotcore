use std::time::SystemTime;

use dotcore_catalog::{Catalog, OciArtifactPolicy};
use dotcore_domain::timing::Timing;
use dotcore_node_hardware::{MachineDescription, MachineWorkload};
use dotcore_proto::dotcore::{
    catalog::v1::UseCase,
    deployment::v1::ExactPlacement,
    model::v1::{
        ModelDeployment, ModelDeploymentIntent, ModelDeploymentSnapshot,
        ResolvedLocalModelDeploymentSnapshot, ResolvedSelectedTarget, ResolvedSizing,
        model_deployment_snapshot,
    },
    observation::v1::AcceleratorMemoryArchitecture,
    site::v1::{
        ExecutionTarget, ModelRuntimeBinding, execution_target::RuntimeBinding,
        model_runtime_binding::Adapter,
    },
};
use dotcore_site::node::target_inventory::{
    NodeAcceleratorObservation, RuntimePlatformObservation, TargetCapabilityReconciler,
};

use super::{RecommendationFit, UseCaseRecommendations, recommend_models};
use crate::model::memory_evidence::{
    MemoryEvidence, NodeReport, Process, ProjectedDeployment, Reading,
};

use RecommendationFit::{FitsNow, NeedsMemoryFreed, Unknown, Unreachable};
use UseCase::{ChatAssistant, Coding, ImageGeneration};

/// Expected recommendations for one site of declared machines under one occupancy and use case.
struct Case {
    machines: &'static [&'static str],
    occupancy: Occupancy,
    use_case: UseCase,
    rows: Vec<Row>,
}

/// What runs on the site's machines when recommendations are read.
#[derive(Clone, Copy, Debug)]
enum Occupancy {
    Idle,

    /// One ready deployment of the model and profile on the site's first machine, using its
    /// estimate.
    Running(&'static str, &'static str),

    /// One ready deployment of the model and profile on the site's first machine, using 30 GB.
    Filling(&'static str, &'static str),

    /// One failed deployment of the model and profile on the site's first machine, using nothing.
    Failed(&'static str, &'static str),

    /// One deployment of the model and profile that should run on the site's first machine, but
    /// that no current status from it covers, so it claims its estimate.
    Uncovered(&'static str, &'static str),

    /// One deployment of the model and profile being paused on the site's first machine, which
    /// still reports it loaded and using its estimate.
    Pausing(&'static str, &'static str),

    /// One deployment of unknown size still downloading on the site's first machine.
    StartingUnsized,

    /// The site's first machine last reported long ago.
    Stale,

    /// The site's first machine last reported long ago, with one ready deployment of the model
    /// and profile on it, using its estimate.
    StaleRunning(&'static str, &'static str),
}

/// One expected row: `model/profile`, its context per request, then each target with its fit,
/// the model deployment of the profile running or starting there, and the total context a
/// deployment starts from.
type Row = (
    &'static str,
    u64,
    Vec<(&'static str, RecommendationFit, Option<&'static str>, u64)>,
);

#[test]
fn declared_machines_get_exact_ranked_recommendations_per_use_case_and_occupancy() {
    let cases = [
        // 8 GiB GPU: the GPU-model entry is unsupported and the entries above its memory or their
        // minimum are dropped; the chat assistant falls back to the vendor class.
        Case {
            machines: &["s8"],
            occupancy: Occupancy::Idle,
            use_case: Coding,
            rows: vec![("small/q4", 32_768, vec![("s8", FitsNow, None, 59_392)])],
        },
        Case {
            machines: &["s8"],
            occupancy: Occupancy::Idle,
            use_case: ChatAssistant,
            rows: vec![("small/q4", 32_768, vec![("s8", FitsNow, None, 59_392)])],
        },
        // 32 GiB GPU of the model the GPU-model class names: its only configuration comes first.
        Case {
            machines: &["x32"],
            occupancy: Occupancy::Idle,
            use_case: Coding,
            rows: vec![
                ("x-only/x", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("big/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("mid/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("small/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
            ],
        },
        Case {
            machines: &["x32"],
            occupancy: Occupancy::Idle,
            use_case: ChatAssistant,
            rows: vec![
                ("mid/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("small/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
            ],
        },
        // The running model is deployed and a second one needs its memory freed; it starts from
        // the derived total without room for a largest fit.
        Case {
            machines: &["x32"],
            occupancy: Occupancy::Running("big", "q4"),
            use_case: Coding,
            rows: vec![
                ("x-only/x", 32_768, vec![("x32", FitsNow, None, 101_376)]),
                (
                    "big/q4",
                    32_768,
                    vec![("x32", NeedsMemoryFreed, Some("big-q4"), 131_072)],
                ),
                ("mid/q4", 32_768, vec![("x32", FitsNow, None, 81_920)]),
                ("small/q4", 32_768, vec![("x32", FitsNow, None, 121_856)]),
            ],
        },
        Case {
            machines: &["x32"],
            occupancy: Occupancy::Running("big", "q4"),
            use_case: ChatAssistant,
            rows: vec![
                ("mid/q4", 32_768, vec![("x32", FitsNow, None, 81_920)]),
                ("small/q4", 32_768, vec![("x32", FitsNow, None, 121_856)]),
            ],
        },
        // Macs: entry minimums on system memory separate 16, 32 and 64 GiB.
        Case {
            machines: &["mac16"],
            occupancy: Occupancy::Idle,
            use_case: Coding,
            rows: vec![("small/q4", 32_768, vec![("mac16", FitsNow, None, 87_040)])],
        },
        Case {
            machines: &["mac16"],
            occupancy: Occupancy::Idle,
            use_case: ChatAssistant,
            rows: vec![("small/q4", 32_768, vec![("mac16", FitsNow, None, 87_040)])],
        },
        Case {
            machines: &["mac32"],
            occupancy: Occupancy::Idle,
            use_case: Coding,
            rows: vec![
                ("mid/q4", 32_768, vec![("mac32", FitsNow, None, 131_072)]),
                ("small/q4", 32_768, vec![("mac32", FitsNow, None, 131_072)]),
            ],
        },
        Case {
            machines: &["mac32"],
            occupancy: Occupancy::Idle,
            use_case: ChatAssistant,
            rows: vec![
                ("mid/q4", 32_768, vec![("mac32", FitsNow, None, 131_072)]),
                ("small/q4", 32_768, vec![("mac32", FitsNow, None, 131_072)]),
            ],
        },
        Case {
            machines: &["mac64"],
            occupancy: Occupancy::Idle,
            use_case: Coding,
            rows: vec![
                ("big/q4", 32_768, vec![("mac64", FitsNow, None, 131_072)]),
                ("mid/q4", 32_768, vec![("mac64", FitsNow, None, 131_072)]),
                ("small/q4", 32_768, vec![("mac64", FitsNow, None, 131_072)]),
            ],
        },
        Case {
            machines: &["mac64"],
            occupancy: Occupancy::Running("mid", "q4"),
            use_case: Coding,
            rows: vec![
                ("big/q4", 32_768, vec![("mac64", FitsNow, None, 131_072)]),
                (
                    "mid/q4",
                    32_768,
                    vec![("mac64", FitsNow, Some("mid-q4"), 131_072)],
                ),
                ("small/q4", 32_768, vec![("mac64", FitsNow, None, 131_072)]),
            ],
        },
        // Unified 128 GiB: its own coding list, the vendor class's chat assistant list.
        Case {
            machines: &["uni128"],
            occupancy: Occupancy::Idle,
            use_case: Coding,
            rows: vec![
                ("big/q4", 32_768, vec![("uni128", FitsNow, None, 131_072)]),
                ("mid/q4", 32_768, vec![("uni128", FitsNow, None, 131_072)]),
            ],
        },
        Case {
            machines: &["uni128"],
            occupancy: Occupancy::Idle,
            use_case: ChatAssistant,
            rows: vec![
                ("mid/q4", 32_768, vec![("uni128", FitsNow, None, 131_072)]),
                ("small/q4", 32_768, vec![("uni128", FitsNow, None, 131_072)]),
            ],
        },
        // A deployment of unknown size still starting leaves free memory unknown, while the
        // total memory still decides what is kept.
        Case {
            machines: &["uni128"],
            occupancy: Occupancy::StartingUnsized,
            use_case: Coding,
            rows: vec![
                ("big/q4", 32_768, vec![("uni128", Unknown, None, 131_072)]),
                ("mid/q4", 32_768, vec![("uni128", Unknown, None, 131_072)]),
            ],
        },
        // A starting deployment names its profile's row.
        Case {
            machines: &["uni128"],
            occupancy: Occupancy::StartingUnsized,
            use_case: ChatAssistant,
            rows: vec![
                ("mid/q4", 32_768, vec![("uni128", Unknown, None, 131_072)]),
                (
                    "small/q4",
                    32_768,
                    vec![("uni128", Unknown, Some("small-q4"), 131_072)],
                ),
            ],
        },
        // Two machines: rows merge by their best position in either list, then the higher
        // intelligence score, and name every target that runs them.
        Case {
            machines: &["mac64", "x32"],
            occupancy: Occupancy::Idle,
            use_case: Coding,
            rows: vec![
                ("x-only/x", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                (
                    "big/q4",
                    32_768,
                    vec![
                        ("mac64", FitsNow, None, 131_072),
                        ("x32", FitsNow, None, 131_072),
                    ],
                ),
                (
                    "mid/q4",
                    32_768,
                    vec![
                        ("mac64", FitsNow, None, 131_072),
                        ("x32", FitsNow, None, 131_072),
                    ],
                ),
                (
                    "small/q4",
                    32_768,
                    vec![
                        ("mac64", FitsNow, None, 131_072),
                        ("x32", FitsNow, None, 131_072),
                    ],
                ),
            ],
        },
        Case {
            machines: &["mac64", "x32"],
            occupancy: Occupancy::Idle,
            use_case: ChatAssistant,
            rows: vec![
                (
                    "mid/q4",
                    32_768,
                    vec![
                        ("mac64", FitsNow, None, 131_072),
                        ("x32", FitsNow, None, 131_072),
                    ],
                ),
                (
                    "small/q4",
                    32_768,
                    vec![
                        ("mac64", FitsNow, None, 131_072),
                        ("x32", FitsNow, None, 131_072),
                    ],
                ),
            ],
        },
        // Image generation has no model lists.
        Case {
            machines: &["mac64", "x32"],
            occupancy: Occupancy::Idle,
            use_case: ImageGeneration,
            rows: vec![],
        },
        // A machine that stopped reporting keeps the rows its last reported hardware holds, each
        // unreachable and starting from the derived total, since what is free there is unknown.
        Case {
            machines: &["x32"],
            occupancy: Occupancy::Stale,
            use_case: Coding,
            rows: vec![
                (
                    "x-only/x",
                    32_768,
                    vec![("x32", Unreachable, None, 131_072)],
                ),
                ("big/q4", 32_768, vec![("x32", Unreachable, None, 131_072)]),
                ("mid/q4", 32_768, vec![("x32", Unreachable, None, 131_072)]),
                (
                    "small/q4",
                    32_768,
                    vec![("x32", Unreachable, None, 131_072)],
                ),
            ],
        },
        // What runs on an unreachable machine is deployed there, and never drops an entry its
        // last reported total holds.
        Case {
            machines: &["x32"],
            occupancy: Occupancy::StaleRunning("big", "q4"),
            use_case: Coding,
            rows: vec![
                (
                    "x-only/x",
                    32_768,
                    vec![("x32", Unreachable, None, 131_072)],
                ),
                (
                    "big/q4",
                    32_768,
                    vec![("x32", Unreachable, Some("big-q4"), 131_072)],
                ),
                ("mid/q4", 32_768, vec![("x32", Unreachable, None, 131_072)]),
                (
                    "small/q4",
                    32_768,
                    vec![("x32", Unreachable, None, 131_072)],
                ),
            ],
        },
        // An unreachable machine beside a reachable one: each target keeps its own fit in a row.
        Case {
            machines: &["mac64", "x32"],
            occupancy: Occupancy::Stale,
            use_case: Coding,
            rows: vec![
                ("x-only/x", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                (
                    "big/q4",
                    32_768,
                    vec![
                        ("mac64", Unreachable, None, 131_072),
                        ("x32", FitsNow, None, 131_072),
                    ],
                ),
                (
                    "mid/q4",
                    32_768,
                    vec![
                        ("mac64", Unreachable, None, 131_072),
                        ("x32", FitsNow, None, 131_072),
                    ],
                ),
                (
                    "small/q4",
                    32_768,
                    vec![
                        ("mac64", Unreachable, None, 131_072),
                        ("x32", FitsNow, None, 131_072),
                    ],
                ),
            ],
        },
    ];

    let catalog = catalog();
    for case in cases {
        let label = format!(
            "{} {:?} {}",
            case.machines.join("+"),
            case.occupancy,
            case.use_case.as_str_name()
        );
        let (targets, inventory, deployments) = site(case.machines, case.occupancy);

        let recommendations = recommend_models(
            &catalog,
            &targets,
            Some(&inventory),
            &deployments,
            &[case.use_case],
            false,
        );

        assert_eq!(
            recommendations
                .iter()
                .map(|list| list.use_case)
                .collect::<Vec<_>>(),
            [case.use_case],
            "{label}"
        );
        assert_eq!(rows(&recommendations[0]), owned(case.rows), "{label}");
    }
}

#[test]
fn every_use_case_asked_gets_its_own_list_in_the_order_asked() {
    let catalog = catalog();
    let (targets, inventory, deployments) = site(&["s8"], Occupancy::Idle);

    let recommendations = recommend_models(
        &catalog,
        &targets,
        Some(&inventory),
        &deployments,
        &[ImageGeneration, ChatAssistant, Coding],
        false,
    );

    assert_eq!(
        recommendations.iter().map(rows).collect::<Vec<_>>(),
        [
            Vec::new(),
            owned(vec![(
                "small/q4",
                32_768,
                vec![("s8", FitsNow, None, 59_392)]
            )]),
            owned(vec![(
                "small/q4",
                32_768,
                vec![("s8", FitsNow, None, 59_392)]
            )]),
        ]
    );

    // Without an inventory every target is unknown and nothing is recommended.
    assert_eq!(
        recommend_models(&catalog, &targets, None, &deployments, &[Coding], false)
            .iter()
            .map(rows)
            .collect::<Vec<_>>(),
        [Vec::<OwnedRow>::new()]
    );
}

#[test]
fn entries_are_sized_with_their_context_per_request() {
    // The dedicated coding entry asks for 131072 tokens per request, the dedicated chat entry
    // leaves it to the engine default, and the unified coding entry asks for 32768.
    let catalog = catalog_with_lists(&[
        (
            "nvidia-dedicated",
            r#"
hardwareClassId: "nvidia-dedicated"
useCases:
  - useCase: "USE_CASE_CODING"
    entries:
      - { modelId: "mid", profileId: "q4", contextTokensPerRequest: 131072 }
  - useCase: "USE_CASE_CHAT_ASSISTANT"
    entries:
      - { modelId: "mid", profileId: "q4" }
"#,
        ),
        (
            "nvidia-unified",
            r#"
hardwareClassId: "nvidia-unified"
useCases:
  - useCase: "USE_CASE_CODING"
    entries:
      - { modelId: "mid", profileId: "q4", contextTokensPerRequest: 32768 }
"#,
        ),
    ]);
    let read = |machines, occupancy| {
        let (targets, inventory, deployments) = site(machines, occupancy);
        recommend_models(
            &catalog,
            &targets,
            Some(&inventory),
            &deployments,
            &[Coding, ChatAssistant],
            false,
        )
        .iter()
        .map(rows)
        .collect::<Vec<_>>()
    };

    // Idle 32 GiB GPU: one request fits at either context; the profile's 4 parallel requests of
    // 131072 tokens start from the largest total that fits, 4 of 32768 from their product.
    assert_eq!(
        read(&["x32"], Occupancy::Idle),
        [
            owned(vec![(
                "mid/q4",
                131_072,
                vec![("x32", FitsNow, None, 274_432)]
            )]),
            owned(vec![(
                "mid/q4",
                32_768,
                vec![("x32", FitsNow, None, 131_072)]
            )]),
        ]
    );

    // Beside a running model, one request of 131072 tokens needs memory freed, and would start
    // lower at the largest total that fits, where 32768 fit; the coding contexts stay separate rows.
    assert_eq!(
        read(&["x32", "uni128"], Occupancy::Running("big", "q4")),
        [
            owned(vec![
                ("mid/q4", 32_768, vec![("uni128", FitsNow, None, 131_072)]),
                (
                    "mid/q4",
                    131_072,
                    vec![("x32", NeedsMemoryFreed, None, 81_920)]
                ),
            ]),
            owned(vec![(
                "mid/q4",
                32_768,
                vec![("x32", FitsNow, None, 81_920)]
            )]),
        ]
    );
}

#[test]
fn can_start_now_keeps_deployed_and_fitting_targets_with_deployed_rows_first() {
    let cases = [
        // Idle 32 GiB GPU: every row fits now.
        Case {
            machines: &["x32"],
            occupancy: Occupancy::Idle,
            use_case: Coding,
            rows: vec![
                ("x-only/x", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("big/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("mid/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("small/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
            ],
        },
        // The running model's row comes first, its deployed target before the fitting one; other
        // rows keep their rank and order their targets by machine.
        Case {
            machines: &["x32", "mac64"],
            occupancy: Occupancy::Running("mid", "q4"),
            use_case: Coding,
            rows: vec![
                (
                    "mid/q4",
                    32_768,
                    vec![
                        ("x32", FitsNow, Some("mid-q4"), 131_072),
                        ("mac64", FitsNow, None, 131_072),
                    ],
                ),
                ("x-only/x", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                (
                    "big/q4",
                    32_768,
                    vec![
                        ("mac64", FitsNow, None, 131_072),
                        ("x32", FitsNow, None, 81_920),
                    ],
                ),
                (
                    "small/q4",
                    32_768,
                    vec![
                        ("mac64", FitsNow, None, 131_072),
                        ("x32", FitsNow, None, 131_072),
                    ],
                ),
            ],
        },
        // A machine filled by another model starts nothing new, but its own row stays.
        Case {
            machines: &["x32"],
            occupancy: Occupancy::Filling("x-only", "x"),
            use_case: ChatAssistant,
            rows: vec![],
        },
        Case {
            machines: &["x32"],
            occupancy: Occupancy::Filling("x-only", "x"),
            use_case: Coding,
            rows: vec![(
                "x-only/x",
                32_768,
                vec![("x32", NeedsMemoryFreed, Some("x-only-x"), 131_072)],
            )],
        },
        // An unreachable machine's targets are dropped, even with a deployment there.
        Case {
            machines: &["mac64", "x32"],
            occupancy: Occupancy::StaleRunning("big", "q4"),
            use_case: Coding,
            rows: vec![
                ("x-only/x", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("big/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("mid/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("small/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
            ],
        },
        // A failed deployment names no row and holds no memory.
        Case {
            machines: &["x32"],
            occupancy: Occupancy::Failed("x-only", "x"),
            use_case: Coding,
            rows: vec![
                ("x-only/x", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("big/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("mid/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("small/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
            ],
        },
        // A deployment no current node status covers names its row first and claims its
        // estimate, leaving the same room as one running there.
        Case {
            machines: &["x32"],
            occupancy: Occupancy::Uncovered("mid", "q4"),
            use_case: Coding,
            rows: vec![
                (
                    "mid/q4",
                    32_768,
                    vec![("x32", FitsNow, Some("mid-q4"), 131_072)],
                ),
                ("x-only/x", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("big/q4", 32_768, vec![("x32", FitsNow, None, 81_920)]),
                ("small/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
            ],
        },
        // A deployment being paused still holds its memory until its node confirms the pause,
        // but no longer runs its profile, so it names no row.
        Case {
            machines: &["x32"],
            occupancy: Occupancy::Pausing("mid", "q4"),
            use_case: Coding,
            rows: vec![
                ("x-only/x", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("big/q4", 32_768, vec![("x32", FitsNow, None, 81_920)]),
                ("mid/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
                ("small/q4", 32_768, vec![("x32", FitsNow, None, 131_072)]),
            ],
        },
        // Unknown free memory keeps only the starting deployment's row.
        Case {
            machines: &["uni128"],
            occupancy: Occupancy::StartingUnsized,
            use_case: ChatAssistant,
            rows: vec![(
                "small/q4",
                32_768,
                vec![("uni128", Unknown, Some("small-q4"), 131_072)],
            )],
        },
    ];

    let catalog = catalog();
    for case in cases {
        let label = format!(
            "{} {:?} {}",
            case.machines.join("+"),
            case.occupancy,
            case.use_case.as_str_name()
        );
        let (targets, inventory, deployments) = site(case.machines, case.occupancy);

        let recommendations = recommend_models(
            &catalog,
            &targets,
            Some(&inventory),
            &deployments,
            &[case.use_case],
            true,
        );

        assert_eq!(
            recommendations.iter().map(rows).collect::<Vec<_>>(),
            [owned(case.rows)],
            "{label}"
        );
    }
}

#[test]
fn a_running_deployment_serves_every_context_per_request_of_its_profile() {
    // Coding asks for 262144 tokens per request and the chat assistant for the default 32768.
    let catalog = catalog_with_lists(&[(
        "nvidia-dedicated",
        r#"
hardwareClassId: "nvidia-dedicated"
useCases:
  - useCase: "USE_CASE_CODING"
    entries:
      - { modelId: "mid", profileId: "q4", contextTokensPerRequest: 262144 }
  - useCase: "USE_CASE_CHAT_ASSISTANT"
    entries:
      - { modelId: "mid", profileId: "q4" }
"#,
    )]);
    let read = |occupancy, can_start_now| {
        let (targets, inventory, deployments) = site(&["x32"], occupancy);
        recommend_models(
            &catalog,
            &targets,
            Some(&inventory),
            &deployments,
            &[Coding, ChatAssistant],
            can_start_now,
        )
        .iter()
        .map(rows)
        .collect::<Vec<_>>()
    };

    // Idle, one request of 262144 tokens fits now; 4 start from the largest total that fits.
    assert_eq!(
        read(Occupancy::Idle, true),
        [
            owned(vec![(
                "mid/q4",
                262_144,
                vec![("x32", FitsNow, None, 274_432)]
            )]),
            owned(vec![(
                "mid/q4",
                32_768,
                vec![("x32", FitsNow, None, 131_072)]
            )]),
        ]
    );

    // Beside the same profile running at its defaults, one more request of 262144 tokens would need
    // memory freed, and would start lower at the largest total that fits, but the running
    // deployment is offered for coding too, with or without the option.
    let running = [
        owned(vec![(
            "mid/q4",
            262_144,
            vec![("x32", NeedsMemoryFreed, Some("mid-q4"), 181_248)],
        )]),
        owned(vec![(
            "mid/q4",
            32_768,
            vec![("x32", FitsNow, Some("mid-q4"), 131_072)],
        )]),
    ];
    assert_eq!(read(Occupancy::Running("mid", "q4"), true), running);
    assert_eq!(read(Occupancy::Running("mid", "q4"), false), running);

    // Only the coding row starts below its context per request there.
    let (targets, inventory, deployments) = site(&["x32"], Occupancy::Running("mid", "q4"));
    assert_eq!(
        recommend_models(
            &catalog,
            &targets,
            Some(&inventory),
            &deployments,
            &[Coding, ChatAssistant],
            false,
        )
        .iter()
        .flat_map(|list| &list.rows)
        .flat_map(|row| &row.targets)
        .map(|target| target.starting_context_tokens_per_request)
        .collect::<Vec<_>>(),
        [Some(181_248), None]
    );
}

/// The rows of one use case's recommendations, in the form `Row` describes.
fn rows(recommendations: &UseCaseRecommendations) -> Vec<OwnedRow> {
    recommendations
        .rows
        .iter()
        .map(|row| {
            let targets = row
                .targets
                .iter()
                .map(|target| {
                    (
                        target.placement.execution_target_id.clone(),
                        target.fit,
                        target.model_deployment_id.clone(),
                        target.starting_total_context_tokens,
                    )
                })
                .collect();
            (
                format!("{}/{}", row.model_id, row.profile_id),
                row.context_tokens_per_request,
                targets,
            )
        })
        .collect()
}

/// Expected rows in the form `rows` reads them.
fn owned(rows: Vec<Row>) -> Vec<OwnedRow> {
    rows.into_iter()
        .map(|(name, context_tokens_per_request, targets)| {
            let targets = targets
                .into_iter()
                .map(|(target, fit, deployment, starting)| {
                    (
                        target.to_owned(),
                        fit,
                        deployment.map(str::to_owned),
                        Some(starting),
                    )
                })
                .collect();
            (name.to_owned(), context_tokens_per_request, targets)
        })
        .collect()
}

type OwnedRow = (
    String,
    u64,
    Vec<(String, RecommendationFit, Option<String>, Option<u64>)>,
);

/// One target per machine, named after it, with the inventory the machines report under
/// `occupancy` and the site's deployments.
fn site(
    machines: &[&str],
    occupancy: Occupancy,
) -> (
    Vec<ExecutionTarget>,
    dotcore_site::node::target_inventory::TargetCapabilityInventory,
    Vec<ProjectedDeployment>,
) {
    let now = SystemTime::now();
    let described = machines
        .iter()
        .map(|&machine| MachineDescription::from_yaml(machine, machine_yaml(machine)))
        .collect::<Result<Vec<_>, _>>()
        .expect("declared machines");
    let targets = described
        .iter()
        .map(|description| target(description.name(), description))
        .collect::<Vec<_>>();

    let first = &targets[0];
    let first_gpu = described[0].gpu_ids().next().expect("a GPU").to_owned();
    let architecture = described[0].accelerator_facts()[0].memory_architecture();
    let (deployments, workloads) = match occupancy {
        Occupancy::Idle | Occupancy::Stale => (Vec::new(), Vec::new()),
        Occupancy::Running(model, profile)
        | Occupancy::Filling(model, profile)
        | Occupancy::StaleRunning(model, profile)
        | Occupancy::Pausing(model, profile) => {
            let bytes = if matches!(occupancy, Occupancy::Filling(..)) {
                30_000_000_000
            } else {
                default_estimate(model)
            };
            let loaded = MemoryEvidence {
                should_run: !matches!(occupancy, Occupancy::Pausing(..)),
                ..reported(Process::Loaded)
            };
            (
                vec![deployment(
                    first,
                    architecture,
                    (model, profile),
                    loaded,
                    Some(bytes),
                )],
                vec![MachineWorkload {
                    gpu_bytes: [(first_gpu, bytes)].into(),
                    host_bytes: 0,
                }],
            )
        }
        Occupancy::Failed(model, profile) => (
            vec![deployment(
                first,
                architecture,
                (model, profile),
                MemoryEvidence {
                    confirmed_stop: true,
                    ..reported(Process::Stopped)
                },
                Some(default_estimate(model)),
            )],
            Vec::new(),
        ),
        Occupancy::Uncovered(model, profile) => (
            vec![deployment(
                first,
                architecture,
                (model, profile),
                MemoryEvidence {
                    report: None,
                    ..reported(Process::Loaded)
                },
                Some(default_estimate(model)),
            )],
            Vec::new(),
        ),
        Occupancy::StartingUnsized => (
            vec![deployment(
                first,
                architecture,
                ("small", "q4"),
                reported(Process::Starting),
                None,
            )],
            Vec::new(),
        ),
    };
    let first_stale = matches!(occupancy, Occupancy::Stale | Occupancy::StaleRunning(..));
    let stale = |index: usize| index == 0 && first_stale;
    let reported_at = |index: usize| {
        if stale(index) {
            now - 2 * Timing::test().node_control.capability_max_age
        } else {
            now
        }
    };

    let accelerators = described
        .iter()
        .enumerate()
        .map(|(index, description)| {
            let running = if index == 0 { &workloads[..] } else { &[] };
            let snapshot = description
                .render(running, reported_at(index))
                .expect("rendered snapshot");
            NodeAcceleratorObservation::from_hardware_snapshot(
                description.name(),
                &snapshot,
                stale(index),
            )
        })
        .collect::<Vec<_>>();
    let platforms = described
        .iter()
        .enumerate()
        .map(|(index, description)| {
            RuntimePlatformObservation::available_at(
                description.name(),
                description.platform().clone(),
                reported_at(index),
            )
        })
        .collect::<Vec<_>>();
    let inventory = TargetCapabilityReconciler::reconcile(
        &targets,
        platforms,
        accelerators,
        Timing::test().node_control.capability_max_age,
        now,
    );
    (targets, inventory, deployments)
}

/// The model execution target of a machine's first GPU: a native target on a Mac, a Docker one
/// elsewhere.
fn target(name: &str, description: &MachineDescription) -> ExecutionTarget {
    let platform = description.platform();
    let adapter = if platform.is_linux() {
        Adapter::DockerRuntime(Default::default())
    } else {
        Adapter::NativeRuntime(Default::default())
    };
    ExecutionTarget {
        execution_target_id: name.to_owned(),
        display_name: name.to_owned(),
        site_node_id: name.to_owned(),
        platform: Some(platform.to_oci_platform()),
        accelerator_device_ids: description.gpu_ids().take(1).map(str::to_owned).collect(),
        runtime_binding: Some(RuntimeBinding::ModelRuntime(ModelRuntimeBinding {
            adapter: Some(adapter),
        })),
    }
}

/// A local deployment of a model and profile on `target`, whose devices have `architecture`
/// memory, sized at `bytes` of accelerator memory when known, with the node `evidence` that
/// decides how it holds memory.
fn deployment(
    target: &ExecutionTarget,
    architecture: AcceleratorMemoryArchitecture,
    (model_id, profile_id): (&str, &str),
    evidence: MemoryEvidence,
    bytes: Option<u64>,
) -> ProjectedDeployment {
    ProjectedDeployment {
        deployment: ModelDeployment {
            model_deployment_id: format!("{model_id}-{profile_id}"),
            intent: Some(ModelDeploymentIntent {
                placement: Some(ExactPlacement {
                    site_node_id: target.site_node_id.clone(),
                    execution_target_id: target.execution_target_id.clone(),
                }),
                ..Default::default()
            }),
            snapshot: Some(ModelDeploymentSnapshot {
                source: Some(model_deployment_snapshot::Source::Local(
                    ResolvedLocalModelDeploymentSnapshot {
                        model_id: model_id.to_owned(),
                        profile_id: profile_id.to_owned(),
                        selected_target: Some(ResolvedSelectedTarget {
                            accelerator_memory_architecture: architecture as i32,
                            ..Default::default()
                        }),
                        sizing: bytes.map(|bytes| ResolvedSizing {
                            accelerator_memory_bytes: Some(bytes),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )),
            }),
            ..Default::default()
        },
        memory: Some(evidence),
    }
}

/// Evidence of a deployment that should run, whose node reports its `process` and attributes
/// no memory to it.
fn reported(process: Process) -> MemoryEvidence {
    MemoryEvidence {
        should_run: true,
        confirmed_stop: false,
        report: Some(NodeReport {
            process,
            reading: Reading::NotMeasurable,
        }),
    }
}

/// Accelerator memory of a fixture model at a 32768-token total context.
fn default_estimate(model_id: &str) -> u64 {
    let model = MODELS
        .iter()
        .find(|model| model.id == model_id)
        .expect("fixture model");
    model.weight_bytes + 32_768 * BYTES_PER_CONTEXT_TOKEN
}

const BYTES_PER_CONTEXT_TOKEN: u64 = 100_000;

/// The declared machines, each with one GPU.
fn machine_yaml(machine: &str) -> &'static str {
    match machine {
        "s8" => NVIDIA_8G,
        "x32" => NVIDIA_X_32G,
        "mac16" => MAC_16G,
        "mac32" => MAC_32G,
        "mac64" => MAC_64G,
        "uni128" => UNIFIED_128G,
        other => panic!("unknown machine {other}"),
    }
}

/// A dedicated 8 GiB NVIDIA GPU of a model no class names, beside 32 GiB of host memory.
const NVIDIA_8G: &str = r#"
platform: linux/amd64
cpuCount: 8
hostMemory: { totalBytes: 34359738368, idleUsedBytes: 4294967296 }
gpus:
  - id: GPU-s8
    vendor: nvidia
    model: Fixture GPU S
    driverVersion: "580.173.02"
    memory: { architecture: dedicated, totalBytes: 8589934592, reservedBytes: 536870912 }
"#;

/// A dedicated 32 GiB NVIDIA GPU of the model the GPU-model class names, beside 64 GiB of host
/// memory.
pub(crate) const NVIDIA_X_32G: &str = r#"
platform: linux/amd64
cpuCount: 16
hostMemory: { totalBytes: 68719476736, idleUsedBytes: 4294967296 }
gpus:
  - id: GPU-x32
    vendor: nvidia
    model: Fixture GPU X
    driverVersion: "580.173.02"
    memory: { architecture: dedicated, totalBytes: 34359738368, reservedBytes: 536870912 }
"#;

/// A 16 GiB Mac, 4 GiB in use at idle.
const MAC_16G: &str = r#"
platform: darwin/arm64
cpuCount: 8
hostMemory: { totalBytes: 17179869184, idleUsedBytes: 4294967296 }
gpus:
  - { id: apple-gpu-0, vendor: apple, model: Fixture Apple GPU, memory: { architecture: unified } }
"#;

/// A 32 GiB Mac, 6 GiB in use at idle.
const MAC_32G: &str = r#"
platform: darwin/arm64
cpuCount: 10
hostMemory: { totalBytes: 34359738368, idleUsedBytes: 6442450944 }
gpus:
  - { id: apple-gpu-0, vendor: apple, model: Fixture Apple GPU, memory: { architecture: unified } }
"#;

/// A 64 GiB Mac, 8 GiB in use at idle.
pub(crate) const MAC_64G: &str = r#"
platform: darwin/arm64
cpuCount: 16
hostMemory: { totalBytes: 68719476736, idleUsedBytes: 8589934592 }
gpus:
  - { id: apple-gpu-0, vendor: apple, model: Fixture Apple GPU, memory: { architecture: unified } }
"#;

/// An NVIDIA GPU sharing 128 GiB of unified memory with its host, 8 GiB in use at idle.
const UNIFIED_128G: &str = r#"
platform: linux/arm64
cpuCount: 20
hostMemory: { totalBytes: 137438953472, idleUsedBytes: 8589934592 }
gpus:
  - id: GPU-uni128
    vendor: nvidia
    model: Fixture Unified GPU
    driverVersion: "580.173.02"
    memory: { architecture: unified }
"#;

/// One fixture model, with one configuration and one profile. Its estimate adds 100 kB per token
/// of total context to its weights.
struct FixtureModel {
    id: &'static str,
    weight_bytes: u64,
    intelligence: u32,
    classes: &'static [&'static str],
    profile: &'static str,
}

const MODELS: &[FixtureModel] = &[
    FixtureModel {
        id: "x-only",
        weight_bytes: 4_000_000_000,
        intelligence: 45,
        classes: &["nvidia-x"],
        profile: "x",
    },
    FixtureModel {
        id: "big",
        weight_bytes: 16_000_000_000,
        intelligence: 40,
        classes: CHAT_CLASSES,
        profile: "q4",
    },
    FixtureModel {
        id: "mid",
        weight_bytes: 6_000_000_000,
        intelligence: 25,
        classes: CHAT_CLASSES,
        profile: "q4",
    },
    FixtureModel {
        id: "small",
        weight_bytes: 2_000_000_000,
        intelligence: 10,
        classes: CHAT_CLASSES,
        profile: "q4",
    },
];

const CHAT_CLASSES: &[&str] = &["nvidia-dedicated", "nvidia-unified", "apple"];

/// Writes and loads the made-up catalog: the vendor, memory architecture and GPU-model classes,
/// one llama.cpp engine for linux/amd64, linux/arm64 and darwin/arm64, the fixture models, and
/// their recommendation lists.
pub(crate) fn catalog() -> Catalog {
    catalog_with_lists(&[
        ("nvidia", NVIDIA_LISTS),
        ("nvidia-dedicated", DEDICATED_LISTS),
        ("nvidia-unified", UNIFIED_LISTS),
        ("apple", APPLE_LISTS),
    ])
}

/// Writes and loads the made-up catalog with `lists`, each a hardware class id and its
/// recommendation file.
fn catalog_with_lists(lists: &[(&str, &str)]) -> Catalog {
    let root = tempfile::tempdir().expect("catalog root");
    let mut files = vec![
        ("hardware-classes/nvidia.yaml", class("nvidia", "")),
        (
            "hardware-classes/nvidia-dedicated.yaml",
            class("nvidia-dedicated", DEDICATED),
        ),
        (
            "hardware-classes/nvidia-unified.yaml",
            class(
                "nvidia-unified",
                "  memoryArchitecture: \"ACCELERATOR_MEMORY_ARCHITECTURE_UNIFIED\"\n",
            ),
        ),
        (
            "hardware-classes/nvidia-x.yaml",
            class(
                "nvidia-x",
                &format!("{DEDICATED}  deviceModels: [\"Fixture GPU X\"]\n"),
            ),
        ),
        (
            "hardware-classes/apple.yaml",
            "hardwareClassId: \"apple\"\ndisplayName: \"apple\"\nselector:\n  accelerators: [\"apple\"]\n"
                .to_owned(),
        ),
        ("engines/llama.yaml", ENGINE.to_owned()),
        (
            "engine-lines/llama.yaml",
            "engineLineId: \"llama\"\ndefault: \"llama\"\n".to_owned(),
        ),
    ];
    let list_files = lists
        .iter()
        .map(|(class, body)| (format!("recommendations/{class}.yaml"), (*body).to_owned()))
        .collect::<Vec<_>>();
    files.extend(
        list_files
            .iter()
            .map(|(path, body)| (path.as_str(), body.clone())),
    );
    let models = MODELS
        .iter()
        .map(|model| (format!("models/{}.yaml", model.id), model_yaml(model)))
        .collect::<Vec<_>>();
    files.extend(
        models
            .iter()
            .map(|(path, body)| (path.as_str(), body.clone())),
    );
    for (path, body) in files {
        let path = root.path().join(path);
        std::fs::create_dir_all(path.parent().expect("directory")).expect("catalog directory");
        std::fs::write(path, body).expect("catalog declaration");
    }
    Catalog::load_with_policy(
        root.path(),
        OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("recommendation catalog")
}

const DEDICATED: &str = "  memoryArchitecture: \"ACCELERATOR_MEMORY_ARCHITECTURE_DEDICATED\"\n";

/// An NVIDIA hardware class with the extra selector lines `conditions`.
fn class(id: &str, conditions: &str) -> String {
    format!(
        "hardwareClassId: \"{id}\"\ndisplayName: \"{id}\"\nselector:\n  accelerators: [\"nvidia\"]\n{conditions}"
    )
}

fn model_yaml(model: &FixtureModel) -> String {
    let FixtureModel {
        id,
        weight_bytes: base,
        intelligence,
        classes,
        profile,
    } = model;
    let support = classes
        .iter()
        .map(|class| {
            format!(
                "      - hardwareClassId: \"{class}\"\n        evidence:\n          level: FITTED\n          engineReleaseId: \"llama\"\n          date: 2026-11-01\n        bindingSizing: [{{ bindingId: \"weights\" }}]\n"
            )
        })
        .collect::<String>();
    format!(
        r#"modelId: "{id}"
displayName: "{id}"
version: "1"
maximumContextTokens: 262144
intelligence: {{ overall: {intelligence} }}
artifacts:
  - artifactId: "weights"
    weightQuantization: "Q4"
    source:
      repository: "dotcore/{id}"
      revision: "0123456789abcdef0123456789abcdef01234567"
      file:
        path: "weights.gguf"
        provenanceDigest: "0000000000000000000000000000000000000000000000000000000000000000"
configurations:
  - configurationId: "llama"
    engineLineId: "llama"
    artifactBindings: [{{ bindingId: "weights", modelArtifactId: "weights" }}]
    sizing:
      parameters: {{ baseBytes: {base}, bytesPerContextToken: {BYTES_PER_CONTEXT_TOKEN} }}
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${{baseBytes}} + ${{bytesPerContextToken}} * ${{total-context}}"
    hardwareSupport:
{support}    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp: {{ fixedSettings: {{ gpuLayers: 0 }} }}
    executionCapabilities: {{ supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }}
    requestKinds: ["INFERENCE_REQUEST_KIND_CHAT"]
    inputCapabilities: {{ supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"] }}
profiles:
  - profileId: "{profile}"
    displayName: "{profile}"
    configurationIds: ["llama"]
    defaultModelArtifactBindingId: "weights"
    engineParameterDefaults:
      values: [{{ parameterId: "prompt-cache-memory-mib", unsignedInteger: "0" }}]
"#
    )
}

const ENGINE: &str = r#"
engineReleaseId: "llama"
engineKind: "ENGINE_KIND_LLAMA_CPP"
version: "1"
releasedOn: "2026-11-01"
parameterSchema:
  contextBehavior:
    shared:
      aboveDerivedTotal: "CONTEXT_ABOVE_DERIVED_TOTAL_UNUSED"
      whenFull: "CONTEXT_POOL_FULL_ACTIVE_REQUESTS_FAIL"
  parameters:
    - { parameterId: "total-context", displayName: "Total context", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "512", maximum: "16777216", unit: "tokens" } }
    - { parameterId: "context-per-request", displayName: "Context per request", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "512", maximum: "16777216", unit: "tokens", defaultValue: "32768" } }
    - { parameterId: "parallel-requests", displayName: "Parallel requests", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "1", maximum: "64", unit: "requests", defaultValue: "4" } }
    - { parameterId: "prompt-cache-memory-mib", displayName: "Prompt cache memory", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "0", maximum: "65536", unit: "MiB" } }
artifacts:
  - artifactId: "linux-amd64"
    oci:
      repository: { registry: { host: "registry.dotcore.test" }, name: "llama" }
      digest: { algorithm: "sha256", encoded: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }
    selectors:
      - platform: { operatingSystem: "linux", architecture: "amd64" }
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
  - artifactId: "linux-arm64"
    oci:
      repository: { registry: { host: "registry.dotcore.test" }, name: "llama" }
      digest: { algorithm: "sha256", encoded: "1123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }
    selectors:
      - platform: { operatingSystem: "linux", architecture: "arm64" }
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
  - artifactId: "darwin-arm64"
    nix: { flake: "self", package: "engines.llama-cpp.native", executable: "llama-server" }
    selectors:
      - platform: { operatingSystem: "darwin", architecture: "arm64" }
        accelerators: ["apple"]
"#;

/// Lists every NVIDIA target falls back to.
const NVIDIA_LISTS: &str = r#"
hardwareClassId: "nvidia"
useCases:
  - useCase: "USE_CASE_CHAT_ASSISTANT"
    entries:
      - { modelId: "mid", profileId: "q4" }
      - { modelId: "small", profileId: "q4" }
"#;

/// Dedicated GPUs' coding list: the GPU-model entry first, then minimums on the GPU's memory.
const DEDICATED_LISTS: &str = r#"
hardwareClassId: "nvidia-dedicated"
useCases:
  - useCase: "USE_CASE_CODING"
    entries:
      - { modelId: "x-only", profileId: "x" }
      - { modelId: "big", profileId: "q4", hardwareRequirements: { minimumMemoryBytesPerDevice: "24000000000" } }
      - { modelId: "mid", profileId: "q4", hardwareRequirements: { minimumMemoryBytesPerDevice: "12000000000" } }
      - { modelId: "small", profileId: "q4" }
"#;

const UNIFIED_LISTS: &str = r#"
hardwareClassId: "nvidia-unified"
useCases:
  - useCase: "USE_CASE_CODING"
    entries:
      - { modelId: "big", profileId: "q4" }
      - { modelId: "mid", profileId: "q4" }
"#;

/// Macs' lists, with minimums on system memory.
const APPLE_LISTS: &str = r#"
hardwareClassId: "apple"
useCases:
  - useCase: "USE_CASE_CODING"
    entries:
      - { modelId: "big", profileId: "q4", hardwareRequirements: { minimumSystemMemoryBytes: "48000000000" } }
      - { modelId: "mid", profileId: "q4", hardwareRequirements: { minimumSystemMemoryBytes: "24000000000" } }
      - { modelId: "small", profileId: "q4" }
  - useCase: "USE_CASE_CHAT_ASSISTANT"
    entries:
      - { modelId: "mid", profileId: "q4", hardwareRequirements: { minimumSystemMemoryBytes: "24000000000" } }
      - { modelId: "small", profileId: "q4" }
"#;
