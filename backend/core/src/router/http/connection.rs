//! Inference HTTP connection routing and request lifecycle coordination.
//!
//! A request's head has its own deadline and is judged before its body is read. Reading the body
//! and any hold while a sleeping route member wakes then share one timeout; generating the answer
//! gets the same timeout again from the start of generation, so a hold never shortens it.

use std::{collections::BTreeSet, time::Duration};

use dotcore_domain::real_time;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    sync::watch,
};
use tracing::{Instrument, Span, debug, field, info, warn};

use super::{
    errors::{ConnectionError, OpenAiBodyReadError},
    policy::{RequestAccess, RequestHeadPolicy, RouteScope},
    request::{
        OpenAiRequestHead, path_component, read_openai_request_body, read_openai_request_head,
    },
    response::{
        ResponseWrite, cancellation_answer, write_cancelled_before_headers, write_openai_response,
        write_openai_response_cancellable,
    },
    stream::{StreamWriteOutcome, write_openai_stream, write_responses_stream},
    watchers::RequestWatchers,
};
use crate::{
    inference::{
        ChatResponse, DecisionResponse, InferenceAttempt, InferenceError, InferenceRequest,
        InferenceResponse, MAX_OPENAI_REQUEST_BODY_BYTES,
    },
    router::{
        cancellation::RequestCancellationReason,
        hold::Admission,
        metrics::{RequestMeter, RequestOutcome},
        openai::{self, OpenAiRequest, OpenAiResponse},
        selection::InferenceRouter,
    },
};

/// Longest to discard incoming bytes after sending a refusal. Bounds real network I/O.
const UNREAD_BODY_DEADLINE: Duration = Duration::from_secs(2);

/// Serves one inference connection over its read and write halves: reads its request, routes it
/// and writes the answer. `policy` bounds and judges the head, and `timeout` bounds each phase
/// after it as the module describes.
///
/// The response ends on close, so the caller closes the halves afterwards.
pub(crate) async fn handle_inference_connection<R, W>(
    reader: R,
    writer: W,
    router: InferenceRouter,
    timeout: Duration,
    policy: &dyn RequestHeadPolicy,
) -> Result<(), ConnectionError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    match admit_inference_connection(reader, writer, policy, &router).await? {
        Some(admitted) => admitted.serve(&router, timeout).await,
        None => Ok(()),
    }
}

/// Reads the head of a connection's request within the policy's deadline and lets `policy` judge
/// it. A refusal goes out before cleanup discards any pending upload. Only admitted connections
/// return to the caller.
pub(crate) async fn admit_inference_connection<R, W>(
    mut reader: R,
    mut writer: W,
    policy: &dyn RequestHeadPolicy,
    router: &InferenceRouter,
) -> Result<Option<AdmittedConnection<R, W>>, ConnectionError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let head = real_time::bound(
        policy.header_deadline(),
        read_openai_request_head(&mut reader),
    )
    .await
    .unwrap_or(Err(OpenAiBodyReadError::Cancelled(
        RequestCancellationReason::RequestTimedOut,
    )));
    let mut head = match head {
        Ok(head) => head,
        Err(error) => return answer_read_failure(&mut writer, error).await.map(|()| None),
    };
    let refusal = if let Some(message) = head.malformed_authorization() {
        policy.malformed_authorization(message)
    } else if let Err(error) = policy.check_body_framing(&head) {
        return answer_read_failure(&mut writer, error).await.map(|()| None);
    } else {
        match policy.check(&head, router.has_open_routes()) {
            Ok(access) => {
                head.discard_authorization();
                return Ok(Some(AdmittedConnection {
                    reader,
                    writer,
                    head,
                    access,
                    upload_deadline: policy.header_deadline(),
                }));
            }
            Err(response) => response,
        }
    };
    drop(head);
    refuse(reader, writer, refusal).await?;
    Ok(None)
}

/// A connection whose request the listener's policy admitted, with its body still unread.
pub(crate) struct AdmittedConnection<R, W> {
    reader: R,
    writer: W,
    head: OpenAiRequestHead,
    access: RequestAccess,
    upload_deadline: Duration,
}

