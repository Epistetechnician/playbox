//! Attested upstreams: the prompt goes only to an attested server, and the task gets only signed answers. Design and limits: https://github.com/Epistetechnician/playbox/blob/main/docs/attested-inference.md

use super::{
    response_head, write_error, EgressLogEntry, EgressUpstream, PreparedUpstream, SharedState,
    TOTAL_REQ_TIMEOUT,
};
use crate::membrane::MembraneEgressConfig;
use anyhow::{anyhow, bail, Result};
use playbox_attest::receipt::{chat_id_from_json, usable_id, Exchange, SignaturePolicy, SseId};
use playbox_attest::session::{SendError, Session, Settings};
use playbox_attest::{json::top_level_string, Build, Policy};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const COMPLETIONS: &str = "/chat/completions";
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_AGE_SECS: std::ops::RangeInclusive<u64> = 60..=86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    NearAi,
}

fn default_max_age() -> u64 {
    3600
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttestConfig {
    pub provider: Provider,
    pub models: BTreeSet<String>,
    #[serde(default)]
    pub trust: BTreeSet<Build>,
    #[serde(default)]
    pub allow_tcb_out_of_date: bool,
    #[serde(default = "default_max_age")]
    pub max_age_secs: u64,
    #[serde(default)]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttestedCall {
    pub model: String,
    pub verified: bool,
    pub request_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_sha256: Option<String>,
}

fn sessions() -> &'static Mutex<HashMap<Settings, Arc<Session>>> {
    static SESSIONS: OnceLock<Mutex<HashMap<Settings, Arc<Session>>>> = OnceLock::new();
    SESSIONS.get_or_init(Mutex::default)
}

pub(super) fn test_loopback(addr: &SocketAddr, u: &EgressUpstream) -> bool {
    cfg!(test) && u.attest.is_some() && addr.ip().is_loopback()
}

impl AttestConfig {
    pub(super) fn validate(
        &self,
        u: &EgressUpstream,
        membrane: Option<&MembraneEgressConfig>,
    ) -> Result<()> {
        if u.insecure_http || !u.base.starts_with("https://") {
            bail!("the base URL must be https:// without insecure_http");
        }
        match u.allow_paths.as_slice() {
            [p] if p.ends_with(COMPLETIONS) => {}
            _ => bail!("allow_paths must be exactly one path ending in {COMPLETIONS}: only those answers are signed"),
        }
        if self.models.is_empty() || self.models.iter().any(|m| m.is_empty() || m.contains(':')) {
            bail!("models must list exact model names, without ':'");
        }
        if !MAX_AGE_SECS.contains(&self.max_age_secs) {
            bail!("max_age_secs must be between 60 and 86400");
        }
        for b in &self.trust {
            b.validate().map_err(anyhow::Error::msg)?;
        }
        if membrane.is_some_and(|m| m.ohttp_relay.is_some()) {
            bail!("an OHTTP relay cannot carry attested calls: it would end the pinned TLS connection");
        }
        Ok(())
    }

    /// What to attest for `u`. See https://github.com/Epistetechnician/playbox/blob/main/docs/attested-inference.md
    pub fn settings(&self, u: &EgressUpstream, log_file: Option<&Path>) -> Result<Settings> {
        let path = u
            .allow_paths
            .first()
            .and_then(|p| p.strip_suffix(COMPLETIONS))
            .ok_or_else(|| anyhow!("allow_paths must end in {COMPLETIONS}"))?;
        Ok(Settings {
            base_url: format!("{}{path}", u.base.trim_end_matches('/')),
            models: self.models.clone(),
            policy: Policy {
                trust: self.trust.clone(),
                allow_tcb_out_of_date: self.allow_tcb_out_of_date,
            },
            max_age: Duration::from_secs(self.max_age_secs),
            evidence_dir: self.evidence_dir.clone().or_else(|| {
                log_file
                    .and_then(Path::parent)
                    .map(|d| d.join("inference-evidence"))
            }),
        })
    }

