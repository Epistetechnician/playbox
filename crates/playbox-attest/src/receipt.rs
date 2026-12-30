//! Signed per-response receipts. Adapted (Apache-2.0) from https://github.com/nearai/nearai-red-sandbox/blob/d06d403/src/forwarder/signature.rs

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;

use crate::pin::{PinSet, Rejected};
use crate::report::hex32;

pub const MAX_RECEIPT_BYTES: usize = 16 << 10;
pub const MAX_ID_SCAN_BYTES: usize = 16 << 20;

#[derive(Debug, Clone, Deserialize)]
pub struct Receipt {
    pub text: String,
    pub signature: String,
    pub signing_address: String,
    pub signing_algo: String,
    #[serde(default)]
    pub signature_kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exchange {
    pub model: String,
    pub chat_id: String,
    pub streamed: bool,
    pub request_sha256: [u8; 32],
    pub response_sha256: [u8; 32],
}

pub fn usable_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

use crate::json::top_level_string;

pub fn chat_id_from_json(body: &[u8]) -> Option<String> {
    top_level_string(body, "id")
}

#[derive(Debug, Default)]
pub struct SseId {
    line: Vec<u8>,
    data: Option<Vec<u8>>,
    id: Option<String>,
    done: bool,
}

impl SseId {
    pub fn push(&mut self, chunk: &[u8]) {
        for &b in chunk {
            if self.done {
                return;
            }
            if b == b'\n' {
                let mut line = std::mem::take(&mut self.line);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                self.line_done(&line);
            } else {
                self.line.push(b);
                if self.line.len() + self.data.as_ref().map_or(0, Vec::len) > MAX_ID_SCAN_BYTES {
                    self.give_up();
                }
            }
        }
    }

    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    fn give_up(&mut self) {
        self.done = true;
        self.line = Vec::new();
        self.data = None;
    }

