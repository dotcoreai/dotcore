//! The management adapter through which the console reads its sign-in status, signs in and signs
//! out.
//!
//! Sign-in returns a session token once. The client presents it in the authorization header on
//! later calls. Refusals say what to do without revealing whether a username exists, and failures
//! leave out internal details.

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
use tonic::{
    Request, Response, Status,
    metadata::{MetadataMap, MetadataValue},
};
use tracing::warn;

use super::{
    SignInManager,
    admission::bearer_token,
    manager::{CallerCredential, SessionWriteError, SignInError, SignOutError},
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
            authentication_disabled: self.sign_in.authentication_disabled(),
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
        SignInError::AuthenticationDisabled => {
            Status::failed_precondition("Authentication is disabled for this site")
        }
        SignInError::SlowDown { retry_after } => {
            let seconds = retry_after
                .as_secs()
                .saturating_add(u64::from(retry_after.subsec_nanos() != 0))
                .max(1);
            let mut status = Status::resource_exhausted(format!(
                "Too many failed sign-ins from this address; try again in {seconds}s"
            ));
            status.metadata_mut().insert(
                "retry-after",
                seconds
                    .to_string()
                    .parse()
                    .expect("whole seconds make valid metadata"),
            );
            status
        }
        SignInError::Busy => Status::unavailable("Sign-in is busy; try again shortly"),
        SignInError::PasswordCheck(_) | SignInError::Randomness(_) | SignInError::Store(_) => {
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
            if matches!(error, SignOutError::Store(SessionWriteError::Store(_))) {
                let mut status = Status::unavailable(
                    "Signed out, but the site could not record it; the session may return after a \
                     restart until it expires",
                );
                status.metadata_mut().insert(
                    "dotcore-sign-out-persistence",
                    MetadataValue::from_static("failed"),
                );
                status
            } else {
                Status::unavailable("The site could not confirm that sign-out was recorded")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MACHINE: &str = "192.0.2.10";
    const CLIENT: &str = "198.51.100.7";

    #[test]
    fn retry_metadata_rounds_up_and_is_independent_of_the_message() {
        use std::time::Duration;

        for (duration, seconds) in [
            (Duration::from_nanos(1), "1"),
            (Duration::from_secs(1), "1"),
            (Duration::from_millis(1_001), "2"),
        ] {
            let status = sign_in_status(SignInError::SlowDown {
                retry_after: duration,
            });
            assert_eq!(status.code(), tonic::Code::ResourceExhausted);
            assert_eq!(
                status
                    .metadata()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok()),
                Some(seconds)
            );
        }
        assert!(
            !sign_in_status(SignInError::Busy)
                .metadata()
                .contains_key("retry-after")
        );
    }

    #[tokio::test]
    async fn only_confirmed_sign_out_storage_failures_carry_the_restart_warning() {
        use super::super::store::AccessStoreError;

        let error = AccessStoreError::NotOwnerOnly {
            path: "private-path".into(),
        };
        let failed = sign_out_status(SignOutError::Store(SessionWriteError::Store(error)));
        assert_eq!(failed.code(), tonic::Code::Unavailable);
        assert_eq!(
            failed
                .metadata()
                .get("dotcore-sign-out-persistence")
                .and_then(|value| value.to_str().ok()),
            Some("failed")
        );
        assert!(!failed.message().contains("private-path"));

        let task = tokio::spawn(std::future::pending::<()>());
        task.abort();
        let interrupted = sign_out_status(SignOutError::Store(SessionWriteError::Interrupted(
            task.await.expect_err("cancelled"),
        )));
        assert_eq!(interrupted.code(), tonic::Code::Unavailable);
        assert!(
            !interrupted
                .metadata()
                .contains_key("dotcore-sign-out-persistence")
        );
    }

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
