use std::time::{Duration, SystemTime};

use dotcore_catalog::{Catalog, CatalogLocalModelDeclarations, CatalogModelId, OciArtifactPolicy};
use dotcore_domain::{ExecutionPlatform, MemoryArchitecture, timing::Timing};
use dotcore_proto::dotcore::{
    catalog::v1::{
        Model, ParameterValue, ParameterValues, parameter_value::Value as EngineParameterValueKind,
    },
    deployment::v1::{ExactPlacement, MemoryFit},
    model::v1::{
        ContextBound, ContextBoundReason, HardwareClassResourceEstimate,
        ListModelProfileCompatibilityResponse, LocalModelDeploymentAdvisory,
        LocalModelDeploymentConfiguration, ModelCompatibilityReason, ModelCompatibilityReasonCode,
        ModelCompatibilityStatus, ModelProfileCompatibility, ModelProfileSizing,
        ScalarResourceEstimate, SizingScenarioUnsupportedReason, StartingTotalContextSource,
    },
    site::v1::ExecutionTarget,
};
use dotcore_site::node::target_inventory::{
    NodeAcceleratorFacts, NodeAcceleratorObservation, RuntimePlatformObservation,
    TargetCapabilityInventory, TargetCapabilityReconciler,
};

use super::{InvalidSizingScenario, SizingDeclarations, SizingScenario, with_scenario_values};
use crate::model::{
    compatibility::evaluate_profile_compatibility,
    engine::test_support::{basalt::mistral5_catalog, unsigned_parameter_values},
};

const MIB: u64 = 1024 * 1024;

#[test]
fn scenarios_need_a_context_per_request_within_the_total() {
    let capped = SizingScenario::new(Some(1), Some(1), None).expect("smallest scenario");
    assert_eq!(
        (
            capped.total_context_tokens(),
            capped.context_tokens_per_request()
        ),
        (Some(1), Some(1))
    );
    assert_eq!(
        SizingScenario::new(Some(u64::MAX), None, None)
            .map(|scenario| scenario.context_tokens_per_request()),
        Ok(None)
    );
    assert_eq!(
        SizingScenario::new(Some(4096), Some(4097), None),
        Err(InvalidSizingScenario::ContextPerRequestAboveTotal {
            total_context_tokens: 4096,
            context_tokens_per_request: 4097
        })
    );
}

#[test]
fn mistral5_profile_does_not_infer_a_pool_total_from_request_limits() {
    let catalog = mistral5_catalog("basalt-0-12-0").expect("Mistral 5 catalog");
    let declared = &catalog.list_model_releases()[0];
    let profile = super::size_profile(&catalog, declared, &declared.profiles[0], None).sizing;

    assert_eq!(profile.derived_total_context_tokens, None);
    let values = profile.engine_parameter_values.expect("profile parameters");
    assert_eq!(
        values
            .values
            .iter()
            .find(|p| p.parameter_id == "context-per-request")
            .and_then(|p| p.value.as_ref()),
        Some(&EngineParameterValueKind::UnsignedInteger(262_144))
    );
    assert!(
        values
            .values
            .iter()
            .all(|p| p.parameter_id != super::TOTAL_CONTEXT_PARAMETER_ID)
    );
}

#[test]
fn each_engine_sets_the_scenario_on_its_profile_values() {
    let catalog = scenario_catalog();

    // llama.cpp: the scenario sets the total context over the engine's default 4 parallel
    // requests; the omitted context per request fills to the total context.
    let llama_estimates = |derived: &[(&str, u64)]| {
        ["dedicated", "unified"]
            .map(|class| {
                class_estimate(
                    class,
                    1_265_536_000,
                    Some(1024 * MIB),
                    derived.iter().copied(),
                )
            })
            .to_vec()
    };
    assert_eq!(
        profiles(&catalog, LLAMA_MODEL, Some(scenario(65_536, Some(16_384)))),
        [supported(
            LLAMA_MODEL,
            "chat",
            [
                ("prompt-cache-memory-mib", 1024),
                ("parallel-requests", 4),
                ("total-context", 65_536),
                ("context-per-request", 16_384),
            ],
            bounded_total(65_536),
            llama_estimates(&[]),
        )]
    );
    assert_eq!(
        profiles(&catalog, LLAMA_MODEL, Some(scenario(65_536, None))),
        [supported(
            LLAMA_MODEL,
            "chat",
            [
                ("prompt-cache-memory-mib", 1024),
                ("parallel-requests", 4),
                ("total-context", 65_536),
                ("context-per-request", 65_536),
            ],
            bounded_total(262_144),
            llama_estimates(&[("context-per-request", 65_536)]),
        )]
    );

    // vLLM: the KV cache memory derives per class from the total context; the omitted
    // context per request fills to the total context.
    let vllm_estimates = |filled: Option<u64>| {
        let derived = |kv_bytes| {
            filled
                .map(|value| ("context-per-request", value))
                .into_iter()
                .chain([("kv-cache-memory-bytes", kv_bytes)])
                .collect::<Vec<_>>()
        };
        vec![
            class_estimate("dedicated", 13_089_934_592, None, derived(9_089_934_592)),
            class_estimate("unified", 21_679_869_184, None, derived(17_679_869_184)),
        ]
    };
    let vllm_values = |context_per_request| {
        [
            ("maximum-batched-tokens", 1024),
            ("maximum-cudagraph-capture-size", 16),
            ("kv-offloading-size-gib", 0),
            ("parallel-requests", 4),
            ("total-context", 131_072),
            ("context-per-request", context_per_request),
        ]
    };
    assert_eq!(
        profiles(&catalog, VLLM_MODEL, Some(scenario(131_072, Some(32_768)))),
        [supported(
            VLLM_MODEL,
            "text",
            vllm_values(32_768),
            open_total(131_072),
            vllm_estimates(None)
        )]
    );
    assert_eq!(
        profiles(&catalog, VLLM_MODEL, Some(scenario(131_072, None))),
        [supported(
            VLLM_MODEL,
            "text",
            vllm_values(131_072),
            open_total(524_288),
            vllm_estimates(Some(131_072))
        )]
    );
    // A configuration maximum below the total context bounds the filled value.
    assert_eq!(
        profiles(&catalog, VLLM_CAPPED_MODEL, Some(scenario(131_072, None))),
        [supported(
            VLLM_CAPPED_MODEL,
            "text",
            vllm_values(65_536),
            open_total(262_144),
            vllm_estimates(Some(65_536))
        )]
    );

    // ninfer: host context keeps the profile default, and the profile's 4 parallel requests hold
    // the total context at the context per request. With MTP on, the draft adds its base and
    // per-token terms: 500 + 2 × 131072 bytes.
    for (context_per_request, filled) in [(Some(65_536), None), (None, Some(131_072))] {
        let estimate = |accelerator_memory_bytes| {
            vec![class_estimate(
                "dedicated",
                accelerator_memory_bytes,
                Some(20_480 * MIB),
                filled.map(|value| ("context-per-request", value)),
            )]
        };
        // ninfer keeps prompt prefixes above the derived total, up to its own maximum.
        let total = || TotalContextAnswers {
            derived: 4 * context_per_request.or(filled).expect("context per request"),
            bound: Some((2_097_152, ContextBoundReason::EngineMaximum)),
        };
        let values = [
            ("parallel-requests", 4),
            ("host-context-mib", 20_480),
            ("total-context", 131_072),
            (
                "context-per-request",
                context_per_request.or(filled).expect("context per request"),
            ),
        ];
        assert_eq!(
            profiles(
                &catalog,
                NINFER_MODEL,
                Some(scenario(131_072, context_per_request))
            ),
            [
                supported(NINFER_MODEL, "mtp", values, total(), estimate(1_574_764)),
                supported(NINFER_MODEL, "no-mtp", values, total(), estimate(1_312_120)),
            ],
            "context per request {context_per_request:?}"
        );
    }
}

#[test]
fn unsupported_scenarios_report_the_first_reason_on_profiles_and_running_targets() {
    use SizingScenarioUnsupportedReason::{
        ContextAboveMaximum, DerivedParameterOutOfRange, ParameterOutOfRange,
    };
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    let target = target("dedicated", "node-a");
    let inventory = observed(&target, MemoryArchitecture::Dedicated, Some(1 << 40), now);
    let cases = [
        // Above the 524288-token model maximum, which wins over a total context above the
        // 16777216-token range.
        (LLAMA_MODEL, 16_777_217, Some(524_289), ContextAboveMaximum),
        (LLAMA_MODEL, 16_777_217, None, ParameterOutOfRange),
        // Below the engine's declared minimum: llama.cpp's 512 tokens, ninfer's 1024-token context per
        // request.
        (LLAMA_MODEL, 0, None, ParameterOutOfRange),
        (NINFER_MODEL, 4096, Some(1023), ParameterOutOfRange),
        // Above the configuration's 65536-token maximum, below the model's 262144.
        (
            VLLM_CAPPED_MODEL,
            131_072,
            Some(65_537),
            ContextAboveMaximum,
        ),
        (NINFER_MODEL, 600_000, Some(524_289), ContextAboveMaximum),
        // Within the model maximum, above ninfer's 262144-token context per request range,
        // supplied or filled.
        (NINFER_MODEL, 300_000, Some(300_000), ParameterOutOfRange),
        (NINFER_MODEL, 300_000, None, ParameterOutOfRange),
        // The derived KV cache memory is above its 64 GiB maximum on every class.
        (
            VLLM_MODEL,
            2_097_152,
            Some(262_144),
            DerivedParameterOutOfRange,
        ),
    ];

    for (model_id, total_context, context_per_request, expected) in cases {
        let without_scenario = evaluate(&catalog, model_id, None, &[&target], &inventory);
        let response = evaluate(
            &catalog,
            model_id,
            Some(scenario(total_context, context_per_request)),
            &[&target],
            &inventory,
        );

        let label = format!("{model_id} at {total_context} with {context_per_request:?}");
        let unsupported_classes = if expected == DerivedParameterOutOfRange {
            vec!["dedicated".to_owned(), "unified".to_owned()]
        } else {
            Vec::new()
        };
        assert_eq!(
            response
                .profiles
                .iter()
                .map(|profile| (
                    profile.engine_parameter_values.clone(),
                    profile.hardware_class_estimates.clone(),
                    profile.unsupported_reason(),
                    profile.unsupported_hardware_class_ids.clone(),
                ))
                .collect::<Vec<_>>(),
            response
                .profiles
                .iter()
                .map(|_| (None, Vec::new(), expected, unsupported_classes.clone()))
                .collect::<Vec<_>>(),
            "{label}"
        );
        assert!(!response.profiles.is_empty(), "{label}");
        // Status, reason and advisories stay those of the profile defaults.
        assert_eq!(
            response
                .entries
                .iter()
                .map(|entry| (
                    entry.status(),
                    entry.reason.clone(),
                    entry.advisories.clone(),
                    entry.hardware_class_id.clone(),
                    entry.memory_fit(),
                    entry.unsupported_reason(),
                ))
                .collect::<Vec<_>>(),
            without_scenario
                .entries
                .iter()
                .map(|entry| (
                    ModelCompatibilityStatus::Runs,
                    None,
                    entry.advisories.clone(),
                    "dedicated".to_owned(),
                    MemoryFit::Unspecified,
                    expected,
                ))
                .collect::<Vec<_>>(),
            "{label}"
        );
        assert_eq!(response.targets, without_scenario.targets, "{label}");
    }
}

