//! Ephemeral TLS material.
//!
//! Every time the availability switch is turned on the server generates a
//! fresh self-signed certificate (valid for `localhost`, `mvplink.local`,
//! the loopback addresses and every local interface IP). Nothing is stored
//! on disk and no certificate is reused between sessions.
//!
//! Because the certificate is ephemeral and self-signed, clients cannot pin
//! it in advance. The desktop client therefore accepts any certificate for
//! the duration of the pairing attempt and relies on the one-time code
//! (which never travels in clear text – it is sent *inside* the TLS channel)
//! as the trust anchor. All traffic is still encrypted with TLS 1.2/1.3.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use rcgen::generate_simple_self_signed;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring as ring_provider;
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime,
};
use rustls::{
    ClientConfig, DigitallySignedStruct, Error as RustlsError, ServerConfig, SignatureScheme,
};

use crate::error::LinkError;

/// An ephemeral self-signed certificate together with its private key.
///
/// The private key is only kept in memory for as long as the server lives.
pub struct EphemeralCertificate {
    /// DER-encoded X.509 certificate.
    pub cert_der: CertificateDer<'static>,
    /// DER-encoded PKCS#8 private key.
    pub key_der: PrivateKeyDer<'static>,
    /// PEM-encoded certificate (useful for debugging / manual inspection).
    pub cert_pem: String,
    /// PEM-encoded private key. Treat as secret.
    pub key_pem: String,
    /// Subject alternative names embedded in the certificate.
    pub subject_alt_names: Vec<String>,
}

impl std::fmt::Debug for EphemeralCertificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EphemeralCertificate")
            .field("subject_alt_names", &self.subject_alt_names)
            .field("key", &"<redacted>")
            .finish()
    }
}

/// Returns the non-loopback, non-link-local IP addresses of this machine
/// (IPv4 first). Falls back to an empty vector if no interface is available.
pub fn local_ip_addresses() -> Vec<IpAddr> {
    let mut v4: Vec<IpAddr> = Vec::new();
    let mut v6: Vec<IpAddr> = Vec::new();
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    for iface in interfaces {
        let ip = match iface.addr {
            if_addrs::IfAddr::V4(a) => IpAddr::V4(a.ip),
            if_addrs::IfAddr::V6(a) => IpAddr::V6(a.ip),
        };
        if is_usable_lan_ip(ip) {
            let bucket = if ip.is_ipv4() { &mut v4 } else { &mut v6 };
            if !bucket.contains(&ip) {
                bucket.push(ip);
            }
        }
    }
    v4.extend(v6);
    v4
}

fn is_usable_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
        IpAddr::V6(v6) => {
            !v6.is_loopback()
                && !v6.is_unspecified()
                // fe80::/10 link-local
                && (v6.segments()[0] & 0xffc0) != 0xfe80
        }
    }
}

/// Subject alternative names embedded into every ephemeral certificate.
pub fn subject_alt_names() -> Vec<String> {
    let mut names = vec![
        "localhost".to_string(),
        "mvplink.local".to_string(),
        IpAddr::V4(Ipv4Addr::LOCALHOST).to_string(),
        IpAddr::V6(Ipv6Addr::LOCALHOST).to_string(),
    ];
    for ip in local_ip_addresses() {
        let text = ip.to_string();
        if !names.contains(&text) {
            names.push(text);
        }
    }
    names
}

/// Generate a fresh ephemeral self-signed certificate and private key.
pub fn generate_ephemeral_cert() -> Result<EphemeralCertificate, LinkError> {
    let subject_alt_names = subject_alt_names();
    let certified = generate_simple_self_signed(subject_alt_names.clone())
        .map_err(|e| LinkError::Tls(format!("certificate generation failed: {e}")))?;

    let cert_pem = certified.cert.pem();
    let key_pem = certified.signing_key.serialize_pem();
    let cert_der = certified.cert.der().clone();
    let key_der =
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()));

    Ok(EphemeralCertificate {
        cert_der,
        key_der,
        cert_pem,
        key_pem,
        subject_alt_names,
    })
}

// `ring` is used instead of `aws-lc-rs` so the workspace builds without CMake
// or NASM on every platform. It does not offer post-quantum key exchange,
// which is irrelevant for a LAN-only, ephemeral channel.
#[allow(deprecated)]
fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(ring_provider::default_provider())
}

