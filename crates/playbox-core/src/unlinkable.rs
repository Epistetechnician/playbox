//! Unlinkable Predicate-Only Ingress: bridges unlinkable selective-disclosure
//! credentials to ephemeral single-use Playbox room capability grants.
//!
//! # Architecture
//! - **Issuance ([`Issuer::issue`])**: Given an attribute map (`Text` and `Uint`
//!   attributes), the issuer mints a [`Credential`] containing `N` independent,
//!   single-use presentation slots. Each slot has:
//!   - fresh per-slot and per-attribute random salts,
//!   - fresh P-256 Pedersen commitments `C_i = v_i * G + r_i * H` for numeric
//!     attributes and salted BLAKE3 commitments for text attributes,
//!   - a salted BLAKE3 Merkle tree over the attribute commitments,
//!   - a fresh ephemeral Ed25519 holder-binding keypair, and
//!   - an independent issuer Ed25519 signature over the slot header.
//! - **Per-Presentation Unlinkability ([`Credential::present`])**: Each
//!   presentation consumes a fresh unused slot and binds its proofs to the
//!   verifier's `(room_id, room_nonce)` challenge. Two presentations of the same
//!   credential to different rooms share zero commitments, zero Merkle roots,
//!   zero issuer signatures, and zero holder identifiers.
//! - **Selective Disclosure & Zero-Knowledge Threshold Predicates**:
//!   - [`Predicate::Equals`] / [`Predicate::Disclose`] reveal only the requested
//!     attributes via Merkle inclusion proofs, leaving all other attributes
//!     cryptographically hidden.
//!   - [`Predicate::AtLeast`] proves `attr >= min` using a 16-bit Pedersen
//!     bit-decomposition with Cramer-Damgård-Schoenmakers (CDS) Schnorr OR-proofs
//!     over P-256, proving the threshold without revealing the exact value.
//! - **Ephemeral Single-Use Room Grants ([`RoomIngressVerifier`])**: Verifies the
//!   issuer signature, holder binding, Merkle proofs, and ZK predicate proofs,
//!   enforces fail-closed nonce replay protection, and mints a signed single-use
//!   [`EphemeralRoomGrant`] (`playbox.room-grant.v1`).

use crate::record::{self, hex, RecordError};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use p256::elliptic_curve::ops::Reduce;
use p256::elliptic_curve::sec1::{FromSec1Point, Sec1Point, ToSec1Point};
use p256::elliptic_curve::{Field, Group, PrimeField};
use p256::{AffinePoint, NistP256, ProjectivePoint, Scalar, U256};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;
use zeroize::Zeroizing;

const ISSUER_SLOT_DOMAIN: &[u8] = b"playbox/unlinkable/issuer-slot/v1";
const LEAF_DOMAIN: &[u8] = b"playbox/unlinkable/merkle-leaf/v1";
const NODE_DOMAIN: &[u8] = b"playbox/unlinkable/merkle-node/v1";
const TEXT_COMMIT_DOMAIN: &[u8] = b"playbox/unlinkable/text-commit/v1";
const PEDERSEN_H_DOMAIN: &[u8] = b"playbox/unlinkable/p256-pedersen-H/v1";
const BIT_OR_DOMAIN: &[u8] = b"playbox/unlinkable/cds-bit-or/v1";
const HOLDER_BIND_DOMAIN: &[u8] = b"playbox/unlinkable/holder-bind/v1";
const ROOM_GRANT_DOMAIN: &str = "playbox.room-grant.v1";

/// Bit-width of the non-negative delta `v - min` proven in [`Predicate::AtLeast`].
/// Supports any `0 <= v - min < 65_536`.
pub const RANGE_PROOF_BITS: usize = 16;

/// Maximum non-negative delta `v - min` supported by [`Predicate::AtLeast`].
pub const MAX_THRESHOLD_DELTA: u64 = (1u64 << RANGE_PROOF_BITS) - 1;

/// Errors returned during credential issuance, presentation, verification, or grant redemption.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum UnlinkableError {
    #[error("OS CSPRNG failure")]
    Rng,
    #[error("credential must contain at least one attribute and at least one presentation slot")]
    InvalidIssuanceParams,
    #[error("credential has no remaining unlinkable presentation slots")]
    SlotsExhausted,
    #[error("predicate not satisfied by credential: {0}")]
    PredicateUnsatisfied(String),
    #[error("numeric delta exceeds {RANGE_PROOF_BITS}-bit range proof bound")]
    RangeDeltaOutOfBounds,
    #[error("invalid issuer public key")]
    InvalidIssuerKey,
    #[error("invalid holder binding public key")]
    InvalidHolderKey,
    #[error("issuer signature verification failed")]
    BadIssuerSignature,
    #[error("holder binding signature verification failed")]
    BadHolderSignature,
    #[error("presentation room_id does not match verifier room")]
    RoomMismatch,
    #[error("room nonce has already been used")]
    NonceReplayed,
    #[error("credential has expired")]
    CredentialExpired,
    #[error("predicate proof set does not match room policy")]
    PolicyMismatch,
    #[error("Merkle inclusion proof verification failed")]
    InvalidMerkleProof,
    #[error("attribute commitment opening failed")]
    InvalidCommitmentOpening,
    #[error("malformed P-256 curve point or scalar in proof")]
    MalformedProofPoint,
    #[error("zero-knowledge threshold proof verification failed")]
    InvalidRangeProof,
    #[error("room grant verification or redemption failed: {0}")]
    GrantInvalid(String),
}

/// Typed credential attribute value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttributeValue {
    /// UTF-8 string attribute (e.g., `role = "researcher"`).
    Text(String),
    /// Non-negative integer attribute (e.g., `clearance = 4`).
    Uint(u64),
}

impl AttributeValue {
    fn kind_tag(&self) -> u8 {
        match self {
            Self::Text(_) => 1,
            Self::Uint(_) => 2,
        }
    }
}

/// A room ingress predicate required of a presenting credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Predicate {
    /// Attribute must equal an exact value (selectively disclosed).
    Equals { name: String, value: AttributeValue },
    /// Numeric attribute must be `>= min`, proven in zero knowledge without
    /// revealing the exact attribute value.
    AtLeast { name: String, min: u64 },
    /// Attribute value is selectively disclosed to the room.
    Disclose { name: String },
}

impl Predicate {
    fn attr_name(&self) -> &str {
        match self {
            Self::Equals { name, .. } | Self::AtLeast { name, .. } | Self::Disclose { name } => {
                name
            }
        }
    }
}

/// Public key of a credential issuer (Ed25519 verifying key bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IssuerPublicKey(pub [u8; 32]);

impl IssuerPublicKey {
    fn verifying_key(&self) -> Result<VerifyingKey, UnlinkableError> {
        VerifyingKey::from_bytes(&self.0).map_err(|_| UnlinkableError::InvalidIssuerKey)
    }
}

/// Credential issuer holding an Ed25519 signing key.
pub struct Issuer {
    signing_key: SigningKey,
}

