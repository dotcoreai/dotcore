//! The management API's admission: which calls need a credential, and who each call comes from.
//!
//! With authentication enabled, management calls require a session or local credential, except
//! for sign-in and status. With authentication disabled, anonymous calls can manage the site,
//! but a supplied invalid credential is refused.

use http::{HeaderMap, Uri, header::AUTHORIZATION};
use tonic::Status;

use super::manager::{Caller, SignInManager};

/// The management methods anyone may call: the two the console needs before it has a session.
const PUBLIC_METHODS: [&str; 2] = [
    "/dotcore.access.v1.SessionService/GetSignInStatus",
    "/dotcore.access.v1.SessionService/SignIn",
];

const ISSUE_CODING_AGENT_CREDENTIAL: &str =
    "/dotcore.access.v1.CodingAgentCredentialService/IssueCodingAgentCredential";

/// Decides who each management call comes from, or refuses it.
#[derive(Clone)]
pub(crate) struct ManagementAdmission {
    sign_in: SignInManager,
}

impl ManagementAdmission {
    pub(crate) fn new(sign_in: SignInManager) -> Self {
        Self { sign_in }
    }

    /// Admits public methods or resolves the caller. An invalid presented credential
    /// never grants management access.
    pub(crate) fn admit(&self, uri: &Uri, headers: &HeaderMap) -> Result<Admitted, Status> {
        if PUBLIC_METHODS.contains(&uri.path()) {
            return Ok(Admitted::Public);
        }
        let local_only = uri.path() == ISSUE_CODING_AGENT_CREDENTIAL;
        let values = headers.get_all(AUTHORIZATION);
        let mut authorization = values.iter();
        let Some(value) = authorization.next() else {
            return if !local_only && self.sign_in.authentication_disabled() {
                Ok(Admitted::Caller(self.sign_in.anonymous_administrator()))
            } else {
                Err(not_signed_in())
            };
        };
        if authorization.next().is_some() {
            return Err(not_signed_in());
        }
        let caller = value
            .to_str()
            .ok()
            .and_then(bearer_token)
            .and_then(|token| self.sign_in.authenticate(token))
            .ok_or_else(not_signed_in)?;
        if local_only && !caller.is_local() {
            return Err(Status::permission_denied(
                "A local management credential is required",
            ));
        }
        Ok(Admitted::Caller(caller))
    }
}

/// An admitted management call.
pub(crate) enum Admitted {
    /// A public method, which needs no caller.
    Public,

    /// A call from this caller.
    Caller(Caller),
}

