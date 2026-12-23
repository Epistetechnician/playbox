"""Unit tests for playbox_atlas.prism_kv (zero mocks)."""
from __future__ import annotations

import torch

from playbox_atlas.prism_kv import (
    fwht_last,
    nearest_d4,
    quant_dequant_outliersplit_d4,
    score_ph_1bit_32b,
    score_ph_quest_512b,
    select_pages_2tier,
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
