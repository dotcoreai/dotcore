//! Watches one Basalt service and reads the context it can serve.
//!
//! The server can be listening before the engine loads or after it stops. Readiness checks that
//! the requested model is loaded. The context read then reports what the engine actually holds.

use std::time::Duration;

use dotcore_domain::real_time;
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

/// Reads the engine's started context and, for a bounded expert pool, also checks the expert cache.
pub(super) async fn started_context(
    endpoint: LoopbackEndpoint,
    model_id: &str,
    pool: ContextPool,
) -> Result<ReportedContext, StartedContextReadError> {
    let (per_request, total) = match pool {
        ContextPool::Dense { full_floor } => {
            let status = read_json::<DenseStatus>(&endpoint, "/v1/status").await?;
            if status.health.model != model_id || !status.health.loaded || status.health.loading {
                return Err(StartedContextReadError::Required(anyhow::anyhow!(
                    "Basalt /v1/status does not report the loaded model {model_id} yet"
                )));
            }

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
            (per_request, Some(total))
        }
        ContextPool::Elastic => {
            let health = read_json::<HealthContext>(&endpoint, "/health").await?;
            let status = read_json::<Status>(&endpoint, "/v1/status").await?;
            let total = status.context.elastic_kv_ceiling.ok_or_else(|| {
                StartedContextReadError::Required(anyhow::anyhow!(
                    "Basalt /v1/status reports no elastic context pool yet"
                ))
            })?;
            (health.max_context, Some(total))
        }
        ContextPool::Bounded(asked) => {
            let health = read_json::<HealthContext>(&endpoint, "/health").await?;
            check_expert_cache(&endpoint, model_id, asked).await;
            (health.max_context, None)
        }
    };
    Ok(ReportedContext {
        total_context_tokens: total,
        context_tokens_per_request: Some(per_request),
    })
}

/// Logs an expert cache that differs from the one asked for: more slots than asked, or slots of
/// another size, mean the configuration's slot size is wrong for its pack. Fewer slots only mean
/// the budget holds more than the pack's experts. Advice only: an unreadable answer is skipped.
async fn check_expert_cache(endpoint: &LoopbackEndpoint, model_id: &str, asked: ExpertCache) {
    let started = match read_json::<Metrics>(endpoint, "/metrics").await {
        Ok(metrics) => metrics.engine,
        Err(error) => {
            debug!(
                model_id,
                error = %format!("{error:#}"),
                "Basalt expert cache could not be read; it is not checked"
            );
            return;
        }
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

/// The part of Basalt's `/metrics` answer that holds the engine's own facts.
#[derive(Deserialize)]
struct Metrics {
    engine: EngineFacts,
}

/// The expert cache the engine reported when it started: its slots and the whole MiB they take.
#[derive(Deserialize)]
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
struct DenseStatus {
    #[serde(flatten)]
    health: Health,
    context: DenseContext,
    concurrency: ServingConcurrency,
}

#[derive(Deserialize)]
struct DenseContext {
    native: u64,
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

/// Fetches one of Basalt's JSON answers for the started context; every failure is required and
/// read again.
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
    use dotcore_domain::diagnostic::diagnostic_chain;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::model::engine::test_support::loopback_endpoint;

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
    async fn dense_started_context_uses_the_serving_slots_and_the_launch_guarantee() {
        use dotcore_catalog::shared_parameters::{
            CONTEXT_PER_REQUEST_PARAMETER_ID, PARALLEL_REQUESTS_PARAMETER_ID,
        };
        use dotcore_proto::dotcore::{
            engine::v1::resolved_engine_model_state::State,
            model::v1::model_deployment_snapshot::Source,
        };
        use dotcore_runtime::{RuntimeLogHistory, RuntimeLogQuery};

        use super::super::Basalt;
        use crate::{
            inference::memory_mode::MemoryMode,
            model::engine::{
                definition::EngineDefinition,
                started_context::StartupOutput,
                test_support::basalt::{local_model_snapshot, parameter_values},
            },
        };

        struct NoOutput;
        impl StartupOutput for NoOutput {
            fn read_page<'a>(
                &'a self,
                _query: RuntimeLogQuery,
            ) -> InferenceFuture<'a, anyhow::Result<RuntimeLogHistory>> {
                panic!("Basalt reports context over HTTP")
            }
        }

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
            let port = serve(&[("/v1/status", 200, &status)]).await;

            let report = Basalt
                .started_context(loopback_endpoint(port), snapshot, &NoOutput)
                .await;
            if let Some(total) = total {
                assert_eq!(
                    report.expect("started context"),
                    ReportedContext {
                        total_context_tokens: Some(total),
                        context_tokens_per_request: Some(32_768),
                    }
                );
            } else {
                assert!(matches!(report, Err(StartedContextReadError::Required(_))));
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
        let port = serve(&[("/health", 200, LOADED), ("/v1/status", 200, STATUS)]).await;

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
            }
        );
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
        for (metrics_status, metrics) in [(200, METRICS), (503, "{}"), (200, "{}")] {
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
                },
                "{metrics_status} {metrics}"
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

    /// Serves one response per connection, in order, each to a GET of its path.
    async fn serve(responses: &[(&'static str, u16, &str)]) -> u16 {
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
        });
        port
    }
}
