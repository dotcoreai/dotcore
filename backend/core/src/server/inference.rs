//! Inference listener lifecycle and bounded connection dispatch.
//!
//! A connection starts in a small set of places for callers that haven't proven who they are,
//! where a newcomer replaces the oldest. Once its request is admitted it leaves that set and waits,
//! with its body unread, for one of the slots that serve requests. Stalled clients therefore never
//! take a slot. A full queue or expired wait gets a retry response while reply capacity lasts.

use std::{future::Future, io, pin::Pin, sync::Arc, time::Duration};

use dotcore_domain::{
    listener::{UnprovenCallers, UnprovenPlace, accepted},
    real_time,
    timing::{InferenceEntryTiming, SchedulingTiming},
};
use futures_util::{Stream, StreamExt as _};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};
use tokio_stream::wrappers::TcpListenerStream;
use tracing::{Instrument, debug, field, info, info_span, warn};

use super::ServerResult;
use crate::router::{
    InferenceRouter,
    http::{PublicInferencePolicy, admit_inference_connection},
};

// Bounds reading an admitted request with any hold while a sleeping model wakes, and again
// generating its answer from admission to a target on.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);

// Time past a connection's other deadlines for a timed-out request to write its timeout answer
// before the connection is cut; the share listener's connections get it too.
pub(super) const TIMEOUT_ANSWER_GRACE: Duration = Duration::from_secs(30);

// Hard bound on serving one admitted request: both request timeouts, then the grace to answer.
const SERVING_BOUND: Duration = REQUEST_TIMEOUT
    .saturating_mul(2)
    .saturating_add(TIMEOUT_ANSWER_GRACE);

/// Checks that requests held while a sleeping model wakes fit the listener's own bounds: the wait
/// limit ends a hold before the request times out.
pub(crate) fn check_hold_bounds(timing: &SchedulingTiming) -> Result<(), HoldBoundsError> {
    if timing.wait_limit >= REQUEST_TIMEOUT {
        return Err(HoldBoundsError::WaitLimit);
    }
    Ok(())
}

/// A bound on held requests that the inference listener can't honor.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum HoldBoundsError {
    #[error("the wait limit for a waking model must end before an inference request times out")]
    WaitLimit,
}

pub(super) fn prepare<F>(
    listener: TcpListener,
    router: InferenceRouter,
    policy: PublicInferencePolicy,
    timing: InferenceEntryTiming,
    shutdown: F,
) -> Pin<Box<dyn Future<Output = ServerResult<()>> + Send>>
where
    F: Future<Output = ()> + Send + 'static,
{
    let entry = InferenceEntry::new(router, policy, timing);
    Box::pin(async move {
        entry
            .serve(TcpListenerStream::new(listener), shutdown)
            .await;
        Ok(())
    })
}

/// The public inference entry point: its router, its admission policy and its bounds. Clones
/// share the same places.
#[derive(Clone)]
struct InferenceEntry {
    router: InferenceRouter,
    policy: Arc<PublicInferencePolicy>,
    timing: InferenceEntryTiming,
    unproven: UnprovenCallers,
    slots: ServingSlots,
    anonymous_slots: ServingSlots,
}

impl InferenceEntry {
    fn new(
        router: InferenceRouter,
        policy: PublicInferencePolicy,
        timing: InferenceEntryTiming,
    ) -> Self {
        Self {
            router,
            policy: Arc::new(policy),
            timing,
            unproven: UnprovenCallers::new(timing.unproven_connections),
            slots: ServingSlots::new(&timing),
            anonymous_slots: ServingSlots::new(&InferenceEntryTiming {
                serving_slots: (timing.serving_slots / 4).max(1),
                ..timing
            }),
        }
    }