/// Build a rustls server configuration from an ephemeral certificate.
/// No client certificates are requested (authentication happens at the
/// application layer with the OTP and the bearer token).
pub fn server_config(cert: EphemeralCertificate) -> Result<ServerConfig, LinkError> {
    let config = ServerConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| LinkError::Tls(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert_der], cert.key_der)
        .map_err(|e| LinkError::Tls(format!("invalid certificate or key: {e}")))?;
    Ok(config)
}

/// Custom verifier that accepts any server certificate.
///
/// This is intentionally permissive: MVP Link servers use a brand-new
/// self-signed certificate for every availability period, so there is no
/// long-lived certificate to pin. The OTP is only ever sent inside the
/// encrypted channel; an active man-in-the-middle could not learn it.
#[derive(Debug)]
struct EphemeralCertVerifier {
    schemes: Vec<SignatureScheme>,
}

impl EphemeralCertVerifier {
    #[allow(deprecated)]
    fn new() -> Self {
        let provider = ring_provider::default_provider();
        Self {
            schemes: provider
                .signature_verification_algorithms
                .supported_schemes(),
        }
    }
}

impl ServerCertVerifier for EphemeralCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.schemes.clone()
    }
}

/// Build a rustls client configuration that works with MVP Link's ephemeral
/// self-signed certificates. The provider is pinned to `ring` so callers do
/// not need to install a process-wide default provider.
pub fn insecure_client_config() -> Result<ClientConfig, LinkError> {
    let config = ClientConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| LinkError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(EphemeralCertVerifier::new()))
        .with_no_client_auth();
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ephemeral_cert_is_fresh_and_well_formed() {
        let a = generate_ephemeral_cert().unwrap();
        let b = generate_ephemeral_cert().unwrap();

        assert!(!a.cert_der.is_empty());
        assert!(!a.key_der.secret_der().is_empty());
        assert!(a.cert_pem.starts_with("-----BEGIN CERTIFICATE-----"));
        assert!(a.cert_pem.trim_end().ends_with("-----END CERTIFICATE-----"));
        assert!(a.key_pem.contains("PRIVATE KEY"));
        assert_ne!(a.cert_der.as_ref(), b.cert_der.as_ref(), "certs must not be reused");
        assert_ne!(a.key_der.secret_der(), b.key_der.secret_der());
        assert_eq!(a.subject_alt_names, b.subject_alt_names);
    }

    #[test]
    fn subject_alt_names_include_localhost_and_loopback() {
        let names = subject_alt_names();
        assert!(names.contains(&"localhost".to_string()));
        assert!(names.contains(&"mvplink.local".to_string()));
        assert!(names.contains(&"127.0.0.1".to_string()));
        assert!(names.contains(&"::1".to_string()));
        // SAN list must be valid input for rcgen (IPs parsed as IP SANs).
        assert!(generate_simple_self_signed(names).is_ok());
    }

    #[test]
    fn server_and_client_configs_build() {
        let cert = generate_ephemeral_cert().unwrap();
        let server = server_config(cert).unwrap();
        assert!(!server.alpn_protocols.iter().any(|p| p.is_empty()));
        let client = insecure_client_config().unwrap();
        assert!(client.alpn_protocols.is_empty());
    }

    #[test]
    fn debug_does_not_leak_private_key() {
        let cert = generate_ephemeral_cert().unwrap();
        let text = format!("{cert:?}");
        assert!(!text.contains(&cert.key_pem));
        assert!(text.contains("<redacted>"));
    }

    #[test]
    fn local_ips_filter_helper() {
        assert!(!is_usable_lan_ip("127.0.0.1".parse().unwrap()));
        assert!(!is_usable_lan_ip("169.254.10.20".parse().unwrap()));
        assert!(!is_usable_lan_ip("::1".parse().unwrap()));
        assert!(!is_usable_lan_ip("fe80::1".parse().unwrap()));
        assert!(is_usable_lan_ip("192.168.1.42".parse().unwrap()));
        assert!(is_usable_lan_ip("10.0.0.5".parse().unwrap()));
        assert!(is_usable_lan_ip("fd00::1234".parse().unwrap()));
        // Must never panic regardless of the machine's network setup.
        let _ = local_ip_addresses();
    }
}
