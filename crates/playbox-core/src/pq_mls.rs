//! Hybrid Post-Quantum MLS-style Group Ratchet (`X25519 + FIPS 203 ML-KEM-768` + `BLAKE3`).
//!
//! Bridges `StandardSymmetric` and `SelectiveItOtp` in the Sovereign Markov Blanket assumption
//! ladder (`H1` Axiom `A4` / `H2` Threat `T4`):
//! - **Hybrid Defense-in-Depth:** Combines classical `X25519` ECDH with post-quantum
//!   `ML-KEM-768` (`fips203`) into a single domain-separated `BLAKE3` epoch secret. Security
//!   holds as long as EITHER `X25519` OR `ML-KEM-768` remains unbroken.
//! - **Forward Secrecy (FS):** Advancing an epoch derives the next epoch secret via one-way
//!   `BLAKE3` KDF and immediately zeroizes the previous epoch secret.
//! - **Post-Compromise Security (PCS):** Any member can rotate its hybrid `(X25519, ML-KEM-768)`
//!   leaf key package and commit fresh hybrid entropy to the group, healing state after a
//!   point-in-time compromise.
//! - **Zero-Unsafe Authenticated Framing:** Per-epoch `BLAKE3` XOF stream encryption + keyed
//!   256-bit authentication tag with strict monotonic anti-replay sequence counters.

use fips203::ml_kem_768;
use fips203::traits::{Decaps, Encaps, KeyGen, SerDes};
use thiserror::Error;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519StaticSecret};
use zeroize::{Zeroize, ZeroizeOnDrop};

const DOMAIN_EPOCH_INIT: &str = "playbox.pq_mls.epoch_init.v1";
const DOMAIN_EPOCH_STEP: &str = "playbox.pq_mls.epoch_step.v1";
const DOMAIN_MSG_KEY: &str = "playbox.pq_mls.msg_key.v1";
const DOMAIN_MSG_MAC: &str = "playbox.pq_mls.msg_mac.v1";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PqMlsError {
    #[error("OS CSPRNG failure")]
    Rng,
    #[error("ML-KEM-768 keygen/encaps/decaps error: {0}")]
    MlKem(&'static str),
    #[error("invalid ML-KEM-768 ciphertext length (got {0}, expected 1088)")]
    BadMlKemCtLen(usize),
    #[error("invalid ML-KEM-768 public key length (got {0}, expected 1184)")]
    BadMlKemPkLen(usize),
    #[error("epoch mismatch: message epoch {got} != group epoch {expected}")]
    EpochMismatch { expected: u64, got: u64 },
    #[error("message replay or out-of-order sequence: got {got}, expected >= {min_expected}")]
    ReplaySequence { min_expected: u64, got: u64 },
    #[error("authenticated decryption tag mismatch (ciphertext tampered or wrong key)")]
    MacMismatch,
}

/// Public hybrid key package advertised by a room member (`X25519` + `ML-KEM-768`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberKeyPackage {
    pub member_id: String,
    pub x25519_pk: [u8; 32],
    pub mlkem768_ek: Vec<u8>,
}

/// Private hybrid keypair held by a room member (zeroized on drop).
pub struct MemberKeyPair {
    pub member_id: String,
    x25519_sk: X25519StaticSecret,
    x25519_pk: [u8; 32],
    mlkem_ek: ml_kem_768::EncapsKey,
    mlkem_dk: ml_kem_768::DecapsKey,
}

impl MemberKeyPair {
    /// Generate a fresh hybrid `(X25519, ML-KEM-768)` keypair from OS entropy.
    pub fn generate(member_id: impl Into<String>) -> Result<Self, PqMlsError> {
        let mut x_bytes = [0u8; 32];
        getrandom::fill(&mut x_bytes).map_err(|_| PqMlsError::Rng)?;
        let x25519_sk = X25519StaticSecret::from(x_bytes);
        x_bytes.zeroize();
        let x25519_pk = X25519PublicKey::from(&x25519_sk).to_bytes();

        let (mlkem_ek, mlkem_dk) = ml_kem_768::KG::try_keygen().map_err(PqMlsError::MlKem)?;
        Ok(Self {
            member_id: member_id.into(),
            x25519_sk,
            x25519_pk,
            mlkem_ek,
            mlkem_dk,
        })
    }

    #[must_use]
    pub fn public_package(&self) -> MemberKeyPackage {
        MemberKeyPackage {
            member_id: self.member_id.clone(),
            x25519_pk: self.x25519_pk,
            mlkem768_ek: self.mlkem_ek.clone().into_bytes().to_vec(),
        }
    }
}

