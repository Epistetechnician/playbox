"""Phase 3 hard-gate tests for NullSpace-Echelon L4 SwaT Universal KV Hub & Continual Transceiver Sidecar."""
from __future__ import annotations

import copy

import pytest
import torch
import torch.nn.functional as F

from playbox_steer.l4_echelon_hub import (
    BiOrthNullSpaceOptimizer,
    ContinualTransceiverSidecar,
    DualAnytimeGate,
    HubKVPacket,
    UniversalKVHub,
    biorth_nullspace_step,
    continual_adapt_spoke,
    echelon_1s_underestimated_step,
    extract_orthonormal_basis,
)


@pytest.fixture(autouse=True)
def _restore_grad_mode():
    prev = torch.is_grad_enabled()
    torch.set_grad_enabled(True)
    try:
        yield
    finally:
        torch.set_grad_enabled(prev)


def _make_shared_kv_dataset(
    seed: int,
    n_batch: int = 8,
    n_tok: int = 16,
    latent_dim: int = 48,
    specs: dict[str, tuple[int, int]] | None = None,
) -> dict[str, tuple[torch.Tensor, torch.Tensor]]:
    """Generate correlated cross-family KV caches from a shared semantic token factor."""
    specs = specs or {"m_a": (4, 64), "m_b": (6, 96), "m_c": (8, 128)}
    gen = torch.Generator().manual_seed(seed)
    z_true = torch.randn(n_batch, n_tok, latent_dim, generator=gen)
    out: dict[str, tuple[torch.Tensor, torch.Tensor]] = {}
    for mid, (nl, kd) in specs.items():
        proj_k = torch.randn(nl, latent_dim, kd, generator=gen) / (latent_dim ** 0.5)
        proj_v = torch.randn(nl, latent_dim, kd, generator=gen) / (latent_dim ** 0.5)
        k = torch.einsum("btf,lfd->bltd", z_true, proj_k) + 0.02 * torch.randn(n_batch, nl, n_tok, kd, generator=gen)
        v = torch.einsum("btf,lfd->bltd", z_true, proj_v) + 0.02 * torch.randn(n_batch, nl, n_tok, kd, generator=gen)
        out[mid] = (k, v)
    return out


def _kv_cosine(pk: torch.Tensor, pv: torch.Tensor, tk: torch.Tensor, tv: torch.Tensor) -> float:
    p = torch.cat([pk.reshape(1, -1), pv.reshape(1, -1)], dim=-1).float()
    t = torch.cat([tk.reshape(1, -1), tv.reshape(1, -1)], dim=-1).float()
    return float(F.cosine_similarity(p, t).item())


# ---------------------------------------------------------------------------
# Gate 1: Spike Immunity & Spectral Bound
# ---------------------------------------------------------------------------

def test_biorth_nullspace_spike_immunity_and_spectral_bound():
    torch.manual_seed(0)
    # Wide matrix with strong rank-r structure + heavy tail + 10x injected gradient spike
    M = torch.randn(32, 128)
    Q = extract_orthonormal_basis(torch.randn(20, 128), k_rep=16)
    step, _, _ = biorth_nullspace_step(M * 10.0, rank=8, tail_safety_cushion=1.03, polish=False, Q_right=Q)
    smax = float(torch.linalg.matrix_norm(step, ord=2).item())
    leak = float((step @ Q).norm().item())
    assert smax <= 1.03 + 1e-4, f"expected smax <= 1.03, got {smax}"
    assert leak < 1e-6, f"expected orth leak < 1e-6, got {leak}"

    # Contrast: 1-sided Echelon with underestimated tail + cubic polish spikes/diverges (smax >> sqrt(3))
    step_1s = echelon_1s_underestimated_step(M * 10.0, rank=8, tail_scale=0.15, polish=True)
    smax_1s = float(torch.linalg.matrix_norm(step_1s, ord=2).item())
    assert smax_1s > 2.0, f"expected 1-sided underestimated polish blowup > 2.0, got {smax_1s}"

    # Full optimizer loop with 10x gradient spikes on 2D + 1D params
    lin = torch.nn.Linear(128, 32)
    x = torch.randn(24, 128)
    y = torch.randn(24, 32)
    with torch.no_grad():
        loss_init = float(F.mse_loss(lin(x), y).item())

    opt = BiOrthNullSpaceOptimizer(lin.parameters(), lr=5e-2, rank=8, replay_bases={id(lin.weight): Q})
    for step_idx in range(12):
        opt.zero_grad()
        loss = F.mse_loss(lin(x), y)
        loss.backward()
        if step_idx in (3, 7):
            # Inject 10x gradient spike
            lin.weight.grad.mul_(10.0)
            lin.bias.grad.mul_(10.0)
        opt.step()

    assert opt.skipped_nonfinite_steps == 0
    assert torch.isfinite(lin.weight).all() and torch.isfinite(lin.bias).all()
    with torch.no_grad():
        loss_final = float(F.mse_loss(lin(x), y).item())
    assert loss_final < loss_init

    # True non-finite gradient is cleanly skipped without corrupting weights
    w_before = lin.weight.detach().clone()
    opt.zero_grad()
    lin.weight.grad = torch.full_like(lin.weight, float("nan"))
    opt.step()
    assert opt.skipped_nonfinite_steps == 1
    assert torch.equal(lin.weight.detach(), w_before)


