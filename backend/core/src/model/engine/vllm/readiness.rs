//! Bounded readiness probing and started context reading for a vLLM service on its loopback
//! endpoint.
//!
//! It issues raw HTTP requests against the local service, checking the `/health/ready` endpoint when the
//! release declares ready-and-models mode and always requiring `/v1/models` to list the exact served model
//! id. Connection failures and timeouts are reported as transient, while malformed or invalid-JSON
//! responses are reported as unexpected and retried. Once ready, vLLM reports the tokens its KV cache
//! holds in its metrics, the same figure it printed while starting, and the context per request it
//! serves in its model list.

use std::time::Duration;

use dotcore_domain::real_time;
use dotcore_proto::dotcore::engine::vllm::v1::VllmReadinessMode;
use dotcore_runtime::LoopbackEndpoint;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::Instant,
};
use tracing::debug;

use super::startup_facts;
use crate::{
    inference::{
        EngineProbeError, EngineReadiness, EngineReadinessProbe, InferenceCancellation,
        InferenceFuture, ReportedContext, StartedContextReadError,
    },
    model::engine::{probe, started_context::StartupOutput},
};

const MAX_HTTP_RESPONSE_BYTES: usize = 1024 * 1024;
const READINESS_IO_TIMEOUT: Duration = Duration::from_secs(5);
/// The info metric vLLM sets from its cache configuration, one series per engine.
const CACHE_CONFIG_METRIC: &str = "vllm:cache_config_info{";
/// The cache configuration label holding the tokens the KV cache holds: how many requests at the
/// maximum model length fit, counting every KV cache group a request uses, times that length. It
/// stays right for hybrid models, where blocks times block size overcounts.
const KV_CACHE_TOKENS_LABEL: &str = "kv_cache_size_tokens";

/// Probes one vLLM service on its loopback endpoint for readiness under its served model id.
pub(super) struct VllmReadinessProbe {
    endpoint: LoopbackEndpoint,
    served_model_id: String,
    mode: i32,
}

impl VllmReadinessProbe {
    pub(super) fn new(endpoint: LoopbackEndpoint, served_model_id: String, mode: i32) -> Self {
        Self {
            endpoint,
            served_model_id,
            mode,
        }
    }
}

impl EngineReadinessProbe for VllmReadinessProbe {
    fn probe<'a>(
        &'a self,
        cancellation: InferenceCancellation,
    ) -> InferenceFuture<'a, Result<EngineReadiness, EngineProbeError>> {
        probe::probe_readiness(
            cancellation,
            &self.served_model_id,
            is_ready(&self.endpoint, &self.served_model_id, self.mode),
        )
    }
}

/// Reads what a ready vLLM reports about the context it started with: the tokens its KV cache
/// holds, from its metrics or else its startup output, and the context per request it serves
/// under `served_model_id`. Fails only when it reports neither.
pub(super) async fn started_context(
    endpoint: LoopbackEndpoint,
    served_model_id: &str,
    output: &dyn StartupOutput,
) -> Result<ReportedContext, StartedContextReadError> {
    let total = async {
        match metrics_kv_cache_tokens(&endpoint).await {
            Ok(tokens) => Ok(tokens),
            Err(error) => {
                debug!(
                    error = %format!("{error:#}"),
                    "vLLM metrics give no KV cache size; reading it from the startup output"
                );
                startup_facts::kv_cache_tokens(output).await
            }
        }
    };
    let (total, per_request) =
        tokio::join!(total, served_max_model_len(&endpoint, served_model_id));
    if let Err(error) = &per_request {
        debug!(
            error = %format!("{error:#}"),
            "vLLM model list gives no context per request"
        );
    }
    match (total, per_request) {
        (Err(error), Err(_)) => Err(StartedContextReadError::Unavailable(error)),
        (total, per_request) => Ok(ReportedContext {
            total_context_tokens: total.ok(),
            context_tokens_per_request: per_request.ok(),
            engine_figures: None,
        }),
    }
}

