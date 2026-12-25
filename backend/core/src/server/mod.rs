//! Transport-only gRPC-Web and inference HTTP server assembly and lifecycle.
//!
//! Protocol bindings are generated from root `proto/` schemas by `dotcore-proto`.

mod address;
mod cors;
mod inference;
mod lifecycle;
mod management;
mod management_connection;
pub mod private;
mod share;

use std::{future::Future, io, pin::Pin};

use dotcore_domain::timing::Timing;
use http::HeaderValue;
use tracing::{Instrument, error, field, info, info_span};

use crate::{access::ManagementAdmission, router::InferenceRouter};
pub(crate) use address::BoundTransports;
pub use address::ServerAddresses;
pub(crate) use inference::check_hold_bounds;
pub(crate) use share::{ShareConnection, ShareListener};

pub struct Server {
    management: Pin<Box<dyn Future<Output = ServerResult<()>> + Send>>,
    inference: Pin<Box<dyn Future<Output = ServerResult<()>> + Send>>,
    private: Pin<Box<dyn Future<Output = ServerResult<()>> + Send>>,
    private_address: Option<std::net::SocketAddr>,
    shutdown: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Server {
    /// Prepares opaque transport routes and listeners without product capability work. The
    /// public listeners serve `public`, which the bound transports and the services must both
    /// have or both lack, within the deadlines and limits of `timing`.
    pub(crate) async fn prepare<F>(
        transports: BoundTransports,
        public: Option<PublicServices>,
        private: Option<private::PrivateListener>,
        timing: &Timing,
        shutdown: F,
    ) -> ServerResult<Self>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let BoundTransports {
            public: listeners, ..
        } = transports;
        let (sender, receiver) = tokio::sync::watch::channel(false);
        let (management, inference) = match (listeners, public) {
            (Some(listeners), Some(public)) => (
                management::prepare(
                    listeners.management,
                    public.allowed_origins,
                    public.admission,
                    public.routes,
                    timing.management_entry,
                    lifecycle::wait(receiver.clone()),
                ),
                inference::prepare(
                    listeners.inference,
                    public.router,
                    public.inference_policy,
                    timing.inference_entry,
                    lifecycle::wait(receiver.clone()),
                ),
            ),
            (None, None) => (
                idle_until_shutdown(receiver.clone()),
                idle_until_shutdown(receiver.clone()),
            ),
            _ => return Err(ServerError::InconsistentTransports),
        };
        let (private, private_address) = match private {
            Some(listener) => {
                let prepared =
                    private::prepare(listener, lifecycle::wait(receiver.clone())).await?;
                let address = prepared.address;
                (
                    Box::pin(prepared.serve())
                        as Pin<Box<dyn Future<Output = ServerResult<()>> + Send>>,
                    Some(address),
                )
            }
            None => (
                Box::pin(std::future::pending())
                    as Pin<Box<dyn Future<Output = ServerResult<()>> + Send>>,
                None,
            ),
        };
        let shutdown = Box::pin(async move {
            shutdown.await;
            info!(
                event_kind = "server_shutdown_requested",
                "backend server shutdown requested"
            );
            let _ = sender.send(true);
        });
        Ok(Self {
            management,
            inference,
            private,
            private_address,
            shutdown,
        })
    }

    pub(crate) fn private_address(&self) -> Option<std::net::SocketAddr> {
        self.private_address
    }

    pub(crate) async fn serve(self) -> ServerResult<()> {
        let span = info_span!(
            "backend_dispatch",
            operation = "backend_dispatch",
            outcome = field::Empty,
            error_kind = field::Empty,
        );
        let result = lifecycle::serve_transports(self)
            .instrument(span.clone())
            .await;
        span.record("outcome", if result.is_ok() { "success" } else { "failed" });
        match &result {
            Ok(()) => info!(
                event_kind = "server_shutdown_completed",
                "backend server transports stopped"
            ),
            Err(error) => {
                error!(event_kind = "server_shutdown_failed", error = %error, "backend server transport lifecycle failed")
            }
        }
        result
    }
}

