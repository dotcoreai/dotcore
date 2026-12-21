//! The management API's admission: which calls need a credential, and who each call comes from.
//!
//! Every management method needs a console session or the local credential, except reading the
//! sign-in status and signing in, so a method nobody classified is refused. A site without an
//! administrator refuses everything else, whatever the credential. A caller's address never
//! grants anything. In the development no-auth mode a call with no credential is the
//! administrator, a wrong credential is still refused, and a call must name one of the
//! development stack's own addresses, so a web page elsewhere can't reach the site through a
//! browser.

use std::{net::SocketAddr, sync::Arc};

use http::{
    HeaderMap, HeaderValue, Uri,
    header::{AUTHORIZATION, HOST, ORIGIN},
};
use tonic::Status;

use super::{Caller, SignInManager};

/// The management methods anyone may call: the two the console needs before it has a session.
pub(crate) const PUBLIC_METHODS: [&str; 2] = [
    "/dotcore.access.v1.SessionService/GetSignInStatus",
    "/dotcore.access.v1.SessionService/SignIn",
];

/// Decides who each management call comes from, or refuses it.
#[derive(Clone)]
pub(crate) struct ManagementAdmission {
    sign_in: SignInManager,

    /// What calls may name in the development no-auth mode, when the site runs in it.
    development: Option<Arc<DevelopmentAddresses>>,
}

impl ManagementAdmission {
    /// Admits management calls for the site whose sign-in is `sign_in`, served at `management`.
    pub(crate) fn new(sign_in: SignInManager, management: &[SocketAddr]) -> Self {
        let development = sign_in
            .development_no_auth()
            .map(|mode| Arc::new(DevelopmentAddresses::new(mode, management)));
        Self {
            sign_in,
            development,
        }
    }

    /// Admits a call to `uri` with `headers`: a public method as is, anything else with the
    /// caller its credential is. Refuses a missing or wrong credential as unauthenticated, any
    /// other call to a site without an administrator as a failed precondition, and in the
    /// development no-auth mode a call naming an address of another site as denied.
    pub(crate) fn admit(&self, uri: &Uri, headers: &HeaderMap) -> Result<Admitted, Status> {
        if let Some(development) = &self.development {
            development.check(uri, headers)?;
        }
        if PUBLIC_METHODS.contains(&uri.path()) {
            return Ok(Admitted::Public);
        }
        // Outside the development no-auth mode, a site nobody set up yet is managed by nobody,
        // the local credential included, until its administrator is created on the machine.
        if self.development.is_none() && !self.sign_in.has_administrator() {
            return Err(administrator_missing());
        }
        let Some(authorization) = headers.get(AUTHORIZATION) else {
            return match self.development {
                Some(_) => Ok(Admitted::Caller(self.sign_in.development_administrator())),
                None => Err(not_signed_in()),
            };
        };
        authorization
            .to_str()
            .ok()
            .and_then(bearer_token)
            .and_then(|token| self.sign_in.authenticate(token))
            .map(Admitted::Caller)
            .ok_or_else(not_signed_in)
    }
}

/// An admitted management call.
pub(crate) enum Admitted {
    /// A public method, which needs no caller.
    Public,

    /// A call from this caller.
    Caller(Caller),
}

/// The development no-auth mode: a management call with no credential is the site's
/// administrator. Only development builds turn it on, and only for a site without an
/// administrator.
///
/// Browsers may call only from the development stack's own origins, and a call must name one of
/// them or the management address as its host, so a web page elsewhere can't reach the site.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevelopmentNoAuth {
    origins: Vec<String>,
}

impl DevelopmentNoAuth {
    /// The mode for a development stack serving its console from `origins`, each an HTTP origin
    /// with a host and a port.
    pub fn new(origins: impl IntoIterator<Item = String>) -> Self {
        Self {
            origins: origins
                .into_iter()
                .map(|origin| origin.to_ascii_lowercase())
                .collect(),
        }
    }
}

/// The hosts and origins calls may name in the development no-auth mode.
struct DevelopmentAddresses {
    hosts: Vec<String>,
    origins: Vec<String>,
}