/// Hybrid KEM welcome/update capsule sent to a recipient member to synchronize the next epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HybridEpochCommit {
    pub room_id: String,
    pub new_epoch: u64,
    pub sender_x25519_pk: [u8; 32],
    pub mlkem768_ct: Vec<u8>,
    pub commit_mac: [u8; 32],
}

/// Authenticated group ciphertext frame bound to `(room_id, epoch, seq)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupCiphertext {
    pub epoch: u64,
    pub seq: u64,
    pub ciphertext: Vec<u8>,
    pub tag: [u8; 32],
}

/// Stateful per-member hybrid PQ-MLS epoch ratchet (`ZeroizeOnDrop`).
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct PqMlsGroupState {
    #[zeroize(skip)]
    room_id: String,
    epoch: u64,
    epoch_secret: [u8; 32],
    send_seq: u64,
    recv_min_seq: u64,
}

impl PqMlsGroupState {
    /// Initialize a new group at `epoch = 0` from a 32-byte genesis seed.
    #[must_use]
    pub fn new(room_id: impl Into<String>, genesis_seed: &[u8; 32]) -> Self {
        let room_id = room_id.into();
        let mut h = blake3::Hasher::new_derive_key(DOMAIN_EPOCH_INIT);
        h.update(room_id.as_bytes());
        h.update(genesis_seed);
        let epoch_secret = *h.finalize().as_bytes();
        Self {
            room_id,
            epoch: 0,
            epoch_secret,
            send_seq: 0,
            recv_min_seq: 0,
        }
    }

    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Derive the next epoch secret from `(current_epoch_secret, x25519_ss, mlkem_ss, new_epoch)`.
    fn mix_epoch_secret(
        room_id: &str,
        prev_secret: &[u8; 32],
        new_epoch: u64,
        x25519_ss: &[u8; 32],
        mlkem_ss: &[u8; 32],
    ) -> [u8; 32] {
        let mut h = blake3::Hasher::new_derive_key(DOMAIN_EPOCH_STEP);
        h.update(room_id.as_bytes());
        h.update(&new_epoch.to_le_bytes());
        h.update(prev_secret);
        h.update(x25519_ss);
        h.update(mlkem_ss);
        *h.finalize().as_bytes()
    }

    /// Advance the group epoch with fresh hybrid `X25519 + ML-KEM-768` entropy targeted at
    /// `recipient` (Post-Compromise Security + Forward Secrecy). Zeroizes previous epoch key.
    pub fn commit_hybrid_ratchet(
        &mut self,
        recipient: &MemberKeyPackage,
    ) -> Result<HybridEpochCommit, PqMlsError> {
        // 1. Ephemeral X25519 ECDH
        let mut eph_bytes = [0u8; 32];
        getrandom::fill(&mut eph_bytes).map_err(|_| PqMlsError::Rng)?;
        let eph_sk = X25519StaticSecret::from(eph_bytes);
        eph_bytes.zeroize();
        let sender_x25519_pk = X25519PublicKey::from(&eph_sk).to_bytes();
        let recip_x_pk = X25519PublicKey::from(recipient.x25519_pk);
        let mut x_ss = eph_sk.diffie_hellman(&recip_x_pk).to_bytes();

        // 2. ML-KEM-768 Encapsulation
        let ek_arr: [u8; ml_kem_768::EK_LEN] = recipient
            .mlkem768_ek
            .as_slice()
            .try_into()
            .map_err(|_| PqMlsError::BadMlKemPkLen(recipient.mlkem768_ek.len()))?;
        let ek = ml_kem_768::EncapsKey::try_from_bytes(ek_arr).map_err(PqMlsError::MlKem)?;
        let (ml_ss_obj, ct) = ek.try_encaps().map_err(PqMlsError::MlKem)?;
        let mut ml_ss = ml_ss_obj.into_bytes();

        // 3. Mix into new epoch secret & zeroize old secret (FS)
        let new_epoch = self.epoch + 1;
        let next_secret =
            Self::mix_epoch_secret(&self.room_id, &self.epoch_secret, new_epoch, &x_ss, &ml_ss);
        x_ss.zeroize();
        ml_ss.zeroize();

        self.epoch_secret.zeroize();
        self.epoch_secret = next_secret;
        self.epoch = new_epoch;
        self.send_seq = 0;
        self.recv_min_seq = 0;

        let mlkem768_ct = ct.into_bytes().to_vec();
        let commit_mac = self.compute_commit_mac(new_epoch, &sender_x25519_pk, &mlkem768_ct);

        Ok(HybridEpochCommit {
            room_id: self.room_id.clone(),
            new_epoch,
            sender_x25519_pk,
            mlkem768_ct,
            commit_mac,
        })
    }

