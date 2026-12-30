//! https://github.com/Epistetechnician/playbox/blob/main/docs/canaries.md

use crate::audit::{self, Audit};
use crate::sync::LockExt;
use aho_corasick::AhoCorasick;
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose, Engine as _};
use playbox_git::ObjectCheck;
use playbox_runner::egress::RequestWatch;
use playbox_runner::secrets::{valid_name, Canary};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub const KEY_FILE: &str = "canary.key";
const TOKEN_LEN: usize = 40;
const MAX_LIVE_SCAN: usize = 8 * 1024 * 1024;
const SCAN_CHUNK: usize = 64 * 1024;
const JSON_DEPTH: usize = 4;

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

struct Matcher {
    automaton: AhoCorasick,
    owners: Vec<String>,
    longest: usize,
}

impl Matcher {
    fn new(key: &[u8; 32], members: &BTreeSet<String>) -> Result<Self> {
        let mut patterns = Vec::new();
        let mut owners = Vec::new();
        for m in members {
            for f in forms(&token(key, m)) {
                patterns.push(f);
                owners.push(m.clone());
            }
        }
        Ok(Self {
            automaton: AhoCorasick::new(&patterns)?,
            owners,
            longest: patterns.iter().map(String::len).max().unwrap_or(0),
        })
    }
}

struct Scanner {
    matcher: Arc<Matcher>,
    window: Vec<u8>,
    found: BTreeSet<String>,
}