impl DevelopmentAddresses {
    fn new(mode: &DevelopmentNoAuth, management: &[SocketAddr]) -> Self {
        let management_origins = management.iter().map(|address| format!("http://{address}"));
        let origins: Vec<String> = mode
            .origins
            .iter()
            .cloned()
            .chain(management_origins)
            .collect();
        let hosts = origins
            .iter()
            .filter_map(|origin| origin.strip_prefix("http://"))
            .map(str::to_owned)
            .collect();
        Self { hosts, origins }
    }

    /// Refuses a call that names no host, a host other than the stack's, or a browser origin
    /// other than the stack's, `null` included.
    fn check(&self, uri: &Uri, headers: &HeaderMap) -> Result<(), Status> {
        let authority = uri.authority().map(|authority| authority.as_str());
        let host = headers.get(HOST).map(header_text).transpose()?;
        if authority.is_none() && host.is_none() {
            return Err(foreign_address());
        }
        let known_host = |host: &str| {
            self.hosts
                .iter()
                .any(|known| known.eq_ignore_ascii_case(host))
        };
        if !authority.into_iter().chain(host).all(known_host) {
            return Err(foreign_address());
        }
        if let Some(origin) = headers.get(ORIGIN).map(header_text).transpose()? {
            let known = self
                .origins
                .iter()
                .any(|known| known.eq_ignore_ascii_case(origin));
            if !known {
                return Err(foreign_address());
            }
        }
        Ok(())
    }
}