    fn line_done(&mut self, line: &[u8]) {
        if line.is_empty() {
            if let Some(data) = self.data.take()
                && serde_json::from_slice::<serde::de::IgnoredAny>(&data).is_ok()
            {
                self.id = chat_id_from_json(&data);
                self.give_up();
            }
            return;
        }
        let Some(value) = line.strip_prefix(b"data:") else {
            return;
        };
        let value = value.strip_prefix(b" ").unwrap_or(value);
        match &mut self.data {
            Some(data) => {
                data.push(b'\n');
                data.extend_from_slice(value);
            }
            None => self.data = Some(value.to_vec()),
        }
    }
}

pub fn check_receipt(
    r: &Receipt,
    ex: &Exchange,
    keys: &BTreeSet<[u8; 32]>,
) -> Result<[u8; 32], String> {
    if r.signing_algo != "ed25519" {
        return Err(format!(
            "receipt signing_algo is {:?}, not ed25519",
            short(&r.signing_algo)
        ));
    }
    let parts: Vec<&str> = r.text.split(':').collect();
    let (req, resp) = match parts.as_slice() {
        [model, req, resp] => {
            if *model != ex.model {
                return Err(format!(
                    "receipt text names model {:?}, the request was for {:?}",
                    short(model),
                    ex.model
                ));
            }
            (*req, *resp)
        }
        [req, resp] => (*req, *resp),
        _ => {
            return Err(format!(
                "receipt text has {} parts, expected <model>:<request>:<response>",
                parts.len()
            ));
        }
    };
    if hex32(req).ok() != Some(ex.request_sha256) {
        return Err("receipt request hash does not match the request sent".into());
    }
    if hex32(resp).ok() != Some(ex.response_sha256) {
        return Err("receipt response hash does not match the response relayed".into());
    }
    let key = receipt_key(r)?;
    if !keys.contains(&key) {
        return Err(format!(
            "receipt signing key {} is not attested for model {:?} or its gateway",
            hex::encode(key),
            ex.model
        ));
    }
    let sig = r.signature.strip_prefix("0x").unwrap_or(&r.signature);
    let sig: [u8; 64] = hex::decode(sig)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or("receipt signature is not 64 hex bytes")?;
    let verifying = VerifyingKey::from_bytes(&key).map_err(|_| {
        format!(
            "receipt signing key {} is not a valid ed25519 key",
            hex::encode(key)
        )
    })?;
    verifying
        .verify_strict(r.text.as_bytes(), &Signature::from_bytes(&sig))
        .map_err(|_| "receipt signature does not verify".to_string())?;
    Ok(key)
}

pub fn receipt_key(r: &Receipt) -> Result<[u8; 32], String> {
    hex32(&r.signing_address).map_err(|e| format!("receipt signing_address: {e}"))
}

fn short(s: &str) -> String {
    s.chars().take(64).collect()
}

#[derive(Debug, Clone, Copy)]
pub struct SignaturePolicy {
    pub window: Duration,
    pub first_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for SignaturePolicy {
    fn default() -> Self {
        Self {
            window: Duration::from_secs(10),
            first_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    Rejected(Rejected),
    Failed(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Rejected(r @ Rejected::Unpinned(_)) => {
                write!(f, "signature fetch: {} is not attested", r.certificate())
            }
            FetchError::Rejected(r @ Rejected::Untrusted(_)) => write!(
                f,
                "signature fetch: {} does not chain to a trusted root",
                r.certificate()
            ),
            FetchError::Failed(reason) => f.write_str(reason),
        }
    }
}

impl From<String> for FetchError {
    fn from(reason: String) -> Self {
        FetchError::Failed(reason)
    }
}

pub async fn fetch_receipt(
    client: &reqwest::Client,
    upstream: &str,
    auth: (&reqwest::header::HeaderName, &reqwest::header::HeaderValue),
    ex: &Exchange,
    policy: SignaturePolicy,
    pins: &PinSet,
) -> Result<(Receipt, Duration), FetchError> {
    if !usable_id(&ex.chat_id) {
        return Err("signature fetch: unusable chat ID".to_string().into());
    }
    let start = Instant::now();
    let deadline = start + policy.window;
    let url = format!(
        "{}/signature/{}",
        upstream.trim_end_matches('/'),
        ex.chat_id
    );
    let mut backoff = policy.first_backoff;
    let mut last = String::from("no attempt");
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "no signature within {} ms (last: {last})",
                policy.window.as_millis()
            )
            .into());
        }
        let attempt = client
            .get(&url)
            .query(&[("model", ex.model.as_str()), ("signing_algo", "ed25519")])
            .header(auth.0.clone(), auth.1.clone())
            .timeout(remaining)
            .send()
            .await;
        match attempt {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    let body = read_capped(resp, MAX_RECEIPT_BYTES).await?;
                    let receipt = serde_json::from_slice::<Receipt>(&body)
                        .map_err(|_| "signature fetch: the answer is not a receipt".to_string())?;
                    return Ok((receipt, start.elapsed()));
                }
                let code = status.as_u16();
                if code == 404 || code == 429 || status.is_server_error() {
                    last = format!("HTTP {code}");
                } else {
                    return Err(format!("signature fetch: HTTP {code}").into());
                }
            }
            Err(e) => {
                if let Some(r) = pins.take_rejected() {
                    return Err(FetchError::Rejected(r));
                }
                last = if e.is_timeout() {
                    "timed out"
                } else {
                    "request failed"
                }
                .into();
            }
        }
        let pause = backoff.min(deadline.saturating_duration_since(Instant::now()));
        tokio::time::sleep(pause).await;
        backoff = (backoff * 2).min(policy.max_backoff);
    }
}

async fn read_capped(mut resp: reqwest::Response, cap: usize) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > cap {
                    return Err(format!("signature fetch: receipt over {cap} bytes"));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(_) => return Err("signature fetch: reading the receipt failed".into()),
        }
    }
}
