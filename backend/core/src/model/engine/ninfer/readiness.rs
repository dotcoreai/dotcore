//! Bounded readiness probing and started context reading for a ninfer service on its loopback
//! endpoint.
//!
//! ninfer is ready when `/health` answers 200 with `{"status":"ok"}` and `/v1/models` lists the
//! exact served model id. While the weights load, ninfer accepts connections but sends no HTTP
//! response, so each request has its own deadline and a timeout counts as still loading rather
//! than failure. A `/health` 503 counts as not ready; a failed start exits the process and
//! surfaces as a workload exit instead. No health answer tells a failed engine apart from a
//! service that is unavailable for another reason, so none is reported stopped.
//! Once ready, the device context pool ninfer reports in its metrics gives the total context it
//! holds, and its per-request context limit, when reported, gives the context per request.

use std::time::Duration;

use dotcore_domain::real_time;
use dotcore_proto::dotcore::model::v1::ResolvedLocalModelDeploymentSnapshot;
use dotcore_runtime::LoopbackEndpoint;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::Instant,
};

use crate::{
    inference::{
        EngineProbeError, EngineReadiness, EngineReadinessProbe, InferenceCancellation,
        InferenceFuture, ReportedContext, StartedContextReadError,
    },
    model::engine::probe,
};

const MAX_HTTP_RESPONSE_BYTES: usize = 1024 * 1024;
/// A ready ninfer answers on loopback in milliseconds, while a loading one accepts and never
/// answers. The controller probes deployments one after another in each reconcile pass, so this
/// bound is how long a pass waits on each loading deployment; a slow answer from a ready engine
/// only defers readiness to a later pass.
const READINESS_IO_TIMEOUT: Duration = Duration::from_millis(500);
/// Bound on reading a ready ninfer's metrics, a real loopback read that holds the deployment from
/// becoming ready while it runs.
const STARTED_CONTEXT_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Probes one ninfer service on its loopback endpoint for readiness under its served model id.
pub(super) struct NinferReadinessProbe {
    endpoint: LoopbackEndpoint,
    served_model_id: String,
}

impl NinferReadinessProbe {
    pub(super) fn new(endpoint: LoopbackEndpoint, served_model_id: String) -> Self {
        Self {
            endpoint,
            served_model_id,
        }
    }
}

