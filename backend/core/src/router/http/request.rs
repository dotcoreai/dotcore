//! Bounded HTTP/1.1 inference request parsing.

use std::io;

use dotcore_domain::deployment::secret::SecretValue;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::watch,
};

use super::{errors::OpenAiBodyReadError, watchers::wait_for_request_cancellation};
use crate::inference::MAX_OPENAI_REQUEST_BODY_BYTES;

/// A parsed inference request head: the request line, the declared body length, the
/// `Authorization` value, which prints redacted, and the share entry point version and intent a
/// receiving site names.
#[derive(Debug)]
pub(crate) struct OpenAiRequestHead {
    pub(super) method: String,
    pub(super) path: String,
    authorization: Option<SecretValue>,
    share_version: Option<String>,
    share_intent: Option<String>,
    content_length: usize,
    buffered_body: Vec<u8>,
}

impl OpenAiRequestHead {
    /// The `Authorization` header value, when the request carried one.
    pub(crate) fn authorization(&self) -> Option<&SecretValue> {
        self.authorization.as_ref()
    }

    /// The share entry point version the request names, when it names one.
    pub(crate) fn share_version(&self) -> Option<&str> {
        self.share_version.as_deref()
    }

    /// The intent the request names for a share's listing, when it names one.
    pub(crate) fn share_intent(&self) -> Option<&str> {
        self.share_intent.as_deref()
    }
}

pub(super) async fn read_openai_request_head<R: AsyncRead + Unpin>(
    reader: &mut R,
    cancellation: &mut watch::Receiver<
        Option<crate::router::cancellation::RequestCancellationReason>,
    >,
) -> Result<OpenAiRequestHead, OpenAiBodyReadError> {
    const MAX_REQUEST_HEADER_BYTES: usize = 64 * 1024;
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    let header_end = loop {
        let read = tokio::select! {
            biased;
            reason = wait_for_request_cancellation(cancellation) => return Err(OpenAiBodyReadError::Cancelled(reason)),
            result = reader.read(&mut buffer) => result.map_err(OpenAiBodyReadError::io)?,
        };
        if read == 0 {
            return Err(OpenAiBodyReadError::io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "OpenAI request ended before HTTP headers",
            )));
        }
        if bytes.len() + read > MAX_REQUEST_HEADER_BYTES {
            return Err(OpenAiBodyReadError::io(io::Error::new(
                io::ErrorKind::InvalidData,
                "OpenAI request exceeds the size limit",
            )));
        }
        bytes.extend_from_slice(&buffer[..read]);
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
    };
    parse_openai_request_head(bytes, header_end)
}

pub(super) async fn read_openai_request_body<R: AsyncRead + Unpin>(
    reader: &mut R,
    head: &OpenAiRequestHead,
    cancellation: &mut watch::Receiver<
        Option<crate::router::cancellation::RequestCancellationReason>,
    >,
) -> Result<Vec<u8>, OpenAiBodyReadError> {
    let mut body = head.buffered_body.clone();
    let mut buffer = [0_u8; 4096];
    while body.len() < head.content_length {
        let read = tokio::select! {
            biased;
            reason = wait_for_request_cancellation(cancellation) => return Err(OpenAiBodyReadError::Cancelled(reason)),
            result = reader.read(&mut buffer) => result.map_err(OpenAiBodyReadError::io)?,
        };
        if read == 0 {
            return Err(OpenAiBodyReadError::io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "OpenAI request ended before its body",
            )));
        }
        if body.len() + read > MAX_OPENAI_REQUEST_BODY_BYTES {
            return Err(OpenAiBodyReadError::TooLarge);
        }
        if body.len() + read > head.content_length {
            return Err(OpenAiBodyReadError::io(io::Error::new(
                io::ErrorKind::InvalidData,
                "OpenAI request has bytes after its declared body",
            )));
        }
        body.extend_from_slice(&buffer[..read]);
    }
    Ok(body)
}

pub(super) fn path_component(target: &str) -> &str {
    target.split_once('?').map_or(target, |(path, _)| path)
}

pub(super) fn parse_openai_request_head(
    bytes: Vec<u8>,
    header_end: usize,
) -> Result<OpenAiRequestHead, OpenAiBodyReadError> {
    let header = std::str::from_utf8(&bytes[..header_end]).map_err(|error| {
        OpenAiBodyReadError::source("OpenAI request headers are not UTF-8", error)
    })?;
    let mut lines = header.split("\r\n");
    let request = lines.next().ok_or_else(|| {
        OpenAiBodyReadError::io(io::Error::new(
            io::ErrorKind::InvalidData,
            "OpenAI request has no request line",
        ))
    })?;
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let version = parts.next().unwrap_or_default();
    if method.is_empty() || path.is_empty() || version != "HTTP/1.1" || parts.next().is_some() {
        return Err(OpenAiBodyReadError::io(io::Error::new(
            io::ErrorKind::InvalidData,
            "OpenAI request line is invalid",
        )));
    }
    let mut content_length = None;
    let mut authorization = None;
    let mut share_version = None;
    let mut share_intent = None;
    for (name, value) in lines.filter_map(|line| line.split_once(':')) {
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let parsed = value.parse::<usize>().map_err(|error| {
                OpenAiBodyReadError::source("OpenAI content length is invalid", error)
            })?;
            set_once(
                &mut content_length,
                parsed,
                "Request has more than one Content-Length header.",
            )?;
        } else if name.eq_ignore_ascii_case("authorization") {
            set_once(
                &mut authorization,
                SecretValue::new(value),
                "Request has more than one Authorization header.",
            )?;
        } else if name.eq_ignore_ascii_case(crate::access::SHARE_VERSION_HEADER) {
            set_once(
                &mut share_version,
                value.to_owned(),
                "Request has more than one share version header.",
            )?;
        } else if name.eq_ignore_ascii_case(crate::access::SHARE_INTENT_HEADER) {
            set_once(
                &mut share_intent,
                value.to_owned(),
                "Request has more than one share intent header.",
            )?;
        }
    }
    let content_length = content_length.unwrap_or(0);
    if content_length > MAX_OPENAI_REQUEST_BODY_BYTES {
        return Err(OpenAiBodyReadError::TooLarge);
    }
    let body_start = header_end + 4;
    if bytes.len() - body_start > MAX_OPENAI_REQUEST_BODY_BYTES {
        return Err(OpenAiBodyReadError::TooLarge);
    }
    if bytes.len() - body_start > content_length {
        return Err(OpenAiBodyReadError::io(io::Error::new(
            io::ErrorKind::InvalidData,
            "OpenAI request has bytes after its declared body",
        )));
    }
    Ok(OpenAiRequestHead {
        method,
        path,
        authorization,
        share_version,
        share_intent,
        content_length,
        buffered_body: bytes[body_start..].to_vec(),
    })
}

/// Stores a header's value, refusing the request when the header already appeared.
fn set_once<T>(
    slot: &mut Option<T>,
    value: T,
    duplicate: &'static str,
) -> Result<(), OpenAiBodyReadError> {
    if slot.is_some() {
        return Err(OpenAiBodyReadError::BadRequest(duplicate));
    }
    *slot = Some(value);

    Ok(())
}
