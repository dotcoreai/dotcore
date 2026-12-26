//! Binds one oMLX loopback service to the engine-neutral inference contract.
//!
//! The binding performs exactly one transport attempt through the shared OpenAI-compatible
//! loopback transport and preserves cancellation, fallback disposition, streaming, and
//! passthrough response evidence for the router. It recognizes oMLX's refusal of a chat prompt
//! too large for the deployment, so clients learn to shorten the request instead of seeing an
//! engine failure. Its memory guard turning a prompt away or aborting it passes through unchanged,
//! marked as a memory refusal for telemetry.

use std::sync::Arc;

use crate::inference::{EngineInvoker, EngineTransportFactory, InvalidRequest};
use crate::model::engine::loopback_http::{LoopbackInvoker, RejectionClassifiers};

/// Creates endpoint-bound oMLX transport invokers for engine bindings.
pub(crate) struct OmlxTransportFactory;

impl EngineTransportFactory for OmlxTransportFactory {
    fn bind_loopback(&self, port: u16, served_model_id: String) -> Arc<dyn EngineInvoker> {
        LoopbackInvoker::bind(
            port,
            served_model_id,
            super::REQUEST_KINDS,
            RejectionClassifiers {
                chat: Some(classify_chat_rejection),
                decision: None,
                memory: Some(is_memory_refusal),
            },
        )
    }
}

/// Recognizes oMLX's refusal of a chat prompt larger than the deployment's context.
///
/// oMLX names that refusal with OpenAI's error code on an HTTP 400, so the code is matched rather
/// than the message.
fn classify_chat_rejection(status: u16, body: &[u8]) -> Option<InvalidRequest> {
    (status == 400 && error_code(body).as_deref() == Some("context_length_exceeded"))
        .then(InvalidRequest::context_length)
}

/// Recognizes oMLX's memory guard refusing a prompt before prefill or aborting it during prefill,
/// by the error code it names them with.
///
/// The status isn't matched: the guard answers an HTTP 400, an error frame inside an open stream,
/// or, once a kept-alive answer committed to success, an error body after it. Memory pressure the
/// guard doesn't name, such as an admission that stalls, comes as a generic server error and stays
/// an engine error.
fn is_memory_refusal(_status: u16, body: &[u8]) -> bool {
    error_code(body).is_some_and(|code| MEMORY_GUARD_CODES.contains(&code.as_str()))
}

/// The error codes of oMLX's memory guard (`server.py`, `_prefill_memory_openai_error_body`).
const MEMORY_GUARD_CODES: [&str; 2] = ["prefill_memory_exceeded", "prefill_memory_aborted"];

