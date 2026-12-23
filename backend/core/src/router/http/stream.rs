//! OpenAI chat and Responses API SSE stream framing.

use dotcore_proto::dotcore::inference::v1::ChatStreamEvent;
use tokio::io::AsyncWrite;

use super::{
    errors::OpenAiWriteError,
    response::{
        CancellableWrite, ResponseWrite, write_bytes_cancellable, write_cancelled_before_headers,
        write_openai_response_cancellable,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StreamWriteOutcome {
    Complete,

    Cancelled(crate::router::cancellation::RequestCancellationReason),

    /// The stream failed with a safe kind and stage, before or after its response was committed;
    /// `status` is the HTTP status the client received. `memory_refusal` says whether the engine
    /// refused or failed it for lack of memory, which changes nothing the client receives.
    Failed {
        error_kind: &'static str,
        failure_stage: &'static str,
        committed: bool,
        status: u16,
        memory_refusal: bool,
    },
}

pub(super) async fn write_openai_stream<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut events: EventReceiver,
    mut cancellation: crate::router::cancellation::RequestCancellation,
    admitted_route_name: String,
    include_usage: bool,
    observe: &mut (dyn FnMut(&ChatStreamEvent) + Send),
) -> Result<StreamWriteOutcome, OpenAiWriteError> {
    let mut committed = false;
    let mut encoder = crate::router::openai::StreamEncoder::new(admitted_route_name, include_usage);
    loop {
        let event = tokio::select! { biased; reason = cancellation.cancelled() => return end_stream(writer, reason, committed).await, event = events.recv() => event };
        let Some(event) = event else {
            return if committed {
                write_stream_bytes(writer, b"data: [DONE]\n\n", &mut cancellation).await
            } else {
                Ok(StreamWriteOutcome::Complete)
            };
        };
        let event = match event {
            Ok(event) => event,
            Err(crate::inference::InferenceError::Cancelled(reason)) => {
                return end_stream(writer, reason, committed).await;
            }
            Err(error) => {
                return write_stream_failure(
                    writer,
                    StreamFailure::from_error(&error, chat_failure_frame(&error)),
                    &mut cancellation,
                    committed,
                )
                .await;
            }
        };
        observe(&event);
        let Some(frame) = encoder.encode(event) else {
            continue;
        };
        if !committed {
            if let Some(outcome) = write_stream_start(writer, &frame, &mut cancellation).await? {
                return Ok(outcome);
            }
            committed = true;
        } else if !matches!(
            write_bytes_cancellable(writer, &frame, &mut cancellation).await?,
            CancellableWrite::Complete
        ) {
            return Ok(cancelled(&cancellation));
        }
    }
}

pub(super) async fn write_responses_stream<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut events: EventReceiver,
    mut cancellation: crate::router::cancellation::RequestCancellation,
    admitted_route_name: String,
    namespaces: &crate::router::openai::ToolNamespaces,
    observe: &mut (dyn FnMut(&ChatStreamEvent) + Send),
) -> Result<StreamWriteOutcome, OpenAiWriteError> {
    let mut committed = false;
    let mut encoder =
        crate::router::openai::responses::StreamEncoder::new(admitted_route_name, namespaces);
    loop {
        let event = tokio::select! { biased; reason = cancellation.cancelled() => return end_stream(writer, reason, committed).await, event = events.recv() => event };
        let Some(event) = event else {
            return Ok(StreamWriteOutcome::Complete);
        };
        let failure_frame = crate::router::openai::responses::stream_error_frame;
        let frames = match event.map(|event| {
            observe(&event);
            encoder.encode(event)
        }) {
            Ok(Ok(frames)) => frames,
            Ok(Err(_)) => {
                return write_stream_failure(
                    writer,
                    StreamFailure::invalid_engine_response("unexpected_choice", failure_frame()),
                    &mut cancellation,
                    committed,
                )
                .await;
            }
            Err(crate::inference::InferenceError::Cancelled(reason)) => {
                return end_stream(writer, reason, committed).await;
            }
            Err(error) => {
                return write_stream_failure(
                    writer,
                    StreamFailure::responses(&error, responses_failure_frame(&error)),
                    &mut cancellation,
                    committed,
                )
                .await;
            }
        };
        for frame in frames {
            if !committed {
                if let Some(outcome) = write_stream_start(writer, &frame, &mut cancellation).await?
                {
                    return Ok(outcome);
                }
                committed = true;
            } else if !matches!(
                write_bytes_cancellable(writer, &frame, &mut cancellation).await?,
                CancellableWrite::Complete
            ) {
                return Ok(cancelled(&cancellation));
            }
        }
    }
}