impl Scanner {
    fn new(matcher: Arc<Matcher>) -> Self {
        Self {
            matcher,
            window: Vec::new(),
            found: BTreeSet::new(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        for piece in bytes.chunks(SCAN_CHUNK) {
            self.window
                .extend(piece.iter().filter(|b| !b.is_ascii_whitespace()));
            if self.window.len() >= SCAN_CHUNK {
                self.search();
                let keep = self.matcher.longest.saturating_sub(1);
                self.window.drain(..self.window.len().saturating_sub(keep));
            }
        }
    }

    fn search(&mut self) {
        for hit in self
            .matcher
            .automaton
            .find_overlapping_iter(self.window.as_slice())
        {
            let owner = &self.matcher.owners[hit.pattern().as_usize()];
            if !self.found.contains(owner) {
                self.found.insert(owner.clone());
            }
        }
    }

    fn end(&mut self) {
        self.search();
        self.window.clear();
    }

    fn part(&mut self, bytes: &[u8]) {
        self.feed(bytes);
        self.end();
        for (k, v) in url::form_urlencoded::parse(bytes) {
            self.feed(k.as_bytes());
            self.feed(v.as_bytes());
        }
        self.end();
        if let Ok(v) = serde_json::from_slice(bytes) {
            self.json(&v, JSON_DEPTH);
        }
    }

    fn json(&mut self, v: &Value, depth: usize) {
        match v {
            Value::String(s) => {
                self.feed(s.as_bytes());
                self.end();
                if depth > 0 && s.trim_start().starts_with(['{', '[', '"']) {
                    if let Ok(inner) = serde_json::from_str(s) {
                        self.json(&inner, depth - 1);
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|v| self.json(v, depth)),
            Value::Object(o) => {
                for (k, v) in o {
                    self.feed(k.as_bytes());
                    self.end();
                    self.json(v, depth);
                }
            }
            _ => {}
        }
    }
}

struct PushCheck<'a> {
    canaries: &'a Canaries,
    from: String,
    scanner: Scanner,
}

impl ObjectCheck for PushCheck<'_> {
    fn feed(&mut self, bytes: &[u8]) {
        self.scanner.feed(bytes);
    }

    fn finish(&mut self) -> Result<()> {
        self.scanner.end();
        if self.scanner.found.is_empty() {
            return Ok(());
        }
        for owner in &self.scanner.found {
            self.canaries.record(&self.from, "a push", owner, true);
        }
        Err(crate::handler::refuse("the host refused this push"))
    }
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
    matcher: Mutex<Option<(usize, Arc<Matcher>)>>,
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
            matcher: Mutex::new(None),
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

    /// Members are only ever added, so their number says whether the last matcher is still current. https://github.com/Epistetechnician/playbox/blob/main/docs/canaries.md#what-is-blocked
    fn matcher(&self) -> Result<Arc<Matcher>> {
        let mut cached = self.matcher.lock_recover();
        let planted = self.planted.lock_recover().clone();
        if let Some((n, m)) = cached.as_ref() {
            if *n == planted.len() {
                return Ok(m.clone());
            }
        }
        let m = Arc::new(Matcher::new(&self.key, &planted)?);
        *cached = Some((planted.len(), m.clone()));
        Ok(m)
    }

    /// Refuses any request from a task that holds a token. Each member found is reported once per task and upstream. https://github.com/Epistetechnician/playbox/blob/main/docs/canaries.md#what-is-blocked
    pub(crate) fn request_watch(self: &Arc<Self>, from: &str) -> RequestWatch {
        let (this, from) = (Arc::clone(self), from.to_string());
        let reported = Mutex::new(BTreeSet::new());
        RequestWatch::new(move |upstream, parts| {
            let Ok(matcher) = this.matcher() else {
                return true;
            };
            let mut scanner = Scanner::new(matcher);
            for p in parts {
                scanner.part(p);
            }
            for owner in &scanner.found {
                if reported
                    .lock_recover()
                    .insert((upstream.to_string(), owner.clone()))
                {
                    this.record(&from, &format!("a request to {upstream}"), owner, true);
                }
            }
            !scanner.found.is_empty()
        })
    }

    pub(crate) fn push_check(&self, from: &str) -> Result<impl ObjectCheck + '_> {
        Ok(PushCheck {
            canaries: self,
            from: from.to_string(),
            scanner: Scanner::new(self.matcher()?),
        })
    }

    fn report(&self, from: &str, place: &str, owners: &[String]) {
        for owner in owners {
            self.record(from, place, owner, false);
        }
    }

    fn record(&self, from: &str, place: &str, owner: &str, blocked: bool) {
        let mut details = json!({ "member": owner, "place": place, "seen_from": from });
        if blocked {
            details["blocked"] = json!(true);
        }
        self.audit.record_private("canary_seen", None, details);
        let end = if blocked { ", and was blocked" } else { "" };
        eprintln!(
            "playbox: a planted secret given to member {owner} appeared in {place} from {from}{end}"
        );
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

    // REQ: BOX-11 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md
    #[test]
    fn the_scanner_finds_a_token_across_pieces_and_inside_encoded_requests() {
        let key = [7u8; 32];
        let members: BTreeSet<String> = ["ann".to_string(), "bob".to_string()].into();
        let matcher = Arc::new(Matcher::new(&key, &members).unwrap());
        let t = token(&key, "ann");

        for form in forms(&t) {
            for lead in [
                0,
                1,
                SCAN_CHUNK - 20,
                SCAN_CHUNK - 1,
                SCAN_CHUNK,
                3 * SCAN_CHUNK - 7,
            ] {
                let text = format!("{}{form}{}", "x".repeat(lead), ".".repeat(SCAN_CHUNK));
                for step in [997, SCAN_CHUNK, text.len()] {
                    let mut s = Scanner::new(matcher.clone());
                    text.as_bytes().chunks(step).for_each(|c| s.feed(c));
                    s.end();
                    assert_eq!(s.found, ["ann".to_string()].into(), "{lead} {step}");
                }
            }
        }

        let part = |bytes: &[u8]| {
            let mut s = Scanner::new(matcher.clone());
            s.part(bytes);
            s.found
        };
        let wrapped = format!("{}\n{}", &t[..9], &t[9..]);
        let percent: String = t.bytes().map(|b| format!("%{b:02X}")).collect();
        let escaped: String = t.bytes().map(|b| format!("\\u{b:04x}")).collect();
        let arguments = json!({ "text": wrapped }).to_string();
        let leaks = [
            format!("q={percent}&x=1"),
            json!({ "messages": [{ "content": wrapped }] }).to_string(),
            json!({ "calls": [{ "arguments": arguments }] }).to_string(),
            json!({ (wrapped.clone()): 1 }).to_string(),
            format!("{{\"content\":\"{escaped}\"}}"),
        ];
        for leak in leaks {
            assert_eq!(part(leak.as_bytes()), ["ann".to_string()].into(), "{leak}");
        }
        let both = format!("{t} {}", token(&key, "bob"));
        assert_eq!(part(both.as_bytes()), members);
        assert!(part(json!({ "content": &t[1..] }).to_string().as_bytes()).is_empty());
    }
}