#[test]
fn a_derived_value_out_of_range_on_one_class_marks_only_that_class() {
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    let dedicated = target("dedicated", "node-a");
    let unified = target("unified", "node-b");
    let mut inventory = observed(
        &dedicated,
        MemoryArchitecture::Dedicated,
        Some(60_000_000_000),
        now,
    );
    inventory.extend(observed(
        &unified,
        MemoryArchitecture::Unified,
        Some(128_000_000_000),
        now,
    ));

    // A total context of 786432 tokens derives 52039607552 bytes of KV cache on the dedicated
    // class and 103579215104 bytes, above the 64 GiB maximum, on the unified one.
    let response = evaluate(
        &catalog,
        VLLM_MODEL,
        Some(scenario(786_432, Some(131_072))),
        &[&dedicated, &unified],
        &inventory,
    );

    assert_eq!(
        response.profiles,
        [ModelProfileSizing {
            unsupported_hardware_class_ids: vec!["unified".to_owned()],
            ..supported(
                VLLM_MODEL,
                "text",
                [
                    ("maximum-batched-tokens", 1024),
                    ("maximum-cudagraph-capture-size", 16),
                    ("kv-offloading-size-gib", 0),
                    ("parallel-requests", 4),
                    ("total-context", 786_432),
                    ("context-per-request", 131_072),
                ],
                // The scenario's total sits above the derived total, kept for prompt prefixes.
                open_total(524_288),
                vec![class_estimate(
                    "dedicated",
                    56_039_607_552,
                    None,
                    [("kv-cache-memory-bytes", 52_039_607_552)]
                )],
            )
        }]
    );
    assert_eq!(
        fits(&response),
        [
            (
                placement(&dedicated),
                "dedicated".to_owned(),
                MemoryFit::Fits,
                SizingScenarioUnsupportedReason::Unspecified
            ),
            (
                placement(&unified),
                "unified".to_owned(),
                MemoryFit::Unspecified,
                SizingScenarioUnsupportedReason::DerivedParameterOutOfRange
            ),
        ]
    );
}

#[test]
fn memory_fit_compares_the_class_estimate_with_the_target_total_memory() {
    use MemoryFit::{Exceeds, Fits, Unknown};
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    // The 16384-token scenario needs 1216384000 accelerator bytes and 1073741824 host bytes,
    // 2290125824 together; the defaults need 1232768000 accelerator bytes, 2306509824 with the
    // host.
    let cases = [
        (
            MemoryArchitecture::Dedicated,
            Some(1_232_768_000),
            Fits,
            Fits,
        ),
        (
            MemoryArchitecture::Dedicated,
            Some(1_216_384_000),
            Fits,
            Exceeds,
        ),
        (
            MemoryArchitecture::Dedicated,
            Some(1_216_383_999),
            Exceeds,
            Exceeds,
        ),
        // Unified memory counts the host estimate too.
        (
            MemoryArchitecture::Unified,
            Some(2_290_125_824),
            Fits,
            Exceeds,
        ),
        (
            MemoryArchitecture::Unified,
            Some(2_290_125_823),
            Exceeds,
            Exceeds,
        ),
        // A target that can't determine its memory total has no fit.
        (MemoryArchitecture::Dedicated, None, Unknown, Unknown),
    ];

    for (memory_architecture, pool_total, scenario_fit, defaults_fit) in cases {
        let class = match memory_architecture {
            MemoryArchitecture::Dedicated => "dedicated",
            MemoryArchitecture::Unified => "unified",
        };
        let target = target(class, "node-a");
        let inventory = observed(&target, memory_architecture, pool_total, now);
        let read = |scenario| {
            fits(&evaluate(
                &catalog,
                LLAMA_MODEL,
                scenario,
                &[&target],
                &inventory,
            ))
        };

        let fit = |fit| {
            vec![(
                placement(&target),
                class.to_owned(),
                fit,
                SizingScenarioUnsupportedReason::Unspecified,
            )]
        };
        assert_eq!(
            read(Some(scenario(16_384, None))),
            fit(scenario_fit),
            "{memory_architecture:?} pool {pool_total:?} with the scenario"
        );
        assert_eq!(
            read(None),
            fit(defaults_fit),
            "{memory_architecture:?} pool {pool_total:?} with the defaults"
        );
    }
}

#[test]
fn a_largest_fit_below_ninfer_s_default_chunk_rounds_down_to_a_total_it_accepts() {
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    let target = target("dedicated", "node-a");
    // 40404 bytes leave 40000 usable after the 1% headroom: room for 3175 tokens with MTP
    // (1900 + 12 × T) and 3860 without (1400 + 10 × T). Below its default chunk ninfer takes only
    // multiples of 128 as the context per request, which floats with the total here; both fits
    // round down to whole 1024-token steps, which that alignment divides.
    let inventory = observed(&target, MemoryArchitecture::Dedicated, Some(40_404), now);

    for scenario in [None, Some(scenario(16_384, None))] {
        let response = evaluate(&catalog, NINFER_MODEL, scenario, &[&target], &inventory);

        assert_eq!(largest(&response), [Some(3072), Some(3072)]);
        assert_eq!(
            response
                .entries
                .iter()
                .map(|entry| entry.starting_total_context_tokens)
                .collect::<Vec<_>>(),
            [Some(3072), Some(3072)]
        );
    }
    // A scenario at either starting value is one the engine accepts, one token more is not.
    for (total_context, expected) in [
        (3072, SizingScenarioUnsupportedReason::Unspecified),
        (3840, SizingScenarioUnsupportedReason::Unspecified),
        (3073, SizingScenarioUnsupportedReason::ParameterOutOfRange),
    ] {
        let response = evaluate(
            &catalog,
            NINFER_MODEL,
            Some(scenario(total_context, None)),
            &[&target],
            &inventory,
        );
        assert_eq!(
            response
                .profiles
                .iter()
                .map(|profile| profile.unsupported_reason())
                .collect::<Vec<_>>(),
            [expected, expected],
            "{total_context}"
        );
    }
}

#[test]
fn the_largest_fitting_total_context_matches_the_largest_total_whose_read_fits() {
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    use MemoryArchitecture::{Dedicated, Unified};
    // Each pool lands the solution inside every engine bound, with a host estimate counting
    // on unified memory only. llama.cpp: 1200000000 + 1000 × T accelerator bytes and 1 GiB of
    // host prompt cache; vLLM: 4500000000 + 65536 or 131072 × T bytes; ninfer: 1900 + 12 × T
    // bytes with MTP, 1400 + 10 × T without, and 20 GiB of host context. Each idle pool is the
    // smallest whose free memory less its headroom is a round 2000000000, 3000000000,
    // 20000000000, 40000000000 or 300000 bytes, or 20 GiB + 300000 for ninfer on unified memory.
    // A device pool's headroom is 1% of its total and a unified pool's is an eighth of it, below 64 GiB.
    let cases: [(&str, MemoryArchitecture, u64, &[u64]); 6] = [
        (LLAMA_MODEL, Dedicated, 2_020_202_020, &[799_744]),
        (LLAMA_MODEL, Unified, 3_428_571_428, &[726_016]),
        (VLLM_MODEL, Dedicated, 20_202_020_202, &[235_520]),
        (VLLM_MODEL, Unified, 45_714_285_714, &[270_336]),
        (NINFER_MODEL, Dedicated, 303_030, &[24_576, 29_696]),
        (
            NINFER_UNIFIED_MODEL,
            Unified,
            24_543_013_119,
            &[24_576, 29_696],
        ),
    ];

    for (model_id, memory_architecture, pool, expected) in cases {
        let target = target(class_of(memory_architecture), "node-a");
        let inventory = observed(&target, memory_architecture, Some(pool), now);
        for context_per_request in [Some(8192), None] {
            let label = format!("{model_id} on {pool} bytes with {context_per_request:?}");
            let solved = largest(&evaluate(
                &catalog,
                model_id,
                Some(scenario(16_384, context_per_request)),
                &[&target],
                &inventory,
            ));

            assert_eq!(
                solved,
                brute_force_largest(&catalog, model_id, &target, &inventory, context_per_request),
                "{label}"
            );
            assert_eq!(
                solved,
                expected
                    .iter()
                    .map(|value| Some(*value))
                    .collect::<Vec<_>>(),
                "{label}"
            );
        }
        // Without a scenario, the context per request floats with the total context too.
        assert_eq!(
            largest(&evaluate(&catalog, model_id, None, &[&target], &inventory)),
            expected
                .iter()
                .map(|value| Some(*value))
                .collect::<Vec<_>>(),
            "{model_id} without a scenario"
        );
    }
}

#[test]
fn the_largest_fitting_total_context_is_clamped_to_engine_and_derived_bounds() {
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    let target = target("dedicated", "node-a");
    let unbounded = observed(&target, MemoryArchitecture::Dedicated, Some(1 << 50), now);
    let cases = [
        // The engine's total context maximum.
        (LLAMA_MODEL, &unbounded, None, 16_777_216),
        (LLAMA_MODEL, &unbounded, Some(8192), 16_777_216),
        // vLLM's KV cache memory bound: 500000000 + 65536 × T ≤ 68719476736.
        (VLLM_MODEL, &unbounded, None, 1_040_384),
        // ninfer's 2097152-token total context maximum, which a set context per request no longer
        // caps since ninfer keeps prompt prefixes above it; a floating context per request stays
        // within its 262144-token range.
        (NINFER_MODEL, &unbounded, Some(4096), 2_097_152),
        (NINFER_MODEL, &unbounded, None, 262_144),
    ];
    for (model_id, inventory, context_per_request, expected) in cases {
        let label = format!("{model_id} with {context_per_request:?}");
        let solved = largest(&evaluate(
            &catalog,
            model_id,
            Some(scenario(16_384, context_per_request)),
            &[&target],
            inventory,
        ));

        assert_eq!(
            solved,
            brute_force_largest(&catalog, model_id, &target, inventory, context_per_request),
            "{label}"
        );
        assert!(
            solved.iter().all(|value| *value == Some(expected)),
            "{label}: {solved:?}"
        );
    }

    // An estimate that doesn't grow with the total context fits up to the engine maximum.
    let flat = observed(
        &target,
        MemoryArchitecture::Dedicated,
        Some(2_000_000_000),
        now,
    );
    assert_eq!(
        largest(&evaluate(
            &catalog,
            LLAMA_FLAT_MODEL,
            None,
            &[&target],
            &flat
        )),
        [Some(16_777_216)]
    );
}

#[test]
fn without_an_engine_maximum_a_flat_estimate_has_no_largest_fit_and_starts_from_the_default() {
    let catalog = scenario_catalog();
    let target = target("dedicated", "node-a");
    let inventory = observed(
        &target,
        MemoryArchitecture::Dedicated,
        Some(2_000_000_000),
        SystemTime::now(),
    );
    let response = evaluate(
        &catalog,
        LLAMA_OPEN_FLAT_MODEL,
        None,
        &[&target],
        &inventory,
    );

    assert_eq!(
        response
            .entries
            .iter()
            .map(|entry| (
                entry.free_memory_fit(),
                entry.largest_total_context_tokens,
                entry.starting_total_context_tokens,
                entry.starting_total_context_source(),
            ))
            .collect::<Vec<_>>(),
        [(
            MemoryFit::Fits,
            None,
            Some(32_768),
            StartingTotalContextSource::DerivedTotal
        )]
    );
}

