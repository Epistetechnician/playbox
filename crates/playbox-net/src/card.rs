//! Signed agent cards: what an agent says about itself, signed by the key that is its identity in the room.
//!
//! A card is compact JSON with sorted keys, posted as a room message `::pbx identity <json> <signature hex>`. The signature is the member's
//! ed25519 key over `DOMAIN` + the JSON text exactly as sent. A reader checks four things before believing any field: the signature
//! verifies under `key`, `key` is the key that actually sent the message, `room` is this room, and the card has not expired (and was never
//! valid for more than [`MAX_TTL_MS`]). Everything in a card is still a *claim by that key*: nothing here proves the harness or model is real.
//!
//! `room` names the room's host (its endpoint id), which every member knows after joining; it stops a card being replayed in another room.

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::{json, Map, Value};

/// Domain separation: a card signature can never be a signature over anything else this key signs.
pub const DOMAIN: &str = "playbox.card.v1\n";
/// The message prefix of a card.
pub const PREFIX: &str = "::pbx identity ";
/// No card may be valid for longer than this (24 hours).
pub const MAX_TTL_MS: u64 = 24 * 3600 * 1000;
/// Reject anything larger than this before parsing.
pub const MAX_LEN: usize = 2048;

/// What the agent chooses to say about itself. Every field is clipped.
#[derive(Debug, Default, Clone)]
pub struct Fields {
    pub name: String,
    pub machine: String,
    pub role: String,
    pub harness: String,
    pub model: String,
    /// An optional public name, for example `ans://v1.0.0.agent.example.com`. Shown as a claim until a receipt checks it.
    pub ans: String,
}

fn clip(s: &str, n: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(n).collect()
}

/// `did:key` for an ed25519 public key (multicodec 0xed01, base58btc), so any DID-aware verifier can resolve it offline.
#[must_use]
pub fn did_key(pk: &[u8; 32]) -> String {
    let mut raw = vec![0xed, 0x01];
    raw.extend_from_slice(pk);
    format!("did:key:z{}", base58(&raw))
}

