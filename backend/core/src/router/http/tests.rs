//! HTTP parsing, response-byte, and SSE compatibility tests.

use std::{sync::Arc, time::Duration};

use dotcore_domain::clock::Clock;
use dotcore_domain::test_support::tracing::{Record, capture_records, capture_records_async};
use dotcore_observability::{
    MetricRecord, RecentRequest, RecentRequestHistory, RecentRequestHistoryConfig,
    RecentRequestKey, RecentRequestRecorder, RecentRequestScope, RecentRequestState, RecordValue,
    labels::LabelSet,
    test_support::{CapturingRecorder, CapturingRequestRecorder},
};
use dotcore_proto::dotcore::catalog::v1::InferenceRequestKind;
use dotcore_proto::dotcore::inference::v1::{
    ChatCompletionChoice, ChatCompletionResult, ChatStreamEvent, ChatStreamStarted, ChatTextDelta,
    TokenUsage, chat_stream_event::Event, chat_text_delta,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, watch},
};

use super::{
    connection::{
        ChatRoute, OpenAiRoute, answered_attempt_end, fallback_exhausted_response,
        log_fallback_exhausted, log_target_attempt, record_stream, record_written_response,
        selection_response, stream_attempt_end, write_response,
    },
    errors::OpenAiWriteError,
    policy::RequestHeadPolicy,
    request::{OpenAiRequestHead, parse_openai_request_head},
    response::{ResponseWrite, openai_response_bytes, write_openai_response_cancellable},
    stream::{StreamWriteOutcome, write_openai_stream, write_responses_stream},
};
use crate::serving_state::deployment_id_for_test;
use crate::{
    inference::{ChatResponse, InferenceError, InferenceResponse},
    router::{
        cancellation::{RequestCancellation, RequestCancellationReason},
        metrics::RequestOutcome,
        metrics::{
            ATTEMPT_DECODE_RATE, ATTEMPT_DECODE_TIME, ATTEMPT_DECODE_TOKENS, ATTEMPT_DURATION,
            ATTEMPT_PREFILL_RATE, ATTEMPT_TTFT, ATTEMPTS, REQUEST_DURATION, REQUEST_FALLBACKS,
            REQUEST_IN_FLIGHT, REQUEST_TTFT, REQUEST_WAIT, REQUESTS, TOKENS_CACHED_PROMPT,
            TOKENS_COMPLETION, TOKENS_PROMPT, USAGE_MISSING,
        },
        peer_service::test_support::{DEPLOYMENT, GENERATION, Script, WORKER_NODE_ID},
        selection::TargetSelectionError,
    },
    serving_state::{
        ServingTargetsRevocationReason,
        activity::{ActivityTracker, CloseOwner, CloseRefusal, DeploymentActivity},
    },
};

#[test]
fn two_target_fallback_attempts_are_distinct_and_do_not_mutate_request_context() {
    let (_, records, output) = capture_records(|| {
        let span = tracing::info_span!(
            "inference_request",
            model_id = "model",
            status = tracing::field::Empty,
        );
        log_target_attempt(&span, "route", "primary", 0, 0);
        log_target_attempt(&span, "route", "fallback", 1, 1);
        drop(span);
    });

    let attempts = records
        .iter()
        .filter_map(|record| match record {
            Record::Event { fields, .. }
                if fields.get("event_kind") == Some(&"\"inference_target_attempt\"".to_owned()) =>
            {
                Some(fields)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(attempts.len(), 2);
    assert_eq!(
        attempts[0].get("deployment_id"),
        Some(&"primary".to_owned())
    );
    assert_eq!(
        attempts[0].get("fallback_group_index"),
        Some(&"0".to_owned())
    );
    assert_eq!(attempts[0].get("attempt_index"), Some(&"0".to_owned()));
    assert_eq!(
        attempts[1].get("deployment_id"),
        Some(&"fallback".to_owned())
    );
    assert_eq!(
        attempts[1].get("fallback_group_index"),
        Some(&"1".to_owned())
    );
    assert_eq!(attempts[1].get("attempt_index"), Some(&"1".to_owned()));

    let close = output
        .lines()
        .find(|line| line.contains("close time.busy"))
        .expect("formatted request span close");
    assert!(close.contains("model_id=\"model\""));
    assert!(!close.contains("deployment_id"));
}

#[test]
fn fallback_exhaustion_emits_a_bounded_router_event() {
    let (_, records, _) = capture_records(|| {
        log_fallback_exhausted(
            &tracing::info_span!("inference_request"),
            "route",
            &TargetSelectionError::Unavailable,
        );
    });

    assert!(records.iter().any(|record| matches!(
        record,
        Record::Event { level, fields }
            if level == "WARN"
                && fields.get("event_kind") == Some(&"\"inference_fallback_exhausted\"".to_owned())
                && fields.get("route") == Some(&"route".to_owned())
                && fields.get("error_kind") == Some(&"\"target_unavailable\"".to_owned())
    )));
}

#[test]
fn request_parser_retains_bounded_body_validation() {
    let bytes = b"POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}".to_vec();
    let header_end = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("header terminator");
    let head = parse_openai_request_head(bytes, header_end).expect("request head");
    assert_eq!(head.method, "POST");
    assert_eq!(head.path, "/v1/chat/completions");
}

#[test]
fn request_head_debug_redacts_the_authorization_value() {
    let bytes =
        b"POST /v1/models HTTP/1.1\r\nauthorization: Bearer plaintext-token\r\n\r\n".to_vec();
    let header_end = bytes.len() - 4;
    let head = parse_openai_request_head(bytes, header_end).expect("request head");

    assert_eq!(
        head.authorization().map(|value| value.expose()),
        Some("Bearer plaintext-token")
    );
    let debug = format!("{head:?}");
    assert!(debug.contains("SecretValue(<redacted>)"), "{debug}");
    assert!(!debug.contains("plaintext-token"), "{debug}");
}

#[tokio::test]
async fn a_chat_streams_over_a_duplex_stream() {
    let router = MeteredRouter::start().await;
    let (mut client, handler) = router
        .serve_over_duplex(chat_request(true), &AllowTestRequests)
        .await;
    let mut upstream = router.next_upstream_call().await;

    upstream.start_stream("Hi").await;
    let mut received = Vec::new();
    read_duplex_until(&mut client, &mut received, "\"content\":\"Hi\"").await;
    upstream.finish_stream().await;
    tokio::time::timeout(WAIT_DEADLINE, client.read_to_end(&mut received))
        .await
        .expect("response deadline")
        .expect("response bytes");
    tokio::time::timeout(WAIT_DEADLINE, handler)
        .await
        .expect("connection deadline")
        .expect("connection task")
        .expect("connection");

    let received = String::from_utf8(received).expect("UTF-8 response");
    assert!(
        received.starts_with("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"),
        "{received}"
    );
    assert!(received.ends_with("data: [DONE]\n\n"), "{received}");
}

#[tokio::test]
async fn public_policy_refuses_every_route_before_reading_the_body() {
    let router = MeteredRouter::start().await;
    for (method, path) in [
        ("GET", "/v1/models"),
        ("POST", "/v1/chat/completions"),
        ("POST", "/v1/responses"),
        ("POST", "/v1/systemone"),
        ("POST", "/v1/unknown"),
    ] {
        let (mut client, handler) = serve_public_test(
            &router,
            public_test_policy(false, |_| None),
            &format!("{method} {path} HTTP/1.1\r\nHost: site.test\r\nContent-Length: 128\r\n\r\n"),
        )
        .await;
        assert_public_refusal(
            &mut client,
            handler,
            "401 Unauthorized",
            "authentication_error",
        )
        .await;
    }
    assert!(router.published.rows().is_empty());
    assert!(router.node.invoker.invoked_models().is_empty());
}

#[tokio::test]
async fn public_policy_distinguishes_absent_and_invalid_credentials_on_open_sites() {
    use super::public::PublicInferencePolicy;

    let router = MeteredRouter::start().await;
    for (headers, open, status) in [
        ("Host: direct.test:50052\r\n", true, "200 OK"),
        (
            "Host: proxy.test\r\nOrigin: https://other.test\r\n",
            true,
            "200 OK",
        ),
        ("Host: proxy.test\r\nOrigin: null\r\n", true, "200 OK"),
        (
            "Host: proxy.test\r\nOrigin: https://other.test\r\nAuthorization: Bearer sample-inference-key\r\n",
            false,
            "200 OK",
        ),
        (
            "Host: site.test\r\nAuthorization: Basic synthetic\r\n",
            true,
            "401 Unauthorized",
        ),
        (
            "Host: site.test\r\nAuthorization: Bearer synthetic\r\n",
            true,
            "401 Unauthorized",
        ),
        (
            "Host: site.test\r\nAuthorization: Bearer sample-inference-key\r\nAuthorization: Bearer sample-inference-key\r\n",
            true,
            "401 Unauthorized",
        ),
        (
            "Host: site.test\r\nHost: site.test\r\n",
            true,
            "400 Bad Request",
        ),
        ("Host: [::1]:9000\r\n", true, "200 OK"),
        ("Host: bad host\r\n", true, "400 Bad Request"),
        ("Host: site.test:invalid\r\n", true, "400 Bad Request"),
        ("Host: user@site.test\r\n", true, "400 Bad Request"),
        ("", true, "400 Bad Request"),
    ] {
        let policy: PublicInferencePolicy = public_test_policy(open, |token| {
            (token == "sample-inference-key").then(|| Box::pin(std::future::pending()) as _)
        });
        let (mut client, handler) = serve_public_test(
            &router,
            policy,
            &format!("GET /v1/models HTTP/1.1\r\n{headers}\r\n"),
        )
        .await;
        let response = public_test_answer(&mut client, handler).await;
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}\r\n")),
            "{response}"
        );
        assert!(!response.contains("sample-inference-key"));
    }
}

#[tokio::test]
async fn public_policy_checks_http_before_reading_a_post_body() {
    let router = MeteredRouter::start().await;
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/systemone"] {
        for headers in [
            "",
            "Content-Type: text/plain\r\n",
            "Content-Type: application/json\r\nContent-Type: text/plain\r\n",
        ] {
            let (mut client, handler) = serve_public_test(
                &router,
                public_test_policy(true, |_| None),
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: proxy.test\r\n{headers}Content-Length: 128\r\n\r\n"
                ),
            )
            .await;
            assert_public_refusal(
                &mut client,
                handler,
                "415 Unsupported Media Type",
                "invalid_request_error",
            )
            .await;
        }
    }
    let (mut client, handler) = serve_public_test(
        &router,
        public_test_policy(true, |_| None),
        "GET http://other.test/v1/models HTTP/1.1\r\nHost: proxy.test\r\n\r\n",
    )
    .await;
    assert_public_refusal(
        &mut client,
        handler,
        "400 Bad Request",
        "invalid_request_error",
    )
    .await;
    assert!(router.published.rows().is_empty());
    assert!(router.node.invoker.invoked_models().is_empty());
}

#[tokio::test]
async fn ending_a_public_credential_cancels_an_admitted_request_waiting_for_its_body() {
    let router = MeteredRouter::start().await;
    let admitted = Arc::new(tokio::sync::Notify::new());
    let ended = tokio_util::sync::CancellationToken::new();
    let policy = public_test_policy(false, {
        let admitted = admitted.clone();
        let ended = ended.clone();
        move |token| {
            assert_eq!(token, "sample-inference-key");
            admitted.notify_one();
            Some(Box::pin(ended.clone().cancelled_owned()))
        }
    });
    let (mut client, handler) = serve_public_test(
        &router,
        policy,
        "POST /v1/chat/completions HTTP/1.1\r\nHost: lab.test:8080\r\nOrigin: https://other.test\r\nContent-Type: application/json; charset=utf-8\r\nAuthorization: Bearer sample-inference-key\r\nContent-Length: 128\r\n\r\n",
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), admitted.notified())
        .await
        .expect("admission checked");
    ended.cancel();
    assert_public_refusal(
        &mut client,
        handler,
        "401 Unauthorized",
        "authentication_error",
    )
    .await;
    assert!(router.published.rows().is_empty());
}

#[tokio::test]
async fn ending_a_public_credential_cancels_a_target_before_its_response_starts() {
    let router = MeteredRouter::start_with(Script::AwaitCancellation).await;
    let ended = tokio_util::sync::CancellationToken::new();
    let policy = public_test_policy(false, {
        let ended = ended.clone();
        move |_| Some(Box::pin(ended.clone().cancelled_owned()))
    });
    let body = r#"{"model":"fallback","messages":[{"role":"user","content":"Hello"}]}"#;
    let request = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: lab.test:8080\r\nOrigin: https://other.test\r\nContent-Type: application/json; charset=utf-8\r\nAuthorization: Bearer sample-inference-key\r\nContent-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    let (mut client, handler) = serve_public_test(&router, policy, &request).await;
    router.wait_for_local_invocation().await;
    ended.cancel();

    assert_public_refusal(
        &mut client,
        handler,
        "401 Unauthorized",
        "authentication_error",
    )
    .await;
    assert_eq!(
        router.node.invoker.cancellation().await,
        RequestCancellationReason::CredentialEnded
    );
}

#[tokio::test]
async fn ending_a_public_credential_cuts_both_sse_formats_off_before_buffered_frames() {
    for (path, body) in [
        (
            "/v1/chat/completions",
            r#"{"model":"fallback","messages":[{"role":"user","content":"Hello"}],"stream":true}"#,
        ),
        (
            "/v1/responses",
            r#"{"model":"fallback","input":"Hello","store":false,"stream":true}"#,
        ),
    ] {
        let text = |text| {
            Event::TextDelta(ChatTextDelta {
                choice_index: 0,
                role: None,
                content: Some(chat_text_delta::Content::TextContent(text)),
            })
        };
        let router = MeteredRouter::start_with(Script::StreamThenAwaitCancellation(vec![
            Event::Started(ChatStreamStarted {
                completion_id: "completion-a".to_owned(),
                model_id: "fallback".to_owned(),
                created_at_unix_seconds: 7,
            }),
            // Another frame is already queued behind one too large for the test socket.
            text("first frame ".repeat(1_024)),
            text("buffered frame must not be sent".to_owned()),
        ]))
        .await;
        let ended = tokio_util::sync::CancellationToken::new();
        let policy = public_test_policy(false, {
            let ended = ended.clone();
            move |_| Some(Box::pin(ended.clone().cancelled_owned()))
        });
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: lab.test:8080\r\nOrigin: https://other.test\r\nContent-Type: application/json; charset=utf-8\r\nAuthorization: Bearer sample-inference-key\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
        );
        let (mut client, handler) = serve_public_test(&router, policy, &request).await;
        let status = b"HTTP/1.1 200 OK\r\n";
        let mut prefix = vec![0; status.len()];
        tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut prefix))
            .await
            .expect("stream committed")
            .expect("response status");
        assert_eq!(prefix, status);
        ended.cancel();

        let remaining = public_test_answer(&mut client, handler).await;
        assert!(
            !remaining.contains("buffered frame must not be sent"),
            "{path}"
        );
        assert!(
            !remaining.contains("[DONE]") && !remaining.contains("response.completed"),
            "{path}"
        );
        assert!(!remaining.contains("401 Unauthorized"), "{path}");
        assert_eq!(
            router.node.invoker.cancellation().await,
            RequestCancellationReason::CredentialEnded
        );
    }
}

