//! Watches one Basalt service and reads the context it can serve.
//!
//! The server can be listening before the engine loads or after it stops. Readiness checks that
//! the requested model is loaded, and the context read reports what it can serve. The launch
//! record can also include expert cache figures when the engine reports them.

use std::time::Duration;

use dotcore_domain::real_time;
use dotcore_proto::dotcore::telemetry::record::v1::{
    AppliedUnsigned, BasaltFigures, EngineFactSource, startup::EngineFigures,
};
use dotcore_runtime::LoopbackEndpoint;
use serde::Deserialize;
use tracing::{debug, warn};

use super::plan::{ContextPool, ExpertCache};
use crate::{
    inference::{
        EngineProbeError, EngineReadiness, EngineReadinessProbe, InferenceCancellation,
        InferenceFuture, ReportedContext, StartedContextReadError,
    },
    model::engine::probe,
};

/// A loaded Basalt answers its health on loopback in milliseconds. The controller probes
/// deployments one after another in each reconcile pass, so this bounds how long a pass waits on a
/// stalled one; a slow answer only defers readiness to a later pass.
const READINESS_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Probes one Basalt service on its loopback endpoint for readiness under its served model id.
pub(super) struct BasaltReadinessProbe {
    endpoint: LoopbackEndpoint,
    served_model_id: String,
}

impl BasaltReadinessProbe {
    pub(super) fn new(endpoint: LoopbackEndpoint, served_model_id: String) -> Self {
        Self {
            endpoint,
            served_model_id,
        }
    }
}

impl EngineReadinessProbe for BasaltReadinessProbe {
    fn probe<'a>(
        &'a self,
        cancellation: InferenceCancellation,
    ) -> InferenceFuture<'a, Result<EngineReadiness, EngineProbeError>> {
        probe::probe_engine_readiness(
            cancellation,
            readiness(&self.endpoint, &self.served_model_id),
        )
    }
}

/// Reads the engine's started context according to its launch plan. For a bounded expert pool,
/// it also checks and records the expert cache when the engine reports it.
pub(super) async fn started_context(
    endpoint: LoopbackEndpoint,
    model_id: &str,
    pool: ContextPool,
) -> Result<ReportedContext, StartedContextReadError> {
    let (per_request, total, engine_figures) = match pool {
        ContextPool::RequestCapOnly => {
            return Err(StartedContextReadError::Required(anyhow::anyhow!(
                "Basalt needs the requested serving slot count for this pool"
            )));
        }
        ContextPool::Dense { full_floor } => {
            let status = loaded_status(&endpoint, model_id).await?;
            let serving = status.concurrency.serving;
            if serving > 1 && !full_floor {
                return Err(StartedContextReadError::Required(anyhow::anyhow!(
                    "Basalt reports multiple serving slots without a full dense context pool"
                )));
            }
            let per_request = status.context.native;
            let total = per_request
                .checked_mul(serving)
                .filter(|total| *total > 0)
                .ok_or_else(|| {
                    StartedContextReadError::Required(anyhow::anyhow!(
                        "Basalt reports no usable context for its serving slots yet"
                    ))
                })?;
            let figures = BasaltFigures {
                serving_slots: Some(reported_serving_slots(serving)),
                ..BasaltFigures::default()
            };
            (
                per_request,
                Some(total),
                Some(EngineFigures::Basalt(figures)),
            )
        }
        ContextPool::Elastic => {
            let health = read_json::<HealthContext>(&endpoint, "/health").await?;
            let status = read_json::<Status>(&endpoint, "/v1/status").await?;
            let total = elastic_total(status.context.elastic_kv_ceiling)?;
            (health.max_context, Some(total), None)
        }
        ContextPool::Bounded(asked) => {
            let health = read_json::<HealthContext>(&endpoint, "/health").await?;
            let figures = bounded_figures(&endpoint, model_id, asked).await;
            (health.max_context, None, figures.map(EngineFigures::Basalt))
        }
    };
    Ok(ReportedContext {
        total_context_tokens: total,
        context_tokens_per_request: Some(per_request),
        engine_figures,
    })
}

/// Reads the routed pool after the engine confirms it can serve all requested slots.
pub(super) async fn checked_started_context(
    endpoint: LoopbackEndpoint,
    model_id: &str,
    pool: ContextPool,
    requested_slots: u64,
) -> Result<ReportedContext, StartedContextReadError> {
    let status = loaded_status(&endpoint, model_id).await?;
    let serving = status.concurrency.serving;
    if serving != requested_slots {
        return Err(StartedContextReadError::ServingSlotsMismatch {
            started: serving,
            requested: requested_slots,
        });
    }

    let (total, figures) = match pool {
        ContextPool::RequestCapOnly => (None, None),
        ContextPool::Elastic => (
            Some(elastic_total(
                status.context.elastic_kv_ceiling.filter(|total| *total > 0),
            )?),
            None,
        ),
        ContextPool::Bounded(asked) => (None, bounded_figures(&endpoint, model_id, asked).await),
        ContextPool::Dense { .. } => {
            return Err(StartedContextReadError::Required(anyhow::anyhow!(
                "Basalt cannot check the routed pool for a dense pack"
            )));
        }
    };
    let mut figures = figures.unwrap_or_default();
    figures.serving_slots = Some(reported_serving_slots(serving));
    Ok(ReportedContext {
        total_context_tokens: total,
        context_tokens_per_request: Some(status.context.native),
        engine_figures: Some(EngineFigures::Basalt(figures)),
    })
}

