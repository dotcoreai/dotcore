//! Management transport assembly: native gRPC and gRPC-Web, each call admitted before any
//! service sees it.
//!
//! A refused call gets its gRPC status from inside the gRPC-Web and CORS layers, so browsers can
//! read it. An admitted call carries its caller to the services, and a response stream ends,
//! refused as unauthenticated, once the caller's credential ends. A call anyone may make, such as a
//! sign-in, reaches its service only once its whole message arrived, within a small size, a
//! deadline and a limit on how many may still be arriving, so stalled ones never pile up.

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use dotcore_domain::{
    listener::{UnprovenCallers, UnprovenPlace},
    real_time,
    timing::ManagementEntryTiming,
};
use futures_util::future::BoxFuture;
use http::HeaderValue;
use http_body::{Body as _, Frame, SizeHint};
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use tonic::{Status, body::Body, transport::Server};
use tonic_web::GrpcWebLayer;
use tower::{Layer, Service};
use tracing::{Instrument, field, info_span};

use super::{
    ServerError, ServerResult, cors,
    management_connection::{CallInProgress, ManagementConnectionInfo, connections},
};
use crate::access::{Admitted, ManagementAdmission};

/// Largest message of a call anyone may make, well above a sign-in with the longest password.
const MAX_PUBLIC_MESSAGE_BYTES: usize = 32 * 1024;

const SIGN_OUT: &str = "/dotcore.access.v1.SessionService/SignOut";

pub(super) fn prepare<F>(
    listener: tokio::net::TcpListener,
    allowed_origins: Vec<HeaderValue>,
    admission: ManagementAdmission,
    routes: tonic::service::Routes,
    timing: ManagementEntryTiming,
    shutdown: F,
) -> Pin<Box<dyn Future<Output = ServerResult<()>> + Send>>
where
    F: Future<Output = ()> + Send + 'static,
{
    let span = info_span!(
        "backend_listener",
        operation = "backend_listener",
        transport = "grpc_web",
        outcome = field::Empty
    );
    let cors = (!allowed_origins.is_empty()).then(|| cors::for_origins(allowed_origins));
    let server = Server::builder()
        .accept_http1(true)
        .http2_keepalive_interval(Some(timing.keepalive_interval))
        .http2_keepalive_timeout(Some(timing.keepalive_timeout))
        .layer(tower::util::option_layer(cors))
        .layer(GrpcWebLayer::new())
        .layer(AdmissionLayer {
            admission,
            public_calls: PublicCalls {
                arriving: UnprovenCallers::new(timing.public_calls),
                deadline: timing.public_call_deadline,
            },
        })
        .add_routes(routes);
    Box::pin(async move {
        let result = server
            .serve_with_incoming_shutdown(connections(listener, &timing), shutdown)
            .instrument(span.clone())
            .await;
        span.record("outcome", if result.is_ok() { "stopped" } else { "failed" });
        result.map_err(|error| ServerError::Management(anyhow::Error::new(error)))
    })
}

/// Admits every management call before routing, so an unknown path is refused like any other.
#[derive(Clone)]
struct AdmissionLayer {
    admission: ManagementAdmission,
    public_calls: PublicCalls,
}

impl<S> Layer<S> for AdmissionLayer {
    type Service = AdmittedRoutes<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AdmittedRoutes {
            admission: self.admission.clone(),
            public_calls: self.public_calls.clone(),
            inner,
        }
    }
}

/// The management routes behind [`AdmissionLayer`].
#[derive(Clone)]
struct AdmittedRoutes<S> {
    admission: ManagementAdmission,
    public_calls: PublicCalls,
    inner: S,
}

impl<S> Service<http::Request<Body>> for AdmittedRoutes<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>> + Clone + Send + 'static,
    S::Error: Send + 'static,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, mut request: http::Request<Body>) -> Self::Future {
        let connection = request
            .extensions_mut()
            .remove::<ManagementConnectionInfo>();
        if let Some(connection) = &connection {
            request.extensions_mut().insert(connection.addresses());
        }
        let begin_call = move || {
            connection
                .as_ref()
                .map(ManagementConnectionInfo::begin_call)
        };
        // Even a refused request restarts the idle time, so a client reusing the connection never
        // meets one about to close.
        let call = begin_call();

        let admitted = self.admission.admit(request.uri(), request.headers());
        match admitted {
            Err(status) => Box::pin(std::future::ready(Ok(status.into_http()))),
            Ok(Admitted::Public) => {
                drop(call);
                let place = self.public_calls.arriving.claim(None);
                let deadline = self.public_calls.deadline;
                // The service that was polled ready takes the call.
                let unpolled = self.inner.clone();
                let mut inner = std::mem::replace(&mut self.inner, unpolled);
                Box::pin(async move {
                    match receive_public_message(request, place, deadline).await {
                        Ok(request) => during_call(begin_call(), inner.call(request)).await,
                        Err(status) => Ok(status.into_http()),
                    }
                })
            }
            Ok(Admitted::Caller(caller)) => {
                let sign_out = request.uri().path() == SIGN_OUT;
                let ended: CredentialEnded = Box::pin(caller.ended());
                request.extensions_mut().insert(caller);
                let response = during_call(call, self.inner.call(request));
                // Sign-out is authenticated but its response must survive the revocation it causes.
                if sign_out {
                    return Box::pin(response);
                }
                Box::pin(async move {
                    let response = response.await?;
                    if response.body().is_end_stream() {
                        return Ok(response);
                    }
                    Ok(response.map(|body| Body::new(EndsWithCredential::new(body, ended))))
                })
            }
        }
    }
}

