//! Management transport CORS policy: which browser origins may call the management API, with
//! their credential, and read its statuses.

use http::{
    HeaderName, HeaderValue, Method,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER},
};
use tower_http::cors::{AllowOrigin, CorsLayer};

pub(super) fn for_origins(allowed_origins: Vec<HeaderValue>) -> CorsLayer {
    let allowed_origins: Vec<_> = allowed_origins
        .iter()
        .filter_map(|origin| origin.to_str().ok())
        .map(|origin| normalize_http_origin(origin).to_owned())
        .collect();

    // A match must echo the request's spelling, not the comparison key.
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin, _| {
            origin.to_str().is_ok_and(|origin| {
                let origin = normalize_http_origin(origin);
                allowed_origins.iter().any(|allowed| allowed == origin)
            })
        }))
        .allow_methods([Method::POST])
        .allow_headers([
            ACCEPT,
            AUTHORIZATION,
            CONTENT_TYPE,
            HeaderName::from_static("grpc-accept-encoding"),
            HeaderName::from_static("grpc-encoding"),
            HeaderName::from_static("grpc-timeout"),
            HeaderName::from_static("x-grpc-web"),
            HeaderName::from_static("x-user-agent"),
        ])
        .expose_headers([
            HeaderName::from_static("grpc-accept-encoding"),
            HeaderName::from_static("grpc-encoding"),
            HeaderName::from_static("grpc-message"),
            HeaderName::from_static("grpc-status"),
            HeaderName::from_static("grpc-status-details-bin"),
            RETRY_AFTER,
            HeaderName::from_static("dotcore-sign-out-persistence"),
            HeaderName::from_static("dotcore-hugging-face-token-persistence"),
        ])
}

// Compare default HTTP ports consistently but echo the browser's original spelling.
fn normalize_http_origin(origin: &str) -> &str {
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