async fn end_stream<W: AsyncWrite + Unpin>(
    writer: &mut W,
    reason: crate::router::cancellation::RequestCancellationReason,
    committed: bool,
) -> Result<StreamWriteOutcome, OpenAiWriteError> {
    if !committed
        && reason == crate::router::cancellation::RequestCancellationReason::CredentialEnded
    {
        write_cancelled_before_headers(writer, reason).await?;
    }
    Ok(StreamWriteOutcome::Cancelled(reason))
}
type EventReceiver =
    tokio::sync::mpsc::Receiver<Result<ChatStreamEvent, crate::inference::InferenceError>>;

/// A terminal stream failure: its public answer before commit and its SSE frame after commit.
struct StreamFailure {
    error_kind: &'static str,
    failure_stage: &'static str,
    response: crate::router::openai::OpenAiResponse,
    frame: Vec<u8>,
    memory_refusal: bool,
}

impl StreamFailure {
    fn from_error(error: &crate::inference::InferenceError, frame: Vec<u8>) -> Self {
        let failure_stage = error.stage();
        match error {
            crate::inference::InferenceError::InvalidRequest(invalid) => Self {
                error_kind: "invalid_request",
                failure_stage,
                response: crate::router::openai::request_error(*invalid),
                frame,
                memory_refusal: false,
            },
            crate::inference::InferenceError::UnsupportedCapability => Self {
                error_kind: "unsupported_capability",
                failure_stage,
                response: crate::router::openai::image_unsupported_capability(),
                frame,
                memory_refusal: false,
            },
            _ => {
                let mut failure = match engine_stream_error(error) {
                    Some(engine) => Self {
                        error_kind: "upstream",
                        failure_stage,
                        response: crate::router::openai::upstream(
                            engine.status,
                            Vec::new(),
                            engine.body.clone(),
                        ),
                        frame,
                        memory_refusal: false,
                    },
                    None => Self::invalid_engine_response(failure_stage, frame),
                };
                failure.memory_refusal = error.is_memory_refusal();
                failure
            }
        }
    }

    /// A Responses stream failure, which answers a context refusal as a stream carrying the
    /// failure even before the stream starts.
    fn responses(error: &crate::inference::InferenceError, frame: Vec<u8>) -> Self {
        match error {
            crate::inference::InferenceError::InvalidRequest(invalid)
                if invalid.category == crate::inference::InvalidRequestCategory::ContextLength =>
            {
                Self {
                    error_kind: "invalid_request",
                    failure_stage: error.stage(),
                    response: crate::router::openai::responses::context_length_stream_response(),
                    frame: crate::router::openai::responses::context_length_stream_frame(),
                    memory_refusal: false,
                }
            }
            _ => Self::from_error(error, frame),
        }
    }

    fn invalid_engine_response(failure_stage: &'static str, frame: Vec<u8>) -> Self {
        Self {
            error_kind: "upstream",
            failure_stage,
            response: engine_failure_response(failure_stage),
            frame,
            memory_refusal: false,
        }
    }
}

/// The terminal Chat SSE frame for a stream failure, carrying the engine's message when its
/// error frame has one.
fn chat_failure_frame(error: &crate::inference::InferenceError) -> Vec<u8> {
    match engine_stream_error(error) {
        Some(engine) => {
            crate::router::openai::engine_stream_error_frame(engine.status, &engine.body)
        }
        None => crate::router::openai::stream_error_frame(),
    }
}