impl<R, W> AdmittedConnection<R, W>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    pub(crate) fn anonymous(&self) -> bool {
        matches!(self.access, RequestAccess::Anonymous)
    }

    /// Reads the request's body, routes the request and writes the answer, each phase bounded by
    /// `timeout`. The request reaches only what the policy allowed, while its credential lasts.
    pub(crate) async fn serve(
        self,
        router: &InferenceRouter,
        timeout: Duration,
    ) -> Result<(), ConnectionError> {
        let Self {
            reader,
            writer,
            head,
            mut access,
            upload_deadline,
        } = self;
        let mut watchers = RequestWatchers::new();
        watchers.start_timeout(timeout);
        let ended = watchers.watch_credential(access.take_credential_end());
        let request = handle_admitted_request(
            reader,
            writer,
            router,
            head,
            access,
            upload_deadline,
            watchers,
        );
        tokio::pin!(request);
        if let Some(ended) = ended {
            // Observe the credential in the same task, before polling the request again. A
            // separate watcher task could lose the race to a buffered frame ready to be sent.
            tokio::select! {
                biased;
                () = ended => {}
                result = &mut request => return result,
            }
        }
        request.await
    }

    /// Tells the client that every place to serve its request is taken and when to try again.
    pub(crate) async fn refuse_busy(self, retry_after: Duration) -> Result<(), ConnectionError> {
        refuse(self.reader, self.writer, openai::server_busy(retry_after)).await
    }
}

async fn refuse(
    reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    response: OpenAiResponse,
) -> Result<(), ConnectionError> {
    write_openai_response(&mut writer, response)
        .await
        .map_err(ConnectionError::Write)?;

    // Closing with unread bytes can reset TCP while the client is still sending. End the
    // response first, then discard raw bytes without parsing the upload.
    let _ = real_time::bound(UNREAD_BODY_DEADLINE, async {
        writer.shutdown().await?;
        let mut upload = reader.take(MAX_OPENAI_REQUEST_BODY_BYTES as u64);
        tokio::io::copy(&mut upload, &mut tokio::io::sink()).await
    })
    .await;
    Ok(())
}

async fn handle_admitted_request<R, W>(
    mut reader: R,
    mut writer: W,
    router: &InferenceRouter,
    mut head: OpenAiRequestHead,
    access: RequestAccess,
    upload_deadline: Duration,
    mut watchers: RequestWatchers,
) -> Result<(), ConnectionError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let mut cancellation = watchers.subscribe();
    let upload = read_openai_request_body(&mut reader, &mut head, &mut cancellation);
    let result = if matches!(access, RequestAccess::Anonymous) {
        real_time::bound(upload_deadline, upload)
            .await
            .unwrap_or(Err(OpenAiBodyReadError::Cancelled(
                RequestCancellationReason::RequestTimedOut,
            )))
    } else {
        upload.await
    };
    let body = match result {
        Ok(body) => body,
        Err(error) => return answer_read_failure(&mut writer, error).await,
    };
    watchers.start_client(reader);
    let path = path_component(&head.path).to_owned();
    let span = tracing::info_span!("inference_request", operation = "inference_request", method = %head.method, route = %path, route_classification = route_classification(&path), model_id = field::Empty, status = field::Empty, outcome = field::Empty, cancellation_reason = field::Empty, error_kind = field::Empty);
    let decoded = span.in_scope(|| openai::decode(&head.method, &path, &body));
    // The decoded request holds what it needs, and the answer can take minutes.
    drop(body);
    let tool_namespaces;
    let (route, request) = match decoded {
        Ok(OpenAiRequest::Models) => {
            let response = access.models(router);
            return answer_unrouted(&mut writer, response, cancellation, &span, &watchers).await;
        }
        Ok(OpenAiRequest::Chat(request)) => (
            OpenAiRoute::Chat(ChatRoute::Completions),
            InferenceRequest::Chat(request),
        ),
        Ok(OpenAiRequest::Responses(request, namespaces)) => {
            tool_namespaces = namespaces;
            (
                OpenAiRoute::Chat(ChatRoute::Responses(&tool_namespaces)),
                InferenceRequest::Chat(request),
            )
        }
        Ok(OpenAiRequest::SystemOne(request)) => (
            OpenAiRoute::Decision(DecisionRoute::SystemOne),
            InferenceRequest::Decision(request),
        ),
        Err(response) => {
            log_request_rejected(&span, &response);
            return answer_unrouted(&mut writer, response, cancellation, &span, &watchers).await;
        }
    };
    let token = if matches!(access, RequestAccess::Anonymous) {
        router.anonymous_access(request.model_id())
    } else {
        None
    };
    let scope = match access.scope(token.as_ref(), route, &request) {
        Ok(scope) => scope,
        Err(response) => {
            log_request_rejected(&span, &response);
            return answer_unrouted(&mut writer, response, cancellation, &span, &watchers).await;
        }
    };
    let ended = token.as_ref().and_then(|token| {
        watchers.watch_credential(Some(Box::pin(
            router.anonymous_end(request.model_id().to_owned(), token.clone()),
        )))
    });
    let serving = serve_route(
        RoutedRequest {
            route,
            request,
            scope,
        },
        &mut writer,
        router,
        cancellation,
        &span,
        &mut watchers,
    );
    tokio::pin!(serving);
    if let Some(ended) = ended {
        tokio::select! {
            biased;
            () = ended => {}
            result = &mut serving => return result,
        }
    }
    serving.await
}

