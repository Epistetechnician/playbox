//! Unlinkable Predicate-Only Room Join Bridge (`playbox-net::unlinkable_join`).
//!
//! Bridges `playbox_core::unlinkable::{RoomIngressVerifier, Presentation}` directly to
//! `playbox_net::grants::Authority::mint_grant`, enabling guests to join a Playbox room by
//! proving attribute predicates (e.g. `role == "researcher"`, `clearance >= 2`) with zero
//! cross-room correlation handle, receiving an ephemeral single-use Biscuit member grant.

use crate::grants::{Authority, Caps};
use anyhow::{Context, Result};
use playbox_core::unlinkable::{EphemeralRoomGrant, Presentation, RoomIngressVerifier};

/// Result of redeeming an unlinkable ZK predicate presentation at a room host.
#[derive(Debug, Clone)]
pub struct UnlinkableJoinOutcome {
    /// Ephemeral single-use room session subject derived from the presentation (unlinkable across rooms).
    pub ephemeral_subject: String,
    /// Attenuable Biscuit member grant minted by the host's [`Authority`] for `ephemeral_subject`.
    pub biscuit_grant: String,
    /// Revocation identifier of the minted Biscuit grant.
    pub biscuit_grant_id: String,
    /// Signed single-use [`EphemeralRoomGrant`] receipt emitted by `RoomIngressVerifier`.
    pub ingress_grant: EphemeralRoomGrant,
}

/// Verify a [`Presentation`] against `verifier` (enforcing issuer signature, holder binding,
/// Merkle proofs, ZK P-256 range proofs, and single-use room-nonce replay protection),
/// then mint a scoped Biscuit member grant bound to a fresh unlinkable ephemeral subject.
///
/// # Errors
///
/// Fails closed if the presentation is forged, expired, replayed, violates room policy, or
/// if Biscuit grant minting fails.
pub fn redeem_unlinkable_join(
    verifier: &mut RoomIngressVerifier,
    authority: &Authority,
    presentation: &Presentation,
    now_ms: u64,
    grant_ttl_secs: i64,
    caps: &Caps,
) -> Result<UnlinkableJoinOutcome> {
    let grant_ttl_ms = u64::try_from(grant_ttl_secs.max(1))
        .unwrap_or(1)
        .saturating_mul(1_000);
    let ingress_grant = verifier
        .verify_and_mint(presentation, now_ms, grant_ttl_ms)
        .context("unlinkable predicate ingress verification failed")?;

    // Derive an ephemeral, room-scoped subject handle from the unique ingress grant id bytes.
    let grant_hex: String = ingress_grant.grant_id[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let ephemeral_subject = format!("anon-{grant_hex}");
    let (biscuit_grant, biscuit_grant_id) = authority
        .mint_grant(&ephemeral_subject, grant_ttl_secs, caps)
        .context("failed to mint ephemeral Biscuit member grant")?;

    Ok(UnlinkableJoinOutcome {
        ephemeral_subject,
        biscuit_grant,
        biscuit_grant_id,
        ingress_grant,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use playbox_core::unlinkable::{AttributeValue, Issuer, Predicate};
    use std::collections::BTreeMap;

    #[test]
    fn unlinkable_presentation_mints_distinct_ephemeral_biscuit_grants_across_rooms() {
        let issuer = Issuer::generate().expect("issuer");

        let attrs = BTreeMap::from([
            ("role".to_string(), AttributeValue::Text("researcher".into())),
            ("clearance".to_string(), AttributeValue::Uint(4)),
            (
                "secret_id".to_string(),
                AttributeValue::Text("never-disclosed".into()),
            ),
        ]);
        let mut cred = issuer.issue(attrs, 4, 2_000_000_000_000).expect("issue");

        let predicates = vec![
            Predicate::Equals {
                name: "role".into(),
                value: AttributeValue::Text("researcher".into()),
            },
            Predicate::AtLeast {
                name: "clearance".into(),
                min: 2,
            },
        ];

        let mut verifier_a = RoomIngressVerifier::new(
            "room-alpha",
            issuer.public_key(),
            SigningKey::from_bytes(&[0x33u8; 32]),
            predicates.clone(),
        )
        .expect("verifier a");
        let mut verifier_b = RoomIngressVerifier::new(
            "room-beta",
            issuer.public_key(),
            SigningKey::from_bytes(&[0x44u8; 32]),
            predicates,
        )
        .expect("verifier b");

        let auth_a = Authority::new("room-alpha");
        let auth_b = Authority::new("room-beta");
        let now_ms = 1_750_000_000_000u64;

        let chal_a = verifier_a.issue_challenge(now_ms).expect("chal a");
        let chal_b = verifier_b.issue_challenge(now_ms).expect("chal b");
        let pres_a = cred.present(&chal_a).expect("pres a");
        let pres_b = cred.present(&chal_b).expect("pres b");

        let caps = Caps {
            cpu_milli: 1000,
            mem_mib: 512,
            timeout_secs: 60,
            net: false,
            hosts: vec![],
        };

        let out_a = redeem_unlinkable_join(
            &mut verifier_a,
            &auth_a,
            &pres_a,
            now_ms + 5,
            3600,
            &caps,
        )
        .expect("join a");
        let out_b = redeem_unlinkable_join(
            &mut verifier_b,
            &auth_b,
            &pres_b,
            now_ms + 5,
            3600,
            &caps,
        )
        .expect("join b");

        // Cross-room unlinkability: distinct ephemeral subjects and distinct Biscuit grants.
        assert_ne!(out_a.ephemeral_subject, out_b.ephemeral_subject);
        assert_ne!(out_a.biscuit_grant_id, out_b.biscuit_grant_id);
        assert!(out_a.ephemeral_subject.starts_with("anon-"));

        // Replay of the exact same presentation to Room A fails closed.
        let replay = redeem_unlinkable_join(
            &mut verifier_a,
            &auth_a,
            &pres_a,
            now_ms + 10,
            3600,
            &caps,
        );
        assert!(replay.is_err());
    }
}