# ---------------------------------------------------------------------------
# Gate 2: O(N) 3-Family Universal KV Hub + O(1) 4th-Family Onboarding
# ---------------------------------------------------------------------------

def test_universal_kv_hub_3_families_and_o1_onboarding():
    specs_3 = {"fam_a": (4, 64), "fam_b": (6, 96), "fam_c": (8, 128)}
    cos_across_seeds: list[float] = []

    for seed in (0, 1, 2):
        torch.manual_seed(seed)
        train_data = _make_shared_kv_dataset(seed=100 + seed, n_batch=10, n_tok=16, specs=specs_3)
        eval_data = _make_shared_kv_dataset(seed=200 + seed, n_batch=4, n_tok=12, specs=specs_3)
        # Share the same generative projections for eval as train:
        # Use a single dataset split into train/eval along batch dimension
        full_data = _make_shared_kv_dataset(seed=100 + seed, n_batch=14, n_tok=16, specs=specs_3)
        train_data = {k: (v[0][:10], v[1][:10]) for k, v in full_data.items()}
        eval_data = {k: (v[0][10:], v[1][10:]) for k, v in full_data.items()}

        hub = UniversalKVHub(k_hub=256, n_groups=4, hidden=128)
        hub.fit_ridge_spokes(train_data, ridge_lam=1e-2)
        hub.train_spokes_biorth(train_data, steps=10, lr=1e-2, key_weight=2.0, rank=8)

        with torch.no_grad():
            # Cross-family translation: fam_a -> fam_c on held-out split
            pk, pv = hub.translate("fam_a", "fam_c", eval_data["fam_a"])
            cos = _kv_cosine(pk, pv, *eval_data["fam_c"])
            cos_across_seeds.append(cos)
            assert cos >= 0.85, f"seed {seed} held-out cross-family cosine {cos:.4f} < 0.85"

    spread = max(cos_across_seeds) - min(cos_across_seeds)
    assert spread < 0.05, f"seed spread {spread:.4f} >= 0.05"

    # O(1) 4th-family onboarding (L=6, d=80) leaves existing 3 families 100% unchanged
    specs_4 = {**specs_3, "fam_d": (6, 80)}
    full_4 = _make_shared_kv_dataset(seed=300, n_batch=14, n_tok=16, specs=specs_4)
    train_3 = {k: (full_4[k][0][:10], full_4[k][1][:10]) for k in specs_3}
    eval_4 = {k: (full_4[k][0][10:], full_4[k][1][10:]) for k in specs_4}

    hub4 = UniversalKVHub(k_hub=256, n_groups=4, hidden=128)
    info = hub4.fit_ridge_spokes(train_3, ridge_lam=1e-2)

    with torch.no_grad():
        before_outputs = {
            mid: hub4.translate(mid, "fam_c", eval_4[mid]) for mid in specs_3
        }

    r2_d = hub4.fit_new_model_spoke(
        "fam_d",
        (full_4["fam_d"][0][:10], full_4["fam_d"][1][:10]),
        hub_latents=info["hub_latents"],
    )
    assert r2_d > 0.70

    with torch.no_grad():
        for mid in specs_3:
            ak, av = hub4.translate(mid, "fam_c", eval_4[mid])
            bk, bv = before_outputs[mid]
            assert float((ak - bk).abs().max().item()) == 0.0
            assert float((av - bv).abs().max().item()) == 0.0
        pk_d, pv_d = hub4.translate("fam_d", "fam_b", eval_4["fam_d"])
        cos_d = _kv_cosine(pk_d, pv_d, *eval_4["fam_b"])
        assert cos_d >= 0.85, f"4th family cross-family cosine {cos_d:.4f} < 0.85"


