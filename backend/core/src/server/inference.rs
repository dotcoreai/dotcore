//! Inference listener lifecycle and bounded connection dispatch.

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use dotcore_domain::{real_time, timing::SchedulingTiming};
use tracing::{Instrument, field, info_span, warn};

use super::{ServerError, ServerResult};
use crate::router::InferenceRouter;

// Bounds the connection tasks the server holds at once; engines queue their own requests.
const MAX_CONCURRENT_CONNECTIONS: usize = 64;

// Bounds reading a request with any hold while a sleeping model wakes, and again generating its
// answer from admission on.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);

// Time past both request timeouts for a timed-out request to write its timeout answer before the
// connection is cut; the share listener's connections get it too.
pub(super) const TIMEOUT_ANSWER_GRACE: Duration = Duration::from_secs(30);

// Hard bound on one connection: both request timeouts, then the grace to answer.
const CONNECTION_BOUND: Duration = REQUEST_TIMEOUT
    .saturating_mul(2)
    .saturating_add(TIMEOUT_ANSWER_GRACE);

/// Checks that requests held while a sleeping model wakes fit the listener's own bounds: they
/// never take every connection, and the wait limit ends a hold before the request times out.
pub(crate) fn check_hold_bounds(timing: &SchedulingTiming) -> Result<(), HoldBoundsError> {
    if timing.waiting_requests_total >= MAX_CONCURRENT_CONNECTIONS {
        return Err(HoldBoundsError::WaitingRequests);
    }
    if timing.wait_limit >= REQUEST_TIMEOUT {
        return Err(HoldBoundsError::WaitLimit);
    }
    Ok(())
}

/// A bound on held requests that the inference listener can't honor.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum HoldBoundsError {
    #[error(
        "fewer requests may wait for waking models than the inference listener serves at once, \
         so ready models are still served"
    )]
    WaitingRequests,

    #[error("the wait limit for a waking model must end before an inference request times out")]
    WaitLimit,
}

pub(super) fn prepare<F>(
    listener: tokio::net::TcpListener,
    router: InferenceRouter,
    policy: crate::router::http::PublicInferencePolicy,
    shutdown: F,
) -> Pin<Box<dyn Future<Output = ServerResult<()>> + Send>>
where
    F: Future<Output = ()> + Send + 'static,
{
    let span = info_span!(
        "inference_listener",
        operation = "inference_listener",
        transport = "openai_http",
        outcome = field::Empty
    );
    let policy = Arc::new(policy);
    let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    Box::pin(async move {
        tokio::pin!(shutdown);
        let mut connections = tokio::task::JoinSet::new();
        loop {
            let permit = tokio::select! {
                _ = &mut shutdown => return stop(&mut connections, &span).await,
                permit = permits.clone().acquire_owned() => permit.expect("server-owned inference request semaphore remains open"),
            };
            tokio::select! {
                _ = &mut shutdown => return stop(&mut connections, &span).await,
                Some(result) = connections.join_next(), if !connections.is_empty() => {
                    record_connection_task_result(result);
                },
                result = listener.accept() => {
                    let (stream, _) = result.map_err(|error| ServerError::Management(anyhow::Error::new(error)))?;
                    // Without it, a small response write waits for the client's delayed
                    // acknowledgment of the previous one, which stalls streamed tokens.
                    if let Err(error) = stream.set_nodelay(true) {
                        warn!(error = %error, error_kind = "connection", "Inference connection kept its TCP delay");
                    }
                    let parent = span.clone();
                    let router = router.clone();
                    let policy = Arc::clone(&policy);
                    let deadline = tokio::time::Instant::now() + CONNECTION_BOUND;
                    connections.spawn(async move {
                        let _permit = permit;
                        let result = real_time::bound_until(
                            deadline,
                            async {
                                let (reader, writer) = stream.into_split();
                                crate::router::http::handle_inference_connection(
                                    reader,
                                    writer,
                                    router,
                                    REQUEST_TIMEOUT,
                                    policy.as_ref(),
                                )
                                .await
                            },
                        )
                        .await;
                        record_connection_result(result);
                    }.instrument(parent));
                }
            }
        }
    })
}

fn record_connection_result<E>(result: Result<Result<(), E>, tokio::time::error::Elapsed>)
where
    E: std::fmt::Display,
{
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            warn!(error = %error, error_kind = "connection", "Inference connection failed");
        }
        Err(_) => {
            warn!(error_kind = "timeout", "Inference connection timed out");
        }
    }
}

fn record_connection_task_result(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        warn!(error = %error, error_kind = "connection_task", "Inference connection task failed");
    }
}

async fn stop(
    connections: &mut tokio::task::JoinSet<()>,
    span: &tracing::Span,
) -> ServerResult<()> {
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    span.record("outcome", "stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use dotcore_domain::{
        test_support::tracing::capture_records_async,
        timing::{SchedulingTiming, Timing},
    };

    #[test]
    fn private_inference_limits_remain_pinned() {
        assert_eq!(super::MAX_CONCURRENT_CONNECTIONS, 64);
        assert_eq!(super::REQUEST_TIMEOUT, std::time::Duration::from_secs(600));
    }

    #[test]
    fn a_connection_outlasts_both_request_timeouts_by_the_grace_to_answer() {
        assert_eq!(
            super::CONNECTION_BOUND,
            2 * super::REQUEST_TIMEOUT + super::TIMEOUT_ANSWER_GRACE
        );
        assert!(super::TIMEOUT_ANSWER_GRACE > std::time::Duration::ZERO);
    }

    #[test]
    fn held_requests_must_leave_connections_and_end_before_the_request_timeout() {
        let production = Timing::production().scheduling;
        let crowding = SchedulingTiming {
            waiting_requests_total: super::MAX_CONCURRENT_CONNECTIONS,
            ..production
        };
        let outlasting = SchedulingTiming {
            wait_limit: super::REQUEST_TIMEOUT,
            ..production
        };

        assert_eq!(super::check_hold_bounds(&production), Ok(()));
        assert_eq!(super::check_hold_bounds(&Timing::test().scheduling), Ok(()));
        assert_eq!(
            super::check_hold_bounds(&crowding),
            Err(super::HoldBoundsError::WaitingRequests)
        );
        assert_eq!(
            super::check_hold_bounds(&outlasting),
            Err(super::HoldBoundsError::WaitLimit)
        );
    }

    #[tokio::test]
    async fn connection_terminal_failures_are_recorded() {
        let (_, _, output) = capture_records_async(|| async {
            super::record_connection_result(Ok(Err(std::io::Error::other("socket unavailable"))));

            let timeout = tokio::time::timeout(
                std::time::Duration::ZERO,
                std::future::pending::<Result<(), std::io::Error>>(),
            )
            .await;
            super::record_connection_result(timeout);

            let task = tokio::spawn(async { panic!("connection task panic") });
            super::record_connection_task_result(task.await);
        })
        .await;

        assert!(output.contains("Inference connection failed"));
        assert!(output.contains("socket unavailable"));
        assert!(output.contains("Inference connection timed out"));
        assert!(output.contains("Inference connection task failed"));
        assert!(output.contains("connection task panic"));
    }
}
