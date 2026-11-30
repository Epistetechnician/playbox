# Operator identity: PRD

Status: v0.1 (phase 1 built: signed `operator_card` in `playbox-net`, hash-chained `DidChain` + device enrollment/revocation + GitHub account-link attestation in `abzu-custody`, multi-device tiered CIBA verification + receipts in `abzu-lattice`/`abzu-broker`/`abzu-mcp`, Tier-3 `X25519MLKEM768` mesh countersign in `abzu-mesh`) · 2026-04-19 · owner: Playbox / Abzu · scope: `playbox-net`, `abzu-custody`, `abzu-lattice`, `abzu-mesh`, `abzu-broker`, `abzu-mcp`

## 1. One line

Separate who the human operator is (a portable, account-attested, hash-chained `did:abzu:` / `did:key:` identity) from what approves an action (any enrolled, non-revoked device key at the required risk tier).

## 2. Problem

Playbox already gives every **agent** a verifiable identity (`docs/agent-identity-prd.md`: signed agent cards, pin-on-first-use, owner endorsement, delegation chains, one-click revoke, `did:key` and ANS interop). Abzu's CIBA approval path had the inverse problem for the **human operator**:

- **Single-device root of trust.** The broker held one `ciba_approver_key` and treated local macOS Touch ID (`LAContext`) as the identity root rather than one local signer among many.
- **No portable device roster.** Enrolling a laptop, phone, and always-online Raspberry Pi—or revoking a lost laptop without losing the operator identity—required rotating the root key everywhere.
- **No external account ownership proofs.** Raw GitHub and Linear tokens live in macOS Keychain for secretsless API execution, but there was no portable, public-key-verifiable `account_link` proving the operator owns `github:Epistetechnician` for recovery and sybil-resistance.
- **Flat CIBA risk model.** Every `EffectClass::Irrev` action used the same single-key check instead of a broker-enforced factor ladder (Tier 0 session key, Tier 1 local biometric/device-owner, Tier 2 passkey/WebAuthn, Tier 3 second-device countersign over the `X25519MLKEM768` mesh).

Rather than inventing a second identity architecture, operator identity inverts the direction of Playbox agent identity: where an `agent_card` says *"I am agent X, endorsed by owner Y"*, an `operator_card` and its `DidChain` say *"I am operator Y, these are my enrolled devices, and these are my verified account links."*

## 3. Goals

1. **Signed operator card (`::pbx operator`).** An operator states their portable identity (`did:abzu:` and `did:key:`), enrolled device keys, and verified external account links in a canonical JSON card signed under domain `playbox.operator.v1\n`.
2. **Hash-chained `DidChain` root (`abzu-custody`).** Store a versioned, BLAKE3 hash-chained, Ed25519-signed log of operator genesis, device enrollments, device revocations, key rotations, and external account-link attestations, using the same append-only discipline as `playbox_core::history::Log`.
3. **Account-link attestations (proof, not password).** Verify ownership of external accounts (starting with `github:Epistetechnician`) and record `account_link{provider, handle, verified_at_ms, proof_hash, signer_device_key_id}` on the `DidChain` while keeping raw OAuth tokens strictly in OS Keychain.
4. **Four-tier approval factor ladder.** Enforce risk tiers in the broker (`abzu-lattice` + `abzu-broker`):
   - **Tier 0 (`SessionKey`):** device session key (no prompt) for reads and low-risk writes.
   - **Tier 1 (`DeviceOwnerBiometric`):** `LAContext` Touch ID / password / Watch for standard irreversibles.
   - **Tier 2 (`PasskeyWebAuthn`):** platform or cross-device passkey/WebAuthn for high-value releases, merges, and medium payments.
   - **Tier 3 (`SecondDeviceCountersign`):** distributed CIBA countersignature from a second enrolled device (e.g., phone or 24/7 Raspberry Pi) over the `X25519MLKEM768` (`abzu-mesh`) channel for crown-jewel actions (identity rotation, large spend, escrow settlement).
