//! Listener binding and bound-address inspection.
//!
//! Reserves the sockets needed by the server before it starts serving. Reports the actual bound
//! addresses and which addresses a local client can use to reach management.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use socket2::SockRef;
use tokio::net::TcpListener;
use tracing::{Instrument, error, field, info, info_span};

use super::ListenerError;

/// Actual addresses assigned to the backend transports; a listener the backend does not serve has
/// no address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerAddresses {
    pub management: Option<SocketAddr>,
    pub inference: Option<SocketAddr>,
    pub private: Option<SocketAddr>,
}

/// Exact open listeners reserved for one prepared backend.
pub(crate) struct BoundTransports {
    pub(super) public: Option<PublicListeners>,
    addresses: ServerAddresses,
}

/// The manager's management and inference listeners, bound together.
pub(super) struct PublicListeners {
    pub(super) management: TcpListener,
    pub(super) inference: TcpListener,
}

impl BoundTransports {
    /// Reserves no public listener, for a node that serves only its private channel.
    pub(crate) fn private_only() -> Self {
        Self {
            public: None,
            addresses: ServerAddresses {
                management: None,
                inference: None,
                private: None,
            },
        }
    }

    pub(crate) fn addresses(&self) -> ServerAddresses {
        self.addresses
    }

    /// Lists the destinations a client on this machine can use to reach management.
    pub(crate) fn local_management_addresses(&self) -> Result<Vec<SocketAddr>, ListenerError> {
        let Some(listeners) = &self.public else {
            return Ok(Vec::new());
        };
        local_client_addresses(&listeners.management).map_err(ListenerError::ManagementAddress)
    }

    /// Lists the destinations a client on this machine can use to reach direct inference.
    pub(crate) fn local_inference_addresses(&self) -> Result<Vec<SocketAddr>, ListenerError> {
        let Some(listeners) = &self.public else {
            return Ok(Vec::new());
        };
        local_client_addresses(&listeners.inference).map_err(ListenerError::InferenceAddress)
    }
}

/// Binds the manager's management and inference listeners.
pub(crate) async fn bind(
    management_address: SocketAddr,
    inference_address: SocketAddr,
) -> Result<BoundTransports, ListenerError> {
    let management = bind_listener(management_address, false).await?;
    let inference = bind_listener(inference_address, true).await?;
    let addresses = ServerAddresses {
        management: Some(
            management
                .local_addr()
                .map_err(ListenerError::ManagementAddress)?,
        ),
        inference: Some(
            inference
                .local_addr()
                .map_err(ListenerError::InferenceAddress)?,
        ),
        private: None,
    };
    info!(event_kind = "server_listeners_bound", management_address = ?addresses.management, inference_address = ?addresses.inference, "backend listeners bound");
    Ok(BoundTransports {
        public: Some(PublicListeners {
            management,
            inference,
        }),
        addresses,
    })
}

fn local_client_addresses(listener: &TcpListener) -> io::Result<Vec<SocketAddr>> {
    let address = listener.local_addr()?;
    let port = address.port();

    Ok(match address.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => vec![(Ipv4Addr::LOCALHOST, port).into()],
        IpAddr::V6(ip) if ip.is_unspecified() => {
            let mut addresses = vec![(Ipv6Addr::LOCALHOST, port).into()];
            if !SockRef::from(listener).only_v6()? {
                addresses.push((Ipv4Addr::LOCALHOST, port).into());
            }
            addresses
        }
        _ => vec![address],
    })
}

async fn bind_listener(address: SocketAddr, inference: bool) -> Result<TcpListener, ListenerError> {
    let operation = if inference {
        "inference_listener_bind"
    } else {
        "backend_listener_bind"
    };
    let span = info_span!("listener_bind", operation, %address, outcome = field::Empty);
    let result = TcpListener::bind(address).instrument(span.clone()).await;
    span.record("outcome", if result.is_ok() { "success" } else { "failed" });
    if let Err(source) = &result {
        error!(event_kind = "server_listener_bind_failed", operation, address = %address, error = %source, "backend listener bind failed");
    } else {
        info!(event_kind = "server_listener_bound", operation, address = %address, "backend listener bound");
    }
    result.map_err(|source| {
        if inference {
            ListenerError::Inference { address, source }
        } else {
            ListenerError::Backend { address, source }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_local_credential_uses_only_ipv6_for_an_ipv6_only_wildcard() {
        let listener = ipv6_listener(Ipv6Addr::UNSPECIFIED, true);
        let port = listener.local_addr().expect("bound address").port();

        assert_eq!(
            local_client_addresses(&listener).expect("local addresses"),
            [SocketAddr::from((Ipv6Addr::LOCALHOST, port))]
        );
    }

    #[tokio::test]
    async fn the_local_credential_uses_both_families_for_a_dual_stack_wildcard() {
        let listener = ipv6_listener(Ipv6Addr::UNSPECIFIED, false);
        let port = listener.local_addr().expect("bound address").port();

        assert_eq!(
            local_client_addresses(&listener).expect("local addresses"),
            [
                SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
                SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            ]
        );
    }

    #[tokio::test]
    async fn the_local_credential_uses_ipv4_for_an_ipv4_wildcard() {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .expect("bind IPv4 wildcard");
        let port = listener.local_addr().expect("bound address").port();

        assert_eq!(
            local_client_addresses(&listener).expect("local addresses"),
            [SocketAddr::from((Ipv4Addr::LOCALHOST, port))]
        );
    }

    #[tokio::test]
    async fn the_local_credential_keeps_an_explicit_bind_address() {
        let listener = ipv6_listener(Ipv6Addr::LOCALHOST, false);
        let address = listener.local_addr().expect("bound address");

        assert_eq!(
            local_client_addresses(&listener).expect("local addresses"),
            [address]
        );
    }

    fn ipv6_listener(ip: Ipv6Addr, only_v6: bool) -> TcpListener {
        use socket2::{Domain, Socket, Type};

        let socket = Socket::new(Domain::IPV6, Type::STREAM, None).expect("create IPv6 socket");
        socket.set_only_v6(only_v6).expect("set IPv6-only mode");
        socket
            .set_nonblocking(true)
            .expect("make socket nonblocking");
        let address = SocketAddr::from((ip, 0));
        socket.bind(&address.into()).expect("bind IPv6 address");
        socket.listen(1).expect("listen on IPv6 address");
        TcpListener::from_std(socket.into()).expect("register IPv6 listener")
    }
}
