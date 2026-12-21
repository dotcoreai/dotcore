//! Management transport assembly: native gRPC and gRPC-Web, each call admitted before any
//! service sees it.
//!
//! A refused call gets its gRPC status from inside the gRPC-Web and CORS layers, so browsers can
//! read it. An admitted call carries its caller to the services, and a response stream ends,
//! refused as unauthenticated, once the caller's credential ends.

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_util::future::BoxFuture;
use http::HeaderValue;
use http_body::{Body as _, Frame};
use tonic::{
    Status,
    body::Body,
    transport::{Server, server::TcpIncoming},
};
use tonic_web::GrpcWebLayer;
use tower::{Layer, Service};
use tracing::{Instrument, field, info_span};

use super::{ServerError, ServerResult, cors};
use crate::access::{Admitted, ManagementAdmission};

const SIGN_OUT: &str = "/dotcore.access.v1.SessionService/SignOut";

pub(super) fn prepare<F>(
    listener: tokio::net::TcpListener,
    allowed_origins: Vec<HeaderValue>,
    admission: ManagementAdmission,
    routes: tonic::service::Routes,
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
        .layer(tower::util::option_layer(cors))
        .layer(GrpcWebLayer::new())
        .layer(AdmissionLayer { admission })
        .add_routes(routes);
    Box::pin(async move {
        let result = server
            .serve_with_incoming_shutdown(incoming(listener), shutdown)
            .instrument(span.clone())
            .await;
        span.record("outcome", if result.is_ok() { "stopped" } else { "failed" });
        result.map_err(|error| ServerError::Management(anyhow::Error::new(error)))
    })
}

// The server ignores its own TCP options for a supplied listener, so its sockets set no delay
// here: with the delay on, a gRPC-Web response's trailer waits for the client's delayed
// acknowledgment of the body.
fn incoming(listener: tokio::net::TcpListener) -> TcpIncoming {
    TcpIncoming::from(listener).with_nodelay(Some(true))
}

/// Admits every management call before routing, so an unknown path is refused like any other.
#[derive(Clone)]
struct AdmissionLayer {
    admission: ManagementAdmission,
}

impl<S> Layer<S> for AdmissionLayer {
    type Service = AdmittedRoutes<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AdmittedRoutes {
            admission: self.admission.clone(),
            inner,
        }
    }
}

/// The management routes behind [`AdmissionLayer`].
#[derive(Clone)]
struct AdmittedRoutes<S> {
    admission: ManagementAdmission,
    inner: S,
}

impl<S, B> Service<http::Request<B>> for AdmittedRoutes<S>
where
    S: Service<http::Request<B>, Response = http::Response<Body>>,
    S::Error: Send + 'static,
    S::Future: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, mut request: http::Request<B>) -> Self::Future {
        let admitted = self.admission.admit(request.uri(), request.headers());
        match admitted {
            Err(status) => Box::pin(std::future::ready(Ok(status.into_http()))),
            Ok(Admitted::Public) => Box::pin(self.inner.call(request)),
            Ok(Admitted::Caller(caller)) => {
                let sign_out = request.uri().path() == SIGN_OUT;
                let ended: CredentialEnded = Box::pin(caller.ended());
                request.extensions_mut().insert(caller);
                let response = self.inner.call(request);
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

    impl EndsWithCredential {
        async fn next_frame(&mut self) -> Option<Result<Frame<Bytes>, Status>> {
            std::future::poll_fn(|context| {
                http_body::Body::poll_frame(Pin::new(&mut *self), context)
            })
            .await
        }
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