5. **Policy and provenance in receipts.** Extend `PendingCibaAction` and `ExecutionReceipt` with `required_tier` and `approved_by{operator_did, device_key_id, factor, tier, countersigner_device_key_id, account_attestations}`.
6. **Dual-Lattice IFC stays authoritative.** A valid operator signature at any tier authorizes an `Irrev` sink only after confidentiality and integrity lattice checks pass; signatures never launder tainted data.

## 4. Non-goals

- Storing raw OAuth access tokens, refresh tokens, or shared TOTP secrets inside `DidChain` or `operator_card`.
- Replacing `playbox-net` agent cards or Biscuit room grants.
- Cloud push notification services (APNs/FCM) for Tier 3—the existing `iroh` / `X25519MLKEM768` mesh is the backchannel.
- Mnemonic seed phrases as the primary recovery UX; recovery is backed by enrolled second devices and verified external account links.

## 5. Users

| User | Needs |
|---|---|
| Human operator | Approve actions from any enrolled device (MacBook Touch ID, passkey, phone, RPi); revoke a lost device in one signed op |
| Abzu broker | Verify CIBA approvals against the operator's active device set and required tier without trusting a hardcoded device |
| Playbox room / peer | Verify `::pbx operator` cards offline with the same `did:key` and domain-separated Ed25519 rules as `::pbx identity` |
| Always-online RPi | Act as an enrolled Tier-3 mesh countersigner for high-value or rotation operations |

## 6. Principles

- **Separate who you are from what approves.** The operator identity is the hash-chained `DidChain`; devices are replaceable signers enrolled on that chain.
- **Reuse Playbox primitives.** Same `did:key` multicodec (`0xed01` base58btc), same canonical JSON + domain-separated Ed25519 signing, same append-only BLAKE3 hash chaining.
- **Public-key proofs, zero shared secrets.** Every factor is hardware- or keypair-bound; external accounts are linked via signed commitments and API verification hashes, never stored passwords.
- **IFC before CIBA.** Dual-Lattice confidentiality and integrity checks execute before CIBA verification. Tainted inputs cannot be laundered by tapping Touch ID.

## 7. Requirements

### 7.1 Signed operator card (`playbox-net::card`, phase 1)

Canonical JSON signed under `playbox.operator.v1\n` and framed as `::pbx operator <json> <signature hex>`:

```json
{"account_links":[{"handle":"Epistetechnician","proof_hash":"...","provider":"github","verified_at_ms":1700000000000}],
 "devices":[{"device_id":"dev-macbook","enrolled_ms":1700000000000,"key":"<ed25519 hex>","label":"MacBook Pro Touch ID","revoked":false,"tier_max":2}],
 "did":"did:key:z6Mk...","expires_ms":1700086400000,"handle":"shaan","issued_ms":1700000000000,
 "key":"<operator root ed25519 hex>","operator_did":"did:abzu:z6Mk...","room":"<room id>","seq":1,"v":1}
```

- **Acceptance (OP-IDENT-1):** valid operator cards verify and round-trip enrolled devices and account links; forged, replayed, wrong-room, expired, >24h TTL, and mismatched-`did` cards are rejected.

### 7.2 `DidChain` and device lifecycle (`abzu-custody`, phase 1)

- `DidChain` maintains `did:abzu:<id>` (paired with `did:key:z6Mk...`), a monotonic `seq`, `head_hash`, and signed `DidChainEntry` records (`Genesis`, `EnrollDevice`, `RevokeDevice`, `LinkAccount`, `RotateRoot`).
- Every entry commits to `(seq, prev_hash, kind, payload_json, timestamp_ms, signer_pubkey_hex)` under domain `abzu.identity.chain.v1` and is signed by an authorized operator root or enrolled administrative device key.
- Persisted atomically in `abzu-custody` (`did_chain.json` with `.tmp` rename).
- **Acceptance (OP-IDENT-2):** tampering with any entry, reordering entries, or signing with an unauthorized/revoked key fails `DidChain::verify()`. Revoking a device immediately rejects its future CIBA signatures while other enrolled devices continue to verify.

### 7.3 External account-link attestation (`abzu-custody` + `abzu-mcp`, phase 1)

