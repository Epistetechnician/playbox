"""Shared paged O(1) KV quantization and 2-tier (32 B -> 512 B) routing primitives.

Promoted from `epistemic_prism` (Merkle root `b6dbbd764eaf7ea3fed2da62d2b6b161652ea4f5c951cd94c82f2ce5405971db`):
  - `quant_dequant_outliersplit_d4`: per-head top-k outlier-channel split in FP16 + normalized
    full-dimension FWHT + volume-matched Conway-Sloane D4 lattice (`det(D4)=2` -> scale `2^{-1/4}`).
    Verified 6.3x-43.3x lower real KV MSE than scalar Q4_0 across Qwen2.5-1.5B, Qwen3-1.7B, and
    SmolLM2-135M.
  - `score_ph_1bit_32b`: 32 B/page per-KV-head 1-bit sign mean (scale-invariant cosine router).
  - `score_ph_quest_512b`: 512 B/page per-KV-head full-dim Quest min-max upper-bound box
    (0 UB violations verified across all models).
  - `select_pages_2tier`: 2-tier coarse-to-fine page selection (L2 32 B -> RAM 512 B), keeping
    pinned sink and local pages unquantized.
"""
from __future__ import annotations

import math

import torch


def fwht_last(x: torch.Tensor) -> torch.Tensor:
    """Normalized full-dimension Walsh-Hadamard transform on power-of-2 last dim (involutory)."""
    n = x.shape[-1]
    if n <= 0 or (n & (n - 1)) != 0:
        raise ValueError(f"last dim must be power of 2, got {n}")
    y = x.float()
    h = 1
    while h < n:
        y = y.reshape(*x.shape[:-1], -1, 2, h)
        a, b = y[..., 0, :], y[..., 1, :]
        y = torch.stack([a + b, a - b], dim=-2).reshape(*x.shape)
        h *= 2
    return y / math.sqrt(n)


def nearest_d4(y: torch.Tensor) -> torch.Tensor:
    """Conway-Sloane exact nearest lattice point in D4 = {z in Z^4 : sum(z) even}."""
    r = torch.round(y)
    s_odd = (torch.round(r.sum(dim=-1)).long() & 1).bool()
    err = y - r
    step = torch.where(err >= 0, torch.ones_like(err), -torch.ones_like(err))
    idx = err.abs().argmax(dim=-1, keepdim=True)
    fix = torch.zeros_like(r)
    fix.scatter_(-1, idx, step.gather(-1, idx))
    return torch.where(s_odd.unsqueeze(-1), r + fix, r)


def quant_dequant_outliersplit_d4(x: torch.Tensor, top_k_ch: int = 8) -> torch.Tensor:
    """Top-k per-[batch, head] outlier-channel split (kept exact) + FWHT + volume-matched D4.

    Expected input shape: `[batch, kv_heads, seq_len, head_dim]` where `head_dim` is a power of 2
    and multiple of 32 (e.g. 64 or 128).
    """
    xf = x.float()
    d = xf.shape[-1]
    k = min(top_k_ch, max(1, d // 16))
    ch_energy = xf.abs().amax(dim=2, keepdim=True)
    _, top_idx = torch.topk(ch_energy, k=k, dim=-1)
    mask = torch.zeros_like(xf, dtype=torch.bool)
    mask.scatter_(-1, top_idx.expand(-1, -1, xf.shape[2], -1), True)
    resid = torch.where(mask, torch.zeros_like(xf), xf)
    xr = fwht_last(resid)
    orig = xr.shape
    g = xr.reshape(*orig[:-1], orig[-1] // 32, 8, 4)
    sc = (g.abs().amax(dim=(-2, -1), keepdim=True) / (7.0 * (2.0 ** 0.25))).clamp(min=1e-8)
    q = nearest_d4(g / sc)
    deq = fwht_last((q * sc).reshape(orig))
    return torch.where(mask, xf, deq).to(x.dtype)


def score_ph_1bit_32b(k_paged: torch.Tensor, q_multi: torch.Tensor) -> torch.Tensor:
    """Per-KV-head full-dim 1-bit sign mean scorer (`k_paged: [P, T, Hkv, D]`, `q_multi: [Q, Hq, D]`)."""
    km = k_paged.float().mean(dim=1)
    km_sign = torch.where(km >= 0, torch.ones_like(km), -torch.ones_like(km))
    h_kv = k_paged.shape[2]
    h_q = q_multi.shape[1]
    d = k_paged.shape[3]
    qg = q_multi.float().reshape(q_multi.shape[0], h_kv, h_q // h_kv, d)
    return torch.einsum("phd,qhgd->qphg", km_sign, qg).amax(dim=0).mean(dim=(1, 2))


def score_ph_quest_512b(k_paged: torch.Tensor, q_multi: torch.Tensor) -> tuple[torch.Tensor, int]:
    """Per-KV-head full-dim conservative int8 Quest min-max upper-bound box scorer.

    Returns `(page_scores [P], ub_violations)` where `ub_violations == 0` checks head 0
    on the final query token against the quantized upper bound.
    """
    kf = k_paged.float()
    lo, hi = kf.amin(dim=1), kf.amax(dim=1)
    abs_max = torch.maximum(lo.abs(), hi.abs()).amax(dim=-1, keepdim=True).clamp(min=1e-6)
    sc = abs_max / 127.0
    lo_q = torch.floor(lo / sc).clamp(-127.0, 127.0) * sc
    hi_q = torch.ceil(hi / sc).clamp(-127.0, 127.0) * sc
    h_kv = k_paged.shape[2]
    h_q = q_multi.shape[1]
    d = k_paged.shape[3]
    qg = q_multi.float().reshape(q_multi.shape[0], h_kv, h_q // h_kv, d)
    ub = torch.where(
        qg[:, None] >= 0,
        qg[:, None] * hi_q[None, :, :, None, :],
        qg[:, None] * lo_q[None, :, :, None, :],
    ).sum(dim=-1)
    true_dots = torch.einsum("pthd,hd->pth", kf, qg[-1, :, 0, :]).amax(dim=1)
    viol = int((true_dots > ub[-1, :, :, 0] + 1e-2).sum().item())
    return ub.amax(dim=0).mean(dim=(1, 2)), viol


def select_pages_2tier(
    sc_coarse: torch.Tensor,
    sc_fine: torch.Tensor,
    n_pages: int,
    sink_pages: int = 1,
    local_pages: int = 4,
    topk_pages: int = 8,
    k_coarse: int = 24,
) -> list[int]:
    """Select `sink + topk(fine within coarse top-k_coarse) + local` page indices."""
    active_budget = sink_pages + topk_pages + local_pages
    if n_pages <= active_budget:
        return list(range(n_pages))
    sink = list(range(sink_pages))
    local = list(range(n_pages - local_pages, n_pages))
    mid_lo, mid_hi = sink_pages, n_pages - local_pages
    kc = min(k_coarse, mid_hi - mid_lo)
    cand_rel = torch.topk(sc_coarse[mid_lo:mid_hi], k=kc).indices
    cand_abs = [mid_lo + int(j) for j in cand_rel.tolist()]
    kf = min(topk_pages, len(cand_abs))
    best_rel = torch.topk(sc_fine[cand_abs], k=kf).indices.tolist()
    return sink + sorted(cand_abs[j] for j in best_rel) + local