    pub(super) async fn start(
        &self,
        u: &EgressUpstream,
        log_file: Option<&Path>,
    ) -> Result<Upstream> {
        let settings = self.settings(u, log_file)?;
        let known = sessions()
            .lock()
            .map_err(|_| anyhow!("attestation state is poisoned"))?
            .get(&settings)
            .cloned();
        let session = match known {
            Some(s) => s,
            None => {
                let made = Arc::new(Session::live(settings.clone()).map_err(anyhow::Error::msg)?);
                sessions()
                    .lock()
                    .map_err(|_| anyhow!("attestation state is poisoned"))?
                    .entry(settings)
                    .or_insert(made)
                    .clone()
            }
        };
        session
            .ensure()
            .await
            .map_err(|e| anyhow!("not attested: {e} (see `playbox inference check`)"))?;
        Ok(Upstream {
            session,
            models: self.models.clone(),
            stream: self.stream,
            stopped: AtomicBool::new(false),
        })
    }
}

pub(super) struct Upstream {
    session: Arc<Session>,
    models: BTreeSet<String>,
    stream: bool,
    stopped: AtomicBool,
}

impl Upstream {
    pub(super) fn client(&self, host: &str, addrs: &[SocketAddr]) -> Result<reqwest::Client> {
        self.session
            .client(host, addrs, TOTAL_REQ_TIMEOUT)
            .map_err(anyhow::Error::msg)
    }
}

pub(super) struct Call<'a> {
    pub state: &'a SharedState,
    pub up: &'a PreparedUpstream,
    pub att: &'a Upstream,
    pub url: url::Url,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
    pub started: Instant,
    pub entry: EgressLogEntry,
}

/// Writes the log line even if the request is cut off, and then stops the upstream if the task already read unverified bytes. See https://doc.rust-lang.org/std/ops/trait.Drop.html
struct Pending<'a> {
    state: &'a SharedState,
    att: &'a Upstream,
    started: Instant,
    entry: Option<EgressLogEntry>,
    exposed: bool,
}

impl Pending<'_> {
    fn entry(&mut self) -> Option<&mut EgressLogEntry> {
        self.entry.as_mut()
    }

    fn close(&mut self) {
        if let Some(mut e) = self.entry.take() {
            e.duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.state.record(e);
        }
    }

    async fn refuse(&mut self, stream: &mut TcpStream, status: u16, why: &str) {
        let sent = write_error(stream, status, why).await;
        self.fail(status, why, sent);
    }

    fn fail(&mut self, status: u16, why: &str, resp_bytes: u64) {
        if let Some(e) = self.entry() {
            e.status = status;
            e.resp_bytes = resp_bytes;
            e.denied = Some(why.into());
        }
        self.close();
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.exposed {
            self.att.stopped.store(true, Ordering::SeqCst);
        }
        if self.entry.is_some() {
            self.fail(502, "attested_request_cut_off", 0);
        }
    }
}

