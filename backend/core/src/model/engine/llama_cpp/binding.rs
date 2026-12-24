//! Binds one llama.cpp loopback service to the engine-neutral inference contract.
//!
//! The binding performs exactly one transport attempt and preserves cancellation,
//! fallback disposition, streaming, and passthrough response evidence for the router.
//! It recognizes llama.cpp's refusals of a decision or chat prompt too large for the deployment,
//! so clients learn to shorten the request instead of seeing an engine failure. It also marks the
//! chat failure llama.cpp answers when its shared context pool has no room left for a request, so
//! telemetry counts it as a memory refusal.

use std::sync::Arc;

use crate::inference::{EngineInvoker, EngineTransportFactory, InvalidRequest};
use crate::model::engine::loopback_http::{
    LoopbackInvoker, RejectionClassifiers, error_message, matches_format,
};

/// Creates endpoint-bound llama.cpp transport invokers for engine bindings.
pub(crate) struct LlamaCppTransportFactory;

impl EngineTransportFactory for LlamaCppTransportFactory {
    fn bind_loopback(&self, port: u16, served_model_id: String) -> Arc<dyn EngineInvoker> {
        LoopbackInvoker::bind(
            port,
            served_model_id,
            super::REQUEST_KINDS,
            RejectionClassifiers {
                chat: Some(classify_chat_rejection),
                decision: Some(classify_decision_rejection),
                memory: Some(is_memory_refusal),
            },
        )
    }
}

/// Recognizes llama.cpp's refusal of a decision prompt larger than the deployment's context.
///
/// Only an exact status and message match is recognized, so a reworded engine message keeps
/// passing through rather than being misread.
fn classify_decision_rejection(status: u16, body: &[u8]) -> Option<InvalidRequest> {
    classify(&OVERSIZED_PROMPT_REJECTIONS, status, body)
}

/// Recognizes llama.cpp's refusal of a chat prompt larger than the deployment's context.
fn classify_chat_rejection(status: u16, body: &[u8]) -> Option<InvalidRequest> {
    classify(&OVERSIZED_CHAT_REJECTIONS, status, body)
}

/// Recognizes llama.cpp failing a chat request because its context pool has no free cell left
/// for the request's next batch, before or during generation.
///
/// Every slot shares one pool, so the refusal reflects memory taken by the requests running beside
/// it, not a request too long for its own context, which llama.cpp refuses with another message.
/// Only the exact server error is recognized; the generic compute error is left out, since it also
/// covers failures that have nothing to do with memory.
fn is_memory_refusal(status: u16, body: &[u8]) -> bool {
    status == 500 && error_message(body).as_deref() == Some(CONTEXT_POOL_FULL)
}

fn classify(rejections: &[(u16, &str)], status: u16, body: &[u8]) -> Option<InvalidRequest> {
    let message = error_message(body)?;
    rejections
        .iter()
        .any(|(rejected_status, format)| {
            *rejected_status == status && matches_format(&message, format)
        })
        .then(InvalidRequest::context_length)
}

/// llama.cpp's refusals of an oversized decision prompt: the HTTP status it answers with and its
/// message format, where `%d` stands for a token count.
///
/// A prompt larger than the micro-batch is a server error, and one larger than a slot's context
/// is a context-size error (`tools/server/server-context.cpp`).
const OVERSIZED_PROMPT_REJECTIONS: [(u16, &str); 2] = [
    (
        500,
        "input (%d tokens) is too large to process. increase the physical batch size (current batch size: %d)",
    ),
    (
        400,
        "input (%d tokens) is larger than the max context size (%d tokens). skipping",
    ),
];

/// llama.cpp's message when decoding finds no memory slot for a batch in its context pool, sent
/// as a server error to every request being processed (`tools/server/server-context.cpp`).
const CONTEXT_POOL_FULL: &str = "Context size has been exceeded.";