    /// Serves the connections of `incoming` until `shutdown` completes, which ends the ones still
    /// open.
    async fn serve(
        self,
        incoming: impl Stream<Item = io::Result<TcpStream>> + Send,
        shutdown: impl Future<Output = ()> + Send,
    ) {
        let span = info_span!(
            "inference_listener",
            operation = "inference_listener",
            transport = "openai_http",
            outcome = field::Empty
        );
        let incoming = accepted(incoming);
        let mut connections = JoinSet::new();
        tokio::pin!(incoming, shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => break,
                Some(result) = connections.join_next(), if !connections.is_empty() => {
                    record_connection_task_result(result);
                }
                Some(stream) = incoming.next() => {
                    // The address says nothing here: behind the ingress every caller has the same.
                    let place = self.unproven.claim(None);
                    connections.spawn(
                        self.clone()
                            .serve_connection(stream, place)
                            .instrument(span.clone()),
                    );
                    // Lets a request that already arrived prove itself before the next connection
                    // can replace it.
                    tokio::task::yield_now().await;
                }
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        span.record("outcome", "stopped");
    }

    async fn serve_connection(self, stream: TcpStream, place: UnprovenPlace) {
        let (reader, writer) = stream.into_split();
        let admission = real_time::bound(
            self.timing
                .header_deadline
                .saturating_add(TIMEOUT_ANSWER_GRACE),
            admit_inference_connection(reader, writer, self.policy.as_ref(), &self.router),
        );
        let admitted = tokio::select! {
            // A request that arrived goes first, even if its place was just taken.
            biased;
            admitted = admission => admitted,
            () = place.replaced() => return,
        };
        // Anyone can cause these failures, so they stay out of the default log.
        let admitted = match admitted {
            Ok(Ok(Some(admitted))) => admitted,
            Ok(Ok(None)) => return,
            Ok(Err(error)) => {
                debug!(error = %error, "inference connection failed before its request was admitted");
                return;
            }
            Err(_) => {
                debug!("inference connection timed out before its request was admitted");
                return;
            }
        };
        drop(place);

        let slots = if admitted.anonymous() {
            &self.anonymous_slots
        } else {
            &self.slots
        };
        let result = match slots.take().await {
            Some(_slot) => {
                real_time::bound(SERVING_BOUND, admitted.serve(&self.router, REQUEST_TIMEOUT)).await
            }
            None => {
                let Ok(_reply) = slots.busy_replies.try_acquire() else {
                    debug!("inference connection closed: busy reply limit reached");
                    return;
                };
                info!(
                    event_kind = "inference_request_refused",
                    reason = "serving_slots_busy",
                    "inference request told to retry: every serving slot is busy"
                );
                real_time::bound(
                    TIMEOUT_ANSWER_GRACE,
                    admitted.refuse_busy(self.timing.retry_after),
                )
                .await
            }
        };
        record_connection_result(result);
    }
}

/// The places that serve admitted requests, and the bounded wait for one.
#[derive(Clone)]
struct ServingSlots {
    slots: Arc<Semaphore>,
    waiting: Arc<Semaphore>,
    busy_replies: Arc<Semaphore>,
    wait: Duration,
}

impl ServingSlots {
    fn new(timing: &InferenceEntryTiming) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(timing.serving_slots)),
            waiting: Arc::new(Semaphore::new(timing.waiting_for_slot)),
            busy_replies: Arc::new(Semaphore::new(timing.busy_replies)),
            wait: timing.slot_wait,
        }
    }

    /// Takes a slot, waiting for one in turn when all are busy. None when too many wait already or
    /// the wait takes too long.
    async fn take(&self) -> Option<OwnedSemaphorePermit> {
        if let Ok(slot) = Arc::clone(&self.slots).try_acquire_owned() {
            return Some(slot);
        }

        let _waiting = self.waiting.try_acquire().ok()?;
        real_time::bound(self.wait, Arc::clone(&self.slots).acquire_owned())
            .await
            .ok()?
            .ok()
    }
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

#[cfg(test)]
mod tests {
    use dotcore_domain::{test_support::tracing::capture_records_async, timing::Timing};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::router::selection::test_support::RoutingFixture;

    #[test]
    fn serving_outlasts_both_request_timeouts_by_the_grace_to_answer() {
        assert_eq!(super::REQUEST_TIMEOUT, Duration::from_secs(600));
        assert_eq!(
            super::SERVING_BOUND,
            2 * super::REQUEST_TIMEOUT + super::TIMEOUT_ANSWER_GRACE
        );
        assert!(super::TIMEOUT_ANSWER_GRACE > Duration::ZERO);
    }