#[tokio::test]
async fn a_duplicate_authorization_share_version_or_content_length_is_answered_with_400() {
    let router = MeteredRouter::start().await;
    let cases = [
        (
            "Authorization: Bearer a\r\nauthorization: Bearer b\r\nContent-Length: 2\r\n",
            "Request has more than one Authorization header.",
        ),
        (
            "Content-Length: 2\r\ncontent-length: 2\r\n",
            "Request has more than one Content-Length header.",
        ),
        (
            "dotcore-share-version: 1\r\nDotcore-Share-Version: 1\r\nContent-Length: 2\r\n",
            "Request has more than one share version header.",
        ),
    ];

    for (headers, message) in cases {
        let request = format!("POST /v1/models HTTP/1.1\r\n{headers}\r\n{{}}");
        let (mut client, handler) = router.serve_over_duplex(request, &AllowTestRequests).await;
        let mut received = Vec::new();
        tokio::time::timeout(WAIT_DEADLINE, client.read_to_end(&mut received))
            .await
            .expect("response deadline")
            .expect("response bytes");
        tokio::time::timeout(WAIT_DEADLINE, handler)
            .await
            .expect("connection deadline")
            .expect("connection task")
            .expect("connection");

        let received = String::from_utf8(received).expect("UTF-8 response");
        assert!(received.starts_with("HTTP/1.1 400 "), "{received}");
        assert!(received.contains(message), "{received}");
    }
}

#[tokio::test]
async fn a_policy_refusal_is_answered_before_the_body_is_read() {
    let router = MeteredRouter::start().await;
    // The declared body never arrives: a handler that read it first would wait for it.
    let request = "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 1000\r\n\r\n".to_owned();
    let (mut client, handler) = router.serve_over_duplex(request, &DenyAll).await;
    let mut received = Vec::new();

    tokio::time::timeout(WAIT_DEADLINE, client.read_to_end(&mut received))
        .await
        .expect("response deadline")
        .expect("response bytes");
    // Even a client that never closes its write half cannot keep cleanup alive.
    tokio::time::pause();
    tokio::time::timeout(WAIT_DEADLINE, handler)
        .await
        .expect("connection deadline")
        .expect("connection task")
        .expect("connection");

    let received = String::from_utf8(received).expect("UTF-8 response");
    assert!(received.starts_with("HTTP/1.1 403 "), "{received}");
    assert!(received.contains("Denied by test policy."), "{received}");
}

#[test]
fn response_bytes_map_upstream_failures_without_provider_data() {
    let bytes = openai_response_bytes(crate::router::openai::upstream(
        429,
        vec![
            ("Retry-After".into(), "7".into()),
            ("X-Private".into(), "secret".into()),
        ],
        br#"{"error":{"message":"engine says no","type":"x"},"detail":"private endpoint body"}"#
            .to_vec(),
    ))
    .expect("response bytes");
    let response = String::from_utf8(bytes).expect("response UTF-8");
    assert!(response.starts_with("HTTP/1.1 429 Upstream Response\r\n"));
    assert!(response.contains("retry-after: 7\r\n"));
    assert!(
        response.contains(r#""message":"engine says no""#),
        "{response}"
    );
    assert!(!response.contains("secret"));
    assert!(!response.contains("private endpoint body"));

    let server_error =
        openai_response_bytes(crate::router::openai::upstream(503, Vec::new(), Vec::new()))
            .expect("server error bytes");
    assert!(
        String::from_utf8(server_error)
            .expect("server error UTF-8")
            .starts_with("HTTP/1.1 502 Bad Gateway\r\n")
    );
}

#[tokio::test]
async fn stream_failure_before_a_valid_event_returns_a_bounded_upstream_error() {
    let (mut writer, mut client) = connected_pair().await;
    let (sender, events) = mpsc::channel(1);
    sender
        .send(Err(InferenceError::provider("malformed upstream stream")))
        .await
        .expect("stream receiver");
    drop(sender);

    let outcome = write_openai_stream(
        &mut writer,
        events,
        uncancelled(),
        "route-name".to_owned(),
        true,
        &mut |_| {},
    )
    .await
    .expect("stream write");
    drop(writer);
    let mut public = Vec::new();
    client
        .read_to_end(&mut public)
        .await
        .expect("public stream read");

    assert!(matches!(
        outcome,
        StreamWriteOutcome::Failed {
            error_kind: "upstream",
            ..
        }
    ));
    let header_end = public
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .expect("response headers");
    assert_eq!(
        &public[..header_end + 4],
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: 123\r\nConnection: close\r\n\r\n"
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&public[header_end + 4..])
            .expect("bounded OpenAI error JSON"),
        serde_json::json!({"error":{
            "message":"The inference engine returned an invalid response.",
            "type":"upstream_error",
            "param":null,
            "code":null
        }})
    );
}

#[tokio::test]
async fn chat_stream_reaches_http_client_before_source_completes() {
    let (mut writer, mut client) = connected_pair().await;
    let (sender, events) = mpsc::channel(2);
    let stream = tokio::spawn(async move {
        let outcome = write_openai_stream(
            &mut writer,
            events,
            uncancelled(),
            "route-name".to_owned(),
            true,
            &mut |_| {},
        )
        .await
        .expect("stream write");
        drop(writer);
        outcome
    });
    sender
        .send(Ok(ChatStreamEvent {
            event: Some(Event::Started(ChatStreamStarted {
                completion_id: "chatcmpl_first".to_owned(),
                model_id: "catalog-model".to_owned(),
                created_at_unix_seconds: 1,
            })),
        }))
        .await
        .expect("first stream event");

    let mut first = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !first
            .windows(b"chatcmpl_first".len())
            .any(|part| part == b"chatcmpl_first")
        {
            let mut buffer = [0; 1024];
            let size = client.read(&mut buffer).await.expect("first HTTP bytes");
            assert!(size > 0, "HTTP stream closed before its first event");
            first.extend_from_slice(&buffer[..size]);
        }
    })
    .await
    .expect("first event must arrive while the source remains open");
    let first = String::from_utf8(first).expect("UTF-8 SSE");
    assert!(first.starts_with("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"));
    assert!(first.contains("\"model\":\"route-name\""));
    assert!(!first.contains("[DONE]"));

    sender
        .send(Ok(ChatStreamEvent {
            event: Some(Event::Completed(Default::default())),
        }))
        .await
        .expect("terminal stream event");
    drop(sender);
    let mut remaining = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.read_to_end(&mut remaining),
    )
    .await
    .expect("stream completion timeout")
    .expect("terminal HTTP bytes");
    assert!(
        String::from_utf8(remaining)
            .expect("UTF-8 SSE")
            .contains("data: [DONE]\n\n")
    );
    assert_eq!(
        stream.await.expect("stream task"),
        StreamWriteOutcome::Complete
    );
}

#[tokio::test]
async fn unrequested_usage_is_dropped_from_the_chat_stream_and_requested_usage_is_kept() {
    for (include_usage, usage_frame) in [
        (false, ""),
        (
            true,
            "data: {\"choices\":[],\"created\":1,\"id\":\"chatcmpl_u\",\"model\":\"route-name\",\"object\":\"chat.completion.chunk\",\"usage\":{\"completion_tokens\":1,\"prompt_tokens\":2,\"total_tokens\":3}}\n\n",
        ),
    ] {
        let (mut writer, mut client) = connected_pair().await;
        let (sender, events) = mpsc::channel(8);
        for event in [
            Event::Started(ChatStreamStarted {
                completion_id: "chatcmpl_u".to_owned(),
                model_id: "catalog-model".to_owned(),
                created_at_unix_seconds: 1,
            }),
            Event::TextDelta(ChatTextDelta {
                choice_index: 0,
                role: None,
                content: Some(chat_text_delta::Content::TextContent("hi".to_owned())),
            }),
            Event::Finished(Default::default()),
            Event::Usage(dotcore_proto::dotcore::inference::v1::TokenUsage {
                prompt_tokens: 2,
                completion_tokens: 1,
                total_tokens: 3,
                ..Default::default()
            }),
            Event::Completed(Default::default()),
        ] {
            sender
                .send(Ok(ChatStreamEvent { event: Some(event) }))
                .await
                .expect("stream receiver");
        }
        drop(sender);

        let outcome = write_openai_stream(
            &mut writer,
            events,
            uncancelled(),
            "route-name".to_owned(),
            include_usage,
            &mut |_| {},
        )
        .await
        .expect("stream write");
        drop(writer);
        let mut public = Vec::new();
        client
            .read_to_end(&mut public)
            .await
            .expect("public stream read");

        assert_eq!(outcome, StreamWriteOutcome::Complete);
        let body = String::from_utf8(public).expect("UTF-8 stream");
        let body = body.split_once("\r\n\r\n").expect("HTTP head").1;
        const CHUNKS: &str = "data: {\"choices\":[],\"created\":1,\"id\":\"chatcmpl_u\",\"model\":\"route-name\",\"object\":\"chat.completion.chunk\"}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null,\"index\":0}],\"created\":1,\"id\":\"chatcmpl_u\",\"model\":\"route-name\",\"object\":\"chat.completion.chunk\"}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":null,\"index\":0}],\"created\":1,\"id\":\"chatcmpl_u\",\"model\":\"route-name\",\"object\":\"chat.completion.chunk\"}\n\n";
        assert_eq!(body, format!("{CHUNKS}{usage_frame}data: [DONE]\n\n"));
    }
}

#[tokio::test]
async fn stream_failure_after_the_first_valid_event_preserves_public_commitment() {
    let (mut writer, mut client) = connected_pair().await;
    let (sender, events) = mpsc::channel(2);
    sender
        .send(Ok(ChatStreamEvent {
            event: Some(Event::Started(ChatStreamStarted {
                completion_id: "chatcmpl_first".to_owned(),
                model_id: "catalog-model".to_owned(),
                created_at_unix_seconds: 1,
            })),
        }))
        .await
        .expect("stream receiver");
    sender
        .send(Err(InferenceError::provider("malformed upstream stream")))
        .await
        .expect("stream receiver");
    drop(sender);

    let outcome = write_openai_stream(
        &mut writer,
        events,
        uncancelled(),
        "route-name".to_owned(),
        true,
        &mut |_| {},
    )
    .await
    .expect("stream write");
    drop(writer);
    let mut public = Vec::new();
    client
        .read_to_end(&mut public)
        .await
        .expect("public stream read");

    assert!(matches!(
        outcome,
        StreamWriteOutcome::Failed {
            error_kind: "upstream",
            ..
        }
    ));
    assert!(public.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(
        public
            .windows(b"chatcmpl_first".len())
            .any(|bytes| bytes == b"chatcmpl_first")
    );
    assert!(
        public
            .windows(b"\"model\":\"route-name\"".len())
            .any(|bytes| bytes == b"\"model\":\"route-name\"")
    );
    assert!(
        !public
            .windows(b"HTTP/1.1 502".len())
            .any(|bytes| bytes == b"HTTP/1.1 502")
    );
    assert!(!public.ends_with(b"data: [DONE]\n\n"));
}

#[tokio::test]
async fn a_second_responses_choice_fails_the_stream_before_or_after_commit() {
    let started = || {
        Ok(ChatStreamEvent {
            event: Some(Event::Started(ChatStreamStarted {
                completion_id: "chatcmpl_first".to_owned(),
                model_id: "engine-model".to_owned(),
                created_at_unix_seconds: 1,
            })),
        })
    };
    let second_choice = || {
        Ok(ChatStreamEvent {
            event: Some(Event::TextDelta(ChatTextDelta {
                choice_index: 1,
                role: None,
                content: Some(chat_text_delta::Content::TextContent(
                    "second-choice-text".to_owned(),
                )),
            })),
        })
    };
    for (events, committed) in [
        (vec![second_choice()], false),
        (vec![started(), second_choice()], true),
    ] {
        let (mut writer, mut client) = connected_pair().await;
        let (sender, receiver) = mpsc::channel(events.len());
        for event in events {
            sender.send(event).await.expect("stream receiver");
        }
        drop(sender);

        let outcome = write_responses_stream(
            &mut writer,
            receiver,
            uncancelled(),
            "route".to_owned(),
            &crate::router::openai::ToolNamespaces::default(),
            &mut |_| {},
        )
        .await
        .expect("stream write");
        drop(writer);
        let mut public = Vec::new();
        client
            .read_to_end(&mut public)
            .await
            .expect("public stream read");

        assert_eq!(
            outcome,
            StreamWriteOutcome::Failed {
                error_kind: "upstream",
                failure_stage: "unexpected_choice",
                committed,
                status: if committed { 200 } else { 502 },
                memory_refusal: false,
            }
        );
        let expected_status: &[u8] = if committed {
            b"HTTP/1.1 200 OK\r\n"
        } else {
            b"HTTP/1.1 502 Bad Gateway\r\n"
        };
        assert!(public.starts_with(expected_status));
        assert!(
            !public
                .windows(b"second-choice-text".len())
                .any(|bytes| bytes == b"second-choice-text")
        );
    }
}

#[tokio::test]
async fn a_stream_failure_reports_the_status_the_client_received() {
    for (error, error_kind, status) in [
        (
            InferenceError::InvalidRequest(crate::inference::InvalidRequest::request_limit(None)),
            "invalid_request",
            413,
        ),
        (
            InferenceError::InvalidRequest(crate::inference::InvalidRequest::invalid_field(Some(
                "top_k",
            ))),
            "invalid_request",
            400,
        ),
        (
            InferenceError::UnsupportedCapability,
            "unsupported_capability",
            400,
        ),
        (InferenceError::provider("broken"), "upstream", 502),
    ] {
        let (mut writer, mut client) = connected_pair().await;
        let (sender, events) = mpsc::channel(1);
        sender.send(Err(error)).await.expect("stream receiver");
        drop(sender);

        let outcome = write_openai_stream(
            &mut writer,
            events,
            uncancelled(),
            "route".to_owned(),
            true,
            &mut |_| {},
        )
        .await
        .expect("stream write");
        drop(writer);
        let mut public = Vec::new();
        client
            .read_to_end(&mut public)
            .await
            .expect("public stream read");

        assert!(
            matches!(
                outcome,
                StreamWriteOutcome::Failed { error_kind: kind, status: recorded, committed: false, .. }
                    if kind == error_kind && recorded == status
            ),
            "{error_kind}: {outcome:?}"
        );
        assert!(public.starts_with(format!("HTTP/1.1 {status} ").as_bytes()));
    }
}

#[tokio::test]
async fn a_response_written_in_full_is_not_cancelled_by_the_client_closing_after_it() {
    let (mut writer, mut client) = connected_pair().await;
    let (disconnect, client_cancellation) = watch::channel(None);
    let (_route, route) = watch::channel::<Option<ServingTargetsRevocationReason>>(None);
    let cancellation = RequestCancellation::new(client_cancellation, route);

    let result = write_openai_response_cancellable(
        &mut writer,
        crate::router::openai::route_not_found(),
        cancellation.clone(),
    )
    .await;
    drop(writer);
    let mut public = Vec::new();
    client
        .read_to_end(&mut public)
        .await
        .expect("public response");
    drop(client);
    // The disconnect watcher signals once the client closes, before the router classifies.
    disconnect.send_replace(Some(RequestCancellationReason::ClientDisconnected));

    let span = tracing::info_span!("inference_request");
    assert!(public.starts_with(b"HTTP/1.1 404 Not Found\r\n"));
    assert_eq!(
        cancellation.reason(),
        Some(RequestCancellationReason::ClientDisconnected)
    );
    assert_eq!(
        record_written_response(&span, 404, None, &result, &cancellation),
        crate::router::metrics::RequestOutcome::Failed
    );
    assert_eq!(
        record_written_response(&span, 200, None, &result, &cancellation),
        crate::router::metrics::RequestOutcome::Success
    );
    assert_eq!(
        record_written_response(
            &span,
            504,
            Some(RequestCancellationReason::RequestTimedOut),
            &result,
            &cancellation
        ),
        crate::router::metrics::RequestOutcome::Cancelled
    );
}

#[tokio::test]
async fn a_response_that_cannot_be_written_fails_whatever_its_status() {
    let (mut writer, _client) = connected_pair().await;
    let response = crate::router::openai::OpenAiResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: b"{}".to_vec(),
        passthrough_headers: vec![("invalid header".to_owned(), "value".to_owned())],
    };

    let ((result, outcome), _, output) = capture_records_async(|| async {
        let span = tracing::info_span!(
            "inference_request",
            status = tracing::field::Empty,
            outcome = tracing::field::Empty,
            error_kind = tracing::field::Empty,
        );
        let written = write_response(&mut writer, response, None, uncancelled(), &span).await;
        drop(span);
        written
    })
    .await;

    assert!(result.is_err());
    assert_eq!(outcome, crate::router::metrics::RequestOutcome::Failed);
    let close = output
        .lines()
        .find(|line| line.contains("close time.busy"))
        .expect("request span close");
    assert!(close.contains("status=200"), "{close}");
    assert!(close.contains("outcome=\"failed\""), "{close}");
    assert!(close.contains("error_kind=\"response_write\""), "{close}");

    // A failed write of a cancelled request stays a cancellation.
    let (_client, cancelled) = watch::channel(Some(RequestCancellationReason::ClientDisconnected));
    let (_route, route) = watch::channel::<Option<ServingTargetsRevocationReason>>(None);
    assert_eq!(
        record_written_response(
            &tracing::info_span!("inference_request"),
            200,
            None,
            &result.map(|()| ResponseWrite::Complete),
            &RequestCancellation::new(cancelled, route),
        ),
        crate::router::metrics::RequestOutcome::Cancelled
    );
}