#[test]
fn the_largest_fitting_total_context_is_absent_when_unknown_or_nothing_fits() {
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    let target = target("dedicated", "node-a");
    let read = |pool, scenario| {
        let inventory = observed(&target, MemoryArchitecture::Dedicated, pool, now);
        let response = evaluate(&catalog, LLAMA_MODEL, scenario, &[&target], &inventory);
        (
            fits(&response)
                .into_iter()
                .map(|(_, _, fit, _)| fit)
                .collect::<Vec<_>>(),
            largest(&response),
        )
    };

    // An unknown memory total has no fit.
    assert_eq!(read(None, None), (vec![MemoryFit::Unknown], vec![None]));
    // 1200512000 bytes at the smallest 512-token total are one byte above what the idle
    // 1212638382-byte pool leaves usable after its 1% headroom, and exactly what one more byte
    // leaves; the defaults' larger total context exceeds both.
    assert_eq!(
        read(Some(1_212_638_382), None),
        (vec![MemoryFit::Exceeds], vec![None])
    );
    assert_eq!(
        read(Some(1_212_638_383), None),
        (vec![MemoryFit::Exceeds], vec![Some(512)])
    );
    // 300000 tokens fit with a floating context per request, below a supplied 400000, in the
    // pool leaving 1500000000 usable bytes.
    assert_eq!(
        read(Some(1_515_151_515), Some(scenario(400_000, Some(400_000)))),
        (vec![MemoryFit::Exceeds], vec![None])
    );
    assert_eq!(
        read(Some(1_515_151_515), Some(scenario(400_000, Some(300_000)))),
        (vec![MemoryFit::Exceeds], vec![Some(300_000)])
    );
}

#[test]
fn the_largest_fitting_total_context_uses_free_memory_less_a_headroom() {
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    let target = target("dedicated", "node-a");
    let total = 32_607 * MIB;
    let free = 32_102 * MIB;
    let headroom = total / 100;
    // vLLM: 4500000000 + 65536 × T bytes.
    let exact_fit = |bytes: u64| (bytes - 4_500_000_000) / 65_536;
    // Largest fits round down to whole 1024-token steps.
    let fit_for = |bytes: u64| exact_fit(bytes) / 1024 * 1024;
    let read = |free, scenario| {
        let inventory = observed_with_free(
            &target,
            MemoryArchitecture::Dedicated,
            Some(total),
            free,
            now,
            now,
        );
        let response = evaluate(&catalog, VLLM_MODEL, scenario, &[&target], &inventory);
        (
            fits(&response)
                .into_iter()
                .map(|(_, _, fit, _)| fit)
                .collect::<Vec<_>>(),
            largest(&response),
        )
    };

    let expected = fit_for(free - headroom);
    assert_eq!(read(Some(free), None).1, [Some(expected)]);

    // Unknown free memory has no largest fit, never one from the total.
    assert_eq!(read(None, None).1, [None]);

    // Free memory below the estimate at the smallest total leaves nothing that fits.
    assert_eq!(read(Some(4_500_000_000), None).1, [None]);

    // The memory fit keeps comparing with the total: a scenario above the largest fit still fits.
    let on_total = exact_fit(total);
    assert!(on_total > expected);
    assert_eq!(
        read(Some(free), Some(scenario(on_total, None))).0,
        [MemoryFit::Fits]
    );
    assert_eq!(
        read(Some(free), Some(scenario(on_total + 1, None))).0,
        [MemoryFit::Exceeds]
    );
}

#[test]
fn the_free_memory_fit_judges_the_same_estimate_against_the_largest_fit_line() {
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    let target = target("dedicated", "node-a");
    let total = 32_607 * MIB;
    let free = 32_102 * MIB;
    let read = |free, scenario| {
        let inventory = observed_with_free(
            &target,
            MemoryArchitecture::Dedicated,
            Some(total),
            free,
            now,
            now,
        );
        let response = evaluate(&catalog, VLLM_MODEL, scenario, &[&target], &inventory);
        response
            .entries
            .iter()
            .map(|entry| {
                (
                    entry.memory_fit(),
                    entry.free_memory_fit(),
                    entry.largest_total_context_tokens,
                )
            })
            .collect::<Vec<_>>()
    };
    let largest = read(Some(free), None)[0].2.expect("largest fit");

    // The largest fit is the last whole step that fits free memory; one step more fits only the
    // total.
    assert_eq!(largest % 1024, 0);
    assert_eq!(
        read(Some(free), Some(scenario(largest, None))),
        [(MemoryFit::Fits, MemoryFit::Fits, Some(largest))]
    );
    assert_eq!(
        read(Some(free), Some(scenario(largest + 1024, None))),
        [(MemoryFit::Fits, MemoryFit::Exceeds, Some(largest))]
    );

    // Unknown free memory leaves the total fit standing.
    assert_eq!(
        read(None, Some(scenario(largest, None))),
        [(MemoryFit::Fits, MemoryFit::Unknown, None)]
    );
}

#[test]
fn a_stale_target_is_unknown_with_no_largest_fit() {
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    let target = target("dedicated", "node-a");
    let inventory = observed_with_free(
        &target,
        MemoryArchitecture::Dedicated,
        Some(32_607 * MIB),
        Some(32_102 * MIB),
        now - Duration::from_secs(3600),
        now,
    );

    let response = evaluate(&catalog, LLAMA_MODEL, None, &[&target], &inventory);

    assert_eq!(
        response
            .targets
            .iter()
            .map(|target| target.status())
            .collect::<Vec<_>>(),
        [ModelCompatibilityStatus::Unknown]
    );
    assert_eq!(largest(&response), Vec::<Option<u64>>::new());
}

#[test]
fn a_single_micro_batch_profile_sizes_and_fits_within_its_configuration_maximum() {
    let catalog = scenario_catalog();
    let now = SystemTime::now();

    // The engine caps the total context derived from the default context per request and the 4
    // parallel requests at the 16384-token configuration maximum.
    assert_eq!(
        profiles(&catalog, LLAMA_MICRO_BATCH_MODEL, None),
        [supported(
            LLAMA_MICRO_BATCH_MODEL,
            "chat",
            [
                ("prompt-cache-memory-mib", 1024),
                ("parallel-requests", 4),
                ("context-per-request", 8192),
                ("total-context", 16_384),
            ],
            bounded_total(16_384),
            ["dedicated", "unified"]
                .map(|class| class_estimate(
                    class,
                    1_216_384_000,
                    Some(1024 * MIB),
                    [("context-per-request", 8192), ("total-context", 16_384)]
                ))
                .to_vec(),
        )]
    );
    assert_eq!(
        profiles(
            &catalog,
            LLAMA_MICRO_BATCH_MODEL,
            Some(scenario(16_385, None))
        )
        .iter()
        .map(ModelProfileSizing::unsupported_reason)
        .collect::<Vec<_>>(),
        // Above the maximum the engine can't use more, but the excess only costs memory.
        [SizingScenarioUnsupportedReason::Unspecified]
    );

    // Unbounded memory fits up to the release's maximum, since a total the engine can't use still
    // launches, and 1200000000 + 1000 × T bytes fit 8192 tokens in the idle 1220395959-byte pool,
    // which leaves 1208192000 bytes after its 1% headroom.
    let target = target("dedicated", "node-a");
    for (pool, expected) in [(1 << 50, 16_777_216), (1_220_395_959, 8192)] {
        let inventory = observed(&target, MemoryArchitecture::Dedicated, Some(pool), now);
        for scenario in [None, Some(scenario(4096, None))] {
            assert_eq!(
                largest(&evaluate(
                    &catalog,
                    LLAMA_MICRO_BATCH_MODEL,
                    scenario,
                    &[&target],
                    &inventory
                )),
                [Some(expected)],
                "{pool} bytes with {scenario:?}"
            );
        }
        assert_eq!(
            brute_force_largest(&catalog, LLAMA_MICRO_BATCH_MODEL, &target, &inventory, None),
            [Some(expected)],
            "{pool} bytes"
        );
    }
}

#[test]
fn not_sized_profiles_fit_by_their_device_minimum_and_profiles_that_cant_run_have_no_fit() {
    const GIB: u64 = 1 << 30;
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    let target = target("dedicated", "node-a");
    let busy = self::target("busy", "node-c");
    let small_unified = self::target("small-unified", "node-d");
    let large_unified = self::target("large-unified", "node-e");
    let two_devices = ExecutionTarget {
        accelerator_device_ids: vec!["0".to_owned(), "1".to_owned()],
        ..self::target("two-devices", "node-b")
    };
    let mut inventory = observed(&target, MemoryArchitecture::Dedicated, Some(1 << 40), now);
    for (other, memory_architecture, total, free) in [
        (
            &two_devices,
            MemoryArchitecture::Dedicated,
            1 << 40,
            1 << 40,
        ),
        (&busy, MemoryArchitecture::Dedicated, 1 << 40, 32 * GIB),
        (
            &small_unified,
            MemoryArchitecture::Unified,
            32 * GIB,
            32 * GIB,
        ),
        (
            &large_unified,
            MemoryArchitecture::Unified,
            128 * GIB,
            128 * GIB,
        ),
    ] {
        inventory.extend(observed_with_free(
            other,
            memory_architecture,
            Some(total),
            Some(free),
            now,
            now,
        ));
    }
    let runs = |model_id: &str, target: &ExecutionTarget, hardware_class_id: &str, fits| {
        let (memory_fit, free_memory_fit): (MemoryFit, MemoryFit) = fits;
        ModelProfileCompatibility {
            model_id: model_id.to_owned(),
            profile_id: "chat".to_owned(),
            target: Some(placement(target)),
            status: ModelCompatibilityStatus::Runs as i32,
            reason: None,
            advisories: Vec::new(),
            configuration_id: "llama".to_owned(),
            hardware_class_id: hardware_class_id.to_owned(),
            memory_fit: memory_fit as i32,
            free_memory_fit: free_memory_fit as i32,
            unsupported_reason: SizingScenarioUnsupportedReason::Unspecified as i32,
            // Without sizing, nothing derives a context from memory: the engine decides.
            all_at_once_context_tokens_per_request: None,
            starting_context_tokens_per_request: None,
            largest_total_context_tokens: None,
            starting_total_context_tokens: None,
            starting_total_context_source: StartingTotalContextSource::Unspecified as i32,
            starting_overcommit: None,
        }
    };

    // Without a declared minimum the fits are unknown, with or without a scenario, and a target
    // whose device count the configuration can't run on gets no fit.
    for scenario in [None, Some(scenario(4096, None))] {
        let response = evaluate(
            &catalog,
            UNSIZED_MODEL,
            scenario,
            &[&target, &two_devices],
            &inventory,
        );
        assert_eq!(
            response.entries,
            [
                runs(
                    UNSIZED_MODEL,
                    &target,
                    "dedicated",
                    (MemoryFit::Unknown, MemoryFit::Unknown)
                ),
                ModelProfileCompatibility {
                    model_id: UNSIZED_MODEL.to_owned(),
                    profile_id: "chat".to_owned(),
                    target: Some(placement(&two_devices)),
                    status: ModelCompatibilityStatus::CannotRun as i32,
                    reason: Some(ModelCompatibilityReason {
                        code: ModelCompatibilityReasonCode::AcceleratorDeviceCountMismatch as i32,
                        accelerator_device_count: 2,
                        required_accelerator_device_count: 1,
                        ..Default::default()
                    }),
                    advisories: Vec::new(),
                    // The device count fails the launch after the configuration is picked.
                    configuration_id: "llama".to_owned(),
                    hardware_class_id: String::new(),
                    memory_fit: MemoryFit::Unspecified as i32,
                    free_memory_fit: MemoryFit::Unspecified as i32,
                    unsupported_reason: SizingScenarioUnsupportedReason::Unspecified as i32,
                    all_at_once_context_tokens_per_request: None,
                    starting_context_tokens_per_request: None,
                    largest_total_context_tokens: None,
                    starting_total_context_tokens: None,
                    starting_total_context_source: StartingTotalContextSource::Unspecified as i32,
                    starting_overcommit: None,
                },
            ],
            "{scenario:?}"
        );
    }

    // The 64 GiB device minimum fits a dedicated device's total and free memory, its total only
    // once other use leaves 32 GiB free, and a unified pool by its size.
    let response = evaluate(
        &catalog,
        UNSIZED_MINIMUM_MODEL,
        None,
        &[&target, &busy, &small_unified, &large_unified],
        &inventory,
    );
    assert_eq!(
        response.entries,
        [
            runs(
                UNSIZED_MINIMUM_MODEL,
                &target,
                "dedicated",
                (MemoryFit::Fits, MemoryFit::Fits)
            ),
            runs(
                UNSIZED_MINIMUM_MODEL,
                &busy,
                "dedicated",
                (MemoryFit::Fits, MemoryFit::Exceeds)
            ),
            ModelProfileCompatibility {
                advisories: vec![
                    LocalModelDeploymentAdvisory::UnifiedMemoryPoolBelowDeviceMinimum as i32
                ],
                ..runs(
                    UNSIZED_MINIMUM_MODEL,
                    &small_unified,
                    "unified",
                    (MemoryFit::Exceeds, MemoryFit::Exceeds),
                )
            },
            runs(
                UNSIZED_MINIMUM_MODEL,
                &large_unified,
                "unified",
                (MemoryFit::Fits, MemoryFit::Fits)
            ),
        ]
    );
}