/// The calls anyone may make whose message is still arriving, and how long it may take.
#[derive(Clone)]
struct PublicCalls {
    arriving: UnprovenCallers,
    deadline: Duration,
}

/// Reads the whole message of a call anyone may make, or says why it can't be served. The call
/// gives up its `place` once it arrived.
async fn receive_public_message(
    request: http::Request<Body>,
    place: UnprovenPlace,
    deadline: Duration,
) -> Result<http::Request<Body>, Status> {
    let (head, body) = request.into_parts();
    let message = real_time::bound(
        deadline,
        Limited::new(body, MAX_PUBLIC_MESSAGE_BYTES).collect(),
    );
    let message = tokio::select! {
        // A message that arrived goes first, even if its place was just taken.
        biased;
        message = message => message,
        () = place.replaced() => {
            return Err(Status::unavailable("Sign-in is busy; try again shortly"));
        }
    };
    match message {
        Ok(Ok(message)) => Ok(http::Request::from_parts(head, Body::new(message))),
        Ok(Err(error)) if error.is::<LengthLimitError>() => {
            Err(Status::resource_exhausted("The request is too large"))
        }
        Ok(Err(_)) => Err(Status::cancelled(
            "The request ended before it was complete",
        )),
        Err(_) => Err(Status::deadline_exceeded(
            "The request did not arrive in time",
        )),
    }
}

/// Runs an admitted call to the end of its response, keeping its connection open meanwhile.
async fn during_call<E>(
    call: Option<CallInProgress>,
    response: impl Future<Output = Result<http::Response<Body>, E>>,
) -> Result<http::Response<Body>, E> {
    let response = response.await?;
    if response.body().is_end_stream() {
        return Ok(response);
    }
    Ok(response.map(|inner| Body::new(DuringCall { inner, _call: call })))
}

/// A response body whose connection stays open until it was sent.
struct DuringCall {
    inner: Body,
    _call: Option<CallInProgress>,
}

impl http_body::Body for DuringCall {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.inner).poll_frame(context)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

type CredentialEnded = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A response body that ends with an unauthenticated status once the caller's credential ends,
/// unless it finished first.
struct EndsWithCredential {
    inner: Body,
    ended: CredentialEnded,
    finished: bool,
}

impl EndsWithCredential {
    fn new(inner: Body, ended: CredentialEnded) -> Self {
        Self {
            inner,
            ended,
            finished: false,
        }
    }

    #[cfg(test)]
    async fn next_frame(&mut self) -> Option<Result<Frame<Bytes>, Status>> {
        std::future::poll_fn(|context| http_body::Body::poll_frame(Pin::new(&mut *self), context))
            .await
    }
}

impl http_body::Body for EndsWithCredential {
    type Data = Bytes;
    type Error = Status;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        if this.ended.as_mut().poll(context).is_pending() {
            let frame = Pin::new(&mut this.inner).poll_frame(context);
            // Revocation can arrive while the service is preparing a frame.
            if frame.is_pending() || this.ended.as_mut().poll(context).is_pending() {
                if let Poll::Ready(frame) = &frame {
                    this.finished = !matches!(frame, Some(Ok(frame)) if frame.is_data());
                }
                return frame;
            }
        }
        this.finished = true;
        // Dropping the body ends the service's stream; the trailers tell the client why.
        this.inner = Body::empty();
        let mut trailers = http::HeaderMap::new();
        let ended = Status::unauthenticated("The session ended; sign in again");
        Poll::Ready(Some(
            ended
                .add_header(&mut trailers)
                .map(|()| Frame::trailers(trailers)),
        ))
    }

    fn is_end_stream(&self) -> bool {
        self.finished
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use dotcore_domain::clock::{Clock, VirtualClock};
    use tokio_util::sync::CancellationToken;
    use tonic::Code;

    use super::*;

    #[tokio::test]
    async fn credential_termination_takes_priority_over_ready_stream_data() {
        let revoked = CancellationToken::new();
        let clock = VirtualClock::starting_at(UNIX_EPOCH);
        let idle = Duration::from_secs(1);
        let revoked_ended = Box::pin(revoked.clone().cancelled_owned());
        let expired_ended = clock.sleep(idle);

        let mut revoked_body = ready_body(revoked_ended);
        let mut expired_body = ready_body(expired_ended);
        assert_first_frame(&mut revoked_body).await;
        assert_first_frame(&mut expired_body).await;

        revoked.cancel();
        clock.advance(idle);

        for mut body in [revoked_body, expired_body] {
            let trailers = body
                .next_frame()
                .await
                .expect("termination frame")
                .expect("status trailers")
                .into_trailers()
                .expect("no more data after the credential ends");
            let status = Status::from_header_map(&trailers).expect("gRPC status");
            assert_eq!(status.code(), Code::Unauthenticated);
            assert_eq!(status.message(), "The session ended; sign in again");
            assert!(body.next_frame().await.is_none());
        }
    }

    fn ready_body(ended: CredentialEnded) -> EndsWithCredential {
        let body = Body::new(ReadyFrames([b"first", b"ready"].into_iter()));
        EndsWithCredential::new(body, ended)
    }

    async fn assert_first_frame(body: &mut EndsWithCredential) {
        let data = body.next_frame().await.expect("frame").expect("data frame");
        assert_eq!(data.into_data().expect("data"), "first");
    }

    struct ReadyFrames(std::array::IntoIter<&'static [u8; 5], 2>);

    impl http_body::Body for ReadyFrames {
        type Data = Bytes;
        type Error = Status;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
            Poll::Ready(
                self.0
                    .next()
                    .map(|data| Ok(Frame::data(Bytes::from_static(data)))),
            )
        }
    }
}
