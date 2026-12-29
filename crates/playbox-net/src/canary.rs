//! https://github.com/Epistetechnician/playbox/blob/main/docs/canaries.md

use crate::audit::{self, Audit};
use crate::sync::LockExt;
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose, Engine as _};
use playbox_runner::secrets::{valid_name, Canary};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub const KEY_FILE: &str = "canary.key";
const TOKEN_LEN: usize = 40;
const MAX_LIVE_SCAN: usize = 8 * 1024 * 1024;

#[must_use]
pub fn token(key: &[u8; 32], member: &str) -> String {
    const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut hasher = blake3::Hasher::new_keyed(key);
    hasher.update(b"playbox member canary v1\0");
    hasher.update(member.as_bytes());
    let mut stream = hasher.finalize_xof();
    let mut out = String::with_capacity(TOKEN_LEN);
    while out.len() < TOKEN_LEN {
        let mut b = [0u8; 1];
        stream.fill(&mut b);
        if b[0] < 248 {
            out.push(char::from(ALPHABET[usize::from(b[0] % 62)]));
        }
    }
    out
}

fn forms(token: &str) -> Vec<String> {
    let hex: String = token.bytes().map(|b| format!("{b:02x}")).collect();
    let mut out = vec![token.to_string(), hex.to_uppercase(), hex];
    for pad in 0..3usize {
        let mut raw = vec![0u8; pad];
        raw.extend_from_slice(token.as_bytes());
        let (from, to) = ((pad * 8).div_ceil(6), raw.len() * 8 / 6);
        for engine in [
            &general_purpose::STANDARD_NO_PAD,
            &general_purpose::URL_SAFE_NO_PAD,
        ] {
            out.push(engine.encode(&raw)[from..to].to_string());
        }
    }
    out
}

#[must_use]
pub fn trace<'a>(
    key: &[u8; 32],
    members: impl IntoIterator<Item = &'a String>,
    text: &str,
) -> Vec<String> {
    let packed: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    members
        .into_iter()
        .filter(|m| {
            forms(&token(key, m))
                .iter()
                .any(|f| packed.contains(f.as_str()))
        })
        .cloned()
        .collect()
}

pub fn planted_members(log: &Path) -> Result<BTreeSet<String>> {
    let text =
        std::fs::read_to_string(log).with_context(|| format!("reading {}", log.display()))?;
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let (_, entries) = audit::verify_lines(&lines, None)
        .with_context(|| format!("{} does not verify", log.display()))?;
    Ok(entries
        .iter()
        .filter(|e| e["event"] == "canary_planted")
        .filter_map(|e| e["f"]["member"].as_str().map(str::to_string))
        .collect())
}

pub(crate) struct Canaries {
    name: String,
    key: [u8; 32],
    planted: Mutex<BTreeSet<String>>,
    audit: Arc<Audit>,
}

impl Canaries {
    pub(crate) fn open(name: &str, key: [u8; 32], audit: Arc<Audit>) -> Result<Self> {
        if !valid_name(name) {
            bail!("bad canary name {name:?}");
        }
        let log = audit
            .path()
            .context("canaries need an audit log kept in a file, or a leak could not be traced")?;
        let planted = Mutex::new(planted_members(log)?);
        Ok(Self {
            name: name.to_string(),
            key,
            planted,
            audit,
        })
    }

    pub(crate) fn plant(&self, member: &str) -> Canary {
        if self.planted.lock_recover().insert(member.to_string()) {
            self.audit
                .record_private("canary_planted", None, json!({ "member": member }));
        }
        Canary {
            name: self.name.clone(),
            value: token(&self.key, member),
        }
    }

    pub(crate) fn watch(&self, from: &str, place: &str, text: &str) {
        let members = self.planted.lock_recover().clone();
        self.report(from, place, &trace(&self.key, &members, text));
    }

    pub(crate) fn watch_own(&self, from: &str, place: &str, bytes: &[u8]) {
        let text = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_LIVE_SCAN)]);
        self.report(
            from,
            place,
            &trace(&self.key, std::iter::once(&from.to_string()), &text),
        );
    }

    fn report(&self, from: &str, place: &str, owners: &[String]) {
        for owner in owners {
            let details: Value = json!({ "member": owner, "place": place, "seen_from": from });
            self.audit.record_private("canary_seen", None, details);
            eprintln!(
                "playbox: a planted secret given to member {owner} appeared in {place} from {from}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // REQ: BOX-9 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
    #[test]
    fn a_token_is_unique_to_its_key_and_member_and_found_in_common_encodings() {
        let (key, ann, bob) = ([7u8; 32], "ann".to_string(), "bob".to_string());
        let t = token(&key, &ann);
        assert_eq!(t.len(), TOKEN_LEN);
        assert_eq!(t, token(&key, &ann));
        assert_ne!(t, token(&key, &bob));
        assert_ne!(t, token(&[8u8; 32], &ann));

        let members = [ann, bob];
        let hex: String = t.bytes().map(|b| format!("{b:02x}")).collect();
        let mut leaks = vec![
            format!("password={t};"),
            format!("{}\n  {}", &t[..17], &t[17..]),
            hex.to_uppercase(),
            hex,
        ];
        for before in ["", "a", "ab", "abc"] {
            for after in ["", "\n", "yz"] {
                let raw = format!("{before}{t}{after}");
                leaks.push(general_purpose::STANDARD.encode(&raw));
                leaks.push(general_purpose::URL_SAFE_NO_PAD.encode(&raw));
            }
        }
        for leak in leaks {
            assert_eq!(trace(&key, &members, &leak), members[..1], "{leak}");
        }
        for clean in ["", "nothing here", &t[1..], &t.to_lowercase()] {
            assert!(trace(&key, &members, clean).is_empty(), "{clean}");
        }
    }
}