#[test]
fn only_full_gpu_is_offered_where_a_not_sized_engine_sizes_a_parameter_itself() {
    use dotcore_proto::dotcore::model::v1::{
        ByContextMemoryMode, ByContextMemoryModeOffer, DeploymentMemoryMode, FullGpuMemoryMode,
        FullGpuMemoryModeOffer, MemoryModeUnavailableReason, MemoryModes,
        deployment_memory_mode::Mode,
    };

    let catalog = scenario_catalog();
    let now = SystemTime::now();
    // The whole-pool claim is the idle pool less fit's headroom: 1% of the dedicated GPU, and an
    // eighth of the unified pool.
    const GIB: u64 = 1 << 30;
    for (memory_architecture, pool, whole_pool_claim_bytes) in [
        (
            MemoryArchitecture::Dedicated,
            32 * GIB,
            32 * GIB - 32 * GIB / 100,
        ),
        (MemoryArchitecture::Unified, 64 * GIB, 56 * GIB),
    ] {
        let target = target("gpu", "node-a");
        let inventory = observed(&target, memory_architecture, Some(pool), now);
        let response = crate::testing::estimate_on_target(
            &catalog,
            VLLM_UNSIZED_MODEL,
            "text",
            &LocalModelDeploymentConfiguration::default(),
            &target,
            &inventory,
        )
        .expect("estimate on the target");
        // Full GPU leaves the total context and the cache size to the engine.
        assert_eq!(
            response.memory_modes,
            Some(MemoryModes {
                default_mode: Some(DeploymentMemoryMode {
                    mode: Some(Mode::FullGpu(FullGpuMemoryMode {})),
                }),
                by_context: None,
                by_context_unavailable_reason: MemoryModeUnavailableReason::NeedsSizing as i32,
                full_gpu: Some(FullGpuMemoryModeOffer {
                    whole_pool_claim_bytes,
                    engine_decided_parameter_ids: vec![
                        "total-context".to_owned(),
                        "kv-cache-memory-bytes".to_owned(),
                    ],
                }),
                full_gpu_unavailable_reason: MemoryModeUnavailableReason::Unspecified as i32,
            }),
            "{memory_architecture:?}"
        );
        // Asked for by name, by context is refused for lacking sizing.
        let refusal = crate::testing::estimate_on_target(
            &catalog,
            VLLM_UNSIZED_MODEL,
            "text",
            &LocalModelDeploymentConfiguration {
                memory_mode: Some(DeploymentMemoryMode {
                    mode: Some(Mode::ByContext(ByContextMemoryMode {})),
                }),
                ..Default::default()
            },
            &target,
            &inventory,
        );
        assert!(
            refusal
                .as_ref()
                .is_err_and(crate::testing::by_context_needs_sizing),
            "{memory_architecture:?}: {:?}",
            refusal.err()
        );
        // A set total asks for by context, so it is refused the same way, not taken to full GPU.
        let with_total = crate::testing::estimate_on_target(
            &catalog,
            VLLM_UNSIZED_MODEL,
            "text",
            &LocalModelDeploymentConfiguration {
                engine_parameter_values: Some(ParameterValues {
                    values: vec![ParameterValue {
                        parameter_id: "total-context".to_owned(),
                        value: Some(EngineParameterValueKind::UnsignedInteger(32_768)),
                    }],
                }),
                ..Default::default()
            },
            &target,
            &inventory,
        );
        assert!(
            with_total
                .as_ref()
                .is_err_and(crate::testing::by_context_needs_sizing),
            "{memory_architecture:?}: {:?}",
            with_total.err()
        );

        // With all its memory in use, the target offers neither mode, so no mode is the default.
        let full = observed_with_free(&target, memory_architecture, Some(pool), Some(0), now, now);
        let response = crate::testing::estimate_on_target(
            &catalog,
            VLLM_UNSIZED_MODEL,
            "text",
            &LocalModelDeploymentConfiguration::default(),
            &target,
            &full,
        )
        .expect("estimate on the full target");
        assert_eq!(
            response.memory_modes,
            Some(MemoryModes {
                by_context_unavailable_reason: MemoryModeUnavailableReason::NeedsSizing as i32,
                full_gpu_unavailable_reason: MemoryModeUnavailableReason::NoFreeMemory as i32,
                ..MemoryModes::default()
            }),
            "{memory_architecture:?}, full"
        );
    }

    // Sized, vLLM gets its cache size from sizing, and llama.cpp sizes nothing itself, so both
    // offer by context; only the sized one picks it.
    let target = target("dedicated", "node-a");
    let inventory = observed(&target, MemoryArchitecture::Dedicated, Some(32 * GIB), now);
    let full_gpu = |engine_decided_parameter_ids: &[&str]| {
        Some(FullGpuMemoryModeOffer {
            whole_pool_claim_bytes: 32 * GIB - 32 * GIB / 100,
            engine_decided_parameter_ids: engine_decided_parameter_ids
                .iter()
                .map(|id| (*id).to_owned())
                .collect(),
        })
    };
    let modes = |model_id: &str, profile_id: &str| {
        crate::testing::estimate_on_target(
            &catalog,
            model_id,
            profile_id,
            &LocalModelDeploymentConfiguration::default(),
            &target,
            &inventory,
        )
        .expect("estimate on the target")
        .memory_modes
    };
    assert_eq!(
        modes(VLLM_MODEL, "text"),
        Some(MemoryModes {
            default_mode: Some(DeploymentMemoryMode {
                mode: Some(Mode::ByContext(ByContextMemoryMode {})),
            }),
            by_context: Some(ByContextMemoryModeOffer {}),
            full_gpu: full_gpu(&["total-context", "kv-cache-memory-bytes"]),
            ..MemoryModes::default()
        })
    );
    assert_eq!(
        modes(UNSIZED_MODEL, "chat"),
        Some(MemoryModes {
            default_mode: Some(DeploymentMemoryMode {
                mode: Some(Mode::FullGpu(FullGpuMemoryMode {})),
            }),
            by_context: Some(ByContextMemoryModeOffer {}),
            full_gpu: full_gpu(&["total-context"]),
            ..MemoryModes::default()
        })
    );

    // A scenario sizes by context, which the engine can't do without sizing, so each class is
    // listed with its status only.
    let sizing = profiles(
        &catalog,
        VLLM_UNSIZED_MODEL,
        Some(scenario(32_768, Some(8192))),
    );
    assert_eq!(
        sizing
            .iter()
            .map(|profile| profile.hardware_class_estimates.clone())
            .collect::<Vec<_>>(),
        [
            ["dedicated", "unified"].map(|hardware_class_id| HardwareClassResourceEstimate {
                hardware_class_id: hardware_class_id.to_owned(),
                sizing_status: crate::model::engine::test_support::not_sized(),
                ..Default::default()
            })
        ]
    );
}

#[test]
fn profiles_keep_their_class_estimates_when_no_target_reports() {
    let catalog = scenario_catalog();
    let observed_at = SystemTime::now();
    let target = target("dedicated", "node-a");
    // Observations expire after 60 seconds.
    let inventory = observed_with_free(
        &target,
        MemoryArchitecture::Dedicated,
        Some(1 << 40),
        Some(1 << 40),
        observed_at,
        observed_at + Duration::from_secs(61),
    );

    let response = evaluate(
        &catalog,
        LLAMA_MODEL,
        Some(scenario(16_384, None)),
        &[&target],
        &inventory,
    );

    assert_eq!(
        response
            .targets
            .iter()
            .map(|target| (target.target.clone(), target.status()))
            .collect::<Vec<_>>(),
        [(Some(placement(&target)), ModelCompatibilityStatus::Unknown)]
    );
    assert_eq!(response.entries, []);
    assert_eq!(
        response
            .profiles
            .iter()
            .map(|profile| profile.hardware_class_estimates.clone())
            .collect::<Vec<_>>(),
        [["dedicated", "unified"]
            .map(|class| class_estimate(
                class,
                1_216_384_000,
                Some(1024 * MIB),
                [("context-per-request", 16_384)]
            ))
            .to_vec()]
    );
}

#[test]
fn without_a_scenario_out_of_range_classes_are_left_out_without_a_reason() {
    let catalog = scenario_catalog();

    // The 32768-token total context derived from the default 8192-token context per request and
    // the 4 parallel requests derives 2647483648 bytes of KV cache on the dedicated class and 137938953472 bytes, above the 64 GiB maximum, on the unified one.
    assert_eq!(
        profiles(&catalog, VLLM_LONG_MODEL, None),
        [supported(
            VLLM_LONG_MODEL,
            "text",
            [
                ("maximum-batched-tokens", 1024),
                ("maximum-cudagraph-capture-size", 16),
                ("kv-offloading-size-gib", 0),
                ("parallel-requests", 4),
                ("context-per-request", 8192),
                ("total-context", 32_768),
            ],
            open_total(32_768),
            vec![class_estimate(
                "dedicated",
                6_647_483_648,
                None,
                [
                    ("context-per-request", 8192),
                    ("kv-cache-memory-bytes", 2_647_483_648),
                    ("total-context", 32_768),
                ]
            )],
        )]
    );
}

#[test]
fn classes_whose_sizing_fails_dont_keep_a_scenario_supported() {
    let catalog = scenario_catalog();

    // A total context of 2097152 tokens derives a KV cache above 64 GiB on the dedicated
    // class, and the unified class's sizing overflows, so no class can serve the scenario.
    assert_eq!(
        profiles(
            &catalog,
            VLLM_OVERFLOW_MODEL,
            Some(scenario(2_097_152, Some(262_144)))
        ),
        [ModelProfileSizing {
            model_id: VLLM_OVERFLOW_MODEL.to_owned(),
            profile_id: "text".to_owned(),
            engine_parameter_values: None,
            derived_total_context_tokens: None,
            total_context_bound: None,
            hardware_class_estimates: Vec::new(),
            unsupported_reason: SizingScenarioUnsupportedReason::DerivedParameterOutOfRange as i32,
            unsupported_hardware_class_ids: vec!["dedicated".to_owned()],
            engine_release_id: "vllm".to_owned(),
        }]
    );
}