/// The code of an OpenAI-style error body, ignoring the blank padding oMLX sends ahead of a
/// kept-alive answer.
fn error_code(body: &[u8]) -> Option<String> {
    let body = serde_json::from_slice::<serde_json::Value>(body.trim_ascii_start()).ok()?;
    body.pointer("/error/code")?.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;
    use crate::inference::{
        ChatResponse, InferenceAttempt, InferenceError, inference_cancellation, test_support,
    };

    /// oMLX 0.8.5's answer to a prompt above the context per request (`server.py`,
    /// `_ContextLengthExceededError`).
    const OVERSIZED_PROMPT: &str = r#"{"error":{"message":"Prompt is too long: 40010 tokens > 32768 maximum context length","type":"invalid_request_error","param":null,"code":"context_length_exceeded"}}"#;

    /// oMLX 0.8.5's memory guard turning a prompt away before prefill (`server.py`,
    /// `prefill_memory_exceeded_handler`).
    const MEMORY_GUARD_REFUSAL: &str = r#"{"error":{"message":"oMLX prefill memory guard rejected this prompt: Prefill would require ~7.62 GB peak (current 6.44 GB + KV+SDPA 1.19 GB) but the prefill limit is 7.12 GB (dynamic ceiling 8.00 GB - hot cache 512.00 MB - safety margin 384.00 MB).","type":"invalid_request_error","param":null,"code":"prefill_memory_exceeded","omlx_code":"prefill_memory_exceeded","estimated_bytes":8184763018,"limit_bytes":7650410496},"type":"error"}"#;

    /// oMLX 0.8.5's memory guard aborting a prompt it admitted, during prefill (`engine_core.py`).
    const MEMORY_GUARD_ABORT: &str = r#"{"error":{"message":"oMLX prefill memory guard rejected this prompt: Request aborted: process memory limit exceeded (usage 30.2 GB). To continue, set Memory Guard to aggressive, raise the custom memory guard ceiling, free system memory, or compact/reduce context.","type":"invalid_request_error","param":null,"code":"prefill_memory_aborted","omlx_code":"prefill_memory_aborted","limit_bytes":32212254720},"type":"error"}"#;

    /// oMLX 0.8.5's generic answer to a failure inside a stream, such as a stalled admission.
    const SERVER_ERROR: &str =
        r#"{"error":{"message":"Memory admission stalled","type":"server_error"}}"#;

    #[test]
    fn only_a_context_length_refusal_is_an_invalid_request() {
        assert_eq!(
            classify_chat_rejection(400, OVERSIZED_PROMPT.as_bytes()),
            Some(InvalidRequest::context_length())
        );
        for (status, body) in [
            (500, OVERSIZED_PROMPT.as_bytes()),
            (400, MEMORY_GUARD_REFUSAL.as_bytes()),
            (400, b"context_length_exceeded".as_slice()),
        ] {
            assert_eq!(classify_chat_rejection(status, body), None, "{status}");
        }
    }

    #[test]
    fn only_the_memory_guard_codes_are_memory_refusals() {
        let padded = format!("   {MEMORY_GUARD_ABORT}");
        for (status, body) in [
            (400, MEMORY_GUARD_REFUSAL),
            (500, MEMORY_GUARD_REFUSAL),
            (500, MEMORY_GUARD_ABORT),
            (200, padded.as_str()),
        ] {
            assert!(
                is_memory_refusal(status, body.as_bytes()),
                "{status} {body}"
            );
        }
        for (status, body) in [
            (400, OVERSIZED_PROMPT),
            (500, SERVER_ERROR),
            (400, "prefill_memory_exceeded"),
            (
                400,
                r#"{"error":{"message":"m","omlx_code":"prefill_memory_exceeded","code":null}}"#,
            ),
        ] {
            assert!(
                !is_memory_refusal(status, body.as_bytes()),
                "{status} {body}"
            );
        }
    }

    #[tokio::test]
    async fn an_oversized_prompt_fails_as_a_context_length_invalid_request() {
        let attempt = invoke_answering(400, OVERSIZED_PROMPT).await;

        let Err(error) = attempt else {
            panic!("classified refusal");
        };
        assert!(
            matches!(&error, InferenceError::InvalidRequest(invalid) if *invalid == InvalidRequest::context_length()),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_memory_guard_refusal_passes_through_unchanged_and_marked() {
        let attempt = invoke_answering(400, MEMORY_GUARD_REFUSAL).await;

        let Ok(ChatResponse::Passthrough(response)) = attempt else {
            panic!("passthrough response");
        };
        assert_eq!(
            (
                response.status,
                response.body.as_slice(),
                response.memory_refusal
            ),
            (400, MEMORY_GUARD_REFUSAL.as_bytes(), true)
        );
    }

    /// Sends one chat request through an oMLX binding to a loopback engine answering `status`
    /// with the JSON `body`.
    async fn invoke_answering(status: u16, body: &str) -> InferenceAttempt<ChatResponse> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("engine listener");
        let port = listener.local_addr().expect("engine address").port();
        let response = format!(
            "HTTP/1.1 {status} Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let engine = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("engine connection");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            loop {
                let read = std::io::Read::read(&mut stream, &mut buffer).expect("request bytes");
                request.extend_from_slice(&buffer[..read]);
                if read == 0 || request_complete(&request) {
                    break;
                }
            }
            stream.write_all(response.as_bytes()).expect("response");
        });
        let request = test_support::decoded_minimal_chat_request();

        let (_signal, cancellation) = inference_cancellation();
        let attempt = OmlxTransportFactory
            .bind_loopback(port, "served-model".to_owned())
            .invoke(request, cancellation)
            .await;
        engine.join().expect("engine thread");
        attempt
    }

    /// Whether a buffered HTTP request holds its headers and the body they declare.
    fn request_complete(request: &[u8]) -> bool {
        let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            return false;
        };
        let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
        let length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or_default();
        request.len() >= end + 4 + length
    }
}