/// The tokens vLLM's KV cache holds, from its cache configuration metric; the smallest of its
/// engines' when it runs several.
async fn metrics_kv_cache_tokens(endpoint: &LoopbackEndpoint) -> anyhow::Result<u64> {
    let response = get_loopback(endpoint.host_port, "/metrics")
        .await
        .map_err(|error| anyhow::Error::new(error).context("vLLM /metrics read failed"))?;
    anyhow::ensure!(
        response.status == 200,
        "vLLM /metrics answered {}",
        response.status
    );
    std::str::from_utf8(&response.body)?
        .lines()
        .filter(|line| line.starts_with(CACHE_CONFIG_METRIC))
        .filter_map(|line| {
            label_value(line, KV_CACHE_TOKENS_LABEL)?
                .parse::<u64>()
                .ok()
        })
        .min()
        .ok_or_else(|| anyhow::anyhow!("vLLM /metrics report no KV cache size"))
}

/// The value of label `name` on one Prometheus sample line, none when the line has no such label.
fn label_value<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let marker = format!("{name}=\"");
    let (index, _) = line
        .match_indices(&marker)
        .find(|(index, _)| matches!(line[..*index].chars().next_back(), Some('{' | ',')))?;
    let value = &line[index + marker.len()..];
    value.find('"').map(|end| &value[..end])
}

/// The context per request vLLM serves the model under `served_model_id`, from its model list.
async fn served_max_model_len(
    endpoint: &LoopbackEndpoint,
    served_model_id: &str,
) -> anyhow::Result<u64> {
    let response = get_loopback(endpoint.host_port, "/v1/models")
        .await
        .map_err(|error| anyhow::Error::new(error).context("vLLM /v1/models read failed"))?;
    anyhow::ensure!(
        response.status == 200,
        "vLLM /v1/models answered {}",
        response.status
    );
    let models: Value = serde_json::from_slice(&response.body).map_err(|error| {
        anyhow::Error::new(error).context("vLLM /v1/models returned invalid JSON")
    })?;
    models
        .get("data")
        .and_then(Value::as_array)
        .and_then(|data| {
            data.iter()
                .find(|model| model.get("id").and_then(Value::as_str) == Some(served_model_id))
        })
        .and_then(|model| model.get("max_model_len"))
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            anyhow::anyhow!("vLLM /v1/models lists no maximum model length for the model")
        })
}

/// Evaluates release-declared vLLM readiness and exact model discovery.
async fn is_ready(
    endpoint: &LoopbackEndpoint,
    served_model_id: &str,
    mode: i32,
) -> Result<bool, EngineProbeError> {
    match VllmReadinessMode::try_from(mode) {
        Ok(VllmReadinessMode::Models) => {}
        Ok(VllmReadinessMode::ReadyAndModels) => {
            let Some(response) = probe_response(endpoint, "/health/ready").await? else {
                return Ok(false);
            };
            if response.status != 200 {
                return Ok(false);
            }
        }
        Ok(VllmReadinessMode::Unspecified) | Err(_) => {
            return Err(probe::unexpected(anyhow::anyhow!(
                "vLLM readiness policy is unsupported"
            )));
        }
    }
    let Some(models) = probe_response(endpoint, "/v1/models").await? else {
        return Ok(false);
    };
    models.has_exact_model_id(served_model_id)
}