- `AccountLinkAttestation { provider, handle, verified_at_ms, proof_hash, commitment_sig_hex }` binds an external account (e.g., `github:Epistetechnician`) to the `DidChain`.
- `proof_hash` is a domain-separated BLAKE3 digest over `(operator_did, provider, handle, provider_user_id, verified_at_ms)`. The raw OAuth token never enters the chain or receipt.
- **Acceptance (OP-IDENT-3):** linking `github:Epistetechnician` appends a signed `LinkAccount` transaction, surfaces in exported `operator_card` and broker `approved_by.account_attestations`, and never exposes the bearer token.

### 7.4 Approval factor ladder & broker policy (`abzu-lattice` + `abzu-broker`, phase 1)

- `ApprovalTier`:
  - `Tier0Session = 0` — reads and non-`Irrev` writes within grant authority.
  - `Tier1DeviceOwner = 1` — standard `EffectClass::Irrev` actions (`LAContext` Touch ID / Watch / password).
  - `Tier2Passkey = 2` — high-value releases, PR merges, or spend `>= $100` (`100_000_000` micros).
  - `Tier3MeshCountersign = 3` — crown-jewel actions: spend `>= $1,000` (`1_000_000_000` micros), identity rotation, or explicit Tier-3 sinks; requires a valid primary device signature **plus** a distinct enrolled device's countersignature over the same `action_digest`.
- `ExecutionReceipt` and `PendingCibaAction` carry `required_tier: ApprovalTier` and `approved_by: Option<ApproverAttestation>`.
- **Acceptance (OP-IDENT-4):** an approval from a device or factor below `required_tier`, or a Tier-3 action missing a second enrolled device's countersignature, is rejected with a specific `LatticeError`; Dual-Lattice IFC violations still deny even when a valid Tier-3 countersigned approval is supplied.

### 7.5 Tier-3 distributed CIBA over `abzu-mesh` (phase 1)

- `MeshNode` supports `CibaCountersignRequest { ciba_id, operator_did, action_digest_hex, requester_device_id, expires_at_ms }` over the `X25519MLKEM768` hybrid KEM channel (both TCP and NAT-traversing `iroh` QUIC).
- An enrolled countersigner node (such as the always-online Raspberry Pi) configured with a device signing key and policy verifies the request and returns a signed `CibaCountersignReceipt`.
- **Acceptance (OP-IDENT-5):** end-to-end test where the broker requests a Tier-3 countersignature from a live `MeshNode` peer over `X25519MLKEM768` and admits the crown-jewel `Irrev` action using the combined primary + mesh countersignature.

## 8. Phases

| Phase | Ships | Depends on |
|---|---|---|
| 1 | `operator_card` in `playbox-net`; `DidChain` + device enrollment/revocation + GitHub account link in `abzu-custody`; Tier 0–3 policy + `approved_by` receipts in `abzu-lattice`/`abzu-broker`/`abzu-mcp`; Tier-3 mesh countersigner in `abzu-mesh` | Existing `playbox-net::card`, `abzu-custody`, `abzu-mesh` |
| 2 | WebAuthn / iCloud Passkey native ceremony bridge in `strata-hub` for Tier 2 | `strata-hub` step-up endpoint |
| 3 | Social/account-backed recovery ceremony (re-authenticating `github:Epistetechnician` + Tier-3 RPi countersign to enroll a replacement device) | Phase 1 |

## 9. Security and privacy

- **Threats:** stolen single device; revoked device attempting replay; forged account link; downgrade from Tier 3 to Tier 1; tainted prompt injection attempting to piggyback on an operator signature.
- **Controls:** every CIBA signature binds to the exact BLAKE3 `action_digest`, `approval_id`, `approver_device_id`, `tier`, and `expires_at_ms`; broker verifies signer membership and non-revocation in `DidChain`; Tier 3 enforces `primary_device_id != countersigner_device_id`; Dual-Lattice IFC runs before CIBA check.
- **Privacy:** `DidChain` and `operator_card` contain public keys, coarse device labels, and `account_link` handle/proof hashes—never raw OAuth tokens, emails, or hostnames.
