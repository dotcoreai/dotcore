//! The share entry point's version, which both sites compare on every request.
//!
//! A receiving site names the version it speaks in each request, and the sharing site refuses one
//! it doesn't speak with a message telling the person on the older side to update Dotcore.

/// Request header in which a receiving site names the share entry point version it speaks.
pub(crate) const SHARE_VERSION_HEADER: &str = "dotcore-share-version";

/// The share entry point version this build speaks.
pub(crate) const SHARE_VERSION: u32 = 1;