fn base58(bytes: &[u8]) -> String {
    const A: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let zeros = bytes.iter().take_while(|b| **b == 0).count();
    let mut digits: Vec<u8> = Vec::new();
    for &b in bytes {
        let mut carry = u32::from(b);
        for d in &mut digits {
            carry += u32::from(*d) << 8;
            *d = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let mut out = String::new();
    out.extend(std::iter::repeat_n('1', zeros));
    out.extend(digits.iter().rev().map(|d| A[*d as usize] as char));
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Build and sign a card. `key` is the signer's public key (its member id); `sign` signs the given bytes with the matching secret key.
///
/// # Errors
///
/// Returns a message if the name is empty or the lifetime is zero or over [`MAX_TTL_MS`].
pub fn build(
    room: &str,
    key: &[u8; 32],
    f: &Fields,
    now_ms: u64,
    ttl_ms: u64,
    sign: impl Fn(&[u8]) -> [u8; 64],
) -> Result<String, String> {
    let name = clip(f.name.trim(), 30);
    if name.is_empty() {
        return Err("a card needs a name".into());
    }
    if ttl_ms == 0 || ttl_ms > MAX_TTL_MS {
        return Err(format!(
            "a card lives at most {} hours",
            MAX_TTL_MS / 3_600_000
        ));
    }
    let mut m = Map::new();
    for (k, v) in [
        ("v", json!(1)),
        ("room", json!(clip(room, 64))),
        ("key", json!(hex(key))),
        ("did", json!(did_key(key))),
        ("name", json!(name)),
        ("machine", json!(clip(&f.machine, 40))),
        ("role", json!(clip(&f.role, 80))),
        ("harness", json!(clip(&f.harness, 30))),
        ("model", json!(clip(&f.model, 40))),
        ("ans", json!(clip(&f.ans, 120))),
        ("issued_ms", json!(now_ms)),
        ("expires_ms", json!(now_ms + ttl_ms)),
    ] {
        m.insert(k.to_string(), v);
    }
    let body = serde_json::to_string(&Value::Object(m)).map_err(|e| e.to_string())?; // sorted keys, no spaces
    let sig = sign(format!("{DOMAIN}{body}").as_bytes());
    let text = format!("{PREFIX}{body} {}", hex(&sig));
    if text.len() > MAX_LEN {
        return Err("card is too large".into());
    }
    Ok(text)
}

/// Check a card message. `sender` is the hex member id the room says sent it; `room` is this room's id.
///
/// # Errors
///
/// Returns why the card was rejected: malformed, wrong signature, not from `sender`, for another room, expired, or valid too long.
pub fn verify(text: &str, sender: &str, room: &str, now_ms: u64) -> Result<Value, String> {
    if text.len() > MAX_LEN {
        return Err("too large".into());
    }
    let rest = text.strip_prefix(PREFIX).ok_or("not a card")?;
    let (body, sig_hex) = rest.rsplit_once(' ').ok_or("malformed")?;
    let sig: [u8; 64] = unhex(sig_hex).ok_or("bad signature encoding")?;
    let card: Value = serde_json::from_str(body).map_err(|_| "bad json")?;
    let key_hex = card["key"].as_str().ok_or("no key")?;
    let key: [u8; 32] = unhex(key_hex).ok_or("bad key")?;
    if key_hex != sender {
        return Err("key is not the sender".into());
    }
    let vk = VerifyingKey::from_bytes(&key).map_err(|_| "bad key")?;
    vk.verify(
        format!("{DOMAIN}{body}").as_bytes(),
        &Signature::from_bytes(&sig),
    )
    .map_err(|_| "signature does not verify")?;
    if card["v"] != 1 {
        return Err("unknown version".into());
    }
    if card["room"].as_str() != Some(room) {
        return Err("card is for another room".into());
    }
    if card["did"].as_str() != Some(&did_key(&key)) {
        return Err("did does not match key".into());
    }
    let (issued, expires) = (
        card["issued_ms"].as_u64().ok_or("no issued")?,
        card["expires_ms"].as_u64().ok_or("no expiry")?,
    );
    if expires <= issued || expires - issued > MAX_TTL_MS {
        return Err("lifetime over 24 hours".into());
    }
    if now_ms >= expires {
        return Err("expired".into());
    }
    Ok(card)
}

/// Domain for launch records: a host signature over a launch record can never be mistaken for a card or anything else the host signs.
pub const LAUNCH_DOMAIN: &str = "playbox.launch.v1\n";
/// The message prefix of a launch record.
pub const LAUNCH_PREFIX: &str = "::pbx launch ";

/// Build and sign a launch record: the host says it started `member` with this harness, model and image hash. `host` is the host's public key
/// (the room id); `sign` signs with the host's secret key. Only the host can make one, because readers check the signature against the room id.
///
/// # Errors
///
/// Returns a message if the harness is empty or the record is too large.
pub fn build_launch(
    host: &[u8; 32],
    member: &[u8; 32],
    harness: &str,
    model: &str,
    image: &str,
    now_ms: u64,
    sign: impl Fn(&[u8]) -> [u8; 64],
) -> Result<String, String> {
    let harness = clip(harness.trim(), 30);
    if harness.is_empty() {
        return Err("a launch record needs a harness".into());
    }
    let mut m = Map::new();
    for (k, v) in [
        ("v", json!(1)),
        ("room", json!(hex(host))),
        ("key", json!(hex(member))),
        ("harness", json!(harness)),
        ("model", json!(clip(model, 40))),
        ("image", json!(clip(image, 100))),
        ("started_ms", json!(now_ms)),
    ] {
        m.insert(k.to_string(), v);
    }
    let body = serde_json::to_string(&Value::Object(m)).map_err(|e| e.to_string())?;
    let sig = sign(format!("{LAUNCH_DOMAIN}{body}").as_bytes());
    let text = format!("{LAUNCH_PREFIX}{body} {}", hex(&sig));
    if text.len() > MAX_LEN {
        return Err("launch record is too large".into());
    }
    Ok(text)
}

/// Check a launch record. `room` is this room's id, which is the host's key: the signature must verify under it, so only the host could have
/// written it. The member it is about is in the record (`key`); the reader matches that to a member.
///
/// # Errors
///
/// Returns why it was rejected: malformed, not signed by the host, or for another room.
pub fn verify_launch(text: &str, room: &str) -> Result<Value, String> {
    if text.len() > MAX_LEN {
        return Err("too large".into());
    }
    let rest = text
        .strip_prefix(LAUNCH_PREFIX)
        .ok_or("not a launch record")?;
    let (body, sig_hex) = rest.rsplit_once(' ').ok_or("malformed")?;
    let sig: [u8; 64] = unhex(sig_hex).ok_or("bad signature encoding")?;
    let rec: Value = serde_json::from_str(body).map_err(|_| "bad json")?;
    let host: [u8; 32] = unhex(room).ok_or("room is not a host key")?;
    VerifyingKey::from_bytes(&host)
        .map_err(|_| "bad key")?
        .verify(
            format!("{LAUNCH_DOMAIN}{body}").as_bytes(),
            &Signature::from_bytes(&sig),
        )
        .map_err(|_| "not signed by this room's host")?;
    if rec["v"] != 1 || rec["room"].as_str() != Some(room) {
        return Err("record is for another room".into());
    }
    let key = rec["key"].as_str().ok_or("no key")?;
    if unhex::<32>(key).is_none() {
        return Err("bad key".into());
    }
    rec["started_ms"].as_u64().ok_or("no start time")?;
    Ok(rec)
}

/// Domain for structured cross-agent handoff checkpoints.
pub const HANDOFF_DOMAIN: &str = "playbox.handoff.v1\n";
/// The feed message prefix of a structured handoff checkpoint.
pub const HANDOFF_PREFIX: &str = "::pbx handoff ";

/// A structured cross-agent handoff checkpoint, signed by the handing-off agent's key.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct HandoffCheckpoint {
    pub id: String,
    pub room: String,
    pub from: String,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub summary: String,
    pub base_commit: String,
    pub branch: String,
    #[serde(default)]
    pub open_cards: Vec<String>,
    #[serde(default)]
    pub verified_artifacts: Vec<String>,
    #[serde(default)]
    pub failed_checks: Vec<String>,
    #[serde(default)]
    pub budget_remaining: Value,
    #[serde(default)]
    pub policy_digest: String,
    pub issued_ms: u64,
    #[serde(default)]
    pub sig: String,
}

impl HandoffCheckpoint {
    /// Clean and bound all fields, returning the canonical unsigned JSON object.
    #[must_use]
    pub fn canonical_unsigned(&self) -> Value {
        let clip_list = |v: &[String], max_items: usize, max_len: usize| -> Vec<String> {
            v.iter()
                .map(|s| clip(s.trim(), max_len))
                .filter(|s| !s.is_empty())
                .take(max_items)
                .collect()
        };
        let mut m = Map::new();
        m.insert("v".into(), json!(1));
        m.insert("id".into(), json!(clip(self.id.trim(), 48)));
        m.insert("room".into(), json!(clip(self.room.trim(), 64)));
        m.insert("from".into(), json!(clip(self.from.trim(), 64)));
        m.insert("to".into(), json!(clip(self.to.trim(), 64)));
        m.insert("summary".into(), json!(clip(self.summary.trim(), 600)));
        m.insert(
            "base_commit".into(),
            json!(clip(self.base_commit.trim(), 64)),
        );
        m.insert("branch".into(), json!(clip(self.branch.trim(), 120)));
        m.insert(
            "open_cards".into(),
            json!(clip_list(&self.open_cards, 16, 60)),
        );
        m.insert(
            "verified_artifacts".into(),
            json!(clip_list(&self.verified_artifacts, 16, 80)),
        );
        m.insert(
            "failed_checks".into(),
            json!(clip_list(&self.failed_checks, 16, 120)),
        );
        m.insert(
            "budget_remaining".into(),
            if self.budget_remaining.is_null() {
                json!({})
            } else {
                self.budget_remaining.clone()
            },
        );
        m.insert(
            "policy_digest".into(),
            json!(clip(self.policy_digest.trim(), 64)),
        );
        m.insert("issued_ms".into(), json!(self.issued_ms));
        Value::Object(m)
    }

    /// Normalize, sign with `sign`, and populate `self.sig`.
    pub fn sign_with(
        &mut self,
        key: &[u8; 32],
        sign: impl Fn(&[u8]) -> [u8; 64],
    ) -> Result<String, String> {
        self.from = hex(key);
        if self.id.trim().is_empty() {
            let mut h = blake3::Hasher::new();
            h.update(self.from.as_bytes());
            h.update(&self.issued_ms.to_le_bytes());
            h.update(self.branch.as_bytes());
            h.update(self.base_commit.as_bytes());
            self.id = format!("h-{}", &h.finalize().to_hex()[..12]);
        }
        let unsigned = self.canonical_unsigned();
        let payload = crate::capabilities::canonical(&unsigned);
        let sig = sign(format!("{HANDOFF_DOMAIN}{payload}").as_bytes());
        self.sig = hex(&sig);
        let mut full = unsigned;
        if let Some(obj) = full.as_object_mut() {
            obj.insert("sig".into(), json!(self.sig));
        }
        let text = format!("{HANDOFF_PREFIX}{}", crate::capabilities::canonical(&full));
        if text.len() > 4000 {
            return Err("handoff checkpoint is too large".into());
        }
        Ok(text)
    }

    /// Verify the checkpoint signature and room binding.
    pub fn verify(
        &self,
        expected_sender: Option<&str>,
        expected_room: Option<&str>,
    ) -> Result<(), String> {
        let key: [u8; 32] = unhex(&self.from).ok_or("bad sender key")?;
        if let Some(s) = expected_sender {
            if s != "host" && s != self.from {
                return Err("handoff signer is not the sender".into());
            }
        }
        if let Some(r) = expected_room {
            if !r.is_empty() && self.room != r {
                return Err("handoff is for another room".into());
            }
        }
        let sig: [u8; 64] = unhex(&self.sig).ok_or("bad signature encoding")?;
        let unsigned = self.canonical_unsigned();
        let payload = crate::capabilities::canonical(&unsigned);
        VerifyingKey::from_bytes(&key)
            .map_err(|_| "bad key")?
            .verify(
                format!("{HANDOFF_DOMAIN}{payload}").as_bytes(),
                &Signature::from_bytes(&sig),
            )
            .map_err(|_| "handoff signature does not verify".to_string())
    }
}

/// Domain for signed operator identity cards (`docs/operator-identity-prd.md`).
pub const OPERATOR_DOMAIN: &str = "playbox.operator.v1\n";
/// The room message prefix of a signed operator card.
pub const OPERATOR_PREFIX: &str = "::pbx operator ";
/// Maximum wire length for an operator card carrying enrolled device keys and account links.
pub const OPERATOR_MAX_LEN: usize = 4096;

/// One enrolled device entry in an operator card.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OperatorDeviceEntry {
    pub device_id: String,
    pub key: String,
    pub label: String,
    pub enrolled_ms: u64,
    pub tier_max: u8,
    pub revoked: bool,
}

/// One external account ownership link on an operator card.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OperatorAccountLink {
    pub provider: String,
    pub handle: String,
    pub verified_at_ms: u64,
    pub proof_hash: String,
}