impl EngineReadinessProbe for NinferReadinessProbe {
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

/// Reads the total context a ready ninfer holds from the device context pool its metrics report,
/// and the context per request from the per-request limit they report.
pub(super) async fn started_context(
    endpoint: LoopbackEndpoint,
    snapshot: &ResolvedLocalModelDeploymentSnapshot,
) -> Result<ReportedContext, StartedContextReadError> {
    let unavailable = StartedContextReadError::Unavailable;
    let metrics = get_loopback_until(
        endpoint.host_port,
        "/metrics",
        Instant::now() + STARTED_CONTEXT_IO_TIMEOUT,
    )
    .await
    .map_err(|error| {
        unavailable(anyhow::Error::new(error).context("ninfer /metrics could not be read"))
    })?;
    if metrics.status != 200 {
        return Err(unavailable(anyhow::anyhow!(
            "ninfer /metrics answered {}",
            metrics.status
        )));
    }
    let metrics = String::from_utf8_lossy(&metrics.body);
    let capacity = device_pool_capacity_bytes(&metrics).ok_or_else(|| {
        unavailable(anyhow::anyhow!(
            "ninfer reports no device context pool capacity"
        ))
    })?;
    let total_context_tokens = super::plan::pool_total_context(snapshot, capacity)
        .map_err(|error| unavailable(error.into()))?
        .ok_or_else(|| {
            unavailable(anyhow::anyhow!(
                "ninfer's device context pool of {capacity} bytes holds no request's state"
            ))
        })?;
    Ok(ReportedContext {
        total_context_tokens: Some(total_context_tokens),
        context_tokens_per_request: max_context_tokens(&metrics),
        engine_figures: None,
    })
}

/// The per-request context limit in tokens a ninfer metrics page reports.
fn max_context_tokens(metrics: &str) -> Option<u64> {
    metrics
        .lines()
        .find_map(|line| line.strip_prefix("ninfer_max_context_tokens "))
        .and_then(|value| value.trim().parse().ok())
}

/// The device context pool capacity in bytes a ninfer metrics page reports.
pub(crate) fn device_pool_capacity_bytes(metrics: &str) -> Option<u64> {
    metrics
        .lines()
        .find(|line| {
            line.starts_with("ninfer_context_pool_bytes{")
                && line.contains("domain=\"device\"")
                && line.contains("kind=\"capacity\"")
        })
        .and_then(|line| line.rsplit(' ').next())
        .and_then(|value| value.parse().ok())
}

/// Evaluates ninfer health and exact served-model discovery from an assigned runtime endpoint.
async fn is_ready(
    endpoint: &LoopbackEndpoint,
    served_model_id: &str,
) -> Result<bool, EngineProbeError> {
    let Some(health) = probe_response(endpoint.host_port, "/health").await? else {
        return Ok(false);
    };
    if !health.is_healthy()? {
        return Ok(false);
    }
    let Some(models) = probe_response(endpoint.host_port, "/v1/models").await? else {
        return Ok(false);
    };
    models.has_exact_model_id(served_model_id)
}

/// Returns the response, or none when the attempt was transiently unavailable.
async fn probe_response(port: u16, path: &str) -> Result<Option<HttpResponse>, EngineProbeError> {
    match get_loopback_until(port, path, Instant::now() + READINESS_IO_TIMEOUT).await {
        Ok(response) => Ok(Some(response)),
        Err(EngineProbeError::Transient) => Ok(None),
        Err(error) => Err(error),
    }
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

impl HttpResponse {
    fn parse_if_complete(
        response: &[u8],
        peer_closed: bool,
    ) -> Result<Option<Self>, anyhow::Error> {
        let Some(header_end) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
            return if peer_closed {
                Err(anyhow::anyhow!(
                    "ninfer readiness response has no complete HTTP headers"
                ))
            } else {
                Ok(None)
            };
        };
        let (status, content_length) = parse_http_headers(&response[..header_end])?;
        let body = &response[header_end + 4..];
        let Some(content_length) = content_length else {
            return Ok(peer_closed.then(|| Self {
                status,
                body: body.to_vec(),
            }));
        };
        if content_length > MAX_HTTP_RESPONSE_BYTES.saturating_sub(header_end.saturating_add(4)) {
            return Err(anyhow::anyhow!(
                "ninfer readiness response declared body exceeds size limit"
            ));
        }
        if body.len() < content_length {
            return if peer_closed {
                Err(anyhow::anyhow!(
                    "ninfer readiness response body is truncated"
                ))
            } else {
                Ok(None)
            };
        }
        Ok(Some(Self {
            status,
            body: body[..content_length].to_vec(),
        }))
    }

    fn is_healthy(&self) -> Result<bool, EngineProbeError> {
        if self.status != 200 {
            return Ok(false);
        }
        let value = self.json("ninfer /health returned invalid JSON")?;
        Ok(value.get("status") == Some(&Value::String("ok".to_owned())))
    }

    fn has_exact_model_id(&self, served_model_id: &str) -> Result<bool, EngineProbeError> {
        if self.status != 200 {
            return Ok(false);
        }
        let value = self.json("ninfer /v1/models returned invalid JSON")?;
        Ok(
            value.get("object") == Some(&Value::String("list".to_owned()))
                && value
                    .get("data")
                    .and_then(Value::as_array)
                    .is_some_and(|models| {
                        models.iter().any(|model| {
                            model.get("id") == Some(&Value::String(served_model_id.to_owned()))
                        })
                    }),
        )
    }

    fn json(&self, context: &'static str) -> Result<Value, EngineProbeError> {
        serde_json::from_slice(&self.body)
            .map_err(|error| probe::unexpected(anyhow::Error::new(error).context(context)))
    }
}

async fn get_loopback_until(
    port: u16,
    path: &str,
    deadline: Instant,
) -> Result<HttpResponse, EngineProbeError> {
    let mut stream = real_time::bound_until(deadline, TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| EngineProbeError::Transient)?
        .map_err(|error| probe::io_error("ninfer loopback connection failed", error))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    real_time::bound_until(deadline, stream.write_all(request.as_bytes()))
        .await
        .map_err(|_| EngineProbeError::Transient)?
        .map_err(|error| probe::io_error("ninfer readiness request write failed", error))?;

    let mut response = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        // A load in progress accepts the connection and never answers, so the deadline expires.
        let read = real_time::bound_until(deadline, stream.read(&mut buffer))
            .await
            .map_err(|_| EngineProbeError::Transient)?;
        let read = match read {
            Ok(read) => read,
            Err(error) if response.is_empty() => {
                return Err(probe::io_error(
                    "ninfer readiness response read failed",
                    error,
                ));
            }
            Err(error) => {
                return Err(probe::unexpected(anyhow::Error::new(error).context(
                    "ninfer readiness response read failed after response bytes",
                )));
            }
        };
        if read == 0 {
            if response.is_empty() {
                return Err(EngineProbeError::Transient);
            }
            return HttpResponse::parse_if_complete(&response, true)
                .map_err(probe::unexpected)?
                .ok_or_else(|| {
                    probe::unexpected(anyhow::anyhow!(
                        "ninfer readiness response has no complete declared HTTP body"
                    ))
                });
        }
        if response.len() + read > MAX_HTTP_RESPONSE_BYTES {
            return Err(probe::unexpected(anyhow::anyhow!(
                "ninfer readiness response exceeds size limit"
            )));
        }
        response.extend_from_slice(&buffer[..read]);
        if let Some(response) =
            HttpResponse::parse_if_complete(&response, false).map_err(probe::unexpected)?
        {
            return Ok(response);
        }
    }
}