/// The bearer token in an authorization header value, if it carries one.
pub(super) fn bearer_token(authorization: &str) -> Option<&str> {
    let (scheme, token) = authorization.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

fn not_signed_in() -> Status {
    Status::unauthenticated("Sign in to manage this site")
}

#[cfg(test)]
mod tests {
    use std::{fs, net::SocketAddr, path::PathBuf, sync::Arc, time::UNIX_EPOCH};

    use dotcore_domain::{clock::VirtualClock, deployment::secret::SecretValue, timing::Timing};
    use http::HeaderValue;
    use tonic::Code;

    use super::*;
    use crate::access::sign_in::{
        LocalCredential, LocalCredentialFile, StoppedSiteAccess, manager::CallerCredential,
        write_manager_site_inputs,
    };

    const MANAGEMENT: &str = "192.0.2.10:50051";
    const SITE_SERVICE: &str = "/dotcore.site.v1.SiteService/GetSite";
    const PASSWORD: &str = "correct horse battery staple";

    #[tokio::test]
    async fn only_the_sign_in_status_and_signing_in_need_no_credential() {
        let fixture = Fixture::new(false);
        let admission = fixture.admission();

        for public in PUBLIC_METHODS {
            assert!(matches!(
                admission.admit(&uri(public), &HeaderMap::new()),
                Ok(Admitted::Public)
            ));
        }
        for refused in [SITE_SERVICE, "/no.such.Service/Method", "/"] {
            let status = refusal(&admission, &uri(refused), &HeaderMap::new());
            assert_eq!(status.code(), Code::Unauthenticated, "{refused}");
            assert_eq!(status.message(), "Sign in to manage this site");
        }
    }

    #[tokio::test]
    async fn the_local_credential_is_a_caller_and_anything_else_is_refused() {
        let fixture = Fixture::new(false);
        let admission = fixture.admission();

        let local = admission
            .admit(&uri(SITE_SERVICE), &bearer(&fixture.local_credential()))
            .expect("local credential admitted");
        assert_eq!(credential(local), CallerCredential::LocalCredential);
        for authorization in [
            "Bearer local.not-the-secret".to_owned(),
            "Bearer ".to_owned(),
            format!("Basic {}", fixture.local_credential()),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(AUTHORIZATION, authorization.parse().expect("header"));
            let status = refusal(&admission, &uri(SITE_SERVICE), &headers);
            assert_eq!(status.code(), Code::Unauthenticated, "{authorization}");
        }
    }

    #[tokio::test]
    async fn opting_out_admits_anonymous_management_but_refuses_invalid_credentials() {
        let fixture = Fixture::new(true);
        let admission = fixture.admission();

        let anonymous = admission
            .admit(&stack_uri(SITE_SERVICE), &HeaderMap::new())
            .expect("no credential admitted");
        assert_eq!(
            credential(anonymous),
            CallerCredential::AnonymousAdministrator
        );
        let local = admission
            .admit(
                &stack_uri(SITE_SERVICE),
                &bearer(&fixture.local_credential()),
            )
            .expect("local credential admitted");
        assert_eq!(credential(local), CallerCredential::LocalCredential);
        let mut duplicate = bearer(&fixture.local_credential());
        duplicate.append(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer local.invalid"),
        );
        for invalid in [
            bearer("local.invalid"),
            HeaderMap::from_iter([(AUTHORIZATION, HeaderValue::from_static(""))]),
            duplicate,
        ] {
            let wrong = refusal(&admission, &stack_uri(SITE_SERVICE), &invalid);
            assert_eq!(wrong.code(), Code::Unauthenticated);
        }
    }

    #[tokio::test]
    async fn open_management_and_status_accept_unregistered_addresses() {
        let fixture = Fixture::new(true);
        let admission = fixture.admission();
        let headers = HeaderMap::from_iter([
            (http::header::HOST, HeaderValue::from_static("lab.test")),
            (
                http::header::ORIGIN,
                HeaderValue::from_static("https://other.test"),
            ),
        ]);
        for path in [SITE_SERVICE, PUBLIC_METHODS[0]] {
            admission
                .admit(&uri(&format!("https://lab.test{path}")), &headers)
                .expect("unregistered address");
        }
    }

    struct Fixture {
        _folder: tempfile::TempDir,
        site_root: PathBuf,
        sign_in: SignInManager,
        _local: LocalCredentialFile,
    }

    impl Fixture {
        fn new(authentication_disabled: bool) -> Self {
            let folder = tempfile::tempdir().expect("folder");
            let site_root = folder.path().join("site");
            fs::create_dir(&site_root).expect("site folder");
            write_manager_site_inputs(&site_root);
            let mut access = StoppedSiteAccess::open(&site_root).expect("stopped site");
            if authentication_disabled {
                access.disable_authentication().expect("opt out");
            } else {
                access
                    .set_administrator("admin", &SecretValue::new(PASSWORD))
                    .expect("administrator");
            }
            drop(access);
            let clock = VirtualClock::starting_at(UNIX_EPOCH);
            let sign_in = SignInManager::open(&site_root, Arc::new(clock), Timing::test().sign_in)
                .expect("sign-in");
            let local = sign_in
                .publish_local_credential(vec![management()], vec![])
                .expect("local credential");
            Self {
                _folder: folder,
                site_root,
                sign_in,
                _local: local,
            }
        }

        fn admission(&self) -> ManagementAdmission {
            ManagementAdmission::new(self.sign_in.clone())
        }

        fn local_credential(&self) -> String {
            LocalCredential::read(&self.site_root)
                .expect("readable")
                .expect("published")
                .credential()
                .expose()
                .to_owned()
        }
    }

    fn management() -> SocketAddr {
        MANAGEMENT.parse().expect("management address")
    }

    fn uri(path: &str) -> Uri {
        path.parse().expect("uri")
    }

    /// A call naming the management address, as a native gRPC client does.
    fn stack_uri(path: &str) -> Uri {
        format!("http://{MANAGEMENT}{path}").parse().expect("uri")
    }

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            format!("Bearer {token}").parse().expect("header"),
        );
        headers
    }

    fn refusal(admission: &ManagementAdmission, uri: &Uri, headers: &HeaderMap) -> Status {
        match admission.admit(uri, headers) {
            Ok(_) => panic!("{uri} admitted"),
            Err(status) => status,
        }
    }

    fn credential(admitted: Admitted) -> CallerCredential {
        match admitted {
            Admitted::Caller(caller) => caller.credential().clone(),
            Admitted::Public => panic!("admitted as public"),
        }
    }
}
