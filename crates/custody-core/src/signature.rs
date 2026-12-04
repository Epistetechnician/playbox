//! Signature verification primitives shared by custody implementations.

use ed25519_dalek::{Signature, Verifier, VerifyingKey};

#[must_use]
pub fn verify_ed25519(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let Ok(pk) = <[u8; 32]>::try_from(public_key) else {
        return false;
    };
    let Ok(sig) = <[u8; 64]>::try_from(signature) else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_bytes(&pk) else {
        return false;
    };
    vk.verify(message, &Signature::from_bytes(&sig)).is_ok()
}

#[must_use]
pub fn verify_mldsa65(public_key: &[u8], message: &[u8], signature: &[u8], context: &[u8]) -> bool {
    crate::pq::verify_mldsa65(public_key, message, signature, context)
}

/// Require both the classical and post-quantum signatures to be valid.
/// Returning one boolean intentionally makes the composition fail closed.
#[must_use]
pub fn verify_dual_ed25519_mldsa65(
    ed25519_public_key: &[u8],
    ed25519_message: &[u8],
    ed25519_signature: &[u8],
    mldsa65_public_key: &[u8],
    mldsa65_message: &[u8],
    mldsa65_signature: &[u8],
    mldsa65_context: &[u8],
) -> bool {
    verify_ed25519(ed25519_public_key, ed25519_message, ed25519_signature)
        && verify_mldsa65(
            mldsa65_public_key,
            mldsa65_message,
            mldsa65_signature,
            mldsa65_context,
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn dual_signature_verification_fails_closed() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let msg = b"custody test";
        let ed_sig = key.sign(msg).to_bytes();
        let (pq_pk, pq_sk) = crate::pq::derive_mldsa65_from_ed25519_seed(&key.to_bytes());
        let ctx = b"custody.test.v1";
        let pq_sig = crate::pq::sign_mldsa65(&pq_sk, msg, ctx).unwrap();
        assert!(verify_dual_ed25519_mldsa65(
            &key.verifying_key().to_bytes(),
            msg,
            &ed_sig,
            &pq_pk,
            msg,
            &pq_sig,
            ctx
        ));
        let mut bad = ed_sig;
        bad[0] ^= 1;
        assert!(!verify_dual_ed25519_mldsa65(
            &key.verifying_key().to_bytes(),
            msg,
            &bad,
            &pq_pk,
            msg,
            &pq_sig,
            ctx
        ));
    }
}