impl Issuer {
    /// Generate a fresh issuer keypair from the OS CSPRNG.
    pub fn generate() -> Result<Self, UnlinkableError> {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *seed).map_err(|_| UnlinkableError::Rng)?;
        Ok(Self {
            signing_key: SigningKey::from_bytes(&seed),
        })
    }

    /// Construct an issuer from an existing Ed25519 [`SigningKey`].
    #[must_use]
    pub fn from_signing_key(signing_key: SigningKey) -> Self {
        Self { signing_key }
    }

    /// Return the issuer's public verifying key.
    #[must_use]
    pub fn public_key(&self) -> IssuerPublicKey {
        IssuerPublicKey(self.signing_key.verifying_key().to_bytes())
    }

    /// Issue a multi-attribute [`Credential`] with `max_presentations` independent,
    /// unlinkable single-use presentation slots.
    pub fn issue(
        &self,
        attributes: BTreeMap<String, AttributeValue>,
        max_presentations: usize,
        expires_at_ms: u64,
    ) -> Result<Credential, UnlinkableError> {
        if attributes.is_empty() || max_presentations == 0 {
            return Err(UnlinkableError::InvalidIssuanceParams);
        }

        let h_gen = pedersen_h();
        let mut slots = Vec::with_capacity(max_presentations);
        for _ in 0..max_presentations {
            slots.push(self.mint_slot(&attributes, expires_at_ms, &h_gen)?);
        }

        Ok(Credential {
            issuer_pk: self.public_key(),
            slots,
        })
    }

    fn mint_slot(
        &self,
        attributes: &BTreeMap<String, AttributeValue>,
        expires_at_ms: u64,
        h_gen: &ProjectivePoint,
    ) -> Result<CredentialSlot, UnlinkableError> {
        let mut slot_salt = [0u8; 32];
        getrandom::fill(&mut slot_salt).map_err(|_| UnlinkableError::Rng)?;

        let mut holder_seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *holder_seed).map_err(|_| UnlinkableError::Rng)?;
        let holder_sk = SigningKey::from_bytes(&holder_seed);
        let holder_pk = holder_sk.verifying_key().to_bytes();

        let mut entries = Vec::with_capacity(attributes.len());
        let mut leaves = Vec::with_capacity(attributes.len());

        for (idx, (name, value)) in attributes.iter().enumerate() {
            let (secret, commitment) = match value {
                AttributeValue::Text(s) => {
                    let mut leaf_salt = [0u8; 32];
                    getrandom::fill(&mut leaf_salt).map_err(|_| UnlinkableError::Rng)?;
                    let commit = text_commitment(&leaf_salt, name, s);
                    (
                        AttributeSecret::Text {
                            value: s.clone(),
                            leaf_salt,
                        },
                        commit.to_vec(),
                    )
                }
                AttributeValue::Uint(v) => {
                    let blinding = random_scalar()?;
                    let point = ProjectivePoint::GENERATOR * Scalar::from(*v) + *h_gen * blinding;
                    let compressed = encode_point(&point);
                    (
                        AttributeSecret::Uint {
                            value: *v,
                            blinding: scalar_to_bytes(&blinding),
                        },
                        compressed.to_vec(),
                    )
                }
            };

            let leaf_hash = hash_leaf(&slot_salt, idx as u32, name, value.kind_tag(), &commitment);
            leaves.push(leaf_hash);
            entries.push(SlotAttribute {
                index: idx as u32,
                name: name.clone(),
                secret,
                commitment,
            });
        }

        let merkle_root = compute_merkle_root(&leaves);
        let leaf_count = leaves.len() as u32;
        let header_msg = issuer_slot_message(&merkle_root, &holder_pk, expires_at_ms, leaf_count);
        let issuer_sig = self.signing_key.sign(&header_msg).to_bytes();

        Ok(CredentialSlot {
            slot_salt,
            merkle_root,
            leaf_count,
            expires_at_ms,
            holder_seed,
            holder_pk,
            issuer_sig,
            attributes: entries,
            leaves,
        })
    }
}

#[derive(Clone)]
enum AttributeSecret {
    Text {
        value: String,
        leaf_salt: [u8; 32],
    },
    Uint {
        value: u64,
        blinding: [u8; 32],
    },
}

#[derive(Clone)]
struct SlotAttribute {
    index: u32,
    name: String,
    secret: AttributeSecret,
    commitment: Vec<u8>,
}

struct CredentialSlot {
    slot_salt: [u8; 32],
    merkle_root: [u8; 32],
    leaf_count: u32,
    expires_at_ms: u64,
    holder_seed: Zeroizing<[u8; 32]>,
    holder_pk: [u8; 32],
    issuer_sig: [u8; 64],
    attributes: Vec<SlotAttribute>,
    leaves: Vec<[u8; 32]>,
}

/// Holder-side multi-attribute credential backed by a pool of single-use
/// unlinkable presentation slots.
pub struct Credential {
    issuer_pk: IssuerPublicKey,
    slots: Vec<CredentialSlot>,
}

impl Credential {
    /// Public key of the issuer that signed this credential.
    #[must_use]
    pub fn issuer_public_key(&self) -> IssuerPublicKey {
        self.issuer_pk
    }

    /// Number of unused unlinkable presentation slots remaining.
    #[must_use]
    pub fn remaining_presentations(&self) -> usize {
        self.slots.len()
    }

    /// Generate a fresh, unlinkable [`Presentation`] satisfying `challenge`.
    ///
    /// Fails closed (without consuming a slot) if any requested predicate is not
    /// satisfied by the credential's attributes.
    pub fn present(&mut self, challenge: &RoomChallenge) -> Result<Presentation, UnlinkableError> {
        let slot = self.slots.last().ok_or(UnlinkableError::SlotsExhausted)?;

        // Pre-validate every predicate before consuming a slot.
        for pred in &challenge.predicates {
            let attr = slot
                .attributes
                .iter()
                .find(|a| a.name == pred.attr_name())
                .ok_or_else(|| UnlinkableError::PredicateUnsatisfied(pred.attr_name().to_owned()))?;
            match (pred, &attr.secret) {
                (Predicate::Equals { value: AttributeValue::Text(want), .. }, AttributeSecret::Text { value, .. })
                    if value == want => {}
                (Predicate::Equals { value: AttributeValue::Uint(want), .. }, AttributeSecret::Uint { value, .. })
                    if value == want => {}
                (Predicate::AtLeast { min, .. }, AttributeSecret::Uint { value, .. }) => {
                    if *value < *min {
                        return Err(UnlinkableError::PredicateUnsatisfied(
                            pred.attr_name().to_owned(),
                        ));
                    }
                    if value - min > MAX_THRESHOLD_DELTA {
                        return Err(UnlinkableError::RangeDeltaOutOfBounds);
                    }
                }
                (Predicate::Disclose { .. }, _) => {}
                _ => {
                    return Err(UnlinkableError::PredicateUnsatisfied(
                        pred.attr_name().to_owned(),
                    ));
                }
            }
        }

        // Consume one fresh slot so it can never be reused across rooms.
        let slot = self.slots.pop().ok_or(UnlinkableError::SlotsExhausted)?;
        let h_gen = pedersen_h();

        let mut proofs = Vec::with_capacity(challenge.predicates.len());
        for pred in &challenge.predicates {
            let attr = slot
                .attributes
                .iter()
                .find(|a| a.name == pred.attr_name())
                .ok_or_else(|| UnlinkableError::PredicateUnsatisfied(pred.attr_name().to_owned()))?;
            let merkle_path = build_merkle_proof(&slot.leaves, attr.index as usize);

            let kind = match (pred, &attr.secret) {
                (
                    Predicate::Equals { .. } | Predicate::Disclose { .. },
                    AttributeSecret::Text { value, leaf_salt },
                ) => PredicateProofKind::TextDisclosure {
                    value: value.clone(),
                    leaf_salt: *leaf_salt,
                },
                (
                    Predicate::Equals { .. } | Predicate::Disclose { .. },
                    AttributeSecret::Uint { value, blinding },
                ) => PredicateProofKind::UintDisclosure {
                    value: *value,
                    blinding: *blinding,
                },
                (Predicate::AtLeast { min, .. }, AttributeSecret::Uint { value, blinding }) => {
                    let r_scalar = scalar_from_bytes(blinding)?;
                    let commitment: [u8; 33] = attr
                        .commitment
                        .as_slice()
                        .try_into()
                        .map_err(|_| UnlinkableError::MalformedProofPoint)?;
                    let bit_proofs = prove_threshold_range(
                        *value,
                        *min,
                        &r_scalar,
                        &h_gen,
                        &challenge.room_id,
                        &challenge.room_nonce,
                        &slot.merkle_root,
                        &attr.name,
                    )?;
                    PredicateProofKind::UintThreshold {
                        min: *min,
                        commitment,
                        bit_proofs,
                    }
                }
                _ => {
                    return Err(UnlinkableError::PredicateUnsatisfied(
                        pred.attr_name().to_owned(),
                    ));
                }
            };

            proofs.push(PredicateProof {
                leaf_index: attr.index,
                attr_name: attr.name.clone(),
                merkle_path,
                kind,
            });
        }

        let transcript = presentation_transcript_hash(
            &challenge.room_id,
            &challenge.room_nonce,
            &slot.merkle_root,
            slot.leaf_count,
            slot.expires_at_ms,
            &slot.slot_salt,
            &slot.holder_pk,
            &proofs,
        );
        let holder_sk = SigningKey::from_bytes(&slot.holder_seed);
        let holder_binding_sig = holder_sk.sign(&transcript).to_bytes();

        Ok(Presentation {
            room_id: challenge.room_id.clone(),
            room_nonce: challenge.room_nonce,
            merkle_root: slot.merkle_root,
            leaf_count: slot.leaf_count,
            expires_at_ms: slot.expires_at_ms,
            slot_salt: slot.slot_salt,
            holder_pk: slot.holder_pk,
            issuer_sig: slot.issuer_sig,
            proofs,
            holder_binding_sig,
        })
    }
}

