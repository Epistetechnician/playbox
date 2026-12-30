//! Keeps a provider attested while tasks use it: fresh evidence, pinned TLS and a signed receipt per answer. Request flow adapted (Apache-2.0) from https://github.com/nearai/nearai-red-sandbox/blob/d06d403/src/forwarder.rs

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderName, HeaderValue};
use sha2::{Digest, Sha256};

use crate::http::{NetHttp, SystemClock};
use crate::pin::{PinSet, Rejected};
use crate::receipt::{self, FetchError, SignaturePolicy};
use crate::{Attested, Error, Policy, Recording};

const LEARN_ATTEMPTS: usize = 3;
const RETRY_AFTER: Duration = Duration::from_secs(30);
const KEEP_EVIDENCE: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Settings {
    pub base_url: String,
    pub models: BTreeSet<String>,
    pub policy: Policy,
    pub max_age: Duration,
    pub evidence_dir: Option<PathBuf>,
}

pub trait Source: Send + Sync {
    fn attest(
        &self,
        settings: &Settings,
        rt: tokio::runtime::Handle,
    ) -> Result<(Attested, Recording), Error>;
}

struct Live;

impl Source for Live {
    fn attest(
        &self,
        s: &Settings,
        rt: tokio::runtime::Handle,
    ) -> Result<(Attested, Recording), Error> {
        let http = NetHttp::new(rt)?;
        crate::attest(&http, &SystemClock, &s.base_url, &s.models, &s.policy)
    }
}

struct Generation {
    until: Instant,
    attested: Attested,
    evidence_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proof {
    pub signing_key: String,
    pub signer: &'static str,
    pub evidence_sha256: String,
}

#[derive(Debug)]
pub enum SendError {
    Attestation(Error),
    Unreachable,
}

pub struct Session {
    settings: Settings,
    source: Arc<dyn Source>,
    roots: Arc<rustls::RootCertStore>,
    pins: Arc<PinSet>,
    generations: RwLock<Vec<Generation>>,
    attesting: tokio::sync::Mutex<()>,
    failed: Mutex<Option<(Instant, Error)>>,
}

impl Session {
    pub fn live(settings: Settings) -> Result<Self, String> {
        let roots = crate::pin::native_roots()?;
        Ok(Self::with_source(settings, Arc::new(Live), roots))
    }

    #[must_use]
    pub fn with_source(
        settings: Settings,
        source: Arc<dyn Source>,
        roots: Arc<rustls::RootCertStore>,
    ) -> Self {
        Self {
            settings,
            source,
            roots,
            pins: PinSet::new(),
            generations: RwLock::new(Vec::new()),
            attesting: tokio::sync::Mutex::new(()),
            failed: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// A client that completes TLS only with an attested key, checked on every connection. See https://docs.rs/rustls/latest/rustls/client/danger/trait.ServerCertVerifier.html
    pub fn client(
        &self,
        host: &str,
        addrs: &[SocketAddr],
        timeout: Duration,
    ) -> Result<reqwest::Client, String> {
        let tls = crate::pin::pinned_tls(self.roots.clone(), self.pins.clone())?;
        let mut b = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .no_proxy()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0)
            .connect_timeout(Duration::from_secs(10))
            .timeout(timeout);
        if host.parse::<std::net::IpAddr>().is_err() {
            b = b.resolve_to_addrs(host, addrs);
        }
        b.build().map_err(|e| format!("inference client: {e}"))
    }

    fn fresh(&self) -> bool {
        let now = Instant::now();
        self.generations
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|g| g.until > now)
    }

    /// Attests unless unexpired evidence is held. Every failure refuses. Rules: https://github.com/Epistetechnician/playbox/blob/main/docs/attested-inference.md
    pub async fn ensure(&self) -> Result<(), Error> {
        if self.fresh() {
            return Ok(());
        }
        let _one = self.attesting.lock().await;
        if self.fresh() {
            return Ok(());
        }
        self.attest_once().await
    }

    async fn attest_once(&self) -> Result<(), Error> {
        if let Some((at, e)) = &*self.failed.lock().unwrap_or_else(|e| e.into_inner())
            && at.elapsed() < RETRY_AFTER
        {
            return Err(e.clone());
        }
        let (source, settings) = (self.source.clone(), self.settings.clone());
        let started = Instant::now();
        let rt = tokio::runtime::Handle::current();
        let result = tokio::task::spawn_blocking(move || {
            let (attested, recording) = source.attest(&settings, rt)?;
            let attested = attested.require_trusted()?;
            let bytes = serde_json::to_vec(&recording)
                .map_err(|e| format!("encoding inference evidence: {e}"))?;
            let sha = hex::encode(Sha256::digest(&bytes));
            if let Some(dir) = &settings.evidence_dir {
                save(dir, &sha, &bytes)
                    .map_err(|e| format!("saving inference evidence in {}: {e}", dir.display()))?;
            }
            Ok::<_, Error>((attested, sha))
        })
        .await
        .unwrap_or_else(|_| Err(Error::Refused("attestation did not complete".into())));
        match result {
            Ok((attested, evidence_sha256)) => {
                let until = started + self.settings.max_age;
                let mut gens = self.generations.write().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                gens.retain(|g| g.until > now);
                self.pins.extend(&attested.fingerprints, until);
                gens.push(Generation {
                    until,
                    attested,
                    evidence_sha256,
                });
                *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = None;
                Ok(())
            }
            Err(e) => {
                self.fail(e.clone());
                Err(e)
            }
        }
    }