/// The terminal Responses SSE frame for a stream failure, carrying the engine's message when its
/// error frame has one.
fn responses_failure_frame(error: &crate::inference::InferenceError) -> Vec<u8> {
    match engine_stream_error(error) {
        Some(engine) => crate::router::openai::responses::engine_stream_error_frame(&engine.body),
        None => crate::router::openai::responses::stream_error_frame(),
    }
}

/// The error frame an engine sent in place of a stream chunk, when that is what failed the stream.
fn engine_stream_error(
    error: &crate::inference::InferenceError,
) -> Option<&crate::inference::openai_compatible_codec::StreamErrorFrame> {
    let crate::inference::InferenceError::Provider(source) = error else {
        return None;
    };
    source.chain().find_map(|cause| {
        match cause.downcast_ref::<crate::inference::TransportError>()? {
            crate::inference::TransportError::EngineStreamError(frame) => Some(frame),
            _ => None,
        }
    })
}

/// Projects an engine failure before commit, telling an unreachable engine apart from an
/// invalid engine response without exposing the engine's details.
pub(super) fn engine_failure_response(
    failure_stage: &str,
) -> crate::router::openai::OpenAiResponse {
    match failure_stage {
        "connect" => crate::router::openai::engine_unreachable(),
        _ => crate::router::openai::adapter_error(),
    }
}

async fn write_stream_failure<W: AsyncWrite + Unpin>(
    writer: &mut W,
    failure: StreamFailure,
    cancellation: &mut crate::router::cancellation::RequestCancellation,
    committed: bool,
) -> Result<StreamWriteOutcome, OpenAiWriteError> {
    let outcome = StreamWriteOutcome::Failed {
        error_kind: failure.error_kind,
        failure_stage: failure.failure_stage,
        committed,
        // A committed stream already answered 200; otherwise the failure's own answer is sent.
        status: if committed {
            200
        } else {
            failure.response.status
        },
        memory_refusal: failure.memory_refusal,
    };
    if committed {
        return match write_bytes_cancellable(writer, &failure.frame, cancellation).await? {
            CancellableWrite::Complete => Ok(outcome),
            CancellableWrite::CancelledBeforeWrite(_) | CancellableWrite::CancelledAfterWrite => {
                Ok(cancelled(cancellation))
            }
        };
    }
    Ok(
        match write_openai_response_cancellable(writer, failure.response, cancellation.clone())
            .await?
        {
            ResponseWrite::Complete => outcome,
            ResponseWrite::Replaced { reason, .. } | ResponseWrite::Interrupted(reason) => {
                StreamWriteOutcome::Cancelled(reason)
            }
        },
    )
}

async fn write_stream_start<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &[u8],
    cancellation: &mut crate::router::cancellation::RequestCancellation,
) -> Result<Option<StreamWriteOutcome>, OpenAiWriteError> {
    let mut bytes =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_vec();
    bytes.extend_from_slice(frame);
    match write_bytes_cancellable(writer, &bytes, cancellation).await? {
        CancellableWrite::Complete => Ok(None),
        CancellableWrite::CancelledBeforeWrite(reason) => {
            write_cancelled_before_headers(writer, reason).await?;
            Ok(Some(StreamWriteOutcome::Cancelled(reason)))
        }
        CancellableWrite::CancelledAfterWrite => Ok(Some(cancelled(cancellation))),
    }
}

async fn write_stream_bytes<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
    cancellation: &mut crate::router::cancellation::RequestCancellation,
) -> Result<StreamWriteOutcome, OpenAiWriteError> {
    match write_bytes_cancellable(writer, bytes, cancellation).await? {
        CancellableWrite::Complete => Ok(StreamWriteOutcome::Complete),
        CancellableWrite::CancelledBeforeWrite(_) | CancellableWrite::CancelledAfterWrite => {
            Ok(cancelled(cancellation))
        }
    }
}

