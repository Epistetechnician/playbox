"""Unit tests for playbox_atlas.prism_kv (zero mocks)."""
from __future__ import annotations

import torch

from playbox_atlas.prism_kv import (
    apply_rope,
    fwht_last,
    nearest_d4,
    quant_dequant_outliersplit_d4,
    robust_z_and_snr,
    score_2tier_preK,
    score_ph_1bit_32b,
    score_ph_cos_int8_256b,
    score_ph_quest_512b,
    score_preK_token_max,
    select_pages_2tier,
    snr_fuse_pages,
    unrotate_rope,
)


def test_fwht_last_involutory_and_d4_even_parity():
    g = torch.Generator().manual_seed(0)
    x = torch.randn(2, 4, 16, 128, generator=g)
    assert torch.allclose(fwht_last(fwht_last(x)), x, atol=1e-4)
    z = nearest_d4(x.reshape(-1, 4))
    assert int((torch.round(z.sum(dim=-1)).long() & 1).sum().item()) == 0


def test_outliersplit_d4_beats_scalar_q4_on_outlier_kv():
    g = torch.Generator().manual_seed(1)
    x = torch.randn(1, 2, 64, 128, generator=g)
    mask = torch.zeros(128)
    mask[:4] = 1.0
    x_out = x * (1.0 + 19.0 * mask)
    mse_prism = float(((x_out - quant_dequant_outliersplit_d4(x_out, top_k_ch=8)) ** 2).mean().item())
    # Group-32 scalar Q4_0 baseline
    xr = x_out.reshape(1, 2, 64, 4, 32)
    sc = (xr.abs().amax(dim=-1, keepdim=True) / 7.0).clamp(min=1e-8)
    q4 = (torch.round(xr / sc).clamp(-7.0, 7.0) * sc).reshape_as(x_out)
    mse_q4 = float(((x_out - q4) ** 2).mean().item())
    assert mse_prism < mse_q4 * 0.1


def test_2tier_router_and_quest512b_zero_ub_violations():
    g = torch.Generator().manual_seed(2)
    k_paged = torch.randn(32, 64, 2, 128, generator=g)
    q_multi = torch.randn(4, 12, 128, generator=g)
    sc_1b = score_ph_1bit_32b(k_paged, q_multi)
    sc_q, viol = score_ph_quest_512b(k_paged, q_multi)
    assert viol == 0
    pages = select_pages_2tier(sc_1b, sc_q, n_pages=32, sink_pages=1, local_pages=4, topk_pages=8, k_coarse=16)
    assert len(pages) == 13
    assert pages[0] == 0
    assert pages[-4:] == [28, 29, 30, 31]


def test_parametric_assemble_dynamic_cache_accepts_prism_d4_quant_mode():
    import inspect

    from playbox_atlas.parametric import ParametricAtlasKVEngine

    sig_asm = inspect.signature(ParametricAtlasKVEngine.assemble_dynamic_cache)
    sig_gen = inspect.signature(ParametricAtlasKVEngine.generate_with_injected_kv)
    assert "quant_mode" in sig_asm.parameters and sig_asm.parameters["quant_mode"].default is None
    assert "quant_mode" in sig_gen.parameters and sig_gen.parameters["quant_mode"].default is None


def test_cos_int8_256b_and_snr_fuse_pages_selects_sharp_needle_layer():
    g = torch.Generator().manual_seed(7)
    n_pages = 32
    k_paged = torch.randn(n_pages, 64, 2, 128, generator=g)
    q_multi = torch.randn(4, 12, 128, generator=g)
    sc_cos = score_ph_cos_int8_256b(k_paged, q_multi)
    assert sc_cos.shape == (n_pages,)
    assert torch.isfinite(sc_cos).all()

    # 3 noisy distractor layers + 1 sharp retrieval layer pointing at page 17
    noise = [torch.randn(n_pages, generator=g) for _ in range(3)]
    sharp = torch.randn(n_pages, generator=g) * 0.2
    sharp[17] = 10.0
    _, snr_noise = robust_z_and_snr(noise[0], n_pages)
    _, snr_sharp = robust_z_and_snr(sharp, n_pages)
    assert snr_sharp > snr_noise * 3.0

    for mode in ("top1", "top2", "softmax"):
        fused = snr_fuse_pages([*noise, sharp], n_pages, mode=mode)
        assert int(fused[1:-4].argmax().item()) + 1 == 17


