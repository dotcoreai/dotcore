//! Bounded readiness and started context for a Strata service on its loopback endpoint.
//!
//! Dotcore starts Strata eagerly, so it accepts connections only after the model has loaded.
//! If a health response names the expected model but reports it unloaded, the engine child
//! stopped while the service stayed up. Only a loaded model supplies the actual context per
//! request that Dotcore checks before serving and records as the engine's launch figures.

use std::time::Duration;

use dotcore_domain::real_time;
use dotcore_proto::dotcore::telemetry::record::v1::{StrataFigures, startup::EngineFigures};
use dotcore_runtime::LoopbackEndpoint;
use serde::Deserialize;

use crate::{
    inference::{
        EngineProbeError, EngineReadiness, EngineReadinessProbe, InferenceCancellation,
        InferenceFuture, ReportedContext, StartedContextReadError,
    },
    model::engine::probe,
};

/// A loaded Strata answers its health on loopback in milliseconds. The controller probes
/// deployments one after another in each reconcile pass, so this bounds how long a pass waits on
/// a stalled one; a slow answer only defers readiness to a later pass.
const READINESS_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Probes one Strata service on its loopback endpoint for readiness under its served model id.
pub(super) struct StrataReadinessProbe {
    endpoint: LoopbackEndpoint,
    served_model_id: String,
}

impl StrataReadinessProbe {
    pub(super) fn new(endpoint: LoopbackEndpoint, served_model_id: String) -> Self {
        Self {
            endpoint,
            served_model_id,
        }
    }
}