async fn loaded_status(
    endpoint: &LoopbackEndpoint,
    model_id: &str,
) -> Result<LoadedStatus, StartedContextReadError> {
    let status = read_json::<LoadedStatus>(endpoint, "/v1/status").await?;
    if status.health.model != model_id || !status.health.loaded || status.health.loading {
        return Err(StartedContextReadError::Required(anyhow::anyhow!(
            "Basalt /v1/status does not report the loaded model {model_id} yet"
        )));
    }
    Ok(status)
}

fn elastic_total(ceiling: Option<u64>) -> Result<u64, StartedContextReadError> {
    ceiling.ok_or_else(|| {
        StartedContextReadError::Required(anyhow::anyhow!(
            "Basalt /v1/status reports no elastic context pool yet"
        ))
    })
}

fn reported_serving_slots(serving: u64) -> AppliedUnsigned {
    AppliedUnsigned {
        value: Some(serving),
        source: EngineFactSource::EngineStatus.into(),
    }
}

async fn bounded_figures(
    endpoint: &LoopbackEndpoint,
    model_id: &str,
    asked: ExpertCache,
) -> Option<BasaltFigures> {
    let started = started_experts(endpoint, model_id).await?;
    check_expert_cache(model_id, asked, &started);
    started.figures()
}

/// Reads the expert cache a ready Basalt started as its figures for the launch record; none when
/// its `/metrics` answer can't be read or holds none of them.
pub(super) async fn started_figures(
    endpoint: LoopbackEndpoint,
    model_id: String,
) -> Option<EngineFigures> {
    started_experts(&endpoint, &model_id)
        .await?
        .figures()
        .map(EngineFigures::Basalt)
}

/// Reads the dense engine's observed conversation cache occupancy for a launch record.
/// The caller takes this reading at readiness; the metric is not a high-water count.
pub(super) async fn dense_figures(
    endpoint: LoopbackEndpoint,
    model_id: String,
) -> Option<EngineFigures> {
    let metrics = read_json::<DenseCacheMetrics>(&endpoint, "/metrics")
        .await
        .ok()?;
    if metrics.engine.model != model_id || metrics.live.state != "idle" {
        return None;
    }

    // Basalt's metrics combine conversation settings and CONV observations. Only bytes is
    // an observed occupancy; a budget of zero, or no CONV report yet, does not supply it.
    let bytes = metrics.conversation?.bytes?;
    Some(EngineFigures::Basalt(BasaltFigures {
        conversation_cache_bytes: Some(AppliedUnsigned {
            value: Some(bytes),
            source: EngineFactSource::EngineMetric.into(),
        }),
        ..BasaltFigures::default()
    }))
}

/// Reads the expert cache the engine started from its `/metrics` answer; none when it can't be
/// read. Each figure is kept only when it is a whole number, so one the engine leaves out or
/// reports otherwise stays unknown.
async fn started_experts(endpoint: &LoopbackEndpoint, model_id: &str) -> Option<StartedExperts> {
    match read_json::<Metrics>(endpoint, "/metrics").await {
        Ok(metrics) => {
            let figure = |name: &str| metrics.engine.get(name).and_then(serde_json::Value::as_u64);
            Some(StartedExperts {
                expert_slots: figure("expert_slots"),
                expert_cache_mib: figure("expert_cache_mib"),
                vram_elastic: figure("vram_elastic"),
            })
        }
        Err(error) => {
            debug!(
                model_id,
                error = %format!("{error:#}"),
                "Basalt expert cache could not be read; it is neither checked nor recorded"
            );
            None
        }
    }
}

/// Logs an expert cache that differs from the one asked for: more slots than asked, or slots of
/// another size, mean the configuration's slot size is wrong for its pack. Fewer slots only mean
/// the budget holds more than the pack's experts. Advice only: a cache whose slots or size the
/// engine didn't report is skipped.
fn check_expert_cache(model_id: &str, asked: ExpertCache, started: &StartedExperts) {
    let (Some(expert_slots), Some(expert_cache_mib)) =
        (started.expert_slots, started.expert_cache_mib)
    else {
        debug!(
            model_id,
            "Basalt reported no expert cache size; it is not checked"
        );
        return;
    };
    let started = EngineFacts {
        expert_slots,
        expert_cache_mib,
    };
    if differs(asked, &started) {
        warn!(
            event_kind = "basalt_expert_cache_mismatch",
            model_id,
            asked_slots = asked.slots,
            slot_bytes = asked.slot_bytes,
            started_slots = started.expert_slots,
            started_mib = started.expert_cache_mib,
            "Basalt started an expert cache other than the one asked for; the configuration's \
             expert slot size may be wrong for its pack, so its memory estimate may be too"
        );
    }
}

/// Whether a started expert cache differs from the one asked for in a way only a wrong slot size
/// explains: more slots than asked, or MiB other than its slots of the asked size take.
fn differs(asked: ExpertCache, started: &EngineFacts) -> bool {
    let held = ExpertCache {
        slots: started.expert_slots,
        ..asked
    };
    started.expert_slots > asked.slots || started.expert_cache_mib != held.mib()
}