# ---------------------------------------------------------------------------
# Gate 3: Continual Adaptation & Dual Anytime Gate
# ---------------------------------------------------------------------------

def test_continual_adapt_dual_anytime_gate():
    torch.manual_seed(7)
    specs = {"fam_a": (4, 64), "fam_b": (6, 96)}
    # Task A data lives in a low-rank subspace (dim 12) of the 48-dim factor space
    gen = torch.Generator().manual_seed(7)
    proj_ka = torch.randn(4, 48, 64, generator=gen) / (48 ** 0.5)
    proj_va = torch.randn(4, 48, 64, generator=gen) / (48 ** 0.5)
    proj_kb = torch.randn(6, 48, 96, generator=gen) / (48 ** 0.5)
    proj_vb = torch.randn(6, 48, 96, generator=gen) / (48 ** 0.5)

    # General calibration anchors span the full 48-dim factor space
    z_calib = torch.randn(10, 16, 48, generator=gen)
    calib_a = (torch.einsum("btf,lfd->bltd", z_calib, proj_ka), torch.einsum("btf,lfd->bltd", z_calib, proj_va))
    calib_b = (torch.einsum("btf,lfd->bltd", z_calib, proj_kb), torch.einsum("btf,lfd->bltd", z_calib, proj_vb))

    # Task A anchors span first 12 factor dims
    z_a = torch.zeros(6, 16, 48)
    z_a[:, :, :12] = torch.randn(6, 16, 12, generator=gen)
    task_a_a = (torch.einsum("btf,lfd->bltd", z_a, proj_ka), torch.einsum("btf,lfd->bltd", z_a, proj_va))

    hub = UniversalKVHub(k_hub=256, n_groups=4, hidden=128)
    hub.fit_ridge_spokes({"fam_a": calib_a, "fam_b": calib_b}, ridge_lam=1e-2)

    # Task B data lives in orthogonal factor dims [16:48] with a new domain projection
    z_b = torch.zeros(6, 16, 48)
    z_b[:, :, 16:] = torch.randn(6, 16, 32, generator=gen) * 1.5
    proj_kb_dom = torch.randn(4, 48, 64, generator=gen) / (48 ** 0.5)
    proj_vb_dom = torch.randn(4, 48, 64, generator=gen) / (48 ** 0.5)
    task_b_a = (
        torch.einsum("btf,lfd->bltd", z_b, proj_kb_dom),
        torch.einsum("btf,lfd->bltd", z_b, proj_vb_dom),
    )

    gate = DualAnytimeGate(max_replay_kl=0.02, min_plasticity_ratio=0.85, max_orth_leak=1e-5)

    # 1. Unconstrained adaptation drifts on Task A -> REJECT_DRIFT
    hub_unconstrained = copy.deepcopy(hub)
    rec_unc = continual_adapt_spoke(
        hub_unconstrained, "fam_a", task_a_a, task_b_a, mode="unconstrained", steps=30, lr=5e-2, gate=gate
    )
    assert not rec_unc.promoted and rec_unc.verdict == "REJECT_DRIFT", f"got {rec_unc}"

    # 2. Saturated-Q (k_rep = 95% of d_group) starves Task B -> REJECT_PLASTICITY_STARVED
    hub_sat = copy.deepcopy(hub)
    rec_sat = continual_adapt_spoke(
        hub_sat, "fam_a", task_a_a, task_b_a, mode="saturated_q", steps=30, lr=5e-2,
        gate=gate, unconstrained_task_b_gain=rec_unc.task_b_gain,
    )
    assert not rec_sat.promoted and rec_sat.verdict == "REJECT_PLASTICITY_STARVED", f"got {rec_sat}"

    # 3. NullSpace-Echelon (k_rep ~ 0.25 * d_group) -> KEEP, leak < 1e-6, kl <= 0.02, plasticity >= 0.85
    hub_ns = copy.deepcopy(hub)
    rec_ns = continual_adapt_spoke(
        hub_ns, "fam_a", task_a_a, task_b_a, mode="nullspace", steps=30, lr=5e-2,
        gate=gate, unconstrained_task_b_gain=rec_unc.task_b_gain,
    )
    assert rec_ns.promoted and rec_ns.verdict == "KEEP", f"got {rec_ns}"
    assert rec_ns.max_orth_leak < 1e-6
    assert rec_ns.replay_kl <= 0.02
    assert rec_ns.plasticity_ratio >= 0.85
    assert rec_ns.skipped_nonfinite == 0

    # 4. Expandable Orthogonal Residual Bank (+delta_r=64 at k_hub=512) -> KEEP even under affine Task-B shift
    hub_512 = UniversalKVHub(k_hub=512, n_groups=4, hidden=128)
    hub_512.fit_ridge_spokes({"fam_a": calib_a, "fam_b": calib_b}, ridge_lam=1e-2)
    task_b_shifted = (task_b_a[0] + 0.35, task_b_a[1] - 0.25)
    rec_exp = continual_adapt_spoke(
        hub_512, "fam_a", task_a_a, task_b_shifted,
        mode="expandable_nullspace", delta_r=64, steps=20, lr=3e-2, gate=gate,
    )
    assert rec_exp.promoted and rec_exp.verdict == "KEEP", f"got {rec_exp}"
    assert rec_exp.max_orth_leak < 1e-6
    assert rec_exp.replay_kl <= 0.02
    assert rec_exp.plasticity_ratio >= 0.85
    assert rec_exp.skipped_nonfinite == 0


