//! The management API's admission: which calls need a credential, and who each call comes from.
//!
//! With authentication enabled, management calls require a session or local credential, except
//! for sign-in and status. With authentication disabled, anonymous calls can manage the site,
//! but a supplied invalid credential, a foreign host, or a foreign browser origin is refused.

use std::sync::Arc;

use http::{
    HeaderMap, HeaderValue, Uri,
    header::{AUTHORIZATION, HOST, ORIGIN},
};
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

    /// The allowed hosts and origins, checked only when authentication is disabled.
    addresses: Option<Arc<ManagementAddresses>>,
}

impl ManagementAdmission {
    /// Admits management calls to the site's listener and approved console origins.
    pub(crate) fn new(
        sign_in: SignInManager,
        management_hosts: impl IntoIterator<Item = String>,
        console_origins: &[HeaderValue],
        proxy_origins: Vec<Uri>,
    ) -> Self {
        let addresses = sign_in.authentication_disabled().then(|| {
            Arc::new(ManagementAddresses::new(
                management_hosts,
                console_origins,
                proxy_origins,
            ))
        });
        Self { sign_in, addresses }
    }

    /// Checks the request's address when authentication is disabled, then admits public methods
    /// or resolves the caller. An invalid presented credential never grants management access.
    pub(crate) fn admit(&self, uri: &Uri, headers: &HeaderMap) -> Result<Admitted, Status> {
        if let Some(addresses) = &self.addresses {
            addresses.check(uri, headers)?;
        }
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

/// The hosts and origins calls may name when authentication is disabled.
struct ManagementAddresses {
    hosts: Vec<String>,
    origins: Vec<String>,
    proxy_origins: Vec<Uri>,
}

impl ManagementAddresses {
    fn new(
        management_hosts: impl IntoIterator<Item = String>,
        console_origins: &[HeaderValue],
        proxy_origins: Vec<Uri>,
    ) -> Self {
        let management_origins = management_hosts
            .into_iter()
            .map(|host| format!("http://{}", normalize_http_authority(&host)));
        let origins: Vec<String> = console_origins
            .iter()
            .filter_map(|origin| origin.to_str().ok())
            .map(normalize_http_origin)
            .map(str::to_owned)
            .chain(management_origins)
            .collect();
        let hosts = origins
            .iter()
            .filter_map(|origin| origin.strip_prefix("http://"))
            .map(str::to_owned)
            .collect();
        Self {
            hosts,
            origins,
            proxy_origins,
        }
    }

    /// Requires a known host and, if supplied, a known origin. A null origin is never accepted.
    fn check(&self, uri: &Uri, headers: &HeaderMap) -> Result<(), Status> {
        let authority = uri.authority().map(|authority| authority.as_str());
        let host = one_header(headers, HOST)?;
        if authority.is_none() && host.is_none() {
            return Err(foreign_address());
        }
        let origin = one_header(headers, ORIGIN)?;
        if crate::access::matches_proxy(&self.proxy_origins, authority, host, origin) {
            return Ok(());
        }
        let known_host = |host: &str| {
            let host = normalize_http_authority(host);
            self.hosts
                .iter()
                .any(|known| known.eq_ignore_ascii_case(host))
        };
        if !authority.into_iter().chain(host).all(known_host) {
            return Err(foreign_address());
        }
        if let Some(origin) = origin {
            let origin = normalize_http_origin(origin);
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

/// Omits the default HTTP port for comparisons without changing the origin's other components.
pub(crate) fn normalize_http_origin(origin: &str) -> &str {
    match origin.split_once("://") {
        Some((scheme, authority)) if scheme.eq_ignore_ascii_case("http") => {
            let normalized = normalize_http_authority(authority);
            &origin[..scheme.len() + "://".len() + normalized.len()]
        }
        _ => origin,
    }
}

fn normalize_http_authority(authority: &str) -> &str {
    if let Some((host, port)) = authority.rsplit_once(':')
        && port.trim_start_matches('0') == "80"
        && !host.is_empty()
        && !host.contains(['/', '?', '#', '@'])
    {
        return host;
    }
    authority
}

/// The bearer token in an authorization header value, if it carries one.
pub(super) fn bearer_token(authorization: &str) -> Option<&str> {
    let (scheme, token) = authorization.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

fn one_header(headers: &HeaderMap, name: http::HeaderName) -> Result<Option<&str>, Status> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(foreign_address());
    }
    first
        .map(|value| value.to_str().map_err(|_| foreign_address()))
        .transpose()
}

fn not_signed_in() -> Status {
    Status::unauthenticated("Sign in to manage this site")
}

fn foreign_address() -> Status {
    let mut status = Status::permission_denied(
        "This site accepts calls only from its own console and management addresses when authentication is disabled",
    );
    status.metadata_mut().insert(
        "dotcore-address-refused",
        "true".parse().expect("static metadata"),
    );
    status
}

#[cfg(test)]
mod tests {
    use std::{fs, net::SocketAddr, path::PathBuf, sync::Arc, time::UNIX_EPOCH};

    use dotcore_domain::{clock::VirtualClock, deployment::secret::SecretValue, timing::Timing};
    use tonic::Code;

    use super::*;
    use crate::access::sign_in::{
        LocalCredential, LocalCredentialFile, StoppedSiteAccess, manager::CallerCredential,
        write_manager_site_inputs,
    };

    const MANAGEMENT: &str = "192.0.2.10:50051";
    const CONSOLE: &str = "http://192.0.2.10:21005";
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
    async fn opting_out_admits_only_the_site_s_own_hosts_and_origins() {
        let fixture = Fixture::new(true);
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
            ("proxy.test:443", Some("https://proxy.test")),
            ("second.test:8443", None),
            (MANAGEMENT, None),
            (console_host, None),
        ] {
            admission
                .admit(&uri(SITE_SERVICE), &browser(host, origin))
                .unwrap_or_else(|status| panic!("{host} {origin:?} refused: {status:?}"));
        }
        for (host, origin) in [
            ("evil.example:80", None),
            ("proxy.test:80", Some("https://proxy.test")),
            ("proxy.test", Some("https://second.test:8443")),
            ("proxy.test", Some(CONSOLE)),
            (console_host, Some("https://proxy.test")),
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

    #[test]
    fn opting_out_treats_only_the_default_http_port_as_optional() {
        let addresses = ManagementAddresses::new(
            ["[::1]:80".to_owned()],
            &[HeaderValue::from_static("http://site.test:80")],
            vec![],
        );

        for (authority, host, origin, accepted) in [
            ("[::1]", "site.test:80", "http://site.test", true),
            ("[::1]:80", "SITE.test", "http://site.test:80", true),
            ("[::1]:81", "site.test", "http://site.test", false),
            ("[::1]", "site.test:81", "http://site.test", false),
            ("[::1]", "site.test", "http://site.test:81", false),
        ] {
            let request_uri = uri(&format!("http://{authority}{SITE_SERVICE}"));
            let headers = HeaderMap::from_iter([
                (HOST, host.parse().expect("host")),
                (ORIGIN, origin.parse().expect("origin")),
            ]);
            let result = addresses.check(&request_uri, &headers);
            if accepted {
                result.unwrap_or_else(|status| panic!("{authority} {host} {origin}: {status}"));
            } else {
                assert_eq!(result.expect_err(origin).code(), Code::PermissionDenied);
            }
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
            ManagementAdmission::new(
                self.sign_in.clone(),
                [MANAGEMENT.to_owned()],
                &[HeaderValue::from_static(CONSOLE)],
                vec![uri("https://proxy.test"), uri("https://second.test:8443")],
            )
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