/// llama.cpp's refusal of a chat prompt larger than a slot's context: the HTTP status it answers
/// with and its message format (`tools/server/server-context.cpp`).
const OVERSIZED_CHAT_REJECTIONS: [(u16, &str); 1] = [(
    400,
    "request (%d tokens) exceeds the available context size (%d tokens), try increasing it",
)];

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::inference::v1::{
        ChatMessage, ChatMessageRole, ChatRequest, DecisionContentPart, DecisionPredicate,
        DecisionQuestion, DecisionRequest, chat_message, decision_content_part::Content,
        decision_question::Kind,
    };
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    use super::*;
    use crate::inference::{
        ChatResponse, DecisionResponse, InferenceAttempt, InferenceError, inference_cancellation,
    };

    const BATCH_REJECTION: &str = r#"{"error":{"code":500,"message":"input (5000 tokens) is too large to process. increase the physical batch size (current batch size: 4096)","type":"server_error"}}"#;

    /// llama.cpp's refusal of a chat prompt over a 131072-token context, as it answered.
    const CHAT_CONTEXT_REJECTION: &str = r#"{"error":{"code":400,"message":"request (140016 tokens) exceeds the available context size (131072 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":140016,"n_ctx":131072}}"#;

    const CONTEXT_REJECTION: &str = r#"{"error":{"code":400,"message":"input (5000 tokens) is larger than the max context size (4096 tokens). skipping","type":"exceed_context_size_error","n_prompt_tokens":5000,"n_ctx":4096}}"#;

    /// llama.cpp's error when its context pool has no room left for a batch
    /// (`format_error_response` in `tools/server/server-common.cpp`).
    const POOL_FULL: &str =
        r#"{"code":500,"message":"Context size has been exceeded.","type":"server_error"}"#;

    /// llama.cpp's error for a failed batch computation, whatever its cause.
    const COMPUTE_ERROR: &str = r#"{"code":500,"message":"Compute error.","type":"server_error"}"#;

    #[tokio::test]
    async fn oversized_decision_rejections_fail_as_context_length_invalid_requests() {
        for (status, body) in [(500, BATCH_REJECTION), (400, CONTEXT_REJECTION)] {
            let attempt = decide(respond(status, body)).await;

            assert!(
                matches!(
                    attempt,
                    Err(InferenceError::InvalidRequest(error)) if error == InvalidRequest::context_length()
                ),
                "a {status} oversized-prompt rejection must be an invalid request"
            );
        }
    }

    #[tokio::test]
    async fn oversized_prompt_messages_with_another_status_pass_through_unchanged() {
        for (status, body) in [(400, BATCH_REJECTION), (500, CONTEXT_REJECTION)] {
            let attempt = decide(respond(status, body)).await;

            assert_passthrough(attempt, status, body);
        }
    }

    #[tokio::test]
    async fn other_decision_rejections_pass_through_unchanged() {
        for (status, body) in [
            (
                500,
                r#"{"error":{"code":500,"message":"the current context does not support logits computation. skipping","type":"server_error"}}"#,
            ),
            (
                500,
                r#"{"error":{"code":500,"message":"input (many tokens) is too large to process. increase the physical batch size (current batch size: 4096)","type":"server_error"}}"#,
            ),
            (
                500,
                r#"{"error":{"code":500,"message":"input (5000 tokens) is too large to process. increase the physical batch size (current batch size: 4096). retry","type":"server_error"}}"#,
            ),
            (500, "input (5000 tokens) is too large to process."),
        ] {
            let attempt = decide(respond(status, body)).await;

            assert_passthrough(attempt, status, body);
        }
    }

    #[tokio::test]
    async fn oversized_chat_rejections_fail_as_context_length_invalid_requests() {
        for stream in [false, true] {
            let attempt = chat(respond(400, CHAT_CONTEXT_REJECTION), stream).await;

            assert!(
                matches!(
                    attempt,
                    Err(InferenceError::InvalidRequest(error)) if error == InvalidRequest::context_length()
                ),
                "an oversized chat prompt (stream {stream}) must be an invalid request"
            );
        }
    }

    #[tokio::test]
    async fn other_chat_rejections_pass_through_unchanged() {
        for (status, body) in [
            (500, CHAT_CONTEXT_REJECTION),
            (500, BATCH_REJECTION),
            (400, CONTEXT_REJECTION),
        ] {
            let attempt = chat(respond(status, body), false).await;

            let Ok(ChatResponse::Passthrough(passthrough)) = attempt else {
                panic!("a chat {status} rejection must pass through: {body}");
            };
            assert_eq!(
                (passthrough.status, passthrough.body),
                (status, body.as_bytes().to_vec())
            );
        }
    }

    #[test]
    fn only_a_full_context_pool_is_a_memory_refusal() {
        let error = |body: &str| format!(r#"{{"error":{body}}}"#);

        assert!(is_memory_refusal(500, error(POOL_FULL).as_bytes()));
        for (status, body) in [
            (400, error(POOL_FULL)),
            (500, error(COMPUTE_ERROR)),
            (
                500,
                error(
                    r#"{"code":500,"message":"Context size has been exceeded","type":"server_error"}"#,
                ),
            ),
            (400, CHAT_CONTEXT_REJECTION.to_owned()),
            (500, "Context size has been exceeded.".to_owned()),
        ] {
            assert!(
                !is_memory_refusal(status, body.as_bytes()),
                "{status} {body}"
            );
        }
    }

    #[tokio::test]
    async fn a_full_context_pool_passes_through_unchanged_and_marked() {
        let body = format!(r#"{{"error":{POOL_FULL}}}"#);
        for stream in [false, true] {
            let attempt = chat(respond(500, &body), stream).await;

            let Ok(ChatResponse::Passthrough(passthrough)) = attempt else {
                panic!("a full context pool (stream {stream}) must pass through");
            };
            assert_eq!(
                (
                    passthrough.status,
                    passthrough.body,
                    passthrough.memory_refusal
                ),
                (500, body.as_bytes().to_vec(), true),
                "stream {stream}"
            );
        }
    }

    #[tokio::test]
    async fn a_full_context_pool_ending_a_stream_is_a_marked_engine_error() {
        // llama.cpp opens the stream without data when a prompt starts, sends the role chunk with
        // the first token, and ends the stream with an error frame.
        let role = r#"data: {"choices":[{"finish_reason":null,"index":0,"delta":{"role":"assistant","content":null}}],"created":7,"id":"chatcmpl-a","model":"served","object":"chat.completion.chunk"}"#;
        let token = r#"data: {"choices":[{"finish_reason":null,"index":0,"delta":{"content":"Hi"}}],"created":7,"id":"chatcmpl-a","model":"served","object":"chat.completion.chunk"}"#;
        for (case, frames, memory_refusal) in [
            ("during prefill", vec![POOL_FULL], true),
            ("during generation", vec![role, token, POOL_FULL], true),
            ("compute error", vec![role, token, COMPUTE_ERROR], false),
        ] {
            let body = frames
                .iter()
                .map(|frame| match frame.strip_prefix("data: ") {
                    Some(_) => format!("{frame}\n\n"),
                    None => format!("data: {{\"error\":{frame}}}\n\n"),
                })
                .collect::<String>();
            let Ok(ChatResponse::Stream(mut events)) = chat(respond_stream(&body), true).await
            else {
                panic!("{case}: the stream opens");
            };

            let error = loop {
                match events.recv().await {
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break error,
                    None => panic!("{case}: the stream must end with its error"),
                }
            };
            assert_eq!(
                (error.is_memory_refusal(), error.stage()),
                (memory_refusal, "engine_error"),
                "{case}"
            );
        }
    }

    /// Sends one chat request through a llama.cpp binding whose engine answers `response`.
    async fn chat(response: String, stream: bool) -> InferenceAttempt<ChatResponse> {
        let (port, engine) = serve(response).await;
        let invoker = LlamaCppTransportFactory.bind_loopback(port, "served".to_owned());

        let attempt = invoker
            .invoke(
                ChatRequest {
                    stream: Some(stream),
                    ..chat_request()
                },
                inference_cancellation().1,
            )
            .await;
        engine.await.expect("engine task");
        attempt
    }

    /// Decides one request through a llama.cpp binding whose engine answers `response`.
    async fn decide(response: String) -> InferenceAttempt<DecisionResponse> {
        let (port, engine) = serve(response).await;
        let invoker = LlamaCppTransportFactory.bind_loopback(port, "served".to_owned());

        let attempt = invoker
            .invoke_decision(decision_request(), inference_cancellation().1)
            .await;
        engine.await.expect("engine task");
        attempt
    }

    fn assert_passthrough(attempt: InferenceAttempt<DecisionResponse>, status: u16, body: &str) {
        let Ok(DecisionResponse::Passthrough(passthrough)) = attempt else {
            panic!("a {status} rejection must pass through: {body}");
        };
        assert_eq!(
            (passthrough.status, passthrough.body),
            (status, body.as_bytes().to_vec())
        );
    }

    /// Serves one canned `response` on a loopback port to the first request.
    async fn serve(response: String) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("engine listener");
        let port = listener.local_addr().expect("engine address").port();
        let engine = tokio::spawn(async move {
            let (mut connection, _) = listener.accept().await.expect("engine connection");
            crate::model::engine::test_support::http::read_request(&mut connection).await;
            connection
                .write_all(response.as_bytes())
                .await
                .expect("engine response");
        });
        (port, engine)
    }

    /// An open event stream carrying the SSE `body`, closed when it ends.
    fn respond_stream(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        )
    }

    fn respond(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn decision_request() -> DecisionRequest {
        DecisionRequest {
            model_id: "decisions".to_owned(),
            state: vec![DecisionContentPart {
                content: Some(Content::TextContent("ticket".to_owned())),
            }],
            questions: vec![DecisionQuestion {
                name: "urgent".to_owned(),
                instructions: vec![DecisionContentPart {
                    content: Some(Content::TextContent("Is it urgent?".to_owned())),
                }],
                kind: Some(Kind::Predicate(DecisionPredicate::default())),
            }],
        }
    }

    fn chat_request() -> ChatRequest {
        ChatRequest {
            model_id: "chat".to_owned(),
            messages: vec![ChatMessage {
                role: ChatMessageRole::User as i32,
                content: Some(chat_message::Content::TextContent("hello".to_owned())),
                ..Default::default()
            }],
            stream: Some(false),
            ..Default::default()
        }
    }
}