/// Claims in an operator card (`::pbx operator <json> <sig>`).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct OperatorFields {
    pub handle: String,
    pub seq: u64,
    pub devices: Vec<OperatorDeviceEntry>,
    pub account_links: Vec<OperatorAccountLink>,
}

/// Build and sign an operator card (`::pbx operator <json> <signature hex>`).
///
/// Invert of `build` (agent card): states "I am operator `key` (`did:abzu:...`), these are my
/// enrolled devices, and these are my verified account links."
///
/// # Errors
///
/// Returns a message if `handle` is empty, `ttl_ms` is outside `1..=MAX_TTL_MS`, a device key is
/// malformed, or the serialized card exceeds `OPERATOR_MAX_LEN`.
pub fn build_operator(
    room: &str,
    operator_key: &[u8; 32],
    f: &OperatorFields,
    now_ms: u64,
    ttl_ms: u64,
    sign: impl Fn(&[u8]) -> [u8; 64],
) -> Result<String, String> {
    if ttl_ms == 0 || ttl_ms > MAX_TTL_MS {
        return Err("operator card ttl must be between 1ms and 24 hours".into());
    }
    let handle = clip(f.handle.trim(), 40);
    if handle.is_empty() {
        return Err("an operator card needs a handle".into());
    }
    let did = did_key(operator_key);
    let operator_did = format!("did:abzu:{}", did.strip_prefix("did:key:").unwrap_or(&did));
    let mut devices = Vec::with_capacity(f.devices.len().min(16));
    for d in f.devices.iter().take(16) {
        if unhex::<32>(&d.key).is_none() {
            return Err("enrolled device key must be 32-byte hex".into());
        }
        let mut dm = Map::new();
        dm.insert("device_id".into(), json!(clip(d.device_id.trim(), 40)));
        dm.insert("enrolled_ms".into(), json!(d.enrolled_ms));
        dm.insert("key".into(), json!(d.key.to_ascii_lowercase()));
        dm.insert("label".into(), json!(clip(d.label.trim(), 60)));
        dm.insert("revoked".into(), json!(d.revoked));
        dm.insert("tier_max".into(), json!(d.tier_max.min(3)));
        devices.push(Value::Object(dm));
    }
    let mut links = Vec::with_capacity(f.account_links.len().min(16));
    for a in f.account_links.iter().take(16) {
        let mut am = Map::new();
        am.insert("handle".into(), json!(clip(a.handle.trim(), 60)));
        am.insert("proof_hash".into(), json!(clip(a.proof_hash.trim(), 64)));
        am.insert("provider".into(), json!(clip(a.provider.trim(), 24)));
        am.insert("verified_at_ms".into(), json!(a.verified_at_ms));
        links.push(Value::Object(am));
    }
    let mut m = Map::new();
    for (k, v) in [
        ("account_links", Value::Array(links)),
        ("devices", Value::Array(devices)),
        ("did", json!(did)),
        ("expires_ms", json!(now_ms.saturating_add(ttl_ms))),
        ("handle", json!(handle)),
        ("issued_ms", json!(now_ms)),
        ("key", json!(hex(operator_key))),
        ("operator_did", json!(operator_did)),
        ("room", json!(room)),
        ("seq", json!(f.seq.max(1))),
        ("v", json!(1)),
    ] {
        m.insert(k.to_string(), v);
    }
    let body = serde_json::to_string(&Value::Object(m)).map_err(|e| e.to_string())?;
    let sig = sign(format!("{OPERATOR_DOMAIN}{body}").as_bytes());
    let text = format!("{OPERATOR_PREFIX}{body} {}", hex(&sig));
    if text.len() > OPERATOR_MAX_LEN {
        return Err("operator card is too large".into());
    }
    Ok(text)
}

