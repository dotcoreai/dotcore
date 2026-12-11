//! Bounded readiness probing and started context reading for a Strata service on its loopback
//! endpoint.
//!
//! Strata is ready when `/health` answers 200, reports its model loaded, and names the exact
//! served model id. While the model loads, the server refuses connections, which counts as still
//! loading, and a failed start exits the process and surfaces as a workload exit instead. After a
//! load, its health reports the model unloaded for an engine that ended, one unloaded on purpose
//! and one a request is starting again, with nothing to tell them apart, and the next request
//! starts the engine again. So that answer is not reported stopped either; it counts as still
//! loading. An engine that fits less context in memory than asked starts anyway and reports the
//! context per request it fit in the same answer, which Strata needs read before it serves. The
//! Inkling engine over-promises the context it fits, so where it chose the context itself the read
//! keeps only a safe share of it.

use std::time::Duration;

use dotcore_domain::real_time;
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

// CHECK(strata 0.2.23, the pinned Strata release): the full GPU hardware check measures the share
// a request fills there -> set the factor from that measurement, and drop it once the Inkling
// engine reports a context its growing cache can hold.
/// Share, in percent, of the context per request the Inkling engine reports that a request can
/// really fill. Its start check plans the KV cache against free memory, but the cache grows later
/// and runs out sooner: on Strata 0.2.21, Inkling-2-Mini SQ-20 at one request on an RTX 5090 was
/// accepted at 317,504 tokens and ran out of KV cache growing near 237,568, 74.8% of it.
const INKLING_SAFE_CONTEXT_PERCENT: u64 = 74;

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
        probe::probe_readiness(
            cancellation,
            &self.served_model_id,
            is_ready(&self.endpoint, &self.served_model_id),
        )
    }
}

/// Reads the context per request a ready Strata reports it fit, from its `/health` answer. When the
/// Inkling engine chose the context itself, `inkling_chose` keeps only the share a request can
/// fill.
pub(super) async fn started_context(
    endpoint: LoopbackEndpoint,
    inkling_chose: bool,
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
    let context_per_request = if inkling_chose {
        health.max_context * INKLING_SAFE_CONTEXT_PERCENT / 100
    } else {
        health.max_context
    };
    Ok(ReportedContext {
        total_context_tokens: None,
        context_tokens_per_request: Some(context_per_request),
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
    max_context: u64,
}

/// Evaluates Strata's health from an assigned runtime endpoint.
async fn is_ready(
    endpoint: &LoopbackEndpoint,
    served_model_id: &str,
) -> Result<bool, EngineProbeError> {
    // A refused, reset or stalled exchange is a server still loading or restarting; a start that
    // fails ends the workload, which the controller observes on its own.
    let Some((status, body)) = health(endpoint).await.map_err(probe::unexpected)? else {
        return Ok(false);
    };
    if status != reqwest::StatusCode::OK {
        return Ok(false);
    }
    let health = serde_json::from_slice::<Health>(&body).map_err(|error| {
        probe::unexpected(
            anyhow::Error::new(error).context("Strata /health returned an unexpected body"),
        )
    })?;
    Ok(health.loaded && health.model == served_model_id)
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

    const LOADED: &str = r#"{"status": "ok", "max_context": 32768, "model": "qwen3-6-35b-a3b", "images": false, "api_key": false, "image_generation": false, "loaded": true, "service": "strata"}"#;

    #[tokio::test]
    async fn ready_requires_a_loaded_model_under_the_exact_served_model_id() {
        let port = serve(200, LOADED).await;
        assert!(
            is_ready(&loopback_endpoint(port), "qwen3-6-35b-a3b")
                .await
                .expect("probe")
        );

        let port = serve(200, LOADED).await;
        assert!(
            !is_ready(&loopback_endpoint(port), "qwen3-6-35b")
                .await
                .expect("probe")
        );
    }

    #[tokio::test]
    async fn unloaded_model_and_failing_health_are_not_ready() {
        let port = serve(
            200,
            &LOADED.replace(r#""loaded": true"#, r#""loaded": false"#),
        )
        .await;
        assert!(
            !is_ready(&loopback_endpoint(port), "qwen3-6-35b-a3b")
                .await
                .expect("probe")
        );

        let port = serve(503, "{}").await;
        assert!(
            !is_ready(&loopback_endpoint(port), "qwen3-6-35b-a3b")
                .await
                .expect("probe")
        );
    }

    #[tokio::test]
    async fn started_context_is_the_context_per_request_health_reports() {
        let port = serve(200, LOADED).await;

        assert_eq!(
            started_context(loopback_endpoint(port), false)
                .await
                .expect("started context"),
            ReportedContext {
                total_context_tokens: None,
                context_tokens_per_request: Some(32_768),
            }
        );
    }

    #[tokio::test]
    async fn an_inkling_context_the_engine_chose_keeps_the_share_a_request_can_fill() {
        let port = serve(200, &LOADED.replace("32768", "317504")).await;

        assert_eq!(
            started_context(loopback_endpoint(port), true)
                .await
                .expect("started context"),
            ReportedContext {
                total_context_tokens: None,
                context_tokens_per_request: Some(234_952),
            }
        );
    }

    #[tokio::test]
    async fn an_unreadable_started_context_is_required_and_read_again() {
        let port = serve(200, r#"{"status": "ok", "loaded": true}"#).await;
        let error = started_context(loopback_endpoint(port), false)
            .await
            .expect_err("a health answer without a context per request");
        assert!(matches!(error, StartedContextReadError::Required(_)));
        assert_eq!(
            diagnostic_chain(&error),
            "engine started context is unavailable and the engine needs it to serve: Strata \
             /health returned no context per request: missing field `max_context` at line 1 \
             column 32"
        );

        let reserved = dotcore_domain::test_support::ports::reserve_port();
        let error = started_context(loopback_endpoint(reserved.port()), false)
            .await
            .expect_err("a refused health read");
        assert_eq!(
            diagnostic_chain(&error),
            "engine started context is unavailable and the engine needs it to serve: Strata \
             /health did not answer"
        );
    }

    #[tokio::test]
    async fn refused_connection_while_loading_is_not_ready() {
        let reserved = dotcore_domain::test_support::ports::reserve_port();

        assert!(
            !is_ready(&loopback_endpoint(reserved.port()), "qwen3-6-35b-a3b")
                .await
                .expect("probe")
        );
    }

    #[tokio::test]
    async fn unexpected_health_body_is_retried() {
        let port = serve(200, r#"{"status": "ok"}"#).await;

        let error = is_ready(&loopback_endpoint(port), "qwen3-6-35b-a3b")
            .await
            .expect_err("unexpected body");

        assert_eq!(
            error.to_string(),
            "engine readiness probe failed: Strata /health returned an unexpected body"
        );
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