    #[test]
    fn held_requests_must_end_before_the_request_timeout() {
        let production = Timing::production().scheduling;
        let outlasting = SchedulingTiming {
            wait_limit: super::REQUEST_TIMEOUT,
            ..production
        };

        assert_eq!(super::check_hold_bounds(&production), Ok(()));
        assert_eq!(super::check_hold_bounds(&Timing::test().scheduling), Ok(()));
        assert_eq!(
            super::check_hold_bounds(&outlasting),
            Err(super::HoldBoundsError::WaitLimit)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_for_a_serving_slot_ends_in_turn_or_at_its_limit() {
        let slots = ServingSlots::new(&InferenceEntryTiming {
            serving_slots: 1,
            waiting_for_slot: 1,
            slot_wait: Duration::from_secs(30),
            ..Timing::test().inference_entry
        });
        let started = tokio::time::Instant::now();
        let busy = slots.take().await.expect("a free slot");

        assert!(slots.take().await.is_none());
        assert_eq!(started.elapsed(), Duration::from_secs(30));

        let mut waiting = Box::pin(slots.take());
        assert!(futures_util::poll!(&mut waiting).is_pending());
        assert!(slots.take().await.is_none(), "only one may wait");
        drop(busy);
        assert!(waiting.await.is_some());
        assert_eq!(started.elapsed(), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn busy_cleanup_has_its_own_limit_and_does_not_block_serving() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let entry = entry_with_one_place_per_stage(true);
            let serving = entry.slots.take().await.expect("serving");
            let _waiting = entry.slots.waiting.try_acquire().expect("waiting");

            let (client, cleanup) = request(&entry, b"").await;
            tokio::pin!(cleanup);
            let (client, answer) = read_refusal(client, cleanup.as_mut()).await;
            assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
            assert!(answer.contains("\r\nretry-after: 1\r\n"), "{answer}");

            // The client has not closed its write half, so cleanup still owns the last place.
            let (mut excess, refused) = request(&entry, b"").await;
            refused.await;
            assert_eq!(excess.read(&mut [0]).await.expect("closed"), 0);

            drop(serving);
            let (mut next, served) = request(&entry, b"").await;
            served.await;
            let mut answer = String::new();
            next.read_to_string(&mut answer).await.expect("answer");
            assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
            drop(client);
            cleanup.await;
            assert_eq!(entry.slots.busy_replies.available_permits(), 1);
        })
        .await
        .expect("connection deadline");
    }

    #[tokio::test]
    async fn an_upload_receives_the_authentication_error_before_it_finishes_sending() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let entry = entry_with_one_place_per_stage(false);
            let (client, cleanup) = request(&entry, &[b'x'; 16 * 1024]).await;
            tokio::pin!(cleanup);
            let (mut client, answer) = read_refusal(client, cleanup.as_mut()).await;
            assert!(answer.starts_with("HTTP/1.1 401 "), "{answer}");
            assert!(answer.contains("\"code\":\"invalid_api_key\""), "{answer}");
            client.write_all(b"x").await.expect("last byte");
            client.shutdown().await.expect("end upload");
            cleanup.await;
        })
        .await
        .expect("connection deadline");
    }

    fn entry_with_one_place_per_stage(open: bool) -> InferenceEntry {
        let policy = PublicInferencePolicy::new(
            open,
            Duration::from_secs(10),
            ["localhost".parse().expect("authority")],
            [],
            vec![],
            |_| None,
        );
        InferenceEntry::new(
            RoutingFixture::empty().router.clone(),
            policy,
            InferenceEntryTiming {
                serving_slots: 1,
                waiting_for_slot: 1,
                busy_replies: 1,
                ..Timing::test().inference_entry
            },
        )
    }

    async fn request(
        entry: &InferenceEntry,
        upload: &[u8],
    ) -> (TcpStream, impl Future<Output = ()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let mut client = TcpStream::connect(listener.local_addr().expect("address"))
            .await
            .expect("client");
        let (stream, _) = listener.accept().await.expect("accepted");
        let mut bytes = if upload.is_empty() {
            b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec()
        } else {
            format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
                upload.len() + 1
            )
            .into_bytes()
        };
        bytes.extend_from_slice(upload);
        client.write_all(&bytes).await.expect("request");
        let place = entry.unproven.claim(None);
        (client, entry.clone().serve_connection(stream, place))
    }

    // Stop polling the server once it half-closes. This holds cleanup in place without
    // racing its deadline while the test checks the client and other connections.
    async fn read_refusal(
        mut client: TcpStream,
        connection: impl Future<Output = ()>,
    ) -> (TcpStream, String) {
        let mut answer = String::new();
        tokio::select! {
            () = connection => panic!("connection ended before upload cleanup"),
            result = client.read_to_string(&mut answer) => result.expect("reply"),
        };
        (client, answer)
    }

    #[tokio::test]
    async fn the_listener_keeps_serving_after_a_failed_accept() {
        let routing = RoutingFixture::empty();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("address");
        let policy = PublicInferencePolicy::new(
            true,
            Duration::from_secs(10),
            [address.to_string().parse().expect("authority")],
            [],
            vec![],
            |_| None,
        );
        let entry = InferenceEntry::new(
            routing.router.clone(),
            policy,
            Timing::test().inference_entry,
        );
        let no_descriptors = Err(std::io::Error::from_raw_os_error(libc::EMFILE));
        let incoming =
            futures_util::stream::iter([no_descriptors]).chain(TcpListenerStream::new(listener));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let serving = tokio::spawn(entry.serve(incoming, async {
            let _ = stopped.await;
        }));

        let mut client = TcpStream::connect(address).await.expect("client");
        client
            .write_all(format!("GET /v1/models HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes())
            .await
            .expect("request");
        let mut answer = String::new();
        tokio::time::timeout(Duration::from_secs(10), client.read_to_string(&mut answer))
            .await
            .expect("answer deadline")
            .expect("answer");

        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        stop.send(()).expect("still serving");
        serving.await.expect("listener stops");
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
