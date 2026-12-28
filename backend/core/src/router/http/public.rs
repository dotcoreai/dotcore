//! Credential and address checks for the public inference request head.

use std::time::Duration;

use http::{HeaderMap, HeaderName, Uri, header, uri::Authority};

use super::{
    policy::{CredentialEnded, RequestAccess, RequestHeadPolicy},
    request::OpenAiRequestHead,
    response::authentication_required,
    share::bearer_token,
};
use crate::{
    access::normalize_http_origin,
    router::openai::{self, OpenAiResponse},
};

type Verify = dyn Fn(&str) -> Option<CredentialEnded> + Send + Sync;

/// Admits only calls to the site's inference addresses. On a protected site it requires an
/// inference credential; an explicitly open site may admit an anonymous same-origin request.
pub(crate) struct PublicInferencePolicy {
    open: bool,
    hosts: Vec<(Authority, u16)>,
    origins: Vec<String>,
    verify: Box<Verify>,
    header_deadline: Duration,
}

impl PublicInferencePolicy {
    /// Takes the configured direct authorities and ingress origins, not forwarded headers.
    /// The verifier grants access only with the lifetime of an admitted credential, and
    /// `header_deadline` bounds how long a request's head may take.
    pub(crate) fn new(
        open: bool,
        header_deadline: Duration,
        direct: impl IntoIterator<Item = Authority>,
        ingress: impl IntoIterator<Item = Uri>,
        verify: impl Fn(&str) -> Option<CredentialEnded> + Send + Sync + 'static,
    ) -> Self {
        let mut hosts = Vec::new();
        let mut origins = Vec::new();
        for authority in direct {
            origins.push(format!("http://{authority}"));
            hosts.push((authority, 80));
        }
        for origin in ingress {
            let (Some(scheme), Some(authority)) = (origin.scheme_str(), origin.authority()) else {
                continue;
            };
            let default_port = match scheme {
                "http" => 80,
                "https" => 443,
                _ => continue,
            };
            if origin.path() != "/" || origin.query().is_some() || authority.as_str().contains('@')
            {
                continue;
            }
            origins.push(format!("{scheme}://{authority}"));
            hosts.push((authority.clone(), default_port));
        }
        Self {
            open,
            hosts,
            origins,
            verify: Box::new(verify),
            header_deadline,
        }
    }

    fn check_addresses(&self, head: &OpenAiRequestHead) -> Result<(), OpenAiResponse> {
        let host = one_header(&head.addresses, header::HOST)?;
        let target = head.path.parse::<Uri>().ok();
        let authority = target
            .as_ref()
            .and_then(Uri::authority)
            .map(Authority::as_str);
        let known_host = |host: &str| {
            !host.contains('@')
                && self.hosts.iter().any(|(known, default)| {
                    omit_default_port(known.as_str(), *default)
                        .eq_ignore_ascii_case(omit_default_port(host, *default))
                })
        };
        if host.is_none_or(|host| !known_host(host))
            || authority.is_some_and(|host| !known_host(host))
        {
            return Err(foreign_address());
        }
        if (self.open || head.authorization().is_none())
            && let Some(origin) = one_header(&head.addresses, header::ORIGIN)?
            && !self
                .origins
                .iter()
                .any(|known| normalize_origin(known).eq_ignore_ascii_case(normalize_origin(origin)))
        {
            return Err(foreign_address());
        }
        Ok(())
    }
}

impl RequestHeadPolicy for PublicInferencePolicy {
    fn header_deadline(&self) -> Duration {
        self.header_deadline
    }

    fn check(
        &self,
        head: &OpenAiRequestHead,
        open_routes: bool,
    ) -> Result<RequestAccess, OpenAiResponse> {
        if head.malformed_authorization().is_some()
            || (!self.open && !open_routes && head.authorization().is_none())
        {
            return Err(authentication_required());
        }
        self.check_addresses(head)?;
        let Some(value) = head.authorization() else {
            return Ok(if self.open {
                RequestAccess::AnyRoute(None)
            } else {
                RequestAccess::Anonymous
            });
        };
        let ended = bearer_token(value.expose())
            .filter(|token| {
                !token.is_empty()
                    && !token
                        .bytes()
                        .any(|byte| byte.is_ascii_whitespace() || byte == b',')
            })
            .and_then(&self.verify)
            .ok_or_else(authentication_required)?;
        Ok(RequestAccess::AnyRoute(Some(ended)))
    }

    fn malformed_authorization(&self, _message: &'static str) -> OpenAiResponse {
        authentication_required()
    }
}

fn one_header(headers: &HeaderMap, name: HeaderName) -> Result<Option<&str>, OpenAiResponse> {
    let mut values = headers.get_all(name).into_iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(foreign_address());
    }
    first
        .map(|value| value.to_str().map_err(|_| foreign_address()))
        .transpose()
}

fn normalize_origin(origin: &str) -> &str {
    if let Some((scheme, authority)) = origin.split_once("://")
        && scheme.eq_ignore_ascii_case("https")
    {
        let host = omit_default_port(authority, 443);
        return &origin[..scheme.len() + "://".len() + host.len()];
    }
    normalize_http_origin(origin)
}

fn omit_default_port(authority: &str, default_port: u16) -> &str {
    if let Some((host, port)) = authority.rsplit_once(':')
        && !host.is_empty()
        && !host.contains(['/', '?', '#', '@'])
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>() == Ok(default_port)
    {
        return host;
    }
    authority
}

fn foreign_address() -> OpenAiResponse {
    openai::error(
        403,
        "permission_error",
        "This is not an allowed inference address.",
    )
}
