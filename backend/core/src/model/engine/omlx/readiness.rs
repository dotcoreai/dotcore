//! Bounded readiness probing for an oMLX service on its loopback endpoint.
//!
//! oMLX is ready when `/health` answers 200 as healthy, which it does once its pinned model has
//! loaded, and `/v1/models` lists the exact served model id. Until the server listens the
//! connection is refused, and while the model loads health answers 503; both count as still
//! loading, and a failed start exits the process and surfaces as a workload exit instead. Once
//! ready, the same listing reports the context oMLX caps each request at.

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

/// A loaded oMLX answers on loopback in milliseconds. The controller probes deployments one after
/// another in each reconcile pass, so this bounds how long a pass waits on a stalled one; a slow
/// answer only defers readiness to a later pass.
const READINESS_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Health status oMLX reports once its pinned model has loaded.
const HEALTHY_STATUS: &str = "healthy";

/// Probes one oMLX service on its loopback endpoint for readiness under its served model id.
pub(super) struct OmlxReadinessProbe {
    endpoint: LoopbackEndpoint,
    served_model_id: String,
}

impl OmlxReadinessProbe {
    pub(super) fn new(endpoint: LoopbackEndpoint, served_model_id: String) -> Self {
        Self {
            endpoint,
            served_model_id,
        }
    }
}

impl EngineReadinessProbe for OmlxReadinessProbe {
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

/// Reads the context per request oMLX caps each request of the served model at, from its model
/// listing. oMLX reports no total; its request shares give one. An unreadable listing leaves the
/// deployment serving without a started context: the launcher always sets the cap, so oMLX never
/// starts below the deployment's.
pub(super) async fn started_context(
    endpoint: LoopbackEndpoint,
    served_model_id: &str,
) -> Result<ReportedContext, StartedContextReadError> {
    let per_request = served_context_per_request(&endpoint, served_model_id)
        .await
        .map_err(StartedContextReadError::Unavailable)?;
    Ok(ReportedContext {
        total_context_tokens: None,
        context_tokens_per_request: Some(per_request),
        engine_figures: None,
    })
}

/// The field of oMLX's `/health` answer that readiness reads.
#[derive(Deserialize)]
struct Health {
    status: String,
}

/// The fields of oMLX's `/v1/models` answer that readiness and the started context read.
#[derive(Deserialize)]
struct Models {
    data: Vec<ListedModel>,
}

#[derive(Deserialize)]
struct ListedModel {
    id: String,
    max_model_len: Option<u64>,
}

/// Evaluates oMLX's health and served model listing from an assigned runtime endpoint.
async fn is_ready(
    endpoint: &LoopbackEndpoint,
    served_model_id: &str,
) -> Result<bool, EngineProbeError> {
    let client = client()?;
    let Some(health) = get_ok::<Health>(&client, endpoint, "/health").await? else {
        return Ok(false);
    };
    if health.status != HEALTHY_STATUS {
        return Ok(false);
    }
    let Some(models) = get_ok::<Models>(&client, endpoint, "/v1/models").await? else {
        return Ok(false);
    };
    Ok(models.data.iter().any(|model| model.id == served_model_id))
}

/// The context per request oMLX lists for the model under `served_model_id`.
async fn served_context_per_request(
    endpoint: &LoopbackEndpoint,
    served_model_id: &str,
) -> anyhow::Result<u64> {
    let models = get_ok::<Models>(&client()?, endpoint, "/v1/models")
        .await?
        .ok_or_else(|| anyhow::anyhow!("oMLX /v1/models gave no answer"))?;
    models
        .data
        .into_iter()
        .find(|model| model.id == served_model_id)
        .and_then(|model| model.max_model_len)
        .ok_or_else(|| anyhow::anyhow!("oMLX /v1/models lists no context for the served model"))
}

/// A loopback HTTP client that neither proxies, redirects nor retries.
fn client() -> Result<reqwest::Client, EngineProbeError> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|error| {
            probe::unexpected(anyhow::Error::new(error).context("oMLX readiness client failed"))
        })
}