    fn fail(&self, e: Error) {
        *self.failed.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), e));
    }

    /// Drops all trust, so the next request must attest again. Used when a receipt is wrong: https://github.com/Epistetechnician/playbox/blob/main/docs/attested-inference.md
    pub fn forget(&self) {
        self.pins.clear();
        self.generations
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    async fn learn(&self, fp: [u8; 32]) -> Result<(), Error> {
        let _one = self.attesting.lock().await;
        for _ in 0..LEARN_ATTEMPTS {
            if self.pins.contains(&fp) {
                return Ok(());
            }
            self.attest_once().await?;
        }
        if self.pins.contains(&fp) {
            return Ok(());
        }
        let e = Error::Refused(format!(
            "the server's TLS key {} is not attested",
            hex::encode(fp)
        ));
        self.fail(e.clone());
        Err(e)
    }

    async fn rejected(&self, r: Rejected) -> Result<(), SendError> {
        match r {
            Rejected::Unpinned(fp) => self.learn(fp).await.map_err(SendError::Attestation),
            Rejected::Untrusted(_) => Err(SendError::Attestation(Error::Refused(format!(
                "{} does not chain to a trusted root",
                r.certificate()
            )))),
        }
    }

    /// Sends once, and once more if the server's TLS key was unknown and re-attesting covers it. A refused handshake carries no request bytes: https://www.rfc-editor.org/rfc/rfc8446#section-2
    pub async fn send(
        &self,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, SendError> {
        self.ensure().await.map_err(SendError::Attestation)?;
        match build().send().await {
            Ok(r) => return Ok(r),
            Err(e) if !e.is_connect() => return Err(SendError::Unreachable),
            Err(_) => {}
        }
        let Some(r) = self.pins.take_rejected() else {
            return Err(SendError::Unreachable);
        };
        self.rejected(r).await?;
        build().send().await.map_err(|_| SendError::Unreachable)
    }

    fn proof(&self, model: &str, key: &[u8; 32]) -> Option<Proof> {
        let now = Instant::now();
        let gens = self.generations.read().unwrap_or_else(|e| e.into_inner());
        gens.iter().rev().filter(|g| g.until > now).find_map(|g| {
            let signer = if g
                .attested
                .model_keys
                .get(model)
                .is_some_and(|k| k.contains(key))
            {
                "model"
            } else if g.attested.gateway_keys.contains(key) {
                "gateway"
            } else {
                return None;
            };
            Some(Proof {
                signing_key: hex::encode(key),
                signer,
                evidence_sha256: g.evidence_sha256.clone(),
            })
        })
    }

    /// Fetches the signed receipt for one answer and checks it covers exactly the bytes sent and received. Format: https://docs.near.ai/cloud/verification/chat
    pub async fn check(
        &self,
        client: &reqwest::Client,
        auth: (&HeaderName, &HeaderValue),
        ex: &receipt::Exchange,
        policy: SignaturePolicy,
    ) -> Result<Proof, String> {
        let fetch = || {
            receipt::fetch_receipt(
                client,
                &self.settings.base_url,
                auth,
                ex,
                policy,
                &self.pins,
            )
        };
        let r = match fetch().await {
            Err(FetchError::Rejected(r)) => {
                self.rejected(r).await.map_err(|e| match e {
                    SendError::Attestation(e) => e.to_string(),
                    SendError::Unreachable => "receipt fetch failed".into(),
                })?;
                fetch().await
            }
            other => other,
        }
        .map_err(|e| e.to_string())?
        .0;
        let key = receipt::receipt_key(&r)?;
        if self.proof(&ex.model, &key).is_none() {
            let _one = self.attesting.lock().await;
            self.attest_once().await.map_err(|e| e.to_string())?;
        }
        let proof = self
            .proof(&ex.model, &key)
            .ok_or_else(|| format!("receipt signing key {} is not attested", hex::encode(key)));
        let checked =
            proof.and_then(|p| receipt::check_receipt(&r, ex, &BTreeSet::from([key])).map(|_| p));
        if checked.is_err() {
            self.forget();
        }
        checked
    }
}

fn save(dir: &Path, sha: &str, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{sha}.{}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    std::io::Write::write_all(&mut opts.open(&tmp)?, bytes)?;
    std::fs::rename(&tmp, dir.join(format!("{sha}.json")))?;
    let mut old: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.len() == 69 && n.ends_with(".json")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    old.sort();
    let extra = old.len().saturating_sub(KEEP_EVIDENCE);
    for (_, p) in old.into_iter().take(extra) {
        std::fs::remove_file(p)?;
    }
    Ok(())
}
