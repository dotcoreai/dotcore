//! Compares frozen demand with evidence from the same phase and pool.
//!
//! An attributed lower bound can disprove a forecast before fit admission. Strict selection
//! runs separately, on successful launches with a verified receipt only.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use dotcore_catalog::Catalog;
use dotcore_proto::dotcore::telemetry::record::v1::{
    CapacityPoolKind, LaunchLine, MemoryLine, MemoryMode, MemoryQuantity, RecordLine,
};
use serde_json::json;

use super::{
    campaign::{Decision, Row},
    package,
};
use crate::{
    sizing_fit::{
        candidate::{CandidateEvaluation, CandidatePoolEstimate, CandidateTarget, SizingCandidate},
        controlled::{sampled_peak, valid_memory},
        strict::{
            self, CellAttempt, EvidenceManifest, EvidencePhase, EvidenceQuantity, ExpectedCell,
            ScenarioIdentity, Verdict,
        },
    },
    telemetry::workload::{Attempt, Bound, Claim, Phase, Plan, Platform, Pool, Quantity, Scope},
};

#[derive(Default)]
pub(super) struct Frozen {
    manifests: BTreeMap<String, EvidenceManifest>,
    candidates: BTreeMap<String, (SizingCandidate, strict::ComparisonPolicy)>,
}

impl Frozen {
    pub(super) fn load(plan: &Plan, root: &Path) -> Result<Self, ()> {
        let mut frozen = Self::default();
        let mut remaining = 16 * 1024 * 1024usize;
        let mut read = |folder: &str, id: &str| {
            let bytes = package::reference(root, folder, id).map_err(|_| ())?;
            remaining = remaining.checked_sub(bytes.len()).ok_or(())?;
            Ok::<_, ()>(bytes)
        };
        for a in &plan.attempts {
            let Some(reference) = &a.strict else { continue };
            let digest = &reference.manifest_digest;
            if !frozen.manifests.contains_key(digest) {
                let manifest: EvidenceManifest =
                    serde_json::from_slice(&read("manifests", digest)?).map_err(|_| ())?;
                if manifest.digest().ok().as_ref() != Some(digest)
                    || manifest.phase.is_ordinary()
                    || manifest.cells.is_empty()
                    || manifest.cells.iter().any(|c| c.attempt.is_some())
                    || manifest
                        .cells
                        .iter()
                        .map(|c| &c.id)
                        .collect::<BTreeSet<_>>()
                        .len()
                        != manifest.cells.len()
                    || manifest.cells.len()
                        != plan
                            .attempts
                            .iter()
                            .filter(|a| {
                                a.strict
                                    .as_ref()
                                    .is_some_and(|r| &r.manifest_digest == digest)
                            })
                            .count()
                {
                    return Err(());
                }
                frozen.manifests.insert(digest.clone(), manifest);
            }
            let manifest = &frozen.manifests[digest];
            let inputs = &a.expected.inputs;
            let cell = manifest
                .cells
                .iter()
                .find(|c| c.id == reference.cell_id)
                .ok_or(())?;
            if manifest.target != policy(plan, a).target
                || manifest.node_revision != plan.node_revision
                || manifest.development_build
                || manifest.memory_method != a.expected.memory_method
                || manifest.engine_cache != inputs.engine_cache()
                || manifest.engine_artifact_id != inputs.engine_artifact_id
                || manifest.candidate_digest != reference.candidate_digest
                || cell.profile_id != inputs.profile_id
                || cell.engine_parameter_values != inputs.engine_parameter_values
                || cell.option_values != inputs.option_values
                || cell.auxiliary_artifact_ids != inputs.auxiliary_artifact_ids
                || cell.load != Some(a.scenarios[a.selected_scenario as usize - 1].requested)
                || manifest.maximum_skew_ms > u64::from(a.interval_ms.min(25))
                || (reference.candidate_digest.is_none()
                    && (cell.claims.names().next().is_some()
                        || manifest.training_manifest_digest.is_some()))
            {
                return Err(());
            }
            if let Some(digest) = &reference.candidate_digest
                && !frozen.candidates.contains_key(digest)
            {
                let candidate: SizingCandidate =
                    serde_json::from_slice(&read("candidates", digest)?).map_err(|_| ())?;
                if candidate.digest().ok().as_ref() != Some(digest)
                    || candidate.target != manifest.target
                {
                    return Err(());
                }
                let policy = strict::ComparisonPolicy::Workload {
                    whole_host: reference.dedicated_host_scope == Some(Scope::Total),
                };
                frozen
                    .candidates
                    .insert(digest.clone(), (candidate, policy));
            }
            if let Some(digest) = &reference.candidate_digest
                && frozen.candidates[digest].0.target != manifest.target
            {
                return Err(());
            }
        }
        if frozen.manifests.values().any(|m| {
            m.training_manifest_digest.as_ref().is_some_and(|id| {
                frozen
                    .manifests
                    .get(id)
                    .is_none_or(|training| training.candidate_digest.is_some())
            })
        }) {
            return Err(());
        }
        Ok(frozen)
    }