def test_unrotate_rope_and_2tier_preK_bf16_safe():
    g = torch.Generator().manual_seed(11)
    k = torch.randn(1, 2, 128, 128, generator=g)
    freqs = torch.randn(1, 128, 64, generator=g)
    theta = torch.cat([freqs, freqs], dim=-1)
    cos, sin = torch.cos(theta), torch.sin(theta)
    k_rot = apply_rope(k, cos, sin)
    k_rec = unrotate_rope(k_rot, cos, sin)
    assert float((k - k_rec).abs().max().item()) < 1e-5

    kp = torch.randn(24, 64, 2, 128, generator=g, dtype=torch.bfloat16)
    qp = torch.randn(4, 16, 128, generator=g, dtype=torch.bfloat16)
    coarse = torch.randn(24, generator=g)
    s_full = score_preK_token_max(kp, qp)
    s_2t = score_2tier_preK(coarse, kp, qp, n_pages=24, shortlist_m=8)
    assert s_full.shape == (24,) and s_full.dtype == torch.float32
    assert s_2t.shape == (24,) and torch.isfinite(s_2t).all()


def test_gqa_bmm_matches_einsum_and_metal_kernels():
    import math
    import numpy as np

    from playbox_atlas.prism_accel import (
        fwht128_dot_metal,
        mlx_available,
        score_preK_token_max_chunked,
        score_preK_token_max_metal,
        score_unrotate_cos_metal,
    )

    g = torch.Generator().manual_seed(23)
    kp = torch.randn(32, 64, 4, 128, generator=g, dtype=torch.float32)
    qp = torch.randn(8, 28, 128, generator=g, dtype=torch.float32)

    # Golden naive repeat_interleave + einsum reference
    k_rep = kp.repeat_interleave(28 // 4, dim=2)
    ref = (torch.einsum("pthd,qhd->qpth", k_rep, qp) / math.sqrt(128)).amax(dim=(0, 2)).mean(dim=-1)

    got_bmm = score_preK_token_max(kp, qp)
    got_chunk = score_preK_token_max_chunked(kp, qp, page_chunk=12)
    assert torch.allclose(got_bmm, ref, atol=1e-4)
    assert torch.allclose(got_chunk, ref, atol=1e-4)

    if mlx_available():
        got_mlx = score_preK_token_max_metal(kp, qp)
        assert torch.allclose(got_mlx, ref, atol=5e-2)

        rng = np.random.default_rng(7)
        k_post = rng.standard_normal((2, 128, 128), dtype=np.float32)
        freqs = rng.standard_normal((128, 64), dtype=np.float32)
        theta = np.concatenate([freqs, freqs], axis=-1)
        cos_np = np.cos(theta).astype(np.float32)
        sin_np = np.sin(theta).astype(np.float32)
        q_kv = rng.standard_normal((2, 128), dtype=np.float32)
        got_cos = score_unrotate_cos_metal(k_post, cos_np, sin_np, q_kv, page_size=64)
        k_rot = np.concatenate([-k_post[..., 64:], k_post[..., :64]], axis=-1)
        k_pre = k_post * cos_np[None] - k_rot * sin_np[None]
        km = k_pre.reshape(2, 2, 64, 128).mean(axis=2)
        km = km / np.maximum(np.linalg.norm(km, axis=-1, keepdims=True), 1e-6)
        ref_cos = (km * q_kv[:, None, :]).sum(axis=-1).mean(axis=0)
        assert np.allclose(got_cos, ref_cos, atol=1e-4)

        x_rows = rng.integers(-7, 8, size=(16, 128), dtype=np.int32).astype(np.float32)
        qv = rng.standard_normal((128,), dtype=np.float32)
        got_fw = fwht128_dot_metal(x_rows, qv)
        ref_fw = (fwht_last(torch.from_numpy(x_rows)).numpy() * qv[None, :]).sum(axis=-1)
        assert np.allclose(got_fw, ref_fw, atol=1e-3)


def test_top_k_16_fixes_12_outlier_channel_spill_and_subpage_tier1():
    from playbox_atlas.prism_kv import score_subpage_tier1

    g = torch.Generator().manual_seed(31)
    x = torch.randn(1, 4, 64, 128, generator=g)
    # Simulate 7B K cache: 12 massive outlier channels (channels 9-12 spilled past old cap=8!)
    x[..., :12] *= 100.0
    mse_k8 = float(((x - quant_dequant_outliersplit_d4(x, top_k_ch=8)) ** 2).mean().item())
    mse_k16 = float(((x - quant_dequant_outliersplit_d4(x, top_k_ch=16)) ** 2).mean().item())
    assert mse_k16 < mse_k8 * 0.01

    # Sub-page Tier-1 must catch a sharp 8-token spike hidden inside a 64-token page
    kp = torch.randn(32, 64, 4, 128, generator=g) * 0.1
    needle = torch.randn(4, 128, generator=g)
    needle = needle / needle.norm(dim=-1, keepdim=True)
    kp[19, 16:24] = needle * 5.0
    qp = needle.unsqueeze(0).repeat_interleave(7, dim=1)  # [1, 28, 128]
    for n_sub, bits in ((4, 1), (8, 1), (4, 4), (4, 8)):
        sc = score_subpage_tier1(kp, qp, n_sub=n_sub, bits=bits)
        assert sc.shape == (32,) and torch.isfinite(sc).all()
        assert int(sc.argmax().item()) == 19
