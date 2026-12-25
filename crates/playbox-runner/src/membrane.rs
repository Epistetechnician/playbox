//! Sovereign Markov Blanket Egress Gate (`T1b` Metadata Defense + `A1`/`A5` Interiority Ledger)
//! for `playbox-runner` (`BOX-7` / `playbox-aiproxy` outbound proxy).
//!
//! Protects sandboxed AI agents against Web/Research Agent (WRA) traffic-analysis attacks
//! (packet-size fingerprinting, inter-arrival timing correlation, and cross-request context
//! linking) by combining:
//! 1. **Bit-Priced Interiority Ledger:** Exact integer millibit (`u64`) accounting per context
//!    epoch. Reaching the epoch ceiling automatically rotates the ephemeral `BLAKE3` context
//!    key (`epoch += 1`), breaking cross-epoch correlation handles.
//! 2. **Constant-Size Bucket Padding:** Rounds outbound metadata/payload framing to fixed
//!    power-of-two / bucket multiples (`pad_to_bucket_bytes`) via deterministic padding headers.
//! 3. **Bounded Timing Jitter:** Injects deterministic/entropy-mixed delay (`0..=max_jitter_ms`)
//!    before upstream dispatch to decorrelate machine-paced agentic request bursts.
//! 4. **Optional OHTTP (RFC 9458) Relay Tagging:** Attaches relay routing headers when an
//!    oblivious relay is configured so origin servers never observe the client identity.

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Optional Sovereign Membrane configuration on [`crate::egress::EgressConfig`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MembraneEgressConfig {
    /// Maximum outbound leakage budget per context epoch (1 bit = 1_000 millibits).
    #[serde(default = "default_budget_millibits")]
    pub budget_millibits_per_epoch: u64,
    /// Base leakage cost charged per outbound request (millibits).
    #[serde(default = "default_cost_millibits")]
    pub cost_per_request_millibits: u64,
    /// Constant-size bucket granularity (bytes) for request-size normalization (`0` = disabled).
    #[serde(default = "default_pad_bucket")]
    pub pad_to_bucket_bytes: usize,
    /// Maximum timing jitter (ms) injected before upstream dispatch (`0` = disabled).
    #[serde(default)]
    pub max_jitter_ms: u64,
    /// Optional RFC 9458 OHTTP relay URL / identifier advertised to upstream gateway.
    #[serde(default)]
    pub ohttp_relay: Option<String>,
    /// Optional 32-byte X25519 OHTTP gateway public key (64 hex characters).
    /// When set alongside `ohttp_relay`, outbound requests are serialized as padded RFC 9292 BHTTP
    /// and encapsulated into a fixed-size `application/ohttp-req` ciphertext sent to `ohttp_relay`.
    #[serde(default)]
    pub ohttp_gateway_pubkey_hex: Option<String>,
}

fn default_budget_millibits() -> u64 {
    16_000
}

fn default_cost_millibits() -> u64 {
    1_000
}

fn default_pad_bucket() -> usize {
    4096
}

impl Default for MembraneEgressConfig {
    fn default() -> Self {
        Self {
            budget_millibits_per_epoch: default_budget_millibits(),
            cost_per_request_millibits: default_cost_millibits(),
            pad_to_bucket_bytes: default_pad_bucket(),
            max_jitter_ms: 0,
            ohttp_relay: None,
            ohttp_gateway_pubkey_hex: None,
        }
    }
}

/// Live telemetry snapshot of the `BOX-7` Sovereign Membrane egress gate.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EgressMembraneTelemetry {
    pub epoch: u64,
    pub spent_millibits: u64,
    pub budget_millibits: u64,
    pub rotations: u64,
    pub total_requests: u64,
    pub total_pad_bytes: u64,
}

/// Result of gating one outbound HTTP request through the Sovereign Membrane.
#[derive(Debug, Clone)]
pub struct GatedEgressPlan {
    pub epoch: u64,
    pub rotated: bool,
    pub ephemeral_context_hex: String,
    pub pad_bytes: usize,
    pub pad_to_bucket_bytes: usize,
    pub jitter: Duration,
    pub ohttp_relay: Option<String>,
    pub ohttp_gateway_pubkey_hex: Option<String>,
}

/// Stateful O(1) zero-alloc Interiority Leakage Ledger & Traffic-Analysis Defenses for `BOX-7`.
pub struct EgressMembrane {
    cfg: MembraneEgressConfig,
    root_secret: [u8; 32],
    active_key: [u8; 32],
    epoch: u64,
    spent_millibits: u64,
    rotations: u64,
    total_requests: u64,
    total_pad_bytes: u64,
}

impl EgressMembrane {
    #[must_use]
    pub fn new(cfg: MembraneEgressConfig, root_secret: [u8; 32]) -> Self {
        let active_key = Self::derive_key(&root_secret, 0);
        Self {
            cfg,
            root_secret,
            active_key,
            epoch: 0,
            spent_millibits: 0,
            rotations: 0,
            total_requests: 0,
            total_pad_bytes: 0,
        }
    }

