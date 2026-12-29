//! Biscuit capability tokens for rooms.
//!
//! Two kinds, both signed by the host's root key:
//! - **invite**: bearer token in the join link. Valid only for the `join` operation.
//! - **grant**: issued at join, bound to the member's endpoint key. Lists the operations the member
//!   may perform and hard limits on tasks. A holder can narrow it offline with [`attenuate`].
//!
//! Every request is authorized by running the grant against facts the host supplies: the current
//! time, the authenticated peer, the operation, and the resources the request needs. Nothing the
//! token holder sends is trusted as a fact.

use anyhow::{anyhow, Context, Result};
use biscuit_auth::{
    builder::{Algorithm, AuthorizerBuilder, BlockBuilder, Term},
    Biscuit, PrivateKey, PublicKey, UnverifiedBiscuit,
};
use std::{
    collections::{HashMap, HashSet},
    time::{SystemTime, UNIX_EPOCH},
};

#[must_use]
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().try_into().unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn params(pairs: Vec<(&str, Term)>) -> HashMap<String, Term> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn s(v: &str) -> Term {
    Term::Str(v.to_string())
}

fn s_(v: &str) -> Term {
    s(v)
}

fn i(v: i64) -> Term {
    Term::Integer(v)
}

fn nonce() -> Result<String> {
    Ok(crate::random_bytes()?[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

const BISCUIT_ANCHOR_CTX: &[u8] = b"playbox.biscuit.root_anchor.slhdsa.v1";

/// Pure hash-based (`FIPS 205 SLH-DSA-SHA2-128f`) root anchor binding a room's Biscuit Ed25519
/// root public key and active revocation-set digest to an epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BiscuitRootAnchor {
    pub room: String,
    pub epoch: u64,
    pub biscuit_root_pk: [u8; 32],
    pub revoked_digest: [u8; 32],
    pub slh_pk: Vec<u8>,
    pub slh_sig: Vec<u8>,
}

fn revocation_set_digest(revoked_ids: &HashSet<String>) -> [u8; 32] {
    let mut sorted: Vec<&str> = revoked_ids.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"playbox.biscuit.revocations.v1\0");
    for id in sorted {
        hasher.update(&(id.len() as u64).to_be_bytes());
        hasher.update(id.as_bytes());
    }
    *hasher.finalize().as_bytes()
}

fn biscuit_root_anchor_msg(
    room: &str,
    epoch: u64,
    biscuit_root_pk: &[u8; 32],
    revoked_digest: &[u8; 32],
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(room.len() + 128);
    msg.extend_from_slice(b"playbox.biscuit.anchor.v1\0");
    msg.extend_from_slice(&(room.len() as u64).to_be_bytes());
    msg.extend_from_slice(room.as_bytes());
    msg.extend_from_slice(&epoch.to_be_bytes());
    msg.extend_from_slice(biscuit_root_pk);
    msg.extend_from_slice(revoked_digest);
    msg
}

/// Limits baked into a member grant.
#[derive(Debug, Clone)]
pub struct Caps {
    pub cpu_milli: i64,
    pub mem_mib: i64,
    pub timeout_secs: i64,
    pub net: bool,
    /// Destinations a task may be limited to (exact `host` or `host:port` strings).
    pub hosts: Vec<String>,
}

/// Steering limits baked into a member grant (see `docs/steering.md`). A grant without these has no
/// steering rights at all.
#[derive(Debug, Clone)]
pub struct SteerCaps {
    /// Weights manifest hashes (hex) the member may steer. Must not be empty.
    pub models: Vec<String>,
    pub layer_min: i64,
    pub layer_max: i64,
    /// Largest strength, in thousandths of the mean residual norm (absolute value).
    pub max_coef_milli: i64,
    /// Subset of `add`, `clamp`, `ablate`. Must not be empty.
    pub modes: Vec<String>,
    /// Direction hashes (hex) the member may use; `None` means any direction.
    pub directions: Option<Vec<String>>,
    /// Largest number of tokens one run may generate (prompts times new tokens, steered and clean).
    pub max_tokens_per_run: i64,
    /// Guard classes the member may steer along despite a guard hit. Empty: none.
    pub classes: Vec<String>,
    /// Whether the member may also run read-only probes.
    pub probe: bool,
    /// Total runs and generated tokens the host will serve this member. The host counts these; they are
    /// bounded by what the host issued, and a member's own narrowing of them is not enforced.
    pub max_runs: u64,
    pub max_tokens_total: u64,
}

impl SteerCaps {
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub fn validate(&self) -> Result<()> {
        let hex64 =
            |s: &String| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if self.models.is_empty() || !self.models.iter().all(hex64) {
            return Err(anyhow!(
                "steer models must be a non-empty list of 64-char lowercase hex hashes"
            ));
        }
        if let Some(d) = &self.directions {
            if !d.iter().all(hex64) {
                return Err(anyhow!(
                    "steer directions must be 64-char lowercase hex hashes"
                ));
            }
        }
        if self.modes.is_empty()
            || !self
                .modes
                .iter()
                .all(|m| matches!(m.as_str(), "add" | "clamp" | "ablate"))
        {
            return Err(anyhow!(
                "steer modes must be a non-empty subset of add, clamp, ablate"
            ));
        }
        if self.layer_min < 0
            || self.layer_max < self.layer_min
            || self.max_coef_milli < 0
            || self.max_tokens_per_run < 0
        {
            return Err(anyhow!("steer bounds are inconsistent"));
        }
        if !self
            .classes
            .iter()
            .all(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
        {
            return Err(anyhow!("guard classes must be lowercase words"));
        }
        Ok(())
    }
}

/// What one steering request needs, derived by the host from the verified spec and the prompt set.
#[derive(Debug, Clone)]
pub struct SteerNeeds {
    /// Weights manifest hash, hex.
    pub model: String,
    pub layer_lo: i64,
    pub layer_hi: i64,
    pub coef_abs_milli: i64,
    pub mode: String,
    /// Direction hash, hex.
    pub direction: String,
    pub tokens: i64,
}

/// What one request needs. Zero for operations that run nothing.
#[derive(Debug, Clone, Default)]
pub struct Needs {
    /// Present only for `steer` and `steer_probe`.
    pub steer: Option<SteerNeeds>,
    /// Present only for the `steer_class` question: may this member steer along a guard of this class?
    pub class: Option<String>,
    pub cpu_milli: i64,
    pub mem_mib: i64,
    pub timeout_secs: i64,
    pub net: bool,
    /// Destinations the task asks to be limited to. Every one must be listed in the grant.
    pub hosts: Vec<String>,
    pub cmd: String,
    pub args: Vec<String>,
}

pub struct Authority {
    /// The signing half. `None` on a replica, which can verify tokens but never issue them.
    root: Option<PrivateKey>,
    public: PublicKey,
    /// Signs revocation notices. The same Ed25519 key as `root` (a test checks that they match).
    notice_key: Option<ed25519_dalek::SigningKey>,
    room: String,
}

impl Authority {
    /// # Panics
    ///
    /// Panics if the operating system cannot supply randomness.
    #[must_use]
    pub fn new(room: &str) -> Self {
        let seed = crate::random_bytes().expect("OS randomness");
        Self::from_seed(room, &seed).expect("a random seed is a valid key")
    }

    /// An authority whose root key comes from a stored 32-byte seed, so tokens survive restarts.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub fn from_seed(room: &str, seed: &[u8; 32]) -> Result<Self> {
        let root = PrivateKey::from_bytes(seed, Algorithm::Ed25519)
            .map_err(|e| anyhow!("bad root key: {e}"))?;
        let public = root.public();
        Ok(Self {
            root: Some(root),
            public,
            notice_key: Some(ed25519_dalek::SigningKey::from_bytes(seed)),
            room: room.to_string(),
        })
    }

    /// An authority that only knows the room's public key: it checks tokens and revocation notices
    /// but cannot mint either.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub fn verifier(room: &str, root_public: &[u8; 32]) -> Result<Self> {
        let public = PublicKey::from_bytes(root_public, Algorithm::Ed25519)
            .map_err(|e| anyhow!("bad root public key: {e}"))?;
        Ok(Self {
            root: None,
            public,
            notice_key: None,
            room: room.to_string(),
        })
    }

    #[must_use]
    pub fn can_issue(&self) -> bool {
        self.root.is_some()
    }

    fn root(&self) -> Result<&PrivateKey> {
        self.root.as_ref().ok_or_else(|| {
            anyhow!("this host only verifies tokens: it cannot issue invites or grants")
        })
    }

    #[must_use]
    pub fn public(&self) -> PublicKey {
        self.public
    }

    /// The room's root public key as raw bytes.
    #[must_use]
    pub fn public_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out.copy_from_slice(&self.public.to_bytes());
        out
    }

    /// Anchor this room's Biscuit Ed25519 root public key and active revocation-set digest under
    /// a FIPS 205 `SLH-DSA-SHA2-128f` pure hash-based envelope so capability roots and revocations
    /// survive classical and lattice breaks alike.
    ///
    /// # Errors
    ///
    /// Returns an error if this host is a verifier-only replica or if SLH-DSA signing fails.
    pub fn anchor_root_pqai(
        &self,
        epoch: u64,
        revoked_ids: &HashSet<String>,
    ) -> Result<BiscuitRootAnchor> {
        let seed = self
            .notice_key
            .as_ref()
            .ok_or_else(|| anyhow!("this host cannot sign a PQAI root anchor (no root key)"))?
            .to_bytes();
        let (slh_pk, slh_sk) = playbox_core::pq::derive_slhdsa_from_ed25519_seed(&seed);
        let revoked_digest = revocation_set_digest(revoked_ids);
        let biscuit_root_pk = self.public_bytes();
        let msg = biscuit_root_anchor_msg(&self.room, epoch, &biscuit_root_pk, &revoked_digest);
        let slh_sig = playbox_core::pq::sign_slhdsa(&slh_sk, &msg, BISCUIT_ANCHOR_CTX)
            .map_err(|e| anyhow!("SLH-DSA root anchor signing failed: {e}"))?;
        Ok(BiscuitRootAnchor {
            room: self.room.clone(),
            epoch,
            biscuit_root_pk,
            revoked_digest,
            slh_pk,
            slh_sig,
        })
    }

    /// Verify a [`BiscuitRootAnchor`] against this authority's room ID, Biscuit root public key,
    /// active revocation set, and optional expected FIPS 205 `SLH-DSA-SHA2-128f` public key.
    #[must_use]
    pub fn verify_root_anchor_pqai(
        &self,
        anchor: &BiscuitRootAnchor,
        revoked_ids: &HashSet<String>,
        expected_slh_pk: Option<&[u8]>,
    ) -> bool {
        if anchor.room != self.room || anchor.biscuit_root_pk != self.public_bytes() {
            return false;
        }
        if anchor.revoked_digest != revocation_set_digest(revoked_ids) {
            return false;
        }
        if let Some(exp) = expected_slh_pk {
            if anchor.slh_pk.as_slice() != exp {
                return false;
            }
        }
        let msg = biscuit_root_anchor_msg(
            &anchor.room,
            anchor.epoch,
            &anchor.biscuit_root_pk,
            &anchor.revoked_digest,
        );
        playbox_core::pq::verify_slhdsa(&anchor.slh_pk, &msg, &anchor.slh_sig, BISCUIT_ANCHOR_CTX)
    }

    /// The root signing key, for signing a room's genesis log entry; `None` on a replica.
    #[must_use]
    pub fn root_signing_key(&self) -> Option<&ed25519_dalek::SigningKey> {
        self.notice_key.as_ref()
    }

    /// Sign `data` with the root key; `None` on a replica.
    #[must_use]
    pub fn sign_notice(&self, data: &[u8]) -> Option<[u8; 64]> {
        use ed25519_dalek::Signer;
        self.notice_key.as_ref().map(|k| k.sign(data).to_bytes())
    }

    /// Whether `sig` over `data` was made by the room's root key.
    #[must_use]
    pub fn verify_notice(&self, data: &[u8], sig: &[u8; 64]) -> bool {
        use ed25519_dalek::Verifier;
        ed25519_dalek::VerifyingKey::from_bytes(&self.public_bytes())
            .and_then(|k| k.verify(data, &ed25519_dalek::Signature::from_bytes(sig)))
            .is_ok()
    }

    /// A bearer invite good for `join` until `now + ttl_secs`. Returns the token and its id.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub fn mint_invite(&self, ttl_secs: i64) -> Result<(String, String)> {
        let token = Biscuit::builder()
            .code_with_params(
                r#"
                room({room});
                nonce({nonce});
                check if operation("join");
                check if now($t), $t < {exp};
                "#,
                params(vec![
                    ("room", s(&self.room)),
                    ("nonce", s(&nonce()?)),
                    ("exp", i(now_secs().saturating_add(ttl_secs))),
                ]),
                HashMap::new(),
            )?
            .build(self.root()?)?;
        Ok((token.to_base64()?, hex(&token.revocation_identifiers()[0])))
    }

    /// Check an invite; returns its id (the authority block's revocation id).
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub fn verify_invite(&self, token: &str) -> Result<String> {
        let b = Biscuit::from_base64(token, self.public())
            .context("invite is not valid for this room")?;
        self.run(&b, "join", "", &Needs::default())?;
        Ok(hex(&b.revocation_identifiers()[0]))
    }

    /// A member grant bound to `subject` (their endpoint id). Returns the token and its id.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub fn mint_grant(
        &self,
        subject: &str,
        ttl_secs: i64,
        caps: &Caps,
    ) -> Result<(String, String)> {
        self.mint_grant_with(subject, ttl_secs, caps, None)
    }

    /// Like [`Authority::mint_grant`], optionally with steering rights.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub fn mint_grant_with(
        &self,
        subject: &str,
        ttl_secs: i64,
        caps: &Caps,
        steer: Option<&SteerCaps>,
    ) -> Result<(String, String)> {
        let mut code = String::new();
        let mut ps = params(vec![
            ("room", s(&self.room)),
            ("nonce", s(&nonce()?)),
            ("subject", s(subject)),
            ("exp", i(now_secs().saturating_add(ttl_secs))),
            ("cpu", i(caps.cpu_milli)),
            ("mem", i(caps.mem_mib)),
            ("timeout", i(caps.timeout_secs)),
            ("net", i(i64::from(caps.net))),
        ]);
        // `check all` fails with nothing to iterate over, so the empty string is always both requested and
        // allowed. It is not a valid host, so it never names a real destination.
        let mut allowed: std::collections::BTreeSet<Term> =
            caps.hosts.iter().map(|h| s(h)).collect();
        allowed.insert(s(""));
        ps.insert("allowed".into(), Term::Set(allowed));
        if let Some(sc) = steer {
            sc.validate()?;
            let set = |v: &[String]| Term::Set(v.iter().map(|x| s(x)).collect());
            let sops = r#"operation($o), !["steer", "steer_probe"].contains($o)"#;
            code.push_str("right(\"steer\");\nright(\"handoff\");\n");
            if sc.probe {
                code.push_str("right(\"steer_probe\");\n");
            }
            code.push_str(&format!(
                "check if {sops} or req_model($m), {{smodels}}.contains($m);\n"
            ));
            code.push_str(&format!("check if {sops} or req_layer_lo($l), req_layer_hi($h), $l >= {{slmin}}, $h <= {{slmax}};\n"));
            code.push_str(&format!(
                "check if {sops} or req_coef($c), $c <= {{scoef}};\n"
            ));
            code.push_str(&format!(
                "check if {sops} or req_tokens($t), $t <= {{stok}};\n"
            ));
            code.push_str(r#"check if operation($o), !["steer"].contains($o) or req_mode($m), {smodes}.contains($m);"#);
            code.push('\n');
            ps.insert("smodels".into(), set(&sc.models));
            ps.insert("slmin".into(), i(sc.layer_min));
            ps.insert("slmax".into(), i(sc.layer_max));
            ps.insert("scoef".into(), i(sc.max_coef_milli));
            ps.insert("stok".into(), i(sc.max_tokens_per_run));
            ps.insert("smodes".into(), set(&sc.modes));
            if let Some(d) = &sc.directions {
                if d.is_empty() {
                    return Err(anyhow!(
                        "an empty direction allow-list would allow nothing; leave it unset or list directions"
                    ));
                }
                code.push_str(&format!(
                    "check if {sops} or req_direction($d), {{sdirs}}.contains($d);\n"
                ));
                ps.insert("sdirs".into(), set(d));
            }
            if !sc.classes.is_empty() {
                code.push_str("right(\"steer_class\");\n");
                code.push_str(r#"check if operation($o), !["steer_class"].contains($o) or req_class($c), {sclasses}.contains($c);"#);
                code.push('\n');
                ps.insert("sclasses".into(), set(&sc.classes));
            }
        }
        let token = Biscuit::builder()
            .code_with_params(
                &(code
                    + r#"
                room({room});
                nonce({nonce});
                right("echo"); right("pull"); right("push"); right("run"); right("tasks"); right("browse");
                check if subject({subject});
                check if now($t), $t < {exp};
                check if operation($op), right($op);
                check if operation($o), !["run", "steer", "steer_probe"].contains($o) or req_cpu($c), $c > 0, $c <= {cpu};
                check if operation($o), !["run", "steer", "steer_probe"].contains($o) or req_mem($m), $m > 0, $m <= {mem};
                check if operation($o), !["run", "steer", "steer_probe"].contains($o) or req_timeout($t), $t > 0, $t <= {timeout};
                check if req_net($n), $n <= {net};
                check all req_host($h), {allowed}.contains($h);
                "#),
                ps,
                HashMap::new(),
            )?
            .build(self.root()?)?;
        Ok((token.to_base64()?, hex(&token.revocation_identifiers()[0])))
    }

    /// Authorize `op` for `subject`. `revoked` holds revoked authority-block ids.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails; the error carries the cause.
    pub fn authorize(
        &self,
        grant: &str,
        subject: &str,
        op: &str,
        needs: &Needs,
        revoked: &HashSet<String>,
    ) -> Result<()> {
        self.authorize_id(grant, subject, op, needs, revoked)
            .map(|_| ())
    }

    #[must_use]
    pub fn is_unattenuated(&self, grant: &str) -> bool {
        Biscuit::from_base64(grant, self.public()).is_ok_and(|b| b.block_count() == 1)
    }

    pub(crate) fn authorize_id(
        &self,
        grant: &str,
        subject: &str,
        op: &str,
        needs: &Needs,
        revoked: &HashSet<String>,
    ) -> Result<String> {
        let b = Biscuit::from_base64(grant, self.public())
            .context("grant is not valid for this room")?;
        // Any block's id being revoked kills the token; the authority id revokes every descendant.
        if b.revocation_identifiers()
            .iter()
            .any(|id| revoked.contains(&hex(id)))
        {
            return Err(anyhow!("grant revoked"));
        }
        self.run(&b, op, subject, needs)?;
        Ok(hex(&b.revocation_identifiers()[0]))
    }

    fn run(&self, b: &Biscuit, op: &str, subject: &str, n: &Needs) -> Result<()> {
        let mut code = String::new();
        let mut ps = params(vec![
            ("now", i(now_secs())),
            ("subject", s(subject)),
            ("op", s(op)),
            ("cpu", i(n.cpu_milli)),
            ("mem", i(n.mem_mib)),
            ("timeout", i(n.timeout_secs)),
            ("net", i(i64::from(n.net))),
            ("cmd", s(&n.cmd)),
        ]);
        if let Some(st) = &n.steer {
            code.push_str("req_model({s_model}); req_layer_lo({s_lo}); req_layer_hi({s_hi}); req_coef({s_coef}); req_mode({s_mode}); req_direction({s_dir}); req_tokens({s_tok});\n");
            ps.insert("s_model".into(), s_(&st.model));
            ps.insert("s_lo".into(), i(st.layer_lo));
            ps.insert("s_hi".into(), i(st.layer_hi));
            ps.insert("s_coef".into(), i(st.coef_abs_milli));
            ps.insert("s_mode".into(), s_(&st.mode));
            ps.insert("s_dir".into(), s_(&st.direction));
            ps.insert("s_tok".into(), i(st.tokens));
        }
        if let Some(c) = &n.class {
            code.push_str("req_class({s_class});\n");
            ps.insert("s_class".into(), s_(c));
        }
        code.push_str("req_host(\"\");\n");
        for (k, h) in n.hosts.iter().enumerate() {
            code.push_str(&format!("req_host({{r{k}}});\n"));
            ps.insert(format!("r{k}"), s(h));
        }
        let mut argv_hasher = blake3::Hasher::new();
        argv_hasher.update(b"playbox/argv/v2\0");
        argv_hasher.update(&(n.cmd.len() as u64).to_le_bytes());
        argv_hasher.update(n.cmd.as_bytes());
        argv_hasher.update(&(n.args.len() as u64).to_le_bytes());
        for (k, arg) in n.args.iter().enumerate() {
            argv_hasher.update(&(arg.len() as u64).to_le_bytes());
            argv_hasher.update(arg.as_bytes());
            code.push_str(&format!("req_arg({k}, {{arg{k}}});\n"));
            ps.insert(format!("arg{k}"), s(arg));
        }
        let argv_hash = argv_hasher.finalize().to_hex().to_string();
        let argc = i64::try_from(n.args.len()).unwrap_or(i64::MAX);
        ps.insert("argc".into(), i(argc));
        ps.insert("argv_hash".into(), s(&argv_hash));
        let mut a = AuthorizerBuilder::new()
            .code_with_params(
                &(code + r"
                now({now}); subject({subject}); operation({op});
                req_cpu({cpu}); req_mem({mem}); req_timeout({timeout}); req_net({net}); req_cmd({cmd});
                req_argc({argc}); req_argv_hash({argv_hash});
                allow if true;
                "),
                ps,
                HashMap::new(),
            )?
            .build(b)?;
        // The library's default budget is one millisecond of evaluation. Under load (six steering shards plus their
        // containers on one machine) that produced a spurious "Reached Datalog execution limits" refusal of a valid
        // request. A refusal fails closed, so it was never unsafe, but it was wrong. Time is relaxed; the fact and
        // iteration caps that bound what a hostile token can make us do stay at their defaults.
        let limits = biscuit_auth::datalog::RunLimits {
            max_time: std::time::Duration::from_millis(250),
            ..Default::default()
        };
        a.authorize_with_limits(limits).map(|_| ()).map_err(|e| {
            anyhow!(
                "not authorized: {}",
                readable_refusal(&e.to_string(), now_secs())
            )
        })
    }
}

/// The datalog refusal for a grant past its `exp` reads "check if now($t), $t < 1794798919", which tells a member
/// nothing. When that failed check names a time already gone, say so and what to do; any other refusal is returned
/// unchanged.
fn readable_refusal(raw: &str, now: i64) -> String {
    let expired = raw.split("$t < ").skip(1).find_map(|rest| {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<i64>().ok().filter(|&t| t <= now)
    });
    match expired {
        Some(t) => format!(
            "this grant expired (at unix time {t}); ask the host for a new invite link ({raw})"
        ),
        None => raw.to_string(),
    }
}

/// Biscuit code that narrows only the steering limits of a grant, for [`attenuate`]. Each clause applies to
/// steering operations alone, so the narrowed grant still serves every other operation. Layers and the
/// strength cap can only shrink; `modes` can only be a subset of what the grant already allows (a mode it
/// does not allow stays refused, since both checks must hold).
///
/// # Errors
///
/// Returns an error if the operation fails; the error carries the cause.
pub fn steer_narrowing(
    layer_max: Option<i64>,
    max_coef_milli: Option<i64>,
    modes: Option<&[&str]>,
    max_tokens: Option<i64>,
) -> Result<String> {
    for m in modes.unwrap_or_default() {
        if !matches!(*m, "add" | "clamp" | "ablate") {
            return Err(anyhow!("unknown steer mode {m:?}"));
        }
    }
    let sops = r#"operation($o), !["steer", "steer_probe"].contains($o)"#;
    let mut out = String::new();
    if let Some(l) = layer_max {
        out.push_str(&format!(
            "check if {sops} or req_layer_hi($h), $h <= {l};\n"
        ));
    }
    if let Some(c) = max_coef_milli {
        out.push_str(&format!("check if {sops} or req_coef($c), $c <= {c};\n"));
    }
    if let Some(t) = max_tokens {
        out.push_str(&format!("check if {sops} or req_tokens($t), $t <= {t};\n"));
    }
    if let Some(ms) = modes {
        let list = ms
            .iter()
            .map(|m| format!("\"{m}\""))
            .collect::<Vec<_>>()
            .join(", ");
        // An empty list allows no mode: `[""]` contains nothing a request can ask for.
        let list = if list.is_empty() {
            "\"\"".to_string()
        } else {
            list
        };
        out.push_str(&format!(
            "check if operation($o), !{} or req_mode($m), [{list}].contains($m);\n",
            r#"["steer"].contains($o)"#
        ));
    }
    Ok(out)
}

/// Narrow a token without the root key. Blocks added this way can only add checks that further
/// restrict what the token allows.
///
/// # Errors
///
/// Returns an error if the operation fails; the error carries the cause.
pub fn attenuate(token: &str, code: &str) -> Result<String> {
    let block = BlockBuilder::new().code(code)?;
    let t = UnverifiedBiscuit::from_base64(token)?.append(block)?;
    Ok(t.to_base64()?)
}

#[cfg(test)]
mod refusal_tests {
    use super::readable_refusal;

    #[test]
    fn an_expired_grant_says_so() {
        let raw = "an allow policy matched (policy index: 0), and the following checks failed: Check n°1 in block n°0: check if now($t), $t < 1000";
        let m = readable_refusal(raw, 2000);
        assert!(
            m.contains("expired") && m.contains("new invite link"),
            "{m}"
        );
    }

    #[test]
    fn other_refusals_and_live_grants_pass_through() {
        let raw = "checks failed: check if now($t), $t < 5000";
        assert_eq!(readable_refusal(raw, 2000), raw);
        assert_eq!(
            readable_refusal("check if req_cpu($c), $c <= 2", 2000),
            "check if req_cpu($c), $c <= 2"
        );
    }
    #[test]
    fn non_positive_or_non_finite_task_limits_and_zeroed_grants_authorize_no_tasks() {
        use super::{attenuate, Authority, Caps, Needs};
        use crate::wire::Op;
        use playbox_runner::TaskSpec;
        use std::collections::HashSet;

        let auth = Authority::from_seed("room", &[5u8; 32]).unwrap();
        let rev = HashSet::new();
        let (grant, _) = auth
            .mint_grant(
                "alice",
                3600,
                &Caps {
                    cpu_milli: 2000,
                    mem_mib: 1024,
                    timeout_secs: 60,
                    net: false,
                    hosts: vec![],
                },
            )
            .unwrap();
        assert!(auth
            .authorize(&grant, "alice", "echo", &Needs::default(), &rev)
            .is_ok());

        for bad in [
            TaskSpec {
                cpus: 0.0,
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                cpus: -1.0,
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                cpus: f32::NAN,
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                cpus: f32::INFINITY,
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                cpus: f32::NEG_INFINITY,
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                mem_mib: 0,
                ..TaskSpec::new(&["true"])
            },
            TaskSpec {
                timeout_secs: 0,
                ..TaskSpec::new(&["true"])
            },
        ] {
            let needs = Op::Run {
                base: "main".into(),
                spec: bad.clone(),
                warm: false,
                keep: false,
                sync: playbox_runner::SyncMode::Full,
            }
            .needs();
            assert!(
                auth.authorize(&grant, "alice", "run", &needs, &rev)
                    .is_err(),
                "{bad:?} must be rejected by Biscuit"
            );
        }

        // Narrowing a grant to cpu <= 0 still permits echo/pull/push, and rejects every task.
        let narrowed = attenuate(&grant, "check if req_cpu($c), $c <= 0;").unwrap();
        assert!(auth
            .authorize(&narrowed, "alice", "echo", &Needs::default(), &rev)
            .is_ok());
        for cpus in [0.0, 0.5, 1.0] {
            let needs = Op::Run {
                base: "main".into(),
                spec: TaskSpec {
                    cpus,
                    ..TaskSpec::new(&["true"])
                },
                warm: false,
                keep: false,
                sync: playbox_runner::SyncMode::Full,
            }
            .needs();
            assert!(auth
                .authorize(&narrowed, "alice", "run", &needs, &rev)
                .is_err());
        }
    }
}

/// Regression property tests for the bug bank (fix 1944ea0): invite/grant expiry was computed as
/// `now_secs() + ttl_secs`, which overflowed (panic in debug) for extreme TTLs. Property
/// (invariant): for every `i64` TTL — concentrated at the overflow edges — minting never panics;
/// it either yields a token or returns an ordinary error.
#[cfg(test)]
mod bugbank {
    use super::*;
    use proptest::prelude::*;

    prop_compose! {
        /// Edge-biased TTLs: most mass at values where `now + ttl` overflows `i64`.
        fn bb_ttl()(ttl in prop_oneof![
            4 => prop_oneof![Just(i64::MAX), Just(i64::MIN), Just(i64::MAX - 1), Just(i64::MIN + 1)],
            2 => i64::MAX - 10_000_000..=i64::MAX,
            2 => i64::MIN..=(i64::MIN + 10_000_000),
            2 => any::<i64>(),
        ]) -> i64 { ttl }
    }

    #[test]
    fn minting_never_overflows_expiry_math_for_any_ttl() {
        let auth = Authority::new("bugbank-ttl");
        let caps = Caps {
            cpu_milli: 1000,
            mem_mib: 64,
            timeout_secs: 60,
            net: false,
            hosts: Vec::new(),
        };
        proptest!(ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::default()
        }, |(ttl in bb_ttl())| {
            // A panic in either call fails the property outright.
            let invite = auth.mint_invite(ttl);
            let grant = auth.mint_grant("subject", ttl, &caps);
            if let Ok((token, id)) = invite {
                prop_assert!(!token.is_empty() && !id.is_empty(), "a minted invite is non-empty");
            }
            if let Ok((token, id)) = grant {
                prop_assert!(!token.is_empty() && !id.is_empty(), "a minted grant is non-empty");
            }
        });
    }
}