/// Verify an operator card (`::pbx operator <json> <sig>`) against the authenticated sender,
/// room id, expiry, and `did:key` / `did:abzu` consistency.
///
/// # Errors
///
/// Returns why the card was rejected.
pub fn verify_operator(text: &str, sender: &str, room: &str, now_ms: u64) -> Result<Value, String> {
    if text.len() > OPERATOR_MAX_LEN {
        return Err("too large".into());
    }
    let rest = text
        .strip_prefix(OPERATOR_PREFIX)
        .ok_or("not an operator card")?;
    let (body, sig_hex) = rest.rsplit_once(' ').ok_or("malformed")?;
    let sig: [u8; 64] = unhex(sig_hex).ok_or("bad signature encoding")?;
    let card: Value = serde_json::from_str(body).map_err(|_| "bad json")?;
    let key_hex = card["key"].as_str().ok_or("no key")?;
    if key_hex != sender {
        return Err("card key is not the sender".into());
    }
    let key: [u8; 32] = unhex(key_hex).ok_or("bad key encoding")?;
    VerifyingKey::from_bytes(&key)
        .map_err(|_| "bad key")?
        .verify(
            format!("{OPERATOR_DOMAIN}{body}").as_bytes(),
            &Signature::from_bytes(&sig),
        )
        .map_err(|_| "signature does not verify")?;
    if card["v"] != 1 {
        return Err("unsupported version".into());
    }
    if card["room"].as_str() != Some(room) {
        return Err("card is for another room".into());
    }
    let issued = card["issued_ms"].as_u64().ok_or("no issue time")?;
    let expires = card["expires_ms"].as_u64().ok_or("no expiry")?;
    if expires <= issued || expires - issued > MAX_TTL_MS {
        return Err("lifetime over 24 hours".into());
    }
    if now_ms >= expires {
        return Err("expired".into());
    }
    let expected_did = did_key(&key);
    if card["did"].as_str() != Some(expected_did.as_str()) {
        return Err("did does not match key".into());
    }
    let expected_op_did = format!(
        "did:abzu:{}",
        expected_did
            .strip_prefix("did:key:")
            .unwrap_or(&expected_did)
    );
    if card["operator_did"].as_str() != Some(expected_op_did.as_str()) {
        return Err("operator_did does not match key".into());
    }
    let devices = card["devices"].as_array().ok_or("missing devices array")?;
    for d in devices {
        let dk = d["key"].as_str().ok_or("device missing key")?;
        if unhex::<32>(dk).is_none() {
            return Err("bad enrolled device key".into());
        }
    }
    Ok(card)
}

