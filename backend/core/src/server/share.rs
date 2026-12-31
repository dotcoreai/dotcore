//! The share entry point's listener: serves model share requests on the connections a tunnel
//! hands it.
//!
//! It runs apart from the public inference listener, with its own bounded set of connections and
//! deadlines, and serves any byte stream, so the tunnel that accepts connections stays outside it.
//! A connection holds a place before its share check within its site's limit, and each request
//! is judged by the share policy before its body is read.

use std::{future::Future, pin::Pin, sync::Arc};

use dotcore_domain::{real_time, timing::SharingTiming};
use futures_util::{Stream, StreamExt};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};
use tracing::{Instrument, Span, debug, field, info_span, warn};

use super::inference::TIMEOUT_ANSWER_GRACE;
use crate::{
    access::{ShareManager, TunnelPeer},
    router::{
        InferenceRouter,
        http::{ShareConnectionPolicy, SharePolicy, handle_inference_connection},
    },
};

/// The share entry point's listener over the site's router and model shares; clones share one
/// policy, so a share's limits hold across them.
#[derive(Clone)]
pub(crate) struct ShareListener {
    router: InferenceRouter,
    policy: SharePolicy,
    timing: SharingTiming,
}

impl ShareListener {
    /// A listener serving `router`'s routes as `access` allows, within `timing`'s deadlines and
    /// limits.
    pub(crate) fn new(
        router: InferenceRouter,
        access: ShareManager,
        timing: SharingTiming,
    ) -> Self {
        Self {
            router,
            policy: SharePolicy::new(access, timing),
            timing,
        }
    }

    /// Serves each connection `connections` yields, at most the configured number at once, until
    /// it ends or `shutdown` completes; either one ends the connections still open. A connection
    /// over its site's places before the share check is closed at once.
    pub(crate) async fn serve<S, C, F>(&self, connections: C, shutdown: F)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
        C: Stream<Item = ShareConnection<S>> + Send,
        F: Future<Output = ()> + Send,
    {
        let span = info_span!(
            "share_listener",
            operation = "share_listener",
            transport = "openai_http",
            outcome = field::Empty
        );
        let permits = Arc::new(Semaphore::new(self.timing.connections));
        let mut serving = JoinSet::new();
        tokio::pin!(connections);
        tokio::pin!(shutdown);
        // A connection waits for a free place before it is taken, as the public listener's
        // backlog does.
        loop {
            let permit = tokio::select! {
                () = &mut shutdown => break,
                permit = Arc::clone(&permits).acquire_owned() => {
                    permit.expect("listener-owned share connection semaphore remains open")
                }
            };
            let admitted = self
                .next_admitted(&mut connections, &mut shutdown, &mut serving, &span)
                .await;
            let Some((stream, policy)) = admitted else {
                break;
            };
            serving.spawn(
                self.clone()
                    .serve_connection(stream, permit, policy)
                    .instrument(span.clone()),
            );
        }
        serving.abort_all();
        while serving.join_next().await.is_some() {}
        span.record("outcome", "stopped");
        debug!(parent: &span, event_kind = "share_listener_stopped", "share listener stopped");
    }

    /// The next connection with a place before its share check, reaping finished connections
    /// while it waits and closing those over their site's places; none once `connections` ends or
    /// `shutdown` completes.
    async fn next_admitted<S, C, F>(
        &self,
        connections: &mut Pin<&mut C>,
        shutdown: &mut Pin<&mut F>,
        serving: &mut JoinSet<()>,
        span: &Span,
    ) -> Option<(S, ShareConnectionPolicy)>
    where
        C: Stream<Item = ShareConnection<S>>,
        F: Future<Output = ()>,
    {
        loop {
            let connection = tokio::select! {
                // Reap completed tasks before accepting more connections.
                biased;
                () = shutdown.as_mut() => return None,
                Some(result) = serving.join_next(), if !serving.is_empty() => {
                    if let Err(error) = result {
                        warn!(
                            parent: span,
                            error = %error,
                            error_kind = "connection_task",
                            "share connection task failed"
                        );
                    }
                    continue;
                }
                connection = connections.next() => connection?,
            };
            // A refused connection's stream drops here, which closes it.
            if let Some(policy) = span.in_scope(|| self.policy.admit(connection.peer)) {
                return Some((connection.stream, policy));
            }
        }
    }

    /// Serves one request within the connection bound, then closes even if the peer asks to reuse
    /// the connection. The connection and request places stay held through the final flush.
    async fn serve_connection<S>(
        self,
        stream: S,
        _permit: OwnedSemaphorePermit,
        policy: ShareConnectionPolicy,
    ) where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let bound = self
            .timing
            .request_timeout
            .saturating_mul(2)
            .saturating_add(self.timing.header_deadline)
            .saturating_add(TIMEOUT_ANSWER_GRACE);
        let (reader, mut writer) = tokio::io::split(stream);
        let result = real_time::bound(bound, async {
            let result = handle_inference_connection(
                reader,
                &mut writer,
                self.router,
                self.timing.request_timeout,
                &policy,
            )
            .await;
            // A tunnel's stream may buffer, so the answer is flushed before the stream closes.
            let _ = writer.shutdown().await;
            result
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                warn!(error = %error, error_kind = "connection", "share connection failed");
            }
            Err(_) => warn!(error_kind = "timeout", "share connection timed out"),
        }
    }
}