# ---------------------------------------------------------------------------
# Gate 4: Closed-Model Transceiver Sidecar & Security Guards
# ---------------------------------------------------------------------------

def test_transceiver_sidecar_pkv1_wire_and_security():
    torch.manual_seed(11)
    specs = {"planner": (4, 64), "worker_1": (6, 96), "worker_2": (8, 128)}
    train_data = _make_shared_kv_dataset(seed=50, n_batch=8, n_tok=16, specs=specs)
    hub = UniversalKVHub(k_hub=256, n_groups=4, hidden=128)
    hub.fit_ridge_spokes(train_data, ridge_lam=1e-2)

    sidecar = ContinualTransceiverSidecar(hub, max_token_norm=80.0)
    planner_kv = (train_data["planner"][0][:1], train_data["planner"][1][:1])
    pkt, z_true = sidecar.encode_planner_intent("planner", planner_kv)

    # Wire roundtrip
    wire_blob = pkt.to_bytes()
    pkt2 = HubKVPacket.from_bytes(wire_blob)
    assert pkt2.magic == b"PKV1"
    assert pkt2.n_tokens == 16 and pkt2.k_hub == 256

    # Compression > 3.5x vs FP32 KV
    savings = sidecar.measure_fleet_savings(pkt2, ["worker_1", "worker_2"])
    assert savings["compression_ratio_vs_single_fp32"] > 3.5

    # Honest anchor challenge passes (cos > 0.95)
    assert sidecar.verify_anchor_challenge(pkt2, z_true, min_cosine=0.95)

    # Heterogeneous workers decode directly without prompt re-prefill
    w1_k, w1_v = sidecar.decode_for_worker("worker_1", pkt2)
    w2_k, w2_v = sidecar.decode_for_worker("worker_2", pkt2)
    assert w1_k.shape == (1, 6, 16, 96) and w1_v.shape == (1, 6, 16, 96)
    assert w2_k.shape == (1, 8, 16, 128) and w2_v.shape == (1, 8, 16, 128)
    assert _kv_cosine(w2_k, w2_v, train_data["worker_2"][0][:1], train_data["worker_2"][1][:1]) >= 0.85

    # Lying / forged payload rejected (cos < 0.3)
    forged_reveal = -z_true + 0.1 * torch.randn_like(z_true)
    assert not sidecar.verify_anchor_challenge(pkt2, forged_reveal, min_cosine=0.85)

    # Oversized norm injection blocked by receiver guard
    bad_pkt = copy.deepcopy(pkt2)
    bad_pkt.scales = [s * 100.0 for s in bad_pkt.scales]
    with pytest.raises(ValueError, match="oversized token norm"):
        sidecar.decode_for_worker("worker_1", bad_pkt)

    # Signed PKV1 room broadcast + worker pull/decode round-trip (matches Rust `latent::parse_pkv1`)
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    priv = Ed25519PrivateKey.from_private_bytes(bytes([7]) * 32)
    pub_hex = priv.public_key().public_bytes(
        serialization.Encoding.Raw,
        serialization.PublicFormat.Raw,
    ).hex()

    class _MockRoomMember:
        def __init__(self) -> None:
            self.mailbox: list[bytes] = []

        def send(self, envelope: bytes) -> int:
            self.mailbox.append(envelope)
            return len(self.mailbox)

        def pull(self, hub_id: str, since: int = 0) -> tuple[list[dict], int]:
            assert hub_id == hub.hub_id_hash
            items = [
                {"seq": idx + 1, "from": pub_hex, "envelope": raw, "reveal": None}
                for idx, raw in enumerate(self.mailbox)
                if idx + 1 > since
            ]
            return items, len(self.mailbox)

    room_member = _MockRoomMember()
    seq, signed_pkt, _ = sidecar.broadcast_to_room(room_member, priv, "planner", planner_kv)
    assert seq == 1 and signed_pkt.signer == pub_hex
    decoded_items, next_cur = sidecar.pull_and_decode_from_room(
        room_member,
        "worker_2",
        since=0,
        trusted_signers={pub_hex},
    )
    assert next_cur == 1 and len(decoded_items) == 1
    room_k, room_v = decoded_items[0][2]
    assert torch.allclose(room_k, w2_k) and torch.allclose(room_v, w2_v)
    with pytest.raises(ValueError, match="trusted_signers"):
        sidecar.pull_and_decode_from_room(room_member, "worker_2", since=0, trusted_signers={"00" * 32})