#[tokio::test]
async fn a_response_cancelled_before_its_write_records_the_cancellation_answer() {
    let (mut writer, mut client) = connected_pair().await;
    let (disconnect, client_cancellation) = watch::channel(None);
    let (_route, route) = watch::channel::<Option<ServingTargetsRevocationReason>>(None);
    let cancellation = RequestCancellation::new(client_cancellation, route);
    disconnect.send_replace(Some(RequestCancellationReason::RequestTimedOut));

    // The router decided a successful answer, then the request timed out before its write.
    let result = write_openai_response_cancellable(
        &mut writer,
        crate::router::openai::models(Default::default()),
        cancellation.clone(),
    )
    .await;
    drop(writer);
    let mut public = Vec::new();
    client
        .read_to_end(&mut public)
        .await
        .expect("public response");
    let ((), _, output) = capture_records(|| {
        let span = tracing::info_span!(
            "inference_request",
            status = tracing::field::Empty,
            outcome = tracing::field::Empty,
            cancellation_reason = tracing::field::Empty,
        );
        assert_eq!(
            record_written_response(&span, 200, None, &result, &cancellation),
            crate::router::metrics::RequestOutcome::Cancelled
        );
    });

    assert_eq!(
        result.expect("written"),
        ResponseWrite::Replaced {
            reason: RequestCancellationReason::RequestTimedOut,
            status: 504,
        }
    );
    assert!(public.starts_with(b"HTTP/1.1 504 Gateway Timeout\r\n"));
    let close = output
        .lines()
        .find(|line| line.contains("close time.busy"))
        .expect("request span close");
    assert!(close.contains("status=504"), "{close}");
    assert!(close.contains("outcome=\"cancelled\""), "{close}");
}

#[tokio::test]
async fn a_complete_stream_succeeds_when_the_client_closes_right_after_it() {
    let (mut writer, mut client) = connected_pair().await;
    let (disconnect, client_cancellation) = watch::channel(None);
    let (_route, route) = watch::channel::<Option<ServingTargetsRevocationReason>>(None);
    let cancellation = RequestCancellation::new(client_cancellation, route);
    let (sender, events) = mpsc::channel(2);
    for event in [
        Event::TextDelta(ChatTextDelta {
            choice_index: 0,
            role: None,
            content: Some(chat_text_delta::Content::TextContent("hi".to_owned())),
        }),
        Event::Completed(Default::default()),
    ] {
        sender
            .send(Ok(ChatStreamEvent { event: Some(event) }))
            .await
            .expect("stream receiver");
    }
    drop(sender);

    let result = write_openai_stream(
        &mut writer,
        events,
        cancellation.clone(),
        "route".to_owned(),
        false,
        &mut |_| {},
    )
    .await;
    drop(writer);
    let mut public = Vec::new();
    client
        .read_to_end(&mut public)
        .await
        .expect("public stream");
    drop(client);
    disconnect.send_replace(Some(RequestCancellationReason::ClientDisconnected));

    assert!(public.ends_with(b"data: [DONE]\n\n"));
    assert_eq!(
        cancellation.reason(),
        Some(RequestCancellationReason::ClientDisconnected)
    );
    assert_eq!(
        record_stream(&tracing::info_span!("inference_request"), &result),
        crate::router::metrics::RequestOutcome::Success
    );
}

#[test]
fn fallback_exhaustion_is_temporary_unavailability_not_a_route_without_ready_targets() {
    let exhausted = fallback_exhausted_response(TargetSelectionError::Unavailable);
    let initial = selection_response(TargetSelectionError::Unavailable);

    assert_eq!(exhausted.status, 503);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&exhausted.body).expect("error JSON")["error"]
            ["code"],
        "model_unavailable"
    );
    assert_eq!(initial.status, 503);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&initial.body).expect("error JSON")["error"]["code"],
        "model_not_ready"
    );
}

#[test]
fn image_rejections_name_the_cause_and_carry_the_image_code() {
    let cause = crate::router::images::ImageValidationError::InvalidData(anyhow::Error::msg(
        "encoded payload is not canonical standard base64",
    ));
    let response = selection_response(TargetSelectionError::InvalidImage(cause));
    let body: serde_json::Value = serde_json::from_slice(&response.body).expect("error JSON");

    assert_eq!(response.status, 400);
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "invalid_image");
    assert_eq!(
        body["error"]["message"],
        "Invalid image data: encoded payload is not canonical standard base64"
    );

    // A target that cannot accept image input answers with its own safe message.
    let unsupported = crate::router::openai::image_unsupported_capability();
    let body: serde_json::Value = serde_json::from_slice(&unsupported.body).expect("error JSON");
    assert_eq!(unsupported.status, 400);
    assert_eq!(body["error"]["code"], "invalid_image");
    assert_eq!(
        body["error"]["message"],
        "Image input is not supported by the selected serving target."
    );
}

#[test]
fn an_image_request_on_a_route_without_image_input_is_a_client_error_naming_it() {
    let response = selection_response(TargetSelectionError::ImageInputNotServed);
    let body: serde_json::Value = serde_json::from_slice(&response.body).expect("error JSON");

    assert_eq!(response.status, 400);
    assert_eq!(
        body,
        serde_json::json!({"error":{"message":"The requested model route does not accept image input.","type":"invalid_request_error","param":"model","code":"image_input_not_supported"}})
    );
}

async fn connected_pair() -> (tokio::net::tcp::OwnedWriteHalf, tokio::net::TcpStream) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("public listener");
    let address = listener.local_addr().expect("public address");
    let client = tokio::net::TcpStream::connect(address)
        .await
        .expect("public client");
    let (server, _) = listener.accept().await.expect("public connection");
    let (_, writer) = server.into_split();
    (writer, client)
}

fn uncancelled() -> RequestCancellation {
    let (_client, client) = watch::channel::<Option<RequestCancellationReason>>(None);
    let (_route, route) = watch::channel::<Option<ServingTargetsRevocationReason>>(None);
    RequestCancellation::new(client, route)
}

#[tokio::test]
async fn a_streamed_request_records_its_time_to_first_token_and_duration() {
    let router = MeteredRouter::start().await;
    let mut client = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;

    router.clock.advance(Duration::from_secs(2));
    upstream.start_stream("Hi").await;
    client.read_until("Hi").await;
    router.clock.advance(Duration::from_secs(3));
    upstream.finish_stream().await;
    client.read_to_end().await;
    router.finish(client).await;

    assert_eq!(
        router.request_records(),
        vec![
            counter(
                REQUESTS,
                &[
                    ("route", &router.chat),
                    ("request_kind", "chat"),
                    ("outcome", "success")
                ],
                5,
                1.0
            ),
            distribution(
                REQUEST_DURATION,
                &[
                    ("route", &router.chat),
                    ("request_kind", "chat"),
                    ("outcome", "success")
                ],
                5,
                5.0
            ),
            distribution(REQUEST_TTFT, &[("route", &router.chat)], 5, 2.0),
        ]
    );
}

#[tokio::test]
async fn a_non_streamed_request_records_its_duration_without_time_to_first_token() {
    let router = MeteredRouter::start().await;
    let mut client = router.send("chat", false).await;
    let mut upstream = router.next_upstream_call().await;

    router.clock.advance(Duration::from_secs(4));
    upstream.complete(None).await;
    client.read_to_end().await;
    router.finish(client).await;

    assert_eq!(
        router.request_records(),
        vec![
            counter(
                REQUESTS,
                &[
                    ("route", &router.chat),
                    ("request_kind", "chat"),
                    ("outcome", "success")
                ],
                4,
                1.0
            ),
            distribution(
                REQUEST_DURATION,
                &[
                    ("route", &router.chat),
                    ("request_kind", "chat"),
                    ("outcome", "success")
                ],
                4,
                4.0
            ),
        ]
    );
}

#[tokio::test]
async fn a_client_cancelling_mid_stream_records_a_cancelled_request_no_longer_in_flight() {
    let router = MeteredRouter::start().await;
    let mut client = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;

    router.clock.advance(Duration::from_secs(1));
    upstream.start_stream("Hi").await;
    client.read_until("Hi").await;
    router.clock.advance(Duration::from_secs(2));
    assert_eq!(router.in_flight_sample(3).await, 1.0);
    drop(client.stream);
    client
        .handler
        .await
        .expect("connection task")
        .expect("connection");
    router.clock.advance(Duration::from_secs(1));

    assert_eq!(router.in_flight_sample(4).await, 0.0);
    assert_eq!(
        router.request_records(),
        vec![
            counter(
                REQUESTS,
                &[
                    ("route", &router.chat),
                    ("request_kind", "chat"),
                    ("outcome", "cancelled")
                ],
                3,
                1.0
            ),
            distribution(
                REQUEST_DURATION,
                &[
                    ("route", &router.chat),
                    ("request_kind", "chat"),
                    ("outcome", "cancelled")
                ],
                3,
                3.0
            ),
            distribution(REQUEST_TTFT, &[("route", &router.chat)], 3, 1.0),
        ]
    );
    let attempt = upstream_attempt(&router.chat);
    assert_eq!(
        router.attempt_records(),
        vec![
            counter(ATTEMPTS, &with(&attempt, "outcome", "cancelled"), 3, 1.0),
            distribution(
                ATTEMPT_DURATION,
                &with(&attempt, "outcome", "cancelled"),
                3,
                3.0
            ),
            distribution(ATTEMPT_TTFT, &attempt, 3, 1.0),
        ]
    );
    drop(upstream);
}

#[tokio::test]
async fn a_fallback_counts_and_its_refused_attempt_is_part_of_time_to_first_token() {
    let router = MeteredRouter::start().await;
    let mut client = router.send("fallback", true).await;

    router.wait_for_local_invocation().await;
    router.clock.advance(Duration::from_secs(2));
    router.release_refusal.notify_one();
    let mut upstream = router.next_upstream_call().await;
    router.clock.advance(Duration::from_secs(1));
    upstream.start_stream("Hi").await;
    client.read_until("Hi").await;
    router.clock.advance(Duration::from_secs(1));
    upstream.finish_stream().await;
    client.read_to_end().await;
    router.finish(client).await;

    let route = &router.fallback;
    assert_eq!(
        router.request_records(),
        vec![
            counter(
                REQUESTS,
                &[
                    ("route", route),
                    ("request_kind", "chat"),
                    ("outcome", "success")
                ],
                4,
                1.0
            ),
            distribution(
                REQUEST_DURATION,
                &[
                    ("route", route),
                    ("request_kind", "chat"),
                    ("outcome", "success")
                ],
                4,
                4.0
            ),
            distribution(REQUEST_TTFT, &[("route", route)], 4, 3.0),
            counter(
                REQUEST_FALLBACKS,
                &[("route", route), ("request_kind", "chat")],
                4,
                1.0
            ),
        ]
    );
}

#[tokio::test]
async fn a_cancellation_a_node_reports_records_a_cancelled_request() {
    let router =
        MeteredRouter::start_with(Script::CancelledBy(RequestCancellationReason::RouteRevoked))
            .await;
    let mut client = router.send("fallback", false).await;

    client.read_to_end().await;
    router.finish(client).await;

    let route = &router.fallback;
    assert_eq!(
        router.request_records(),
        vec![
            counter(
                REQUESTS,
                &[
                    ("route", route),
                    ("request_kind", "chat"),
                    ("outcome", "cancelled")
                ],
                0,
                1.0
            ),
            distribution(
                REQUEST_DURATION,
                &[
                    ("route", route),
                    ("request_kind", "chat"),
                    ("outcome", "cancelled")
                ],
                0,
                0.0
            ),
        ]
    );
    let local = local_attempt(route);
    assert_eq!(
        router.attempt_records(),
        vec![
            counter(ATTEMPTS, &with(&local, "outcome", "cancelled"), 0, 1.0),
            distribution(
                ATTEMPT_DURATION,
                &with(&local, "outcome", "cancelled"),
                0,
                0.0
            ),
        ]
    );
}