/// Room ingress challenge issued by [`RoomIngressVerifier`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomChallenge {
    pub room_id: String,
    pub room_nonce: [u8; 32],
    pub issued_at_ms: u64,
    pub predicates: Vec<Predicate>,
}

/// One step in a binary BLAKE3 Merkle inclusion proof.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MerkleStep {
    /// `true` if `sibling` is the right child, `false` if left child.
    pub sibling_is_right: bool,
    pub sibling: [u8; 32],
}

/// Non-interactive CDS Schnorr OR-proof that `commitment` opens to `0` or `1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitOrProof {
    /// Compressed P-256 SEC1 encoding of `C_b = d_b * G + r_b * H`.
    pub commitment: [u8; 33],
    pub c0: [u8; 32],
    pub s0: [u8; 32],
    pub c1: [u8; 32],
    pub s1: [u8; 32],
}

/// Proof payload for a single predicate in a [`Presentation`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PredicateProofKind {
    /// Selective disclosure of a `Text` attribute.
    TextDisclosure { value: String, leaf_salt: [u8; 32] },
    /// Selective disclosure of a `Uint` attribute.
    UintDisclosure { value: u64, blinding: [u8; 32] },
    /// Zero-knowledge threshold proof (`attr >= min`) without revealing `attr`.
    UintThreshold {
        min: u64,
        /// Compressed P-256 SEC1 encoding of the leaf's Pedersen commitment `C_v`.
        commitment: [u8; 33],
        /// `RANGE_PROOF_BITS` bit commitments + CDS OR-proofs for `v - min`.
        bit_proofs: Vec<BitOrProof>,
    },
}

/// Selective-disclosure or ZK-threshold proof for one attribute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PredicateProof {
    pub leaf_index: u32,
    pub attr_name: String,
    pub merkle_path: Vec<MerkleStep>,
    pub kind: PredicateProofKind,
}

/// Unlinkable presentation transcript sent by a holder to a room verifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Presentation {
    pub room_id: String,
    pub room_nonce: [u8; 32],
    pub merkle_root: [u8; 32],
    pub leaf_count: u32,
    pub expires_at_ms: u64,
    pub slot_salt: [u8; 32],
    pub holder_pk: [u8; 32],
    pub issuer_sig: [u8; 64],
    pub proofs: Vec<PredicateProof>,
    pub holder_binding_sig: [u8; 64],
}

impl Presentation {
    /// Canonical byte serialization of the entire proof transcript (useful for
    /// transport, hashing, and unlinkability/tamper testing).
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        push_bytes(&mut out, self.room_id.as_bytes());
        out.extend_from_slice(&self.room_nonce);
        out.extend_from_slice(&self.merkle_root);
        out.extend_from_slice(&self.leaf_count.to_le_bytes());
        out.extend_from_slice(&self.expires_at_ms.to_le_bytes());
        out.extend_from_slice(&self.slot_salt);
        out.extend_from_slice(&self.holder_pk);
        out.extend_from_slice(&self.issuer_sig);
        out.extend_from_slice(&(self.proofs.len() as u32).to_le_bytes());
        for p in &self.proofs {
            encode_predicate_proof(&mut out, p);
        }
        out.extend_from_slice(&self.holder_binding_sig);
        out
    }
}

/// Summary of a verified predicate recorded on an [`EphemeralRoomGrant`].
/// Never contains undisclosed attributes or exact values for `AtLeast` predicates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SatisfiedPredicate {
    Disclosed { name: String, value: AttributeValue },
    ThresholdMet { name: String, min: u64 },
}

/// Single-use ephemeral room capability grant minted after predicate verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EphemeralRoomGrant {
    pub grant_id: [u8; 32],
    pub room_id: String,
    /// Ephemeral session identifier uncorrelated with any holder identity.
    pub session_id: [u8; 32],
    pub satisfied_predicates: Vec<SatisfiedPredicate>,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    /// Canonical signed `playbox.room-grant.v1` record signed by the room verifier.
    pub signed_record: String,
}

/// Room-side verifier that checks unlinkable presentations against an issuer's
/// public key and mints single-use [`EphemeralRoomGrant`] capabilities.
pub struct RoomIngressVerifier {
    room_id: String,
    issuer_pk: IssuerPublicKey,
    room_signer: SigningKey,
    predicates: Vec<Predicate>,
    spent_nonces: BTreeSet<[u8; 32]>,
    redeemed_grants: BTreeSet<[u8; 32]>,
}

impl RoomIngressVerifier {
    /// Create a new room ingress verifier for `room_id`, trusting `issuer_pk`
    /// and enforcing `predicates`.
    pub fn new(
        room_id: impl Into<String>,
        issuer_pk: IssuerPublicKey,
        room_signer: SigningKey,
        predicates: Vec<Predicate>,
    ) -> Result<Self, UnlinkableError> {
        let _ = issuer_pk.verifying_key()?;
        Ok(Self {
            room_id: room_id.into(),
            issuer_pk,
            room_signer,
            predicates,
            spent_nonces: BTreeSet::new(),
            redeemed_grants: BTreeSet::new(),
        })
    }