/// Answers a request with `response` before any route was involved.
async fn answer_unrouted<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: OpenAiResponse,
    cancellation: watch::Receiver<Option<RequestCancellationReason>>,
    span: &Span,
    watchers: &RequestWatchers,
) -> Result<(), ConnectionError> {
    let (_, route) = watch::channel(None);
    let cancellation = crate::router::cancellation::RequestCancellation::new(cancellation, route);
    let cancellation = watchers.with_credential(cancellation);
    let (result, _) = write_response(writer, response, None, cancellation, span).await;
    watchers.finish_write(result)
}

/// Answers a request that failed while being read: transport failures end the connection
/// unanswered, the others get their HTTP answer.
async fn answer_read_failure<W: AsyncWrite + Unpin>(
    writer: &mut W,
    error: OpenAiBodyReadError,
) -> Result<(), ConnectionError> {
    let written = match error {
        error @ OpenAiBodyReadError::Io(_) => return Err(ConnectionError::Request(error)),
        OpenAiBodyReadError::Cancelled(reason) => {
            write_cancelled_before_headers(writer, reason).await
        }
        OpenAiBodyReadError::TooLarge => {
            write_openai_response(writer, openai::body_too_large()).await
        }
        OpenAiBodyReadError::BadRequest(message) => {
            write_openai_response(writer, openai::error(400, "invalid_request_error", message))
                .await
        }
    };
    written.map_err(ConnectionError::Write)
}

/// One admitted request on the route it arrived on, within the routes it may reach.
struct RoutedRequest<'a> {
    route: OpenAiRoute<'a>,
    request: InferenceRequest,
    scope: RouteScope<'a>,
}