def test_depth_grouped_biorth_echelon_non_divisible_layers_and_pkv1():
    """Verify 8 depth bands x separate (K, V) sub-hubs across L=24, 30, 32, 64."""
    torch.manual_seed(17)
    specs_3 = {"q25_05b": (24, 8), "llama_8b": (32, 16), "q25_32b": (64, 16)}
    specs_4 = {**specs_3, "smol_135m": (30, 12)}
    full_4 = _make_shared_kv_dataset(seed=77, n_batch=16, n_tok=12, latent_dim=24, specs=specs_4)
    train_3 = {k: (full_4[k][0][:12], full_4[k][1][:12]) for k in specs_3}
    eval_4 = {k: (full_4[k][0][12:], full_4[k][1][12:]) for k in specs_4}

    hub = UniversalKVHub(
        n_depth_bands=8,
        k_per_band=48,  # 384 total k_hub across 8 bands (24 per K/V sub-block)
        separate_kv_bands=True,
        variance_restore_max_gain=1.35,
        hidden=32,
        hub_id="depth-grouped-test",
    )
    info = hub.fit_ridge_spokes(train_3, ridge_lam=1e-2)
    biorth = hub.train_spokes_biorth(train_3, steps=4, lr=1e-2, key_weight=2.0, rank=8, batch_size=6)
    assert biorth["skipped_nonfinite"] == 0

    with torch.no_grad():
        before_32b = hub.translate("llama_8b", "q25_32b", eval_4["llama_8b"])
        cos_8_32 = _kv_cosine(before_32b[0], before_32b[1], *eval_4["q25_32b"])
        assert cos_8_32 >= 0.85, f"8B->32B cosine {cos_8_32:.4f} < 0.85"

    # O(1) 4th-model onboarding with L=30 (non-divisible by 8) leaves existing spokes 0.0 drift
    r2_smol = hub.fit_new_model_spoke(
        "smol_135m",
        (full_4["smol_135m"][0][:12], full_4["smol_135m"][1][:12]),
        hub_latents=info["hub_latents"],
    )
    assert r2_smol > 0.70
    with torch.no_grad():
        after_32b = hub.translate("llama_8b", "q25_32b", eval_4["llama_8b"])
        assert float((after_32b[0] - before_32b[0]).abs().max().item()) == 0.0
        assert float((after_32b[1] - before_32b[1]).abs().max().item()) == 0.0
        pk_smol, pv_smol = hub.translate("smol_135m", "q25_32b", eval_4["smol_135m"])
        assert _kv_cosine(pk_smol, pv_smol, *eval_4["q25_32b"]) >= 0.85

    # PKV1 wire round-trip
    sidecar = ContinualTransceiverSidecar(hub, max_token_norm=200.0)
    pkt, z_rev = sidecar.encode_planner_intent("q25_05b", (eval_4["q25_05b"][0][:1], eval_4["q25_05b"][1][:1]))
    pkt_rx = HubKVPacket.from_bytes(pkt.to_bytes())
    assert pkt_rx.k_hub == 384
    assert sidecar.verify_anchor_challenge(pkt_rx, z_rev)
    dk, dv = sidecar.decode_for_worker("q25_32b", pkt_rx)
    assert dk.shape == (1, 64, 12, 16) and dv.shape == (1, 64, 12, 16)

    # Expandable NullSpace-Echelon (+delta_r=20 per sub-block) continual adaptation
    gate = DualAnytimeGate(max_replay_kl=0.02, min_plasticity_ratio=0.85, max_orth_leak=1e-5)
    task_a = (train_3["q25_32b"][0][:4], train_3["q25_32b"][1][:4])
    task_b = (eval_4["q25_32b"][0] + 0.35, eval_4["q25_32b"][1] - 0.25)
    rec = continual_adapt_spoke(
        hub, "q25_32b", task_a, task_b,
        mode="expandable_nullspace", delta_r=20, steps=25, lr=3e-2, rank=8, gate=gate,
    )
    assert rec.promoted and rec.verdict == "KEEP", f"got {rec}"
    assert rec.max_orth_leak < 1e-5
    assert rec.replay_kl <= 0.02
    assert rec.plasticity_ratio >= 0.85
    assert rec.skipped_nonfinite == 0