/// What the site manager's public listeners serve: the management routes behind their admission,
/// with the browser origins allowed to call them, and the inference router and its admission policy.
pub(crate) struct PublicServices {
    pub(crate) allowed_origins: Vec<HeaderValue>,
    pub(crate) admission: ManagementAdmission,
    pub(crate) routes: tonic::service::Routes,
    pub(crate) router: InferenceRouter,
    pub(crate) inference_policy: crate::router::http::PublicInferencePolicy,
}

/// A transport that serves nothing and ends with the server shutdown.
fn idle_until_shutdown(
    receiver: tokio::sync::watch::Receiver<bool>,
) -> Pin<Box<dyn Future<Output = ServerResult<()>> + Send>> {
    Box::pin(async move {
        lifecycle::wait(receiver).await;
        Ok(())
    })
}

/// Typed server boundary failures.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error(transparent)]
    Listener(#[from] ListenerError),

    #[error("backend HTTP listener failed")]
    Management(#[source] anyhow::Error),

    #[error(transparent)]
    Router(#[from] crate::router::http::ConnectionError),

    #[error("backend private listener failed")]
    Private(#[source] anyhow::Error),

    #[error("the public listeners and their services must be supplied together")]
    InconsistentTransports,
}

/// Errors while binding the backend-owned development listeners.
#[derive(Debug, thiserror::Error)]
pub enum ListenerError {
    #[error("failed to bind development backend to configured address {address:?}")]
    Backend {
        address: std::net::SocketAddr,
        #[source]
        source: io::Error,
    },

    #[error("failed to bind inference router to configured address {address:?}")]
    Inference {
        address: std::net::SocketAddr,
        #[source]
        source: io::Error,
    },

    #[error("failed to inspect bound inference router listener")]
    InferenceAddress(#[source] io::Error),

    #[error("failed to inspect bound backend listener")]
    ManagementAddress(#[source] io::Error),

    #[error("failed to bind private backend to configured address {address:?}")]
    Private {
        address: std::net::SocketAddr,
        #[source]
        source: io::Error,
    },

    #[error("failed to inspect bound private backend listener")]
    PrivateAddress(#[source] io::Error),
}

/// Result type owned by server transport dispatch.
pub type ServerResult<T> = Result<T, ServerError>;

pub(crate) async fn bind(
    management_address: std::net::SocketAddr,
    inference_address: std::net::SocketAddr,
) -> ServerResult<BoundTransports> {
    Ok(address::bind(management_address, inference_address).await?)
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use dotcore_domain::timing::Timing;

    #[tokio::test]
    async fn public_listeners_without_their_services_are_rejected() {
        let loopback: std::net::SocketAddr = "127.0.0.1:0".parse().expect("loopback address");
        let transports = super::bind(loopback, loopback)
            .await
            .expect("bound listeners");

        let result = super::Server::prepare(
            transports,
            None,
            None,
            &Timing::test(),
            std::future::pending::<()>(),
        )
        .await;

        assert!(matches!(
            result,
            Err(super::ServerError::InconsistentTransports)
        ));
    }

    #[test]
    fn process_fatal_backend_listener_error_includes_its_cause() {
        let error = super::ServerError::Management(anyhow!("fixture bind failure"));

        assert_eq!(error.to_string(), "backend HTTP listener failed");
        assert_eq!(
            format!("{:#}", anyhow::Error::from(error)),
            "backend HTTP listener failed: fixture bind failure"
        );
    }

    #[test]
    fn listener_errors_render_their_context_and_cause_once() {
        let error = super::ListenerError::Backend {
            address: "127.0.0.1:50051".parse().expect("listener address"),
            source: std::io::Error::other("injected bind failure"),
        };

        assert_eq!(
            format!("{:#}", anyhow::Error::from(error)),
            "failed to bind development backend to configured address 127.0.0.1:50051: injected bind failure"
        );
    }
}