/// The bearer token in an authorization header value, if it carries one.
pub(super) fn bearer_token(authorization: &str) -> Option<&str> {
    let (scheme, token) = authorization.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

fn header_text(value: &HeaderValue) -> Result<&str, Status> {
    value.to_str().map_err(|_| foreign_address())
}

fn not_signed_in() -> Status {
    Status::unauthenticated("Sign in to manage this site")
}

fn administrator_missing() -> Status {
    Status::failed_precondition(
        "This site has no administrator yet; create one on the site's machine",
    )
}

fn foreign_address() -> Status {
    Status::permission_denied(
        "This development site accepts calls only from its own console and management address",
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf, sync::Arc, time::UNIX_EPOCH};

    use dotcore_domain::{clock::VirtualClock, deployment::secret::SecretValue, timing::Timing};
    use tonic::Code;

    use super::*;
    use crate::access::sign_in::{
        CallerCredential, LocalCredential, LocalCredentialFile, StoppedSiteAccess,
        manager::SignInOpenError,
    };

    const MANAGEMENT: &str = "192.0.2.10:50051";
    const CONSOLE: &str = "http://192.0.2.10:21005";
    const SITE_SERVICE: &str = "/dotcore.site.v1.SiteService/GetSite";
    const PASSWORD: &str = "correct horse battery staple";

    #[tokio::test]
    async fn only_the_sign_in_status_and_signing_in_need_no_credential() {
        let fixture = Fixture::new(None);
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
        let fixture = Fixture::new(None);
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
    async fn development_no_auth_makes_a_call_without_credential_the_administrator() {
        let fixture = Fixture::opened(Some(DevelopmentNoAuth::new([CONSOLE.to_owned()])), false);
        let admission = fixture.admission();

        let anonymous = admission
            .admit(&stack_uri(SITE_SERVICE), &HeaderMap::new())
            .expect("no credential admitted");
        assert_eq!(
            credential(anonymous),
            CallerCredential::DevelopmentAdministrator
        );
        let local = admission
            .admit(
                &stack_uri(SITE_SERVICE),
                &bearer(&fixture.local_credential()),
            )
            .expect("local credential admitted");
        assert_eq!(credential(local), CallerCredential::LocalCredential);
        let wrong = refusal(
            &admission,
            &stack_uri(SITE_SERVICE),
            &bearer("local.not-the-secret"),
        );
        assert_eq!(wrong.code(), Code::Unauthenticated);
    }

    #[tokio::test]
    async fn development_no_auth_admits_only_the_stack_s_own_hosts_and_origins() {
        let fixture = Fixture::opened(Some(DevelopmentNoAuth::new([CONSOLE.to_owned()])), false);
        let admission = fixture.admission();
        let console_host = CONSOLE.trim_start_matches("http://");
        let browser = |host: &str, origin: Option<&str>| {
            let mut headers = HeaderMap::new();
            headers.insert(HOST, host.parse().expect("host"));
            if let Some(origin) = origin {
                headers.insert(ORIGIN, origin.parse().expect("origin"));
            }
            headers
        };

        for (host, origin) in [
            (console_host, Some(CONSOLE)),
            (MANAGEMENT, None),
            (console_host, None),
        ] {
            admission
                .admit(&uri(SITE_SERVICE), &browser(host, origin))
                .unwrap_or_else(|status| panic!("{host} {origin:?} refused: {status:?}"));
        }
        for (host, origin) in [
            ("evil.example:80", None),
            (console_host, Some("http://evil.example")),
            (console_host, Some("null")),
            (MANAGEMENT, Some("http://192.0.2.10:21006")),
        ] {
            for path in [SITE_SERVICE, PUBLIC_METHODS[0]] {
                let status = refusal(&admission, &uri(path), &browser(host, origin));
                assert_eq!(
                    status.code(),
                    Code::PermissionDenied,
                    "{host} {origin:?} {path}"
                );
            }
        }
        let foreign_authority = refusal(
            &admission,
            &"http://evil.example:50051/dotcore.site.v1.SiteService/GetSite"
                .parse()
                .expect("uri"),
            &HeaderMap::new(),
        );
        assert_eq!(foreign_authority.code(), Code::PermissionDenied);
        let no_host = refusal(&admission, &uri(SITE_SERVICE), &HeaderMap::new());
        assert_eq!(no_host.code(), Code::PermissionDenied);
    }

    #[tokio::test]
    async fn a_site_without_an_administrator_refuses_every_call_but_the_public_ones() {
        let fixture = Fixture::opened(None, false);
        let admission = fixture.admission();

        for headers in [HeaderMap::new(), bearer(&fixture.local_credential())] {
            let status = refusal(&admission, &uri(SITE_SERVICE), &headers);
            assert_eq!(status.code(), Code::FailedPrecondition);
            assert_eq!(
                status.message(),
                "This site has no administrator yet; create one on the site's machine"
            );
        }
        assert!(matches!(
            admission.admit(&uri(PUBLIC_METHODS[0]), &HeaderMap::new()),
            Ok(Admitted::Public)
        ));
    }

    #[tokio::test]
    async fn development_no_auth_refuses_a_site_with_an_administrator() {
        let fixture = Fixture::new(None);

        let opened = SignInManager::open(
            &fixture.site_root,
            Arc::new(fixture.clock.clone()),
            Timing::test().sign_in,
            Some(DevelopmentNoAuth::new([CONSOLE.to_owned()])),
        );

        assert!(matches!(
            opened,
            Err(SignInOpenError::DevelopmentSiteHasAdministrator)
        ));
    }

    struct Fixture {
        _folder: tempfile::TempDir,
        site_root: PathBuf,
        clock: VirtualClock,
        sign_in: SignInManager,
        _local: LocalCredentialFile,
    }

    impl Fixture {
        /// A site with an administrator, as setup leaves it.
        fn new(development: Option<DevelopmentNoAuth>) -> Self {
            Self::opened(development, true)
        }

        fn opened(development: Option<DevelopmentNoAuth>, administrator: bool) -> Self {
            let folder = tempfile::tempdir().expect("folder");
            let site_root = folder.path().join("site");
            fs::create_dir(&site_root).expect("site folder");
            if administrator {
                StoppedSiteAccess::open(&site_root)
                    .expect("stopped site")
                    .set_administrator("admin", &SecretValue::new(PASSWORD))
                    .expect("administrator");
            }
            let clock = VirtualClock::starting_at(UNIX_EPOCH);
            let sign_in = SignInManager::open(
                &site_root,
                Arc::new(clock.clone()),
                Timing::test().sign_in,
                development,
            )
            .expect("sign-in");
            let local = sign_in
                .publish_local_credential(vec![management()])
                .expect("local credential");
            Self {
                _folder: folder,
                site_root,
                clock,
                sign_in,
                _local: local,
            }
        }

        fn admission(&self) -> ManagementAdmission {
            ManagementAdmission::new(self.sign_in.clone(), &[management()])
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
