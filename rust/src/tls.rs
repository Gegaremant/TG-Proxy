//! TLS-конфигурация клиента — порт utils.create_ssl_context() / set_x25519().
//!
//! Обычные соединения проверяют и цепочку, и имя хоста. Fronting
//! (SNI=sprinthost.ru при подключении к IP Telegram) проверяет только цепочку,
//! что соответствует check_hostname=False в Python.

use once_cell::sync::Lazy;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::ring;
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use std::sync::Arc;

fn root_store() -> RootCertStore {
    RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

/// Проверяет цепочку сертификатов, но НЕ имя хоста (fronting-режим).
#[derive(Debug)]
struct ChainOnlyVerifier {
    inner: Arc<WebPkiServerVerifier>,
    roots: Arc<RootCertStore>,
}

impl ChainOnlyVerifier {
    fn new(roots: Arc<RootCertStore>) -> Self {
        let inner = WebPkiServerVerifier::builder(roots.clone())
            .build()
            .expect("failed to build webpki verifier");
        ChainOnlyVerifier { inner, roots }
    }
}

impl ServerCertVerifier for ChainOnlyVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let cert = rustls::server::ParsedCertificate::try_from(end_entity)?;
        let algs = ring::default_provider()
            .signature_verification_algorithms
            .all;
        rustls::client::verify_server_cert_signed_by_trust_anchor(
            &cert,
            &self.roots,
            intermediates,
            now,
            algs,
        )?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

static ROOTS: Lazy<Arc<RootCertStore>> = Lazy::new(|| Arc::new(root_store()));

/// `check_hostname=true` → проверка цепочки + имени; `false` → только цепочка.
/// `alpn` задаёт список протоколов (например `["h2"]`).
pub fn client_config(check_hostname: bool, alpn: &[&str]) -> Arc<ClientConfig> {
    let roots = ROOTS.clone();
    let mut cfg = if check_hostname {
        let verifier = WebPkiServerVerifier::builder(roots)
            .build()
            .expect("failed to build webpki verifier");
        ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth()
    } else {
        ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(ChainOnlyVerifier::new(roots)))
            .with_no_client_auth()
    };
    if !alpn.is_empty() {
        cfg.alpn_protocols = alpn.iter().map(|s| s.as_bytes().to_vec()).collect();
    }
    Arc::new(cfg)
}