/// Serves one request on its route and writes the answer, kept to its scope through holds and
/// fallback and answered under the name its scope gives.
async fn serve_route<W: AsyncWrite + Unpin>(
    routed: RoutedRequest<'_>,
    writer: &mut W,
    router: &InferenceRouter,
    mut cancellation: watch::Receiver<Option<RequestCancellationReason>>,
    span: &Span,
    watchers: &mut RequestWatchers,
) -> Result<(), ConnectionError> {
    let RoutedRequest {
        route,
        request,
        scope,
    } = routed;
    span.record("model_id", request.model_id());
    // Engines always report streamed usage; only a client that asked for it receives it.
    let include_usage = match &request {
        InferenceRequest::Chat(request) => request.include_stream_usage.unwrap_or(false),
        InferenceRequest::Decision(_) => false,
    };
    let mut meter = router.meter(&request);
    let selector = scope.selector();
    let admission = match span.in_scope(|| router.resolve_route(&request, selector)) {
        Ok((routes, resolved)) => {
            meter.resolved(&resolved.inference_route_id);
            router
                .admit_or_hold(
                    routes,
                    resolved,
                    &request,
                    selector,
                    &mut cancellation,
                    &mut meter,
                )
                .instrument(span.clone())
                .await
        }
        Err(error) => Admission::Refused(error),
    };
    let mut lease = match admission {
        Admission::Admitted(lease) if !scope.admits(&lease, span) => {
            let response = openai::route_unavailable();
            return reject(writer, watchers, meter, response).await;
        }
        Admission::Admitted(lease) => *lease,
        Admission::Refused(error) => {
            warn!(
                parent: span,
                event_kind = "inference_admission_rejected",
                route = %request.model_id(),
                error_kind = selection_error_kind(&error),
                "inference request admission rejected",
            );
            return reject(writer, watchers, meter, scope.refusal(error)).await;
        }
        Admission::NotReady(end) => {
            warn!(
                parent: span,
                event_kind = "inference_admission_rejected",
                route = %request.model_id(),
                error_kind = "target_unavailable",
                wake_end = end.as_str(),
                "inference request admission rejected after its hold",
            );
            let result = write_openai_response(writer, openai::not_ready_after_hold(end)).await;
            meter.finish(match end {
                crate::serving_state::wake::WakeEnd::WaitLimit => RequestOutcome::TimedOutWaiting,
                _ => RequestOutcome::Rejected,
            });
            return watchers.finish_write(result);
        }
        Admission::Cancelled(reason) => {
            let result = write_cancelled_before_headers(writer, reason).await;
            meter.finish(RequestOutcome::Cancelled);
            return watchers.finish_write(result);
        }
    };
    // Generation gets its whole timeout from admission, whatever the hold took.
    watchers.restart_timeout();
    meter.admitted();
    let images = crate::router::selection::image_count(&request);
    let mut attempted_deployments = BTreeSet::new();
    // The request counts in flight on the deployment of its current attempt until the response
    // ends; it lives until the function returns, after the response is written.
    let mut _activity = None;
    let (response, response_cancellation, known_cancellation) = loop {
        let route_snapshot = lease.route_snapshot();
        let admitted_route = lease.route();
        let admitted_route_name = admitted_route.name.clone();
        let answer_name = scope.answer_name(&admitted_route_name);
        let fallback_group_index = lease.fallback_group_index();
        let attempt_index = attempted_deployments.len();
        let deployment_id = lease.deployment_id().to_owned();
        attempted_deployments.insert(deployment_id.clone());
        log_target_attempt(
            span,
            &admitted_route_name,
            &deployment_id,
            fallback_group_index,
            attempt_index,
        );
        meter.start_attempt(lease.target(), images);
        let (target, target_cancellation, activity) = lease.into_request(cancellation.clone());
        let target_cancellation = watchers.with_credential(target_cancellation);
        // Replacing the previous attempt's claim ends the request on that deployment.
        _activity = Some(activity);
        let attempt = crate::router::adapters::invoke(
            target,
            request.clone(),
            target_cancellation.clone(),
            router.peer_client(),
            router.upstream_reach(),
        )
        .instrument(span.clone())
        .await;
        // A decision answer is encoded once, for both its attempt outcome and its response.
        let decision = match &attempt {
            Ok(InferenceResponse::Decision(DecisionResponse::Complete(result))) => {
                Some(decision_response(route, &request, result, answer_name))
            }
            _ => None,
        };
        end_answered_attempt(&mut meter, route, decision.as_ref(), &attempt);
        if attempt.as_ref().is_err_and(InferenceError::allows_fallback) {
            match span.in_scope(|| {
                router.admit_fallback(
                    route_snapshot,
                    admitted_route,
                    &request,
                    fallback_group_index.saturating_add(1),
                    &attempted_deployments,
                    scope.selector(),
                )
            }) {
                Ok(next) if !scope.admits(&next, span) => {
                    break (openai::route_unavailable(), target_cancellation, None);
                }
                Ok(next) => {
                    log_fallback_selected(span, &admitted_route_name, &next);
                    meter.fallback();
                    lease = next;
                    continue;
                }
                Err(error) => {
                    log_fallback_exhausted(span, &admitted_route_name, &error);
                    break (
                        fallback_exhausted_response(error),
                        target_cancellation,
                        None,
                    );
                }
            }
        }
        match attempt {
            Ok(InferenceResponse::Chat(ChatResponse::Complete(result))) => {
                let OpenAiRoute::Chat(chat_route) = route else {
                    log_unexpected_result(
                        span,
                        &admitted_route_name,
                        &deployment_id,
                        attempt_index,
                    );
                    break (
                        super::stream::engine_failure_response("unexpected_result"),
                        target_cancellation,
                        None,
                    );
                };
                if matches!(chat_route, ChatRoute::Responses(_)) && result.choices.len() > 1 {
                    // The single-choice Response refuses this result as an invalid engine answer.
                    warn!(
                        parent: span,
                        event_kind = "inference_completion_failed",
                        route = %admitted_route_name,
                        deployment_id = %deployment_id,
                        attempt_index,
                        error_kind = "upstream",
                        failure_stage = "unexpected_choice",
                        "inference completion failed",
                    );
                }
                break (
                    cancellation_response(target_cancellation.reason())
                        .unwrap_or_else(|| chat_route.completion(result, answer_name)),
                    target_cancellation,
                    None,
                );
            }
            Ok(InferenceResponse::Chat(ChatResponse::Stream(events))) => {
                let OpenAiRoute::Chat(chat_route) = route else {
                    log_unexpected_result(
                        span,
                        &admitted_route_name,
                        &deployment_id,
                        attempt_index,
                    );
                    break (
                        super::stream::engine_failure_response("unexpected_result"),
                        target_cancellation,
                        None,
                    );
                };
                let result = chat_route
                    .write_stream(
                        writer,
                        events,
                        target_cancellation.clone(),
                        answer_name.to_owned(),
                        include_usage,
                        &mut |event| meter.observe(event),
                    )
                    .instrument(span.clone())
                    .await;
                if let Ok(StreamWriteOutcome::Failed {
                    error_kind,
                    failure_stage,
                    committed,
                    ..
                }) = &result
                {
                    warn!(
                        parent: span,
                        event_kind = "inference_stream_failed",
                        route = %admitted_route_name,
                        deployment_id = %deployment_id,
                        attempt_index,
                        error_kind,
                        failure_stage,
                        response_committed = committed,
                        "inference stream failed",
                    );
                }
                if let Ok(StreamWriteOutcome::Failed {
                    memory_refusal: true,
                    ..
                }) = &result
                {
                    meter.memory_refused();
                }
                let (attempt_outcome, stage) = stream_attempt_end(&result);
                meter.end_attempt(attempt_outcome, stage);
                meter.finish(record_stream(span, &result));
                return watchers.finish_write(result.map(|_| ()));
            }
            Ok(InferenceResponse::Decision(DecisionResponse::Complete(_))) => {
                let response = match decision.unwrap_or(Err("unexpected_result")) {
                    Ok(response) => response,
                    Err(failure_stage) => {
                        warn!(
                            parent: span,
                            event_kind = "inference_completion_failed",
                            route = %admitted_route_name,
                            deployment_id = %deployment_id,
                            attempt_index,
                            error_kind = "upstream",
                            failure_stage,
                            "inference completion failed",
                        );
                        super::stream::engine_failure_response(failure_stage)
                    }
                };
                break (
                    cancellation_response(target_cancellation.reason()).unwrap_or(response),
                    target_cancellation,
                    None,
                );
            }
            Ok(
                InferenceResponse::Chat(ChatResponse::Passthrough(response))
                | InferenceResponse::Decision(DecisionResponse::Passthrough(response)),
            ) => {
                break (
                    cancellation_response(target_cancellation.reason())
                        .unwrap_or_else(|| scope.engine_refusal(response)),
                    target_cancellation,
                    None,
                );
            }
            // A node attempt reports its own cancellation, which the local state may not hold.
            Err(InferenceError::Cancelled(reason)) => {
                break (
                    cancellation_answer(reason),
                    target_cancellation,
                    Some(reason),
                );
            }
            Err(
                error @ (InferenceError::Provider(_)
                | InferenceError::Unavailable(_)
                | InferenceError::UnsupportedRequestKind),
            ) => {
                break (
                    super::stream::engine_failure_response(error.stage()),
                    target_cancellation,
                    None,
                );
            }
            Err(InferenceError::UnsupportedCapability) => {
                break (
                    openai::image_unsupported_capability(),
                    target_cancellation,
                    None,
                );
            }
            Err(InferenceError::InvalidRequest(error)) => {
                // Responses clients only recognize a context refusal from a streamed failure.
                let streamed_responses = matches!(
                    route,
                    OpenAiRoute::Chat(ChatRoute::Responses(_))
                ) && matches!(&request, InferenceRequest::Chat(chat) if chat.stream == Some(true));
                break (
                    if streamed_responses
                        && error.category == crate::inference::InvalidRequestCategory::ContextLength
                    {
                        openai::responses::context_length_stream_response()
                    } else {
                        openai::request_error(error)
                    },
                    target_cancellation,
                    None,
                );
            }
        }
    };
    let (result, outcome) = write_response(
        writer,
        response,
        known_cancellation,
        response_cancellation,
        span,
    )
    .await;
    meter.finish(outcome);
    watchers.finish_write(result)
}