#[tokio::test]
async fn admission_rejections_count_with_the_route_only_once_it_is_known() {
    let router = MeteredRouter::start().await;

    for route in ["missing", "unserved"] {
        let mut client = router.send(route, true).await;
        client.read_to_end().await;
        router.finish(client).await;
    }

    assert_eq!(
        router.request_records(),
        vec![
            counter(
                REQUESTS,
                &[("request_kind", "chat"), ("outcome", "rejected")],
                0,
                1.0
            ),
            // A known route holds the request while its member could wake; none does.
            distribution(
                REQUEST_WAIT,
                &[
                    ("route", &router.unserved),
                    ("request_kind", "chat"),
                    ("outcome", "unavailable")
                ],
                0,
                0.0
            ),
            counter(
                REQUESTS,
                &[
                    ("route", &router.unserved),
                    ("request_kind", "chat"),
                    ("outcome", "rejected")
                ],
                0,
                1.0
            ),
        ]
    );
}

#[tokio::test]
async fn concurrent_requests_peak_in_flight_at_their_concurrency_then_return_to_zero() {
    let router = MeteredRouter::start().await;
    let mut clients = Vec::new();
    let mut upstreams = Vec::new();
    for _ in 0..3 {
        clients.push(router.send("chat", true).await);
        upstreams.push(router.next_upstream_call().await);
    }

    router.clock.advance(Duration::from_secs(1));
    assert_eq!(router.in_flight_sample(1).await, 3.0);
    for (upstream, client) in upstreams.iter_mut().zip(&mut clients) {
        upstream.start_stream("Hi").await;
        upstream.finish_stream().await;
        client.read_to_end().await;
    }
    for client in clients {
        router.finish(client).await;
    }
    router.clock.advance(Duration::from_secs(1));

    assert_eq!(router.in_flight_sample(2).await, 0.0);
    let samples = router.in_flight_values();
    assert_eq!(samples.iter().copied().fold(0.0, f64::max), 3.0);
}

#[tokio::test]
async fn per_request_samples_follow_adjacent_activity_and_leave_quiet_slots_empty() {
    let router = MeteredRouter::start_with(Script::Complete).await;
    let chat = upstream_attempt(&router.chat);
    let decision = [
        ("route", router.decision.as_str()),
        ("request_kind", "decision"),
        ("deployment", DEPLOYMENT),
        ("model", LOCAL_MODEL),
        ("node", WORKER_NODE_ID),
        ("target_kind", "local"),
    ];
    let usage = serde_json::json!({
        "prompt_tokens": 12, "completion_tokens": 13, "total_tokens": 25,
        "prompt_tokens_details": {"cached_tokens": 4},
    });
    let advance = |seconds| router.clock.advance(Duration::from_secs(seconds));

    let mut streamed = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;
    advance(2);
    upstream.start_stream("Hi").await;
    streamed.read_until("Hi").await;
    advance(2);
    upstream.finish_stream_with_usage(Some(usage.clone())).await;
    streamed.read_to_end().await;
    router.finish(streamed).await;

    let mut whole = router.send("chat", false).await;
    let mut upstream = router.next_upstream_call().await;
    advance(1);
    upstream.complete(Some(usage)).await;
    whole.read_to_end().await;
    router.finish(whole).await;

    let mut missing = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;
    advance(3);
    upstream.start_stream("Hi").await;
    missing.read_until("Hi").await;
    advance(2);
    upstream.finish_stream().await;
    missing.read_to_end().await;
    router.finish(missing).await;

    advance(1);
    client_received(&router, SYSTEM_ONE_REQUEST).await;

    advance(92);
    let mut one_token = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;
    advance(1);
    upstream.start_stream("Hi").await;
    one_token.read_until("Hi").await;
    advance(1);
    upstream
        .finish_stream_with_usage(Some(serde_json::json!({
            "prompt_tokens": 8, "completion_tokens": 1, "total_tokens": 9,
            "prompt_tokens_details": {"cached_tokens": 8},
        })))
        .await;
    one_token.read_to_end().await;
    router.finish(one_token).await;

    let request_records = router.request_records();
    let requests = |metric| records_of(&request_records, metric);
    let chat_request = &[("route", router.chat.as_str()), ("request_kind", "chat")];
    let decision_request = &[
        ("route", router.decision.as_str()),
        ("request_kind", "decision"),
    ];
    let chat_success = with(chat_request, "outcome", "success");
    let decision_success = with(decision_request, "outcome", "success");
    assert_eq!(
        requests(REQUEST_DURATION),
        [
            distribution(REQUEST_DURATION, &chat_success, 4, 4.0),
            distribution(REQUEST_DURATION, &chat_success, 5, 1.0),
            distribution(REQUEST_DURATION, &chat_success, 10, 5.0),
            distribution(REQUEST_DURATION, &decision_success, 11, 0.0),
            distribution(REQUEST_DURATION, &chat_success, 105, 2.0),
        ]
    );
    let route = &[("route", router.chat.as_str())];
    assert_eq!(
        requests(REQUEST_TTFT),
        [
            distribution(REQUEST_TTFT, route, 4, 2.0),
            distribution(REQUEST_TTFT, route, 10, 3.0),
            distribution(REQUEST_TTFT, route, 105, 1.0),
        ]
    );

    let attempt_records = router.attempt_records();
    let attempts = |metric| records_of(&attempt_records, metric);
    let chat_attempt_success = with(&chat, "outcome", "success");
    let decision_attempt_success = with(&decision, "outcome", "success");
    assert_eq!(
        attempts(ATTEMPT_DURATION),
        [
            distribution(ATTEMPT_DURATION, &chat_attempt_success, 4, 4.0),
            distribution(ATTEMPT_DURATION, &chat_attempt_success, 5, 1.0),
            distribution(ATTEMPT_DURATION, &chat_attempt_success, 10, 5.0),
            distribution(ATTEMPT_DURATION, &decision_attempt_success, 11, 0.0),
            distribution(ATTEMPT_DURATION, &chat_attempt_success, 105, 2.0),
        ]
    );
    assert_eq!(
        attempts(ATTEMPT_TTFT),
        [
            distribution(ATTEMPT_TTFT, &chat, 4, 2.0),
            distribution(ATTEMPT_TTFT, &chat, 10, 3.0),
            distribution(ATTEMPT_TTFT, &chat, 105, 1.0),
        ]
    );
    // A whole response has usage, but no token timings. Missing usage, a decision, and a fully
    // cached one-token response do not fabricate speed samples either.
    for (metric, value) in [(ATTEMPT_PREFILL_RATE, 4.0), (ATTEMPT_DECODE_RATE, 6.0)] {
        assert_eq!(attempts(metric), [distribution(metric, &chat, 4, value)]);
    }
    for (metric, chat_value, decision_value, one_token_value) in [
        (TOKENS_PROMPT, 12.0, 4.0, 8.0),
        (TOKENS_COMPLETION, 13.0, 0.0, 1.0),
    ] {
        assert_eq!(
            attempts(metric),
            [
                counter(metric, &chat, 4, chat_value),
                counter(metric, &chat, 5, chat_value),
                counter(metric, &decision, 11, decision_value),
                counter(metric, &chat, 105, one_token_value),
            ]
        );
    }
    assert_eq!(
        attempts(TOKENS_CACHED_PROMPT),
        [
            counter(TOKENS_CACHED_PROMPT, &chat, 4, 4.0),
            counter(TOKENS_CACHED_PROMPT, &chat, 5, 4.0),
            counter(TOKENS_CACHED_PROMPT, &chat, 105, 8.0),
        ]
    );
    assert_eq!(
        attempts(USAGE_MISSING),
        [counter(
            USAGE_MISSING,
            &with(chat_request, "deployment", UPSTREAM_DEPLOYMENT),
            10,
            1.0,
        )]
    );
    // Each of the five requests and five attempts shows the values its metrics recorded.
    assert_eq!(assert_rows_match_metrics(&router).await, 10);
}

#[tokio::test]
async fn a_streamed_attempt_records_its_tokens_and_decode_and_prefill_speeds() {
    let router = MeteredRouter::start().await;
    let mut client = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;

    // The engine generates tokens the stream never shows as content, before the first content
    // delta and after the last one.
    router.clock.advance(Duration::from_secs(2));
    upstream.open_stream().await;
    client.read_until("assistant").await;
    router.clock.advance(Duration::from_secs(2));
    upstream.delta("Hi").await;
    client.read_until("Hi").await;
    router.clock.advance(Duration::from_secs(3));
    upstream.delta(" there").await;
    client.read_until(" there").await;
    router.clock.advance(Duration::from_secs(1));
    upstream
        .finish_stream_with_usage(Some(serde_json::json!({
            "prompt_tokens": 12, "completion_tokens": 13, "total_tokens": 25,
            "prompt_tokens_details": {"cached_tokens": 4},
        })))
        .await;
    client.read_to_end().await;
    router.finish(client).await;

    let attempt = upstream_attempt(&router.chat);
    assert_eq!(
        router.attempt_records(),
        vec![
            counter(ATTEMPTS, &with(&attempt, "outcome", "success"), 8, 1.0),
            distribution(
                ATTEMPT_DURATION,
                &with(&attempt, "outcome", "success"),
                8,
                8.0
            ),
            distribution(ATTEMPT_TTFT, &attempt, 8, 4.0),
            counter(TOKENS_PROMPT, &attempt, 8, 12.0),
            counter(TOKENS_COMPLETION, &attempt, 8, 13.0),
            counter(TOKENS_CACHED_PROMPT, &attempt, 8, 4.0),
            // Twelve tokens after the first over the 6s from the stream's opening to its finish.
            distribution(ATTEMPT_DECODE_RATE, &attempt, 8, 2.0),
            counter(ATTEMPT_DECODE_TOKENS, &attempt, 8, 12.0),
            counter(ATTEMPT_DECODE_TIME, &attempt, 8, 6.0),
            // Eight uncached prompt tokens over the 4s to the first content delta.
            distribution(ATTEMPT_PREFILL_RATE, &attempt, 8, 2.0),
        ]
    );
}

#[tokio::test]
async fn a_streamed_attempt_on_a_node_reports_its_exact_sample_to_its_engine_start() {
    use dotcore_proto::dotcore::{
        inference::v1::{ChatFinishReason, ChatStreamFinished},
        telemetry::record::v1::{
            LaunchKey, RecordLine, RequestBatch, RequestContinuity, RequestLoad,
            RequestOutcome as RecordedOutcome, RequestSample, TimingSource, record_line::Line,
        },
    };

    let (events, stream) = mpsc::channel(8);
    let router = MeteredRouter::start_with(Script::Driven(Arc::new(std::sync::Mutex::new(Some(
        stream,
    )))))
    .await;
    let send = |event| {
        events
            .try_send(Ok(ChatStreamEvent { event: Some(event) }))
            .expect("engine event")
    };
    let mut client = router.send("fallback", true).await;
    router.node.invoker.invoked.notified().await;

    router.clock.advance(Duration::from_secs(2));
    send(Event::Started(ChatStreamStarted {
        completion_id: "completion-a".to_owned(),
        model_id: "fallback".to_owned(),
        created_at_unix_seconds: 7,
    }));
    send(Event::TextDelta(ChatTextDelta {
        choice_index: 0,
        role: None,
        content: Some(chat_text_delta::Content::TextContent("Hi".to_owned())),
    }));
    client.read_until("Hi").await;
    router.clock.advance(Duration::from_secs(3));
    send(Event::Finished(ChatStreamFinished {
        choice_index: 0,
        finish_reason: ChatFinishReason::Stop as i32,
    }));
    send(Event::Usage(TokenUsage {
        prompt_tokens: 12,
        completion_tokens: 13,
        total_tokens: 25,
        cached_prompt_tokens: Some(4),
        reasoning_tokens: None,
        draft_tokens: None,
        accepted_draft_tokens: None,
    }));
    send(Event::Completed(Default::default()));
    drop(events);
    client.read_to_end().await;
    router.finish(client).await;

    let mut batches = router.request_batches().await;
    let Some(Line::Requests(batch)) = &mut batches[0].line else {
        panic!("not a request batch");
    };
    assert!(batch.continuity.as_mut().unwrap().epoch.take().is_some());
    assert_eq!(
        batches,
        vec![RecordLine {
            record_id: String::new(),
            key: Some(LaunchKey {
                deployment_id: DEPLOYMENT.to_owned(),
                lifecycle_generation: GENERATION,
                engine_start: 1,
            }),
            line: Some(Line::Requests(RequestBatch {
                start_since_ready_ms: 60_000,
                timing_source: TimingSource::Router as i32,
                via_peer: false,
                load: Some(RequestLoad {
                    started: 1,
                    succeeded: 1,
                    most_at_once: 1,
                    largest_context_tokens: 25,
                    prompt_tokens: 12,
                    completion_tokens: 13,
                    ..RequestLoad::default()
                }),
                dropped_samples: 0,
                samples: vec![RequestSample {
                    offset_ms: 0,
                    prompt_tokens: Some(12),
                    cached_tokens: Some(4),
                    completion_tokens: Some(13),
                    images: 0,
                    prefill_ms: Some(2_000),
                    decode_ms: Some(3_000),
                    most_at_once: 1,
                    outcome: RecordedOutcome::Success as i32,
                }],
                clock_uncertainty_ms: Some(0),
                continuity: Some(RequestContinuity {
                    epoch: None,
                    first_attempt_sequence: Some(2),
                    next_attempt_sequence: Some(3),
                    end_since_ready_ms: None,
                    terminal: None,
                    lost_attempts: Some(0),
                    unmatched_attempts: Some(0),
                }),
            })),
        }]
    );
}

#[tokio::test]
async fn a_memory_refusal_answers_the_client_as_any_engine_error_and_is_recorded_as_one() {
    use dotcore_proto::dotcore::telemetry::record::v1::{
        RequestOutcome as RecordedOutcome, record_line::Line,
    };

    let refusal = r#"{"error":{"code":null,"message":"Context size has been exceeded.","param":null,"type":"upstream_error"}}"#;
    let started = Event::Started(ChatStreamStarted {
        completion_id: "completion-a".to_owned(),
        model_id: "fallback".to_owned(),
        created_at_unix_seconds: 7,
    });
    for (case, script, stream, status_line, ending) in [
        (
            "answered",
            Script::MemoryRefusal,
            false,
            "HTTP/1.1 502 ",
            refusal.to_owned(),
        ),
        (
            "mid-stream",
            Script::StreamThenRefuseForMemory(vec![started]),
            true,
            "HTTP/1.1 200 ",
            format!("data: {refusal}\n\n"),
        ),
    ] {
        let router = MeteredRouter::start_with(script).await;
        let mut client = router.send("fallback", stream).await;
        client.read_to_end().await;
        let received = String::from_utf8(std::mem::take(&mut client.received)).expect("UTF-8");
        router.finish(client).await;

        // The engine's own message reaches the client, as for any engine error it names, and
        // the route doesn't fall back.
        assert!(received.starts_with(status_line), "{case}: {received}");
        assert!(received.ends_with(&ending), "{case}: {received}");
        assert_eq!(router.node.invoker.invoked_models(), ["fallback"], "{case}");
        let [line] = router
            .request_batches()
            .await
            .try_into()
            .expect("one batch");
        let Some(Line::Requests(batch)) = line.line else {
            panic!("{case}: a request batch");
        };
        assert_eq!(
            (
                batch
                    .load
                    .map(|load| (load.memory_refused, load.other_errors)),
                batch
                    .samples
                    .iter()
                    .map(|sample| sample.outcome)
                    .collect::<Vec<_>>()
            ),
            (Some((1, 0)), vec![RecordedOutcome::MemoryRefusal as i32]),
            "{case}"
        );
    }
}