fn is_encoded(h: &HeaderMap) -> bool {
    h.get_all(CONTENT_ENCODING)
        .iter()
        .any(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
}

fn is_event_stream(h: &HeaderMap) -> bool {
    h.get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"))
}

fn sha(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(super) async fn serve(stream: &mut TcpStream, call: Call<'_>) {
    let Call {
        state,
        up,
        att,
        url,
        mut headers,
        body,
        started,
        entry,
    } = call;
    let post = entry.method == "POST";
    let mut p = Pending {
        state,
        att,
        started,
        entry: Some(entry),
        exposed: false,
    };
    if att.stopped.load(Ordering::SeqCst) {
        return p
            .refuse(stream, 502, "stopped_after_unverified_answer")
            .await;
    }
    if !post {
        return p.refuse(stream, 405, "method_not_allowed").await;
    }
    if url.query().is_some() {
        return p.refuse(stream, 400, "query_not_signed").await;
    }
    let Some(model) = top_level_string(&body, "model").filter(|m| att.models.contains(m)) else {
        return p.refuse(stream, 403, "model_not_attested").await;
    };
    let request_sha256 = sha(&body);
    if let Some(e) = p.entry() {
        e.attested = Some(AttestedCall {
            model: model.clone(),
            verified: false,
            request_sha256: hex(&request_sha256),
            response_sha256: None,
            signer: None,
            signing_key: None,
            evidence_sha256: None,
        });
    }
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));

    let sent = att
        .session
        .send(|| {
            up.client
                .post(url.clone())
                .headers(headers.clone())
                .body(body.clone())
        })
        .await;
    let mut resp = match sent {
        Ok(r) => r,
        Err(SendError::Unreachable) => {
            return p.refuse(stream, 502, "upstream_unreachable").await;
        }
        Err(SendError::Attestation(e)) => {
            eprintln!("egress: request refused, provider not attested: {e}");
            return p.refuse(stream, 502, "provider_not_attested").await;
        }
    };

    let status = resp.status();
    if is_encoded(resp.headers()) {
        return p.refuse(stream, 502, "encoded_answer").await;
    }
    let head = response_head(status.as_u16(), resp.headers());
    let sse = is_event_stream(resp.headers());
    let live = att.stream && status.is_success();
    if live {
        p.exposed = true;
        let _ = stream.write_all(head.as_bytes()).await;
    }

    let mut hasher = Sha256::new();
    let mut ids = SseId::default();
    let mut held: Vec<u8> = Vec::new();
    let mut whole: Vec<u8> = Vec::new();
    let mut total = 0usize;
    loop {
        let chunk = match resp.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(_) if live => return p.fail(502, "answer_cut_off", total as u64),
            Err(_) => return p.refuse(stream, 502, "answer_cut_off").await,
        };
        total += chunk.len();
        if total > MAX_RESPONSE_BYTES {
            if live {
                return p.fail(502, "answer_too_large", total as u64);
            }
            return p.refuse(stream, 502, "answer_too_large").await;
        }
        hasher.update(&chunk);
        if sse {
            ids.push(&chunk);
        } else {
            whole.extend_from_slice(&chunk);
        }
        if live {
            let _ = stream.write_all(&held).await;
            let _ = stream.flush().await;
            held.clear();
        }
        held.extend_from_slice(&chunk);
    }

    let response_sha256: [u8; 32] = hasher.finalize().into();
    if let Some(e) = p.entry() {
        e.status = status.as_u16();
        e.resp_bytes = total as u64;
        if let Some(a) = &mut e.attested {
            a.response_sha256 = Some(hex(&response_sha256));
        }
    }
    if status.is_success() {
        let chat_id = if sse {
            ids.id().map(str::to_string)
        } else {
            chat_id_from_json(&whole)
        };
        let checked = match chat_id.filter(|i| usable_id(i)) {
            None => Err("the answer has no usable id to fetch its receipt with".to_string()),
            Some(chat_id) => {
                let ex = Exchange {
                    model,
                    chat_id,
                    streamed: sse,
                    request_sha256,
                    response_sha256,
                };
                let auth = (&up.auth_header, &up.auth_value);
                att.session
                    .check(&up.client, auth, &ex, SignaturePolicy::default())
                    .await
            }
        };
        match checked {
            Ok(proof) => {
                if let Some(a) = p.entry().and_then(|e| e.attested.as_mut()) {
                    a.verified = true;
                    a.signer = Some(proof.signer.into());
                    a.signing_key = Some(proof.signing_key);
                    a.evidence_sha256 = Some(proof.evidence_sha256);
                }
                p.exposed = false;
            }
            Err(why) => {
                eprintln!("egress: answer withheld, not verified: {why}");
                if live {
                    let _ = stream.shutdown().await;
                    return p.fail(502, "answer_not_verified", total as u64);
                }
                return p.refuse(stream, 502, "answer_not_verified").await;
            }
        }
    }
    if !live {
        let _ = stream.write_all(head.as_bytes()).await;
    }
    let _ = stream.write_all(&held).await;
    let _ = stream.shutdown().await;
    p.close();
}

#[cfg(test)]
mod tests;