    /// Apply a received [`HybridEpochCommit`] using our private [`MemberKeyPair`], advancing
    /// to the exact same post-quantum epoch secret and zeroizing the old epoch secret.
    pub fn apply_hybrid_ratchet(
        &mut self,
        my_keys: &MemberKeyPair,
        commit: &HybridEpochCommit,
    ) -> Result<(), PqMlsError> {
        if commit.new_epoch != self.epoch + 1 || commit.room_id != self.room_id {
            return Err(PqMlsError::EpochMismatch {
                expected: self.epoch + 1,
                got: commit.new_epoch,
            });
        }

        let sender_x_pk = X25519PublicKey::from(commit.sender_x25519_pk);
        let mut x_ss = my_keys.x25519_sk.diffie_hellman(&sender_x_pk).to_bytes();

        let ct_arr: [u8; ml_kem_768::CT_LEN] = commit
            .mlkem768_ct
            .as_slice()
            .try_into()
            .map_err(|_| PqMlsError::BadMlKemCtLen(commit.mlkem768_ct.len()))?;
        let ct = ml_kem_768::CipherText::try_from_bytes(ct_arr).map_err(PqMlsError::MlKem)?;
        let mut ml_ss = my_keys
            .mlkem_dk
            .try_decaps(&ct)
            .map_err(PqMlsError::MlKem)?
            .into_bytes();

        let candidate_secret = Self::mix_epoch_secret(
            &self.room_id,
            &self.epoch_secret,
            commit.new_epoch,
            &x_ss,
            &ml_ss,
        );
        x_ss.zeroize();
        ml_ss.zeroize();

        // Verify commit confirmation MAC before mutating state (fail-closed).
        let expected_mac = Self::commit_mac_with_key(
            &candidate_secret,
            &self.room_id,
            commit.new_epoch,
            &commit.sender_x25519_pk,
            &commit.mlkem768_ct,
        );
        if !ct_eq_32(&expected_mac, &commit.commit_mac) {
            return Err(PqMlsError::MacMismatch);
        }

        self.epoch_secret.zeroize();
        self.epoch_secret = candidate_secret;
        self.epoch = commit.new_epoch;
        self.send_seq = 0;
        self.recv_min_seq = 0;
        Ok(())
    }

    fn compute_commit_mac(
        &self,
        new_epoch: u64,
        sender_x25519_pk: &[u8; 32],
        mlkem768_ct: &[u8],
    ) -> [u8; 32] {
        Self::commit_mac_with_key(
            &self.epoch_secret,
            &self.room_id,
            new_epoch,
            sender_x25519_pk,
            mlkem768_ct,
        )
    }

    fn commit_mac_with_key(
        secret: &[u8; 32],
        room_id: &str,
        new_epoch: u64,
        sender_x25519_pk: &[u8; 32],
        mlkem768_ct: &[u8],
    ) -> [u8; 32] {
        let mut h = blake3::Hasher::new_keyed(secret);
        h.update(b"playbox.pq_mls.commit_confirm.v1");
        h.update(room_id.as_bytes());
        h.update(&new_epoch.to_le_bytes());
        h.update(sender_x25519_pk);
        h.update(mlkem768_ct);
        *h.finalize().as_bytes()
    }

    fn message_key(&self, seq: u64) -> [u8; 32] {
        let mut h = blake3::Hasher::new_derive_key(DOMAIN_MSG_KEY);
        h.update(&self.epoch_secret);
        h.update(&self.epoch.to_le_bytes());
        h.update(&seq.to_le_bytes());
        *h.finalize().as_bytes()
    }

    fn message_tag(&self, seq: u64, ciphertext: &[u8]) -> [u8; 32] {
        let mut mac_key_h = blake3::Hasher::new_derive_key(DOMAIN_MSG_MAC);
        mac_key_h.update(&self.epoch_secret);
        mac_key_h.update(&self.epoch.to_le_bytes());
        let mac_key = *mac_key_h.finalize().as_bytes();

        let mut h = blake3::Hasher::new_keyed(&mac_key);
        h.update(self.room_id.as_bytes());
        h.update(&self.epoch.to_le_bytes());
        h.update(&seq.to_le_bytes());
        h.update(ciphertext);
        *h.finalize().as_bytes()
    }