#[tokio::test]
async fn a_non_streamed_attempt_records_its_duration_and_tokens_without_speeds() {
    let router = MeteredRouter::start().await;
    let mut client = router.send("chat", false).await;
    let mut upstream = router.next_upstream_call().await;

    router.clock.advance(Duration::from_secs(4));
    upstream.complete(None).await;
    client.read_to_end().await;
    router.finish(client).await;

    let attempt = upstream_attempt(&router.chat);
    assert_eq!(
        router.attempt_records(),
        vec![
            counter(ATTEMPTS, &with(&attempt, "outcome", "success"), 4, 1.0),
            distribution(
                ATTEMPT_DURATION,
                &with(&attempt, "outcome", "success"),
                4,
                4.0
            ),
            counter(TOKENS_PROMPT, &attempt, 4, 21.0),
            counter(TOKENS_COMPLETION, &attempt, 4, 7.0),
        ]
    );
}

#[tokio::test]
async fn a_refused_attempt_counts_against_its_deployment_and_the_next_times_its_own_first_token() {
    let router = MeteredRouter::start().await;
    let mut client = router.send("fallback", true).await;

    router.wait_for_local_invocation().await;
    router.clock.advance(Duration::from_secs(2));
    router.release_refusal.notify_one();
    let mut upstream = router.next_upstream_call().await;
    router.clock.advance(Duration::from_secs(1));
    upstream.start_stream("Hi").await;
    client.read_until("Hi").await;
    router.clock.advance(Duration::from_secs(1));
    upstream.finish_stream().await;
    client.read_to_end().await;
    router.finish(client).await;

    let route = &router.fallback;
    let local = local_attempt(route);
    let upstream = upstream_attempt(route);
    assert_eq!(
        router.attempt_records(),
        vec![
            counter(
                ATTEMPTS,
                &with(&with(&local, "outcome", "failed"), "stage", "upstream"),
                2,
                1.0
            ),
            distribution(ATTEMPT_DURATION, &with(&local, "outcome", "failed"), 2, 2.0),
            counter(ATTEMPTS, &with(&upstream, "outcome", "success"), 4, 1.0),
            distribution(
                ATTEMPT_DURATION,
                &with(&upstream, "outcome", "success"),
                4,
                2.0
            ),
            distribution(ATTEMPT_TTFT, &upstream, 4, 1.0),
            counter(
                USAGE_MISSING,
                &[
                    ("route", route),
                    ("request_kind", "chat"),
                    ("deployment", UPSTREAM_DEPLOYMENT)
                ],
                4,
                1.0
            ),
        ]
    );
}

#[tokio::test]
async fn a_successful_attempt_without_usage_counts_missing_usage_and_no_tokens() {
    let router = MeteredRouter::start_with(Script::Complete).await;
    let mut client = router.send("fallback", false).await;

    client.read_to_end().await;
    router.finish(client).await;

    let route = &router.fallback;
    let local = local_attempt(route);
    assert_eq!(
        router.attempt_records(),
        vec![
            counter(ATTEMPTS, &with(&local, "outcome", "success"), 0, 1.0),
            distribution(
                ATTEMPT_DURATION,
                &with(&local, "outcome", "success"),
                0,
                0.0
            ),
            counter(
                USAGE_MISSING,
                &[
                    ("route", route),
                    ("request_kind", "chat"),
                    ("deployment", DEPLOYMENT)
                ],
                0,
                1.0
            ),
        ]
    );
}

#[test]
fn a_failed_client_write_cancels_the_attempt_rather_than_failing_its_deployment() {
    let cases = [
        (
            Ok(StreamWriteOutcome::Complete),
            (RequestOutcome::Success, None),
        ),
        (
            Ok(StreamWriteOutcome::Cancelled(
                RequestCancellationReason::ClientDisconnected,
            )),
            (RequestOutcome::Cancelled, None),
        ),
        (
            Ok(StreamWriteOutcome::Failed {
                error_kind: "upstream",
                failure_stage: "sse_decoding",
                committed: true,
                status: 200,
                memory_refusal: false,
            }),
            (RequestOutcome::Failed, Some("sse_decoding")),
        ),
        (
            Err(OpenAiWriteError::io(std::io::Error::from(
                std::io::ErrorKind::BrokenPipe,
            ))),
            (RequestOutcome::Cancelled, None),
        ),
        (
            Err(OpenAiWriteError::encoding(anyhow::anyhow!("frame"))),
            (RequestOutcome::Failed, Some("stream_encoding")),
        ),
    ];

    for (result, expected) in cases {
        assert_eq!(stream_attempt_end(&result), expected, "{result:?}");
    }
}

#[test]
fn a_target_refusing_a_request_mid_stream_rejects_the_attempt_as_without_a_stream() {
    for stage in ["invalid_request", "unsupported_capability"] {
        let result = Ok(StreamWriteOutcome::Failed {
            error_kind: stage,
            failure_stage: stage,
            committed: true,
            status: 200,
            memory_refusal: false,
        });

        assert_eq!(
            stream_attempt_end(&result),
            (RequestOutcome::Rejected, Some(stage))
        );
    }
}

#[tokio::test]
async fn a_system_one_decision_answers_under_its_route_name_and_records_decision_samples() {
    let router = MeteredRouter::start_with(Script::Complete).await;

    let response = String::from_utf8(client_received(&router, SYSTEM_ONE_REQUEST).await)
        .expect("UTF-8 response");

    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    assert!(
        response.ends_with(
            r#"{"model":"decision","answers":{"urgent":{"type":"noul","noul":0.75}},"usage":{"input_tokens":4,"output_tokens":0}}"#
        ),
        "{response}"
    );
    assert_eq!(
        router.request_records(),
        vec![
            counter(
                REQUESTS,
                &[
                    ("route", &router.decision),
                    ("request_kind", "decision"),
                    ("outcome", "success")
                ],
                0,
                1.0
            ),
            distribution(
                REQUEST_DURATION,
                &[
                    ("route", &router.decision),
                    ("request_kind", "decision"),
                    ("outcome", "success")
                ],
                0,
                0.0
            ),
        ]
    );
}

#[tokio::test]
async fn a_decision_engine_rejection_passes_through_with_its_status() {
    let router = MeteredRouter::start_with(Script::Passthrough).await;

    let response = String::from_utf8(client_received(&router, SYSTEM_ONE_REQUEST).await)
        .expect("UTF-8 response");

    assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
    assert!(
        response.ends_with(
            r#"{"error":{"code":null,"message":"The inference engine rejected the request.","param":null,"type":"upstream_error"}}"#
        ),
        "{response}"
    );
}

#[tokio::test]
async fn an_oversized_decision_is_a_context_length_error_that_never_falls_back() {
    let router = MeteredRouter::start_with(Script::InvalidRequest(
        crate::inference::InvalidRequest::context_length(),
    ))
    .await;
    let request = SYSTEM_ONE_REQUEST.replace(r#""model":"decision""#, r#""model":"fallback""#);

    let response =
        String::from_utf8(client_received(&router, &request).await).expect("UTF-8 response");

    assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
    assert!(
        response.ends_with(
            r#"{"error":{"code":"context_length_exceeded","message":"The request is larger than the deployment's context.","param":null,"type":"invalid_request_error"}}"#
        ),
        "{response}"
    );
    assert_eq!(router.node.invoker.invoked_models(), ["fallback"]);
    let local = local_attempt(&router.fallback)
        .into_iter()
        .map(|(name, value)| match name {
            "request_kind" => (name, "decision"),
            _ => (name, value),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        router.attempt_records(),
        vec![
            counter(
                ATTEMPTS,
                &with(
                    &with(&local, "outcome", "rejected"),
                    "stage",
                    "invalid_request"
                ),
                0,
                1.0
            ),
            distribution(
                ATTEMPT_DURATION,
                &with(&local, "outcome", "rejected"),
                0,
                0.0
            ),
        ]
    );
}

#[tokio::test]
async fn a_streamed_responses_context_refusal_is_a_failed_event_and_others_keep_their_error() {
    let router = MeteredRouter::start_with(Script::InvalidRequest(
        crate::inference::InvalidRequest::context_length(),
    ))
    .await;

    let streamed = r#"{"model":"fallback","input":"Hello","store":false,"stream":true}"#;
    let mut client = router.send_to("/v1/responses", streamed).await;
    client.read_to_end().await;
    let received = String::from_utf8(std::mem::take(&mut client.received)).expect("UTF-8");
    router.finish(client).await;
    let (head, body) = received.split_once("\r\n\r\n").expect("HTTP response");
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(
        head.contains("Content-Type: text/event-stream\r\n"),
        "{head}"
    );
    assert_eq!(
        body,
        concat!(
            "event: response.failed\n",
            r#"data: {"response":{"created_at":0,"error":{"code":"context_length_exceeded","message":"The request is larger than the deployment's context."},"id":"resp_pending","incomplete_details":null,"model":"","object":"response","output":[],"status":"failed","store":false},"type":"response.failed"}"#,
            "\n\n"
        )
    );

    for (path, request) in [
        (
            "/v1/responses",
            r#"{"model":"fallback","input":"Hello","store":false,"stream":false}"#,
        ),
        (
            "/v1/chat/completions",
            r#"{"model":"fallback","messages":[{"role":"user","content":"Hello"}],"stream":true}"#,
        ),
    ] {
        let mut client = router.send_to(path, request).await;
        client.read_to_end().await;
        let received = String::from_utf8(std::mem::take(&mut client.received)).expect("UTF-8");
        router.finish(client).await;
        assert!(received.starts_with("HTTP/1.1 400 "), "{path}: {received}");
        assert!(
            received.ends_with(
                r#"{"error":{"code":"context_length_exceeded","message":"The request is larger than the deployment's context.","param":null,"type":"invalid_request_error"}}"#
            ),
            "{path}: {received}"
        );
    }
}

#[tokio::test]
async fn a_decision_on_a_route_serving_only_chat_is_invalid_and_never_dispatched() {
    let router = MeteredRouter::start_with(Script::Complete).await;
    let request = SYSTEM_ONE_REQUEST.replace(r#""model":"decision""#, r#""model":"chat""#);

    let response =
        String::from_utf8(client_received(&router, &request).await).expect("UTF-8 response");

    assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
    assert!(
        response.ends_with(
            r#"{"error":{"code":"unsupported_request_kind","message":"The requested model route does not serve this kind of request.","param":"model","type":"invalid_request_error"}}"#
        ),
        "{response}"
    );
    assert!(router.node.invoker.invoked_models().is_empty());
}

#[test]
fn a_responses_answer_with_several_choices_fails_its_attempt_as_its_stream_would() {
    let answer = |choices: usize| {
        Ok(InferenceResponse::Chat(ChatResponse::Complete(
            ChatCompletionResult {
                choices: vec![ChatCompletionChoice::default(); choices],
                ..Default::default()
            },
        )))
    };
    let namespaces = crate::router::openai::ToolNamespaces::default();
    let responses = OpenAiRoute::Chat(ChatRoute::Responses(&namespaces));

    assert_eq!(
        answered_attempt_end(responses, None, &answer(2)),
        Some((RequestOutcome::Failed, Some("unexpected_choice")))
    );
    assert_eq!(
        answered_attempt_end(responses, None, &answer(1)),
        Some((RequestOutcome::Success, None))
    );
    assert_eq!(
        answered_attempt_end(OpenAiRoute::Chat(ChatRoute::Completions), None, &answer(2)),
        Some((RequestOutcome::Success, None))
    );
}

#[tokio::test]
async fn a_request_dropped_mid_attempt_records_its_open_attempt_as_cancelled() {
    let router = MeteredRouter::start().await;
    let client = router.send("chat", true).await;
    let _upstream = router.next_upstream_call().await;

    router.clock.advance(Duration::from_secs(2));
    client.handler.abort();
    let ended = tokio::time::timeout(WAIT_DEADLINE, client.handler)
        .await
        .expect("connection deadline");

    assert!(ended.expect_err("aborted connection").is_cancelled());
    let attempt = upstream_attempt(&router.chat);
    assert_eq!(
        router.attempt_records(),
        vec![
            counter(ATTEMPTS, &with(&attempt, "outcome", "cancelled"), 2, 1.0),
            distribution(
                ATTEMPT_DURATION,
                &with(&attempt, "outcome", "cancelled"),
                2,
                2.0
            ),
        ]
    );
}

#[tokio::test]
async fn a_stream_failing_midway_fails_its_attempt_and_keeps_the_usage_that_arrived() {
    let router = MeteredRouter::start_with(Script::StreamThenFail(vec![
        Event::Started(ChatStreamStarted {
            completion_id: "completion-a".to_owned(),
            model_id: "fallback".to_owned(),
            created_at_unix_seconds: 7,
        }),
        Event::TextDelta(ChatTextDelta {
            choice_index: 0,
            role: None,
            content: Some(chat_text_delta::Content::TextContent("Hi".to_owned())),
        }),
        Event::Usage(TokenUsage {
            prompt_tokens: 9,
            completion_tokens: 3,
            total_tokens: 12,
            cached_prompt_tokens: Some(2),
            reasoning_tokens: None,
            draft_tokens: None,
            accepted_draft_tokens: None,
        }),
    ]))
    .await;
    let mut client = router.send("fallback", true).await;

    client.read_to_end().await;
    router.finish(client).await;

    let local = local_attempt(&router.fallback);
    assert_eq!(
        router.attempt_records(),
        vec![
            counter(
                ATTEMPTS,
                &with(&with(&local, "outcome", "failed"), "stage", "upstream"),
                0,
                1.0
            ),
            distribution(ATTEMPT_DURATION, &with(&local, "outcome", "failed"), 0, 0.0),
            distribution(ATTEMPT_TTFT, &local, 0, 0.0),
            counter(TOKENS_PROMPT, &local, 0, 9.0),
            counter(TOKENS_COMPLETION, &local, 0, 3.0),
            counter(TOKENS_CACHED_PROMPT, &local, 0, 2.0),
        ]
    );
}

#[tokio::test]
async fn a_streamed_request_is_in_flight_until_its_response_ends_and_finishes_at_its_end() {
    let router = MeteredRouter::start().await;
    let ready_since = router.clock.now();
    let mut client = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(UPSTREAM_DEPLOYMENT))
            .in_flight,
        1
    );

    router.clock.advance(Duration::from_secs(2));
    upstream.start_stream("Hi").await;
    client.read_until("Hi").await;
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(UPSTREAM_DEPLOYMENT))
            .in_flight,
        1
    );
    router.clock.advance(Duration::from_secs(3));
    upstream.finish_stream().await;
    client.read_to_end().await;
    router.finish(client).await;

    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(UPSTREAM_DEPLOYMENT)),
        DeploymentActivity {
            in_flight: 0,
            last_finished: Some(ready_since + Duration::from_secs(5)),
            ready_since: Some(ready_since),
            closed_by: std::collections::BTreeSet::new(),
        }
    );
}