    #[inline]
    fn derive_key(root: &[u8; 32], epoch: u64) -> [u8; 32] {
        let mut h = blake3::Hasher::new_keyed(root);
        h.update(b"playbox.box7.membrane.context.v1");
        h.update(&epoch.to_le_bytes());
        *h.finalize().as_bytes()
    }

    /// Gate one outbound request: charge millibits (rotating ephemeral context key on budget
    /// exhaustion), compute constant-size bucket padding, and derive bounded timing jitter.
    pub fn gate_request(&mut self, body_bytes: usize) -> GatedEgressPlan {
        self.total_requests += 1;

        // 1. Exact integer millibit accounting (mirrors Lean `outbound_budget_never_exceeded`).
        let cost = self.cfg.cost_per_request_millibits;
        let rotated = match self.spent_millibits.checked_add(cost) {
            Some(next) if next <= self.cfg.budget_millibits_per_epoch => {
                self.spent_millibits = next;
                false
            }
            _ => {
                self.epoch += 1;
                self.spent_millibits = cost.min(self.cfg.budget_millibits_per_epoch);
                self.rotations += 1;
                self.active_key = Self::derive_key(&self.root_secret, self.epoch);
                true
            }
        };

        // 2. Constant-size bucket padding to defeat packet-size fingerprinting (`T1b`).
        let pad_bytes = if self.cfg.pad_to_bucket_bytes > 0 {
            let rem = body_bytes % self.cfg.pad_to_bucket_bytes;
            if rem == 0 {
                0
            } else {
                self.cfg.pad_to_bucket_bytes - rem
            }
        } else {
            0
        };
        self.total_pad_bytes += pad_bytes as u64;

        // 3. Bounded deterministic-PRF timing jitter derived from active epoch key + seq.
        let jitter = if self.cfg.max_jitter_ms > 0 {
            let mut h = blake3::Hasher::new_keyed(&self.active_key);
            h.update(&self.total_requests.to_le_bytes());
            let out = h.finalize();
            let raw = u64::from_le_bytes([
                out.as_bytes()[0],
                out.as_bytes()[1],
                out.as_bytes()[2],
                out.as_bytes()[3],
                out.as_bytes()[4],
                out.as_bytes()[5],
                out.as_bytes()[6],
                out.as_bytes()[7],
            ]);
            Duration::from_millis(raw % (self.cfg.max_jitter_ms + 1))
        } else {
            Duration::ZERO
        };

        // Short unlinkable context token (first 16 hex bytes of keyed BLAKE3 hash).
        let ctx_hash = blake3::hash(&self.active_key);
        let ephemeral_context_hex = ctx_hash.to_hex()[..16].to_string();

        GatedEgressPlan {
            epoch: self.epoch,
            rotated,
            ephemeral_context_hex,
            pad_bytes,
            pad_to_bucket_bytes: self.cfg.pad_to_bucket_bytes,
            jitter,
            ohttp_relay: self.cfg.ohttp_relay.clone(),
            ohttp_gateway_pubkey_hex: self.cfg.ohttp_gateway_pubkey_hex.clone(),
        }
    }

    #[must_use]
    pub fn telemetry(&self) -> EgressMembraneTelemetry {
        EgressMembraneTelemetry {
            epoch: self.epoch,
            spent_millibits: self.spent_millibits,
            budget_millibits: self.cfg.budget_millibits_per_epoch,
            rotations: self.rotations,
            total_requests: self.total_requests,
            total_pad_bytes: self.total_pad_bytes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_context_on_budget_exhaustion_and_normalizes_bucket_padding() {
        let cfg = MembraneEgressConfig {
            budget_millibits_per_epoch: 2_000,
            cost_per_request_millibits: 1_000,
            pad_to_bucket_bytes: 4096,
            max_jitter_ms: 15,
            ohttp_relay: Some("https://relay.ohttp.local".into()),
            ohttp_gateway_pubkey_hex: None,
        };
        let mut m = EgressMembrane::new(cfg, [11u8; 32]);

        let p1 = m.gate_request(100);
        assert_eq!(p1.epoch, 0);
        assert!(!p1.rotated);
        assert_eq!(100 + p1.pad_bytes, 4096);
        assert!(p1.jitter <= Duration::from_millis(15));

        let p2 = m.gate_request(4096);
        assert_eq!(p2.epoch, 0);
        assert!(!p2.rotated);
        assert_eq!(p2.pad_bytes, 0);

        // Third request exceeds 2_000 mbit epoch budget -> rotates ephemeral context!
        let p3 = m.gate_request(500);
        assert_eq!(p3.epoch, 1);
        assert!(p3.rotated);
        assert_ne!(p3.ephemeral_context_hex, p1.ephemeral_context_hex);
        assert_eq!(500 + p3.pad_bytes, 4096);

        let tel = m.telemetry();
        assert_eq!(tel.rotations, 1);
        assert_eq!(tel.total_requests, 3);
    }
}