/// One connection to the share entry point and the site that opened it.
pub(crate) struct ShareConnection<S> {
    /// The connecting site, as its tunnel authenticated it.
    pub(crate) peer: TunnelPeer,
    pub(crate) stream: S,
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    use dotcore_domain::{
        clock::VirtualClock,
        deployment::ModelDeploymentId,
        test_support::tracing::{capture_records, capture_records_async},
        timing::{SharingTiming, Timing},
    };
    use dotcore_proto::dotcore::{
        access::v1::CreateModelShareRequest,
        catalog::v1::InferenceRequestKind,
        inference::v1::{
            ChatStreamCompleted, ChatStreamStarted, ChatTextDelta, CreateRouteRequest,
            FallbackGroupSelection, ReplaceRouteRequest, SleepingMemberPolicy,
            chat_stream_event::Event, chat_text_delta,
        },
    };
    use tokio::{
        io::{AsyncRead, AsyncReadExt, AsyncWriteExt, DuplexStream},
        net::TcpStream,
        sync::{mpsc, oneshot, watch},
    };

    use super::{ShareConnection, ShareListener};
    use crate::{
        access::{FixedShareAddress, ShareAddressSource, ShareManager, ShareString, TunnelPeer},
        router::{
            InferenceRouter, RouterDependencies,
            adapters::peer::PeerInferenceClient,
            peer_service::test_support::{DEPLOYMENT, Fixture as Node, GENERATION, Script},
            selection::test_support::{RoutingFixture, group},
        },
        serving_state::{
            NodeDispatch, NodeServingTarget, NodeTransport, node_target_for_test,
            wake::{WakeEnd, WakeInbox, WakeSignals, wake_channel},
        },
        site_sharing::{TailcatClients, TailcatServer, test_relay::LocalRelay},
    };

    #[tokio::test]
    async fn a_shared_chat_is_answered_under_the_shared_name_with_a_declared_length() {
        let sharing = Sharing::start(Script::Complete).await;

        let response = sharing.exchange(sharing.chat("friend-chat", false)).await;

        assert_eq!(response.status, 200, "{response:?}");
        assert_eq!(response.json()["model"], "friend-chat");
        assert!(!response.body.contains("\"chat\""), "{response:?}");
        assert_eq!(sharing.node.invoker.invoked_models(), ["friend-chat"]);
        assert_eq!(sharing.usage_count(), 1);
    }

    #[tokio::test]
    async fn a_streamed_shared_chat_ends_with_its_end_marker_under_the_shared_name() {
        let sharing = Sharing::start(hello_stream()).await;

        let response = sharing.exchange(sharing.chat("friend-chat", true)).await;

        assert_eq!(response.status, 200, "{response:?}");
        assert_eq!(
            response.headers.get("content-type").map(String::as_str),
            Some("text/event-stream")
        );
        assert!(response.body.ends_with("data: [DONE]\n\n"), "{response:?}");
        assert!(
            response.body.contains("\"content\":\"hello\""),
            "{response:?}"
        );
        assert!(
            response.body.contains("\"model\":\"friend-chat\""),
            "{response:?}"
        );
        assert!(
            !response.body.contains("\"model\":\"chat\""),
            "{response:?}"
        );
    }

