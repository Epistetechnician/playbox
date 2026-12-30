//! TLS pinned to attested public keys. Adapted (Apache-2.0) from https://github.com/nearai/nearai-red-sandbox/blob/d06d403/src/forwarder/pin.rs

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{Resumption, WebPkiServerVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, Error, SignatureScheme};
use sha2::{Digest, Sha256};

pub fn spki_sha256(cert: &CertificateDer<'_>) -> Option<[u8; 32]> {
    let ee = webpki::EndEntityCert::try_from(cert).ok()?;
    let spki = ee.subject_public_key_info();
    Some(Sha256::digest(spki.as_ref()).into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    Unpinned([u8; 32]),
    Untrusted(Option<[u8; 32]>),
}

impl Rejected {
    pub fn certificate(&self) -> String {
        let fp = match self {
            Rejected::Unpinned(fp) => Some(fp),
            Rejected::Untrusted(fp) => fp.as_ref(),
        };
        match fp {
            Some(fp) => format!(
                "upstream certificate with public key sha256 {}",
                hex::encode(fp)
            ),
            None => "upstream certificate that does not parse".to_string(),
        }
    }
}

pub struct PinSet {
    pins: RwLock<BTreeMap<[u8; 32], Instant>>,
    last: Mutex<Option<Rejected>>,
}

impl std::fmt::Debug for PinSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinSet")
            .field("pins", &self.pins.read().map(|p| p.len()).unwrap_or(0))
            .finish_non_exhaustive()
    }
}

impl PinSet {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            pins: RwLock::new(BTreeMap::new()),
            last: Mutex::new(None),
        })
    }

    pub fn extend(&self, more: &BTreeSet<[u8; 32]>, until: Instant) {
        let now = Instant::now();
        let mut pins = self.pins.write().unwrap_or_else(|e| e.into_inner());
        pins.retain(|_, t| *t > now);
        for fp in more {
            pins.insert(*fp, until);
        }
    }

    pub fn clear(&self) {
        self.pins.write().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn contains(&self, fp: &[u8; 32]) -> bool {
        self.pins
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(fp)
            .is_some_and(|until| *until > Instant::now())
    }

    pub fn take_rejected(&self) -> Option<Rejected> {
        self.last.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn reject(&self, r: Rejected) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
    }
}

#[derive(Debug)]
pub struct PinnedVerifier {
    webpki: Arc<WebPkiServerVerifier>,
    pins: Arc<PinSet>,
}

impl PinnedVerifier {
    pub fn new(roots: Arc<rustls::RootCertStore>, pins: Arc<PinSet>) -> Result<Self, String> {
        let webpki = WebPkiServerVerifier::builder_with_provider(roots, Arc::new(provider()))
            .build()
            .map_err(|e| format!("inference TLS: certificate verifier: {e}"))?;
        Ok(Self { webpki, pins })
    }
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let fp = spki_sha256(end_entity);
        if let Err(e) = self.webpki.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            self.pins.reject(Rejected::Untrusted(fp));
            return Err(e);
        }
        let Some(fp) = fp else {
            self.pins.reject(Rejected::Untrusted(None));
            return Err(Error::InvalidCertificate(CertificateError::BadEncoding));
        };
        if !self.pins.contains(&fp) {
            self.pins.reject(Rejected::Unpinned(fp));
            return Err(Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}

fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

pub fn native_roots() -> Result<Arc<rustls::RootCertStore>, String> {
    let loaded = rustls_native_certs::load_native_certs();
    let mut store = rustls::RootCertStore::empty();
    store.add_parsable_certificates(loaded.certs);
    if store.is_empty() {
        return Err(format!(
            "inference TLS: no usable system trust roots ({} load errors)",
            loaded.errors.len()
        ));
    }
    Ok(Arc::new(store))
}

pub fn pinned_tls(
    roots: Arc<rustls::RootCertStore>,
    pins: Arc<PinSet>,
) -> Result<rustls::ClientConfig, String> {
    let verifier = PinnedVerifier::new(roots, pins)?;
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("inference TLS: TLS versions: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    cfg.resumption = Resumption::disabled();
    cfg.alpn_protocols = Vec::new();
    cfg.enable_early_data = false;
    Ok(cfg)
}