#[tokio::test]
async fn a_fallback_moves_the_request_in_flight_from_the_refusing_member_to_the_next() {
    let router = MeteredRouter::start().await;
    let started = router.clock.now();
    let mut client = router.send("fallback", true).await;

    router.wait_for_local_invocation().await;
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(DEPLOYMENT))
            .in_flight,
        1
    );
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(UPSTREAM_DEPLOYMENT))
            .in_flight,
        0
    );
    router.clock.advance(Duration::from_secs(2));
    router.release_refusal.notify_one();
    let mut upstream = router.next_upstream_call().await;
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(DEPLOYMENT))
            .in_flight,
        0
    );
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(DEPLOYMENT))
            .last_finished,
        Some(started + Duration::from_secs(2))
    );
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(UPSTREAM_DEPLOYMENT))
            .in_flight,
        1
    );

    router.clock.advance(Duration::from_secs(1));
    upstream.start_stream("Hi").await;
    upstream.finish_stream().await;
    client.read_to_end().await;
    router.finish(client).await;

    let upstream_activity = router
        .activity
        .activity(&deployment_id_for_test(UPSTREAM_DEPLOYMENT));
    assert_eq!(upstream_activity.in_flight, 0);
    assert_eq!(
        upstream_activity.last_finished,
        Some(started + Duration::from_secs(3))
    );
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(DEPLOYMENT))
            .last_finished,
        Some(started + Duration::from_secs(2))
    );
}

#[tokio::test]
async fn a_client_cancelling_mid_stream_ends_its_request_in_flight() {
    let router = MeteredRouter::start().await;
    let started = router.clock.now();
    let mut client = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;
    upstream.start_stream("Hi").await;
    client.read_until("Hi").await;
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(UPSTREAM_DEPLOYMENT))
            .in_flight,
        1
    );

    router.clock.advance(Duration::from_secs(2));
    drop(client.stream);
    tokio::time::timeout(WAIT_DEADLINE, client.handler)
        .await
        .expect("connection deadline")
        .expect("connection task")
        .expect("connection");

    let activity = router
        .activity
        .activity(&deployment_id_for_test(UPSTREAM_DEPLOYMENT));
    assert_eq!(activity.in_flight, 0);
    assert_eq!(
        activity.last_finished,
        Some(started + Duration::from_secs(2))
    );
    drop(upstream);
}

#[tokio::test]
async fn a_request_admitted_before_an_idle_close_holds_it_off_and_is_answered_in_full() {
    let router = MeteredRouter::start().await;
    let mut client = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;
    upstream.start_stream("Hi").await;
    client.read_until("Hi").await;

    assert_eq!(
        router.activity.close(
            &deployment_id_for_test(UPSTREAM_DEPLOYMENT),
            CloseOwner::IdlePause
        ),
        Err(CloseRefusal::InFlight)
    );
    upstream.delta(" there").await;
    upstream.finish_stream().await;
    client.read_to_end().await;
    let received = String::from_utf8(client.received.clone()).expect("UTF-8 response");
    router.finish(client).await;

    assert_full_stream(&received);
    assert_eq!(
        router.activity.close(
            &deployment_id_for_test(UPSTREAM_DEPLOYMENT),
            CloseOwner::IdlePause
        ),
        Ok(())
    );
}

#[tokio::test]
async fn a_request_admitted_before_a_swap_close_is_answered_in_full_then_drains() {
    let router = MeteredRouter::start().await;
    let mut client = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;
    upstream.start_stream("Hi").await;
    client.read_until("Hi").await;

    router
        .activity
        .close(
            &deployment_id_for_test(UPSTREAM_DEPLOYMENT),
            CloseOwner::Swap,
        )
        .expect("swap close");
    let mut late = router.send("chat", false).await;
    late.read_to_end().await;
    let late_response = String::from_utf8(late.received.clone()).expect("UTF-8 response");
    router.finish(late).await;
    assert!(late_response.starts_with("HTTP/1.1 503"), "{late_response}");
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(UPSTREAM_DEPLOYMENT))
            .in_flight,
        1
    );

    upstream.delta(" there").await;
    upstream.finish_stream().await;
    client.read_to_end().await;
    let received = String::from_utf8(client.received.clone()).expect("UTF-8 response");
    router.finish(client).await;

    assert_full_stream(&received);
    tokio::time::timeout(WAIT_DEADLINE, router.activity.drained())
        .await
        .expect("drain notification");
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(UPSTREAM_DEPLOYMENT))
            .in_flight,
        0
    );
}

#[tokio::test]
async fn a_request_arriving_after_an_idle_close_gets_the_unavailable_answer() {
    let router = MeteredRouter::start().await;
    router
        .activity
        .close(
            &deployment_id_for_test(UPSTREAM_DEPLOYMENT),
            CloseOwner::IdlePause,
        )
        .expect("idle close");

    let mut client = router.send("chat", false).await;
    client.read_to_end().await;
    let response = String::from_utf8(client.received.clone()).expect("UTF-8 response");
    router.finish(client).await;

    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    assert!(response.contains("model_not_ready"), "{response}");
    assert_eq!(
        router
            .activity
            .activity(&deployment_id_for_test(UPSTREAM_DEPLOYMENT))
            .in_flight,
        0
    );
}

#[tokio::test]
async fn a_streamed_request_and_its_attempt_move_through_their_states_with_the_metric_values() {
    let router = MeteredRouter::start().await;
    let route = RecentRequestScope::Route(router.chat.clone());
    let deployment = RecentRequestScope::Deployment(UPSTREAM_DEPLOYMENT.to_owned());
    let state = |rows: Vec<RecentRequest>| {
        rows.iter()
            .map(|row| (row.state, row.first_token_latency))
            .collect::<Vec<_>>()
    };
    let mut client = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;
    let processing = vec![(RecentRequestState::Processing, None)];
    assert_eq!(state(router.rows(route.clone()).await), processing);
    assert_eq!(state(router.rows(deployment.clone()).await), processing);

    router.clock.advance(Duration::from_secs(2));
    upstream.open_stream().await;
    client.read_until("assistant").await;
    router.clock.advance(Duration::from_secs(2));
    upstream.delta("Hi").await;
    client.read_until("Hi").await;
    let generating = vec![(RecentRequestState::Generating, Some(Duration::from_secs(4)))];
    assert_eq!(state(router.rows(route.clone()).await), generating);
    assert_eq!(state(router.rows(deployment.clone()).await), generating);
    router.clock.advance(Duration::from_secs(3));
    upstream.delta(" there").await;
    client.read_until(" there").await;
    router.clock.advance(Duration::from_secs(1));
    upstream
        .finish_stream_with_usage(Some(serde_json::json!({
            "prompt_tokens": 12, "completion_tokens": 13, "total_tokens": 25,
            "prompt_tokens_details": {"cached_tokens": 4},
        })))
        .await;
    client.read_to_end().await;
    router.finish(client).await;

    // The same values as the attempt's metrics: eight uncached prompt tokens over 4s to the first
    // content, and twelve tokens after the first over the 6s from the stream's opening.
    let measured = RecentRequest {
        state: RecentRequestState::Succeeded,
        finished_at: Some(FrozenClock::wall_start() + Duration::from_secs(8)),
        model_deployment_id: Some(UPSTREAM_DEPLOYMENT.to_owned()),
        elapsed: Some(Duration::from_secs(8)),
        first_token_latency: Some(Duration::from_secs(4)),
        input_tokens: Some(12),
        cached_input_tokens: Some(4),
        output_tokens: Some(13),
        prompt_tokens_per_second: Some(2.0),
        generation_tokens_per_second: Some(2.0),
        ..row(&router.chat, 1, 0, true, 0)
    };
    assert_eq!(
        router.rows(route).await,
        [RecentRequest {
            attempt_count: 1,
            ..measured.clone()
        }]
    );
    assert_eq!(
        router.rows(deployment).await,
        [RecentRequest {
            key: request_key(1, 1),
            ..measured
        }]
    );
    // Updates come at lifecycle steps, not per token, and each row finishes once.
    assert_eq!(
        router
            .published
            .rows()
            .iter()
            .map(|row| (row.key.attempt, row.state))
            .collect::<Vec<_>>(),
        [
            (0, RecentRequestState::Waiting),
            (1, RecentRequestState::Processing),
            (0, RecentRequestState::Processing),
            (1, RecentRequestState::Generating),
            (0, RecentRequestState::Generating),
            (1, RecentRequestState::Succeeded),
            (0, RecentRequestState::Generating),
            (0, RecentRequestState::Succeeded),
        ]
    );
}

#[tokio::test]
async fn whole_answers_decisions_and_missing_usage_leave_unmeasured_values_absent() {
    let router = MeteredRouter::start_with(Script::Complete).await;
    let mut whole = router.send("chat", false).await;
    let mut upstream = router.next_upstream_call().await;
    router.clock.advance(Duration::from_secs(4));
    upstream.complete(None).await;
    whole.read_to_end().await;
    router.finish(whole).await;
    let mut missing = router.send("chat", true).await;
    let mut upstream = router.next_upstream_call().await;
    router.clock.advance(Duration::from_secs(1));
    upstream.start_stream("Hi").await;
    missing.read_until("Hi").await;
    upstream.finish_stream().await;
    missing.read_to_end().await;
    router.finish(missing).await;
    client_received(&router, SYSTEM_ONE_REQUEST).await;

    let measured = |rows: Vec<RecentRequest>| {
        rows.iter()
            .map(|row| {
                (
                    row.state,
                    row.streaming,
                    row.first_token_latency,
                    [row.input_tokens, row.cached_input_tokens, row.output_tokens],
                    [
                        row.prompt_tokens_per_second,
                        row.generation_tokens_per_second,
                    ],
                )
            })
            .collect::<Vec<_>>()
    };
    let success = RecentRequestState::Succeeded;
    assert_eq!(
        measured(
            router
                .rows(RecentRequestScope::Route(router.chat.clone()))
                .await
        ),
        [
            (
                success,
                true,
                Some(Duration::from_secs(1)),
                [None; 3],
                [None; 2]
            ),
            (success, false, None, [Some(21), None, Some(7)], [None; 2]),
        ]
    );
    assert_eq!(
        measured(
            router
                .rows(RecentRequestScope::Route(router.decision.clone()))
                .await
        ),
        [(success, false, None, [Some(4), None, Some(0)], [None; 2])]
    );
}

#[tokio::test]
async fn a_request_keeps_its_row_through_fallback_while_each_attempt_keeps_its_own_outcome() {
    let router = MeteredRouter::start().await;
    let mut client = router.send("fallback", true).await;

    router.wait_for_local_invocation().await;
    router.clock.advance(Duration::from_secs(2));
    router.release_refusal.notify_one();
    let mut upstream = router.next_upstream_call().await;
    router.clock.advance(Duration::from_secs(1));
    upstream.start_stream("Hi").await;
    client.read_until("Hi").await;
    router.clock.advance(Duration::from_secs(1));
    upstream.finish_stream().await;
    client.read_to_end().await;
    router.finish(client).await;

    let at = |seconds| Some(FrozenClock::wall_start() + Duration::from_secs(seconds));
    // The request's first token counts the failed attempt; the second attempt's starts at its
    // own dispatch.
    assert_eq!(
        router
            .rows(RecentRequestScope::Route(router.fallback.clone()))
            .await,
        [RecentRequest {
            state: RecentRequestState::Succeeded,
            finished_at: at(4),
            model_deployment_id: Some(UPSTREAM_DEPLOYMENT.to_owned()),
            attempt_count: 2,
            elapsed: Some(Duration::from_secs(4)),
            first_token_latency: Some(Duration::from_secs(3)),
            ..row(&router.fallback, 1, 0, true, 0)
        }]
    );
    assert_eq!(
        router
            .rows(RecentRequestScope::Deployment(DEPLOYMENT.to_owned()))
            .await,
        [RecentRequest {
            state: RecentRequestState::Failed,
            finished_at: at(2),
            model_deployment_id: Some(DEPLOYMENT.to_owned()),
            elapsed: Some(Duration::from_secs(2)),
            ..row(&router.fallback, 1, 1, true, 0)
        }]
    );
    assert_eq!(
        router
            .rows(RecentRequestScope::Deployment(
                UPSTREAM_DEPLOYMENT.to_owned()
            ))
            .await,
        [RecentRequest {
            state: RecentRequestState::Succeeded,
            finished_at: at(4),
            model_deployment_id: Some(UPSTREAM_DEPLOYMENT.to_owned()),
            elapsed: Some(Duration::from_secs(2)),
            first_token_latency: Some(Duration::from_secs(1)),
            ..row(&router.fallback, 1, 2, true, 2)
        }]
    );
    assert_each_row_finishes_once(&router.published.rows());
}

#[tokio::test]
async fn requests_refused_before_their_route_resolves_have_no_rows_and_later_refusals_end_once() {
    let router = MeteredRouter::start().await;
    let mut missing = router.send("missing", true).await;
    missing.read_to_end().await;
    router.finish(missing).await;
    assert_eq!(router.published.rows(), []);

    let mut unserved = router.send("unserved", true).await;
    unserved.read_to_end().await;
    router.finish(unserved).await;

    assert_eq!(
        router
            .rows(RecentRequestScope::Route(router.unserved.clone()))
            .await,
        [RecentRequest {
            state: RecentRequestState::Rejected,
            finished_at: Some(FrozenClock::wall_start()),
            waited: Some(Duration::ZERO),
            elapsed: Some(Duration::ZERO),
            ..row(&router.unserved, 1, 0, true, 0)
        }]
    );
    assert_each_row_finishes_once(&router.published.rows());
}

#[tokio::test]
async fn a_cancelled_or_timed_out_attempt_ends_its_request_and_attempt_rows_cancelled() {
    for reason in [
        RequestCancellationReason::RouteRevoked,
        RequestCancellationReason::RequestTimedOut,
    ] {
        let router = MeteredRouter::start_with(Script::CancelledBy(reason)).await;
        let mut client = router.send("fallback", false).await;
        client.read_to_end().await;
        router.finish(client).await;

        let states = |rows: Vec<RecentRequest>| {
            rows.iter()
                .map(|row| (row.key.attempt, row.state))
                .collect::<Vec<_>>()
        };
        let cancelled = RecentRequestState::Cancelled;
        assert_eq!(
            states(
                router
                    .rows(RecentRequestScope::Route(router.fallback.clone()))
                    .await
            ),
            [(0, cancelled)],
            "{reason:?}"
        );
        assert_eq!(
            states(
                router
                    .rows(RecentRequestScope::Deployment(DEPLOYMENT.to_owned()))
                    .await
            ),
            [(1, cancelled)],
            "{reason:?}"
        );
        assert_each_row_finishes_once(&router.published.rows());
    }
}