    #[test]
    fn a_streamed_shared_chat_crosses_a_tailcat_tunnel_over_a_local_relay() {
        let chat = async {
            let sharing = Sharing::start(hello_stream()).await;
            let relay = LocalRelay::start().await;
            let owner = tempfile::tempdir().expect("sharing site trust folder");
            let friend = tempfile::tempdir().expect("receiving site trust folder");
            let timing = Timing::test().sharing;
            let server = TailcatServer::new(
                owner.path().to_owned(),
                relay.relays(),
                timing,
                Arc::new(dotcore_domain::clock::SystemClock),
            );
            let clients = TailcatClients::new(
                friend.path().to_owned(),
                relay.relays(),
                timing,
                Arc::new(dotcore_domain::clock::SystemClock),
            );
            let listener = sharing.listener.clone();
            let (_sharing, active) = watch::channel(true);
            let _task = server.start(active, move |connections, stop| {
                let listener = listener.clone();
                async move { listener.serve(connections, stop).await }
            });
            let address = server.address().await.expect("address");
            let url = clients.wait_connected(&address).await;
            let mut client = TcpStream::connect((
                url.host_str().expect("host"),
                url.port().expect("loopback port"),
            ))
            .await
            .expect("tunnel loopback port");
            client
                .write_all(sharing.chat("friend-chat", true).as_bytes())
                .await
                .expect("request written");
            let response = Sharing::read_response(client).await;

            assert_eq!(response.status, 200, "{response:?}");
            assert!(response.body.ends_with("data: [DONE]\n\n"), "{response:?}");
            assert!(
                response.body.contains("\"content\":\"hello\""),
                "{response:?}"
            );
            assert_eq!(sharing.usage_count(), 1);
            (address, sharing.token)
        };

        // Relay tasks can close child spans during shutdown. Keep their subscriber current.
        let ((address, token), _, logs) = capture_records(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("relay runtime")
                .block_on(chat)
        });
        assert!(logs.contains("tailcat server started"), "{logs}");
        assert!(logs.contains("tunnel to a sharing site opened"), "{logs}");
        assert!(!logs.contains(address.expose()));
        assert!(!logs.contains(&token));
    }

    #[tokio::test]
    async fn requests_without_a_valid_token_or_version_are_refused_before_their_body() {
        let sharing = Sharing::start(Script::Complete).await;
        let token = sharing.token.clone();
        let tampered = format!("{}x", &token[..token.len() - 1]);
        // Declared bodies never arrive: a listener that read one first would wait for it.
        let unsent_body = |headers: &str| {
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\n{headers}Content-Length: 1000000\r\n\r\n"
            )
        };
        let version = "dotcore-share-version: 1\r\n";
        let cases = [
            (unsent_body(version), 401, "invalid_share_token"),
            (
                unsent_body(&format!("{version}Authorization: Bearer {tampered}\r\n")),
                401,
                "invalid_share_token",
            ),
            (
                unsent_body(&format!("{version}Authorization: Basic {token}\r\n")),
                401,
                "invalid_share_token",
            ),
            (
                unsent_body(&format!("Authorization: Bearer {token}\r\n")),
                400,
                "update Dotcore to use this share",
            ),
            (
                unsent_body(&format!(
                    "dotcore-share-version: 0\r\nAuthorization: Bearer {token}\r\n"
                )),
                400,
                "update Dotcore to use this share",
            ),
            (
                unsent_body(&format!(
                    "dotcore-share-version: 2\r\nAuthorization: Bearer {token}\r\n"
                )),
                400,
                "ask its owner to update Dotcore",
            ),
            (
                "POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 64000000\r\n\r\n".to_owned(),
                413,
                "exceeds the 32 MiB limit",
            ),
        ];

        let (responses, _, logs) = capture_records_async(|| async {
            let mut responses = Vec::new();
            for (request, _, _) in &cases {
                responses.push(sharing.exchange(request.clone()).await);
            }
            sharing.access.revoke("share-1").expect("revoked");
            responses.push(sharing.exchange(sharing.chat("friend-chat", false)).await);
            responses.push(sharing.exchange(sharing.models()).await);
            responses
        })
        .await;

        let expected = cases
            .iter()
            .map(|(_, status, text)| (*status, *text))
            .chain([(401, "invalid_share_token"), (401, "invalid_share_token")]);
        for (response, (status, text)) in responses.iter().zip(expected) {
            assert_eq!(response.status, status, "{response:?}");
            assert!(response.body.contains(text), "{response:?}");
        }
        assert!(sharing.node.invoker.invoked_models().is_empty());
        let secret = token.split_once('.').expect("token").1;
        assert!(!logs.contains(secret), "the token never reaches the logs");
    }

    #[tokio::test]
    async fn only_a_listing_that_names_the_add_marks_an_active_share_as_added() {
        let sharing = Sharing::start(Script::Complete).await;
        let token = sharing.token.clone();
        let revoked_token = sharing.share_again("friend-chat-two").await;
        sharing.access.revoke("share-2").expect("revoked");
        let marked = |token: &str, method: &str, path: &str| {
            let body = if method == "POST" {
                chat_body("friend-chat")
            } else {
                String::new()
            };
            format!(
                "{method} {path} HTTP/1.1\r\ndotcore-share-version: 1\r\ndotcore-share-intent: add\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        let accepted = |model_share_id: &str| {
            sharing
                .access
                .list()
                .expect("shares")
                .into_iter()
                .filter_map(|view| view.share)
                .find(|share| share.model_share_id == model_share_id)
                .expect("share")
                .accepted_at
        };
        let wrong_token = format!("{}.wrong", token.split_once('.').expect("token").0);

        // Listings and chat without the marker, and marked ones the share refuses, mark nothing.
        let unmarked = sharing.exchange(sharing.models()).await;
        let chat = sharing.exchange(sharing.chat("friend-chat", false)).await;
        let bad_key = sharing
            .exchange(marked(&wrong_token, "GET", "/v1/models"))
            .await;
        let revoked = sharing
            .exchange(marked(&revoked_token, "GET", "/v1/models"))
            .await;
        let marked_chat = sharing
            .exchange(marked(&token, "POST", "/v1/chat/completions"))
            .await;
        assert_eq!(
            [&unmarked, &chat, &bad_key, &revoked, &marked_chat].map(|response| response.status),
            [200, 200, 401, 401, 200]
        );
        assert_eq!(
            (accepted("share-1"), accepted("share-2")),
            (None, None),
            "only an add listing through an active share marks it"
        );

        let listed = sharing.exchange(marked(&token, "GET", "/v1/models")).await;
        assert_eq!(listed.status, 200, "{listed:?}");
        let marked_at = accepted("share-1");
        assert!(marked_at.is_some());
        sharing.exchange(marked(&token, "GET", "/v1/models")).await;
        assert_eq!(accepted("share-1"), marked_at, "the first mark stays");
    }

    #[tokio::test]
    async fn a_share_reaches_only_its_own_model_and_endpoints() {
        let sharing = Sharing::start(Script::Complete).await;
        let requests = [
            sharing.chat("other", false),
            sharing.chat("chat", false),
            sharing.request(
                "POST",
                "/v1/responses",
                r#"{"model":"friend-chat","input":"Hi"}"#,
            ),
            sharing.request("POST", "/v1/systemone", "{}"),
            sharing.request("POST", "/v1/embeddings", "{}"),
            sharing.request("GET", "/v1/chat/completions", ""),
            sharing.request("POST", "/v1/models", ""),
            sharing.request("POST", "/dotcore.site.v1.SiteService/GetSite", ""),
            sharing.request("GET", "/", ""),
        ];

        let mut answers = Vec::new();
        for request in requests {
            let response = sharing.exchange(request).await;
            answers.push((response.status, response.body));
        }

        let not_found = (
            404,
            r#"{"error":{"code":null,"message":"The requested model or endpoint does not exist.","param":null,"type":"invalid_request_error"}}"#
                .to_owned(),
        );
        assert_eq!(answers, vec![not_found; 9]);
        assert!(sharing.node.invoker.invoked_models().is_empty());
        assert_eq!(sharing.usage_count(), 0);
    }

    #[tokio::test]
    async fn an_engine_client_error_reaches_the_friend_and_a_server_error_is_replaced() {
        let message = |response: &Response| response.json()["error"]["message"].clone();
        let refused = |status, text| async move {
            let sharing = Sharing::start(Script::EngineRefusal(status, text)).await;
            sharing.exchange(sharing.chat("friend-chat", false)).await
        };

        let client = refused(400, "Context of 9000 tokens exceeds the 8192 limit.").await;
        let server = refused(500, "CUDA failed at /srv/engines/llama/ggml-cuda.cu:1234").await;

        assert_eq!(
            (client.status, message(&client)),
            (
                400,
                serde_json::json!("Context of 9000 tokens exceeds the 8192 limit.")
            )
        );
        assert_eq!(
            (server.status, message(&server)),
            (
                502,
                serde_json::json!("The inference engine rejected the request.")
            )
        );
        assert!(!server.body.contains("/srv/engines"), "{server:?}");
        assert!(!server.headers.contains_key("x-engine-host"), "{server:?}");
    }

    #[tokio::test]
    async fn slow_request_headers_are_cut_at_the_header_deadline() {
        let sharing = Sharing::start(Script::Complete).await;

        let response = sharing
            .exchange("POST /v1/chat/completions HTTP/1.1\r\n".to_owned())
            .await;

        assert_eq!(response.status, 504, "{response:?}");
        assert!(response.body.contains("request_timeout"), "{response:?}");
    }

    #[tokio::test]
    async fn a_full_chat_limit_answers_429_while_the_listing_still_succeeds() {
        let sharing = Sharing::start(Script::AwaitCancellation).await;
        let limit = Timing::test().sharing.chat_requests_per_share;
        let mut held = Vec::new();
        for _ in 0..limit {
            held.push(sharing.send(sharing.chat("friend-chat", false)).await);
        }
        sharing.wait_for_invocations(limit).await;

        let refused = sharing.exchange(sharing.chat("friend-chat", false)).await;
        let listing = sharing.exchange(sharing.models()).await;
        drop(held);

        assert_eq!(refused.status, 429, "{refused:?}");
        assert_eq!(
            refused.headers.get("retry-after").map(String::as_str),
            Some("1")
        );
        assert_eq!(listing.status, 200, "{listing:?}");
        assert_eq!(listing.json()["data"][0]["dotcore"]["state"], "ready");
        assert_eq!(sharing.node.invoker.invoked_models().len(), limit);
    }

    #[tokio::test]
    async fn shared_chat_across_distinct_shares_leaves_connections_for_discovery() {
        let timing = SharingTiming {
            header_deadline: WAIT_DEADLINE * 2,
            connections: 4,
            chat_requests_total: 2,
            chat_requests_per_share: 1,
            listings_per_share: 1,
            connections_per_peer: 1,
            unknown_peer_connections: 1,
            ..Timing::test().sharing
        };
        let sharing = Sharing::start_within(Script::AwaitCancellation, timing).await;
        let mut friends = vec![(FRIEND, "friend-chat".to_owned(), sharing.token.clone())];
        for index in 2..=4 {
            let name = format!("friend-chat-{index}");
            let token = sharing.share_again(&name).await;
            friends.push((TunnelPeer([index; 32]), name, token));
        }
        let chat = |index: usize| {
            let (peer, name, token) = &friends[index];
            (
                *peer,
                request_with(token, "POST", "/v1/chat/completions", &chat_body(name)),
            )
        };
        let listing = |index: usize| {
            let (peer, _, token) = &friends[index];
            (*peer, request_with(token, "GET", "/v1/models", ""))
        };
        for index in 0..friends.len() {
            let (peer, request) = listing(index);
            assert_eq!(sharing.exchange_from(peer, request).await.status, 200);
        }

        let (peer, request) = chat(0);
        let mut first = sharing.send_from(peer, request).await;
        let (peer, request) = chat(1);
        let second = sharing.send_from(peer, request).await;
        sharing.wait_for_invocations(2).await;
        let (peer, request) = chat(2);
        let excess = sharing.send_from(peer, request).await;
        let (peer, request) = chat(3);
        let another_excess = sharing.send_from(peer, request).await;

        let (peer, request) = listing(2);
        let listed = sharing
            .exchange_from(
                peer,
                request.replace("\r\n\r\n", "\r\nConnection: keep-alive\r\n\r\n"),
            )
            .await;
        assert_eq!(listed.status, 200, "{listed:?}");
        assert_eq!(listed.json()["data"][0]["id"], friends[2].1);
        assert_eq!(listed.headers["connection"], "close");
        for client in [excess, another_excess] {
            let refused = Sharing::read_response(client).await;
            assert_eq!(refused.status, 429, "{refused:?}");
            assert_eq!(refused.json()["error"]["code"], "share_busy");
            assert_eq!(refused.headers["retry-after"], "1");
        }
        assert_eq!(sharing.node.invoker.invoked_models().len(), 2);

        // An idle unknown peer can hold its pool without blocking a remembered friend.
        let idle = sharing
            .send_from(TunnelPeer([5; 32]), unfinished(sharing.models()))
            .await;
        let another_unknown = sharing
            .send_from(TunnelPeer([6; 32]), sharing.models())
            .await;
        assert!(read_closed(another_unknown).await.is_empty());
        let (peer, request) = listing(2);
        assert_eq!(sharing.exchange_from(peer, request).await.status, 200);
        drop(idle);

        // Revoking refuses new requests but leaves already admitted chat to finish normally.
        sharing.access.revoke("share-1").expect("revoked");
        let (peer, request) = listing(0);
        let revoked = sharing.exchange_from(peer, request).await;
        assert_eq!(revoked.status, 401, "{revoked:?}");
        assert!(!sharing.access.knows(friends[0].0));
        assert_eq!(sharing.node.invoker.invoked_models().len(), 2);

        // A disconnected client returns an aggregate place for a different share.
        first.shutdown().await.expect("client disconnects");
        let cancelled = Sharing::read_response(first).await;
        assert_eq!(cancelled.status, 499, "{cancelled:?}");
        let (peer, request) = chat(2);
        let replacement = sharing.send_from(peer, request).await;
        sharing.wait_for_invocations(3).await;
        assert_eq!(sharing.node.invoker.invoked_models()[2], friends[2].1);
        drop((second, replacement));
    }

    #[tokio::test(start_paused = true)]
    async fn an_expired_chat_returns_both_its_share_and_site_slots() {
        let timing = SharingTiming {
            request_timeout: Duration::from_secs(2),
            connections: 3,
            chat_requests_total: 1,
            chat_requests_per_share: 1,
            listings_per_share: 1,
            connections_per_peer: 1,
            unknown_peer_connections: 1,
            ..Timing::test().sharing
        };
        let sharing = Sharing::start_within(Script::AwaitCancellation, timing).await;
        let first = sharing.send(sharing.chat("friend-chat", false)).await;
        sharing.wait_for_invocations(1).await;
        let busy = sharing.exchange(sharing.chat("friend-chat", false)).await;
        assert_eq!(busy.status, 429, "{busy:?}");

        let expired = Sharing::read_response(first).await;
        assert_eq!(expired.status, 504, "{expired:?}");
        assert_eq!(expired.json()["error"]["type"], "request_timeout");

        let replacement = sharing.send(sharing.chat("friend-chat", false)).await;
        sharing.wait_for_invocations(2).await;
        assert_eq!(
            sharing.node.invoker.invoked_models(),
            ["friend-chat", "friend-chat"]
        );
        drop(replacement);
    }

    #[tokio::test(start_paused = true)]
    async fn an_evicted_peer_uses_the_unknown_pool_until_its_token_is_checked_again() {
        let timing = SharingTiming {
            remembered_peers_per_share: 1,
            unknown_peer_connections: 1,
            ..Timing::test().sharing
        };
        let sharing = Sharing::start_within(Script::Complete, timing).await;
        let other = TunnelPeer([2; 32]);
        assert_eq!(sharing.exchange(sharing.models()).await.status, 200);
        assert_eq!(
            sharing.exchange_from(other, sharing.models()).await.status,
            200
        );
        assert!(!sharing.access.knows(FRIEND));

        let unknown = TunnelPeer([3; 32]);
        let idle = sharing
            .send_from(unknown, unfinished(sharing.models()))
            .await;
        let refused = read_closed(sharing.send(sharing.models()).await).await;
        assert!(refused.is_empty());
        assert_eq!(
            sharing.exchange_from(other, sharing.models()).await.status,
            200
        );

        let expired = Sharing::read_response(idle).await;
        assert_eq!(expired.status, 504, "{expired:?}");
        assert_eq!(
            sharing
                .exchange(request_with("share-1.invalid", "GET", "/v1/models", ""))
                .await
                .status,
            401,
        );
        assert!(!sharing.access.knows(FRIEND));
        assert_eq!(sharing.exchange(sharing.models()).await.status, 200);
        assert!(sharing.access.knows(FRIEND));
        assert!(!sharing.access.knows(other));
    }

    #[tokio::test]
    async fn a_known_site_holds_at_most_its_connections_while_another_is_still_served() {
        // Connections that never finish their headers hold their places for the whole test.
        let timing = SharingTiming {
            header_deadline: WAIT_DEADLINE * 2,
            ..Timing::test().sharing
        };
        let sharing = Sharing::start_within(Script::Complete, timing).await;
        let other = TunnelPeer([2; 32]);
        for peer in [FRIEND, other] {
            let known = sharing.exchange_from(peer, sharing.models()).await;
            assert_eq!(known.status, 200, "{known:?}");
        }
        let mut held = Vec::new();
        for _ in 0..timing.connections_per_peer {
            held.push(sharing.send(unfinished(sharing.models())).await);
        }

        let refused = read_closed(sharing.send(sharing.models()).await).await;
        let served = sharing.exchange_from(other, sharing.models()).await;
        drop(held);

        assert_eq!(refused, Vec::<u8>::new());
        assert_eq!(served.status, 200, "{served:?}");
        assert_eq!(served.json()["data"][0]["id"], "friend-chat");
    }

    #[tokio::test]
    async fn a_flood_of_unknown_keys_never_takes_a_known_sites_places() {
        let timing = SharingTiming {
            header_deadline: WAIT_DEADLINE * 2,
            ..Timing::test().sharing
        };
        let sharing = Sharing::start_within(Script::Complete, timing).await;
        let known = sharing.exchange(sharing.models()).await;
        let unknown = |index: u8| TunnelPeer([index + 10; 32]);
        let pool = u8::try_from(timing.unknown_peer_connections).expect("small pool");
        let mut held = Vec::new();
        for index in 0..pool {
            held.push(
                sharing
                    .send_from(unknown(index), unfinished(sharing.models()))
                    .await,
            );
        }

        // As many unknown keys as the listener has places in all.
        let flood = u8::try_from(timing.connections).expect("few places");
        let mut refused = Vec::new();
        for index in pool..flood {
            let client = sharing
                .send_from(unknown(index), unfinished(sharing.models()))
                .await;
            refused.push(read_closed(client).await);
        }
        let served = sharing.exchange(sharing.models()).await;
        let chat = sharing.exchange(sharing.chat("friend-chat", false)).await;
        drop(held);

        assert_eq!(known.status, 200, "{known:?}");
        assert_eq!(refused, vec![Vec::<u8>::new(); usize::from(flood - pool)]);
        assert_eq!(served.status, 200, "{served:?}");
        assert_eq!(chat.status, 200, "{chat:?}");
    }

    #[tokio::test]
    async fn two_shares_to_one_site_each_keep_their_chat_and_listing_slots() {
        let sharing = Sharing::start(Script::AwaitCancellation).await;
        let second = sharing.share_again("friend-chat-two").await;
        let limit = Timing::test().sharing.chat_requests_per_share;
        // The site's first check makes it known, so its chats don't wait in the unknown pool.
        let known = sharing.exchange(sharing.models()).await;
        let mut held = Vec::new();
        for (token, name) in [
            (&sharing.token, "friend-chat"),
            (&second, "friend-chat-two"),
        ] {
            for _ in 0..limit {
                let chat = request_with(token, "POST", "/v1/chat/completions", &chat_body(name));
                held.push(sharing.send(chat).await);
            }
        }
        sharing.wait_for_invocations(limit * 2).await;

        let listings = [
            sharing.exchange(sharing.models()).await,
            sharing
                .exchange(request_with(&second, "GET", "/v1/models", ""))
                .await,
        ];
        let refused = sharing
            .exchange(request_with(
                &second,
                "POST",
                "/v1/chat/completions",
                &chat_body("friend-chat-two"),
            ))
            .await;
        drop(held);

        let listed = listings
            .iter()
            .map(|listing| (listing.status, listing.json()["data"][0]["id"].clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                (200, serde_json::json!("friend-chat")),
                (200, serde_json::json!("friend-chat-two"))
            ]
        );
        assert_eq!(known.status, 200, "{known:?}");
        assert_eq!(refused.status, 429, "{refused:?}");
        assert_eq!(sharing.node.invoker.invoked_models().len(), limit * 2);
    }

    #[tokio::test]
    async fn an_owner_rename_keeps_the_share_working() {
        let sharing = Sharing::start(Script::Complete).await;
        sharing.rename_shared_route("renamed-chat");

        let response = sharing.exchange(sharing.chat("friend-chat", false)).await;
        let listing = sharing.exchange(sharing.models()).await;

        assert_eq!(response.status, 200, "{response:?}");
        assert_eq!(response.json()["model"], "friend-chat");
        assert_eq!(listing.json()["data"][0]["id"], "friend-chat");
        for body in [&response.body, &listing.body] {
            assert!(!body.contains("renamed-chat"), "{body}");
        }
    }

    #[tokio::test]
    async fn a_held_request_stays_on_its_shared_route_through_a_rename_and_a_reused_name() {
        let mut sharing = Sharing::sleeping(Script::Complete).await;
        let held = sharing.send(sharing.chat("friend-chat", false)).await;
        let candidates = sharing.next_held_wake().await;

        // The owner renames the shared route and gives its old name to a ready route.
        sharing.rename_shared_route("renamed-chat");
        sharing
            .routing
            .routes
            .create(CreateRouteRequest {
                name: "chat".to_owned(),
                enabled: true,
                fallback_groups: vec![group(FallbackGroupSelection::Single, &["deployment-b"])],
                sleeping_member_policy: SleepingMemberPolicy::Unspecified as i32,
                ..Default::default()
            })
            .expect("route reusing the old name");
        sharing.publish_ready();
        let response = Sharing::read_response(held).await;

        assert_eq!(candidates, [ModelDeploymentId(DEPLOYMENT.to_owned())]);
        assert_eq!(response.status, 200, "{response:?}");
        assert_eq!(response.json()["model"], "friend-chat");
        assert_eq!(sharing.node.invoker.invoked_models(), ["friend-chat"]);
    }

    #[tokio::test]
    async fn the_listing_shows_the_shared_route_in_each_state() {
        let mut sharing = Sharing::sleeping(Script::AwaitCancellation).await;
        let listed = |response: Response| {
            assert_eq!(response.status, 200, "{response:?}");
            assert!(!response.body.contains(DEPLOYMENT), "{response:?}");
            assert!(!response.body.contains("\"chat\""), "{response:?}");
            let data = response.json()["data"].clone();
            assert_eq!(data.as_array().map(Vec::len), Some(1), "{data}");
            assert_eq!(data[0]["id"], "friend-chat");
            (
                data[0]["dotcore"]["state"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                data[0]["dotcore"]["image_input"].clone(),
                data[0]["context_length"].clone(),
            )
        };

        let sleeping = listed(sharing.exchange(sharing.models()).await);
        let held = sharing.send(sharing.chat("friend-chat", false)).await;
        sharing.next_held_wake().await;
        let starting = listed(sharing.exchange(sharing.models()).await);
        sharing.publish_ready();
        let ready = listed(sharing.exchange(sharing.models()).await);
        drop(held);
        sharing.routing.publisher.replace_node_targets(Vec::new());
        sharing.signals.publish_wakeable_for_test(&[]);
        sharing.inbox.end_wake_for_test(
            &ModelDeploymentId(DEPLOYMENT.to_owned()),
            WakeEnd::Withdrawn,
        );
        let unavailable = listed(sharing.exchange(sharing.models()).await);

        let listing = |state: &str| {
            (
                state.to_owned(),
                serde_json::json!(false),
                serde_json::json!(32768),
            )
        };
        assert_eq!(
            [sleeping, starting, ready, unavailable],
            ["sleeping", "starting", "ready", "unavailable"].map(listing)
        );
    }

    /// A share of the `chat` route, whose member is the in-process node's deployment, as
    /// `friend-chat`; the `other` route's member is another node's. The share listener serves
    /// the connections the test hands it.
    struct Sharing {
        routing: RoutingFixture,
        node: Node,
        signals: WakeSignals,
        inbox: WakeInbox,
        access: ShareManager,
        token: String,
        listener: ShareListener,
        connections: mpsc::Sender<ShareConnection<DuplexStream>>,
        _stop: oneshot::Sender<()>,
    }

    impl Sharing {
        /// The share with both routes' members ready.
        async fn start(script: Script) -> Self {
            let sharing = Self::sleeping(script).await;
            sharing.publish_ready();
            sharing
        }

        /// The share with no member ready and the shared route's member waking on request.
        async fn sleeping(script: Script) -> Self {
            Self::sleeping_within(script, Timing::test().sharing).await
        }

        /// The share with both routes' members ready, served within `timing`.
        async fn start_within(script: Script, timing: SharingTiming) -> Self {
            let sharing = Self::sleeping_within(script, timing).await;
            sharing.publish_ready();
            sharing
        }

        async fn sleeping_within(script: Script, timing: SharingTiming) -> Self {
            let site = crate::test_support::routed_site(&[DEPLOYMENT, "deployment-b"]);
            let single = |member: &str| vec![group(FallbackGroupSelection::Single, &[member])];
            let routing = RoutingFixture::over(
                &site,
                [
                    ("chat", single(DEPLOYMENT)),
                    ("other", single("deployment-b")),
                ]
                .map(|(name, groups)| (name, groups, SleepingMemberPolicy::Unspecified)),
            );
            let node = Node::serving(script);
            let clock = Arc::new(VirtualClock::starting_at(std::time::UNIX_EPOCH));
            let (signals, inbox) = wake_channel(clock.clone(), Timing::test().scheduling);
            signals.publish_wakeable_for_test(&[DEPLOYMENT]);
            let router = InferenceRouter::new(RouterDependencies {
                peers: PeerInferenceClient::new(
                    dotcore_site::worker_channels::WorkerChannels::trusting_no_worker(
                        Timing::test().private,
                    ),
                    node.admission(),
                ),
                wakes: signals.clone(),
                ..routing.dependencies.clone()
            });
            let access = ShareManager::new(
                routing.site.clone(),
                Arc::new(FixedShareAddress("tailcat-address-fixture")),
                clock,
                timing,
            )
            .expect("access manager");
            let (_, share_string) = access
                .create(CreateModelShareRequest {
                    inference_route_id: route_id(&routing, "chat"),
                    shared_name: "friend-chat".to_owned(),
                    shared_with: "A friend".to_owned(),
                })
                .await
                .expect("created share");
            let token = ShareString::parse(&share_string)
                .expect("share string")
                .token
                .expose()
                .to_owned();

            let listener = ShareListener::new(router, access.clone(), timing);
            let (connections, accepted) = mpsc::channel(timing.connections);
            let (stop, stopped) = oneshot::channel::<()>();
            let serving = listener.clone();
            tokio::spawn(async move {
                serving
                    .serve(
                        tokio_stream::wrappers::ReceiverStream::new(accepted),
                        async {
                            let _ = stopped.await;
                        },
                    )
                    .await;
            });
            Self {
                routing,
                node,
                signals,
                inbox,
                access,
                token,
                listener,
                connections,
                _stop: stop,
            }
        }

        /// Publishes both routes' members as ready: the shared one on the in-process node.
        fn publish_ready(&self) {
            self.routing.publisher.replace_node_targets(vec![
                NodeServingTarget::new(
                    ModelDeploymentId(DEPLOYMENT.to_owned()),
                    GENERATION,
                    "worker-one".to_owned(),
                    dotcore_catalog::CatalogModelId("model-a".to_owned()),
                    None,
                    [InferenceRequestKind::Chat].into(),
                    NodeDispatch {
                        transport: NodeTransport::InProcess,
                        manager_session: Node::manager_session(),
                        node_incarnation: Node::node_incarnation(),
                        binding_token: self.node.binding_token.clone(),
                    },
                ),
                node_target_for_test("deployment-b", &"b".repeat(64)),
            ]);
        }

        /// Renames the shared route to `name`.
        fn rename_shared_route(&self, name: &str) {
            let route = self
                .routing
                .routes
                .get(&route_id(&self.routing, "chat"))
                .and_then(|view| view.route)
                .expect("shared route");
            self.routing
                .routes
                .replace(ReplaceRouteRequest {
                    inference_route_id: route.inference_route_id,
                    expected_generation: route.generation,
                    name: name.to_owned(),
                    enabled: route.enabled,
                    fallback_groups: route.fallback_groups,
                    sleeping_member_policy: route.sleeping_member_policy,
                    ..Default::default()
                })
                .expect("renamed route");
        }

        /// The request count the owner sees for the share.
        fn usage_count(&self) -> u64 {
            self.access.list().expect("shares")[0]
                .usage
                .as_ref()
                .map_or(0, |usage| usage.request_count)
        }

        /// Creates another share of the `chat` route to the same site, as `shared_name`, and
        /// returns its token.
        async fn share_again(&self, shared_name: &str) -> String {
            let (_, share_string) = self
                .access
                .create(CreateModelShareRequest {
                    inference_route_id: route_id(&self.routing, "chat"),
                    shared_name: shared_name.to_owned(),
                    shared_with: "A friend".to_owned(),
                })
                .await
                .expect("created share");
            ShareString::parse(&share_string)
                .expect("share string")
                .token
                .expose()
                .to_owned()
        }

        /// A chat request for `model` through the share.
        fn chat(&self, model: &str, stream: bool) -> String {
            self.request(
                "POST",
                "/v1/chat/completions",
                &format!(
                    r#"{{"model":"{model}","messages":[{{"role":"user","content":"Hello"}}],"stream":{stream}}}"#
                ),
            )
        }

        /// The receiving site's model listing through the share.
        fn models(&self) -> String {
            self.request("GET", "/v1/models", "")
        }

        /// A request with the share's version and token.
        fn request(&self, method: &str, path: &str, body: &str) -> String {
            request_with(&self.token, method, path, body)
        }

        /// Hands the listener a connection carrying `request`, written before it is accepted.
        async fn send(&self, request: String) -> DuplexStream {
            self.send_from(FRIEND, request).await
        }

        /// Hands the listener a connection from `peer` carrying `request`.
        async fn send_from(&self, peer: TunnelPeer, request: String) -> DuplexStream {
            let (mut client, server) = tokio::io::duplex(64 * 1024);
            client
                .write_all(request.as_bytes())
                .await
                .expect("request written");
            self.connections
                .send(ShareConnection {
                    peer,
                    stream: server,
                })
                .await
                .expect("listener serving");
            client
        }

        async fn exchange(&self, request: String) -> Response {
            self.exchange_from(FRIEND, request).await
        }

        async fn exchange_from(&self, peer: TunnelPeer, request: String) -> Response {
            Self::read_response(self.send_from(peer, request).await).await
        }

        /// Reads the whole answer on `client`; a non-streamed one declares its length.
        async fn read_response(mut client: impl AsyncRead + Unpin) -> Response {
            let mut received = Vec::new();
            tokio::time::timeout(WAIT_DEADLINE, client.read_to_end(&mut received))
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "response deadline after {} bytes (stream end marker: {})",
                        received.len(),
                        received.ends_with(b"data: [DONE]\n\n")
                    )
                })
                .expect("response bytes");
            let received = String::from_utf8(received).expect("UTF-8 response");
            let (head, body) = received.split_once("\r\n\r\n").expect("response head");
            let mut lines = head.split("\r\n");
            let status = lines
                .next()
                .and_then(|line| line.split(' ').nth(1))
                .and_then(|status| status.parse().ok())
                .expect("status line");
            let headers = lines
                .filter_map(|line| line.split_once(": "))
                .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
                .collect::<BTreeMap<_, _>>();
            if headers.get("content-type").map(String::as_str) != Some("text/event-stream") {
                assert_eq!(
                    headers.get("content-length"),
                    Some(&body.len().to_string()),
                    "{received}"
                );
            }
            Response {
                status,
                headers,
                body: body.to_owned(),
            }
        }

        /// Waits until the node received `count` requests.
        async fn wait_for_invocations(&self, count: usize) {
            tokio::time::timeout(WAIT_DEADLINE, async {
                while self.node.invoker.invoked_models().len() < count {
                    self.node.invoker.invoked.notified().await;
                }
            })
            .await
            .expect("requests reach the node");
        }

        /// Wakes the member a held request waits for, as the scheduler would, and returns the
        /// request's wake candidates.
        async fn next_held_wake(&mut self) -> Vec<ModelDeploymentId> {
            tokio::time::timeout(WAIT_DEADLINE, async {
                loop {
                    if let Some(candidates) = self.inbox.wake_next_held_for_test() {
                        return candidates;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("a held request signals a wake")
        }
    }

    /// One answer the listener wrote.
    #[derive(Debug)]
    struct Response {
        status: u16,
        headers: BTreeMap<String, String>,
        body: String,
    }

    impl Response {
        fn json(&self) -> serde_json::Value {
            serde_json::from_str(&self.body).expect("JSON answer")
        }
    }

    /// `request` without the blank line that ends its headers, so it holds its place until the
    /// header deadline.
    fn unfinished(request: String) -> String {
        request.replace("\r\n\r\n", "\r\n")
    }

    /// Reads `client` until the listener closes it, within the wait deadline.
    async fn read_closed(mut client: DuplexStream) -> Vec<u8> {
        let mut received = Vec::new();
        tokio::time::timeout(WAIT_DEADLINE, client.read_to_end(&mut received))
            .await
            .expect("closed at once")
            .expect("closed connection");
        received
    }

    /// A request with the share entry point's version and `token`.
    fn request_with(token: &str, method: &str, path: &str, body: &str) -> String {
        format!(
            "{method} {path} HTTP/1.1\r\ndotcore-share-version: 1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// A chat request body for `model`.
    fn chat_body(model: &str) -> String {
        format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"Hello"}}]}}"#)
    }

    /// A chat answered with one streamed `hello`.
    fn hello_stream() -> Script {
        Script::Stream(vec![
            Event::Started(ChatStreamStarted {
                completion_id: "completion-a".to_owned(),
                model_id: "chat".to_owned(),
                created_at_unix_seconds: 7,
            }),
            Event::TextDelta(ChatTextDelta {
                choice_index: 0,
                role: None,
                content: Some(chat_text_delta::Content::TextContent("hello".to_owned())),
            }),
            Event::Completed(ChatStreamCompleted {}),
        ])
    }

    /// Bounds each wait on the listener; generous for a loaded host.
    const WAIT_DEADLINE: Duration = Duration::from_secs(10);

    /// The receiving site most tests connect from.
    const FRIEND: TunnelPeer = TunnelPeer([1; 32]);

    fn route_id(routing: &RoutingFixture, name: &str) -> String {
        routing
            .routes
            .snapshot()
            .routes()
            .iter()
            .find(|route| route.name == name)
            .expect("route")
            .inference_route_id
            .clone()
    }
}