/// The part of Basalt's `/metrics` answer that holds the engine's own facts, which differ by
/// model family.
#[derive(Deserialize)]
struct Metrics {
    engine: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct DenseCacheMetrics {
    engine: MetricModel,
    live: MetricLiveState,
    conversation: Option<ConversationCache>,
}

#[derive(Deserialize)]
struct MetricModel {
    model: String,
}

#[derive(Deserialize)]
struct MetricLiveState {
    state: String,
}

#[derive(Deserialize)]
struct ConversationCache {
    bytes: Option<u64>,
}

// Basalt v0.7.2 `serve/service.py` `metrics` puts the engine's `INFO` facts under `engine`, each a
// whole number when it reads as one; `src/models/qwen4exp/serve/qfn_commands.cpp` prints
// `expert_slots`, `expert_cache_mib` (the cache's bytes over 2^20) and `vram_elastic` (1 when the
// expert cache grows into free memory after ready, else 0).
/// The expert cache the engine reported when it started, each figure absent when it reported
/// none.
struct StartedExperts {
    expert_slots: Option<u64>,
    expert_cache_mib: Option<u64>,
    vram_elastic: Option<u64>,
}

impl StartedExperts {
    /// The launch record's figures, none when the engine reported none of them; one that doesn't
    /// fit its field, or an elastic flag other than 0 or 1, stays absent.
    fn figures(&self) -> Option<BasaltFigures> {
        let figures = BasaltFigures {
            expert_slots: self
                .expert_slots
                .and_then(|slots| u32::try_from(slots).ok()),
            expert_cache_bytes: self
                .expert_cache_mib
                .and_then(|mib| mib.checked_mul(1 << 20)),
            elastic_memory: match self.vram_elastic {
                Some(0) => Some(false),
                Some(1) => Some(true),
                _ => None,
            },
            ..BasaltFigures::default()
        };
        (figures != BasaltFigures::default()).then_some(figures)
    }
}

/// The expert cache the engine started: its slots and the whole MiB they take.
struct EngineFacts {
    expert_slots: u64,
    expert_cache_mib: u64,
}

/// The reported model and load state. A swap between models leaves the shown one unloaded while
/// it is under way.
#[derive(Deserialize)]
struct Health {
    loaded: bool,
    loading: bool,
    model: String,
    swap: Option<serde_json::Value>,
}

/// The context per request Basalt's `/health` answer reports.
#[derive(Deserialize)]
struct HealthContext {
    max_context: u64,
}

/// One status report's model, native context per request and serving slot count.
#[derive(Deserialize)]
struct LoadedStatus {
    #[serde(flatten)]
    health: Health,
    context: LoadedContext,
    concurrency: ServingConcurrency,
}

#[derive(Deserialize)]
struct LoadedContext {
    native: u64,
    elastic_kv_ceiling: Option<u64>,
}

#[derive(Deserialize)]
struct ServingConcurrency {
    serving: u64,
}

/// The part of Basalt's `/v1/status` answer that holds its elastic pool capacity.
#[derive(Deserialize)]
struct Status {
    context: StatusContext,
}

/// The total the elastic context pool can hold, in tokens; none while the engine hasn't reported
/// it.
#[derive(Deserialize)]
struct StatusContext {
    elastic_kv_ceiling: Option<u64>,
}

/// Evaluates Basalt's health from an assigned runtime endpoint.
async fn readiness(
    endpoint: &LoopbackEndpoint,
    served_model_id: &str,
) -> Result<EngineReadiness, EngineProbeError> {
    // A refused, reset or stalled exchange is a server still starting or restarting, and a 503 is
    // one still registering its model; a start that fails ends the workload, which the controller
    // observes on its own.
    let Some((status, body)) = get(endpoint, "/health").await.map_err(probe::unexpected)? else {
        return Ok(EngineReadiness::Loading);
    };
    if status != reqwest::StatusCode::OK {
        return Ok(EngineReadiness::Loading);
    }
    let health = serde_json::from_slice::<Health>(&body).map_err(|error| {
        probe::unexpected(
            anyhow::Error::new(error).context("Basalt /health returned an unexpected body"),
        )
    })?;
    if health.model != served_model_id || health.loading {
        return Ok(EngineReadiness::Loading);
    }
    Ok(if health.loaded {
        EngineReadiness::Ready {
            served_model_id: served_model_id.to_owned(),
        }
    } else if health.swap.is_none() {
        // The server also answers this way in the moment between registering its model and
        // starting its load; the controller counts a stop only once it holds for a while.
        EngineReadiness::Stopped
    } else {
        EngineReadiness::Loading
    })
}

/// Fetches one of Basalt's JSON answers. Context readers propagate failures; optional figures do
/// not require a successful answer.
async fn read_json<T: serde::de::DeserializeOwned>(
    endpoint: &LoopbackEndpoint,
    path: &str,
) -> Result<T, StartedContextReadError> {
    let required = StartedContextReadError::Required;
    let body = match get(endpoint, path).await {
        Ok(Some((reqwest::StatusCode::OK, body))) => body,
        Ok(Some((status, _))) => {
            return Err(required(anyhow::anyhow!("Basalt {path} answered {status}")));
        }
        Ok(None) => return Err(required(anyhow::anyhow!("Basalt {path} did not answer"))),
        Err(error) => return Err(required(error)),
    };
    serde_json::from_slice::<T>(&body).map_err(|error| {
        required(
            anyhow::Error::new(error).context(format!("Basalt {path} returned no started context")),
        )
    })
}

/// Fetches one Basalt answer; none when the exchange is refused, reset or stalls.
async fn get(
    endpoint: &LoopbackEndpoint,
    path: &str,
) -> anyhow::Result<Option<(reqwest::StatusCode, Vec<u8>)>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|error| anyhow::Error::new(error).context("Basalt readiness client failed"))?;
    let request = async {
        let response = client
            .get(format!("http://127.0.0.1:{}{path}", endpoint.host_port))
            .header("accept", "application/json")
            .send()
            .await?;
        let status = response.status();
        response.bytes().await.map(|body| (status, body.to_vec()))
    };
    Ok(
        match real_time::bound(READINESS_IO_TIMEOUT, request).await {
            Ok(Ok(answer)) => Some(answer),
            _ => None,
        },
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use dotcore_domain::diagnostic::diagnostic_chain;
    use dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source;
    use dotcore_runtime::{RuntimeLogHistory, RuntimeLogQuery, WorkloadServiceAccess};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::model::engine::{
        EngineIntegrationRegistry,
        started_context::{
            StartedCapacityMismatch, StartedContextRead, StartupOutput, merge_startup_figures,
            read_context_report_with_evidence,
        },
        test_support::{basalt::local_model_snapshot, loopback_endpoint},
    };

    const MIB: u64 = 1 << 20;

    /// A loaded server's `/health` answer, as Basalt's handler builds it.
    const LOADED: &str = r#"{"status": "ok", "max_context": 262144, "model": "qwen4-35b-a3b", "images": false, "api_key": false, "loaded": true, "loading": false, "service": "basalt", "percent": null, "swap": null}"#;

    /// A loading server's `/health` answer: its engine process runs while the weights load.
    const LOADING: &str = r#"{"status": "ok", "max_context": 0, "model": "qwen4-35b-a3b", "images": false, "api_key": false, "loaded": true, "loading": true, "service": "basalt", "percent": 42, "swap": null}"#;

    /// A server whose engine process stopped after it started: the server still answers, its
    /// model neither loaded nor loading.
    const STOPPED: &str = r#"{"status": "ok", "max_context": 262144, "model": "qwen4-35b-a3b", "images": false, "api_key": false, "loaded": false, "loading": false, "service": "basalt", "percent": null, "swap": null}"#;

    /// A server still registering its model answers 503 with no model fields.
    const STARTING: &str =
        r#"{"status": "starting", "service": "basalt", "api_key": false, "startup": []}"#;

    /// A loaded server's `/metrics` answer, trimmed to the engine facts around its expert cache.
    const METRICS: &str = r#"{"engine": {"model": "qwen4-35b-a3b", "max_context": 262144, "kv": "int8", "expert_slots": 10240, "expert_cache_mib": 17282, "expert_slots_primary": 10240, "expert_cache_primary_mib": 17282, "vram_elastic": 1}, "live": {"state": "idle"}}"#;

    /// A loaded server's `/v1/status` answer, trimmed to the fields around its context figures.
    const STATUS: &str = r#"{"service": "basalt", "model": "qwen4-35b-a3b", "loaded": true, "loading": false, "load": null, "asleep": false, "cache_max_tokens": 262144, "context": {"native": 262144, "max_positions": 262144, "elastic_kv_ceiling": 540672}, "concurrency": {"serving": 4, "requested": 4, "running": 0, "queued": 0, "preempted": 0, "preemptions": 0}, "models": [], "swap": null}"#;

    #[tokio::test]
    async fn mistral5_confirms_slots_and_request_limit_without_inventing_a_total() {
        use crate::model::engine::{
            started_context::{read_started_context, started_overcommit},
            test_support::basalt::{Drafting, mistral5_snapshot},
        };

        let registry = EngineIntegrationRegistry::local_engines();
        let snapshot = mistral5_snapshot(false, "fp8", Drafting::Off);
        let status = STATUS
            .replace("qwen4-35b-a3b", "fixture")
            .replace("262144", "65536")
            .replace("540672", "null");
        let port = serve(&[("/v1/status", 200, &status)]).await;
        let service = WorkloadServiceAccess::Loopback(loopback_endpoint(port));
        let (read, evidence) =
            read_context_report_with_evidence(&registry, &snapshot, &service, &NoOutput).await;
        let StartedContextRead::Started {
            context: Some(context),
            engine_figures: Some(EngineFigures::Basalt(figures)),
        } = read
        else {
            panic!("expected loaded Mistral 5, got {read:?}");
        };
        assert_eq!(figures.serving_slots, Some(reported_serving_slots(4)));
        assert_eq!(context.context_tokens_per_request, Some(65_536));
        assert_eq!(context.total_context_tokens, None);
        assert_eq!(started_overcommit(&snapshot, &context), None);
        let evidence = evidence.unwrap();
        assert_eq!(evidence.context_tokens_per_request, Some(65_536));
        assert_eq!(evidence.total_context_tokens, None);

        for (from, to) in [
            ("65536", "32768"),
            ("65536", "131072"),
            (r#""serving": 4"#, r#""serving": 2"#),
        ] {
            let port = serve(&[("/v1/status", 200, &status.replace(from, to))]).await;
            let service = WorkloadServiceAccess::Loopback(loopback_endpoint(port));
            assert!(
                read_started_context(&registry, &snapshot, &service, &NoOutput)
                    .await
                    .is_err(),
                "{to}"
            );
        }
    }

    #[tokio::test]
    async fn the_candidate_requires_the_reported_serving_count_in_both_memory_modes() {
        use dotcore_catalog::shared_parameters::{
            CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        };
        use dotcore_proto::dotcore::engine::v1::resolved_engine_model_state::State;

        use crate::{
            inference::memory_mode::MemoryMode,
            model::engine::test_support::basalt::parameter_values,
        };

        let registry = EngineIntegrationRegistry::local_engines();
        let mut fixture = local_model_snapshot("qwen4-35b-a3b");
        let Some(Source::Local(snapshot)) = fixture.source.as_mut() else {
            panic!("local fixture snapshot");
        };
        snapshot.engine_artifact.as_mut().unwrap().engine_release_id = "basalt-0-12-0".to_owned();
        snapshot.engine_parameter_values = Some(parameter_values([
            (CONTEXT_PER_REQUEST_PARAMETER_ID, 262_144),
            (PARALLEL_REQUESTS_PARAMETER_ID, 4),
        ]));
        let state = snapshot.resolved_engine_state.as_mut().unwrap();
        let Some(State::Basalt(state)) = state.state.as_mut() else {
            panic!("Basalt state");
        };
        let fixed = state.fixed_settings.as_mut().unwrap();
        fixed.expert_slot_count = 10_240;
        fixed.expert_vram_mib_parameter_id.clear();
        fixed.expert_host_memory_mib_parameter_id.clear();

        for (mode, total) in [
            (MemoryMode::FullGpu, 540_672),
            (MemoryMode::ByContext, 1_048_576),
        ] {
            snapshot.memory_mode = Some(mode.to_proto());
            let status = STATUS.replace(
                r#""elastic_kv_ceiling": 540672"#,
                if mode == MemoryMode::FullGpu {
                    r#""elastic_kv_ceiling": 540672"#
                } else {
                    r#""elastic_kv_ceiling": null"#
                },
            );
            for (serving, expected_total) in [(4, Some(total)), (2, None), (5, None)] {
                let status = status.replace(r#""serving": 4"#, &format!(r#""serving": {serving}"#));
                let port = serve(&[("/v1/status", 200, &status), ("/metrics", 200, METRICS)]).await;
                let service = WorkloadServiceAccess::Loopback(loopback_endpoint(port));
                let (read, _) =
                    read_context_report_with_evidence(&registry, snapshot, &service, &NoOutput)
                        .await;

                if let Some(total) = expected_total {
                    let StartedContextRead::Started {
                        context: Some(context),
                        engine_figures: Some(EngineFigures::Basalt(figures)),
                    } = read
                    else {
                        panic!("expected a started context with the serving slots, got {read:?}");
                    };
                    assert_eq!(context.total_context_tokens, Some(total));
                    assert_eq!(context.context_tokens_per_request, Some(262_144));
                    let figures = if mode == MemoryMode::FullGpu {
                        let optional = registry.reported_figures(snapshot, &service).unwrap().await;
                        let Some(EngineFigures::Basalt(merged)) =
                            merge_startup_figures(Some(EngineFigures::Basalt(figures)), optional)
                        else {
                            panic!("expected merged Basalt startup figures");
                        };
                        merged
                    } else {
                        figures
                    };
                    assert_eq!(figures.serving_slots, Some(reported_serving_slots(serving)));
                    assert_eq!(figures.expert_slots, Some(10_240));
                    assert_eq!(figures.expert_cache_bytes, Some(17_282 * MIB));
                } else {
                    let StartedContextRead::Refused(reason) = read else {
                        panic!("expected a serving slot mismatch, got {read:?}");
                    };
                    assert_eq!(
                        reason,
                        StartedCapacityMismatch::ServingSlots {
                            started: serving,
                            requested: 4,
                        },
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn the_candidate_needs_an_elastic_ceiling_but_not_bounded_cache_metrics() {
        let status = STATUS.replace(
            r#""elastic_kv_ceiling": 540672"#,
            r#""elastic_kv_ceiling": null"#,
        );
        let port = serve(&[("/v1/status", 200, &status)]).await;
        let report = checked_started_context(
            loopback_endpoint(port),
            "qwen4-35b-a3b",
            ContextPool::Elastic,
            4,
        )
        .await;
        assert!(matches!(report, Err(StartedContextReadError::Required(_))));

        let port = serve(&[("/v1/status", 200, &status), ("/metrics", 503, "{}")]).await;
        let report = checked_started_context(
            loopback_endpoint(port),
            "qwen4-35b-a3b",
            ContextPool::Bounded(ExpertCache {
                slots: 10_240,
                slot_bytes: 1_769_728,
            }),
            4,
        )
        .await
        .expect("cache measurements are optional");
        assert_eq!(
            report.engine_figures,
            Some(EngineFigures::Basalt(BasaltFigures {
                serving_slots: Some(reported_serving_slots(4)),
                ..BasaltFigures::default()
            }))
        );
    }

    #[tokio::test]
    async fn dense_started_context_uses_the_serving_slots_and_the_launch_guarantee() {
        use dotcore_catalog::shared_parameters::{
            CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        };
        use dotcore_proto::dotcore::{
            engine::v1::resolved_engine_model_state::State,
            telemetry::record::v1::ContextValueSource,
        };

        use crate::{
            inference::memory_mode::MemoryMode,
            model::engine::test_support::basalt::parameter_values,
        };

        const MODEL: &str = "muse-glimmer-1-5-30b";
        let mut fixture = local_model_snapshot(MODEL);
        let Some(Source::Local(snapshot)) = fixture.source.as_mut() else {
            panic!("local fixture snapshot");
        };
        let Some(State::Basalt(state)) = snapshot
            .resolved_engine_state
            .as_mut()
            .and_then(|state| state.state.as_mut())
        else {
            panic!("Basalt state");
        };
        let fixed = state.fixed_settings.as_mut().unwrap();
        fixed.dense_pack = true;
        fixed.expert_slot_bytes = 0;
        fixed.expert_slot_count = 0;
        fixed.expert_vram_mib_parameter_id.clear();
        fixed.expert_host_memory_mib_parameter_id.clear();

        for (mode, requested, serving, total) in [
            (MemoryMode::FullGpu, 1, 1, Some(32_768)),
            (MemoryMode::FullGpu, 4, 2, Some(65_536)),
            (MemoryMode::FullGpu, 1, 2, None),
            (MemoryMode::ByContext, 4, 2, Some(65_536)),
        ] {
            snapshot.memory_mode = Some(mode.to_proto());
            snapshot.engine_parameter_values = Some(parameter_values([
                (CONTEXT_PER_REQUEST_PARAMETER_ID, 32_768),
                (PARALLEL_REQUESTS_PARAMETER_ID, requested),
            ]));
            let status = format!(
                r#"{{"model": "{MODEL}", "loaded": true, "loading": false, "context": {{"native": 32768, "max_positions": 32768, "elastic_kv_ceiling": null}}, "concurrency": {{"serving": {serving}, "requested": {requested}}}}}"#
            );
            let metrics = format!(
                r#"{{"engine":{{"model":"{MODEL}"}},"live":{{"state":"idle"}},"conversation":{{"bytes":480}}}}"#,
            );
            let port = serve(&[("/v1/status", 200, &status), ("/metrics", 200, &metrics)]).await;
            let service = WorkloadServiceAccess::Loopback(loopback_endpoint(port));
            let registry = EngineIntegrationRegistry::local_engines();
            let (read, evidence) =
                read_context_report_with_evidence(&registry, snapshot, &service, &NoOutput).await;
            if let Some(total) = total {
                let StartedContextRead::Started {
                    context: Some(context),
                    engine_figures,
                } = read
                else {
                    panic!("expected a started context, got {read:?}");
                };
                assert_eq!(context.total_context_tokens, Some(total));
                assert_eq!(context.context_tokens_per_request, Some(32_768));
                let evidence = evidence.expect("context evidence");
                assert_eq!(evidence.total_context_tokens, Some(total));
                assert_eq!(evidence.total_source(), ContextValueSource::Derived);
                assert_eq!(evidence.context_tokens_per_request, Some(32_768));
                assert_eq!(
                    evidence.per_request_source(),
                    ContextValueSource::EngineReported
                );
                assert_eq!(
                    engine_figures,
                    Some(EngineFigures::Basalt(BasaltFigures {
                        serving_slots: Some(AppliedUnsigned {
                            value: Some(serving),
                            source: EngineFactSource::EngineStatus.into(),
                        }),
                        ..BasaltFigures::default()
                    })),
                );

                let optional_figures = registry
                    .reported_figures(snapshot, &service)
                    .expect("dense metrics reader")
                    .await;
                assert_eq!(
                    optional_figures,
                    Some(EngineFigures::Basalt(BasaltFigures {
                        conversation_cache_bytes: Some(AppliedUnsigned {
                            value: Some(480),
                            source: EngineFactSource::EngineMetric.into(),
                        }),
                        ..BasaltFigures::default()
                    })),
                );
            } else {
                assert!(matches!(read, StartedContextRead::Pending(_)));
                assert_eq!(evidence, None);
            }
        }
    }

    #[tokio::test]
    async fn ready_requires_a_finished_load_under_the_exact_served_model_id() {
        assert_eq!(
            health_readiness(200, LOADED, "qwen4-35b-a3b").await,
            EngineReadiness::Ready {
                served_model_id: "qwen4-35b-a3b".to_owned()
            }
        );
        assert_eq!(
            health_readiness(200, LOADED, "qwen4-35b").await,
            EngineReadiness::Loading
        );
    }

    #[tokio::test]
    async fn a_load_under_way_and_a_registering_server_are_loading() {
        for (status, body) in [(200, LOADING), (503, STARTING)] {
            assert_eq!(
                health_readiness(status, body, "qwen4-35b-a3b").await,
                EngineReadiness::Loading,
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn an_engine_neither_loaded_nor_loading_has_stopped() {
        assert_eq!(
            health_readiness(200, STOPPED, "qwen4-35b-a3b").await,
            EngineReadiness::Stopped
        );
        // Another model's answer says nothing about the served one.
        assert_eq!(
            health_readiness(200, STOPPED, "qwen4-35b").await,
            EngineReadiness::Loading
        );
    }

    #[tokio::test]
    async fn an_engine_unloaded_by_a_swap_between_models_is_loading() {
        let swapping = STOPPED.replace(
            r#""swap": null"#,
            r#""swap": {"from": "qwen4-35b-a3b", "to": "other", "phase": "unload", "elapsed_s": 1.5, "waiting": 1}"#,
        );

        assert_eq!(
            health_readiness(200, &swapping, "qwen4-35b-a3b").await,
            EngineReadiness::Loading
        );
    }

    #[tokio::test]
    async fn refused_connection_while_starting_is_loading() {
        let reserved = dotcore_domain::test_support::ports::reserve_port();

        assert_eq!(
            readiness(&loopback_endpoint(reserved.port()), "qwen4-35b-a3b")
                .await
                .expect("probe"),
            EngineReadiness::Loading
        );
    }

    #[tokio::test]
    async fn unexpected_health_body_is_retried() {
        let port = serve(&[("/health", 200, r#"{"status": "ok"}"#)]).await;

        let error = readiness(&loopback_endpoint(port), "qwen4-35b-a3b")
            .await
            .expect_err("unexpected body");

        assert_eq!(
            error.to_string(),
            "engine readiness probe failed: Basalt /health returned an unexpected body"
        );
    }

    #[tokio::test]
    async fn started_context_is_the_context_per_request_and_the_elastic_pool_total() {
        // A request for its figures would wait on the stalled answer; none is made.
        let (port, stalled) =
            serve_then_stall(&[("/health", 200, LOADED), ("/v1/status", 200, STATUS)]).await;

        assert_eq!(
            started_context(
                loopback_endpoint(port),
                "qwen4-35b-a3b",
                ContextPool::Elastic
            )
            .await
            .expect("started context"),
            ReportedContext {
                total_context_tokens: Some(540_672),
                context_tokens_per_request: Some(262_144),
                engine_figures: None,
            }
        );
        assert_eq!(stalled.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_dense_pool_waits_for_valid_started_context() {
        for (from, to) in [
            (r#""serving": 4"#, r#""serving": 0"#),
            (r#""native": 262144"#, r#""native": 0"#),
            (r#""native": 262144"#, r#""native": 18446744073709551615"#),
            (r#""loaded": true"#, r#""loaded": false"#),
            (r#""loading": false"#, r#""loading": true"#),
            (r#""model": "qwen4-35b-a3b""#, r#""model": "other""#),
        ] {
            let port = serve(&[("/v1/status", 200, &STATUS.replace(from, to))]).await;

            let report = started_context(
                loopback_endpoint(port),
                "qwen4-35b-a3b",
                ContextPool::Dense { full_floor: true },
            )
            .await;
            assert!(
                matches!(report, Err(StartedContextReadError::Required(_))),
                "{to}"
            );
        }
    }

    #[tokio::test]
    async fn a_reported_zero_pool_still_reaches_the_default_releases_capacity_check() {
        let status = STATUS.replace(
            r#""elastic_kv_ceiling": 540672"#,
            r#""elastic_kv_ceiling": 0"#,
        );
        let port = serve(&[("/health", 200, LOADED), ("/v1/status", 200, &status)]).await;
        let report = started_context(
            loopback_endpoint(port),
            "qwen4-35b-a3b",
            ContextPool::Elastic,
        )
        .await
        .expect("reported total");
        assert_eq!(report.total_context_tokens, Some(0));
    }

    #[tokio::test]
    async fn an_unreported_total_is_required_and_read_again() {
        let port = serve(&[
            ("/health", 200, LOADED),
            (
                "/v1/status",
                200,
                &STATUS.replace(
                    r#""elastic_kv_ceiling": 540672"#,
                    r#""elastic_kv_ceiling": null"#,
                ),
            ),
        ])
        .await;
        let error = started_context(
            loopback_endpoint(port),
            "qwen4-35b-a3b",
            ContextPool::Elastic,
        )
        .await
        .expect_err("no elastic pool total");
        assert!(matches!(error, StartedContextReadError::Required(_)));
        assert_eq!(
            diagnostic_chain(&error),
            "engine started context is unavailable and the engine needs it to serve: Basalt \
             /v1/status reports no elastic context pool yet"
        );

        let port = serve(&[("/health", 200, LOADED), ("/v1/status", 503, "{}")]).await;
        let error = started_context(
            loopback_endpoint(port),
            "qwen4-35b-a3b",
            ContextPool::Elastic,
        )
        .await
        .expect_err("a failing status read");
        assert_eq!(
            diagnostic_chain(&error),
            "engine started context is unavailable and the engine needs it to serve: Basalt \
             /v1/status answered 503 Service Unavailable"
        );

        let port = serve(&[("/health", 200, LOADED), ("/v1/status", 200, "{}")]).await;
        let error = started_context(
            loopback_endpoint(port),
            "qwen4-35b-a3b",
            ContextPool::Elastic,
        )
        .await
        .expect_err("a status answer without context");
        assert_eq!(
            diagnostic_chain(&error),
            "engine started context is unavailable and the engine needs it to serve: Basalt \
             /v1/status returned no started context: missing field `context` at line 1 column 2"
        );

        let reserved = dotcore_domain::test_support::ports::reserve_port();
        let error = started_context(
            loopback_endpoint(reserved.port()),
            "qwen4-35b-a3b",
            ContextPool::Elastic,
        )
        .await
        .expect_err("a refused health read");
        assert_eq!(
            diagnostic_chain(&error),
            "engine started context is unavailable and the engine needs it to serve: Basalt \
             /health did not answer"
        );
    }

    #[tokio::test]
    async fn a_bounded_pool_reports_only_the_context_per_request_and_reads_the_expert_cache() {
        let asked = ExpertCache {
            slots: 10_240,
            slot_bytes: 1_769_728,
        };
        let started = BasaltFigures {
            expert_slots: Some(10_240),
            expert_cache_bytes: Some(17_282 * MIB),
            elastic_memory: Some(true),
            ..BasaltFigures::default()
        };
        for (metrics_status, metrics, figures) in [
            (200, METRICS, Some(started)),
            (503, "{}", None),
            (200, "{}", None),
            (200, r#"{"engine": {"model": "qwen4-35b-a3b"}}"#, None),
        ] {
            let port = serve(&[
                ("/health", 200, LOADED),
                ("/metrics", metrics_status, metrics),
            ])
            .await;

            assert_eq!(
                started_context(
                    loopback_endpoint(port),
                    "qwen4-35b-a3b",
                    ContextPool::Bounded(asked)
                )
                .await
                .expect("started context"),
                ReportedContext {
                    total_context_tokens: None,
                    context_tokens_per_request: Some(262_144),
                    engine_figures: figures.map(EngineFigures::Basalt),
                },
                "{metrics_status} {metrics}"
            );
        }
    }

    #[tokio::test]
    async fn the_figures_read_after_ready_are_the_expert_cache_the_engine_picked() {
        // A dense family's engine reports slots but no cache size, and an unknown elastic value.
        let partial =
            r#"{"engine": {"model": "qwen4-35b-a3b", "expert_slots": 2048, "vram_elastic": "on"}}"#;
        for (status, metrics, figures) in [
            (
                200,
                METRICS,
                Some(BasaltFigures {
                    expert_slots: Some(10_240),
                    expert_cache_bytes: Some(17_282 * MIB),
                    elastic_memory: Some(true),
                    ..BasaltFigures::default()
                }),
            ),
            (
                200,
                partial,
                Some(BasaltFigures {
                    expert_slots: Some(2_048),
                    ..BasaltFigures::default()
                }),
            ),
            (200, r#"{"engine": {"model": "qwen4-35b-a3b"}}"#, None),
            (503, "{}", None),
        ] {
            let port = serve(&[("/metrics", status, metrics)]).await;

            assert_eq!(
                started_figures(loopback_endpoint(port), "qwen4-35b-a3b".to_owned()).await,
                figures.map(EngineFigures::Basalt),
                "{status} {metrics}"
            );
        }
    }

    #[tokio::test]
    async fn dense_cache_occupancy_requires_a_reported_byte_count_for_this_model() {
        for (conversation, model, state, bytes) in [
            (r#"{"cache_mib":0}"#, "fixture", "idle", None),
            (r#"{"cache_mib":32,"parked":0}"#, "fixture", "idle", None),
            (r#"{"bytes":0}"#, "fixture", "idle", Some(0)),
            (r#"{"bytes":123456}"#, "fixture", "idle", Some(123_456)),
            (r#"{"bytes":123456}"#, "another-model", "idle", None),
            (r#"{"bytes":123456}"#, "fixture", "loading", None),
            (r#"{"bytes":123456}"#, "fixture", "generating", None),
            (r#"{"bytes":-1}"#, "fixture", "idle", None),
            (r#"{"bytes":"123456"}"#, "fixture", "idle", None),
            (r#"{"bytes":0,"bytes":123456}"#, "fixture", "idle", None),
        ] {
            let body = format!(
                r#"{{"engine":{{"model":"{model}"}},"live":{{"state":"{state}"}},"conversation":{conversation}}}"#,
            );
            let port = serve(&[("/metrics", 200, &body)]).await;

            assert_eq!(
                dense_figures(loopback_endpoint(port), "fixture".to_owned()).await,
                bytes.map(|value| EngineFigures::Basalt(BasaltFigures {
                    conversation_cache_bytes: Some(AppliedUnsigned {
                        value: Some(value),
                        source: EngineFactSource::EngineMetric.into(),
                    }),
                    ..BasaltFigures::default()
                })),
            );
        }
    }

    #[test]
    fn only_a_wrong_slot_size_makes_the_expert_cache_differ() {
        let asked = ExpertCache {
            slots: 10_240,
            slot_bytes: 1_769_728,
        };
        let started = |expert_slots, expert_cache_mib| EngineFacts {
            expert_slots,
            expert_cache_mib,
        };

        // 10,240 slots of 1,769,728 bytes take 17,282.5 MiB.
        assert_eq!(asked.mib(), 17_282);
        assert!(!differs(asked, &started(10_240, 17_282)));
        // A budget above the pack's experts holds fewer slots.
        assert!(!differs(asked, &started(4_096, 6_913)));
        // Slots of 1,769,488 bytes: as many slots in less memory.
        assert!(differs(asked, &started(10_240, 17_280)));
        // Smaller slots fit more of them in the budget.
        assert!(differs(asked, &started(10_241, 17_284)));
    }

    /// The readiness Basalt's `/health` answer of `status` and `body` gives for `served_model_id`.
    async fn health_readiness(status: u16, body: &str, served_model_id: &str) -> EngineReadiness {
        let port = serve(&[("/health", status, body)]).await;
        readiness(&loopback_endpoint(port), served_model_id)
            .await
            .expect("probe")
    }

    struct NoOutput;

    impl StartupOutput for NoOutput {
        fn read_page<'a>(
            &'a self,
            _query: RuntimeLogQuery,
        ) -> InferenceFuture<'a, anyhow::Result<RuntimeLogHistory>> {
            panic!("Basalt reports context over HTTP")
        }
    }

    /// Serves `responses` like [`serve`], then accepts every later request and never answers it,
    /// counting them.
    async fn serve_then_stall(responses: &[(&'static str, u16, &str)]) -> (u16, Arc<AtomicUsize>) {
        let stalled = Arc::new(AtomicUsize::new(0));
        (
            serve_on(responses, Some(Arc::clone(&stalled))).await,
            stalled,
        )
    }

    /// Serves one response per connection, in order, each to a GET of its path.
    async fn serve(responses: &[(&'static str, u16, &str)]) -> u16 {
        serve_on(responses, None).await
    }

    /// Serves `responses` in order, then either closes or, given `stalled`, holds every later
    /// connection unanswered and counts it there.
    async fn serve_on(
        responses: &[(&'static str, u16, &str)],
        stalled: Option<Arc<AtomicUsize>>,
    ) -> u16 {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("loopback listener");
        let port = listener.local_addr().expect("listener address").port();
        let responses = responses
            .iter()
            .map(|(path, status, body)| {
                (
                    *path,
                    format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                )
            })
            .collect::<Vec<_>>();
        tokio::spawn(async move {
            for (path, response) in responses {
                let (mut stream, _) = listener.accept().await.expect("probe connection");
                let mut request = Vec::new();
                let mut buffer = [0_u8; 256];
                while !request.ends_with(b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).await.expect("request bytes");
                    assert_ne!(read, 0, "request ended before its headers");
                    request.extend_from_slice(&buffer[..read]);
                }
                assert!(request.starts_with(format!("GET {path} HTTP/1.1\r\n").as_bytes()));
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("response");
            }
            let Some(stalled) = stalled else {
                return;
            };
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                stalled.fetch_add(1, Ordering::SeqCst);
                held.push(stream);
            }
        });
        port
    }
}