    /// Seal a plaintext payload under the active hybrid PQ-MLS epoch key.
    #[must_use]
    pub fn seal(&mut self, plaintext: &[u8]) -> GroupCiphertext {
        let seq = self.send_seq;
        self.send_seq += 1;
        let mut key = self.message_key(seq);
        let mut ciphertext = vec![0u8; plaintext.len()];
        let mut xof = blake3::Hasher::new_keyed(&key);
        xof.update(&seq.to_le_bytes());
        let mut reader = xof.finalize_xof();
        reader.fill(&mut ciphertext);
        for (c, &p) in ciphertext.iter_mut().zip(plaintext.iter()) {
            *c ^= p;
        }
        key.zeroize();
        let tag = self.message_tag(seq, &ciphertext);
        GroupCiphertext {
            epoch: self.epoch,
            seq,
            ciphertext,
            tag,
        }
    }

    /// Open and authenticate a [`GroupCiphertext`], enforcing strict epoch match and anti-replay.
    pub fn open(&mut self, frame: &GroupCiphertext) -> Result<Vec<u8>, PqMlsError> {
        if frame.epoch != self.epoch {
            return Err(PqMlsError::EpochMismatch {
                expected: self.epoch,
                got: frame.epoch,
            });
        }
        if frame.seq < self.recv_min_seq {
            return Err(PqMlsError::ReplaySequence {
                min_expected: self.recv_min_seq,
                got: frame.seq,
            });
        }
        let expected_tag = self.message_tag(frame.seq, &frame.ciphertext);
        if !ct_eq_32(&expected_tag, &frame.tag) {
            return Err(PqMlsError::MacMismatch);
        }

        let mut key = self.message_key(frame.seq);
        let mut plaintext = vec![0u8; frame.ciphertext.len()];
        let mut xof = blake3::Hasher::new_keyed(&key);
        xof.update(&frame.seq.to_le_bytes());
        let mut reader = xof.finalize_xof();
        reader.fill(&mut plaintext);
        for (p, &c) in plaintext.iter_mut().zip(frame.ciphertext.iter()) {
            *p ^= c;
        }
        key.zeroize();
        self.recv_min_seq = frame.seq + 1;
        Ok(plaintext)
    }
}

#[inline]
fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hybrid_x25519_mlkem768_ratchet_roundtrip_forward_secrecy_and_tamper_rejection() {
        let genesis = [0xA5u8; 32];
        let mut alice = PqMlsGroupState::new("room-sovereign-01", &genesis);
        let mut bob = PqMlsGroupState::new("room-sovereign-01", &genesis);
        let bob_keys = MemberKeyPair::generate("bob-agent").unwrap();

        // Epoch 0 message succeeds
        let ct0 = alice.seal(b"epoch-0-genesis-msg");
        assert_eq!(bob.open(&ct0).unwrap(), b"epoch-0-genesis-msg");
        // Replay of seq 0 fails closed
        assert!(matches!(
            bob.open(&ct0),
            Err(PqMlsError::ReplaySequence { .. })
        ));

        // Hybrid X25519 + ML-KEM-768 epoch ratchet (Epoch 0 -> Epoch 1)
        let commit = alice
            .commit_hybrid_ratchet(&bob_keys.public_package())
            .unwrap();
        assert_eq!(alice.epoch(), 1);

        // Tampered commit fails closed
        let mut bad_commit = commit.clone();
        bad_commit.mlkem768_ct[0] ^= 0x01;
        assert_eq!(
            bob.apply_hybrid_ratchet(&bob_keys, &bad_commit),
            Err(PqMlsError::MacMismatch)
        );
        assert_eq!(bob.epoch(), 0);

        // Authentic commit advances Bob to Epoch 1
        bob.apply_hybrid_ratchet(&bob_keys, &commit).unwrap();
        assert_eq!(bob.epoch(), 1);

        // Forward secrecy: old Epoch 0 ciphertext cannot open in Epoch 1
        assert!(matches!(
            bob.open(&ct0),
            Err(PqMlsError::EpochMismatch {
                expected: 1,
                got: 0
            })
        ));

        // Epoch 1 traffic authenticates & decrypts cleanly
        let ct1 = alice.seal(b"post-quantum-epoch-1-secret");
        assert_eq!(bob.open(&ct1).unwrap(), b"post-quantum-epoch-1-secret");

        // Bitflip on a fresh Epoch 1 ciphertext fails closed with MacMismatch
        let mut tampered = alice.seal(b"epoch-1-tamper-target");
        tampered.ciphertext[0] ^= 0x80;
        assert_eq!(bob.open(&tampered), Err(PqMlsError::MacMismatch));
    }
}