#[test]
fn memory_fit_judges_target_freshness_at_the_evaluation_time() {
    let catalog = scenario_catalog();
    // Stale by the wall clock but fresh at the evaluation time.
    let observed_at = SystemTime::now() - Duration::from_secs(300);
    let target = target("dedicated", "node-a");
    let inventory = observed_with_free(
        &target,
        MemoryArchitecture::Dedicated,
        Some(1_300_000_000),
        Some(1_300_000_000),
        observed_at,
        observed_at + Duration::from_secs(1),
    );

    let response = evaluate(
        &catalog,
        LLAMA_MODEL,
        Some(scenario(16_384, None)),
        &[&target],
        &inventory,
    );

    assert_eq!(
        response
            .entries
            .iter()
            .map(|entry| (entry.status(), entry.reason.clone()))
            .collect::<Vec<_>>(),
        [(ModelCompatibilityStatus::Runs, None)]
    );
    assert_eq!(
        fits(&response),
        [(
            placement(&target),
            "dedicated".to_owned(),
            MemoryFit::Fits,
            SizingScenarioUnsupportedReason::Unspecified
        )]
    );
}

#[test]
fn starting_values_follow_the_context_per_request_and_parallel_requests_capped_by_the_largest_fit()
{
    use MemoryArchitecture::Dedicated;
    use StartingTotalContextSource::{DerivedTotal, LargestFit};
    let catalog = scenario_catalog();
    let now = SystemTime::now();
    let target = target("dedicated", "node-a");
    // Pools whose free memory less the 1% headroom holds a known largest total context at 4
    // parallel requests: 800000 tokens for llama.cpp (1200000000 + 1000 × T bytes), 300000 on the
    // smaller pool, 236511 for vLLM, and 24841 or 29860 for the two ninfer profiles; ninfer holds a
    // little less memory per request at one parallel request. Each largest fit rounds down to
    // whole 1024-token steps, and so does the context per request every request reaches at once.
    let cases: [(&str, u64, u64, &[StartingCase]); 6] = [
        (
            LLAMA_MODEL,
            2_020_202_020,
            4,
            &[
                // The product fits; the largest context per request is the largest total over 4.
                (
                    Some(8192),
                    (Some(799_744), 199_680, None, 32_768, DerivedTotal),
                ),
                (
                    Some(262_144),
                    (Some(799_744), 199_680, None, 799_744, LargestFit),
                ),
            ],
        ),
        (
            LLAMA_MODEL,
            1_414_141_415,
            2,
            &[
                // Two requests at the default fit; one request of 400000 tokens doesn't, so it
                // starts at the largest total.
                (None, (Some(299_008), 149_504, None, 16_384, DerivedTotal)),
                (
                    Some(400_000),
                    (None, 149_504, Some(299_008), 299_008, LargestFit),
                ),
            ],
        ),
        (
            VLLM_MODEL,
            20_202_020_202,
            4,
            &[
                (None, (Some(235_520), 58_368, None, 32_768, DerivedTotal)),
                (
                    Some(131_072),
                    (Some(235_520), 58_368, None, 235_520, LargestFit),
                ),
            ],
        ),
        (
            NINFER_MODEL,
            303_030,
            4,
            &[(None, (Some(24_576), 6144, None, 24_576, LargestFit))],
        ),
        // One request of the asked context per request doesn't fit either: it starts lower.
        (
            VLLM_MODEL,
            20_202_020_202,
            1,
            &[(
                Some(262_144),
                (None, 235_520, Some(235_520), 235_520, DerivedTotal),
            )],
        ),
        (
            NINFER_MODEL,
            303_030,
            1,
            &[(
                Some(65_536),
                (None, 24_576, Some(24_576), 24_576, DerivedTotal),
            )],
        ),
    ];

    for (model_id, pool, parallel_requests, starts) in cases {
        let inventory = observed(&target, Dedicated, Some(pool), now);
        for (context_per_request, expected) in starts {
            let response = evaluate(
                &catalog,
                model_id,
                Some(
                    SizingScenario::new(None, *context_per_request, Some(parallel_requests))
                        .expect("scenario"),
                ),
                &[&target],
                &inventory,
            );
            assert_eq!(
                starting(&response)[0],
                *expected,
                "{model_id} on {pool} bytes at {parallel_requests} × {context_per_request:?}"
            );
        }
    }
}

#[test]
fn strata_starts_with_exactly_the_context_per_request_for_each_parallel_request() {
    use crate::model::engine::test_support::strata::{CATALOG_ENGINE, CATALOG_MODEL, load_catalog};
    use StartingTotalContextSource::DerivedTotal;

    let catalog = load_catalog(CATALOG_ENGINE, CATALOG_MODEL).expect("Strata catalog");
    let now = SystemTime::now();
    let target = target("dedicated", "node-a");
    // 1000 + 10 × T bytes beside 8192 MiB of experts fill the 40000000000-byte GPU's free memory
    // less its 1% headroom at a total context of exactly 1000000 tokens.
    let inventory = observed_with_free(
        &target,
        MemoryArchitecture::Dedicated,
        Some(40_000_000_000),
        Some(8_999_935_592),
        now,
        now,
    );
    let read = |context_per_request| {
        starting(&evaluate(
            &catalog,
            "fixture-strata-model",
            Some(SizingScenario::new(None, context_per_request, Some(4)).expect("scenario")),
            &[&target],
            &inventory,
        ))
    };

    // Four requests at the engine default fit, and the total is exactly their product.
    assert_eq!(
        read(None),
        [(Some(999_424), 249_856, None, 131_072, DerivedTotal)]
    );
    // Four of the model's maximum don't: Strata lowers the context per request to the largest
    // total split among them instead of capping the total.
    assert_eq!(
        read(Some(262_144)),
        [(None, 249_856, Some(249_856), 999_424, DerivedTotal)]
    );
}

#[test]
fn a_total_context_the_scenario_sets_stays_put_within_the_largest_fit() {
    use StartingTotalContextSource::{LargestFit, ScenarioTotal};
    let catalog = scenario_catalog();
    let target = target("dedicated", "node-a");
    // This pool fits 800000 tokens of total context at the profile's 4 parallel requests, and
    // 900000 at 2.
    let inventory = observed(
        &target,
        MemoryArchitecture::Dedicated,
        Some(2_020_202_020),
        SystemTime::now(),
    );
    let read = |total_context, context_per_request, parallel_requests| {
        starting(&evaluate(
            &catalog,
            LLAMA_MODEL,
            Some(
                SizingScenario::new(Some(total_context), context_per_request, parallel_requests)
                    .expect("scenario"),
            ),
            &[&target],
            &inventory,
        ))
    };

    // Only a total: the context per request fills from it, and the total stands.
    assert_eq!(
        read(100_000, None, None),
        [(Some(799_744), 199_680, None, 100_000, ScenarioTotal)]
    );
    // A total beside a context per request and parallel requests stands too, below their product.
    assert_eq!(
        read(20_000, Some(16_384), Some(2)),
        [(Some(899_072), 449_536, None, 20_000, ScenarioTotal)]
    );
    // A total that doesn't fit starts at the largest fit.
    assert_eq!(
        read(1_000_000, Some(16_384), Some(2)),
        [(Some(899_072), 449_536, None, 899_072, LargestFit)]
    );
}

#[test]
fn a_scenario_fits_where_a_deployment_would_start_at_its_context_per_request() {
    use crate::model::engine::test_support::strata::{CATALOG_ENGINE, CATALOG_MODEL, load_catalog};
    use MemoryFit::{Exceeds, Fits};

    let now = SystemTime::now();
    let target = target("dedicated", "node-a");
    let verdicts =
        |catalog: &Catalog, model_id, inventory: &TargetCapabilityInventory, scenario| {
            evaluate(catalog, model_id, Some(scenario), &[&target], inventory)
                .entries
                .iter()
                .map(|entry| {
                    (
                        entry.memory_fit(),
                        entry.free_memory_fit(),
                        entry.starting_total_context_tokens,
                    )
                })
                .collect::<Vec<_>>()
        };
    let scenario = |total, per_request, parallel| {
        SizingScenario::new(total, per_request, parallel).expect("scenario")
    };

    // llama.cpp fits 800000 tokens of total context at 4 parallel requests: 4 requests of 262144
    // tokens don't, but one does, so the scenario fits and starts capped at the largest fit.
    let catalog = scenario_catalog();
    let llama = observed(
        &target,
        MemoryArchitecture::Dedicated,
        Some(2_020_202_020),
        now,
    );
    assert_eq!(
        verdicts(
            &catalog,
            LLAMA_MODEL,
            &llama,
            scenario(None, Some(262_144), Some(4))
        ),
        [(Fits, Fits, Some(799_744))]
    );
    // A total the scenario sets is judged as set, beyond free memory and the total too.
    assert_eq!(
        verdicts(
            &catalog,
            LLAMA_MODEL,
            &llama,
            scenario(Some(1_000_000), Some(16_384), Some(4))
        ),
        [(Exceeds, Exceeds, Some(799_744))]
    );

    // Strata fits 1000000 tokens of total context at 4 parallel requests, so 4 requests of 250000
    // tokens fit and 4 of 262144 don't: it needs every request at once.
    let strata = load_catalog(CATALOG_ENGINE, CATALOG_MODEL).expect("Strata catalog");
    let gpu = observed_with_free(
        &target,
        MemoryArchitecture::Dedicated,
        Some(40_000_000_000),
        Some(8_999_935_592),
        now,
        now,
    );
    assert_eq!(
        verdicts(
            &strata,
            "fixture-strata-model",
            &gpu,
            scenario(None, Some(250_000), Some(4))
        ),
        [(Fits, Fits, Some(999_424))]
    );
    assert_eq!(
        verdicts(
            &strata,
            "fixture-strata-model",
            &gpu,
            scenario(None, Some(262_144), Some(4))
        ),
        [(Fits, Exceeds, Some(999_424))]
    );
}

#[test]
fn scenarios_without_a_shared_context_definition_leave_the_profile_unsized() {
    let catalog = scenario_catalog();
    let declarations = |model_id: &str, profile_id: &str, binding_id: &str| {
        catalog
            .local_model_declarations(
                &CatalogModelId(model_id.to_owned()),
                profile_id,
                binding_id,
                &dotcore_catalog::EngineReleasePick::default(),
            )
            .expect("declarations")
            .remove(0)
    };
    let defaults =
        |declarations: &CatalogLocalModelDeclarations| LocalModelDeploymentConfiguration {
            model_artifact_binding_id: declarations.binding.binding_id.clone(),
            engine_parameter_values: declarations.profile.engine_parameter_defaults.clone(),
            ..Default::default()
        };
    let without = |parameter_id: &str| {
        let mut declarations = declarations(LLAMA_MODEL, "chat", "weights");
        declarations
            .engine_release
            .parameter_schema
            .as_mut()
            .expect("schema")
            .parameters
            .retain(|definition| definition.parameter_id != parameter_id);
        declarations
    };

    // A total context or a supplied context per request without a definition can't be
    // checked.
    for (parameter_id, scenario) in [
        ("total-context", scenario(8192, None)),
        ("context-per-request", scenario(8192, Some(4096))),
    ] {
        let declarations = without(parameter_id);
        let configuration = defaults(&declarations);
        let declarations = SizingDeclarations::new(declarations).expect("sizing declarations");
        assert_eq!(
            with_scenario_values(&declarations, configuration, &scenario),
            None,
            "{parameter_id}"
        );
    }

    // The unchanged declarations take it, leaving the context per request for resolution to
    // fill.
    let llama = declarations(LLAMA_MODEL, "chat", "weights");
    let configuration = defaults(&llama);
    let llama = SizingDeclarations::new(llama).expect("sizing declarations");
    assert_eq!(
        with_scenario_values(&llama, configuration, &scenario(8192, None))
            .and_then(Result::ok)
            .and_then(|configuration| configuration.engine_parameter_values),
        Some(unsigned_parameter_values([
            ("prompt-cache-memory-mib", 1024),
            ("total-context", 8192),
        ]))
    );
}