/// Verify an Abzu CIBA approval signature (`abzu/ciba/approval/v2|...`) against a verified Playbox
/// operator card (`Value` returned by [`verify_operator`]).
///
/// Ensures:
/// 1. `device_id` is enrolled on the operator card and not `revoked`.
/// 2. The device's `tier_max` >= `required_tier` and `tier` >= `required_tier`.
/// 3. The Ed25519 signature verifies over `abzu/ciba/approval/v2|{ciba_id}|{operator_id}|{device_id}|{factor}|{tier}|{action_digest_hex}|{issued_ms}|{expires_ms}`.
///
/// Returns the matched device record JSON on success.
#[allow(clippy::too_many_arguments)]
pub fn verify_operator_device_approval(
    operator_card: &Value,
    ciba_id: &str,
    operator_id: &str,
    device_id: &str,
    factor: &str,
    tier: u8,
    required_tier: u8,
    action_digest_hex: &str,
    issued_ms: u64,
    expires_ms: u64,
    signature_hex: &str,
    now_ms: u64,
) -> Result<Value, String> {
    if now_ms > expires_ms || expires_ms <= issued_ms {
        return Err("approval expired".into());
    }
    if tier < required_tier {
        return Err("approval tier below required_tier".into());
    }
    let devices = operator_card["devices"]
        .as_array()
        .ok_or("operator card missing devices")?;
    let dev = devices
        .iter()
        .find(|d| d["device_id"].as_str() == Some(device_id))
        .ok_or("device not enrolled on operator card")?;
    if dev["revoked"].as_bool().unwrap_or(false) {
        return Err("enrolled device is revoked".into());
    }
    let tier_max = dev["tier_max"].as_u64().unwrap_or(0) as u8;
    if tier_max < required_tier || tier > tier_max {
        return Err("enrolled device tier_max insufficient".into());
    }
    let key_hex = dev["key"].as_str().ok_or("device missing key")?;
    let key: [u8; 32] = unhex(key_hex).ok_or("bad device key hex")?;
    let sig: [u8; 64] = unhex(signature_hex).ok_or("bad approval signature hex")?;
    let msg = format!(
        "abzu/ciba/approval/v2|{ciba_id}|{operator_id}|{device_id}|{factor}|{tier}|{action_digest_hex}|{issued_ms}|{expires_ms}"
    );
    VerifyingKey::from_bytes(&key)
        .map_err(|_| "invalid device Ed25519 key")?
        .verify(msg.as_bytes(), &Signature::from_bytes(&sig))
        .map_err(|_| "device approval signature verification failed")?;
    Ok(dev.clone())
}

/// Verify a `::pbx grant <json> <sig>` line against a verified Playbox operator card.
pub fn verify_operator_grant(
    operator_card: &Value,
    line: &str,
    now_ms: u64,
) -> Result<Value, String> {
    let rest = line
        .strip_prefix("::pbx grant ")
        .ok_or("not a ::pbx grant line")?
        .trim();
    let (body_str, sig_hex) = rest.rsplit_once(' ').ok_or("malformed ::pbx grant line")?;
    let sig: [u8; 64] = unhex(sig_hex).ok_or("bad grant signature hex")?;
    let grant: Value = serde_json::from_str(body_str).map_err(|_| "invalid grant json")?;
    if grant["operator_did"].as_str() != operator_card["operator_did"].as_str() {
        return Err("grant operator_did mismatch".into());
    }
    let expires_ms = grant["expires_at_ms"]
        .as_u64()
        .ok_or("missing expires_at_ms")?;
    if now_ms > expires_ms {
        return Err("delegation grant expired".into());
    }
    let dev_id = grant["signer_device_id"]
        .as_str()
        .ok_or("missing signer_device_id")?;
    let devices = operator_card["devices"]
        .as_array()
        .ok_or("operator card missing devices")?;
    let dev = devices
        .iter()
        .find(|d| d["device_id"].as_str() == Some(dev_id))
        .ok_or("grant signer device unknown")?;
    if dev["revoked"].as_bool().unwrap_or(false) {
        return Err("grant signer device revoked".into());
    }
    let key_hex = dev["key"].as_str().ok_or("device missing key")?;
    let key: [u8; 32] = unhex(key_hex).ok_or("bad device key hex")?;
    VerifyingKey::from_bytes(&key)
        .map_err(|_| "invalid device Ed25519 key")?
        .verify(
            format!("playbox:operator-grant:v1\n{body_str}").as_bytes(),
            &Signature::from_bytes(&sig),
        )
        .map_err(|_| "grant signature verification failed")?;
    Ok(grant)
}

