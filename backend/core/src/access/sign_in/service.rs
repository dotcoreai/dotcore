//! The management adapter through which the console reads its sign-in status, signs in and signs
//! out.
//!
//! The session travels in the authorization header, never in a message. A refusal carries a
//! fixed, actionable message that never says whether a username exists; a failure carries a fixed
//! one, so no internal detail reaches a client.

use std::net::{IpAddr, Ipv6Addr};

use dotcore_domain::deployment::secret::SecretValue;
use dotcore_proto::{
    dotcore::access::v1::{
        GetSignInStatusRequest, GetSignInStatusResponse, SignInRequest, SignInResponse,
        SignOutRequest, SignOutResponse,
        session_service_server::{SessionService as SessionServiceContract, SessionServiceServer},
    },
    timestamp::timestamp_from,
};
use tonic::{Request, Response, Status, metadata::MetadataMap};
use tracing::warn;

use super::{
    CallerCredential, SignInManager,
    admission::bearer_token,
    manager::{SignInError, SignOutError},
};

/// Management API adapter for signing in.
#[derive(Clone)]
pub(crate) struct SessionService {
    sign_in: SignInManager,
}

impl SessionService {
    pub(crate) fn new(sign_in: SignInManager) -> Self {
        Self { sign_in }
    }

    /// Wraps the service for route assembly.
    pub(crate) fn into_server(self) -> SessionServiceServer<Self> {
        SessionServiceServer::new(self)
    }
}

#[tonic::async_trait]
impl SessionServiceContract for SessionService {
    async fn get_sign_in_status(
        &self,
        request: Request<GetSignInStatusRequest>,
    ) -> Result<Response<GetSignInStatusResponse>, Status> {
        let signed_in = presented_token(request.metadata())
            .and_then(|token| self.sign_in.authenticate(token))
            .is_some_and(|caller| matches!(caller.credential(), CallerCredential::Session { .. }));
        Ok(Response::new(GetSignInStatusResponse {
            signed_in,
            development_no_auth: self.sign_in.development_no_auth().is_some(),
            administrator_missing: !self.sign_in.has_administrator(),
        }))
    }

    async fn sign_in(
        &self,
        request: Request<SignInRequest>,
    ) -> Result<Response<SignInResponse>, Status> {
        let source = source_address(&request);
        let SignInRequest { username, password } = request.into_inner();
        let session = self
            .sign_in
            .sign_in(&username, SecretValue::new(password), source)
            .await
            .map_err(sign_in_status)?;
        Ok(Response::new(SignInResponse {
            session_token: session.token.expose().to_owned(),
            expires_at: Some(timestamp_from(session.expires_at)),
        }))
    }

    async fn sign_out(
        &self,
        request: Request<SignOutRequest>,
    ) -> Result<Response<SignOutResponse>, Status> {
        let token = presented_token(request.metadata())
            .ok_or_else(|| Status::unauthenticated("Sign in first"))?;
        self.sign_in
            .sign_out(token)
            .await
            .map(|()| Response::new(SignOutResponse {}))
            .map_err(sign_out_status)
    }
}

fn presented_token(metadata: &MetadataMap) -> Option<&str> {
    metadata
        .get(http::header::AUTHORIZATION.as_str())
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_token)
}

/// The address a sign-in is counted against. Only slows down failures, never grants anything.
fn source_address<T>(request: &Request<T>) -> IpAddr {
    let forwarded = request
        .metadata()
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok());
    counted_source(
        request.remote_addr().map(|address| address.ip()),
        request.local_addr().map(|address| address.ip()),
        forwarded,
    )
}

/// The connecting `peer`, or, for a connection from this machine, the client the ingress
/// `forwarded` for. A connection is from this machine over loopback, or when it comes from the
/// very `local` address it reached.
fn counted_source(peer: Option<IpAddr>, local: Option<IpAddr>, forwarded: Option<&str>) -> IpAddr {
    let Some(peer) = peer else {
        return IpAddr::V6(Ipv6Addr::UNSPECIFIED);
    };
    if !peer.is_loopback() && local != Some(peer) {
        return peer;
    }
    // The ingress runs on the site's machine, over loopback when packaged and over the machine's
    // address in the development stack. It replaces whatever the client sent with the client's
    // own address, which comes last either way. Another process on the machine can forge it, which
    // at worst slows down sign-ins from the address it names.
    forwarded
        .and_then(|forwarded| forwarded.rsplit(',').next())
        .and_then(|last| last.trim().parse().ok())
        .unwrap_or(peer)
}

fn sign_in_status(error: SignInError) -> Status {
    match error {
        SignInError::WrongCredentials => Status::unauthenticated("Wrong username or password"),
        SignInError::AdministratorMissing => Status::failed_precondition(
            "This site has no administrator yet; create one on the site's machine",
        ),
        SignInError::SlowDown { retry_after } => Status::resource_exhausted(format!(
            "Too many failed sign-ins from this address; try again in {}s",
            retry_after.as_secs().max(1)
        )),
        SignInError::Busy => Status::unavailable("Sign-in is busy; try again shortly"),
        SignInError::Randomness(_) | SignInError::Store(_) => {
            warn!(
                event_kind = "sign_in_failed",
                error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
                "sign-in failed",
            );
            Status::internal("Sign-in failed; try again")
        }
    }
}

fn sign_out_status(error: SignOutError) -> Status {
    match error {
        SignOutError::NotSignedIn => Status::unauthenticated("The session already ended"),
        SignOutError::NotASession => {
            Status::failed_precondition("Only a console session can sign out")
        }
        SignOutError::Store(_) => {
            warn!(
                event_kind = "sign_out_unwritten",
                error = %dotcore_domain::diagnostic::diagnostic_chain(&error),
                "sign-out could not be written",
            );
            Status::unavailable(
                "Signed out, but the site could not record it; the session may return after a \
                 restart until it expires",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MACHINE: &str = "192.0.2.10";
    const CLIENT: &str = "198.51.100.7";

    #[test]
    fn the_forwarded_client_counts_only_on_a_connection_from_this_machine() {
        let address = |text: &str| text.parse::<IpAddr>().expect("address");
        let loopback = address("127.0.0.1");

        assert_eq!(
            counted_source(
                Some(loopback),
                Some(loopback),
                Some("203.0.113.9, 198.51.100.7")
            ),
            address(CLIENT),
            "the packaged ingress reaches the site over loopback"
        );
        assert_eq!(
            counted_source(Some(address(MACHINE)), Some(address(MACHINE)), Some(CLIENT)),
            address(CLIENT),
            "the development ingress reaches the site over the machine's address"
        );
        assert_eq!(
            counted_source(
                Some(address(CLIENT)),
                Some(address(MACHINE)),
                Some("203.0.113.9")
            ),
            address(CLIENT),
            "another machine can't choose its address"
        );
        assert_eq!(
            counted_source(Some(loopback), Some(loopback), Some("not an address")),
            loopback
        );
        assert_eq!(
            counted_source(Some(loopback), Some(loopback), None),
            loopback
        );
    }
}