    pub(super) fn score(&self, catalog: &Catalog, lines: &[RecordLine], rows: &mut [Row<'_>]) {
        for (digest, manifest) in &self.manifests {
            let bound = manifest.digest().ok();
            let training = manifest
                .training_manifest_digest
                .as_ref()
                .and_then(|id| self.manifests.get(id));
            let report = if let Some(id) = &manifest.candidate_digest {
                let (candidate, policy) = &self.candidates[id];
                strict::check_bound(catalog, candidate, manifest, training, lines, *policy).evidence
            } else {
                strict::selection_report(catalog, manifest, lines)
            };
            for row in rows.iter_mut() {
                let Some(reference) = row
                    .attempt
                    .strict
                    .as_ref()
                    .filter(|r| &r.manifest_digest == digest)
                else {
                    continue;
                };
                let Some(cell) = report.cells.iter().find(|c| c.id == reference.cell_id) else {
                    continue;
                };
                let selected = cell.selection.outcome == Verdict::Passed
                    && report.errors.is_empty()
                    && cell.selected_bytes.is_some();
                // Future cells have no receipts yet when this prerequisite gates dispatch.
                let passed = selected && cell.passed();
                row.strict = Some(
                    json!({"manifestDigest":digest,"boundManifestDigest":bound,"candidateDigest":manifest.candidate_digest,"trainingManifestDigest":manifest.training_manifest_digest,"boundTrainingManifestDigest":training.and_then(|m|m.digest().ok()),
                    "selected":selected,"passed":passed,"dedicatedHostScope":reference.dedicated_host_scope,"hostScopeMismatch":cell.host_scope_mismatch,"claims":cell.claims.iter().map(|(key,d)|(*key,d.outcome)).collect::<BTreeMap<_,_>>() }),
                );
                for (name, claim) in [
                    ("window_safety", Claim::Window),
                    ("startup_safety", Claim::Startup),
                ] {
                    if let Some(decision) = cell.claims.get(name) {
                        if decision.outcome == Verdict::Contradicted {
                            row.unsafe_observation = true;
                            row.set(claim, Decision::negative("forecast_exceeded"));
                        } else if decision.outcome == Verdict::Passed
                            && row.eligible
                            && !row.unsafe_observation
                            && !row
                                .attempt
                                .bounds
                                .iter()
                                .flatten()
                                .any(|b| claim_for(b.phase) == claim)
                        {
                            row.set(claim, Decision::supported("strict_comparison"));
                        }
                    }
                }
                row.set(
                    Claim::Fit,
                    if passed
                        && row.eligible
                        && !row.unsafe_observation
                        && row
                            .claims
                            .iter()
                            .all(|(key, value)| *key == Claim::Fit || value.ok())
                    {
                        Decision::supported("eligible_selection")
                    } else {
                        Decision::missing("strict_exclusion")
                    },
                );
            }
        }
    }
}

pub(super) fn policy(plan: &Plan, a: &Attempt) -> EvidenceManifest {
    let i = &a.expected.inputs;
    EvidenceManifest {
        target: CandidateTarget {
            catalog_revision: plan.catalog_revision.clone(),
            model_id: i.model_id.clone(),
            configuration_id: i.configuration_id.clone(),
            hardware_class_id: i.hardware_class_id.clone(),
            binding_id: i.model_artifact_binding_id.clone().unwrap_or_default(),
            engine_release_id: i.engine_release_id.clone(),
        },
        node_revision: plan.node_revision.clone(),
        development_build: false,
        engine_artifact_id: i.engine_artifact_id.clone(),
        engine_cache: i.engine_cache(),
        memory_method: a.expected.memory_method,
        phase: EvidencePhase::Active,
        quantity: if a.expected.platform == Platform::LinuxArm64 {
            EvidenceQuantity::SynchronizedTotal
        } else {
            EvidenceQuantity::AttributedBytes
        },
        maximum_skew_ms: u64::from(a.interval_ms.min(25)),
        candidate_digest: None,
        training_manifest_digest: None,
        cells: Vec::new(),
    }
}

pub(super) fn binding(launch: &RecordLine, scenario: &RecordLine, number: u32) -> CellAttempt {
    CellAttempt {
        launch_key: launch.key.clone().expect("verified key"),
        launch_record_id: launch.record_id.clone(),
        scenario: Some(ScenarioIdentity {
            number,
            record_id: scenario.record_id.clone(),
        }),
        serving_record_ids: Vec::new(),
    }
}

pub(super) fn select(
    row: &mut Row<'_>,
    mut policy: EvidenceManifest,
    binding: CellAttempt,
    lines: &[RecordLine],
    frozen: &mut Frozen,
    catalog: &Catalog,
) {
    let a = row.attempt;
    if let Some(reference) = &a.strict {
        let manifest = frozen
            .manifests
            .get_mut(&reference.manifest_digest)
            .expect("validated manifest");
        let cell = manifest
            .cells
            .iter_mut()
            .find(|c| c.id == reference.cell_id)
            .expect("validated cell");
        cell.attempt = Some(binding);
        if manifest.phase == EvidencePhase::Active {
            let report = strict::selection_report(catalog, manifest, lines);
            let selected = report
                .cells
                .iter()
                .any(|c| c.id == reference.cell_id && c.selection.outcome == Verdict::Passed);
            row.set(
                Claim::Active,
                if selected {
                    Decision::supported("verified_interval")
                } else {
                    Decision::missing("activity_unverified")
                },
            );
        }
    } else if a.required_claims.contains(&Claim::Active) {
        let inputs = &a.expected.inputs;
        policy.cells.push(ExpectedCell {
            id: a.attempt_id.clone(),
            attempt: Some(binding),
            profile_id: inputs.profile_id.clone(),
            auxiliary_artifact_ids: inputs.auxiliary_artifact_ids.clone(),
            engine_parameter_values: inputs.engine_parameter_values.clone(),
            option_values: inputs.option_values.clone(),
            started_context: None,
            applied_settings: BTreeMap::new(),
            load: Some(a.scenarios[a.selected_scenario as usize - 1].requested),
            claims: Default::default(),
        });
        let selected = strict::selection_report(catalog, &policy, lines).passed();
        row.set(
            Claim::Active,
            if selected {
                Decision::supported("verified_interval")
            } else {
                Decision::missing("activity_unverified")
            },
        );
    }
}

pub(super) fn measure(
    row: &mut Row<'_>,
    policy: &EvidenceManifest,
    launch: &LaunchLine,
    memory: Option<&MemoryLine>,
    growing: bool,
    frozen: &Frozen,
    catalog: &Catalog,
) {
    let a = row.attempt;
    let dedicated = a.expected.platform == Platform::LinuxAmd64;
    let devices = launch
        .machine
        .as_ref()
        .expect("validated hardware")
        .gpus
        .len();
    let peak = memory.and_then(|m| m.peak.as_ref()).filter(|p| {
        p.interval_ms == a.interval_ms
            && p.coverage.as_ref().is_some_and(|c| {
                c.end_since_launch_ms > c.start_since_launch_ms
                    && launch
                        .startup
                        .as_ref()
                        .is_some_and(|s| c.start_since_launch_ms >= s.duration_ms)
                    && launch
                        .development
                        .as_ref()
                        .and_then(|d| d.controlled.as_ref())
                        .and_then(|c| c.end_since_launch_ms)
                        .is_none_or(|end| c.end_since_launch_ms <= end)
            })
    });
    let usable = peak.is_some_and(|peak| {
        sampled_peak(Some(peak)).is_ok_and(|(reading, coverage)| {
            coverage.complete && valid_memory(launch, reading, Some(coverage)).is_ok()
        })
    });
    let mut decisions = BTreeMap::new();
    for bound in a.bounds.iter().flatten() {
        let claim = claim_for(bound.phase);
        let applicable = bound.scope == Scope::Total
            && match (a.expected.platform, bound.pool, bound.quantity) {
                (Platform::LinuxAmd64, Pool::Device, Quantity::AttributedBytes) => devices == 1,
                (Platform::LinuxAmd64, Pool::Host, Quantity::HostBytes)
                | (Platform::LinuxArm64, Pool::Host, Quantity::SynchronizedTotal)
                | (
                    Platform::DarwinArm64,
                    Pool::Host,
                    Quantity::AttributedBytes | Quantity::SynchronizedTotal,
                ) => true,
                _ => false,
            };
        let evaluation = forecast(bound, dedicated, devices);
        let index = if dedicated && bound.pool == Pool::Host {
            devices
        } else {
            0
        };
        let sample = if !applicable
            || bound.phase == Phase::Startup
                && launch
                    .startup
                    .as_ref()
                    .and_then(|s| s.start_peak.as_ref())
                    .is_none_or(|p| p.interval_ms != a.interval_ms)
        {
            None
        } else if bound.phase == Phase::Scenario {
            peak.and_then(|peak| {
                strict::safety_observations(policy, peak, &evaluation, devices)
                    .into_iter()
                    .find(|p| p.pool_index == index)
            })
            .map(|p| (p.observed_bytes, p.source, p.complete && usable))
        } else {
            let pools = strict::startup_observations(policy, launch, &evaluation);
            let pool = &pools[index];
            let (observations, decision) = if bound.phase == Phase::Ready {
                (&pool.ready, &pool.ready_decision)
            } else {
                (&pool.observed, &pool.decision)
            };
            observations
                .iter()
                .max_by_key(|o| o.bytes)
                .map(|o| (o.bytes, o.source, decision.outcome == Verdict::Passed))
        };
        let result = if !applicable {
            Decision::inapplicable("scope_mismatch")
        } else if sample.is_some_and(|(bytes, _, _)| bytes > bound.bytes.0) {
            row.unsafe_observation = true;
            Decision::negative("forecast_exceeded")
        } else if !sample.is_some_and(|(_, _, complete)| complete) {
            Decision::missing("incomplete_coverage")
        } else if !row.eligible {
            Decision::missing("incomplete_attempt")
        } else if growing {
            Decision::missing("observed_only")
        } else {
            Decision::supported("sampled_within_bound")
        };
        row.bounds.push(json!({"bound":bound,"observedBytes":sample.map(|v|v.0.to_string()),"source":sample.map(|v|v.1),"result":result.result,"reason":result.reason}));
        let current = decisions.entry(claim).or_insert(result);
        if current.ok() || result.result == "contradicted" {
            *current = result;
        }
    }
    if let Some(reference) = &a.strict
        && let Some(id) = &reference.candidate_digest
    {
        let manifest = &frozen.manifests[&reference.manifest_digest];
        let cell = manifest
            .cells
            .iter()
            .find(|c| c.id == reference.cell_id)
            .unwrap();
        let (candidate, policy) = &frozen.candidates[id];
        if let Ok((mut evaluation, _)) = candidate.evaluate_for_check(catalog, launch) {
            if policy.scope_mismatch(&mut evaluation) {
                for (claim, required) in [
                    (
                        Claim::Window,
                        cell.claims.window_safety || cell.claims.require_host,
                    ),
                    (Claim::Startup, cell.claims.startup_safety),
                ] {
                    if required {
                        decisions
                            .entry(claim)
                            .or_insert_with(|| Decision::missing("scope_mismatch"));
                    }
                }
            }
            let startup = strict::startup_observations(manifest, launch, &evaluation);
            if cell.claims.startup_safety
                && startup
                    .iter()
                    .any(|p| p.decision.outcome == Verdict::Contradicted)
            {
                decisions.insert(Claim::Startup, Decision::negative("forecast_exceeded"));
                row.unsafe_observation = true;
            }
            if (cell.claims.window_safety || cell.claims.require_host)
                && peak.is_some_and(|p| {
                    strict::safety_observations(manifest, p, &evaluation, devices)
                        .iter()
                        .any(|o| o.headroom_bytes.is_some_and(|n| n < 0))
                })
            {
                decisions.insert(Claim::Window, Decision::negative("forecast_exceeded"));
                row.unsafe_observation = true;
            }
        }
    }
    if let std::collections::btree_map::Entry::Vacant(window) = decisions.entry(Claim::Window) {
        let complete = usable
            && peak.is_some_and(|p| {
                if dedicated {
                    (0..devices).all(|i| {
                        strict::pool_covered(policy, p, MemoryQuantity::Gpu, Some(i as u32))
                    })
                } else {
                    strict::pool_covered(policy, p, MemoryQuantity::Total, None)
                }
            });
        window.insert(if a.expected.inputs.memory_mode() == MemoryMode::FullGpu {
            Decision::missing("no_independent_bound")
        } else if complete && row.eligible {
            Decision::supported("observed_window")
        } else {
            Decision::missing("incomplete_coverage")
        });
    }
    for (claim, decision) in decisions {
        row.set(claim, decision);
    }
}

fn claim_for(phase: Phase) -> Claim {
    match phase {
        Phase::Startup => Claim::Startup,
        Phase::Ready => Claim::Ready,
        Phase::Scenario => Claim::Window,
    }
}

fn forecast(bound: &Bound, dedicated: bool, devices: usize) -> CandidateEvaluation {
    let pool = |kind| CandidatePoolEstimate {
        kind,
        raw_bytes: bound.bytes.0,
        demand_bytes: bound.bytes.0,
        allowance_delta_bytes: 0,
    };
    let mut pools = if dedicated {
        vec![pool(CapacityPoolKind::Device); devices]
    } else {
        Vec::new()
    };
    pools.push(pool(CapacityPoolKind::Host));
    CandidateEvaluation {
        candidate_digest: String::new(),
        raw_accelerator_bytes: None,
        direct_host_prediction: dedicated,
        pools,
        projection: None,
    }
}