/// Refuses an admitted request with `response`, ending its meter as rejected.
async fn reject<W: AsyncWrite + Unpin>(
    writer: &mut W,
    watchers: &RequestWatchers,
    meter: RequestMeter,
    response: OpenAiResponse,
) -> Result<(), ConnectionError> {
    let result = write_openai_response(writer, response).await;
    meter.finish(RequestOutcome::Rejected);
    watchers.finish_write(result)
}

/// Records the end of an attempt that answered without a stream, with the usage of a complete
/// answer; a streamed attempt ends when its stream does.
fn end_answered_attempt(
    meter: &mut crate::router::metrics::RequestMeter,
    route: OpenAiRoute<'_>,
    decision: Option<&DecisionEncoding>,
    attempt: &InferenceAttempt,
) {
    let Some((outcome, stage)) = answered_attempt_end(route, decision, attempt) else {
        return;
    };
    match attempt {
        Ok(InferenceResponse::Chat(ChatResponse::Complete(result))) => {
            if let Some(usage) = &result.usage {
                meter.observe_usage(usage);
            }
        }
        Ok(InferenceResponse::Decision(DecisionResponse::Complete(result))) => {
            if let Some(usage) = &result.usage {
                meter.observe_decision_usage(usage);
            }
        }
        Ok(
            InferenceResponse::Chat(ChatResponse::Passthrough(response))
            | InferenceResponse::Decision(DecisionResponse::Passthrough(response)),
        ) if response.memory_refusal => meter.memory_refused(),
        Err(error) if error.is_memory_refusal() => meter.memory_refused(),
        _ => {}
    }
    meter.end_attempt(outcome, stage);
}

