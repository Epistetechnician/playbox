//! TTL work leases, closed-search-space tracking, and frontier-invalidation signals.
//!
//! Coordinates multi-agent rooms so agents do not collide on the same task/lemma/branch
//! or keep working on branches that a frontier promotion has already invalidated.
//! State is persisted atomically to `<state dir>/leases.json` and every transition is
//! recorded in the room's signed audit log and live feed.

use crate::sync::LockExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::Mutex,
};

pub const DEFAULT_TTL_SECS: u64 = 900;
pub const MIN_TTL_SECS: u64 = 1;
pub const MAX_TTL_SECS: u64 = 86_400;
const MAX_SCOPE_LEN: usize = 160;
const MAX_SUMMARY_LEN: usize = 240;
const MAX_EVIDENCE_LEN: usize = 240;
const MAX_HISTORY: usize = 256;
const MAX_CLOSED: usize = 2048;

pub const VALID_VERDICTS: &[&str] = &["proved", "disproved", "exhausted", "dead_end", "superseded"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseStatus {
    Active,
    Released,
    Completed,
    Superseded,
    Invalidated,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkLease {
    pub id: String,
    pub scope: String,
    pub owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default)]
    pub frontier: String,
    #[serde(default)]
    pub summary: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub expires_ms: u64,
    pub ttl_secs: u64,
    pub status: LeaseStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedSpace {
    pub scope: String,
    pub closed_by: String,
    #[serde(default)]
    pub frontier: String,
    pub verdict: String,
    #[serde(default)]
    pub evidence: String,
    pub closed_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontierState {
    #[serde(default)]
    pub frontier: String,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub updated_ms: u64,
    #[serde(default)]
    pub advanced_by: String,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimOutcome {
    pub lease: WorkLease,
    pub renewed: bool,
    pub frontier: FrontierState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseOutcome {
    pub lease: WorkLease,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<ClosedSpace>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseOutcome {
    pub closed: ClosedSpace,
    pub invalidated: Vec<WorkLease>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdvanceOutcome {
    pub frontier: FrontierState,
    pub completed: Vec<WorkLease>,
    pub invalidated: Vec<WorkLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<ClosedSpace>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObligationNode {
    pub scope: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub is_target: bool,
    #[serde(default = "default_target_weight_bps")]
    pub weight_bps: u32,
}

fn default_target_weight_bps() -> u32 {
    10_000
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    frontier: FrontierState,
    #[serde(default)]
    active: BTreeMap<String, WorkLease>,
    #[serde(default)]
    closed: BTreeMap<String, ClosedSpace>,
    #[serde(default)]
    history: VecDeque<WorkLease>,
    #[serde(default)]
    dag: BTreeMap<String, ObligationNode>,
    #[serde(default)]
    seq: u64,
}

#[derive(Default)]
struct Inner {
    frontier: FrontierState,
    active: BTreeMap<String, WorkLease>,
    closed: BTreeMap<String, ClosedSpace>,
    history: VecDeque<WorkLease>,
    dag: BTreeMap<String, ObligationNode>,
    seq: u64,
    path: Option<PathBuf>,
}

pub struct LeaseBook {
    inner: Mutex<Inner>,
}

fn clip(s: &str, max: usize) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = flat.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_string()
    } else {
        trimmed.chars().take(max).collect()
    }
}

pub fn normalize_scope(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("lease scope cannot be empty".into());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("lease scope cannot contain control characters".into());
    }
    let norm: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if norm.chars().count() > MAX_SCOPE_LEN {
        return Err(format!("lease scope exceeds {MAX_SCOPE_LEN} characters"));
    }
    Ok(norm)
}

fn check_verdict(raw: &str) -> Result<String, String> {
    let v = raw.trim().to_ascii_lowercase();
    if VALID_VERDICTS.contains(&v.as_str()) {
        Ok(v)
    } else {
        Err(format!(
            "invalid verdict {raw:?}; use one of: {}",
            VALID_VERDICTS.join(", ")
        ))
    }
}

fn clamp_ttl(ttl_secs: Option<u64>) -> u64 {
    ttl_secs
        .unwrap_or(DEFAULT_TTL_SECS)
        .clamp(MIN_TTL_SECS, MAX_TTL_SECS)
}

fn make_lease_id(seq: u64, scope: &str, owner: &str, now_ms: u64) -> String {
    let mut h = blake3::Hasher::new();
    h.update(&seq.to_le_bytes());
    h.update(b":");
    h.update(scope.as_bytes());
    h.update(b":");
    h.update(owner.as_bytes());
    h.update(b":");
    h.update(&now_ms.to_le_bytes());
    let hex = h.finalize().to_hex();
    format!("lease-{}-{}", seq, &hex[..8])
}

impl LeaseBook {
    /// Open or create a lease book. When `path` is `None`, state is kept in memory only.
    ///
    /// # Errors
    ///
    /// Returns an error if an existing lease file cannot be read or parsed.
    pub fn open(path: Option<PathBuf>) -> anyhow::Result<Self> {
        let mut inner = Inner {
            path: path.clone(),
            ..Default::default()
        };
        if let Some(p) = &path {
            match std::fs::read_to_string(p) {
                Ok(text) => {
                    let saved: Saved = serde_json::from_str(&text)
                        .map_err(|e| anyhow::anyhow!("corrupt lease store {}: {e}", p.display()))?;
                    inner.frontier = saved.frontier;
                    inner.active = saved.active;
                    inner.closed = saved.closed;
                    inner.history = saved.history;
                    inner.dag = saved.dag;
                    inner.seq = saved.seq;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Self {
            inner: Mutex::new(inner),
        })
    }

    fn save(inner: &Inner) {
        let Some(path) = &inner.path else { return };
        let saved = Saved {
            frontier: inner.frontier.clone(),
            active: inner.active.clone(),
            closed: inner.closed.clone(),
            history: inner.history.clone(),
            dag: inner.dag.clone(),
            seq: inner.seq,
        };
        let result = serde_json::to_vec_pretty(&saved)
            .map_err(anyhow::Error::from)
            .and_then(|b| crate::write_atomic(path, &b).map_err(Into::into));
        if let Err(e) = result {
            eprintln!(
                "playbox: could not save leases to {}: {e:#}",
                path.display()
            );
        }
    }

    fn push_history(inner: &mut Inner, lease: WorkLease) {
        inner.history.push_back(lease);
        while inner.history.len() > MAX_HISTORY {
            inner.history.pop_front();
        }
    }

    fn sweep_expired(inner: &mut Inner, now_ms: u64) -> Vec<WorkLease> {
        let expired_keys: Vec<String> = inner
            .active
            .iter()
            .filter(|(_, l)| l.expires_ms <= now_ms)
            .map(|(k, _)| k.clone())
            .collect();
        let mut expired = Vec::with_capacity(expired_keys.len());
        for k in expired_keys {
            if let Some(mut l) = inner.active.remove(&k) {
                l.status = LeaseStatus::Expired;
                l.updated_ms = now_ms;
                l.reason = Some("TTL expired".into());
                Self::push_history(inner, l.clone());
                expired.push(l);
            }
        }
        expired
    }

    fn find_active_key(inner: &Inner, target: &str) -> Option<String> {
        let t = target.trim();
        if let Ok(norm) = normalize_scope(t) {
            if inner.active.contains_key(&norm) {
                return Some(norm);
            }
        }
        inner
            .active
            .iter()
            .find(|(_, l)| l.id == t || l.branch.as_deref() == Some(t))
            .map(|(k, _)| k.clone())
    }

    /// Claim a TTL work lease on `scope`, failing closed if the scope is closed,
    /// anchored to a stale frontier, or actively leased by another member.
    #[allow(clippy::too_many_arguments)]
    pub fn claim(
        &self,
        owner: &str,
        scope: &str,
        branch: Option<&str>,
        frontier: Option<&str>,
        ttl_secs: Option<u64>,
        summary: Option<&str>,
        now_ms: u64,
    ) -> Result<ClaimOutcome, String> {
        let scope = normalize_scope(scope)?;
        let ttl = clamp_ttl(ttl_secs);
        let branch = branch
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| clip(s, MAX_SCOPE_LEN));
        let summary = summary
            .map(|s| clip(s, MAX_SUMMARY_LEN))
            .unwrap_or_default();
        let req_frontier = frontier
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| clip(s, 128));

        let mut inner = self.inner.lock_recover();
        let swept = Self::sweep_expired(&mut inner, now_ms);

        if let Some(closed) = inner.closed.get(&scope) {
            if !swept.is_empty() {
                Self::save(&inner);
            }
            return Err(format!(
                "scope '{scope}' is closed ({} by {}): {}",
                closed.verdict,
                closed.closed_by,
                if closed.evidence.is_empty() {
                    "no evidence recorded"
                } else {
                    &closed.evidence
                }
            ));
        }

        if !inner.frontier.frontier.is_empty() {
            if let Some(ref f) = req_frontier {
                if f != &inner.frontier.frontier {
                    if !swept.is_empty() {
                        Self::save(&inner);
                    }
                    return Err(format!(
                        "stale frontier '{f}': current frontier is '{}' (gen {}); pull and rebase before claiming",
                        inner.frontier.frontier, inner.frontier.generation
                    ));
                }
            }
        }

        let effective_frontier = req_frontier.unwrap_or_else(|| inner.frontier.frontier.clone());
        let expires_ms = now_ms.saturating_add(ttl.saturating_mul(1000));

        if let Some(ref b) = branch {
            if let Some(conflict) = inner
                .active
                .values()
                .find(|l| l.branch.as_deref() == Some(b.as_str()) && l.scope != scope)
            {
                if !swept.is_empty() {
                    Self::save(&inner);
                }
                return Err(format!(
                    "branch '{b}' is already leased by {} for scope '{}' until {} ms (lease {})",
                    conflict.owner, conflict.scope, conflict.expires_ms, conflict.id
                ));
            }
        }

        if let Some(existing) = inner.active.get_mut(&scope) {
            if existing.owner == owner {
                existing.updated_ms = now_ms;
                existing.expires_ms = expires_ms;
                existing.ttl_secs = ttl;
                if branch.is_some() {
                    existing.branch = branch;
                }
                if !summary.is_empty() {
                    existing.summary = summary;
                }
                if !effective_frontier.is_empty() {
                    existing.frontier = effective_frontier;
                }
                let lease = existing.clone();
                let frontier_state = inner.frontier.clone();
                Self::save(&inner);
                return Ok(ClaimOutcome {
                    lease,
                    renewed: true,
                    frontier: frontier_state,
                });
            }
            let msg = format!(
                "scope '{scope}' is already leased by {} until {} ms (lease {}{})",
                existing.owner,
                existing.expires_ms,
                existing.id,
                existing
                    .branch
                    .as_deref()
                    .map(|b| format!(", branch {b}"))
                    .unwrap_or_default()
            );
            if !swept.is_empty() {
                Self::save(&inner);
            }
            return Err(msg);
        }

        inner.seq = inner.seq.saturating_add(1);
        let id = make_lease_id(inner.seq, &scope, owner, now_ms);
        let lease = WorkLease {
            id,
            scope: scope.clone(),
            owner: owner.to_string(),
            branch,
            frontier: effective_frontier,
            summary,
            created_ms: now_ms,
            updated_ms: now_ms,
            expires_ms,
            ttl_secs: ttl,
            status: LeaseStatus::Active,
            reason: None,
            superseded_by: None,
        };
        inner.active.insert(scope, lease.clone());
        let frontier_state = inner.frontier.clone();
        Self::save(&inner);
        Ok(ClaimOutcome {
            lease,
            renewed: false,
            frontier: frontier_state,
        })
    }

    /// Renew an active lease by scope, lease id, or branch. Owner-only (or host).
    /// Fails closed if the lease expired or the room frontier advanced past the lease's anchor.
    pub fn renew(
        &self,
        owner: &str,
        target: &str,
        ttl_secs: Option<u64>,
        now_ms: u64,
    ) -> Result<WorkLease, String> {
        let mut inner = self.inner.lock_recover();
        let swept = Self::sweep_expired(&mut inner, now_ms);
        let Some(key) = Self::find_active_key(&inner, target) else {
            if !swept.is_empty() {
                Self::save(&inner);
            }
            if let Some(prev) = inner.history.iter().rev().find(|l| {
                l.id == target
                    || l.scope == target.trim()
                    || l.branch.as_deref() == Some(target.trim())
            }) {
                return Err(format!(
                    "lease '{}' ({}) is {:?}{}",
                    prev.id,
                    prev.scope,
                    prev.status,
                    prev.reason
                        .as_deref()
                        .map(|r| format!(": {r}"))
                        .unwrap_or_default()
                ));
            }
            return Err(format!("no active lease matching '{target}'"));
        };

        let is_owner = {
            let l = &inner.active[&key];
            l.owner == owner || owner == "host"
        };
        if !is_owner {
            if !swept.is_empty() {
                Self::save(&inner);
            }
            return Err(format!(
                "only lease owner {} (or host) may renew '{key}'",
                inner.active[&key].owner
            ));
        }

        let current_frontier = inner.frontier.frontier.clone();
        let lease_frontier = inner.active[&key].frontier.clone();
        if !current_frontier.is_empty()
            && !lease_frontier.is_empty()
            && lease_frontier != current_frontier
        {
            let mut l = inner.active.remove(&key).expect("key exists");
            l.status = LeaseStatus::Invalidated;
            l.updated_ms = now_ms;
            l.superseded_by = Some(current_frontier.clone());
            l.reason = Some(format!("frontier advanced to {current_frontier}"));
            Self::push_history(&mut inner, l);
            Self::save(&inner);
            return Err(format!(
                "lease for '{key}' was invalidated: frontier advanced from '{lease_frontier}' to '{current_frontier}'; abort and rebase"
            ));
        }

        let ttl = clamp_ttl(ttl_secs);
        let lease = inner.active.get_mut(&key).expect("key exists");
        lease.ttl_secs = ttl;
        lease.updated_ms = now_ms;
        lease.expires_ms = now_ms.saturating_add(ttl.saturating_mul(1000));
        let out = lease.clone();
        Self::save(&inner);
        Ok(out)
    }

    /// Release or complete an active lease, optionally recording a closed-search-space verdict.
    #[allow(clippy::too_many_arguments)]
    pub fn release(
        &self,
        owner: &str,
        target: &str,
        outcome: Option<&str>,
        reason: Option<&str>,
        close_verdict: Option<&str>,
        evidence: Option<&str>,
        now_ms: u64,
    ) -> Result<ReleaseOutcome, String> {
        let status = match outcome.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("released") => LeaseStatus::Released,
            Some("completed") => LeaseStatus::Completed,
            Some(other) => {
                return Err(format!(
                    "invalid release outcome {other:?}; use 'released' or 'completed'"
                ))
            }
        };
        let verdict = close_verdict
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(check_verdict)
            .transpose()?;

        let mut inner = self.inner.lock_recover();
        let swept = Self::sweep_expired(&mut inner, now_ms);
        let Some(key) = Self::find_active_key(&inner, target) else {
            if !swept.is_empty() {
                Self::save(&inner);
            }
            return Err(format!("no active lease matching '{target}'"));
        };
        if inner.active[&key].owner != owner && owner != "host" {
            if !swept.is_empty() {
                Self::save(&inner);
            }
            return Err(format!(
                "only lease owner {} (or host) may release '{key}'",
                inner.active[&key].owner
            ));
        }

        let mut lease = inner.active.remove(&key).expect("key exists");
        lease.status = status;
        lease.updated_ms = now_ms;
        lease.reason = reason
            .map(|r| clip(r, MAX_SUMMARY_LEN))
            .filter(|r| !r.is_empty());
        Self::push_history(&mut inner, lease.clone());

        let closed = if let Some(v) = verdict {
            let entry = ClosedSpace {
                scope: lease.scope.clone(),
                closed_by: owner.to_string(),
                frontier: if inner.frontier.frontier.is_empty() {
                    lease.frontier.clone()
                } else {
                    inner.frontier.frontier.clone()
                },
                verdict: v,
                evidence: evidence
                    .map(|e| clip(e, MAX_EVIDENCE_LEN))
                    .unwrap_or_default(),
                closed_ms: now_ms,
            };
            Self::insert_closed(&mut inner, entry.clone());
            Some(entry)
        } else {
            None
        };

        Self::save(&inner);
        Ok(ReleaseOutcome { lease, closed })
    }

    fn insert_closed(inner: &mut Inner, entry: ClosedSpace) {
        if inner.closed.len() >= MAX_CLOSED && !inner.closed.contains_key(&entry.scope) {
            if let Some(oldest_key) = inner
                .closed
                .iter()
                .min_by_key(|(_, v)| v.closed_ms)
                .map(|(k, _)| k.clone())
            {
                inner.closed.remove(&oldest_key);
            }
        }
        inner.closed.insert(entry.scope.clone(), entry);
    }

    /// Close a search space (e.g. proved lemma or dead end) and supersede any active lease on it.
    pub fn close_space(
        &self,
        actor: &str,
        scope: &str,
        verdict: &str,
        evidence: &str,
        frontier: Option<&str>,
        now_ms: u64,
    ) -> Result<CloseOutcome, String> {
        let scope = normalize_scope(scope)?;
        let verdict = check_verdict(verdict)?;
        let evidence = clip(evidence, MAX_EVIDENCE_LEN);

        let mut inner = self.inner.lock_recover();
        let _ = Self::sweep_expired(&mut inner, now_ms);

        let eff_frontier = frontier
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| clip(s, 128))
            .unwrap_or_else(|| inner.frontier.frontier.clone());

        let closed = ClosedSpace {
            scope: scope.clone(),
            closed_by: actor.to_string(),
            frontier: eff_frontier,
            verdict: verdict.clone(),
            evidence,
            closed_ms: now_ms,
        };
        Self::insert_closed(&mut inner, closed.clone());

        let mut invalidated = Vec::new();
        if let Some(mut l) = inner.active.remove(&scope) {
            l.status = LeaseStatus::Superseded;
            l.updated_ms = now_ms;
            l.reason = Some(format!("search space closed ({verdict} by {actor})"));
            Self::push_history(&mut inner, l.clone());
            invalidated.push(l);
        }

        Self::save(&inner);
        Ok(CloseOutcome {
            closed,
            invalidated,
        })
    }

    /// Advance the room's frontier to `new_frontier`, completing the winning lease (if any)
    /// and invalidating all active leases anchored to an older frontier.
    #[allow(clippy::too_many_arguments)]
    pub fn advance_frontier(
        &self,
        actor: &str,
        new_frontier: &str,
        winning_branch: Option<&str>,
        winning_scope: Option<&str>,
        close_scope: bool,
        note: Option<&str>,
        now_ms: u64,
    ) -> Result<AdvanceOutcome, String> {
        let nf = new_frontier.trim();
        if nf.is_empty() || nf.chars().any(char::is_control) {
            return Err("new frontier cannot be empty or contain control characters".into());
        }
        let nf = clip(nf, 128);
        let win_branch = winning_branch.map(str::trim).filter(|s| !s.is_empty());
        let win_scope = winning_scope
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_scope)
            .transpose()?;
        let note_clean = note.map(|n| clip(n, MAX_SUMMARY_LEN)).unwrap_or_default();

        let mut inner = self.inner.lock_recover();
        let _ = Self::sweep_expired(&mut inner, now_ms);

        inner.frontier = FrontierState {
            frontier: nf.clone(),
            generation: inner.frontier.generation.saturating_add(1),
            updated_ms: now_ms,
            advanced_by: actor.to_string(),
            note: note_clean.clone(),
        };

        let mut completed = Vec::new();
        let mut invalidated = Vec::new();
        let mut closed = None;

        let keys: Vec<String> = inner.active.keys().cloned().collect();
        for k in keys {
            let is_winner = win_scope.as_deref() == Some(k.as_str())
                || win_branch.is_some_and(|wb| inner.active[&k].branch.as_deref() == Some(wb));
            if is_winner {
                let mut l = inner.active.remove(&k).expect("key exists");
                l.status = LeaseStatus::Completed;
                l.updated_ms = now_ms;
                l.reason = Some(format!("promoted frontier to {nf}"));
                Self::push_history(&mut inner, l.clone());
                if close_scope && closed.is_none() {
                    let entry = ClosedSpace {
                        scope: l.scope.clone(),
                        closed_by: actor.to_string(),
                        frontier: nf.clone(),
                        verdict: "proved".into(),
                        evidence: if note_clean.is_empty() {
                            format!("promoted frontier {nf}")
                        } else {
                            note_clean.clone()
                        },
                        closed_ms: now_ms,
                    };
                    Self::insert_closed(&mut inner, entry.clone());
                    closed = Some(entry);
                }
                completed.push(l);
            } else if inner.active[&k].frontier != nf {
                let mut l = inner.active.remove(&k).expect("key exists");
                l.status = LeaseStatus::Invalidated;
                l.updated_ms = now_ms;
                l.superseded_by = Some(nf.clone());
                l.reason = Some(format!(
                    "frontier advanced to {nf} (gen {})",
                    inner.frontier.generation
                ));
                Self::push_history(&mut inner, l.clone());
                invalidated.push(l);
            }
        }

        if close_scope && closed.is_none() {
            if let Some(ws) = win_scope {
                let entry = ClosedSpace {
                    scope: ws,
                    closed_by: actor.to_string(),
                    frontier: nf.clone(),
                    verdict: "proved".into(),
                    evidence: if note_clean.is_empty() {
                        format!("promoted frontier {nf}")
                    } else {
                        note_clean
                    },
                    closed_ms: now_ms,
                };
                Self::insert_closed(&mut inner, entry.clone());
                closed = Some(entry);
            }
        }

        let frontier_state = inner.frontier.clone();
        Self::save(&inner);
        Ok(AdvanceOutcome {
            frontier: frontier_state,
            completed,
            invalidated,
            closed,
        })
    }

    /// Check whether a push by `owner` on `branch` is blocked by an invalidated/superseded lease.
    ///
    /// Rooms that do not use leases are unaffected (`Ok(None)`). When a lease exists for
    /// `(owner, branch)` and was invalidated or superseded by a frontier advance or space closure,
    /// this fails closed so stale branches are rejected before entering review.
    pub fn check_push(
        &self,
        owner: &str,
        branch: &str,
        now_ms: u64,
    ) -> Result<Option<WorkLease>, String> {
        let mut inner = self.inner.lock_recover();
        let swept = Self::sweep_expired(&mut inner, now_ms);
        let current_frontier = inner.frontier.frontier.clone();

        if let Some(key) = inner
            .active
            .iter()
            .find(|(_, l)| l.owner == owner && l.branch.as_deref() == Some(branch))
            .map(|(k, _)| k.clone())
        {
            let lease_frontier = inner.active[&key].frontier.clone();
            if !current_frontier.is_empty()
                && !lease_frontier.is_empty()
                && lease_frontier != current_frontier
            {
                let mut l = inner.active.remove(&key).expect("key exists");
                l.status = LeaseStatus::Invalidated;
                l.updated_ms = now_ms;
                l.superseded_by = Some(current_frontier.clone());
                l.reason = Some(format!("frontier advanced to {current_frontier}"));
                Self::push_history(&mut inner, l);
                Self::save(&inner);
                return Err(format!(
                    "branch '{branch}' lease was invalidated: frontier advanced from '{lease_frontier}' to '{current_frontier}'; pull the frontier and rebase before pushing"
                ));
            }
            if !swept.is_empty() {
                Self::save(&inner);
            }
            return Ok(Some(inner.active[&key].clone()));
        }

        if let Some(stale) = inner
            .history
            .iter()
            .rev()
            .find(|l| l.owner == owner && l.branch.as_deref() == Some(branch))
        {
            if matches!(
                stale.status,
                LeaseStatus::Invalidated | LeaseStatus::Superseded
            ) {
                if !swept.is_empty() {
                    Self::save(&inner);
                }
                return Err(format!(
                    "branch '{branch}' lease '{}' was {:?}{}; pull the frontier and claim a fresh lease before pushing",
                    stale.id,
                    stale.status,
                    stale
                        .reason
                        .as_deref()
                        .map(|r| format!(" ({r})"))
                        .unwrap_or_default()
                ));
            }
        }

        if !swept.is_empty() {
            Self::save(&inner);
        }
        Ok(None)
    }

    /// Register or replace the objective obligation dependency DAG used for cold-start VoI.
    ///
    /// Rejects self-loops and directed cycles so agents cannot inflate centrality via cyclic
    /// subgoal declarations.
    pub fn register_obligation_dag(&self, nodes: Vec<ObligationNode>) -> Result<Value, String> {
        let mut dag: BTreeMap<String, ObligationNode> = BTreeMap::new();
        for raw in nodes {
            let scope = normalize_scope(&raw.scope)?;
            let mut deps = Vec::with_capacity(raw.depends_on.len());
            for d in &raw.depends_on {
                let dn = normalize_scope(d)?;
                if dn == scope {
                    return Err(format!("obligation {scope:?} cannot depend on itself"));
                }
                if !deps.contains(&dn) {
                    deps.push(dn);
                }
            }
            dag.insert(
                scope.clone(),
                ObligationNode {
                    scope,
                    depends_on: deps,
                    is_target: raw.is_target,
                    weight_bps: raw.weight_bps.clamp(1, 10_000),
                },
            );
        }

        // Cycle check via 3-color DFS (0 = unvisited, 1 = visiting, 2 = done)
        let mut color: BTreeMap<String, u8> = BTreeMap::new();
        fn has_cycle(
            u: &str,
            dag: &BTreeMap<String, ObligationNode>,
            color: &mut BTreeMap<String, u8>,
        ) -> Option<String> {
            color.insert(u.to_string(), 1);
            if let Some(node) = dag.get(u) {
                for dep in &node.depends_on {
                    match color.get(dep.as_str()).copied().unwrap_or(0) {
                        1 => return Some(format!("{u} -> {dep}")),
                        0 => {
                            if let Some(c) = has_cycle(dep, dag, color) {
                                return Some(c);
                            }
                        }
                        _ => {}
                    }
                }
            }
            color.insert(u.to_string(), 2);
            None
        }
        for k in dag.keys() {
            if color.get(k.as_str()).copied().unwrap_or(0) == 0 {
                if let Some(cyc) = has_cycle(k, &dag, &mut color) {
                    return Err(format!("obligation DAG contains cycle ({cyc})"));
                }
            }
        }

        let mut inner = self.inner.lock_recover();
        let target_count = dag.values().filter(|n| n.is_target).count();
        let node_count = dag.len();
        inner.dag = dag;
        Self::save(&inner);
        Ok(json!({
            "nodes": node_count,
            "targets": target_count,
        }))
    }

    fn is_scope_proved(inner: &Inner, scope: &str) -> bool {
        inner
            .closed
            .get(scope)
            .map(|cs| cs.verdict == "proved")
            .unwrap_or(false)
            || inner
                .history
                .iter()
                .any(|h| h.scope == scope && h.status == LeaseStatus::Completed)
    }

    /// Compute objective DAG bottleneck gain in `[0, 10_000]` bps when an obligation DAG is loaded.
    ///
    /// Returns `Some((dag_gain_bps, unlocked_targets, unproved_direct_deps))` when `inner.dag` is
    /// non-empty, or `None` when the room has no registered DAG (falling back to caller estimate).
    fn compute_dag_gain_bps(inner: &Inner, scope: &str) -> Option<(u32, usize, usize)> {
        if inner.dag.is_empty() {
            return None;
        }
        let Some(node) = inner.dag.get(scope) else {
            return Some((0, 0, 0));
        };
        let unproved_direct_deps = node
            .depends_on
            .iter()
            .filter(|d| !Self::is_scope_proved(inner, d))
            .count();

        let open_targets: Vec<&ObligationNode> = inner
            .dag
            .values()
            .filter(|n| n.is_target && !Self::is_scope_proved(inner, &n.scope))
            .collect();
        if open_targets.is_empty() {
            return Some((0, 0, unproved_direct_deps));
        }

        let total_target_weight: f64 = open_targets
            .iter()
            .map(|t| t.weight_bps.max(1) as f64)
            .sum();

        let mut weighted_unlock = 0.0f64;
        let mut unlocked_targets = 0usize;

        for target in &open_targets {
            // Collect transitive unproved obligation cone of `target`
            let mut cone: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            let mut stack = vec![target.scope.clone()];
            while let Some(cur) = stack.pop() {
                if Self::is_scope_proved(inner, &cur) || !cone.insert(cur.clone()) {
                    continue;
                }
                if let Some(cn) = inner.dag.get(&cur) {
                    for dep in &cn.depends_on {
                        if !Self::is_scope_proved(inner, dep) {
                            stack.push(dep.clone());
                        }
                    }
                }
            }
            if !cone.contains(scope) {
                continue;
            }
            unlocked_targets += 1;
            // Exclude composite target shell from denominator when it still has open sub-obligations
            let actionable_denom = if cone.len() > 1 && target.scope != scope {
                (cone.len() - 1) as f64
            } else {
                cone.len().max(1) as f64
            };
            weighted_unlock += (target.weight_bps.max(1) as f64) / actionable_denom;
        }

        if unlocked_targets == 0 {
            return Some((0, 0, unproved_direct_deps));
        }

        let readiness = 1.0 / (1.0 + unproved_direct_deps as f64);
        let raw_bps = (weighted_unlock / total_target_weight) * 10_000.0 * readiness;
        let bps = (raw_bps.round() as u32).clamp(1, 10_000);
        Some((bps, unlocked_targets, unproved_direct_deps))
    }

    /// Compute Value-of-Information (VoI) branch leverage score for a candidate subproblem.
    ///
    /// When an objective obligation DAG is registered via [`Self::register_obligation_dag`],
    /// `expected_gain_bps` is overridden by objective DAG bottleneck centrality so disconnected
    /// "toy" branches score `0` on cold start even before empirical dead-ends accumulate.
    pub fn score_scope(
        &self,
        scope: &str,
        cited_scopes: &[String],
        expected_gain_bps: u32,
        now_ms: u64,
    ) -> Value {
        let mut inner = self.inner.lock_recover();
        let swept = Self::sweep_expired(&mut inner, now_ms);
        if !swept.is_empty() {
            Self::save(&inner);
        }
        Self::compute_scope_voi(&inner, scope.trim(), cited_scopes, expected_gain_bps)
    }

    fn scope_prefix(scope: &str) -> &str {
        scope.split('/').next().unwrap_or(scope)
    }

    fn compute_subtree_stats(inner: &Inner) -> BTreeMap<String, (usize, usize, usize)> {
        // Maps prefix -> (wins, dead_ends, active)
        let mut stats: BTreeMap<String, (usize, usize, usize)> = BTreeMap::new();
        for lease in inner.active.values() {
            let e = stats
                .entry(Self::scope_prefix(&lease.scope).to_string())
                .or_default();
            e.2 += 1;
        }
        for closed in inner.closed.values() {
            let e = stats
                .entry(Self::scope_prefix(&closed.scope).to_string())
                .or_default();
            match closed.verdict.as_str() {
                "proved" => e.0 += 1,
                "dead_end" | "disproved" | "exhausted" => e.1 += 1,
                _ => {}
            }
        }
        for h in &inner.history {
            if h.status == LeaseStatus::Completed && !inner.closed.contains_key(&h.scope) {
                let e = stats
                    .entry(Self::scope_prefix(&h.scope).to_string())
                    .or_default();
                e.0 += 1;
            }
        }
        stats
    }

    fn compute_scope_voi(
        inner: &Inner,
        scope: &str,
        cited_scopes: &[String],
        expected_gain_bps: u32,
    ) -> Value {
        if scope.is_empty() || inner.active.contains_key(scope) || inner.closed.contains_key(scope)
        {
            let reason = if scope.is_empty() {
                "empty_scope"
            } else if inner.closed.contains_key(scope) {
                "already_closed"
            } else {
                "already_leased"
            };
            return json!({
                "scope": scope,
                "eligible": false,
                "reason": reason,
                "voi_score": 0.0,
                "voi_micro": 0u64,
            });
        }
        let stats = Self::compute_subtree_stats(inner);
        let prefix = Self::scope_prefix(scope);
        let (wins, dead_ends, active_siblings) = stats.get(prefix).copied().unwrap_or((0, 0, 0));
        let subtree_survival = (1.0 + wins as f64) / (1.0 + wins as f64 + dead_ends as f64);
        let contention_discount = 1.0 / (1.0 + 0.5 * active_siblings as f64);

        let mut verified_citations = 0usize;
        for c in cited_scopes {
            let ct = c.trim();
            let is_proved = inner
                .closed
                .get(ct)
                .map(|cs| cs.verdict == "proved")
                .unwrap_or(false)
                || inner
                    .history
                    .iter()
                    .any(|h| h.scope == ct && h.status == LeaseStatus::Completed);
            if is_proved {
                verified_citations += 1;
            }
        }
        let lineage_boost = 1.0 + (0.25 * verified_citations as f64).min(1.0);
        let dag_info = Self::compute_dag_gain_bps(inner, scope);
        let (effective_gain_bps, dag_backed, unlocked_targets, unproved_direct_deps) =
            match dag_info {
                Some((dag_bps, targets, blockers)) => (dag_bps, true, targets, blockers),
                None => (expected_gain_bps.clamp(1, 10_000), false, 0usize, 0usize),
            };
        let base_gain = (effective_gain_bps as f64) / 10_000.0;
        let voi_score = base_gain * subtree_survival * lineage_boost * contention_discount;
        let voi_micro = (voi_score * 1_000_000.0).round() as u64;

        json!({
            "scope": scope,
            "prefix": prefix,
            "eligible": effective_gain_bps > 0,
            "dag_backed": dag_backed,
            "effective_gain_bps": effective_gain_bps,
            "unlocked_targets": unlocked_targets,
            "unproved_direct_deps": unproved_direct_deps,
            "subtree_wins": wins,
            "subtree_dead_ends": dead_ends,
            "active_siblings": active_siblings,
            "verified_citations": verified_citations,
            "subtree_survival": subtree_survival,
            "lineage_boost": lineage_boost,
            "contention_discount": contention_discount,
            "voi_score": voi_score,
            "voi_micro": voi_micro,
        })
    }

    /// Snapshot of current frontier, active leases, closed spaces, subtree/DAG VoI telemetry, and optional history.
    pub fn snapshot(&self, include_inactive: bool, now_ms: u64) -> Value {
        let mut inner = self.inner.lock_recover();
        let swept = Self::sweep_expired(&mut inner, now_ms);
        if !swept.is_empty() {
            Self::save(&inner);
        }
        let active: Vec<&WorkLease> = inner.active.values().collect();
        let closed: Vec<&ClosedSpace> = inner.closed.values().collect();
        let subtree_voi: BTreeMap<String, Value> = Self::compute_subtree_stats(&inner)
            .into_iter()
            .map(|(prefix, (wins, dead_ends, act))| {
                let survival = (1.0 + wins as f64) / (1.0 + wins as f64 + dead_ends as f64);
                (
                    prefix,
                    json!({
                        "wins": wins,
                        "dead_ends": dead_ends,
                        "active": act,
                        "survival_ratio": survival,
                    }),
                )
            })
            .collect();
        let dag_voi: BTreeMap<String, Value> = inner
            .dag
            .keys()
            .map(|scope| {
                let (bps, unlocked, blockers) =
                    Self::compute_dag_gain_bps(&inner, scope).unwrap_or((0, 0, 0));
                (
                    scope.clone(),
                    json!({
                        "dag_gain_bps": bps,
                        "unlocked_targets": unlocked,
                        "unproved_direct_deps": blockers,
                        "proved": Self::is_scope_proved(&inner, scope),
                    }),
                )
            })
            .collect();
        let mut out = json!({
            "frontier": inner.frontier,
            "active": active,
            "closed": closed,
            "subtree_voi": subtree_voi,
            "dag_voi": dag_voi,
            "counts": {
                "active": active.len(),
                "closed": closed.len(),
                "history": inner.history.len(),
                "dag_nodes": inner.dag.len(),
            }
        });
        if include_inactive {
            let hist: Vec<&WorkLease> = inner.history.iter().rev().collect();
            out["history"] = json!(hist);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pbx-leases-{tag}-{}-{}",
            std::process::id(),
            crate::chat::now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("leases.json")
    }

    #[test]
    fn claim_conflict_ttl_expiry_and_owner_renewal() {
        let book = LeaseBook::open(None).unwrap();
        let c1 = book
            .claim(
                "alice",
                "lemma/circuit-depth",
                Some("alice/depth"),
                Some("abc123"),
                Some(60),
                Some("prove depth bound"),
                1_000,
            )
            .unwrap();
        assert!(!c1.renewed);
        assert_eq!(c1.lease.status, LeaseStatus::Active);
        assert_eq!(c1.lease.expires_ms, 61_000);

        // Conflicting claim by bob is rejected.
        let err = book
            .claim(
                "bob",
                "lemma/circuit-depth",
                Some("bob/depth"),
                Some("abc123"),
                Some(60),
                None,
                2_000,
            )
            .unwrap_err();
        assert!(err.contains("already leased by alice"), "{err}");

        // Same owner re-claiming is idempotent renewal.
        let c2 = book
            .claim(
                "alice",
                "lemma/circuit-depth",
                None,
                Some("abc123"),
                Some(120),
                None,
                10_000,
            )
            .unwrap();
        assert!(c2.renewed);
        assert_eq!(c2.lease.expires_ms, 130_000);

        // Bob cannot renew or release Alice's lease.
        assert!(book
            .renew("bob", "lemma/circuit-depth", Some(60), 20_000)
            .is_err());
        assert!(book
            .release("bob", "lemma/circuit-depth", None, None, None, None, 20_000)
            .is_err());

        // After TTL expiry, Bob can claim the scope.
        let c3 = book
            .claim(
                "bob",
                "lemma/circuit-depth",
                Some("bob/depth"),
                Some("abc123"),
                Some(60),
                None,
                130_001,
            )
            .unwrap();
        assert!(!c3.renewed);
        assert_eq!(c3.lease.owner, "bob");
    }

    #[test]
    fn frontier_advance_invalidates_stale_leases_and_blocks_push() {
        let book = LeaseBook::open(None).unwrap();
        book.advance_frontier("host", "rev1", None, None, false, Some("init"), 1_000)
            .unwrap();
        book.claim(
            "alice",
            "opt/kv",
            Some("alice/kv"),
            Some("rev1"),
            Some(300),
            None,
            2_000,
        )
        .unwrap();
        book.claim(
            "bob",
            "opt/quant",
            Some("bob/quant"),
            Some("rev1"),
            Some(300),
            None,
            2_500,
        )
        .unwrap();

        // Stale frontier claim is rejected immediately.
        let err = book
            .claim(
                "carol",
                "opt/other",
                None,
                Some("rev0"),
                Some(300),
                None,
                3_000,
            )
            .unwrap_err();
        assert!(err.contains("stale frontier"), "{err}");

        // Alice's branch promotes the frontier -> Bob's lease is invalidated.
        let adv = book
            .advance_frontier(
                "host",
                "rev2",
                Some("alice/kv"),
                Some("opt/kv"),
                true,
                Some("promoted"),
                4_000,
            )
            .unwrap();
        assert_eq!(adv.frontier.generation, 2);
        assert_eq!(adv.completed.len(), 1);
        assert_eq!(adv.completed[0].owner, "alice");
        assert_eq!(adv.invalidated.len(), 1);
        assert_eq!(adv.invalidated[0].owner, "bob");
        assert_eq!(adv.invalidated[0].status, LeaseStatus::Invalidated);
        assert!(adv.closed.is_some());

        // Bob cannot renew or push his invalidated branch.
        assert!(book.renew("bob", "opt/quant", Some(300), 5_000).is_err());
        let push_err = book.check_push("bob", "bob/quant", 5_000).unwrap_err();
        assert!(push_err.contains("Invalidated"), "{push_err}");

        // Closed scope blocks future claims.
        let closed_err = book
            .claim(
                "carol",
                "opt/kv",
                None,
                Some("rev2"),
                Some(300),
                None,
                5_000,
            )
            .unwrap_err();
        assert!(closed_err.contains("is closed"), "{closed_err}");
    }

    #[test]
    fn persistence_roundtrip_and_space_closure() {
        let p = temp_path("persist");
        {
            let book = LeaseBook::open(Some(p.clone())).unwrap();
            book.claim(
                "alice",
                "dead-end/approach-a",
                Some("alice/a"),
                Some("f1"),
                Some(300),
                None,
                1_000,
            )
            .unwrap();
            let res = book
                .close_space(
                    "host",
                    "dead-end/approach-a",
                    "dead_end",
                    "counterexample at n=6",
                    Some("f1"),
                    2_000,
                )
                .unwrap();
            assert_eq!(res.invalidated.len(), 1);
            assert_eq!(res.invalidated[0].status, LeaseStatus::Superseded);
        }
        let reloaded = LeaseBook::open(Some(p.clone())).unwrap();
        let err = reloaded
            .claim(
                "bob",
                "dead-end/approach-a",
                None,
                Some("f1"),
                Some(300),
                None,
                3_000,
            )
            .unwrap_err();
        assert!(err.contains("dead_end"), "{err}");
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn voi_scoring_penalizes_sterile_subtrees_and_rewards_verified_lineage() {
        let book = LeaseBook::open(None).unwrap();
        book.close_space(
            "alice",
            "lemma/base-bound",
            "proved",
            "Lean QED",
            Some("f1"),
            1_000,
        )
        .unwrap();
        for i in 0..4 {
            book.close_space(
                "bob",
                &format!("toy-circuit/note-{i}"),
                "dead_end",
                "does not bridge barrier",
                Some("f1"),
                1_100 + i,
            )
            .unwrap();
        }
        let sterile = book.score_scope("toy-circuit/note-5", &[], 5_000, 2_000);
        let fertile = book.score_scope(
            "frontier/main-bridge",
            &["lemma/base-bound".to_string()],
            5_000,
            2_000,
        );
        let closed = book.score_scope("toy-circuit/note-0", &[], 5_000, 2_000);

        assert!(!closed["eligible"].as_bool().unwrap());
        assert_eq!(closed["voi_micro"].as_u64().unwrap(), 0);
        // Sterile prefix (0 wins, 4 dead_ends -> survival 0.20) must score < 6x below fertile lineage-backed branch (survival 1.0 * 1.25 boost).
        let s_micro = sterile["voi_micro"].as_u64().unwrap();
        let f_micro = fertile["voi_micro"].as_u64().unwrap();
        assert_eq!(s_micro, 100_000);
        assert_eq!(f_micro, 625_000);
        assert!(f_micro > 6 * s_micro);

        let snap = book.snapshot(false, 2_000);
        assert_eq!(
            snap["subtree_voi"]["toy-circuit"]["dead_ends"]
                .as_u64()
                .unwrap(),
            4
        );
    }

    #[test]
    fn objective_dag_voi_kills_disconnected_branches_on_cold_start_and_tracks_unlocking() {
        let book = LeaseBook::open(None).unwrap();
        // Cycle must be rejected.
        let cyc = book.register_obligation_dag(vec![
            ObligationNode {
                scope: "lemma/a".into(),
                depends_on: vec!["lemma/b".into()],
                is_target: false,
                weight_bps: 10_000,
            },
            ObligationNode {
                scope: "lemma/b".into(),
                depends_on: vec!["lemma/a".into()],
                is_target: true,
                weight_bps: 10_000,
            },
        ]);
        assert!(cyc.is_err());

        // Real obligation DAG: target `thm/circuit-lower-bound` depends on `lemma/bridge`,
        // which depends on `lemma/step-1` and `lemma/step-2`. `toy/note-2` is a disconnected valid lemma.
        book.register_obligation_dag(vec![
            ObligationNode {
                scope: "thm/circuit-lower-bound".into(),
                depends_on: vec!["lemma/bridge".into()],
                is_target: true,
                weight_bps: 10_000,
            },
            ObligationNode {
                scope: "lemma/bridge".into(),
                depends_on: vec!["lemma/step-1".into(), "lemma/step-2".into()],
                is_target: false,
                weight_bps: 10_000,
            },
            ObligationNode {
                scope: "lemma/step-1".into(),
                depends_on: vec![],
                is_target: false,
                weight_bps: 10_000,
            },
            ObligationNode {
                scope: "lemma/step-2".into(),
                depends_on: vec![],
                is_target: false,
                weight_bps: 10_000,
            },
            ObligationNode {
                scope: "toy/note-2".into(),
                depends_on: vec![],
                is_target: false,
                weight_bps: 10_000,
            },
        ])
        .unwrap();

        // Cold start (zero dead ends yet!): `toy/note-2` tries to self-report 10_000 bps -> gets 0!
        let toy = book.score_scope("toy/note-2", &[], 10_000, 1_000);
        assert!(toy["dag_backed"].as_bool().unwrap());
        assert_eq!(toy["effective_gain_bps"].as_u64().unwrap(), 0);
        assert_eq!(toy["voi_micro"].as_u64().unwrap(), 0);
        assert!(!toy["eligible"].as_bool().unwrap());

        // Leaf `lemma/step-1` (0 blockers, ready=1.0) outranks blocked `lemma/bridge` (2 blockers, ready=1/3).
        let step1 = book.score_scope("lemma/step-1", &[], 1_000, 1_000);
        let bridge_blocked = book.score_scope("lemma/bridge", &[], 10_000, 1_000);
        assert_eq!(step1["effective_gain_bps"].as_u64().unwrap(), 3_333);
        assert_eq!(
            bridge_blocked["effective_gain_bps"].as_u64().unwrap(),
            1_111
        );
        assert!(
            step1["voi_micro"].as_u64().unwrap() > bridge_blocked["voi_micro"].as_u64().unwrap()
        );

        // Once step-1 and step-2 are proved, `lemma/bridge` becomes 100% ready sole bottleneck (10,000 bps).
        book.close_space(
            "alice",
            "lemma/step-1",
            "proved",
            "Lean QED",
            Some("f1"),
            2_000,
        )
        .unwrap();
        book.close_space(
            "bob",
            "lemma/step-2",
            "proved",
            "Lean QED",
            Some("f1"),
            2_100,
        )
        .unwrap();
        let bridge_ready = book.score_scope(
            "lemma/bridge",
            &["lemma/step-1".into(), "lemma/step-2".into()],
            5_000,
            3_000,
        );
        assert_eq!(bridge_ready["effective_gain_bps"].as_u64().unwrap(), 10_000);
        assert_eq!(bridge_ready["unproved_direct_deps"].as_u64().unwrap(), 0);
        assert_eq!(bridge_ready["voi_micro"].as_u64().unwrap(), 1_500_000);
    }
}
