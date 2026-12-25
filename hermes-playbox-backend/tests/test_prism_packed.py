"""Unit tests for true bit-packed D4 KV codec and uint64 XNOR sub-page Tier-1 index."""
from __future__ import annotations

import torch

from playbox_atlas.prism_packed import (
    _unpack_signed_int4,
    pack_outliersplit_d4,
    pack_subpage_sign,
    score_packed_subpage_sign,
    unpack_outliersplit_d4,
)


def test_packed_d4_exact_nbytes_parity_and_outlier_mse():
    g = torch.Generator().manual_seed(42)
    x = torch.randn(1, 4, 256, 128, generator=g, dtype=torch.bfloat16)
    # Inject 12 massive outlier channels (9-12 spilled past legacy top_k_ch=8)
    x[..., :12] *= 80.0

    p16 = pack_outliersplit_d4(x, top_k_ch=16)
    p8 = pack_outliersplit_d4(x, top_k_ch=8)

    # Actual tensor bytes strictly smaller than dense fp16/bf16 (104 B vs 256 B/tok -> ~2.46x)
    assert p16.compression_ratio > 2.4
    assert p16.nbytes < p16.dense_fp16_bytes * 0.42
    assert p16.q_packed.dtype == torch.uint8
    assert p16.outlier_vals.dtype == torch.float16

    # Every unpacked 4-tuple strictly preserves D4 even parity sum(z) % 2 == 0 and range [-7, 7]
    q_unp = _unpack_signed_int4(p16.q_packed)
    assert int(q_unp.min().item()) >= -7 and int(q_unp.max().item()) <= 7
    assert int((q_unp.reshape(-1, 4).sum(dim=-1).long() & 1).sum().item()) == 0

    r16 = unpack_outliersplit_d4(p16)
    r8 = unpack_outliersplit_d4(p8)
    assert r16.shape == x.shape and r16.dtype == x.dtype
    mse16 = float(((x.float() - r16.float()) ** 2).mean().item())
    mse8 = float(((x.float() - r8.float()) ** 2).mean().item())
    assert mse16 < mse8 * 0.01


def test_packed_subpage_sign_exact_512b_c11_and_numpy_parity():
    g = torch.Generator().manual_seed(99)
    p, t, h_kv, h_q, d, q_len = 64, 64, 4, 28, 128, 12
    kp = torch.randn(p, t, h_kv, d, generator=g) * 0.1
    needle = torch.randn(h_kv, d, generator=g)
    needle = needle / needle.norm(dim=-1, keepdim=True)
    kp[37, 24:32] = needle * 6.0

    idx = pack_subpage_sign(kp, n_sub=8)
    # Exact 512 bytes/page on Qwen2.5-7B geometry (8 subpages * 4 Hkv * 16 B)
    assert idx.bytes_per_page == 512
    assert idx.nbytes == p * 512

    qp = torch.randn(q_len, h_q, d, generator=g) * 0.1
    qp[5] = needle.repeat_interleave(h_q // h_kv, dim=0)

    s_np = score_packed_subpage_sign(idx, qp, use_c_ext=False)
    s_c = score_packed_subpage_sign(idx, qp, use_c_ext=True)
    assert s_np.shape == (p,) and s_c.shape == (p,)
    assert torch.allclose(s_np, s_c, atol=1e-4)
    assert int(s_c.argmax().item()) == 37

    # Exact parity against float sign dot product formula
    km = kp.view(p, 8, 8, h_kv, d).mean(dim=2)
    ks = torch.where(km >= 0, 1.0, -1.0)
    qs = torch.where(qp >= 0, 1.0, -1.0)
    ref = torch.einsum("pshd,qhgd->pqshg", ks, qs.reshape(q_len, h_kv, h_q // h_kv, d))
    ref_sc = ref.amax(dim=(1, 2)).mean(dim=(1, 2))
    assert torch.allclose(s_np, ref_sc, atol=1e-4)


def test_packed_d4_matches_quant_dequant_mode_and_parametric_signature():
    import inspect

    from playbox_atlas.parametric import ParametricAtlasKVEngine

    src = inspect.getsource(ParametricAtlasKVEngine.assemble_dynamic_cache)
    assert "prism_d4_packed" in src
    g = torch.Generator().manual_seed(7)
    x = torch.randn(1, 2, 128, 128, generator=g, dtype=torch.float16)
    x[..., :4] *= 50.0
    rec = unpack_outliersplit_d4(pack_outliersplit_d4(x, top_k_ch=16))
    assert torch.allclose(x[..., :4], rec[..., :4], atol=0.1)
    assert float(((x.float() - rec.float()) ** 2).mean().item()) < 0.05
