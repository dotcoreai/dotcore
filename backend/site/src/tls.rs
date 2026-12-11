//! The cryptography all Dotcore TLS uses: one provider and one identity key algorithm.
//!
//! Private transport, join, dial-back, gRPC and outbound HTTPS share one provider so every
//! handshake gets the same algorithms, including the post-quantum hybrid key exchange. The site
//! CA and every node key share one signature algorithm, so a site's identities stay on one curve.

use std::sync::Arc;

use rcgen::SignatureAlgorithm;
use rustls::crypto::CryptoProvider;
use x509_parser::{
    oid_registry::{OID_KEY_TYPE_EC_PUBLIC_KEY, OID_NIST_EC_P384, Oid},
    x509::SubjectPublicKeyInfo,
};

/// The signature algorithm of every site identity key: the site CA key and each node key.
pub static IDENTITY_KEY_ALGORITHM: &SignatureAlgorithm = &rcgen::PKCS_ECDSA_P384_SHA384;

/// The elliptic curve of [`IDENTITY_KEY_ALGORITHM`], as a public key's algorithm parameters name
/// it.
const IDENTITY_KEY_CURVE: Oid<'static> = OID_NIST_EC_P384;

/// Returns the provider every Dotcore TLS configuration is built with, using the provider's
/// default algorithm preferences.
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Reports whether a certificate or signing request public key is an elliptic curve key on the
/// identity key curve, the only keys a site identity may hold.
pub(crate) fn is_identity_key(key: &SubjectPublicKeyInfo<'_>) -> bool {
    key.algorithm.algorithm == OID_KEY_TYPE_EC_PUBLIC_KEY
        && key
            .algorithm
            .parameters
            .as_ref()
            .and_then(|parameters| parameters.as_oid().ok())
            .is_some_and(|curve| curve == IDENTITY_KEY_CURVE)
}

/// Makes [`provider`] the process default, for libraries that build TLS configurations without
/// being handed a provider. Does nothing when a default is already installed.
pub fn install_process_default() {
    let _ = CryptoProvider::install_default(rustls::crypto::aws_lc_rs::default_provider());
}

/// Returns the elliptic curve of the key a DER certificate certifies.
#[cfg(test)]
pub(crate) fn certificate_key_curve(certificate_der: &[u8]) -> Oid<'static> {
    use x509_parser::{certificate::X509Certificate, prelude::FromDer};

    let (_, certificate) = X509Certificate::from_der(certificate_der).expect("certificate");
    certificate
        .public_key()
        .algorithm
        .parameters
        .as_ref()
        .and_then(|parameters| parameters.as_oid().ok())
        .expect("elliptic curve key")
        .to_owned()
}