/// How an attempt that answered without a stream ended for its deployment, with the failure stage
/// of an unsuccessful one; `None` for a stream, which ends with its write. A complete answer the
/// route refuses fails like the same answer streamed, and so does an answer of another kind. A
/// decision answer ends as its `decision` encoding did.
pub(super) fn answered_attempt_end(
    route: OpenAiRoute<'_>,
    decision: Option<&DecisionEncoding>,
    attempt: &InferenceAttempt,
) -> Option<(RequestOutcome, Option<&'static str>)> {
    Some(match attempt {
        Ok(
            InferenceResponse::Chat(ChatResponse::Stream(_))
            | InferenceResponse::Chat(ChatResponse::Complete(_)),
        ) if matches!(route, OpenAiRoute::Decision(_)) => {
            (RequestOutcome::Failed, Some("unexpected_result"))
        }
        Ok(InferenceResponse::Chat(ChatResponse::Stream(_))) => return None,
        Ok(InferenceResponse::Chat(ChatResponse::Complete(result)))
            if matches!(route, OpenAiRoute::Chat(ChatRoute::Responses(_)))
                && result.choices.len() > 1 =>
        {
            (RequestOutcome::Failed, Some("unexpected_choice"))
        }
        Ok(InferenceResponse::Chat(ChatResponse::Complete(_))) => (RequestOutcome::Success, None),
        Ok(InferenceResponse::Decision(DecisionResponse::Complete(_))) => match decision {
            Some(Ok(_)) => (RequestOutcome::Success, None),
            Some(Err(stage)) => (RequestOutcome::Failed, Some(stage)),
            None => (RequestOutcome::Failed, Some("unexpected_result")),
        },
        Ok(
            InferenceResponse::Chat(ChatResponse::Passthrough(_))
            | InferenceResponse::Decision(DecisionResponse::Passthrough(_)),
        ) => (RequestOutcome::Failed, Some("upstream_status")),
        Err(InferenceError::Cancelled(_)) => (RequestOutcome::Cancelled, None),
        Err(
            error @ (InferenceError::InvalidRequest(_) | InferenceError::UnsupportedCapability),
        ) => (RequestOutcome::Rejected, Some(error.stage())),
        Err(error) => (RequestOutcome::Failed, Some(error.stage())),
    })
}

/// Writes a decided response and records its outcome on the request span.
///
/// `known` is a cancellation the response already answers that the local state may not hold,
/// such as one a node reported for its attempt.
pub(super) async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: openai::OpenAiResponse,
    known: Option<crate::router::cancellation::RequestCancellationReason>,
    cancellation: crate::router::cancellation::RequestCancellation,
    span: &Span,
) -> (Result<(), super::errors::OpenAiWriteError>, RequestOutcome) {
    let status = response.status;
    let decided = known.or(cancellation.reason());
    let result = write_openai_response_cancellable(writer, response, cancellation.clone())
        .instrument(span.clone())
        .await;
    let outcome = record_written_response(span, status, decided, &result, &cancellation);
    (result.map(|_| ()), outcome)
}

/// Records how a response write of `status` ended on the request span and returns the outcome.
///
/// The request counts as cancelled when a cancellation was `decided` before the write or
/// interrupted it; a client closing its connection after receiving the whole response, as
/// clients do once they read it, does not count. A failed write is a failure whatever its
/// status, unless the request was cancelled.
pub(super) fn record_written_response(
    span: &Span,
    status: u16,
    decided: Option<crate::router::cancellation::RequestCancellationReason>,
    result: &Result<ResponseWrite, super::errors::OpenAiWriteError>,
    cancellation: &crate::router::cancellation::RequestCancellation,
) -> RequestOutcome {
    match result {
        Ok(ResponseWrite::Complete) => record_response(span, status, decided),
        Ok(ResponseWrite::Replaced { reason, status }) => {
            record_response(span, *status, Some(decided.unwrap_or(*reason)))
        }
        Ok(ResponseWrite::Interrupted(reason)) => {
            record_response(span, status, Some(decided.unwrap_or(*reason)))
        }
        // The response is incomplete, so a cancellation observed since the write counts.
        Err(_) => match decided.or(cancellation.reason()) {
            Some(reason) => record_response(span, status, Some(reason)),
            None => {
                span.record("status", status);
                span.record("outcome", RequestOutcome::Failed.as_str());
                span.record("error_kind", "response_write");
                RequestOutcome::Failed
            }
        },
    }
}

/// Public inference API route a request arrived on, which decides how its answer is encoded.
#[derive(Clone, Copy)]
pub(super) enum OpenAiRoute<'a> {
    /// A chat route, answering complete or streamed chat results.
    Chat(ChatRoute<'a>),

    /// A decision route, answering decision results.
    Decision(DecisionRoute),
}

/// Public decision route encoding decision results.
#[derive(Clone, Copy)]
pub(super) enum DecisionRoute {
    SystemOne,
}

/// Public chat route encoding chat results.
#[derive(Clone, Copy)]
pub(super) enum ChatRoute<'a> {
    Completions,

    /// The Responses route, with the request's namespaced tools its function calls go back under.
    Responses(&'a openai::ToolNamespaces),
}