/// Gets `path` and decodes its 200 answer, or none when the server is unreachable, stalled or
/// answers another status, as it does while still loading.
async fn get_ok<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    endpoint: &LoopbackEndpoint,
    path: &str,
) -> Result<Option<T>, EngineProbeError> {
    let request = async {
        let response = client
            .get(format!("http://127.0.0.1:{}{path}", endpoint.host_port))
            .header("accept", "application/json")
            .send()
            .await?;
        let status = response.status();
        response.bytes().await.map(|body| (status, body))
    };
    // A refused, reset or stalled exchange is a server still starting or restarting; a start that
    // fails ends the workload, which the controller observes on its own.
    let Ok(Ok((status, body))) = real_time::bound(READINESS_IO_TIMEOUT, request).await else {
        return Ok(None);
    };
    if status != reqwest::StatusCode::OK {
        return Ok(None);
    }
    serde_json::from_slice::<T>(&body)
        .map(Some)
        .map_err(|error| {
            probe::unexpected(
                anyhow::Error::new(error)
                    .context(format!("oMLX {path} returned an unexpected body")),
            )
        })
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// oMLX 0.8.5's `/health` once its pinned model has loaded, and while it loads.
    const HEALTHY: &str = r#"{"status": "healthy", "default_model": "qwen3-5-4b", "engine_pool": {"model_count": 1, "loaded_count": 1, "final_ceiling": 8589934592, "current_model_memory": 2684354560}, "mcp": null}"#;
    const LOADING: &str =
        r#"{"status": "loading", "default_model": "qwen3-5-4b", "engine_pool": null, "mcp": null}"#;

    /// oMLX 0.8.5's `/v1/models` serving the model with a 32,768-token cap.
    const MODELS: &str = r#"{"object": "list", "data": [{"id": "qwen3-5-4b", "object": "model", "created": 1764115200, "owned_by": "omlx", "model_type": "llm", "max_model_len": 32768}]}"#;

    #[tokio::test]
    async fn ready_requires_health_and_the_exact_served_model_id() {
        let port = serve([(200, HEALTHY), (200, MODELS)]).await;
        assert!(
            is_ready(&endpoint(port), "qwen3-5-4b")
                .await
                .expect("probe")
        );

        let port = serve([(200, HEALTHY), (200, MODELS)]).await;
        assert!(!is_ready(&endpoint(port), "qwen3-5").await.expect("probe"));
    }

    #[tokio::test]
    async fn loading_health_is_not_ready() {
        let port = serve([(503, LOADING)]).await;
        assert!(
            !is_ready(&endpoint(port), "qwen3-5-4b")
                .await
                .expect("probe")
        );

        // A healthy status is required even on a 200.
        let port = serve([(200, LOADING)]).await;
        assert!(
            !is_ready(&endpoint(port), "qwen3-5-4b")
                .await
                .expect("probe")
        );
    }

    #[tokio::test]
    async fn refused_connection_while_starting_is_not_ready() {
        let reserved = dotcore_domain::test_support::ports::reserve_port();

        assert!(
            !is_ready(&endpoint(reserved.port()), "qwen3-5-4b")
                .await
                .expect("probe")
        );
    }

    #[tokio::test]
    async fn the_started_context_is_the_listed_context_per_request() {
        let port = serve_on(["/v1/models"], [(200, MODELS)]).await;

        assert_eq!(
            started_context(endpoint(port), "qwen3-5-4b")
                .await
                .expect("started context"),
            ReportedContext {
                total_context_tokens: None,
                context_tokens_per_request: Some(32_768),
                engine_figures: None,
            }
        );
    }

    #[tokio::test]
    async fn a_listing_without_the_context_leaves_the_started_context_unavailable() {
        let listed_without_cap =
            MODELS.replace(r#""max_model_len": 32768"#, r#""max_model_len": null"#);
        let port = serve_on(["/v1/models"], [(200, listed_without_cap.as_str())]).await;

        let error = started_context(endpoint(port), "qwen3-5-4b")
            .await
            .expect_err("no context listed");

        assert!(matches!(error, StartedContextReadError::Unavailable(_)));
        assert_eq!(
            format!("{:#}", anyhow::Error::new(error)),
            "engine started context is unavailable: oMLX /v1/models lists no context for the served model"
        );
    }

    #[tokio::test]
    async fn unexpected_health_body_is_retried() {
        let port = serve([(200, r#"{"ok": true}"#)]).await;

        let error = is_ready(&endpoint(port), "qwen3-5-4b")
            .await
            .expect_err("unexpected body");

        assert_eq!(
            error.to_string(),
            "engine readiness probe failed: oMLX /health returned an unexpected body"
        );
    }

    fn endpoint(port: u16) -> LoopbackEndpoint {
        LoopbackEndpoint {
            port_name: "http".to_owned(),
            host_port: port,
        }
    }

    /// Serves one response per connection, in order: `/health` first, then `/v1/models`.
    async fn serve<const N: usize>(responses: [(u16, &str); N]) -> u16 {
        serve_on(["/health", "/v1/models"], responses).await
    }

    /// Serves one response per connection, in order, each expected at its path in `paths`.
    async fn serve_on<const P: usize, const N: usize>(
        paths: [&'static str; P],
        responses: [(u16, &str); N],
    ) -> u16 {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("loopback listener");
        let port = listener.local_addr().expect("listener address").port();
        let responses = responses
            .into_iter()
            .zip(paths)
            .map(|((status, body), path)| {
                (
                    path,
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