async fn probe_response(
    endpoint: &LoopbackEndpoint,
    path: &str,
) -> Result<Option<HttpResponse>, EngineProbeError> {
    match get_loopback(endpoint.host_port, path).await {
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
    fn parse(response: &[u8]) -> Result<Self, anyhow::Error> {
        Self::parse_if_complete(response, true)?.ok_or_else(|| {
            anyhow::anyhow!("vLLM readiness response has no complete declared HTTP body")
        })
    }

    fn parse_if_complete(
        response: &[u8],
        peer_closed: bool,
    ) -> Result<Option<Self>, anyhow::Error> {
        let Some(header_end) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
            return if peer_closed {
                Err(anyhow::anyhow!(
                    "vLLM readiness response has no complete HTTP headers"
                ))
            } else {
                Ok(None)
            };
        };
        let (status, content_length) = parse_http_headers(&response[..header_end])?;
        let body = &response[header_end + 4..];
        let Some(content_length) = content_length else {
            return if peer_closed {
                Ok(Some(Self {
                    status,
                    body: body.to_vec(),
                }))
            } else {
                Ok(None)
            };
        };
        if content_length > MAX_HTTP_RESPONSE_BYTES.saturating_sub(header_end.saturating_add(4)) {
            return Err(anyhow::anyhow!(
                "vLLM readiness response declared body exceeds size limit"
            ));
        }
        if body.len() < content_length {
            return if peer_closed {
                Err(anyhow::anyhow!("vLLM readiness response body is truncated"))
            } else {
                Ok(None)
            };
        }
        Ok(Some(Self {
            status,
            body: body[..content_length].to_vec(),
        }))
    }

    fn has_exact_model_id(&self, served_model_id: &str) -> Result<bool, EngineProbeError> {
        if self.status != 200 {
            return Ok(false);
        }
        let value: Value = serde_json::from_slice(&self.body).map_err(|error| {
            probe::unexpected(
                anyhow::Error::new(error).context("vLLM /v1/models returned invalid JSON"),
            )
        })?;
        let Some(object) = value.as_object() else {
            return Ok(false);
        };
        let Some(data) = object.get("data").and_then(Value::as_array) else {
            return Ok(false);
        };
        Ok(
            object.get("object") == Some(&Value::String("list".to_owned()))
                && data.iter().any(|model| {
                    model.get("id") == Some(&Value::String(served_model_id.to_owned()))
                }),
        )
    }
}

async fn get_loopback(port: u16, path: &str) -> Result<HttpResponse, EngineProbeError> {
    get_loopback_until(port, path, Instant::now() + READINESS_IO_TIMEOUT).await
}

async fn get_loopback_until(
    port: u16,
    path: &str,
    deadline: Instant,
) -> Result<HttpResponse, EngineProbeError> {
    let mut stream = real_time::bound_until(deadline, TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| EngineProbeError::Transient)?
        .map_err(|error| probe::io_error("vLLM loopback connection failed", error))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    real_time::bound_until(deadline, stream.write_all(request.as_bytes()))
        .await
        .map_err(|_| EngineProbeError::Transient)?
        .map_err(|error| probe::io_error("vLLM readiness request write failed", error))?;

    collect_response(&mut stream, deadline).await
}