    /// Room verifier's Ed25519 verifying key used to sign [`EphemeralRoomGrant`]s.
    #[must_use]
    pub fn room_verifying_key(&self) -> [u8; 32] {
        self.room_signer.verifying_key().to_bytes()
    }

    /// Mint a fresh [`RoomChallenge`] with a random 32-byte `room_nonce`.
    pub fn issue_challenge(&self, now_ms: u64) -> Result<RoomChallenge, UnlinkableError> {
        let mut room_nonce = [0u8; 32];
        getrandom::fill(&mut room_nonce).map_err(|_| UnlinkableError::Rng)?;
        Ok(RoomChallenge {
            room_id: self.room_id.clone(),
            room_nonce,
            issued_at_ms: now_ms,
            predicates: self.predicates.clone(),
        })
    }

    /// Verify `presentation` against this room's policy and issuer public key,
    /// mark `room_nonce` spent, and mint an ephemeral single-use [`EphemeralRoomGrant`].
    pub fn verify_and_mint(
        &mut self,
        presentation: &Presentation,
        now_ms: u64,
        grant_ttl_ms: u64,
    ) -> Result<EphemeralRoomGrant, UnlinkableError> {
        // 1. Room binding and replay check (fail-closed).
        if presentation.room_id != self.room_id {
            return Err(UnlinkableError::RoomMismatch);
        }
        if self.spent_nonces.contains(&presentation.room_nonce) {
            return Err(UnlinkableError::NonceReplayed);
        }
        if now_ms > presentation.expires_at_ms {
            return Err(UnlinkableError::CredentialExpired);
        }
        if presentation.leaf_count == 0 {
            return Err(UnlinkableError::InvalidMerkleProof);
        }

        // 2. Verify issuer Ed25519 signature over the slot header.
        let issuer_vk = self.issuer_pk.verifying_key()?;
        let header_msg = issuer_slot_message(
            &presentation.merkle_root,
            &presentation.holder_pk,
            presentation.expires_at_ms,
            presentation.leaf_count,
        );
        let issuer_sig = Signature::from_bytes(&presentation.issuer_sig);
        issuer_vk
            .verify(&header_msg, &issuer_sig)
            .map_err(|_| UnlinkableError::BadIssuerSignature)?;

        // 3. Verify ephemeral holder-binding signature over the full transcript.
        let holder_vk = VerifyingKey::from_bytes(&presentation.holder_pk)
            .map_err(|_| UnlinkableError::InvalidHolderKey)?;
        let transcript = presentation_transcript_hash(
            &presentation.room_id,
            &presentation.room_nonce,
            &presentation.merkle_root,
            presentation.leaf_count,
            presentation.expires_at_ms,
            &presentation.slot_salt,
            &presentation.holder_pk,
            &presentation.proofs,
        );
        let holder_sig = Signature::from_bytes(&presentation.holder_binding_sig);
        holder_vk
            .verify(&transcript, &holder_sig)
            .map_err(|_| UnlinkableError::BadHolderSignature)?;

        // 4. Verify every policy predicate in exact 1:1 correspondence.
        if presentation.proofs.len() != self.predicates.len() {
            return Err(UnlinkableError::PolicyMismatch);
        }

        let h_gen = pedersen_h();
        let mut satisfied = Vec::with_capacity(self.predicates.len());

        for (pred, proof) in self.predicates.iter().zip(&presentation.proofs) {
            if proof.attr_name != pred.attr_name() || proof.leaf_index >= presentation.leaf_count {
                return Err(UnlinkableError::PolicyMismatch);
            }

            let (kind_tag, commitment_bytes, outcome) = match (pred, &proof.kind) {
                (
                    Predicate::Equals {
                        name,
                        value: AttributeValue::Text(want),
                    },
                    PredicateProofKind::TextDisclosure { value, leaf_salt },
                ) => {
                    if value != want {
                        return Err(UnlinkableError::InvalidCommitmentOpening);
                    }
                    let commit = text_commitment(leaf_salt, name, value);
                    (
                        1u8,
                        commit.to_vec(),
                        SatisfiedPredicate::Disclosed {
                            name: name.clone(),
                            value: AttributeValue::Text(value.clone()),
                        },
                    )
                }
                (
                    Predicate::Disclose { name },
                    PredicateProofKind::TextDisclosure { value, leaf_salt },
                ) => {
                    let commit = text_commitment(leaf_salt, name, value);
                    (
                        1u8,
                        commit.to_vec(),
                        SatisfiedPredicate::Disclosed {
                            name: name.clone(),
                            value: AttributeValue::Text(value.clone()),
                        },
                    )
                }
                (
                    Predicate::Equals {
                        name,
                        value: AttributeValue::Uint(want),
                    },
                    PredicateProofKind::UintDisclosure { value, blinding },
                ) => {
                    if value != want {
                        return Err(UnlinkableError::InvalidCommitmentOpening);
                    }
                    let r = scalar_from_bytes(blinding)?;
                    let point = ProjectivePoint::GENERATOR * Scalar::from(*value) + h_gen * r;
                    (
                        2u8,
                        encode_point(&point).to_vec(),
                        SatisfiedPredicate::Disclosed {
                            name: name.clone(),
                            value: AttributeValue::Uint(*value),
                        },
                    )
                }
                (
                    Predicate::Disclose { name },
                    PredicateProofKind::UintDisclosure { value, blinding },
                ) => {
                    let r = scalar_from_bytes(blinding)?;
                    let point = ProjectivePoint::GENERATOR * Scalar::from(*value) + h_gen * r;
                    (
                        2u8,
                        encode_point(&point).to_vec(),
                        SatisfiedPredicate::Disclosed {
                            name: name.clone(),
                            value: AttributeValue::Uint(*value),
                        },
                    )
                }
                (
                    Predicate::AtLeast { name, min },
                    PredicateProofKind::UintThreshold {
                        min: proof_min,
                        commitment,
                        bit_proofs,
                    },
                ) => {
                    if proof_min != min {
                        return Err(UnlinkableError::PolicyMismatch);
                    }
                    verify_threshold_range(
                        commitment,
                        *min,
                        bit_proofs,
                        &h_gen,
                        &presentation.room_id,
                        &presentation.room_nonce,
                        &presentation.merkle_root,
                        name,
                    )?;
                    (
                        2u8,
                        commitment.to_vec(),
                        SatisfiedPredicate::ThresholdMet {
                            name: name.clone(),
                            min: *min,
                        },
                    )
                }
                _ => return Err(UnlinkableError::PolicyMismatch),
            };

            let leaf = hash_leaf(
                &presentation.slot_salt,
                proof.leaf_index,
                &proof.attr_name,
                kind_tag,
                &commitment_bytes,
            );
            if !verify_merkle_proof(&leaf, &proof.merkle_path, &presentation.merkle_root) {
                return Err(UnlinkableError::InvalidMerkleProof);
            }
            satisfied.push(outcome);
        }

        // 5. Mark room nonce spent and mint an ephemeral single-use room grant.
        self.spent_nonces.insert(presentation.room_nonce);

        let mut grant_id = [0u8; 32];
        let mut session_id = [0u8; 32];
        getrandom::fill(&mut grant_id).map_err(|_| UnlinkableError::Rng)?;
        getrandom::fill(&mut session_id).map_err(|_| UnlinkableError::Rng)?;

        let expires_at_ms = now_ms.saturating_add(grant_ttl_ms);
        let summary = satisfied
            .iter()
            .map(|s| match s {
                SatisfiedPredicate::Disclosed {
                    name,
                    value: AttributeValue::Text(v),
                } => format!("{name}={v}"),
                SatisfiedPredicate::Disclosed {
                    name,
                    value: AttributeValue::Uint(v),
                } => format!("{name}={v}"),
                SatisfiedPredicate::ThresholdMet { name, min } => format!("{name}>={min}"),
            })
            .collect::<Vec<_>>()
            .join(",");

        let signed_record = record::sign(
            ROOM_GRANT_DOMAIN,
            &[
                ("grant_id", hex(&grant_id)),
                ("room", self.room_id.clone()),
                ("session_id", hex(&session_id)),
                ("predicates", summary),
                ("issued_at", now_ms.to_string()),
                ("expires_at", expires_at_ms.to_string()),
            ],
            &self.room_signer,
        )
        .map_err(|e: RecordError| UnlinkableError::GrantInvalid(e.to_string()))?;

        Ok(EphemeralRoomGrant {
            grant_id,
            room_id: self.room_id.clone(),
            session_id,
            satisfied_predicates: satisfied,
            issued_at_ms: now_ms,
            expires_at_ms,
            signed_record,
        })
    }

