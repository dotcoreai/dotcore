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
use http_body::{Frame, SizeHint};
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
                let ended: CredentialEnded = Box::pin(caller.ended());
                request.extensions_mut().insert(caller);
                let response = self.inner.call(request);
                Box::pin(async move {
                    let response = response.await?;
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
        if let Poll::Ready(frame) = Pin::new(&mut this.inner).poll_frame(context) {
            this.finished = frame.is_none();
            return Poll::Ready(frame);
        }
        if this.ended.as_mut().poll(context).is_pending() {
            return Poll::Pending;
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
        self.finished || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