/// One scenario's context per request and the starting answer `starting` reads for it.
type StartingCase = (Option<u64>, StartingAnswer);

/// Largest total context, largest context per request, lowered starting context per request,
/// starting total context and its source of one entry.
type StartingAnswer = (
    Option<u64>,
    u64,
    Option<u64>,
    u64,
    StartingTotalContextSource,
);

/// The starting answer of every entry.
fn starting(response: &ListModelProfileCompatibilityResponse) -> Vec<StartingAnswer> {
    response
        .entries
        .iter()
        .map(|entry| {
            (
                entry.largest_total_context_tokens,
                entry
                    .all_at_once_context_tokens_per_request
                    .expect("a largest context per request"),
                entry.starting_context_tokens_per_request,
                entry
                    .starting_total_context_tokens
                    .expect("a starting total context"),
                entry.starting_total_context_source(),
            )
        })
        .collect()
}

const LLAMA_FLAT_MODEL: &str = "llama-flat-model";
const LLAMA_OPEN_FLAT_MODEL: &str = "llama-open-flat-model";
const LLAMA_MODEL: &str = "llama-model";
const LLAMA_MICRO_BATCH_MODEL: &str = "llama-micro-batch-model";
const UNSIZED_MODEL: &str = "unsized-model";
const UNSIZED_MINIMUM_MODEL: &str = "unsized-minimum-model";
const VLLM_CAPPED_MODEL: &str = "vllm-capped-model";
const VLLM_LONG_MODEL: &str = "vllm-long-model";
const VLLM_OVERFLOW_MODEL: &str = "vllm-overflow-model";
const VLLM_UNSIZED_MODEL: &str = "vllm-unsized-model";
const VLLM_MODEL: &str = "vllm-model";
const NINFER_MODEL: &str = "ninfer-model";
const NINFER_UNIFIED_MODEL: &str = "ninfer-unified-model";

fn scenario(total_context_tokens: u64, context_tokens_per_request: Option<u64>) -> SizingScenario {
    SizingScenario::new(Some(total_context_tokens), context_tokens_per_request, None)
        .expect("scenario")
}

/// Profile sizings of one model of `catalog` without any target.
fn profiles(
    catalog: &Catalog,
    model_id: &str,
    scenario: Option<SizingScenario>,
) -> Vec<ModelProfileSizing> {
    evaluate(
        catalog,
        model_id,
        scenario,
        &[],
        &TargetCapabilityInventory::empty_now(),
    )
    .profiles
}

/// Evaluates one model of `catalog` on `targets`.
fn evaluate(
    catalog: &Catalog,
    model_id: &str,
    scenario: Option<SizingScenario>,
    targets: &[&ExecutionTarget],
    inventory: &TargetCapabilityInventory,
) -> ListModelProfileCompatibilityResponse {
    let models = catalog
        .list_model_releases()
        .into_iter()
        .filter(|model| model.model_id == model_id)
        .collect::<Vec<Model>>();
    assert_eq!(models.len(), 1, "{model_id}");
    evaluate_profile_compatibility(
        catalog,
        &models,
        &targets
            .iter()
            .map(|target| (*target).clone())
            .collect::<Vec<_>>(),
        scenario.as_ref(),
        Some(inventory),
        &Default::default(),
    )
}

/// Target, hardware class, memory fit and unsupported reason of every entry.
fn fits(
    response: &ListModelProfileCompatibilityResponse,
) -> Vec<(
    ExactPlacement,
    String,
    MemoryFit,
    SizingScenarioUnsupportedReason,
)> {
    response
        .entries
        .iter()
        .map(|entry| {
            (
                entry.target.clone().expect("entry target"),
                entry.hardware_class_id.clone(),
                entry.memory_fit(),
                entry.unsupported_reason(),
            )
        })
        .collect()
}

/// Largest fitting total context of every entry.
fn largest(response: &ListModelProfileCompatibilityResponse) -> Vec<Option<u64>> {
    response
        .entries
        .iter()
        .map(|entry| entry.largest_total_context_tokens)
        .collect()
}

/// Largest total context whose scenario read fits the one target's free memory, the line the
/// largest fit fills, per profile, found by bisecting over reads: the totals that fit form one
/// interval starting at the smallest accepted total.
fn brute_force_largest(
    catalog: &Catalog,
    model_id: &str,
    target: &ExecutionTarget,
    inventory: &TargetCapabilityInventory,
    context_per_request: Option<u64>,
) -> Vec<Option<u64>> {
    let fit_per_profile = |total_context: u64| {
        evaluate(
            catalog,
            model_id,
            Some(scenario(total_context, context_per_request)),
            &[target],
            inventory,
        )
        .entries
        .iter()
        .map(|entry| entry.free_memory_fit() == MemoryFit::Fits)
        .collect::<Vec<_>>()
    };
    // Bisects between totals every fixture engine accepts and none fits.
    let lowest = context_per_request.unwrap_or(1024).max(1024);
    let highest = 16_777_216;
    let profiles = fit_per_profile(lowest).len();
    (0..profiles)
        .map(|profile| {
            let fits = |total_context| fit_per_profile(total_context)[profile];
            if !fits(lowest) {
                return None;
            }
            if fits(highest) {
                return Some(highest);
            }
            let (mut fitting, mut exceeding) = (lowest, highest);
            while exceeding - fitting > 1 {
                let middle = fitting + (exceeding - fitting) / 2;
                if fits(middle) {
                    fitting = middle;
                } else {
                    exceeding = middle;
                }
            }
            // Largest fits round down to whole 1024-token steps.
            Some((fitting - fitting % 1024).max(lowest))
        })
        .collect()
}

fn class_of(memory_architecture: MemoryArchitecture) -> &'static str {
    match memory_architecture {
        MemoryArchitecture::Dedicated => "dedicated",
        MemoryArchitecture::Unified => "unified",
    }
}

fn supported<const N: usize>(
    model_id: &str,
    profile_id: &str,
    values: [(&str, u64); N],
    total: TotalContextAnswers,
    hardware_class_estimates: Vec<HardwareClassResourceEstimate>,
) -> ModelProfileSizing {
    ModelProfileSizing {
        model_id: model_id.to_owned(),
        profile_id: profile_id.to_owned(),
        engine_parameter_values: Some(unsigned_parameter_values(values)),
        derived_total_context_tokens: Some(total.derived),
        total_context_bound: total.bound.map(|(tokens, reason)| {
            let mut bound = ContextBound {
                tokens,
                ..Default::default()
            };
            bound.set_reason(reason);
            bound
        }),
        hardware_class_estimates,
        unsupported_reason: SizingScenarioUnsupportedReason::Unspecified as i32,
        unsupported_hardware_class_ids: Vec::new(),
        engine_release_id: fixture_engine_release(model_id).to_owned(),
    }
}

/// The engine release a fixture model's profiles resolve to: the only release of its line.
fn fixture_engine_release(model_id: &str) -> &'static str {
    if model_id == LLAMA_OPEN_FLAT_MODEL {
        "llama-open"
    } else if model_id.starts_with("vllm") {
        "vllm"
    } else if model_id.starts_with("ninfer") {
        "ninfer"
    } else {
        "llama"
    }
}

/// A supported profile's derived total context, and the bound of its total context with what sets
/// it.
struct TotalContextAnswers {
    derived: u64,
    bound: Option<(u64, ContextBoundReason)>,
}

/// A derived total context the engine can use no more than.
fn bounded_total(derived: u64) -> TotalContextAnswers {
    TotalContextAnswers {
        derived,
        bound: Some((derived, ContextBoundReason::EngineCannotUseMore)),
    }
}

/// A derived total context with no bound, where the engine keeps a larger total busy with prompt
/// prefixes and declares no maximum.
fn open_total(derived: u64) -> TotalContextAnswers {
    TotalContextAnswers {
        derived,
        bound: None,
    }
}

fn class_estimate<'a>(
    hardware_class_id: &str,
    accelerator_memory_bytes: u64,
    host_memory_bytes: Option<u64>,
    derived: impl IntoIterator<Item = (&'a str, u64)>,
) -> HardwareClassResourceEstimate {
    let estimate = |resource: &str, value| ScalarResourceEstimate {
        resource: resource.to_owned(),
        value,
        unit: "bytes".to_owned(),
    };
    HardwareClassResourceEstimate {
        hardware_class_id: hardware_class_id.to_owned(),
        estimates: [Some(estimate(
            "acceleratorMemory",
            accelerator_memory_bytes,
        ))]
        .into_iter()
        .chain([host_memory_bytes.map(|value| estimate("hostMemory", value))])
        .flatten()
        .collect(),
        derived_engine_parameter_values: Some(unsigned_parameter_values(derived)),
        launch_rejection: None,
        sizing_status: crate::model::engine::test_support::fitted(),
        engine_release_choices: Vec::new(),
        resolved_engine_release_id: String::new(),
    }
}

/// Host memory beside a dedicated test device: idle, and larger than any host estimate here.
const IDLE_HOST_BYTES: u64 = 1 << 40;

fn target(target_id: &str, node_id: &str) -> ExecutionTarget {
    ExecutionTarget {
        execution_target_id: target_id.to_owned(),
        display_name: target_id.to_owned(),
        site_node_id: node_id.to_owned(),
        platform: Some(ExecutionPlatform::linux_amd64().to_oci_platform()),
        accelerator_device_ids: vec!["0".to_owned()],
        runtime_binding: Some(crate::model::engine::test_support::docker_model_runtime_binding()),
    }
}

/// Inventory for one linux/amd64 NVIDIA target observed and read at `now`, with nothing in use.
fn observed(
    target: &ExecutionTarget,
    memory_architecture: MemoryArchitecture,
    memory_pool_total_bytes: Option<u64>,
    now: SystemTime,
) -> TargetCapabilityInventory {
    observed_with_free(
        target,
        memory_architecture,
        memory_pool_total_bytes,
        memory_pool_total_bytes,
        now,
        now,
    )
}

/// Inventory for one linux/amd64 NVIDIA target observed at `observed_at` and read at `as_of`,
/// with an explicit free memory.
fn observed_with_free(
    target: &ExecutionTarget,
    memory_architecture: MemoryArchitecture,
    memory_pool_total_bytes: Option<u64>,
    memory_pool_free_bytes: Option<u64>,
    observed_at: SystemTime,
    as_of: SystemTime,
) -> TargetCapabilityInventory {
    TargetCapabilityReconciler::reconcile(
        [target],
        [RuntimePlatformObservation::available_at(
            &target.execution_target_id,
            ExecutionPlatform::linux_amd64(),
            observed_at,
        )],
        [NodeAcceleratorObservation::available_at(
            &target.site_node_id,
            memory_facts(
                memory_architecture,
                memory_pool_total_bytes,
                memory_pool_free_bytes,
            ),
            observed_at,
        )
        .with_memory_architecture(Some(memory_architecture))],
        Timing::test().node_control.capability_max_age,
        as_of,
    )
}