async fn collect_response(
    stream: &mut TcpStream,
    deadline: Instant,
) -> Result<HttpResponse, EngineProbeError> {
    let mut response = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = real_time::bound_until(deadline, stream.read(&mut buffer))
            .await
            .map_err(|_| EngineProbeError::Transient)?;
        let read = match read {
            Ok(read) => read,
            Err(error) => {
                return Err(if response.is_empty() {
                    probe::io_error("vLLM readiness response read failed", error)
                } else {
                    probe::unexpected(
                        anyhow::Error::new(error)
                            .context("vLLM readiness response read failed after response bytes"),
                    )
                });
            }
        };
        if read == 0 {
            return if response.is_empty() {
                Err(EngineProbeError::Transient)
            } else {
                HttpResponse::parse(&response).map_err(probe::unexpected)
            };
        }
        if response.len() + read > MAX_HTTP_RESPONSE_BYTES {
            return Err(probe::unexpected(anyhow::anyhow!(
                "vLLM readiness response exceeds size limit"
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
        anyhow::Error::new(error).context("vLLM readiness response headers are not UTF-8")
    })?;
    let mut lines = headers.split("\r\n");
    let status_line = lines
        .next()
        .filter(|line| !line.is_empty())
        .ok_or_else(|| anyhow::anyhow!("vLLM readiness response has no HTTP status"))?;
    let mut status_parts = status_line.split_whitespace();
    let version = status_parts.next().unwrap_or_default();
    let status_code = status_parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/")
        || status_code.len() != 3
        || !status_code.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(anyhow::anyhow!(
            "vLLM readiness response has malformed HTTP status"
        ));
    }
    let status = status_code.parse::<u16>().map_err(|error| {
        anyhow::Error::new(error).context("vLLM readiness response has invalid HTTP status")
    })?;
    let mut content_length = None;
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("vLLM readiness response has malformed HTTP header"))?;
        if name.is_empty() || name.bytes().any(|byte| byte.is_ascii_whitespace()) {
            return Err(anyhow::anyhow!(
                "vLLM readiness response has malformed HTTP header"
            ));
        }
        if name.eq_ignore_ascii_case("content-length") {
            let length = value.trim().parse::<usize>().map_err(|error| {
                anyhow::Error::new(error)
                    .context("vLLM readiness response has invalid content length")
            })?;
            if content_length.is_some_and(|previous| previous != length) {
                return Err(anyhow::anyhow!(
                    "vLLM readiness response has conflicting content lengths"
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

    async fn serve_readiness(ready_status: u16, model_id: &'static str) -> u16 {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("listener");
        let port = listener.local_addr().expect("address").port();
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut request = [0_u8; 512];
                let count = stream.read(&mut request).await.expect("request");
                let path = std::str::from_utf8(&request[..count]).expect("request text");
                let (status, body) = if path.contains("/health/ready") {
                    (ready_status, "{}".to_owned())
                } else {
                    (
                        200,
                        format!(r#"{{"object":"list","data":[{{"id":"{model_id}"}}]}}"#),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

    #[tokio::test]
    async fn models_readiness_accepts_exact_served_alias() {
        let port = serve_readiness(200, "fixture-serving-id").await;
        let endpoint = LoopbackEndpoint {
            port_name: "http".to_owned(),
            host_port: port,
        };
        assert!(
            is_ready(
                &endpoint,
                "fixture-serving-id",
                VllmReadinessMode::Models as i32
            )
            .await
            .expect("probe")
        );
    }

    #[tokio::test]
    async fn ready_and_models_rejects_wrong_health_status_and_alias() {
        let port = serve_readiness(503, "different-id").await;
        let endpoint = LoopbackEndpoint {
            port_name: "http".to_owned(),
            host_port: port,
        };
        assert!(
            !is_ready(
                &endpoint,
                "fixture-serving-id",
                VllmReadinessMode::ReadyAndModels as i32
            )
            .await
            .expect("probe")
        );
    }

    /// A cache configuration sample of a hybrid model whose requests use four KV cache groups: its
    /// blocks times block size, 192,000, overcounts the 48,000 tokens the cache holds.
    const METRICS: &str = "\
# HELP vllm:cache_config_info Information of the LLMEngine CacheConfig
# TYPE vllm:cache_config_info gauge
vllm:cache_config_info{block_size=\"64\",cache_dtype=\"fp8\",engine=\"0\",kv_cache_max_concurrency=\"1.46\",kv_cache_size_tokens=\"48000\",num_gpu_blocks=\"3000\"} 1.0
vllm:num_requests_running{engine=\"0\",model_name=\"fixture-serving-id\"} 0.0
";

    #[tokio::test]
    async fn the_started_context_is_the_kv_cache_size_in_metrics_and_the_served_model_length() {
        let port = serve_paths(vec![
            ("/metrics", 200, METRICS.to_owned()),
            ("/v1/models", 200, models("fixture-serving-id", 32_768)),
        ])
        .await;

        assert_eq!(
            started_context(loopback_endpoint(port), "fixture-serving-id", &Output(""))
                .await
                .expect("started context"),
            ReportedContext {
                total_context_tokens: Some(48_000),
                context_tokens_per_request: Some(32_768),
                engine_figures: None,
            }
        );
    }

    #[tokio::test]
    async fn without_a_kv_cache_size_in_metrics_the_startup_output_gives_it() {
        let port = serve_paths(vec![
            ("/metrics", 404, String::new()),
            ("/v1/models", 200, models("another-model", 32_768)),
        ])
        .await;

        assert_eq!(
            started_context(
                loopback_endpoint(port),
                "fixture-serving-id",
                &Output("(EngineCore pid=9) INFO [kv_cache_utils.py:1170] GPU KV cache size: 172,480 tokens, Maximum concurrency for 32,768 tokens per request: 5.26x")
            )
            .await
            .expect("started context"),
            ReportedContext {
                total_context_tokens: Some(172_480),
                context_tokens_per_request: None,
                engine_figures: None,
            }
        );
    }

    #[tokio::test]
    async fn a_vllm_reporting_no_context_serves_without_one() {
        let reserved = dotcore_domain::test_support::ports::reserve_port();

        let error = started_context(
            loopback_endpoint(reserved.port()),
            "fixture-serving-id",
            &Output(""),
        )
        .await
        .expect_err("nothing reported");

        assert!(matches!(error, StartedContextReadError::Unavailable(_)));
        assert_eq!(
            dotcore_domain::diagnostic::diagnostic_chain(&error),
            "engine started context is unavailable: vLLM printed no KV cache size while starting"
        );
    }

    #[test]
    fn a_label_is_read_by_its_exact_name() {
        let line = r#"vllm:cache_config_info{old_kv_cache_size_tokens="7",kv_cache_size_tokens="48000"} 1.0"#;

        assert_eq!(label_value(line, KV_CACHE_TOKENS_LABEL), Some("48000"));
        assert_eq!(label_value(line, "block_size"), None);
    }

    #[tokio::test]
    async fn unsupported_readiness_mode_is_retried() {
        let endpoint = LoopbackEndpoint {
            port_name: "http".to_owned(),
            host_port: 1,
        };
        assert!(matches!(
            is_ready(&endpoint, "fixture", VllmReadinessMode::Unspecified as i32).await,
            Err(EngineProbeError::Unexpected(_))
        ));
    }

    fn models(model_id: &str, max_model_len: u64) -> String {
        format!(
            r#"{{"object":"list","data":[{{"id":"{model_id}","object":"model","max_model_len":{max_model_len}}}]}}"#
        )
    }

    /// Answers each connection with the status and body of the route its request path names, as
    /// long as the test runs.
    async fn serve_paths(routes: Vec<(&'static str, u16, String)>) -> u16 {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("listener");
        let port = listener.local_addr().expect("address").port();
        let routes = std::sync::Arc::new(routes);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut request = [0_u8; 512];
                    let count = stream.read(&mut request).await.expect("request");
                    let request = std::str::from_utf8(&request[..count]).expect("request text");
                    let (_, status, body) = routes
                        .iter()
                        .find(|(path, _, _)| request.starts_with(&format!("GET {path} ")))
                        .expect("known path");
                    let response = format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream
                        .write_all(response.as_bytes())
                        .await
                        .expect("response");
                });
            }
        });
        port
    }

    /// A workload whose whole output, one entry per line, fits in one page.
    struct Output(&'static str);

    impl StartupOutput for Output {
        fn read_page<'a>(
            &'a self,
            _query: dotcore_runtime::RuntimeLogQuery,
        ) -> InferenceFuture<'a, anyhow::Result<dotcore_runtime::RuntimeLogHistory>> {
            let entries = self
                .0
                .lines()
                .map(|line| dotcore_runtime::RuntimeLogEntry {
                    source: dotcore_runtime::RuntimeLogSource {
                        name: "model".to_owned(),
                        label: "Model".to_owned(),
                    },
                    timestamp: std::time::UNIX_EPOCH,
                    stream: dotcore_runtime::RuntimeLogStreamKind::Stdout,
                    content: line.as_bytes().to_vec(),
                    truncated: false,
                })
                .collect();
            Box::pin(std::future::ready(Ok(dotcore_runtime::RuntimeLogHistory {
                entries,
                has_older_output: false,
                candidate_budget_truncated: false,
            })))
        }
    }
}