def test_continual_adapt_spoke_atomic_rollback_on_reject():
    """Rejected continual updates must leave decoder weights bit-for-bit identical (0.0 drift)."""
    torch.manual_seed(29)
    specs = {"m_a": (4, 32), "m_b": (4, 32)}
    full = _make_shared_kv_dataset(seed=91, n_batch=12, n_tok=8, latent_dim=16, specs=specs)
    train = {k: (full[k][0][:8], full[k][1][:8]) for k in specs}
    hub = UniversalKVHub(n_depth_bands=2, k_per_band=32, separate_kv_bands=True, hidden=32)
    hub.fit_ridge_spokes(train, ridge_lam=1e-2)

    task_a = (full["m_b"][0][:4], full["m_b"][1][:4])
    poisoned_b = (torch.randn_like(full["m_b"][0][8:]) * 25.0, torch.randn_like(full["m_b"][1][8:]) * 25.0)
    strict_gate = DualAnytimeGate(max_replay_kl=0.02, min_plasticity_ratio=0.99, max_orth_leak=1e-5)

    for mode in ("expandable_nullspace", "nullspace"):
        before_sd = {k: v.detach().clone() for k, v in hub.decoders["m_b"].state_dict().items()}
        rec = continual_adapt_spoke(
            hub,
            "m_b",
            task_a,
            poisoned_b,
            mode=mode,
            delta_r=8,
            steps=6,
            lr=3e-2,
            rank=4,
            gate=strict_gate,
            unconstrained_task_b_gain=1e6,
        )
        assert not rec.promoted
        after_sd = hub.decoders["m_b"].state_dict()
        assert set(before_sd.keys()) == set(after_sd.keys())
        max_drift = max(float((after_sd[k] - before_sd[k]).abs().max().item()) for k in before_sd)
        assert max_drift == 0.0, f"mode={mode} left residual weight drift {max_drift}"