impl ChatRoute<'_> {
    fn completion(
        self,
        result: dotcore_proto::dotcore::inference::v1::ChatCompletionResult,
        admitted_route_name: &str,
    ) -> openai::OpenAiResponse {
        match self {
            Self::Completions => openai::completion(result, admitted_route_name),
            Self::Responses(namespaces) => {
                openai::responses::completion(result, admitted_route_name, namespaces)
            }
        }
    }

    async fn write_stream<W: AsyncWrite + Unpin>(
        self,
        writer: &mut W,
        events: tokio::sync::mpsc::Receiver<
            Result<dotcore_proto::dotcore::inference::v1::ChatStreamEvent, InferenceError>,
        >,
        cancellation: crate::router::cancellation::RequestCancellation,
        admitted_route_name: String,
        include_usage: bool,
        observe: &mut (dyn FnMut(&dotcore_proto::dotcore::inference::v1::ChatStreamEvent) + Send),
    ) -> Result<StreamWriteOutcome, super::errors::OpenAiWriteError> {
        match self {
            Self::Completions => {
                write_openai_stream(
                    writer,
                    events,
                    cancellation,
                    admitted_route_name,
                    include_usage,
                    observe,
                )
                .await
            }
            Self::Responses(namespaces) => {
                write_responses_stream(
                    writer,
                    events,
                    cancellation,
                    admitted_route_name,
                    namespaces,
                    observe,
                )
                .await
            }
        }
    }
}

/// A decision answer's public response, or the failure stage when its route cannot answer it.
pub(super) type DecisionEncoding = Result<openai::OpenAiResponse, &'static str>;

/// Encodes a decision result for the route, or names the failure stage when the route cannot
/// answer it: only decision routes answer decisions, and only results fitting the request's
/// questions.
fn decision_response(
    route: OpenAiRoute,
    request: &InferenceRequest,
    result: &dotcore_proto::dotcore::inference::v1::DecisionResult,
    admitted_route_name: &str,
) -> DecisionEncoding {
    match (route, request) {
        (OpenAiRoute::Decision(DecisionRoute::SystemOne), InferenceRequest::Decision(request)) => {
            crate::inference::systemone::encode_result(request, result, admitted_route_name)
                .map(|body| openai::OpenAiResponse {
                    status: 200,
                    content_type: "application/json".to_owned(),
                    body,
                    passthrough_headers: Vec::new(),
                })
                .map_err(|error| error.stage())
        }
        _ => Err("unexpected_result"),
    }
}

/// Logs a public request refused before it reached a route, with the error the client receives.
///
/// The error names only recognized fields and fixed messages, never request values, so it is
/// safe to log whole.
fn log_request_rejected(span: &Span, response: &openai::OpenAiResponse) {
    let body = serde_json::from_slice::<serde_json::Value>(&response.body).ok();
    let error_field = |name: &str| {
        body.as_ref()
            .and_then(|body| body.get("error")?.get(name)?.as_str())
            .unwrap_or("none")
            .to_owned()
    };
    info!(
        parent: span,
        event_kind = "inference_request_rejected",
        status = response.status,
        error_type = error_field("type"),
        code = error_field("code"),
        param = error_field("param"),
        error_message = error_field("message"),
        "inference request rejected",
    );
}

fn log_unexpected_result(span: &Span, route: &str, deployment_id: &str, attempt_index: usize) {
    warn!(
        parent: span,
        event_kind = "inference_completion_failed",
        route = %route,
        deployment_id = %deployment_id,
        attempt_index,
        error_kind = "upstream",
        failure_stage = "unexpected_result",
        "inference completion failed",
    );
}

pub(super) fn log_target_attempt(
    span: &Span,
    route: &str,
    deployment_id: &str,
    fallback_group_index: usize,
    attempt_index: usize,
) {
    debug!(
        parent: span,
        event_kind = "inference_target_attempt",
        route = %route,
        deployment_id = %deployment_id,
        fallback_group_index,
        attempt_index,
        "inference target attempt",
    );
}

fn log_fallback_selected(
    span: &Span,
    route: &str,
    next: &crate::router::selection::InferenceTargetLease,
) {
    debug!(
        parent: span,
        event_kind = "inference_fallback_selected",
        route = %route,
        deployment_id = next.deployment_id(),
        fallback_group_index = next.fallback_group_index(),
        "inference fallback target selected",
    );
}

pub(super) fn log_fallback_exhausted(
    span: &Span,
    route: &str,
    error: &crate::router::selection::TargetSelectionError,
) {
    warn!(
        parent: span,
        event_kind = "inference_fallback_exhausted",
        route = %route,
        error_kind = selection_error_kind(error),
        "inference fallback exhausted",
    );
}

pub(super) fn selection_response(
    error: crate::router::selection::TargetSelectionError,
) -> openai::OpenAiResponse {
    match error {
        crate::router::selection::TargetSelectionError::NotFound => openai::route_not_found(),
        crate::router::selection::TargetSelectionError::Unavailable => openai::no_ready_target(),
        crate::router::selection::TargetSelectionError::InvalidImage(cause) => {
            openai::image_error(&cause)
        }
        crate::router::selection::TargetSelectionError::InvalidRequest(error) => {
            openai::request_error(error)
        }
        crate::router::selection::TargetSelectionError::RequestKindNotServed => {
            openai::request_kind_not_served()
        }
        crate::router::selection::TargetSelectionError::ImageInputNotServed => {
            openai::image_input_not_served()
        }
    }
}