/// NVIDIA facts of a node whose one device, beside an idle host, or host on unified memory, has
/// `total` and `free` memory; an unknown total leaves the memory unreported.
fn memory_facts(
    memory_architecture: MemoryArchitecture,
    total: Option<u64>,
    free: Option<u64>,
) -> NodeAcceleratorFacts {
    let facts = NodeAcceleratorFacts::nvidia("580.173.02");
    match (memory_architecture, total) {
        (_, None) => facts,
        (MemoryArchitecture::Dedicated, Some(total)) => facts
            .with_device_memory("GPU-0", Some(total), free.map(|free| total - free))
            .with_host_memory(IDLE_HOST_BYTES, IDLE_HOST_BYTES),
        (MemoryArchitecture::Unified, Some(total)) => {
            facts.with_host_memory(total, free.expect("unified free memory"))
        }
    }
}

fn placement(target: &ExecutionTarget) -> ExactPlacement {
    ExactPlacement {
        site_node_id: target.site_node_id.clone(),
        execution_target_id: target.execution_target_id.clone(),
    }
}

/// Loads a catalog with one sized model per engine, two unsized llama.cpp models, one with a 64 GiB
/// device minimum on both classes, an unsized vLLM model, and NVIDIA dedicated and unified hardware
/// classes.
fn scenario_catalog() -> Catalog {
    let root = tempfile::tempdir().expect("catalog root");
    for (path, content) in [
        ("hardware-classes/dedicated.yaml", DEDICATED_CLASS),
        ("hardware-classes/unified.yaml", UNIFIED_CLASS),
        ("engines/llama.yaml", LLAMA_ENGINE),
        ("engines/vllm.yaml", VLLM_ENGINE),
        ("engines/ninfer.yaml", NINFER_ENGINE),
        ("models/llama.yaml", LLAMA_MODEL_DECLARATION),
        ("models/unsized.yaml", UNSIZED_MODEL_DECLARATION),
        ("models/vllm.yaml", VLLM_MODEL_DECLARATION),
        ("models/ninfer.yaml", NINFER_MODEL_DECLARATION),
    ] {
        let path = root.path().join(path);
        std::fs::create_dir_all(path.parent().expect("directory")).expect("directory");
        std::fs::write(path, content).expect("declaration");
    }
    // A vLLM variant whose configuration lowers the maximum context, one whose default total
    // context derives a KV cache above 64 GiB on the unified class only, and one whose
    // unified sizing overflows.
    let variant_of = |declaration: &str, base_id: &str, model_id: &str, from: &str, to: &str| {
        assert!(declaration.contains(from), "{model_id} variant");
        declaration.replace(base_id, model_id).replace(from, to)
    };
    let variant = |model_id: &str, from: &str, to: &str| {
        variant_of(VLLM_MODEL_DECLARATION, VLLM_MODEL, model_id, from, to)
    };
    // A llama.cpp variant whose estimate doesn't grow with the total context, the same on a release
    // declaring no total context maximum, one that processes prompts in a single micro-batch below
    // a 16384-token configuration maximum, and a ninfer variant that also supports the unified
    // class.
    let flat = variant_of(
        LLAMA_MODEL_DECLARATION,
        LLAMA_MODEL,
        LLAMA_FLAT_MODEL,
        "bytesPerContextToken: 1000",
        "bytesPerContextToken: 0",
    );
    for (path, content) in [
        (
            "engines/llama-open.yaml",
            variant_of(
                LLAMA_ENGINE,
                "engineReleaseId: \"llama\"",
                "engineReleaseId: \"llama-open\"",
                "minimum: \"512\", maximum: \"16777216\", unit: \"tokens\" }",
                "minimum: \"512\", unit: \"tokens\" }",
            ),
        ),
        (
            "models/llama-open-flat.yaml",
            variant_of(
                &flat,
                LLAMA_FLAT_MODEL,
                LLAMA_OPEN_FLAT_MODEL,
                "engineLineId: \"llama\"",
                "engineLineId: \"llama-open\"",
            )
            .replace("engineReleaseId: \"llama\"", "engineReleaseId: \"llama-open\""),
        ),
        (
            "models/llama-micro-batch.yaml",
            variant_of(
                LLAMA_MODEL_DECLARATION,
                LLAMA_MODEL,
                LLAMA_MICRO_BATCH_MODEL,
                "  - configurationId: \"llama\"\n",
                "  - configurationId: \"llama\"\n    maximumContextTokens: 16384\n",
            )
            .replace(
                "fixedSettings: { gpuLayers: 0 }",
                "fixedSettings: { gpuLayers: 0, singleMicroBatch: true }",
            ),
        ),
        ("models/llama-flat.yaml", flat.clone()),
        (
            "models/ninfer-unified.yaml",
            variant_of(
                NINFER_MODEL_DECLARATION,
                NINFER_MODEL,
                NINFER_UNIFIED_MODEL,
                "      - hardwareClassId: \"dedicated\"\n        evidence:\n          level: FITTED\n          engineReleaseId: \"ninfer\"\n          date: 2026-11-01\n        bindingSizing: [{ bindingId: \"weights\" }]\n",
                "      - hardwareClassId: \"dedicated\"\n        evidence:\n          level: FITTED\n          engineReleaseId: \"ninfer\"\n          date: 2026-11-01\n        bindingSizing: [{ bindingId: \"weights\" }]\n      - hardwareClassId: \"unified\"\n        evidence:\n          level: FITTED\n          engineReleaseId: \"ninfer\"\n          date: 2026-11-01\n        bindingSizing: [{ bindingId: \"weights\" }]\n",
            ),
        ),
        (
            "models/unsized-minimum.yaml",
            variant_of(
                UNSIZED_MODEL_DECLARATION,
                UNSIZED_MODEL,
                UNSIZED_MINIMUM_MODEL,
                "      - hardwareClassId: \"dedicated\"\n",
                &["dedicated", "unified"]
                    .map(|class| {
                        format!(
                            "      - hardwareClassId: \"{class}\"\n        hardwareRequirements: {{ minimumMemoryBytesPerDevice: \"68719476736\" }}\n"
                        )
                    })
                    .concat(),
            ),
        ),
    ] {
        std::fs::write(root.path().join(path), content).expect("variant declaration");
    }
    for (path, content) in [
        (
            "models/vllm-capped.yaml",
            variant(
                VLLM_CAPPED_MODEL,
                "  - configurationId: \"vllm\"\n",
                "  - configurationId: \"vllm\"\n    maximumContextTokens: 65536\n",
            ),
        ),
        (
            "models/vllm-long.yaml",
            variant(
                VLLM_LONG_MODEL,
                "{ kvBytesPerToken: 131072 }",
                "{ kvBytesPerToken: 4194304 }",
            ),
        ),
        (
            "models/vllm-unsized.yaml",
            variant(
                VLLM_UNSIZED_MODEL,
                r#"    sizing:
      classParameters: ["kvBytesPerToken"]
      parameters: { baseBytes: 4000000000, kvBaseBytes: 500000000 }
      derivedParameters:
        kv-cache-memory-bytes: >-
          ${kvBaseBytes} + ${kvBytesPerToken} * ${total-context}
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + ${kv-cache-memory-bytes}"
    hardwareSupport:
      - hardwareClassId: "dedicated"
        parameters: { kvBytesPerToken: 65536 }
        evidence:
          level: FITTED
          engineReleaseId: "vllm"
          date: 2026-11-01
        bindingSizing: [{ bindingId: "snapshot" }]
      - hardwareClassId: "unified"
        parameters: { kvBytesPerToken: 131072 }
        evidence:
          level: FITTED
          engineReleaseId: "vllm"
          date: 2026-11-01
        bindingSizing: [{ bindingId: "snapshot" }]
"#,
                "    hardwareSupport:\n      - hardwareClassId: \"dedicated\"\n      - hardwareClassId: \"unified\"\n",
            ),
        ),
        (
            "models/vllm-overflow.yaml",
            variant(
                VLLM_OVERFLOW_MODEL,
                "{ kvBytesPerToken: 131072 }",
                "{ kvBytesPerToken: 1152921504606846976 }",
            ),
        ),
    ] {
        std::fs::write(root.path().join(path), content).expect("variant declaration");
    }
    dotcore_catalog::test_support::write_single_release_lines(root.path());
    Catalog::load_with_policy(
        root.path(),
        OciArtifactPolicy::Development,
        crate::model::engine::declaration_validator(),
    )
    .expect("scenario catalog")
}

const DEDICATED_CLASS: &str = r#"
hardwareClassId: "dedicated"
displayName: "Dedicated"
selector:
  accelerators: ["nvidia"]
  memoryArchitecture: "ACCELERATOR_MEMORY_ARCHITECTURE_DEDICATED"
"#;

const UNIFIED_CLASS: &str = r#"
hardwareClassId: "unified"
displayName: "Unified"
selector:
  accelerators: ["nvidia"]
  memoryArchitecture: "ACCELERATOR_MEMORY_ARCHITECTURE_UNIFIED"
"#;

const LLAMA_ENGINE: &str = r#"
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
    - { parameterId: "context-per-request", displayName: "Context per request", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "512", maximum: "16777216", unit: "tokens", defaultValue: "8192" } }
    - { parameterId: "parallel-requests", displayName: "Parallel requests", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "1", maximum: "64", unit: "requests", defaultValue: "4" } }
    - { parameterId: "prompt-cache-memory-mib", displayName: "Prompt cache memory", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "0", maximum: "65536", unit: "MiB" } }
artifacts:
  - artifactId: "linux"
    oci:
      repository: { registry: { host: "registry.dotcore.test" }, name: "llama" }
      digest: { algorithm: "sha256", encoded: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }
    selectors:
      - platform: { operatingSystem: "linux", architecture: "amd64" }
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
"#;

/// llama.cpp model whose maximum context is above a 64th of the engine's total context range,
/// so a scenario can map a total context outside it.
const LLAMA_MODEL_DECLARATION: &str = r#"
modelId: "llama-model"
displayName: "llama.cpp model"
version: "1"
maximumContextTokens: 524288
artifacts:
  - artifactId: "weights"
    weightQuantization: "Q8_0"
    source:
      repository: "dotcore/llama"
      revision: "0123456789abcdef0123456789abcdef01234567"
      file:
        path: "weights-Q8_0.gguf"
        provenanceDigest: "0000000000000000000000000000000000000000000000000000000000000000"