    /// Redeem an [`EphemeralRoomGrant`] exactly once, verifying its signature,
    /// room binding, and expiry.
    pub fn redeem_grant(
        &mut self,
        grant_record: &str,
        now_ms: u64,
    ) -> Result<[u8; 32], UnlinkableError> {
        let opened = record::open(ROOM_GRANT_DOMAIN, grant_record)
            .map_err(|e| UnlinkableError::GrantInvalid(e.to_string()))?;
        if opened.signer != self.room_verifying_key() {
            return Err(UnlinkableError::GrantInvalid(
                "grant signed by unknown room key".into(),
            ));
        }
        let room = opened
            .req("room")
            .map_err(|e| UnlinkableError::GrantInvalid(e.to_string()))?;
        if room != self.room_id {
            return Err(UnlinkableError::GrantInvalid(
                "grant is for a different room".into(),
            ));
        }
        let grant_id = opened
            .hash("grant_id")
            .map_err(|e| UnlinkableError::GrantInvalid(e.to_string()))?;
        let session_id = opened
            .hash("session_id")
            .map_err(|e| UnlinkableError::GrantInvalid(e.to_string()))?;
        let expires_at = opened
            .num("expires_at")
            .map_err(|e| UnlinkableError::GrantInvalid(e.to_string()))?;
        if now_ms > expires_at {
            return Err(UnlinkableError::GrantInvalid("grant expired".into()));
        }
        if !self.redeemed_grants.insert(grant_id) {
            return Err(UnlinkableError::GrantInvalid(
                "grant already redeemed".into(),
            ));
        }
        Ok(session_id)
    }
}

// ---------------------------------------------------------------------------
// Cryptographic primitives: P-256 Pedersen + CDS Schnorr OR-proofs + Merkle
// ---------------------------------------------------------------------------

/// Derive a nothing-up-my-sleeve secondary generator `H` on P-256 with unknown
/// discrete logarithm relative to `ProjectivePoint::GENERATOR`.
fn pedersen_h() -> ProjectivePoint {
    for counter in 0u32.. {
        let mut hasher = blake3::Hasher::new();
        hasher.update(PEDERSEN_H_DOMAIN);
        hasher.update(&counter.to_le_bytes());
        let digest = hasher.finalize();

        let mut sec1 = [0u8; 33];
        sec1[0] = 0x02;
        sec1[1..].copy_from_slice(digest.as_bytes());
        if let Ok(ep) = Sec1Point::<NistP256>::from_bytes(sec1) {
            let opt: Option<AffinePoint> = AffinePoint::from_sec1_point(&ep).into();
            if let Some(affine) = opt {
                let proj = ProjectivePoint::from(affine);
                if !bool::from(proj.is_identity()) {
                    return proj;
                }
            }
        }
    }
    unreachable!("try-and-increment on P-256 terminates in ~2 iterations")
}

fn random_scalar() -> Result<Scalar, UnlinkableError> {
    let mut wide = Zeroizing::new([0u8; 64]);
    loop {
        getrandom::fill(&mut *wide).map_err(|_| UnlinkableError::Rng)?;
        let digest = blake3::hash(&*wide);
        let s = Scalar::reduce(&U256::from_be_slice(digest.as_bytes()));
        if !bool::from(s.is_zero()) {
            return Ok(s);
        }
    }
}

fn scalar_to_bytes(s: &Scalar) -> [u8; 32] {
    let fb = s.to_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&fb);
    out
}

fn scalar_from_bytes(bytes: &[u8; 32]) -> Result<Scalar, UnlinkableError> {
    let opt: Option<Scalar> = Scalar::from_repr((*bytes).into()).into();
    opt.ok_or(UnlinkableError::MalformedProofPoint)
}

fn encode_point(p: &ProjectivePoint) -> [u8; 33] {
    let ep = p.to_affine().to_sec1_point(true);
    let mut out = [0u8; 33];
    out.copy_from_slice(ep.as_bytes());
    out
}

fn decode_point(bytes: &[u8; 33]) -> Result<ProjectivePoint, UnlinkableError> {
    let ep = Sec1Point::<NistP256>::from_bytes(bytes)
        .map_err(|_| UnlinkableError::MalformedProofPoint)?;
    let opt: Option<AffinePoint> = AffinePoint::from_sec1_point(&ep).into();
    let affine = opt.ok_or(UnlinkableError::MalformedProofPoint)?;
    Ok(ProjectivePoint::from(affine))
}

#[allow(clippy::too_many_arguments)]
fn bit_or_challenge(
    room_id: &str,
    room_nonce: &[u8; 32],
    merkle_root: &[u8; 32],
    attr_name: &str,
    min: u64,
    bit_index: u8,
    c_bit: &[u8; 33],
    a0: &ProjectivePoint,
    a1: &ProjectivePoint,
) -> Scalar {
    let mut h = blake3::Hasher::new();
    h.update(BIT_OR_DOMAIN);
    h.update(&(room_id.len() as u32).to_le_bytes());
    h.update(room_id.as_bytes());
    h.update(room_nonce);
    h.update(merkle_root);
    h.update(&(attr_name.len() as u32).to_le_bytes());
    h.update(attr_name.as_bytes());
    h.update(&min.to_le_bytes());
    h.update(&[bit_index]);
    h.update(c_bit);
    h.update(&encode_point(a0));
    h.update(&encode_point(a1));
    let digest = h.finalize();
    Scalar::reduce(&U256::from_be_slice(digest.as_bytes()))
}

