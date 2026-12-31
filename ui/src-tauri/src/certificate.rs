//! Engines that made their certificate themselves (ADR-016).
//!
//! No authority vouches for such a certificate. The user compares its fingerprint
//! once, and from then on the app accepts this certificate and no other.

use std::sync::{Arc, OnceLock};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{self, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

/// Accepts the certificate with this fingerprint. Name and dates do not matter:
/// the machine may move, and the user has compared the certificate itself.
#[derive(Debug)]
struct OnlyThis {
    /// Without one, no certificate is accepted.
    fingerprint: Option<String>,
    seen: Arc<OnceLock<String>>,
    provider: Arc<CryptoProvider>,
}

/// TLS settings that accept only the certificate with this fingerprint.
pub fn accept_only(fingerprint: &str) -> Result<ClientConfig, String> {
    config(Some(fingerprint), Arc::default())
}

/// The fingerprint of the certificate at this address, which gets no request.
pub async fn fingerprint_at(address: &str, timeout: std::time::Duration) -> Option<String> {
    let seen = Arc::default();
    let http = reqwest::Client::builder()
        .use_preconfigured_tls(config(None, Arc::clone(&seen)).ok()?)
        .no_proxy()
        .timeout(timeout)
        .build()
        .ok()?;
    // Fails in the handshake, after the certificate has been seen.
    let _ = http.get(address).send().await;
    seen.get().cloned()
}

fn config(fingerprint: Option<&str>, seen: Arc<OnceLock<String>>) -> Result<ClientConfig, String> {
    let provider = Arc::new(crypto::aws_lc_rs::default_provider());
    let verifier = OnlyThis {
        fingerprint: fingerprint.map(str::to_string),
        seen,
        provider: Arc::clone(&provider),
    };
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth())
}

impl ServerCertVerifier for OnlyThis {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest = Sha256::digest(certificate);
        let bytes: Vec<String> = digest.iter().map(|byte| format!("{byte:02X}")).collect();
        let found = bytes.join(":");
        let accepted = self.fingerprint.as_ref() == Some(&found);
        let _ = self.seen.set(found);
        if accepted {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(CertificateError::ApplicationVerificationFailure.into())
        }
    }

    // The signature proves that the server has the key of the certificate.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        crypto::verify_tls12_signature(message, certificate, signature, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        crypto::verify_tls13_signature(message, certificate, signature, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::ServerConfig;

    use super::*;
    use crate::engine_client::Target;
    use crate::engine_client::tests::response;
    use crate::probe::{Probe, probe};

    /// An engine with a certificate it made itself. Answers every request
    /// like one the caller may manage.
    async fn engine_with_own_certificate() -> String {
        let made = rcgen::generate_simple_self_signed(["elsewhere".to_string()]).unwrap();
        let key = made.signing_key.serialize_der().try_into().unwrap();
        let provider = Arc::new(crypto::aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![made.cert.der().clone()], key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("https://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    continue;
                };
                let _ = stream.read(&mut [0; 4096]).await;
                let answer = response("200 OK", r#"{"version":"0.3.3"}"#);
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        address
    }

    async fn probe_at(address: &str, certificate: Option<&str>) -> Probe {
        probe(&Target::new(address, certificate, Some("s3cret".into())).unwrap()).await
    }

    #[tokio::test]
    async fn only_the_certificate_the_user_compared_is_accepted() {
        let address = engine_with_own_certificate().await;
        let other = engine_with_own_certificate().await;

        let refused = probe_at(&address, None).await;
        let Probe::CertificateRefused { fingerprint, .. } = refused else {
            panic!("{refused:?}");
        };
        let trusted = fingerprint.expect("a fingerprint to compare");
        assert_eq!(trusted.split(':').count(), 32);

        let works = probe_at(&address, Some(&trusted)).await;
        assert!(matches!(works, Probe::Manages { .. }), "{works:?}");

        let impostor = probe_at(&other, Some(&trusted)).await;
        let Probe::CertificateRefused { fingerprint, .. } = impostor else {
            panic!("{impostor:?}");
        };
        assert_ne!(fingerprint.unwrap(), trusted);
    }

    #[tokio::test]
    async fn an_address_without_https_has_no_fingerprint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("https://{}", listener.local_addr().unwrap());
        drop(listener);
        assert_eq!(fingerprint_at(&address, Duration::from_secs(5)).await, None);
    }
}
