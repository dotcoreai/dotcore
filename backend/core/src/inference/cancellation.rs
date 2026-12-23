//! Cancellation of probes, engine invocations and response writers.
//!
//! A request is cancelled when its client goes away, it times out, its credential ends, or its
//! serving targets are revoked. Serving-target revocation takes precedence so work tied to a
//! revoked target does not report a client cancellation instead.

use std::fmt;

use futures_util::future::{BoxFuture, Shared};
use tokio::sync::watch;

/// Cancellation reason shared by request routing and engine providers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InferenceCancellationReason {
    ClientDisconnected,

    RequestTimedOut,

    CredentialEnded,
    RouteRevoked,
}

impl fmt::Display for InferenceCancellationReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ClientDisconnected => "client cancelled the request",
            Self::RequestTimedOut => "inference request timed out",
            Self::CredentialEnded => "inference credential ended",
            Self::RouteRevoked => "serving targets were revoked",
        })
    }
}

/// Cloneable cancellation observation for probes, providers, and response writers.
#[derive(Clone)]
pub(crate) struct InferenceCancellation {
    client: watch::Receiver<Option<InferenceCancellationReason>>,
    route: watch::Receiver<Option<InferenceCancellationReason>>,
    binding: Option<watch::Receiver<Option<InferenceCancellationReason>>>,
    credential: Option<Shared<BoxFuture<'static, ()>>>,
    client_closed: bool,
    route_closed: bool,
    binding_closed: bool,
}

impl InferenceCancellation {
    pub(crate) fn new(
        client: watch::Receiver<Option<InferenceCancellationReason>>,
        route: watch::Receiver<Option<InferenceCancellationReason>>,
    ) -> Self {
        Self {
            client,
            route,
            binding: None,
            credential: None,
            client_closed: false,
            route_closed: false,
            binding_closed: false,
        }
    }

    /// Drives the same notification as the request watcher when a consumer can send or receive
    /// buffered data without yielding to the outer request task.
    pub(crate) fn with_credential(
        mut self,
        credential: Option<Shared<BoxFuture<'static, ()>>>,
    ) -> Self {
        self.credential = credential;
        self
    }
    pub(super) fn with_binding_revocation(
        mut self,
        binding: watch::Receiver<Option<InferenceCancellationReason>>,
    ) -> Self {
        self.binding = Some(binding);
        self
    }

    pub(crate) fn reason(&self) -> Option<InferenceCancellationReason> {
        // Revoking a route invalidates its admitted binding regardless of client timing.
        self.route
            .borrow()
            .as_ref()
            .copied()
            .or_else(|| {
                self.binding
                    .as_ref()
                    .and_then(|binding| binding.borrow().as_ref().copied())
            })
            .or_else(|| self.client.borrow().as_ref().copied())
    }

    pub(crate) async fn cancelled(&mut self) -> InferenceCancellationReason {
        loop {
            if let Some(reason) = self.reason() {
                return reason;
            }
            if self.client_closed
                && self.route_closed
                && (self.binding.is_none() || self.binding_closed)
            {
                std::future::pending::<()>().await;
            }
            tokio::select! {
                biased;
                () = async {
                    self.credential.as_mut().expect("credential future").await
                }, if self.credential.is_some() => {
                    self.credential = None;
                }
                result = self.client.changed(), if !self.client_closed => {
                    if result.is_err() {
                        self.client_closed = true;
                    }
                }
                result = self.route.changed(), if !self.route_closed => {
                    if result.is_err() {
                        self.route_closed = true;
                    }
                }
                result = async {
                    self.binding
                        .as_mut()
                        .expect("binding cancellation receiver")
                        .changed()
                        .await
                }, if self.binding.is_some() && !self.binding_closed => {
                    if result.is_err() {
                        self.binding_closed = true;
                    }
                }
            }
        }
    }
}

/// Signals cancellation while retaining route-revocation precedence.
#[derive(Clone)]
#[allow(
    dead_code,
    reason = "controller readiness creates a cancellable token while production cancellation wiring is router-owned"
)]
pub(crate) struct InferenceCancellationSignal {
    client: watch::Sender<Option<InferenceCancellationReason>>,
    route: watch::Sender<Option<InferenceCancellationReason>>,
}

#[allow(
    dead_code,
    reason = "used by cancellation contract tests and retained for cancellable controller probes"
)]
impl InferenceCancellationSignal {
    pub(crate) fn cancel(&self, reason: InferenceCancellationReason) {
        let sender = if reason == InferenceCancellationReason::RouteRevoked {
            &self.route
        } else {
            &self.client
        };
        sender.send_if_modified(|current| {
            if cancellation_priority(*current) >= cancellation_priority(Some(reason)) {
                return false;
            }
            *current = Some(reason);
            true
        });
    }
}

pub(crate) fn inference_cancellation() -> (InferenceCancellationSignal, InferenceCancellation) {
    let (client, client_receiver) = watch::channel(None);
    let (route, route_receiver) = watch::channel(None);
    (
        InferenceCancellationSignal { client, route },
        InferenceCancellation::new(client_receiver, route_receiver),
    )
}

fn cancellation_priority(reason: Option<InferenceCancellationReason>) -> u8 {
    match reason {
        None => 0,
        Some(InferenceCancellationReason::ClientDisconnected) => 1,
        Some(InferenceCancellationReason::RequestTimedOut) => 2,
        Some(InferenceCancellationReason::CredentialEnded) => 3,
        Some(InferenceCancellationReason::RouteRevoked) => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_keeps_route_revocation_precedence() {
        let (signal, mut cancellation) = inference_cancellation();

        assert_eq!(cancellation.reason(), None);
        signal.cancel(InferenceCancellationReason::ClientDisconnected);
        signal.cancel(InferenceCancellationReason::RouteRevoked);

        assert_eq!(
            cancellation.cancelled().await,
            InferenceCancellationReason::RouteRevoked
        );
    }
}