configurations:
  - configurationId: "llama"
    engineLineId: "llama"
    artifactBindings: [{ bindingId: "weights", modelArtifactId: "weights" }]
    sizing:
      parameters: { baseBytes: 1000000000, bytesPerContextToken: 1000, slotStateBytes: 50000000 }
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: >-
            ${baseBytes} + ${bytesPerContextToken} * ${total-context}
            + ${parallel-requests} * ${slotStateBytes}
        hostMemory:
          unit: bytes
          equation: "${prompt-cache-memory-mib} * MiB"
    hardwareSupport:
      - hardwareClassId: "dedicated"
        evidence:
          level: FITTED
          engineReleaseId: "llama"
          date: 2026-11-01
        bindingSizing: [{ bindingId: "weights" }]
      - hardwareClassId: "unified"
        evidence:
          level: FITTED
          engineReleaseId: "llama"
          date: 2026-11-01
        bindingSizing: [{ bindingId: "weights" }]
    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp: { fixedSettings: { gpuLayers: 0 } }
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities: { supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"] }
profiles:
  - profileId: "chat"
    displayName: "Chat"
    configurationIds: ["llama"]
    defaultModelArtifactBindingId: "weights"
    engineParameterDefaults:
      values:
        - { parameterId: "prompt-cache-memory-mib", unsignedInteger: "1024" }
"#;

const UNSIZED_MODEL_DECLARATION: &str = r#"
modelId: "unsized-model"
displayName: "Unsized model"
version: "1"
maximumContextTokens: 262144
artifacts:
  - artifactId: "weights"
    weightQuantization: "Q8_0"
    source:
      repository: "dotcore/unsized"
      revision: "0123456789abcdef0123456789abcdef01234567"
      file:
        path: "weights-Q8_0.gguf"
        provenanceDigest: "0000000000000000000000000000000000000000000000000000000000000000"
configurations:
  - configurationId: "llama"
    engineLineId: "llama"
    artifactBindings: [{ bindingId: "weights", modelArtifactId: "weights" }]
    hardwareSupport:
      - hardwareClassId: "dedicated"
    engineConfiguration:
      engineKind: "ENGINE_KIND_LLAMA_CPP"
      llamaCpp: { fixedSettings: { gpuLayers: 0 } }
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities: { supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"] }
profiles:
  - profileId: "chat"
    displayName: "Chat"
    configurationIds: ["llama"]
    defaultModelArtifactBindingId: "weights"
    engineParameterDefaults:
      values:
        - { parameterId: "prompt-cache-memory-mib", unsignedInteger: "0" }
"#;

const VLLM_ENGINE: &str = r#"
engineReleaseId: "vllm"
engineKind: "ENGINE_KIND_VLLM"
version: "1"
releasedOn: "2026-11-01"
parameterSchema:
  engineSizedParameterIds: ["kv-cache-memory-bytes"]
  contextBehavior:
    shared:
      aboveDerivedTotal: "CONTEXT_ABOVE_DERIVED_TOTAL_KEEPS_PREFIXES"
      whenFull: "CONTEXT_POOL_FULL_REQUESTS_RECOMPUTE"
  parameters:
    - { parameterId: "total-context", displayName: "Total context", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "512", unit: "tokens" } }
    - { parameterId: "context-per-request", displayName: "Context per request", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "512", unit: "tokens", defaultValue: "8192" } }
    - { parameterId: "parallel-requests", displayName: "Parallel requests", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "1", unit: "requests", defaultValue: "4" } }
    - { parameterId: "maximum-batched-tokens", displayName: "Maximum batched tokens", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "1", maximum: "1048576", unit: "tokens" } }
    - { parameterId: "maximum-cudagraph-capture-size", displayName: "Maximum CUDA graph capture size", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "1", maximum: "1024", unit: "sequences" } }
    - { parameterId: "kv-cache-memory-bytes", displayName: "KV cache memory", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "1", maximum: "68719476736", unit: "bytes" } }
    - { parameterId: "kv-offloading-size-gib", displayName: "KV offloading size", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "0", maximum: "1024", unit: "GiB" } }
artifacts:
  - artifactId: "linux"
    oci:
      repository: { registry: { host: "registry.dotcore.test" }, name: "vllm" }
      digest: { algorithm: "sha256", encoded: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }
    selectors:
      - platform: { operatingSystem: "linux", architecture: "amd64" }
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
"#;

const VLLM_MODEL_DECLARATION: &str = r#"
modelId: "vllm-model"
displayName: "vLLM model"
version: "1"
maximumContextTokens: 262144
artifacts:
  - artifactId: "snapshot"
    source:
      repository: "dotcore/vllm"
      revision: "0123456789abcdef0123456789abcdef01234567"
      snapshot:
        files:
          - { path: "config.json", provenanceDigest: "1111111111111111111111111111111111111111111111111111111111111111" }
          - { path: "model.safetensors", provenanceDigest: "2222222222222222222222222222222222222222222222222222222222222222" }
auxiliaryArtifacts:
  - auxiliaryArtifactId: "chat-template"
    source:
      repository: "dotcore/vllm"
      revision: "0123456789abcdef0123456789abcdef01234567"
      file: { path: "chat_template.jinja", provenanceDigest: "3333333333333333333333333333333333333333333333333333333333333333" }
configurations:
  - configurationId: "vllm"
    engineLineId: "vllm"
    artifactBindings: [{ bindingId: "snapshot", modelArtifactId: "snapshot", auxiliaryArtifactIds: ["chat-template"] }]
    sizing:
      classParameters: ["kvBytesPerToken"]
      parameters: { baseBytes: 4000000000, kvBaseBytes: 500000000 }
      derivedParameters:
        kv-cache-memory-bytes: >-
          ${kvBaseBytes} + ${kvBytesPerToken} * ${total-context}
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: "${baseBytes} + ${kv-cache-memory-bytes}"
    hardwareSupport:
      - hardwareClassId: "dedicated"
        parameters: { kvBytesPerToken: 65536 }
        evidence:
          level: FITTED
          engineReleaseId: "vllm"
          date: 2026-11-01
        bindingSizing: [{ bindingId: "snapshot" }]
      - hardwareClassId: "unified"
        parameters: { kvBytesPerToken: 131072 }
        evidence:
          level: FITTED
          engineReleaseId: "vllm"
          date: 2026-11-01
        bindingSizing: [{ bindingId: "snapshot" }]
    engineConfiguration:
      engineKind: "ENGINE_KIND_VLLM"
      vllm:
        fixedSettings:
          chatTemplateAuxiliaryArtifactId: "chat-template"
          kvCacheDataType: "VLLM_KV_CACHE_DATA_TYPE_FP8"
          kvCacheMemoryBytesParameterId: "kv-cache-memory-bytes"
          maximumBatchedTokensParameterId: "maximum-batched-tokens"
          maximumCudaGraphCaptureSizeParameterId: "maximum-cudagraph-capture-size"
          kvOffloadingBackend: "VLLM_KV_OFFLOADING_BACKEND_NATIVE"
          containerPort: 15000
          readinessPolicy: { mode: "VLLM_READINESS_MODE_MODELS" }
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities: { supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"] }
profiles:
  - profileId: "text"
    displayName: "Text"
    configurationIds: ["vllm"]
    defaultModelArtifactBindingId: "snapshot"
    engineParameterDefaults:
      values:
        - { parameterId: "maximum-batched-tokens", unsignedInteger: "1024" }
        - { parameterId: "maximum-cudagraph-capture-size", unsignedInteger: "16" }
        - { parameterId: "kv-offloading-size-gib", unsignedInteger: "0" }
"#;

const NINFER_ENGINE: &str = r#"
engineReleaseId: "ninfer"
engineKind: "ENGINE_KIND_NINFER"
version: "1"
releasedOn: "2026-11-01"
parameterSchema:
  contextBehavior:
    shared:
      aboveDerivedTotal: "CONTEXT_ABOVE_DERIVED_TOTAL_KEEPS_PREFIXES"
      whenFull: "CONTEXT_POOL_FULL_REQUESTS_RECOMPUTE"
      hostCache: { parameterId: "host-context-mib", whenFull: "CONTEXT_POOL_FULL_REQUESTS_SWAP_TO_HOST" }
  parameters:
    - { parameterId: "total-context", displayName: "Total context", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "1024", maximum: "2097152", unit: "tokens" } }
    - { parameterId: "context-per-request", displayName: "Context per request", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "1024", maximum: "262144", unit: "tokens", defaultValue: "8192" } }
    - { parameterId: "parallel-requests", displayName: "Parallel requests", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_BASIC", unsignedInteger: { minimum: "1", maximum: "8", unit: "requests", defaultValue: "4" } }
    - { parameterId: "host-context-mib", displayName: "Host context memory", summary: "Summary.", visibility: "PARAMETER_VISIBILITY_HIDDEN", unsignedInteger: { minimum: "0", maximum: "1048576", unit: "MiB", memoryPool: "MEMORY_POOL_HOST" } }
artifacts:
  - artifactId: "linux"
    oci:
      repository: { registry: { host: "registry.dotcore.test" }, name: "ninfer" }
      digest: { algorithm: "sha256", encoded: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" }
    selectors:
      - platform: { operatingSystem: "linux", architecture: "amd64" }
        accelerators: ["nvidia"]
        minimumNvidiaDriverMajorVersion: 580
"#;

/// ninfer model whose maximum context is above the engine's context per request range, so a
/// scenario can map a context per request outside it.
const NINFER_MODEL_DECLARATION: &str = r#"
modelId: "ninfer-model"
displayName: "ninfer model"
version: "1"
maximumContextTokens: 524288
options:
  - { optionId: "mtp", displayName: "MTP", summary: "Summary.", description: "Fixture option.", visibility: "PARAMETER_VISIBILITY_ADVANCED", speculativeDecoding: { method: "SPECULATIVE_DECODING_METHOD_MTP" } }
artifacts:
  - artifactId: "weights"
    weightQuantization: "NVFP4"
    source:
      repository: "dotcore/ninfer"
      revision: "0123456789abcdef0123456789abcdef01234567"
      file:
        path: "weights_nvfp4.ninfer"
        provenanceDigest: "74d2c57145e6ff11d1d2faa79594477f9bc903a611af1fb20218189fbbb77d82"
configurations:
  - configurationId: "ninfer"
    engineLineId: "ninfer"
    artifactBindings: [{ bindingId: "weights", modelArtifactId: "weights" }]
    sizing:
      parameters: { baseBytes: 1000, bytesPerKvToken: 10, bytesPerConcurrency: 100, mtpBaseBytes: 500, mtpBytesPerKvToken: 2 }
      estimates:
        acceleratorMemory:
          unit: bytes
          equation: >-
            ${baseBytes} + ${bytesPerKvToken} * ${total-context}
            + ${bytesPerConcurrency} * ${parallel-requests}
            + if(${options.mtp.token-count} > 0, 1, 0) * (${mtpBaseBytes} + ${mtpBytesPerKvToken} * ${total-context})
        hostMemory:
          unit: bytes
          equation: "${host-context-mib} * MiB"
    hardwareSupport:
      - hardwareClassId: "dedicated"
        evidence:
          level: FITTED
          engineReleaseId: "ninfer"
          date: 2026-11-01
        bindingSizing: [{ bindingId: "weights" }]
    engineConfiguration:
      engineKind: "ENGINE_KIND_NINFER"
      ninfer:
        fixedSettings:
          kvCacheDataType: "NINFER_KV_CACHE_DATA_TYPE_FP8"
          pendingTimeoutMilliseconds: 120000
          preserveThinking: true
          stateImageBytes: "153954304"
          kvBytesPerToken: "33024"
          draftKvBytesPerToken: "2064"
        optionRealizations:
          - optionId: "mtp"
            mtp: { optimizedProposalHead: true }
    executionCapabilities: { supportedParallelShapes: ["MODEL_PARALLEL_SHAPE_ONE"] }
    requestKinds: ['INFERENCE_REQUEST_KIND_CHAT']
    inputCapabilities: { supportedModalities: ["MODEL_INPUT_MODALITY_TEXT"] }
    options:
      - optionId: "mtp"
        parameters:
          - { parameterId: "token-count", displayName: "Speculative tokens", unsignedInteger: { minimum: "0", maximum: "5", unit: "tokens" } }
        defaultValues:
          optionId: "mtp"
          values:
            - { parameterId: "token-count", unsignedInteger: "3" }
profiles:
  - profileId: "mtp"
    displayName: "MTP"
    configurationIds: ["ninfer"]
    defaultModelArtifactBindingId: "weights"
    engineParameterDefaults:
      values:
        - { parameterId: "parallel-requests", unsignedInteger: "4" }
        - { parameterId: "host-context-mib", unsignedInteger: "20480" }
  - profileId: "no-mtp"
    displayName: "No MTP"
    configurationIds: ["ninfer"]
    defaultModelArtifactBindingId: "weights"
    engineParameterDefaults:
      values:
        - { parameterId: "parallel-requests", unsignedInteger: "4" }
        - { parameterId: "host-context-mib", unsignedInteger: "20480" }
    optionDefaults:
      - optionId: "mtp"
        values:
          - { parameterId: "token-count", unsignedInteger: "0" }
"#;