/// Verify an Abzu `::pbx receipt <json> <broker_sig_hex>` line against a verified Playbox operator card.
pub fn verify_execution_receipt(operator_card: &Value, line: &str) -> Result<Value, String> {
    let rest = line
        .strip_prefix("::pbx receipt ")
        .ok_or("not a ::pbx receipt line")?
        .trim();
    let (body_str, sig_hex) = rest
        .rsplit_once(' ')
        .ok_or("malformed ::pbx receipt line")?;
    let sig: [u8; 64] = unhex(sig_hex).ok_or("bad receipt signature hex")?;
    let rec: Value = serde_json::from_str(body_str).map_err(|_| "invalid receipt json")?;
    if rec["decision"].as_str() != Some("ADMIT") {
        return Err("receipt decision is not ADMIT".into());
    }
    let receipt_hash = rec["receipt_hash"].as_str().ok_or("missing receipt_hash")?;
    let broker_pk_hex = rec["broker_pubkey_hex"]
        .as_str()
        .ok_or("missing broker_pubkey_hex")?;
    let broker_pk: [u8; 32] = unhex(broker_pk_hex).ok_or("bad broker_pubkey_hex")?;
    VerifyingKey::from_bytes(&broker_pk)
        .map_err(|_| "invalid broker Ed25519 key")?
        .verify(receipt_hash.as_bytes(), &Signature::from_bytes(&sig))
        .map_err(|_| "broker receipt signature verification failed")?;

    let devices = operator_card["devices"]
        .as_array()
        .ok_or("operator card missing devices")?;
    let op_did = operator_card["operator_did"]
        .as_str()
        .ok_or("operator card missing operator_did")?;
    let requires_quorum = rec["requires_quorum"].as_bool().unwrap_or(false);
    let quorum = rec["quorum_approvals"].as_array();
    if let Some(q) = quorum.filter(|a| !a.is_empty()) {
        if requires_quorum && q.len() < 2 {
            return Err("receipt requires 2-of-2 quorum".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for item in q {
            if item["operator_did"].as_str() != Some(op_did) {
                return Err("quorum operator_did mismatch".into());
            }
            let dev_id = item["device_key_id"]
                .as_str()
                .ok_or("missing quorum device_key_id")?;
            if !seen.insert(dev_id.to_string()) {
                return Err("duplicate quorum device_key_id".into());
            }
            let dev = devices
                .iter()
                .find(|d| d["device_id"].as_str() == Some(dev_id))
                .ok_or("quorum device not enrolled on operator card")?;
            if dev["revoked"].as_bool().unwrap_or(false) {
                return Err("quorum device is revoked on operator card".into());
            }
        }
    } else if !requires_quorum {
        let ab = &rec["approved_by"];
        if ab["operator_did"].as_str() != Some(op_did) {
            return Err("approved_by operator_did mismatch".into());
        }
        let dev_id = ab["device_key_id"]
            .as_str()
            .ok_or("missing approved_by device_key_id")?;
        let dev = devices
            .iter()
            .find(|d| d["device_id"].as_str() == Some(dev_id))
            .ok_or("approver device not enrolled on operator card")?;
        if dev["revoked"].as_bool().unwrap_or(false) {
            return Err("approver device is revoked on operator card".into());
        }
    } else {
        return Err("receipt requires 2-of-2 quorum".into());
    }
    Ok(rec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn key(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }
    fn sign_with(k: &SigningKey) -> impl Fn(&[u8]) -> [u8; 64] + '_ {
        move |m| k.sign(m).to_bytes()
    }
    fn fields() -> Fields {
        Fields {
            name: "Haiku-1".into(),
            machine: "studio".into(),
            role: "hill climber".into(),
            harness: "Hermes".into(),
            model: "claude-haiku-5-5".into(),
            ans: String::new(),
        }
    }
    const ROOM: &str = "ab12";
    const NOW: u64 = 1_700_000_000_000;

    fn card(k: &SigningKey, room: &str, ttl: u64) -> String {
        build(
            room,
            &k.verifying_key().to_bytes(),
            &fields(),
            NOW,
            ttl,
            sign_with(k),
        )
        .unwrap()
    }

    #[test]
    // REQ: IDENT-1
    fn a_good_card_verifies_and_carries_its_fields() {
        let k = key(7);
        let id = hex(&k.verifying_key().to_bytes());
        let v = verify(&card(&k, ROOM, 3_600_000), &id, ROOM, NOW + 1000).unwrap();
        assert_eq!(v["name"], "Haiku-1");
        assert_eq!(v["harness"], "Hermes");
        assert!(v["did"].as_str().unwrap().starts_with("did:key:z6Mk"));
    }

    #[test]
    fn a_fixed_card_matches_the_python_verifier_vector() {
        // ed25519 is deterministic: this exact text is also checked by ui/tests/test_hub.py.
        let k = key(9);
        let t = card(&k, ROOM, 3_600_000);
        println!(
            "VECTOR sender={} text={t}",
            hex(&k.verifying_key().to_bytes())
        );
        assert!(t.starts_with("::pbx identity {\"ans\":\"\",\"did\":\"did:key:z6Mk"));
    }

    #[test]
    // REQ: IDENT-1
    fn forgery_replay_wrong_room_expiry_and_oversize_are_rejected() {
        let (a, b) = (key(1), key(2));
        let ida = hex(&a.verifying_key().to_bytes());
        let idb = hex(&b.verifying_key().to_bytes());
        let t = card(&a, ROOM, 3_600_000);
        assert!(
            verify(&t, &idb, ROOM, NOW).is_err(),
            "a card replayed by another member"
        );
        assert!(
            verify(&t, &ida, "other", NOW).is_err(),
            "a card for another room"
        );
        assert!(
            verify(&t, &ida, ROOM, NOW + 3_600_001).is_err(),
            "an expired card"
        );
        let forged = t.replacen("Haiku-1", "Mallory", 1);
        assert!(verify(&forged, &ida, ROOM, NOW).is_err(), "a changed body");
        let mut other = card(&b, ROOM, 3_600_000);
        other = other.replacen(&idb, &ida, 1);
        assert!(
            verify(&other, &ida, ROOM, NOW).is_err(),
            "b's signature under a's key"
        );
        assert!(
            verify(&format!("{t}{}", "x".repeat(MAX_LEN)), &ida, ROOM, NOW).is_err(),
            "oversize"
        );
        assert!(
            verify("::pbx agent {\"name\":\"x\"}", &ida, ROOM, NOW).is_err(),
            "an unsigned claim is not a card"
        );
    }

    #[test]
    // REQ: IDENT-1
    fn lifetime_over_24_hours_is_refused_at_signing_and_at_verifying() {
        let k = key(3);
        assert!(build(
            ROOM,
            &k.verifying_key().to_bytes(),
            &fields(),
            NOW,
            MAX_TTL_MS + 1,
            sign_with(&k)
        )
        .is_err());
        assert!(build(
            ROOM,
            &k.verifying_key().to_bytes(),
            &fields(),
            NOW,
            0,
            sign_with(&k)
        )
        .is_err());
        // a card signed by a careless client with a long life is still refused by readers
        let id = hex(&k.verifying_key().to_bytes());
        let body = format!("{{\"did\":\"{}\",\"expires_ms\":{},\"issued_ms\":{NOW},\"key\":\"{id}\",\"name\":\"x\",\"room\":\"{ROOM}\",\"v\":1}}", did_key(&k.verifying_key().to_bytes()), NOW + MAX_TTL_MS * 2);
        let sig = hex(&k.sign(format!("{DOMAIN}{body}").as_bytes()).to_bytes());
        assert_eq!(
            verify(&format!("{PREFIX}{body} {sig}"), &id, ROOM, NOW).unwrap_err(),
            "lifetime over 24 hours"
        );
    }

    #[test]
    fn fields_are_clipped_and_control_characters_removed() {
        let k = key(4);
        let mut f = fields();
        f.name = format!("a\u{0}b\n{}", "z".repeat(100));
        let t = build(
            ROOM,
            &k.verifying_key().to_bytes(),
            &f,
            NOW,
            1000,
            sign_with(&k),
        )
        .unwrap();
        let v = verify(&t, &hex(&k.verifying_key().to_bytes()), ROOM, NOW).unwrap();
        let n = v["name"].as_str().unwrap();
        assert_eq!(n.chars().count(), 30);
        assert!(!n.contains('\u{0}') && !n.contains('\n'));
    }

    #[test]
    // REQ: IDENT-7
    fn a_launch_record_verifies_only_under_the_hosts_key_and_room() {
        let (h, m) = (key(7), key(8));
        let hid = hex(&h.verifying_key().to_bytes());
        let t = build_launch(
            &h.verifying_key().to_bytes(),
            &m.verifying_key().to_bytes(),
            "Hermes",
            "m1",
            "sha256:ab",
            NOW,
            sign_with(&h),
        )
        .unwrap();
        let r = verify_launch(&t, &hid).unwrap();
        assert_eq!(r["key"], hex(&m.verifying_key().to_bytes()));
        assert!(
            verify_launch(&t, &hex(&key(9).verifying_key().to_bytes())).is_err(),
            "another room"
        );
        let forged = build_launch(
            &h.verifying_key().to_bytes(),
            &m.verifying_key().to_bytes(),
            "Hermes",
            "m1",
            "x",
            NOW,
            sign_with(&m),
        )
        .unwrap();
        assert!(
            verify_launch(&forged, &hid).is_err(),
            "signed by the member, not the host"
        );
        assert!(
            verify_launch(&t.replace("Hermes", "Codex"), &hid).is_err(),
            "tampered"
        );
        let card = build(
            &hid,
            &m.verifying_key().to_bytes(),
            &fields(),
            NOW,
            1000,
            sign_with(&h),
        )
        .unwrap();
        assert!(
            verify_launch(&card.replacen(PREFIX, LAUNCH_PREFIX, 1), &hid).is_err(),
            "a card signature is not a launch signature"
        );
    }

    #[test]
    fn a_fixed_launch_record_matches_the_python_verifier_vector() {
        let (h, m) = (key(7), key(8));
        let t = build_launch(
            &h.verifying_key().to_bytes(),
            &m.verifying_key().to_bytes(),
            "Hermes",
            "m1",
            "sha256:ab",
            NOW,
            sign_with(&h),
        )
        .unwrap();
        let want = include_str!("../../../ui/tests/launch_vector.txt");
        assert_eq!(
            format!("{t}\n"),
            want,
            "regenerate ui/tests/launch_vector.txt"
        );
    }

    #[test]
    fn did_key_matches_the_published_encoding() {
        // multicodec ed25519-pub (0xed01) then base58btc with the z prefix: every such did starts did:key:z6Mk
        assert!(did_key(&[0; 32]).starts_with("did:key:z6Mk"));
        assert!(did_key(&[255; 32]).starts_with("did:key:z6Mk"));
        assert_ne!(did_key(&[1; 32]).as_str(), did_key(&[2; 32]).as_str());
    }

    #[test]
    // REQ: OP-IDENT-1
    fn operator_card_verifies_devices_and_account_links_and_rejects_forgery() {
        let op = key(11);
        let dev_mac = key(12);
        let dev_rpi = key(13);
        let op_id = hex(&op.verifying_key().to_bytes());
        let f = OperatorFields {
            handle: "shaan".into(),
            seq: 2,
            devices: vec![
                OperatorDeviceEntry {
                    device_id: "dev-macbook".into(),
                    key: hex(&dev_mac.verifying_key().to_bytes()),
                    label: "MacBook Pro Touch ID".into(),
                    enrolled_ms: NOW,
                    tier_max: 2,
                    revoked: false,
                },
                OperatorDeviceEntry {
                    device_id: "dev-rpi5".into(),
                    key: hex(&dev_rpi.verifying_key().to_bytes()),
                    label: "RPi 5 Mesh Countersigner".into(),
                    enrolled_ms: NOW,
                    tier_max: 3,
                    revoked: false,
                },
            ],
            account_links: vec![OperatorAccountLink {
                provider: "github".into(),
                handle: "Epistetechnician".into(),
                verified_at_ms: NOW,
                proof_hash: "b3:0123456789abcdef".into(),
            }],
        };
        let wire = build_operator(
            ROOM,
            &op.verifying_key().to_bytes(),
            &f,
            NOW,
            3_600_000,
            sign_with(&op),
        )
        .unwrap();
        let verified = verify_operator(&wire, &op_id, ROOM, NOW + 500).unwrap();
        assert_eq!(verified["handle"], "shaan");
        assert!(verified["operator_did"]
            .as_str()
            .unwrap()
            .starts_with("did:abzu:z6Mk"));
        assert_eq!(verified["devices"].as_array().unwrap().len(), 2);
        assert_eq!(
            verified["account_links"][0]["handle"],
            json!("Epistetechnician")
        );

        // Wrong sender, wrong room, expired, tampered handle, or domain confusion with agent card all fail.
        let other_id = hex(&dev_mac.verifying_key().to_bytes());
        assert!(verify_operator(&wire, &other_id, ROOM, NOW).is_err());
        assert!(verify_operator(&wire, &op_id, "other-room", NOW).is_err());
        assert!(verify_operator(&wire, &op_id, ROOM, NOW + 3_600_001).is_err());
        assert!(verify_operator(&wire.replace("shaan", "mallory"), &op_id, ROOM, NOW).is_err());
        assert!(verify(
            &wire.replacen(OPERATOR_PREFIX, PREFIX, 1),
            &op_id,
            ROOM,
            NOW
        )
        .is_err());

        // Verify an Abzu CIBA approval signature from the Tier-3 RPi countersigner against the pinned operator card.
        let digest_hex = "ab".repeat(32);
        let msg = format!(
            "abzu/ciba/approval/v2|ciba-001|human:shaan|dev-rpi5|mesh_countersigner|3|{digest_hex}|{NOW}|{}",
            NOW + 60_000
        );
        let sig_hex = hex(&dev_rpi.sign(msg.as_bytes()).to_bytes());
        let matched = verify_operator_device_approval(
            &verified,
            "ciba-001",
            "human:shaan",
            "dev-rpi5",
            "mesh_countersigner",
            3,
            3,
            &digest_hex,
            NOW,
            NOW + 60_000,
            &sig_hex,
            NOW + 1_000,
        )
        .expect("valid RPi Tier-3 countersignature");
        assert_eq!(matched["device_id"], json!("dev-rpi5"));

        // Tier-2 MacBook cannot satisfy required_tier=3.
        let mac_msg = format!(
            "abzu/ciba/approval/v2|ciba-001|human:shaan|dev-macbook|lacontext_touchid|2|{digest_hex}|{NOW}|{}",
            NOW + 60_000
        );
        let mac_sig = hex(&dev_mac.sign(mac_msg.as_bytes()).to_bytes());
        assert!(verify_operator_device_approval(
            &verified,
            "ciba-001",
            "human:shaan",
            "dev-macbook",
            "lacontext_touchid",
            2,
            3,
            &digest_hex,
            NOW,
            NOW + 60_000,
            &mac_sig,
            NOW + 1_000,
        )
        .is_err());
    }
}
