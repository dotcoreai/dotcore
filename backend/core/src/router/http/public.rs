//! Credential and HTTP checks for ordinary inference requests.

use std::time::Duration;

use http::{HeaderName, Uri, header, uri::Authority};

use super::{
    policy::{CredentialEnded, RequestAccess, RequestHeadPolicy},
    request::OpenAiRequestHead,
    response::authentication_required,
    share::bearer_token,
};
use crate::router::openai::{self, OpenAiResponse};

type Verify = dyn Fn(&str) -> Option<CredentialEnded> + Send + Sync;

/// Determines which routes a caller may use. Only a verified credential grants
/// authenticated access and ties the request to the credential's lifetime.
pub(crate) struct PublicInferencePolicy {
    open: bool,
    verify: Box<Verify>,
    header_deadline: Duration,
}

impl PublicInferencePolicy {
    /// Sets the site access policy and the deadline for receiving request headers.
    /// The verifier returns the lifetime of each accepted credential.
    pub(crate) fn new(
        open: bool,
        header_deadline: Duration,
        verify: impl Fn(&str) -> Option<CredentialEnded> + Send + Sync + 'static,
    ) -> Self {
        Self {
            open,
            verify: Box::new(verify),
            header_deadline,
        }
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
        // HTTP parsing strips surrounding whitespace, so an empty bearer is just its scheme.
        let credential = head
            .authorization()
            .map(|value| value.expose())
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("Bearer"));
        let verified = match credential {
            _ if head.malformed_authorization().is_some() => return Err(authentication_required()),
            Some(value) => {
                let token = bearer_token(value)
                    .filter(|token| {
                        !token
                            .bytes()
                            .any(|byte| byte.is_ascii_whitespace() || byte == b',')
                    })
                    .ok_or_else(authentication_required)?;
                (self.verify)(token)
            }
            None => None,
        };

        // Some clients require a placeholder key even for anonymous requests.
        let access = match verified {
            Some(ended) => RequestAccess::AnyRoute(Some(ended)),
            None if self.open => RequestAccess::AnyRoute(None),
            None if open_routes => RequestAccess::Anonymous,
            None => return Err(authentication_required()),
        };
        check_http(head)?;
        Ok(access)
    }

    fn malformed_authorization(&self, _message: &'static str) -> OpenAiResponse {
        authentication_required()
    }
}

fn check_http(head: &OpenAiRequestHead) -> Result<(), OpenAiResponse> {
    let invalid_target = || {
        openai::error(
            400,
            "invalid_request_error",
            "Invalid HTTP host or request target.",
        )
    };
    let host = single_header(head, header::HOST)
        .filter(|host| !host.contains(['@', ',']))
        .and_then(|host| host.parse::<Authority>().ok())
        .ok_or_else(invalid_target)?;
    let target = head.path.parse::<Uri>().map_err(|_| invalid_target())?;
    if host.host().is_empty()
        || (host.as_str() != host.host() && host.port_u16().is_none())
        || target
            .authority()
            .is_some_and(|authority| authority != &host)
    {
        return Err(invalid_target());
    }

    // A cross-origin browser must preflight JSON instead of sending a simple POST.
    if head.method == "POST"
        && !single_header(head, header::CONTENT_TYPE).is_some_and(|value| {
            let media = value.split_once(';').map_or(value, |(media, _)| media);
            !value.contains(',') && media.trim().eq_ignore_ascii_case("application/json")
        })
    {
        return Err(openai::error(
            415,
            "invalid_request_error",
            "Inference requests require Content-Type: application/json.",
        ));
    }
    Ok(())
}

fn single_header(head: &OpenAiRequestHead, name: HeaderName) -> Option<&str> {
    let mut values = head.headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}
