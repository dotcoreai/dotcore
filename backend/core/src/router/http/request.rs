//! Bounded HTTP/1.1 inference request parsing.

use std::io;

use dotcore_domain::deployment::secret::SecretValue;
use http::{HeaderMap, HeaderName, HeaderValue, header};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::watch,
};

use super::{errors::OpenAiBodyReadError, watchers::wait_for_request_cancellation};
use crate::inference::MAX_OPENAI_REQUEST_BODY_BYTES;

/// A parsed inference request head. Credentials stay redacted and separate from the public
/// request metadata used for address checks and routing.
#[derive(Debug)]
pub(crate) struct OpenAiRequestHead {
    pub(super) method: String,
    pub(super) path: String,
    authorization: Authorization,
    pub(super) addresses: HeaderMap,
    share_version: Option<String>,
    share_intent: Option<String>,
    content_length: usize,
    read_ahead: Vec<u8>,
}

impl OpenAiRequestHead {
    /// The single valid header value, if the request supplied one.
    pub(crate) fn authorization(&self) -> Option<&SecretValue> {
        match &self.authorization {
            Authorization::Value(value) => Some(value),
            Authorization::Absent | Authorization::Malformed(_) => None,
        }
    }

    /// Describes ambiguous or unreadable authorization without using its value.
    pub(super) fn malformed_authorization(&self) -> Option<&'static str> {
        match self.authorization {
            Authorization::Malformed(message) => Some(message),
            _ => None,
        }
    }

    /// The share entry point version the request names, when it names one.
    pub(crate) fn share_version(&self) -> Option<&str> {
        self.share_version.as_deref()
    }

    /// The intent the request names for a share's listing, when it names one.
    pub(crate) fn share_intent(&self) -> Option<&str> {
        self.share_intent.as_deref()
    }

    pub(super) fn discard_authorization(&mut self) {
        self.authorization = Authorization::Absent;
    }

    /// Validates the declared length against the limit and the bytes already read with the head.
    pub(super) fn validate_body_framing(&self) -> Result<(), OpenAiBodyReadError> {
        if self.content_length > MAX_OPENAI_REQUEST_BODY_BYTES {
            return Err(OpenAiBodyReadError::TooLarge);
        }
        if self.read_ahead.len() > self.content_length {
            return Err(OpenAiBodyReadError::io(io::Error::new(
                io::ErrorKind::InvalidData,
                "OpenAI request has bytes after its declared body",
            )));
        }
        Ok(())
    }
}

#[derive(Debug)]
enum Authorization {
    Absent,
    Value(SecretValue),
    Malformed(&'static str),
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
    head: &mut OpenAiRequestHead,
    cancellation: &mut watch::Receiver<
        Option<crate::router::cancellation::RequestCancellationReason>,
    >,
) -> Result<Vec<u8>, OpenAiBodyReadError> {
    if let Some(reason) = *cancellation.borrow() {
        return Err(OpenAiBodyReadError::Cancelled(reason));
    }
    head.validate_body_framing()?;
    let mut body = std::mem::take(&mut head.read_ahead);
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
    mut bytes: Vec<u8>,
    header_end: usize,
) -> Result<OpenAiRequestHead, OpenAiBodyReadError> {
    let mut lines = bytes[..header_end].split(|byte| *byte == b'\n').peekable();
    let request = lines.next().unwrap_or_default();
    let request = if lines.peek().is_some() {
        request.strip_suffix(b"\r").ok_or_else(invalid_header)?
    } else {
        request
    };
    let request = std::str::from_utf8(request)
        .map_err(|error| OpenAiBodyReadError::source("OpenAI request line is not UTF-8", error))?;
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
    let mut authorization = Authorization::Absent;
    let mut addresses = HeaderMap::new();
    let mut share_version = None;
    let mut share_intent = None;
    while let Some(line) = lines.next() {
        let line = if lines.peek().is_some() {
            line.strip_suffix(b"\r").ok_or_else(invalid_header)?
        } else {
            line
        };
        let colon = line
            .iter()
            .position(|byte| *byte == b':')
            .ok_or_else(invalid_header)?;
        let name = HeaderName::from_bytes(&line[..colon]).map_err(|_| invalid_header())?;
        let value = HeaderValue::from_bytes(trim_ows(&line[colon + 1..]));
        if name == header::AUTHORIZATION {
            authorization = match (authorization, value.ok().as_ref().and_then(ascii_value)) {
                (Authorization::Absent, Some(value)) => {
                    Authorization::Value(SecretValue::new(value))
                }
                (Authorization::Absent, None) => {
                    Authorization::Malformed("Request has an invalid Authorization header.")
                }
                _ => Authorization::Malformed("Request has more than one Authorization header."),
            };
            continue;
        }
        let value = value.map_err(|_| invalid_header())?;
        if name == header::HOST || name == header::ORIGIN {
            addresses.append(name, value);
            continue;
        }
        let value = ascii_value(&value).ok_or_else(invalid_header)?;
        if name == header::CONTENT_LENGTH {
            let parsed = value.parse::<usize>().map_err(|error| {
                OpenAiBodyReadError::source("OpenAI content length is invalid", error)
            })?;
            set_once(
                &mut content_length,
                parsed,
                "Request has more than one Content-Length header.",
            )?;
        } else if name == crate::access::SHARE_VERSION_HEADER {
            set_once(
                &mut share_version,
                value.to_owned(),
                "Request has more than one share version header.",
            )?;
        } else if name == crate::access::SHARE_INTENT_HEADER {
            set_once(
                &mut share_intent,
                value.to_owned(),
                "Request has more than one share intent header.",
            )?;
        }
    }
    // Keep only the bounded read-ahead from the final header read. Reading the rest requires
    // admission.
    bytes.drain(..header_end + 4);
    Ok(OpenAiRequestHead {
        method,
        path,
        authorization,
        addresses,
        share_version,
        share_intent,
        content_length: content_length.unwrap_or(0),
        read_ahead: bytes,
    })
}

fn trim_ows(mut value: &[u8]) -> &[u8] {
    while matches!(value.first(), Some(b' ' | b'\t')) {
        value = &value[1..];
    }
    while matches!(value.last(), Some(b' ' | b'\t')) {
        value = &value[..value.len() - 1];
    }
    value
}
fn ascii_value(value: &HeaderValue) -> Option<&str> {
    value.to_str().ok()
}

fn invalid_header() -> OpenAiBodyReadError {
    OpenAiBodyReadError::BadRequest("Request has an invalid HTTP header.")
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