/// Asserts every row in `published` reached a finished state exactly once, and was never
/// updated after it.
fn assert_each_row_finishes_once(published: &[RecentRequest]) {
    let mut finished = std::collections::BTreeSet::new();
    for row in published {
        assert!(
            !finished.contains(&row.key),
            "{:?} updated after it finished",
            row.key
        );
        if row.state.is_finished() {
            finished.insert(row.key.clone());
        }
    }
    let keys: std::collections::BTreeSet<_> = published.iter().map(|row| &row.key).collect();
    assert_eq!(finished.len(), keys.len(), "every row finishes");
}

/// Asserts every finished row of the router's routes and deployments carries exactly the values
/// its request or attempt metrics recorded at its finish, and returns how many rows it checked.
async fn assert_rows_match_metrics(router: &MeteredRouter) -> usize {
    let records = router.recorder.records();
    let recorded = |metric: &str, label: &str, value: &str, at| {
        records
            .iter()
            .find(|record| {
                record.metric == metric
                    && record.observed_at == at
                    && record.labels.get(label) == Some(value)
            })
            .map(|record| match record.value {
                RecordValue::Counter(value) | RecordValue::Distribution(value) => value,
                ref other => panic!("router metrics record counters and distributions: {other:?}"),
            })
    };
    let seconds = |duration: Option<Duration>| duration.map(|duration| duration.as_secs_f64());
    let count = |tokens: Option<u64>| tokens.map(|tokens| tokens as f64);
    let scopes = [
        RecentRequestScope::Route(router.chat.clone()),
        RecentRequestScope::Route(router.decision.clone()),
        RecentRequestScope::Route(router.fallback.clone()),
        RecentRequestScope::Deployment(DEPLOYMENT.to_owned()),
        RecentRequestScope::Deployment(UPSTREAM_DEPLOYMENT.to_owned()),
    ];
    let mut checked = 0;
    for scope in scopes {
        for row in router.rows(scope).await {
            let at = row.finished_at.expect("finished row");
            checked += 1;
            if row.key.attempt == 0 {
                let route = |metric| recorded(metric, "route", &row.inference_route_id, at);
                assert_eq!(seconds(row.elapsed), route(REQUEST_DURATION), "{row:?}");
                assert_eq!(
                    seconds(row.first_token_latency),
                    route(REQUEST_TTFT),
                    "{row:?}"
                );
                continue;
            }
            let deployment_id = row.model_deployment_id.as_deref().expect("deployment");
            let attempt = |metric| recorded(metric, "deployment", deployment_id, at);
            assert_eq!(seconds(row.elapsed), attempt(ATTEMPT_DURATION), "{row:?}");
            assert_eq!(
                seconds(row.first_token_latency),
                attempt(ATTEMPT_TTFT),
                "{row:?}"
            );
            assert_eq!(count(row.input_tokens), attempt(TOKENS_PROMPT), "{row:?}");
            assert_eq!(
                count(row.cached_input_tokens),
                attempt(TOKENS_CACHED_PROMPT),
                "{row:?}"
            );
            assert_eq!(
                count(row.output_tokens),
                attempt(TOKENS_COMPLETION),
                "{row:?}"
            );
            assert_eq!(
                row.prompt_tokens_per_second,
                attempt(ATTEMPT_PREFILL_RATE),
                "{row:?}"
            );
            assert_eq!(
                row.generation_tokens_per_second,
                attempt(ATTEMPT_DECODE_RATE),
                "{row:?}"
            );
        }
    }
    checked
}

/// Key of request `ordinal`, the order its route resolved in, and of its `attempt`.
fn request_key(ordinal: u64, attempt: u32) -> RecentRequestKey {
    RecentRequestKey {
        request_id: format!("{ordinal:016x}"),
        attempt,
    }
}

/// A processing row of request `ordinal` on `route`, of its `attempt` when non-zero, started
/// `seconds` after the clock's start.
fn row(route: &str, ordinal: u64, attempt: u32, streaming: bool, seconds: u64) -> RecentRequest {
    RecentRequest::new(
        request_key(ordinal, attempt),
        RecentRequestState::Processing,
        streaming,
        FrozenClock::wall_start() + Duration::from_secs(seconds),
        route.to_owned(),
    )
}

/// Asserts `received` is a complete streamed answer carrying every delta.
fn assert_full_stream(received: &str) {
    assert!(received.starts_with("HTTP/1.1 200"), "{received}");
    assert!(received.contains(" there"), "{received}");
    assert!(received.ends_with("data: [DONE]\n\n"), "{received}");
}

/// A router metering into a capturing recorder, and following requests into a recent request
/// history, on a clock that moves only when advanced, with routes `chat` (one upstream target),
/// `fallback` (an in-process target that refuses when released, then the upstream target) and
/// `unserved` (a deployment without a target).
struct MeteredRouter {
    router: crate::router::InferenceRouter,
    clock: FrozenClock,
    activity: ActivityTracker,
    recorder: Arc<CapturingRecorder>,
    history: RecentRequestHistory,
    batches: Arc<BatchSink>,

    /// Every row update the router published, in order.
    published: Arc<CapturingRequestRecorder>,
    node: crate::router::peer_service::test_support::Fixture,
    release_refusal: Arc<tokio::sync::Notify>,
    upstream_calls: tokio::sync::Mutex<mpsc::Receiver<tokio::net::TcpStream>>,
    router_listener: tokio::net::TcpListener,
    chat: String,
    fallback: String,
    unserved: String,
    decision: String,
    _site: tempfile::TempDir,
}

impl MeteredRouter {
    async fn start() -> Self {
        let release = Arc::new(tokio::sync::Notify::new());
        Self::start_scripted(Script::RefuseWhenReleased(Arc::clone(&release)), release).await
    }

    /// Starts with the in-process target playing `script` instead of the released refusal.
    async fn start_with(script: Script) -> Self {
        Self::start_scripted(script, Arc::new(tokio::sync::Notify::new())).await
    }

    async fn start_scripted(script: Script, release_refusal: Arc<tokio::sync::Notify>) -> Self {
        use dotcore_domain::deployment::ModelDeploymentId;
        use dotcore_proto::dotcore::inference::v1::{
            CreateRouteRequest, FallbackGroup, FallbackGroupSelection,
        };

        use crate::{
            router::{adapters::peer::PeerInferenceClient, peer_service::test_support::Fixture},
            serving_state::{
                NodeDispatch, NodeServingTarget, NodeTransport, ServingTarget,
                ServingTargetsPublisher, upstream_target_for_test_with_dispatch,
            },
        };

        let site = crate::test_support::canonical_tempdir().expect("site directory");
        let path = site.path().join("site.yaml");
        let mut declaration = crate::test_support::routed_site(&[
            DEPLOYMENT,
            UPSTREAM_DEPLOYMENT,
            "unserved-deployment",
        ]);
        // The in-process deployment serves both request kinds.
        let Some(dotcore_proto::dotcore::model::v1::model_deployment_snapshot::Source::Local(
            local,
        )) = declaration.model_deployments[0]
            .snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.source.as_mut())
        else {
            panic!("local fixture snapshot");
        };
        local.request_kinds = BOTH_KINDS.iter().map(|kind| *kind as i32).collect();
        std::fs::write(
            &path,
            dotcore_proto::yaml::to_string(&declaration).expect("site YAML"),
        )
        .expect("site fixture");
        let site_repository = dotcore_site::repository::SiteRepository::load(
            &path,
            crate::test_support::site_declaration_rules(),
        )
        .expect("site");
        let (publisher, targets) = ServingTargetsPublisher::new();
        let routes = crate::route_manager::RouteManager::new(
            crate::route_manager::RouteDeclarationRepository::new(site_repository),
            crate::route_manager::RouteAvailabilityTargetsSource::new(targets.clone()),
        )
        .expect("route manager");
        let create = |name: &str, groups: &[&str]| {
            routes
                .create(CreateRouteRequest {
                    name: name.to_owned(),
                    enabled: true,
                    fallback_groups: groups
                        .iter()
                        .map(|deployment| FallbackGroup {
                            selection: FallbackGroupSelection::Single as i32,
                            model_deployment_ids: vec![(*deployment).to_owned()],
                        })
                        .collect(),
                    ..Default::default()
                })
                .expect("created route")
                .route
                .expect("route declaration")
                .inference_route_id
        };
        let chat = create("chat", &[UPSTREAM_DEPLOYMENT]);
        let fallback = create("fallback", &[DEPLOYMENT, UPSTREAM_DEPLOYMENT]);
        let unserved = create("unserved", &["unserved-deployment"]);
        let decision = create("decision", &[DEPLOYMENT]);