/// Answers a route whose ready targets all refused before dispatch: the route exists and had
/// ready members, so it is temporarily unavailable rather than without ready targets.
pub(super) fn fallback_exhausted_response(
    error: crate::router::selection::TargetSelectionError,
) -> openai::OpenAiResponse {
    match error {
        crate::router::selection::TargetSelectionError::Unavailable => openai::route_unavailable(),
        error => selection_response(error),
    }
}

fn selection_error_kind(error: &crate::router::selection::TargetSelectionError) -> &'static str {
    match error {
        crate::router::selection::TargetSelectionError::NotFound => "route_not_found",
        crate::router::selection::TargetSelectionError::Unavailable => "target_unavailable",
        crate::router::selection::TargetSelectionError::InvalidImage(_) => "invalid_image",
        crate::router::selection::TargetSelectionError::InvalidRequest(_) => "invalid_request",
        crate::router::selection::TargetSelectionError::RequestKindNotServed => {
            "request_kind_not_served"
        }
        crate::router::selection::TargetSelectionError::ImageInputNotServed => {
            "image_input_not_served"
        }
    }
}

fn cancellation_response(
    reason: Option<crate::router::cancellation::RequestCancellationReason>,
) -> Option<openai::OpenAiResponse> {
    reason.map(cancellation_answer)
}

fn route_classification(path: &str) -> &'static str {
    if matches!(
        path,
        "/v1/models"
            | "/v1/chat/completions"
            | "/v1/responses"
            | "/v1/systemone"
            | "/v1/embeddings"
    ) {
        "known"
    } else {
        "unknown"
    }
}

/// Records a written response's status and outcome on the request span and returns the outcome.
fn record_response(
    span: &Span,
    status: u16,
    reason: Option<crate::router::cancellation::RequestCancellationReason>,
) -> RequestOutcome {
    let outcome = if reason.is_some() {
        RequestOutcome::Cancelled
    } else if (200..300).contains(&status) {
        RequestOutcome::Success
    } else {
        RequestOutcome::Failed
    };
    span.record("status", status);
    span.record("outcome", outcome.as_str());
    if let Some(reason) = reason {
        span.record("cancellation_reason", format!("{reason:?}"));
    }
    outcome
}

/// Records a written stream's status and outcome on the request span and returns the outcome.
/// A complete stream succeeded even when the client closed its connection right after it.
pub(super) fn record_stream(
    span: &Span,
    result: &Result<StreamWriteOutcome, super::errors::OpenAiWriteError>,
) -> RequestOutcome {
    match result {
        Ok(StreamWriteOutcome::Complete) => record_response(span, 200, None),
        Ok(StreamWriteOutcome::Cancelled(reason)) => record_response(span, 499, Some(*reason)),
        Ok(StreamWriteOutcome::Failed {
            error_kind, status, ..
        }) => {
            span.record("status", status);
            span.record("outcome", RequestOutcome::Failed.as_str());
            span.record("error_kind", error_kind);
            RequestOutcome::Failed
        }
        Err(_) => {
            span.record("status", 500);
            span.record("outcome", RequestOutcome::Failed.as_str());
            span.record("error_kind", "stream_write");
            RequestOutcome::Failed
        }
    }
}

/// How a streamed attempt ended for its deployment, with the failure stage of an unsuccessful one.
/// A client write that failed is the client's connection, not the deployment, so it counts as
/// cancelled; a frame that could not be encoded fails the attempt. A request the target refused
/// is rejected, as when it answers without a stream.
pub(super) fn stream_attempt_end(
    result: &Result<StreamWriteOutcome, super::errors::OpenAiWriteError>,
) -> (RequestOutcome, Option<&'static str>) {
    match result {
        Ok(StreamWriteOutcome::Complete) => (RequestOutcome::Success, None),
        Ok(StreamWriteOutcome::Cancelled(_)) | Err(super::errors::OpenAiWriteError::Io(_)) => {
            (RequestOutcome::Cancelled, None)
        }
        Ok(StreamWriteOutcome::Failed {
            error_kind: "invalid_request" | "unsupported_capability",
            failure_stage,
            ..
        }) => (RequestOutcome::Rejected, Some(failure_stage)),
        Ok(StreamWriteOutcome::Failed { failure_stage, .. }) => {
            (RequestOutcome::Failed, Some(failure_stage))
        }
        Err(super::errors::OpenAiWriteError::Encoding(_)) => {
            (RequestOutcome::Failed, Some("stream_encoding"))
        }
    }
}
