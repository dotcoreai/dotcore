//! The cryptography provider all Dotcore TLS uses.
//!
//! Private transport, join, dial-back, gRPC and outbound HTTPS share one provider so every
//! handshake gets the same algorithms, including the post-quantum hybrid key exchange.

use std::sync::Arc;

use rustls::crypto::CryptoProvider;

/// Returns the provider every Dotcore TLS configuration is built with, using the provider's
/// default algorithm preferences.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Makes [`provider`] the process default, for libraries that build TLS configurations without
/// being handed a provider. Does nothing when a default is already installed.
pub fn install_process_default() {
    let _ = CryptoProvider::install_default(rustls::crypto::aws_lc_rs::default_provider());
}