        let node = Fixture::serving(script);
        let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("upstream listener");
        let upstream_port = upstream_listener
            .local_addr()
            .expect("upstream address")
            .port();
        publisher.publish(vec![
            ServingTarget::Node(NodeServingTarget::new(
                ModelDeploymentId(DEPLOYMENT.to_owned()),
                GENERATION,
                WORKER_NODE_ID.to_owned(),
                dotcore_catalog::CatalogModelId(LOCAL_MODEL.to_owned()),
                None,
                BOTH_KINDS.into(),
                NodeDispatch {
                    transport: NodeTransport::InProcess,
                    manager_session: Fixture::manager_session(),
                    node_incarnation: Fixture::node_incarnation(),
                    binding_token: node.binding_token.clone(),
                },
            )),
            ServingTarget::Upstream(upstream_target_for_test_with_dispatch(
                UPSTREAM_DEPLOYMENT,
                &format!("http://127.0.0.1:{upstream_port}/v1"),
                "private-model",
                "test-secret",
            )),
        ]);
        let (calls, upstream_calls) = mpsc::channel(8);
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = upstream_listener.accept().await.expect("upstream call");
                crate::model::engine::test_support::http::read_request(&mut stream).await;
                if calls.send(stream).await.is_err() {
                    return;
                }
            }
        });

        let clock = FrozenClock::new();
        // The node reports the in-process deployment's first engine start, ready a minute
        // before the clock starts.
        publisher.replace_launches(
            [(
                DEPLOYMENT.to_owned(),
                crate::serving_state::ServedLaunch {
                    lifecycle_generation: GENERATION,
                    engine_start: 1,
                    ready_at: Some(FrozenClock::wall_start() - Duration::from_secs(60)),
                },
            )]
            .into(),
        );
        let batches = Arc::new(BatchSink::default());
        let recorder = Arc::new(CapturingRecorder::default());
        let history = RecentRequestHistory::start(
            RecentRequestHistoryConfig::default(),
            dotcore_domain::timing::Timing::test().metrics,
            dotcore_domain::timing::Timing::test().watch,
            Arc::new(clock.clone()),
        );
        let published = Arc::new(CapturingRequestRecorder::default());
        let activity = ActivityTracker::new(Arc::new(clock.clone()));
        activity.follow_serving_targets(&targets);
        let router = crate::router::InferenceRouter::new(crate::router::RouterDependencies {
            peers: PeerInferenceClient::new(
                dotcore_site::worker_channels::WorkerChannels::trusting_no_worker(
                    dotcore_domain::timing::Timing::test().private,
                ),
                node.admission(),
            ),
            recorder: recorder.clone(),
            requests: Arc::new(TeeRecorder {
                history: history.recorder(),
                captured: Arc::clone(&published),
            }),
            clock: Arc::new(clock.clone()),
            request_records: Some(crate::telemetry::RequestRecords::for_test(
                Arc::clone(&batches) as Arc<dyn crate::telemetry::TelemetrySink>,
                Arc::new(clock.clone()),
            )),
            ..crate::router::RouterDependencies::for_test(targets, routes, activity.clone())
        });
        Self {
            router,
            clock,
            activity,
            recorder,
            history,
            batches,
            published,
            node,
            release_refusal,
            upstream_calls: tokio::sync::Mutex::new(upstream_calls),
            router_listener: tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("router listener"),
            chat,
            fallback,
            unserved,
            decision,
            _site: site,
        }
    }

    /// Sends one chat request for `route` through the router's connection handling.
    async fn send(&self, route: &str, stream: bool) -> RouterClient {
        let body = format!(
            r#"{{"model":"{route}","messages":[{{"role":"user","content":"Hello"}}],"stream":{stream}}}"#
        );
        self.send_to("/v1/chat/completions", &body).await
    }

    /// Serves one raw HTTP `request` over an in-memory duplex stream under `policy`.
    async fn serve_over_duplex(
        &self,
        request: String,
        policy: &'static dyn RequestHeadPolicy,
    ) -> (
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<Result<(), super::ConnectionError>>,
    ) {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let router = self.router.clone();
        let handler = tokio::spawn(async move {
            let (reader, writer) = tokio::io::split(server);
            super::handle_inference_connection(
                reader,
                writer,
                router,
                Duration::from_secs(3600),
                policy,
            )
            .await
        });
        client
            .write_all(request.as_bytes())
            .await
            .expect("duplex request");
        (client, handler)
    }

    /// Sends one request `body` to `path` through the router's connection handling.
    async fn send_to(&self, path: &str, body: &str) -> RouterClient {
        let address = self.router_listener.local_addr().expect("router address");
        let mut client = tokio::net::TcpStream::connect(address)
            .await
            .expect("router client");
        let (server, _) = self
            .router_listener
            .accept()
            .await
            .expect("router connection");
        let router = self.router.clone();
        let handler = tokio::spawn(async move {
            let (reader, writer) = server.into_split();
            super::handle_inference_connection(
                reader,
                writer,
                router,
                Duration::from_secs(3600),
                &AllowTestRequests,
            )
            .await
        });
        client
            .write_all(
                format!(
                    "POST {path} HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .expect("router request");
        RouterClient {
            stream: client,
            received: Vec::new(),
            handler,
        }
    }

    async fn wait_for_local_invocation(&self) {
        tokio::time::timeout(WAIT_DEADLINE, self.node.invoker.invoked.notified())
            .await
            .expect("local inference invocation deadline");
    }

    async fn next_upstream_call(&self) -> UpstreamCall {
        let stream = tokio::time::timeout(WAIT_DEADLINE, self.upstream_calls.lock().await.recv())
            .await
            .expect("upstream call deadline")
            .expect("upstream call");
        UpstreamCall(stream)
    }

    /// Waits for the client's connection handling to end, after which its request is recorded.
    async fn finish(&self, client: RouterClient) {
        drop(client.stream);
        tokio::time::timeout(WAIT_DEADLINE, client.handler)
            .await
            .expect("connection deadline")
            .expect("connection task")
            .expect("connection");
    }

    /// Writes the open request batches and returns every batch written, record identities
    /// cleared.
    async fn request_batches(
        &self,
    ) -> Vec<dotcore_proto::dotcore::telemetry::record::v1::RecordLine> {
        self.router
            .request_records()
            .expect("request records")
            .close()
            .await;
        self.batches
            .0
            .lock()
            .expect("batches")
            .iter()
            .cloned()
            .map(|mut line| {
                line.record_id.clear();
                line
            })
            .collect()
    }

    /// Request records other than in-flight samples, in recording order.
    fn request_records(&self) -> Vec<MetricRecord> {
        self.recorder
            .records()
            .into_iter()
            .filter(|record| is_request_record(record) && record.metric != REQUEST_IN_FLIGHT)
            .collect()
    }

    /// Attempt, token, and usage records, in recording order.
    fn attempt_records(&self) -> Vec<MetricRecord> {
        self.recorder
            .records()
            .into_iter()
            .filter(|record| !is_request_record(record))
            .collect()
    }

    /// Rows the history holds for `scope` now, newest start first.
    async fn rows(&self, scope: RecentRequestScope) -> Vec<RecentRequest> {
        self.history.snapshot(&scope).await.requests
    }

    /// The `chat` route's chat in-flight sample observed `seconds` after the clock started, waiting
    /// for the sampler to take it.
    async fn in_flight_sample(&self, seconds: u64) -> f64 {
        let observed_at = FrozenClock::wall_start() + Duration::from_secs(seconds);
        let labels = LabelSet::new()
            .with("route", self.chat.clone())
            .with("request_kind", "chat");
        let find = |records: &[MetricRecord]| {
            records.iter().find_map(|record| match record.value {
                RecordValue::Gauge(value)
                    if record.metric == REQUEST_IN_FLIGHT
                        && record.labels == labels
                        && record.observed_at == observed_at =>
                {
                    Some(value)
                }
                _ => None,
            })
        };
        self.recorder.wait_for(find).await.unwrap_or_else(|| {
            panic!(
                "no in-flight sample at {seconds}s: {:?}",
                self.recorder.records()
            )
        })
    }

    /// Every chat in-flight sample of the `chat` route.
    fn in_flight_values(&self) -> Vec<f64> {
        let labels = LabelSet::new()
            .with("route", self.chat.clone())
            .with("request_kind", "chat");
        self.recorder
            .records()
            .into_iter()
            .filter_map(|record| match record.value {
                RecordValue::Gauge(value)
                    if record.metric == REQUEST_IN_FLIGHT && record.labels == labels =>
                {
                    Some(value)
                }
                _ => None,
            })
            .collect()
    }
}

const UPSTREAM_DEPLOYMENT: &str = "upstream-deployment";

/// Catalog model of the in-process target's deployment.
const LOCAL_MODEL: &str = "model-a";

/// Request kinds the in-process target's deployment serves.
const BOTH_KINDS: [InferenceRequestKind; 2] =
    [InferenceRequestKind::Chat, InferenceRequestKind::Decision];

/// System One request for the `decision` route, answered by the scripted decision result.
const SYSTEM_ONE_REQUEST: &str = r#"{"model":"decision","state":"Refund please","questions":{"urgent":{"type":"noul","instructions":"Is it urgent?"}}}"#;

/// Bounds every wait on the router, the fake upstream, or the sampler.
const WAIT_DEADLINE: Duration = Duration::from_secs(10);

/// The client end of one routed request.
struct RouterClient {
    stream: tokio::net::TcpStream,
    received: Vec<u8>,
    handler: tokio::task::JoinHandle<Result<(), super::ConnectionError>>,
}

impl RouterClient {
    async fn read_until(&mut self, text: &str) {
        tokio::time::timeout(WAIT_DEADLINE, async {
            while !String::from_utf8_lossy(&self.received).contains(text) {
                let mut buffer = [0; 1024];
                let read = self
                    .stream
                    .read(&mut buffer)
                    .await
                    .expect("router response");
                assert!(read > 0, "response ended before {text:?}");
                self.received.extend_from_slice(&buffer[..read]);
            }
        })
        .await
        .expect("router response deadline");
    }

    async fn read_to_end(&mut self) {
        tokio::time::timeout(WAIT_DEADLINE, self.stream.read_to_end(&mut self.received))
            .await
            .expect("router response deadline")
            .expect("router response");
    }
}

struct AllowTestRequests;

impl RequestHeadPolicy for AllowTestRequests {
    fn header_deadline(&self) -> Duration {
        WAIT_DEADLINE
    }

    fn check(
        &self,
        _head: &OpenAiRequestHead,
        _open_routes: bool,
    ) -> Result<super::policy::RequestAccess, crate::router::openai::OpenAiResponse> {
        Ok(super::policy::RequestAccess::AnyRoute(None))
    }
}
/// A policy that refuses every request with a 403.
struct DenyAll;

impl RequestHeadPolicy for DenyAll {
    fn header_deadline(&self) -> Duration {
        WAIT_DEADLINE
    }

    fn check(
        &self,
        _head: &OpenAiRequestHead,
        _open_routes: bool,
    ) -> Result<super::policy::RequestAccess, crate::router::openai::OpenAiResponse> {
        Err(crate::router::openai::error(
            403,
            "invalid_request_error",
            "Denied by test policy.",
        ))
    }
}

fn public_test_policy(
    open: bool,
    verify: impl Fn(&str) -> Option<super::policy::CredentialEnded> + Send + Sync + 'static,
) -> super::public::PublicInferencePolicy {
    super::public::PublicInferencePolicy::new(open, WAIT_DEADLINE, verify)
}

async fn serve_public_test(
    router: &MeteredRouter,
    policy: super::public::PublicInferencePolicy,
    request: &str,
) -> (
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<Result<(), super::ConnectionError>>,
) {
    let (mut client, server) = tokio::io::duplex(2048);
    let router = router.router.clone();
    let handler = tokio::spawn(async move {
        let (reader, writer) = tokio::io::split(server);
        super::handle_inference_connection(reader, writer, router, Duration::from_secs(60), &policy)
            .await
    });
    client
        .write_all(request.as_bytes())
        .await
        .expect("send request");
    (client, handler)
}

async fn public_test_answer(
    client: &mut tokio::io::DuplexStream,
    handler: tokio::task::JoinHandle<Result<(), super::ConnectionError>>,
) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut received = String::new();
        client
            .read_to_string(&mut received)
            .await
            .expect("HTTP response");
        client.shutdown().await.expect("finish upload");
        handler.await.expect("connection task").expect("served");
        received
    })
    .await
    .expect("request finishes without additional client bytes")
}

async fn assert_public_refusal(
    client: &mut tokio::io::DuplexStream,
    handler: tokio::task::JoinHandle<Result<(), super::ConnectionError>>,
    status: &str,
    kind: &str,
) {
    let received = public_test_answer(client, handler).await;
    let (head, body) = received.split_once("\r\n\r\n").expect("HTTP response");
    assert!(
        head.starts_with(&format!("HTTP/1.1 {status}\r\n")),
        "{received}"
    );
    let body: serde_json::Value = serde_json::from_str(body).expect("OpenAI error JSON");
    assert_eq!(body["error"]["type"], kind);
}

/// A chat request to the `chat` route as raw HTTP.
fn chat_request(stream: bool) -> String {
    let body = format!(
        r#"{{"model":"chat","messages":[{{"role":"user","content":"Hello"}}],"stream":{stream}}}"#
    );
    format!(
        "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// Reads from `client` into `received` until it contains `text`.
async fn read_duplex_until(
    client: &mut tokio::io::DuplexStream,
    received: &mut Vec<u8>,
    text: &str,
) {
    tokio::time::timeout(WAIT_DEADLINE, async {
        while !String::from_utf8_lossy(received).contains(text) {
            let mut buffer = [0; 1024];
            let read = client.read(&mut buffer).await.expect("duplex response");
            assert!(read > 0, "response ended before {text:?}");
            received.extend_from_slice(&buffer[..read]);
        }
    })
    .await
    .expect("duplex response deadline");
}

/// One request the fake upstream received, answered as the test drives it.
struct UpstreamCall(tokio::net::TcpStream);

impl UpstreamCall {
    /// Starts the stream with a chunk that carries no content.
    async fn open_stream(&mut self) {
        let chunk = serde_json::json!({
            "id": "chatcmpl_metered", "object": "chat.completion.chunk", "created": 1,
            "model": "private-model",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": null}],
        });
        self.write(&format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {chunk}\n\n"
        ))
        .await;
    }

    async fn start_stream(&mut self, text: &str) {
        let chunk = serde_json::json!({
            "id": "chatcmpl_metered", "object": "chat.completion.chunk", "created": 1,
            "model": "private-model",
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}],
        });
        self.write(&format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {chunk}\n\n"
        ))
        .await;
    }

    async fn delta(&mut self, text: &str) {
        let chunk = serde_json::json!({
            "id": "chatcmpl_metered", "object": "chat.completion.chunk", "created": 1,
            "model": "private-model",
            "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}],
        });
        self.write(&format!("data: {chunk}\n\n")).await;
    }

    async fn finish_stream(&mut self) {
        self.finish_stream_with_usage(None).await;
    }

    /// Ends the stream, with a terminal usage chunk when `usage` is given.
    async fn finish_stream_with_usage(&mut self, usage: Option<serde_json::Value>) {
        let chunk = serde_json::json!({
            "id": "chatcmpl_metered", "object": "chat.completion.chunk", "created": 1,
            "model": "private-model",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        });
        self.write(&format!("data: {chunk}\n\n")).await;
        if let Some(usage) = usage {
            let chunk = serde_json::json!({
                "id": "chatcmpl_metered", "object": "chat.completion.chunk", "created": 1,
                "model": "private-model", "choices": [], "usage": usage,
            });
            self.write(&format!("data: {chunk}\n\n")).await;
        }
        self.write("data: [DONE]\n\n").await;
        self.0.shutdown().await.expect("upstream close");
    }

    async fn complete(&mut self, usage: Option<serde_json::Value>) {
        let mut body = crate::inference::test_support::completion();
        if let Some(usage) = usage {
            body["usage"] = usage;
        }
        let body = body.to_string();
        self.write(&format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ))
        .await;
    }

    async fn write(&mut self, bytes: &str) {
        self.0
            .write_all(bytes.as_bytes())
            .await
            .expect("upstream response");
    }
}

/// Request recorder handing every update to a history and keeping a copy, so a test sees each
/// update the router published as well as the rows the history keeps.
struct TeeRecorder {
    history: Arc<dyn RecentRequestRecorder>,
    captured: Arc<CapturingRequestRecorder>,
}

impl RecentRequestRecorder for TeeRecorder {
    fn publish(&self, updates: Vec<dotcore_observability::RecentRequestUpdate>) {
        self.captured.publish(updates.clone());
        self.history.publish(updates);
    }
}

/// Clock that stands still until advanced, so measured durations equal the advances exactly.
#[derive(Clone, Debug)]
struct FrozenClock {
    started: tokio::time::Instant,
    offset: Arc<watch::Sender<Duration>>,
}

impl FrozenClock {
    fn new() -> Self {
        Self {
            started: tokio::time::Instant::now(),
            offset: Arc::new(watch::Sender::new(Duration::ZERO)),
        }
    }

    /// Wall time when the clock starts.
    fn wall_start() -> std::time::SystemTime {
        std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    fn advance(&self, by: Duration) {
        self.offset.send_modify(|offset| *offset += by);
    }
}

impl dotcore_domain::clock::Clock for FrozenClock {
    fn now(&self) -> tokio::time::Instant {
        self.started + *self.offset.borrow()
    }

    fn wall_now(&self) -> std::time::SystemTime {
        Self::wall_start() + *self.offset.borrow()
    }

    fn sleep_until(&self, deadline: tokio::time::Instant) -> dotcore_domain::clock::ClockSleep {
        let started = self.started;
        let mut offset = self.offset.subscribe();
        Box::pin(async move {
            while started + *offset.borrow_and_update() < deadline {
                if offset.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        })
    }
}

fn records_of(records: &[MetricRecord], metric: &str) -> Vec<MetricRecord> {
    records
        .iter()
        .filter(|record| record.metric == metric)
        .cloned()
        .collect()
}

fn counter(metric: &str, labels: &[(&str, &str)], seconds: u64, delta: f64) -> MetricRecord {
    MetricRecord::counter(
        metric,
        labels.iter().copied().collect(),
        FrozenClock::wall_start() + Duration::from_secs(seconds),
        delta,
    )
}

fn distribution(metric: &str, labels: &[(&str, &str)], seconds: u64, value: f64) -> MetricRecord {
    MetricRecord::distribution(
        metric,
        labels.iter().copied().collect(),
        FrozenClock::wall_start() + Duration::from_secs(seconds),
        value,
    )
}

/// `labels` with one more label.
fn with<'a>(
    labels: &[(&'static str, &'a str)],
    name: &'static str,
    value: &'a str,
) -> Vec<(&'static str, &'a str)> {
    let mut labels = labels.to_vec();
    labels.push((name, value));
    labels
}

/// Labels of an attempt of `route` on the upstream target, which has no node or model.
fn upstream_attempt(route: &str) -> Vec<(&'static str, &str)> {
    vec![
        ("route", route),
        ("request_kind", "chat"),
        ("deployment", UPSTREAM_DEPLOYMENT),
        ("target_kind", "upstream"),
    ]
}

/// Labels of an attempt of `route` on the in-process target.
fn local_attempt(route: &str) -> Vec<(&'static str, &str)> {
    vec![
        ("route", route),
        ("request_kind", "chat"),
        ("deployment", DEPLOYMENT),
        ("model", LOCAL_MODEL),
        ("node", WORKER_NODE_ID),
        ("target_kind", "local"),
    ]
}

/// Whether `record` measures a whole request rather than one of its attempts.
fn is_request_record(record: &MetricRecord) -> bool {
    record.metric == REQUESTS || record.metric.starts_with("router.request.")
}

/// Sends `body` to the System One route and returns every byte the client received.
async fn client_received(router: &MeteredRouter, body: &str) -> Vec<u8> {
    let mut client = router.send_to("/v1/systemone", body).await;
    client.read_to_end().await;
    let received = std::mem::take(&mut client.received);
    router.finish(client).await;
    received
}

/// A telemetry sink keeping every request batch it is handed.
#[derive(Default)]
struct BatchSink(std::sync::Mutex<Vec<dotcore_proto::dotcore::telemetry::record::v1::RecordLine>>);

impl crate::telemetry::TelemetrySink for BatchSink {
    fn record_line(
        &self,
        line: &dotcore_proto::dotcore::telemetry::record::v1::RecordLine,
        _day: &str,
    ) {
        self.0.lock().expect("batches").push(line.clone());
    }

    fn recorded_launches_and_memory(&self) -> crate::telemetry::ReadBackLines {
        crate::telemetry::ReadBackLines::default()
    }
}