impl EngineReadinessProbe for StrataReadinessProbe {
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

/// Reads the context per request reported by a loaded Strata model's health response.
pub(super) async fn started_context(
    endpoint: LoopbackEndpoint,
    served_model_id: &str,
) -> Result<ReportedContext, StartedContextReadError> {
    let body = match health(&endpoint).await {
        Ok(Some((reqwest::StatusCode::OK, body))) => body,
        Ok(Some((status, _))) => {
            return Err(StartedContextReadError::Required(anyhow::anyhow!(
                "Strata /health answered {status}"
            )));
        }
        Ok(None) => {
            return Err(StartedContextReadError::Required(anyhow::anyhow!(
                "Strata /health did not answer"
            )));
        }
        Err(error) => return Err(StartedContextReadError::Required(error)),
    };
    let health = serde_json::from_slice::<HealthContext>(&body).map_err(|error| {
        StartedContextReadError::Required(
            anyhow::Error::new(error).context("Strata /health returned no context per request"),
        )
    })?;
    if !health.status.loaded || health.status.model != served_model_id {
        return Err(StartedContextReadError::Required(anyhow::anyhow!(
            "Strata /health did not report {served_model_id:?} loaded"
        )));
    }
    Ok(ReportedContext {
        total_context_tokens: None,
        context_tokens_per_request: Some(health.max_context),
        engine_figures: (health.max_context > 0).then_some(EngineFigures::Strata(StrataFigures {
            reported_maximum_context_tokens: Some(health.max_context),
            // The Glimmer health report does not expose runtime chunks or physical page layout.
            ..StrataFigures::default()
        })),
    })
}

/// The fields of Strata's `/health` answer that readiness reads.
#[derive(Deserialize)]
struct Health {
    loaded: bool,
    model: String,
}

/// The context per request Strata's `/health` answer reports.
#[derive(Deserialize)]
struct HealthContext {
    #[serde(flatten)]
    status: Health,
    max_context: u64,
}

/// Evaluates Strata's health from an assigned runtime endpoint.
async fn readiness(
    endpoint: &LoopbackEndpoint,
    served_model_id: &str,
) -> Result<EngineReadiness, EngineProbeError> {
    // The eager server binds after the engine is ready. Before that, the connection is refused;
    // a failed start exits the workload, which the controller observes separately.
    let Some((status, body)) = health(endpoint).await.map_err(probe::unexpected)? else {
        return Ok(EngineReadiness::Loading);
    };
    if status != reqwest::StatusCode::OK {
        return Ok(EngineReadiness::Loading);
    }
    let health = serde_json::from_slice::<Health>(&body).map_err(|error| {
        probe::unexpected(
            anyhow::Error::new(error).context("Strata /health returned an unexpected body"),
        )
    })?;
    Ok(if health.model != served_model_id {
        EngineReadiness::Loading
    } else if health.loaded {
        EngineReadiness::Ready {
            served_model_id: health.model,
        }
    } else {
        EngineReadiness::Stopped
    })
}

/// Fetches Strata's `/health` answer; none when the exchange is refused, reset or stalls.
async fn health(
    endpoint: &LoopbackEndpoint,
) -> anyhow::Result<Option<(reqwest::StatusCode, Vec<u8>)>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|error| anyhow::Error::new(error).context("Strata readiness client failed"))?;
    let request = async {
        let response = client
            .get(format!("http://127.0.0.1:{}/health", endpoint.host_port))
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

    const MODEL: &str = "qwen3-6-35b-a3b";
    const LOADED: &str = r#"{"status": "ok", "max_context": 32768, "model": "qwen3-6-35b-a3b", "images": false, "api_key": false, "image_generation": false, "loaded": true, "service": "strata"}"#;
    const UNLOADED: &str = r#"{"status": "ok", "max_context": 32768, "model": "qwen3-6-35b-a3b", "images": false, "api_key": false, "image_generation": false, "loaded": false, "service": "strata"}"#;

    #[tokio::test]
    async fn ready_requires_a_loaded_model_under_the_exact_served_model_id() {
        let port = serve(200, LOADED).await;
        assert_eq!(
            probe_model(port, MODEL).await.expect("probe"),
            EngineReadiness::Ready {
                served_model_id: MODEL.to_owned(),
            }
        );

        let port = serve(200, LOADED).await;
        assert_eq!(
            probe_model(port, "qwen3-6-35b").await.expect("probe"),
            EngineReadiness::Loading
        );
    }

    #[tokio::test]
    async fn a_matching_eager_server_without_a_live_model_has_stopped() {
        let port = serve(200, UNLOADED).await;
        assert_eq!(
            probe_model(port, MODEL).await.expect("probe"),
            EngineReadiness::Stopped
        );

        let port = serve(200, UNLOADED).await;
        assert_eq!(
            probe_model(port, "qwen3-6-35b").await.expect("probe"),
            EngineReadiness::Loading
        );
    }

    #[tokio::test]
    async fn unavailable_health_while_starting_is_loading() {
        let reserved = dotcore_domain::test_support::ports::reserve_port();
        assert_eq!(
            probe_model(reserved.port(), MODEL).await.expect("probe"),
            EngineReadiness::Loading
        );

        let port = serve(503, UNLOADED).await;
        assert_eq!(
            probe_model(port, MODEL).await.expect("probe"),
            EngineReadiness::Loading
        );
    }

    #[tokio::test]
    async fn started_context_is_the_context_per_request_health_reports() {
        let port = serve(200, LOADED).await;

        assert_eq!(
            started_context(loopback_endpoint(port), MODEL)
                .await
                .expect("started context"),
            ReportedContext {
                total_context_tokens: None,
                context_tokens_per_request: Some(32_768),
                engine_figures: Some(EngineFigures::Strata(StrataFigures {
                    reported_maximum_context_tokens: Some(32_768),
                    ..StrataFigures::default()
                })),
            }
        );
    }

    #[tokio::test]
    async fn health_with_a_zero_context_preserves_the_serving_report_without_telemetry_figures() {
        let port = serve(200, &LOADED.replace("32768", "0")).await;
        assert_eq!(
            started_context(loopback_endpoint(port), MODEL)
                .await
                .expect("started context"),
            ReportedContext {
                context_tokens_per_request: Some(0),
                ..ReportedContext::default()
            }
        );
    }

    #[tokio::test]
    async fn an_unreadable_started_context_is_required_and_read_again() {
        let port = serve(200, &LOADED.replace(r#""max_context": 32768, "#, "")).await;
        let error = started_context(loopback_endpoint(port), MODEL)
            .await
            .expect_err("a health answer without a context per request");
        assert!(matches!(error, StartedContextReadError::Required(_)));
        assert_eq!(
            diagnostic_chain(&error),
            "engine started context is unavailable and the engine needs it to serve: Strata \
             /health returned no context per request: missing field `max_context` at line 1 \
             column 143"
        );

        let reserved = dotcore_domain::test_support::ports::reserve_port();
        let error = started_context(loopback_endpoint(reserved.port()), MODEL)
            .await
            .expect_err("a refused health read");
        assert_eq!(
            diagnostic_chain(&error),
            "engine started context is unavailable and the engine needs it to serve: Strata \
             /health did not answer"
        );
    }

    #[tokio::test]
    async fn an_unloaded_child_cannot_supply_started_context() {
        let port = serve(200, UNLOADED).await;
        let error = started_context(loopback_endpoint(port), MODEL)
            .await
            .expect_err("the dead child left a stale context in health");
        assert!(matches!(error, StartedContextReadError::Required(_)));
    }

    #[tokio::test]
    async fn a_loaded_model_under_a_different_id_cannot_supply_started_context() {
        let port = serve(200, LOADED).await;
        let error = started_context(loopback_endpoint(port), "another-model")
            .await
            .expect_err("health reports a context for a different model");
        assert!(matches!(error, StartedContextReadError::Required(_)));
    }

    #[tokio::test]
    async fn unexpected_health_body_is_retried() {
        let port = serve(200, r#"{"status": "ok"}"#).await;

        let error = probe_model(port, MODEL).await.expect_err("unexpected body");

        assert_eq!(
            error.to_string(),
            "engine readiness probe failed: Strata /health returned an unexpected body"
        );
    }

    async fn probe_model(port: u16, model: &str) -> Result<EngineReadiness, EngineProbeError> {
        let (_, cancellation) = crate::inference::inference_cancellation();
        StrataReadinessProbe::new(loopback_endpoint(port), model.to_owned())
            .probe(cancellation)
            .await
    }

    /// Serves one response to the first connection.
    async fn serve(status: u16, body: &str) -> u16 {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("loopback listener");
        let port = listener.local_addr().expect("listener address").port();
        let response = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("probe connection");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 256];
            while !request.ends_with(b"\r\n\r\n") {
                let read = stream.read(&mut buffer).await.expect("request bytes");
                assert_ne!(read, 0, "request ended before its headers");
                request.extend_from_slice(&buffer[..read]);
            }
            assert!(request.starts_with(b"GET /health HTTP/1.1\r\n"));
            stream
                .write_all(response.as_bytes())
                .await
                .expect("response");
        });
        port
    }
}
