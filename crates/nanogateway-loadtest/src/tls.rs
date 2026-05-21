//! Self-signed TLS material for the bench.
//!
//! Generates one cert+key at process startup with `127.0.0.1` and `localhost`
//! as SANs, returns both:
//! - PEM bytes for the mock's TLS listener.
//! - A [`reqwest::Certificate`] for the gateway's `TensorzeroHttpClient` to
//!   trust via `new_with_extra_root_certs`.
//!
//! Same cert is used by both ends — the gateway connects to the mock over
//! TLS, ALPN negotiates h2, the gateway trusts the cert because we added it
//! to its root store.

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cert generation failed: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("reqwest cert parse failed: {0}")]
    Reqwest(#[from] reqwest::Error),
}

/// Self-signed material for the in-process mock.
#[derive(Debug, Clone)]
pub struct SelfSigned {
    /// Cert as PEM bytes — fed to the mock's TLS listener via
    /// `axum_server::tls_rustls::RustlsConfig::from_pem`.
    pub cert_pem: Vec<u8>,
    /// Private key as PEM bytes — fed to the same `RustlsConfig`.
    pub key_pem: Vec<u8>,
    /// The same cert, parsed for `reqwest::Client`'s root store. Used by
    /// the gateway-side [`tensorzero_http::TensorzeroHttpClient::new_with_extra_root_certs`].
    pub reqwest_cert: reqwest::Certificate,
}

/// Generate a fresh self-signed cert for `127.0.0.1` and `localhost`.
pub fn generate() -> Result<SelfSigned, Error> {
    let mut params = CertificateParams::new(vec!["127.0.0.1".to_owned(), "localhost".to_owned()])?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "nanogateway-loadtest mock");
    params.distinguished_name = dn;

    let key_pair = KeyPair::generate()?;
    let cert = params.self_signed(&key_pair)?;

    let cert_pem = cert.pem().into_bytes();
    let key_pem = key_pair.serialize_pem().into_bytes();

    let reqwest_cert = reqwest::Certificate::from_pem(&cert_pem)?;

    Ok(SelfSigned {
        cert_pem,
        key_pem,
        reqwest_cert,
    })
}