fn parse_http_headers(headers: &[u8]) -> Result<(u16, Option<usize>), anyhow::Error> {
    let headers = std::str::from_utf8(headers).map_err(|error| {
        anyhow::Error::new(error).context("ninfer readiness response headers are not UTF-8")
    })?;
    let mut lines = headers.split("\r\n");
    let mut status_parts = lines.next().unwrap_or_default().split_whitespace();
    let version = status_parts.next().unwrap_or_default();
    let status_code = status_parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/")
        || status_code.len() != 3
        || !status_code.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(anyhow::anyhow!(
            "ninfer readiness response has malformed HTTP status"
        ));
    }
    let status = status_code.parse::<u16>().map_err(|error| {
        anyhow::Error::new(error).context("ninfer readiness response has invalid HTTP status")
    })?;
    let mut content_length = None;
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .filter(|(name, _)| {
                !name.is_empty() && !name.bytes().any(|byte| byte.is_ascii_whitespace())
            })
            .ok_or_else(|| {
                anyhow::anyhow!("ninfer readiness response has malformed HTTP header")
            })?;
        if name.eq_ignore_ascii_case("content-length") {
            let length = value.trim().parse::<usize>().map_err(|error| {
                anyhow::Error::new(error)
                    .context("ninfer readiness response has invalid content length")
            })?;
            if content_length.is_some_and(|previous| previous != length) {
                return Err(anyhow::anyhow!(
                    "ninfer readiness response has conflicting content lengths"
                ));
            }
            content_length = Some(length);
        }
    }
    Ok((status, content_length))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::engine::test_support::loopback_endpoint;

    const MODELS: &str = r#"{"object":"list","data":[{"id":"qwen3-8-27b","object":"model","owned_by":"ninfer","max_model_len":250000}]}"#;

    #[tokio::test]
    async fn ready_requires_ok_health_and_the_exact_served_model_id() {
        let port = serve([(200, r#"{"status":"ok"}"#), (200, MODELS)]).await;

        assert!(
            is_ready(&loopback_endpoint(port), "qwen3-8-27b")
                .await
                .expect("probe")
        );

        let port = serve([(200, r#"{"status":"ok"}"#), (200, MODELS)]).await;
        assert!(
            !is_ready(&loopback_endpoint(port), "qwen3-8-27")
                .await
                .expect("probe")
        );
    }

    #[tokio::test]
    async fn engine_failure_health_503_is_not_ready() {
        let port = serve([(503, r#"{"status":"unavailable"}"#)]).await;

        assert!(
            !is_ready(&loopback_endpoint(port), "qwen3-8-27b")
                .await
                .expect("probe")
        );
    }

    #[tokio::test]
    async fn accepted_connection_without_response_is_still_loading_within_the_bound() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("loopback listener");
        let port = listener.local_addr().expect("listener address").port();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let started = std::time::Instant::now();
        let ready = is_ready(&loopback_endpoint(port), "qwen3-8-27b").await;
        let elapsed = started.elapsed();
        server.abort();

        assert!(!ready.expect("a hung probe is not an error"));
        assert!(
            elapsed >= READINESS_IO_TIMEOUT && elapsed < Duration::from_secs(1),
            "loading probe took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn refused_connection_is_not_ready() {
        let reserved = dotcore_domain::test_support::ports::reserve_port();
        let port = reserved.port();

        assert!(
            !is_ready(&loopback_endpoint(port), "qwen3-8-27b")
                .await
                .expect("probe")
        );
    }

    #[tokio::test]
    async fn invalid_health_json_is_retried() {
        let port = serve([(200, "{")]).await;

        let error = is_ready(&loopback_endpoint(port), "qwen3-8-27b")
            .await
            .expect_err("invalid JSON");

        assert_eq!(
            error.to_string(),
            "engine readiness probe failed: ninfer /health returned invalid JSON"
        );
    }

    #[tokio::test]
    async fn started_context_is_the_total_its_device_pool_holds() {
        // The fixture profile's pool for a 32,768-token total, which whole pages round up.
        let port = serve([(200, METRICS)]).await;

        assert_eq!(
            started_context(loopback_endpoint(port), &snapshot())
                .await
                .expect("started context"),
            ReportedContext {
                total_context_tokens: Some(36_352),
                context_tokens_per_request: None,
                engine_figures: None,
            }
        );
    }

    #[tokio::test]
    async fn started_context_per_request_is_the_limit_ninfer_reports() {
        let port = serve([(200, METRICS_WITH_LIMIT)]).await;

        assert_eq!(
            started_context(loopback_endpoint(port), &snapshot())
                .await
                .expect("started context"),
            ReportedContext {
                total_context_tokens: Some(36_352),
                context_tokens_per_request: Some(8_192),
                engine_figures: None,
            }
        );
    }

    #[tokio::test]
    async fn metrics_without_a_device_pool_capacity_leave_the_started_context_unread() {
        let port = serve([(
            200,
            "ninfer_context_pool_bytes{domain=\"host\",kind=\"capacity\"} 2771177472\n",
        )])
        .await;

        let error = started_context(loopback_endpoint(port), &snapshot())
            .await
            .expect_err("no device pool");

        assert!(matches!(error, StartedContextReadError::Unavailable(_)));
        assert_eq!(
            dotcore_domain::diagnostic::diagnostic_chain(&error),
            "engine started context is unavailable: ninfer reports no device context pool capacity"
        );
    }

    #[test]
    fn the_device_pool_capacity_is_the_device_capacity_sample() {
        assert_eq!(device_pool_capacity_bytes(METRICS), Some(2_771_177_472));
        assert_eq!(
            device_pool_capacity_bytes(
                "ninfer_context_pool_bytes{domain=\"device\",kind=\"capacity\"} lots\n"
            ),
            None
        );
    }

    /// A metrics page with the device pool between its host pool and its device use.
    const METRICS: &str = "\
# TYPE ninfer_context_pool_bytes gauge
ninfer_context_pool_bytes{domain=\"host\",kind=\"capacity\"} 21474836480
ninfer_context_pool_bytes{domain=\"device\",kind=\"used\"} 153954304
ninfer_context_pool_bytes{domain=\"device\",kind=\"capacity\"} 2771177472
";

    /// The same metrics page with the per-request context limit ninfer reports beside its pools.
    const METRICS_WITH_LIMIT: &str = "\
# TYPE ninfer_max_context_tokens gauge
ninfer_max_context_tokens 8192
# TYPE ninfer_context_pool_bytes gauge
ninfer_context_pool_bytes{domain=\"host\",kind=\"capacity\"} 21474836480
ninfer_context_pool_bytes{domain=\"device\",kind=\"used\"} 153954304
ninfer_context_pool_bytes{domain=\"device\",kind=\"capacity\"} 2771177472
";

    fn snapshot() -> ResolvedLocalModelDeploymentSnapshot {
        match crate::model::engine::test_support::ninfer::local_model_snapshot("qwen3-8-27b").source
        {
            Some(dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source::Local(
                local,
            )) => local,
            _ => panic!("local ninfer snapshot"),
        }
    }

    /// Serves one response per accepted connection, in order.
    async fn serve<const N: usize>(responses: [(u16, &'static str); N]) -> u16 {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("loopback listener");
        let port = listener.local_addr().expect("listener address").port();
        tokio::spawn(async move {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.expect("probe connection");
                let mut request = Vec::new();
                let mut buffer = [0_u8; 256];
                while !request.ends_with(b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).await.expect("request bytes");
                    assert_ne!(read, 0, "request ended before its headers");
                    request.extend_from_slice(&buffer[..read]);
                }
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("response");
            }
        });
        port
    }
}