fn cancelled(
    cancellation: &crate::router::cancellation::RequestCancellation,
) -> StreamWriteOutcome {
    StreamWriteOutcome::Cancelled(
        cancellation
            .reason()
            .unwrap_or(crate::router::cancellation::RequestCancellationReason::ClientDisconnected),
    )
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::inference::v1::{
        ChatMessageRole, ChatStreamStarted, ChatTextDelta, chat_stream_event::Event,
        chat_text_delta,
    };
    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::{mpsc, watch},
        time::{Duration, timeout},
    };

    use super::*;
    use crate::{
        inference::{InferenceError, TransportError, openai_compatible_codec::StreamErrorFrame},
        router::cancellation::{RequestCancellation, RequestCancellationReason},
        serving_state::ServingTargetsRevocationReason,
    };

    #[tokio::test]
    async fn chat_stream_failure_before_start_emits_a_safe_openai_error_response() {
        let (mut client, mut writer) = connected_writer().await;
        let (sender, receiver) = mpsc::channel(1);
        sender
            .send(Err(InferenceError::provider(
                "private endpoint https://provider.example/v1 model private-model key secret",
            )))
            .await
            .expect("stream receiver");
        drop(sender);

        let result = write_openai_stream(
            &mut writer,
            receiver,
            uncancelled(),
            "fixture-route".to_owned(),
            true,
            &mut |_| {},
        )
        .await;
        writer.shutdown().await.expect("stream writer shutdown");
        let body = read_stream(&mut client).await;

        assert_eq!(
            result.expect("stream write"),
            StreamWriteOutcome::Failed {
                error_kind: "upstream",
                failure_stage: "upstream",
                committed: false,
                status: 502,
                memory_refusal: false,
            }
        );
        assert_eq!(
            response_body(&body),
            json!({"error":{"message":"The inference engine returned an invalid response.","type":"upstream_error","param":null,"code":null}})
        );
        assert!(!body.contains("provider.example"));
        assert!(!body.contains("private-model"));
        assert!(!body.contains("secret"));
        assert!(!body.contains("[DONE]"));
    }

    #[tokio::test]
    async fn responses_stream_failure_before_start_emits_a_safe_openai_error_response() {
        let (mut client, mut writer) = connected_writer().await;
        let (sender, receiver) = mpsc::channel(1);
        sender
            .send(Err(InferenceError::provider(
                "private endpoint https://provider.example/v1 model private-model key secret",
            )))
            .await
            .expect("stream receiver");
        drop(sender);

        let result = write_responses_stream(
            &mut writer,
            receiver,
            uncancelled(),
            "fixture-route".to_owned(),
            &crate::router::openai::ToolNamespaces::default(),
            &mut |_| {},
        )
        .await;
        writer.shutdown().await.expect("stream writer shutdown");
        let body = read_stream(&mut client).await;

        assert_eq!(
            result.expect("stream write"),
            StreamWriteOutcome::Failed {
                error_kind: "upstream",
                failure_stage: "upstream",
                committed: false,
                status: 502,
                memory_refusal: false,
            }
        );
        assert_eq!(
            response_body(&body),
            json!({"error":{"message":"The inference engine returned an invalid response.","type":"upstream_error","param":null,"code":null}})
        );
        assert!(!body.contains("provider.example"));
        assert!(!body.contains("private-model"));
        assert!(!body.contains("secret"));
    }

    #[tokio::test]
    async fn responses_stream_context_refusal_before_start_is_a_failed_event() {
        let (mut client, mut writer) = connected_writer().await;
        let (sender, receiver) = mpsc::channel(1);
        sender
            .send(Err(InferenceError::InvalidRequest(
                crate::inference::InvalidRequest::context_length(),
            )))
            .await
            .expect("stream receiver");
        drop(sender);

        let result = write_responses_stream(
            &mut writer,
            receiver,
            uncancelled(),
            "fixture-route".to_owned(),
            &crate::router::openai::ToolNamespaces::default(),
            &mut |_| {},
        )
        .await;
        writer.shutdown().await.expect("stream writer shutdown");
        let body = read_stream(&mut client).await;

        assert_eq!(
            result.expect("stream write"),
            StreamWriteOutcome::Failed {
                error_kind: "invalid_request",
                failure_stage: "invalid_request",
                committed: false,
                status: 200,
                memory_refusal: false,
            }
        );
        let (head, events) = body.split_once("\r\n\r\n").expect("HTTP response");
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert_eq!(
            events.as_bytes(),
            crate::router::openai::responses::context_length_stream_frame()
        );
        assert!(events.contains(r#""code":"context_length_exceeded""#));
    }

    #[tokio::test]
    async fn an_engine_error_frame_before_start_answers_its_classified_rejection_or_the_engines_message()
     {
        let cases = [
            (
                InferenceError::InvalidRequest(crate::inference::InvalidRequest::context_length()),
                StreamWriteOutcome::Failed {
                    error_kind: "invalid_request",
                    failure_stage: "invalid_request",
                    committed: false,
                    status: 400,
                    memory_refusal: false,
                },
                "HTTP/1.1 400 Bad Request\r\n",
                json!({"error":{"message":"The request is larger than the deployment's context.","type":"invalid_request_error","param":null,"code":"context_length_exceeded"}}),
            ),
            (
                engine_stream_error(),
                StreamWriteOutcome::Failed {
                    error_kind: "upstream",
                    failure_stage: "engine_error",
                    committed: false,
                    status: 400,
                    memory_refusal: false,
                },
                "HTTP/1.1 400 Bad Request\r\n",
                json!({"error":{"message":"prompt is too long","type":"upstream_error","param":null,"code":null}}),
            ),
            (
                TransportError::EngineStreamError(StreamErrorFrame {
                    status: 500,
                    body: br#"{"error":{"type":"server_error","detail":"private detail"}}"#
                        .to_vec(),
                })
                .into(),
                StreamWriteOutcome::Failed {
                    error_kind: "upstream",
                    failure_stage: "engine_error",
                    committed: false,
                    status: 502,
                    memory_refusal: false,
                },
                "HTTP/1.1 502 Bad Gateway\r\n",
                json!({"error":{"message":"The inference engine rejected the request.","type":"upstream_error","param":null,"code":null}}),
            ),
        ];
        for (error, expected_outcome, status_line, expected_body) in cases {
            let (mut client, mut writer) = connected_writer().await;
            let (sender, receiver) = mpsc::channel(1);
            sender.send(Err(error)).await.expect("stream receiver");
            drop(sender);

            let result = write_openai_stream(
                &mut writer,
                receiver,
                uncancelled(),
                "fixture-route".to_owned(),
                false,
                &mut |_| {},
            )
            .await;
            writer.shutdown().await.expect("stream writer shutdown");
            let body = read_stream(&mut client).await;

            assert_eq!(result.expect("stream write"), expected_outcome);
            assert!(body.starts_with(status_line), "{body}");
            assert_eq!(response_body(&body), expected_body);
            assert!(!body.contains("private detail"));
        }
    }

    #[tokio::test]
    async fn an_engine_error_frame_after_start_ends_the_committed_stream_with_the_safe_frame() {
        let (mut client, mut writer) = connected_writer().await;
        let (sender, receiver) = mpsc::channel(3);
        for event in [
            Event::Started(ChatStreamStarted {
                completion_id: "chatcmpl_failed".to_owned(),
                model_id: "served-model".to_owned(),
                created_at_unix_seconds: 7,
            }),
            Event::TextDelta(ChatTextDelta {
                choice_index: 0,
                role: Some(ChatMessageRole::Assistant as i32),
                content: Some(chat_text_delta::Content::TextContent("Hi".to_owned())),
            }),
        ] {
            sender
                .send(Ok(ChatStreamEvent { event: Some(event) }))
                .await
                .expect("stream receiver");
        }
        sender
            .send(Err(engine_stream_error()))
            .await
            .expect("stream receiver");
        drop(sender);

        let result = write_openai_stream(
            &mut writer,
            receiver,
            uncancelled(),
            "fixture-route".to_owned(),
            false,
            &mut |_| {},
        )
        .await;
        writer.shutdown().await.expect("stream writer shutdown");
        let body = read_stream(&mut client).await;

        assert_eq!(
            result.expect("stream write"),
            StreamWriteOutcome::Failed {
                error_kind: "upstream",
                failure_stage: "engine_error",
                committed: true,
                status: 200,
                memory_refusal: false,
            }
        );
        let (head, frames) = body.split_once("\r\n\r\n").expect("HTTP response");
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert_eq!(
            frames,
            concat!(
                r#"data: {"choices":[],"created":7,"id":"chatcmpl_failed","model":"fixture-route","object":"chat.completion.chunk"}"#,
                "\n\n",
                r#"data: {"choices":[{"delta":{"content":"Hi","role":"assistant"},"finish_reason":null,"index":0}],"created":7,"id":"chatcmpl_failed","model":"fixture-route","object":"chat.completion.chunk"}"#,
                "\n\n",
                r#"data: {"error":{"code":null,"message":"prompt is too long","param":null,"type":"upstream_error"}}"#,
                "\n\n",
            )
        );
    }

    #[tokio::test]
    async fn a_failure_answer_cancelled_before_its_write_reports_the_cancellation() {
        let (mut client, mut writer) = connected_writer().await;
        let (_client, client_cancellation) =
            watch::channel(Some(RequestCancellationReason::RequestTimedOut));
        let (_route, route) = watch::channel::<Option<ServingTargetsRevocationReason>>(None);
        let mut cancellation = RequestCancellation::new(client_cancellation, route);

        let outcome = write_stream_failure(
            &mut writer,
            StreamFailure::from_error(
                &InferenceError::provider("broken"),
                crate::router::openai::stream_error_frame(),
            ),
            &mut cancellation,
            false,
        )
        .await;
        writer.shutdown().await.expect("stream writer shutdown");
        let body = read_stream(&mut client).await;

        assert_eq!(
            outcome.expect("stream write"),
            StreamWriteOutcome::Cancelled(RequestCancellationReason::RequestTimedOut)
        );
        assert!(body.starts_with("HTTP/1.1 504 Gateway Timeout\r\n"));
    }

    async fn connected_writer() -> (tokio::net::TcpStream, tokio::net::tcp::OwnedWriteHalf) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let client = tokio::net::TcpStream::connect(address)
            .await
            .expect("client");
        let (server, _) = listener.accept().await.expect("server");
        let (_, writer) = server.into_split();
        (client, writer)
    }

    async fn read_stream(client: &mut tokio::net::TcpStream) -> String {
        let mut bytes = Vec::new();
        timeout(Duration::from_secs(1), client.read_to_end(&mut bytes))
            .await
            .expect("stream body read timed out")
            .expect("stream body");
        String::from_utf8(bytes).expect("UTF-8 stream")
    }

    fn response_body(body: &str) -> Value {
        let (_, body) = body.split_once("\r\n\r\n").expect("HTTP response body");
        serde_json::from_str(body).expect("OpenAI response JSON")
    }

    /// The failure the OpenAI-compatible transport reports for an engine's error frame.
    fn engine_stream_error() -> InferenceError {
        TransportError::EngineStreamError(StreamErrorFrame {
            status: 400,
            body: br#"{"error":{"message":"prompt is too long","code":400}}"#.to_vec(),
        })
        .into()
    }

    fn uncancelled() -> RequestCancellation {
        let (_client, client) = watch::channel(None);
        let (_route, route) = watch::channel::<Option<ServingTargetsRevocationReason>>(None);
        RequestCancellation::new(client, route)
    }
}