#[allow(clippy::too_many_arguments)]
fn prove_threshold_range(
    value: u64,
    min: u64,
    total_blinding: &Scalar,
    h_gen: &ProjectivePoint,
    room_id: &str,
    room_nonce: &[u8; 32],
    merkle_root: &[u8; 32],
    attr_name: &str,
) -> Result<Vec<BitOrProof>, UnlinkableError> {
    let delta = value
        .checked_sub(min)
        .ok_or_else(|| UnlinkableError::PredicateUnsatisfied(attr_name.to_owned()))?;
    if delta > MAX_THRESHOLD_DELTA {
        return Err(UnlinkableError::RangeDeltaOutOfBounds);
    }

    // Choose blinding factors r_0..r_{B-1} such that sum(2^b * r_b) == total_blinding.
    let mut blindings = Vec::with_capacity(RANGE_PROOF_BITS);
    let mut weighted_sum = Scalar::ZERO;
    for b in 0..(RANGE_PROOF_BITS - 1) {
        let rb = random_scalar()?;
        weighted_sum += rb * Scalar::from(1u64 << b);
        blindings.push(rb);
    }
    let top_weight = Scalar::from(1u64 << (RANGE_PROOF_BITS - 1));
    let top_inv: Option<Scalar> = top_weight.invert().into();
    let r_last = (*total_blinding - weighted_sum) * top_inv.ok_or(UnlinkableError::InvalidRangeProof)?;
    blindings.push(r_last);

    let g = ProjectivePoint::GENERATOR;
    let mut out = Vec::with_capacity(RANGE_PROOF_BITS);

    for (b, rb) in blindings.iter().enumerate() {
        let bit = ((delta >> b) & 1) == 1;
        let c_point = if bit {
            g + *h_gen * *rb
        } else {
            *h_gen * *rb
        };
        let c_bytes = encode_point(&c_point);
        let p0 = c_point;
        let p1 = c_point - g;

        let (c0, s0, c1, s1) = if !bit {
            // Real proof on branch 0 (P0 = rb * H), simulated on branch 1.
            let k0 = random_scalar()?;
            let c1 = random_scalar()?;
            let s1 = random_scalar()?;
            let a0 = *h_gen * k0;
            let a1 = *h_gen * s1 - p1 * c1;
            let c = bit_or_challenge(
                room_id,
                room_nonce,
                merkle_root,
                attr_name,
                min,
                b as u8,
                &c_bytes,
                &a0,
                &a1,
            );
            let c0 = c - c1;
            let s0 = k0 + c0 * *rb;
            (c0, s0, c1, s1)
        } else {
            // Simulated on branch 0, real proof on branch 1 (P1 = rb * H).
            let k1 = random_scalar()?;
            let c0 = random_scalar()?;
            let s0 = random_scalar()?;
            let a0 = *h_gen * s0 - p0 * c0;
            let a1 = *h_gen * k1;
            let c = bit_or_challenge(
                room_id,
                room_nonce,
                merkle_root,
                attr_name,
                min,
                b as u8,
                &c_bytes,
                &a0,
                &a1,
            );
            let c1 = c - c0;
            let s1 = k1 + c1 * *rb;
            (c0, s0, c1, s1)
        };

        out.push(BitOrProof {
            commitment: c_bytes,
            c0: scalar_to_bytes(&c0),
            s0: scalar_to_bytes(&s0),
            c1: scalar_to_bytes(&c1),
            s1: scalar_to_bytes(&s1),
        });
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn verify_threshold_range(
    value_commitment: &[u8; 33],
    min: u64,
    bit_proofs: &[BitOrProof],
    h_gen: &ProjectivePoint,
    room_id: &str,
    room_nonce: &[u8; 32],
    merkle_root: &[u8; 32],
    attr_name: &str,
) -> Result<(), UnlinkableError> {
    if bit_proofs.len() != RANGE_PROOF_BITS {
        return Err(UnlinkableError::InvalidRangeProof);
    }

    let c_v = decode_point(value_commitment)?;
    let g = ProjectivePoint::GENERATOR;
    let mut reconstructed = ProjectivePoint::IDENTITY;

    for (b, bp) in bit_proofs.iter().enumerate() {
        let c_b = decode_point(&bp.commitment)?;
        let c0 = scalar_from_bytes(&bp.c0)?;
        let s0 = scalar_from_bytes(&bp.s0)?;
        let c1 = scalar_from_bytes(&bp.c1)?;
        let s1 = scalar_from_bytes(&bp.s1)?;

        let p0 = c_b;
        let p1 = c_b - g;
        let a0 = *h_gen * s0 - p0 * c0;
        let a1 = *h_gen * s1 - p1 * c1;
        let expected_c = bit_or_challenge(
            room_id,
            room_nonce,
            merkle_root,
            attr_name,
            min,
            b as u8,
            &bp.commitment,
            &a0,
            &a1,
        );
        if c0 + c1 != expected_c {
            return Err(UnlinkableError::InvalidRangeProof);
        }
        reconstructed += c_b * Scalar::from(1u64 << b);
    }

    // Homomorphic check: sum(2^b * C_b) == C_v - min * G.
    let expected_delta_commit = c_v - g * Scalar::from(min);
    if reconstructed != expected_delta_commit {
        return Err(UnlinkableError::InvalidRangeProof);
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Salted BLAKE3 Merkle tree & canonical transcript hashing
// ---------------------------------------------------------------------------

fn text_commitment(leaf_salt: &[u8; 32], name: &str, value: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(TEXT_COMMIT_DOMAIN);
    h.update(leaf_salt);
    h.update(&(name.len() as u32).to_le_bytes());
    h.update(name.as_bytes());
    h.update(&(value.len() as u32).to_le_bytes());
    h.update(value.as_bytes());
    *h.finalize().as_bytes()
}

fn hash_leaf(
    slot_salt: &[u8; 32],
    index: u32,
    name: &str,
    kind_tag: u8,
    commitment: &[u8],
) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(LEAF_DOMAIN);
    h.update(slot_salt);
    h.update(&index.to_le_bytes());
    h.update(&(name.len() as u32).to_le_bytes());
    h.update(name.as_bytes());
    h.update(&[kind_tag]);
    h.update(&(commitment.len() as u32).to_le_bytes());
    h.update(commitment);
    *h.finalize().as_bytes()
}

fn hash_node(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(NODE_DOMAIN);
    h.update(left);
    h.update(right);
    *h.finalize().as_bytes()
}

fn compute_merkle_root(leaves: &[[u8; 32]]) -> [u8; 32] {
    debug_assert!(!leaves.is_empty());
    let mut level = leaves.to_vec();
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        for pair in level.chunks(2) {
            let left = pair[0];
            let right = if pair.len() == 2 { pair[1] } else { pair[0] };
            next.push(hash_node(&left, &right));
        }
        level = next;
    }
    level[0]
}

fn build_merkle_proof(leaves: &[[u8; 32]], mut idx: usize) -> Vec<MerkleStep> {
    let mut level = leaves.to_vec();
    let mut path = Vec::new();
    while level.len() > 1 {
        let (sibling_is_right, sibling) = if idx.is_multiple_of(2) {
            let sib = if idx + 1 < level.len() {
                level[idx + 1]
            } else {
                level[idx]
            };
            (true, sib)
        } else {
            (false, level[idx - 1])
        };
        path.push(MerkleStep {
            sibling_is_right,
            sibling,
        });

        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        for pair in level.chunks(2) {
            let left = pair[0];
            let right = if pair.len() == 2 { pair[1] } else { pair[0] };
            next.push(hash_node(&left, &right));
        }
        level = next;
        idx /= 2;
    }
    path
}

fn verify_merkle_proof(leaf: &[u8; 32], path: &[MerkleStep], expected_root: &[u8; 32]) -> bool {
    let mut cur = *leaf;
    for step in path {
        cur = if step.sibling_is_right {
            hash_node(&cur, &step.sibling)
        } else {
            hash_node(&step.sibling, &cur)
        };
    }
    &cur == expected_root
}

fn issuer_slot_message(
    merkle_root: &[u8; 32],
    holder_pk: &[u8; 32],
    expires_at_ms: u64,
    leaf_count: u32,
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(ISSUER_SLOT_DOMAIN.len() + 32 + 32 + 8 + 4);
    msg.extend_from_slice(ISSUER_SLOT_DOMAIN);
    msg.extend_from_slice(merkle_root);
    msg.extend_from_slice(holder_pk);
    msg.extend_from_slice(&expires_at_ms.to_le_bytes());
    msg.extend_from_slice(&leaf_count.to_le_bytes());
    msg
}

fn push_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(bytes);
}

fn encode_predicate_proof(buf: &mut Vec<u8>, proof: &PredicateProof) {
    buf.extend_from_slice(&proof.leaf_index.to_le_bytes());
    push_bytes(buf, proof.attr_name.as_bytes());
    buf.extend_from_slice(&(proof.merkle_path.len() as u32).to_le_bytes());
    for step in &proof.merkle_path {
        buf.push(u8::from(step.sibling_is_right));
        buf.extend_from_slice(&step.sibling);
    }
    match &proof.kind {
        PredicateProofKind::TextDisclosure { value, leaf_salt } => {
            buf.push(1);
            push_bytes(buf, value.as_bytes());
            buf.extend_from_slice(leaf_salt);
        }
        PredicateProofKind::UintDisclosure { value, blinding } => {
            buf.push(2);
            buf.extend_from_slice(&value.to_le_bytes());
            buf.extend_from_slice(blinding);
        }
        PredicateProofKind::UintThreshold {
            min,
            commitment,
            bit_proofs,
        } => {
            buf.push(3);
            buf.extend_from_slice(&min.to_le_bytes());
            buf.extend_from_slice(commitment);
            buf.extend_from_slice(&(bit_proofs.len() as u32).to_le_bytes());
            for bp in bit_proofs {
                buf.extend_from_slice(&bp.commitment);
                buf.extend_from_slice(&bp.c0);
                buf.extend_from_slice(&bp.s0);
                buf.extend_from_slice(&bp.c1);
                buf.extend_from_slice(&bp.s1);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn presentation_transcript_hash(
    room_id: &str,
    room_nonce: &[u8; 32],
    merkle_root: &[u8; 32],
    leaf_count: u32,
    expires_at_ms: u64,
    slot_salt: &[u8; 32],
    holder_pk: &[u8; 32],
    proofs: &[PredicateProof],
) -> [u8; 32] {
    let mut buf = Vec::new();
    buf.extend_from_slice(HOLDER_BIND_DOMAIN);
    push_bytes(&mut buf, room_id.as_bytes());
    buf.extend_from_slice(room_nonce);
    buf.extend_from_slice(merkle_root);
    buf.extend_from_slice(&leaf_count.to_le_bytes());
    buf.extend_from_slice(&expires_at_ms.to_le_bytes());
    buf.extend_from_slice(slot_salt);
    buf.extend_from_slice(holder_pk);
    buf.extend_from_slice(&(proofs.len() as u32).to_le_bytes());
    for p in proofs {
        encode_predicate_proof(&mut buf, p);
    }
    *blake3::hash(&buf).as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_attributes() -> BTreeMap<String, AttributeValue> {
        BTreeMap::from([
            ("email".into(), AttributeValue::Text("alice@example.org".into())),
            ("role".into(), AttributeValue::Text("researcher".into())),
            ("org".into(), AttributeValue::Text("secret-lab".into())),
            ("clearance".into(), AttributeValue::Uint(5)),
            ("badge_id".into(), AttributeValue::Uint(99_001)),
        ])
    }

    fn room_policy() -> Vec<Predicate> {
        vec![
            Predicate::Equals {
                name: "role".into(),
                value: AttributeValue::Text("researcher".into()),
            },
            Predicate::AtLeast {
                name: "clearance".into(),
                min: 2,
            },
        ]
    }

    fn fresh_signing_key() -> SigningKey {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).expect("os rng");
        SigningKey::from_bytes(&seed)
    }

    #[test]
    fn selective_disclosure_and_zk_threshold_hide_other_attributes() {
        let issuer = Issuer::generate().expect("issuer");
        let mut cred = issuer
            .issue(sample_attributes(), 4, 10_000)
            .expect("issue credential");

        let mut verifier = RoomIngressVerifier::new(
            "room-alpha",
            issuer.public_key(),
            fresh_signing_key(),
            room_policy(),
        )
        .expect("verifier");

        let challenge = verifier.issue_challenge(1_000).expect("challenge");
        let pres = cred.present(&challenge).expect("present");

        // Raw serialized transcript must NOT contain undisclosed attributes
        // or the exact clearance value string.
        let raw = pres.to_bytes();
        let raw_lossy = String::from_utf8_lossy(&raw);
        assert!(!raw_lossy.contains("alice@example.org"));
        assert!(!raw_lossy.contains("secret-lab"));
        assert!(!raw_lossy.contains("badge_id"));
        assert!(raw_lossy.contains("researcher"));

        // Verify and mint an ephemeral single-use room grant.
        let grant = verifier
            .verify_and_mint(&pres, 1_005, 60_000)
            .expect("verify and mint");
        assert_eq!(grant.room_id, "room-alpha");
        assert_eq!(
            grant.satisfied_predicates,
            vec![
                SatisfiedPredicate::Disclosed {
                    name: "role".into(),
                    value: AttributeValue::Text("researcher".into()),
                },
                SatisfiedPredicate::ThresholdMet {
                    name: "clearance".into(),
                    min: 2,
                },
            ]
        );
        // Grant record does not leak the actual clearance value (5) or hidden attributes.
        assert!(!grant.signed_record.contains("alice@example.org"));
        assert!(!grant.signed_record.contains("secret-lab"));
        assert!(grant.signed_record.contains("clearance>=2"));

        // Grant redeems exactly once.
        let session_id = verifier
            .redeem_grant(&grant.signed_record, 1_010)
            .expect("first redeem");
        assert_eq!(session_id, grant.session_id);
        let replay = verifier.redeem_grant(&grant.signed_record, 1_011);
        assert!(matches!(replay, Err(UnlinkableError::GrantInvalid(_))));
    }

    #[test]
    fn cross_room_presentations_are_completely_unlinkable() {
        let issuer = Issuer::generate().expect("issuer");
        let mut cred = issuer
            .issue(sample_attributes(), 4, 10_000)
            .expect("issue credential");

        let mut room_a = RoomIngressVerifier::new(
            "room-a",
            issuer.public_key(),
            fresh_signing_key(),
            room_policy(),
        )
        .expect("room_a");
        let mut room_b = RoomIngressVerifier::new(
            "room-b",
            issuer.public_key(),
            fresh_signing_key(),
            room_policy(),
        )
        .expect("room_b");

        let ch_a = room_a.issue_challenge(1_000).expect("ch_a");
        let ch_b = room_b.issue_challenge(1_000).expect("ch_b");
        assert_ne!(ch_a.room_nonce, ch_b.room_nonce);

        let pres_a = cred.present(&ch_a).expect("pres_a");
        let pres_b = cred.present(&ch_b).expect("pres_b");

        // Zero shared identifying commitments, roots, salts, keys, or signatures.
        assert_ne!(pres_a.to_bytes(), pres_b.to_bytes());
        assert_ne!(pres_a.merkle_root, pres_b.merkle_root);
        assert_ne!(pres_a.slot_salt, pres_b.slot_salt);
        assert_ne!(pres_a.holder_pk, pres_b.holder_pk);
        assert_ne!(pres_a.issuer_sig, pres_b.issuer_sig);
        assert_ne!(pres_a.holder_binding_sig, pres_b.holder_binding_sig);

        // Per-attribute openings and Pedersen commitments are also completely distinct.
        match (&pres_a.proofs[0].kind, &pres_b.proofs[0].kind) {
            (
                PredicateProofKind::TextDisclosure { leaf_salt: sa, .. },
                PredicateProofKind::TextDisclosure { leaf_salt: sb, .. },
            ) => assert_ne!(sa, sb),
            _ => panic!("expected text disclosure proofs"),
        }
        match (&pres_a.proofs[1].kind, &pres_b.proofs[1].kind) {
            (
                PredicateProofKind::UintThreshold {
                    commitment: ca,
                    bit_proofs: ba,
                    ..
                },
                PredicateProofKind::UintThreshold {
                    commitment: cb,
                    bit_proofs: bb,
                    ..
                },
            ) => {
                assert_ne!(ca, cb);
                assert_ne!(ba[0].commitment, bb[0].commitment);
            }
            _ => panic!("expected uint threshold proofs"),
        }

        // Both verify cleanly against the same issuer public key and mint distinct grants.
        let grant_a = room_a.verify_and_mint(&pres_a, 1_010, 60_000).expect("grant_a");
        let grant_b = room_b.verify_and_mint(&pres_b, 1_010, 60_000).expect("grant_b");
        assert_ne!(grant_a.grant_id, grant_b.grant_id);
        assert_ne!(grant_a.session_id, grant_b.session_id);
    }

    #[test]
    fn fails_closed_on_forged_attributes_wrong_issuer_tampered_proofs_and_nonce_replay() {
        let issuer = Issuer::generate().expect("issuer");
        let rogue_issuer = Issuer::generate().expect("rogue issuer");

        let mut cred = issuer
            .issue(sample_attributes(), 4, 10_000)
            .expect("issue");
        let mut rogue_cred = rogue_issuer
            .issue(sample_attributes(), 2, 10_000)
            .expect("rogue issue");

        let mut verifier = RoomIngressVerifier::new(
            "room-secure",
            issuer.public_key(),
            fresh_signing_key(),
            room_policy(),
        )
        .expect("verifier");

        // 1. Unsatisfied predicate (clearance >= 10 when holder has 5) fails closed without consuming a slot.
        let high_policy_ch = RoomChallenge {
            room_id: "room-secure".into(),
            room_nonce: [0x11; 32],
            issued_at_ms: 1_000,
            predicates: vec![Predicate::AtLeast {
                name: "clearance".into(),
                min: 10,
            }],
        };
        assert_eq!(cred.remaining_presentations(), 4);
        assert!(matches!(
            cred.present(&high_policy_ch),
            Err(UnlinkableError::PredicateUnsatisfied(_))
        ));
        assert_eq!(cred.remaining_presentations(), 4);

        // 2. Wrong issuer key fails closed.
        let ch_rogue = verifier.issue_challenge(1_000).expect("ch_rogue");
        let rogue_pres = rogue_cred.present(&ch_rogue).expect("rogue_pres");
        assert_eq!(
            verifier.verify_and_mint(&rogue_pres, 1_005, 60_000),
            Err(UnlinkableError::BadIssuerSignature)
        );

        // 3. Forged attribute value in presentation fails closed.
        let ch = verifier.issue_challenge(1_000).expect("ch");
        let valid_pres = cred.present(&ch).expect("valid_pres");

        let mut forged_attr = valid_pres.clone();
        if let PredicateProofKind::TextDisclosure { value, .. } = &mut forged_attr.proofs[0].kind {
            *value = "admin".into();
        }
        assert_eq!(
            verifier.verify_and_mint(&forged_attr, 1_005, 60_000),
            Err(UnlinkableError::BadHolderSignature)
        );

        // 4. Tampered ZK range proof byte fails closed (even if re-checked before/after holder sig).
        let mut tampered_zk = valid_pres.clone();
        if let PredicateProofKind::UintThreshold { bit_proofs, .. } =
            &mut tampered_zk.proofs[1].kind
        {
            bit_proofs[0].s0[0] ^= 0xFF;
        }
        assert_eq!(
            verifier.verify_and_mint(&tampered_zk, 1_005, 60_000),
            Err(UnlinkableError::BadHolderSignature)
        );

        // 5. Tampered issuer signature fails closed.
        let mut tampered_issuer_sig = valid_pres.clone();
        tampered_issuer_sig.issuer_sig[0] ^= 0x01;
        assert_eq!(
            verifier.verify_and_mint(&tampered_issuer_sig, 1_005, 60_000),
            Err(UnlinkableError::BadIssuerSignature)
        );

        // 6. Expired credential fails closed.
        assert_eq!(
            verifier.verify_and_mint(&valid_pres, 10_001, 60_000),
            Err(UnlinkableError::CredentialExpired)
        );

        // 7. Valid presentation succeeds once, and replaying its room nonce fails closed.
        let _grant = verifier
            .verify_and_mint(&valid_pres, 1_005, 60_000)
            .expect("first valid presentation");
        assert_eq!(
            verifier.verify_and_mint(&valid_pres, 1_006, 60_000),
            Err(UnlinkableError::NonceReplayed)
        );
    }

    #[test]
    fn direct_range_proof_rejects_forged_bit_or_threshold() {
        let h_gen = pedersen_h();
        let blinding = random_scalar().expect("scalar");
        let value = 5u64;
        let min = 2u64;
        let c_v = encode_point(&(ProjectivePoint::GENERATOR * Scalar::from(value) + h_gen * blinding));
        let nonce = [0x42; 32];
        let root = [0x99; 32];

        let mut proofs = prove_threshold_range(
            value,
            min,
            &blinding,
            &h_gen,
            "room-x",
            &nonce,
            &root,
            "clearance",
        )
        .expect("prove");

        // Valid verification passes.
        verify_threshold_range(&c_v, min, &proofs, &h_gen, "room-x", &nonce, &root, "clearance")
            .expect("verify");

        // Wrong threshold (claiming >= 3 using proof for >= 2) fails homomorphic check.
        assert_eq!(
            verify_threshold_range(&c_v, 3, &proofs, &h_gen, "room-x", &nonce, &root, "clearance"),
            Err(UnlinkableError::InvalidRangeProof)
        );

        // Wrong room nonce fails Fiat-Shamir challenge check.
        assert_eq!(
            verify_threshold_range(
                &c_v,
                min,
                &proofs,
                &h_gen,
                "room-x",
                &[0x43; 32],
                &root,
                "clearance"
            ),
            Err(UnlinkableError::InvalidRangeProof)
        );

        // Mutating a bit response fails CDS OR-proof check.
        proofs[3].s1[0] ^= 0x80;
        assert_eq!(
            verify_threshold_range(&c_v, min, &proofs, &h_gen, "room-x", &nonce, &root, "clearance"),
            Err(UnlinkableError::InvalidRangeProof)
        );
    }
}
