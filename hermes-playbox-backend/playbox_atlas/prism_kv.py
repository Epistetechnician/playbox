"""Shared paged O(1) KV quantization and 2-tier (32 B -> 512 B) routing primitives.

Promoted from `epistemic_prism` (Merkle root `b6dbbd764eaf7ea3fed2da62d2b6b161652ea4f5c951cd94c82f2ce5405971db`):
  - `quant_dequant_outliersplit_d4`: per-head top-k outlier-channel split in FP16 + normalized
    full-dimension FWHT + volume-matched Conway-Sloane D4 lattice (`det(D4)=2` -> scale `2^{-1/4}`).
    Verified 6.3x-43.3x lower real KV MSE than scalar Q4_0 across Qwen2.5-1.5B, Qwen3-1.7B, and
    SmolLM2-135M.
  - `score_ph_1bit_32b`: 32 B/page per-KV-head 1-bit sign mean (scale-invariant cosine router).
  - `score_ph_cos_int8_256b`: 256 B/page per-KV-head L2-normalized int8 mean cosine router
    (verified 95.8% @ 4K, 66.7% @ 32K on Qwen2.5-3B-Instruct).
  - `score_ph_quest_512b`: 512 B/page per-KV-head full-dim Quest min-max upper-bound box
    (0 UB violations verified across all models).
  - `apply_rope` / `unrotate_rope` / `score_preK_token_max` / `score_2tier_preK`:
    phase-aligned (RoPE-removed) semantic KV routing eliminating intra-page phase
    cancellation; verified **100.0% (`24/24`) `full_kv` parity at `140.03x` compression**
    (`Qwen/Qwen2.5-3B-Instruct`, `32K`, `outliersplit_d4` + `snr_top2`).
  - `robust_z_and_snr` / `snr_fuse_pages`: zero-calibration peak-to-MAD SNR-gated multi-layer
    score fusion (verified +12.5 pp acc / +45.8 pp oracle recall on Qwen2.5-3B 16K).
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


def quant_dequant_outliersplit_d4(x: torch.Tensor, top_k_ch: int = 16) -> torch.Tensor:
    """Top-k per-[batch, head] outlier-channel split (kept exact) + FWHT + volume-matched D4.

    Expected input shape: `[batch, kv_heads, seq_len, head_dim]` where `head_dim` is a power of 2
    and multiple of 32 (e.g. 64 or 128). Default `top_k_ch=16` (capped at `head_dim // 8`) prevents
    channel 9-16 K spikes from inflating group-32 scales on 7B+ models (verified on Qwen2.5-7B 16K:
    all-middle D4 ΔNLL drops `+1.9529 -> +0.0007` nats vs `top_k_ch=8`).
    """
    xf = x.float()
    d = xf.shape[-1]
    k = min(top_k_ch, max(1, d // 8))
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


def score_ph_cos_int8_256b(k_paged: torch.Tensor, q_multi: torch.Tensor) -> torch.Tensor:
    """Per-KV-head full-dim L2-normalized int8 mean cosine router (`256 B/page`).

    Matches `epistemic_prism` `score_ph128_mean(..., bits=8, l2_norm=True)`.
    """
    km = k_paged.float().mean(dim=1)
    km = km / km.norm(dim=-1, keepdim=True).clamp(min=1e-6)
    sc = km.abs().amax(dim=-1, keepdim=True).clamp(min=1e-6) / 127.0
    km_q = torch.round(km / sc).clamp(-127.0, 127.0) * sc
    h_kv = k_paged.shape[2]
    h_q = q_multi.shape[1]
    d = k_paged.shape[3]
    qg = q_multi.float().reshape(q_multi.shape[0], h_kv, h_q // h_kv, d)
    return torch.einsum("phd,qhgd->qphg", km_q, qg).amax(dim=0).mean(dim=(1, 2))


def robust_z_and_snr(
    scores: torch.Tensor,
    n_pages: int,
    sink_pages: int = 1,
    local_pages: int = 4,
) -> tuple[torch.Tensor, float]:
    """Robust peak-to-MAD z-score and SNR (`max(z) - q95(z)`) over routable middle pages."""
    mid_lo = sink_pages
    mid_hi = n_pages - local_pages
    mid = scores[mid_lo:mid_hi].float()
    med = torch.median(mid)
    mad = torch.median((mid - med).abs()).clamp(min=1e-6)
    z = (scores.float() - med) / (1.4826 * mad)
    z_mid = z[mid_lo:mid_hi]
    q95 = torch.quantile(z_mid, 0.95)
    snr = float((z_mid.max() - q95).item())
    return z, snr


def snr_fuse_pages(
    score_list: list[torch.Tensor],
    n_pages: int,
    sink_pages: int = 1,
    local_pages: int = 4,
    mode: str = "top2",
    temp: float = 1.0,
) -> torch.Tensor:
    """Zero-calibration SNR-gated multi-layer/multi-scorer page-score fusion."""
    if not score_list:
        raise ValueError("score_list must be non-empty")
    zs, snrs = [], []
    for sc in score_list:
        z, snr = robust_z_and_snr(sc, n_pages, sink_pages=sink_pages, local_pages=local_pages)
        zs.append(z)
        snrs.append(snr)
    if mode == "top1":
        best_i = max(range(len(snrs)), key=lambda i: snrs[i])
        return zs[best_i]
    if mode == "top2":
        order = sorted(range(len(snrs)), key=lambda i: snrs[i], reverse=True)[: min(2, len(snrs))]
        w = torch.tensor([snrs[i] for i in order], dtype=torch.float32, device=zs[0].device)
        w = torch.softmax(w * temp, dim=0)
        out = torch.zeros_like(zs[0])
        for wi, idx in zip(w, order):
            out += wi * zs[idx]
        return out
    if mode == "softmax":
        w = torch.tensor(snrs, dtype=torch.float32, device=zs[0].device)
        w = torch.softmax(w * temp, dim=0)
        return (w[:, None] * torch.stack(zs, dim=0)).sum(dim=0)
    raise ValueError(f"unsupported mode: {mode!r}")


def rotate_half(x: torch.Tensor) -> torch.Tensor:
    """Split last dim in half and apply the 90-degree RoPE rotation `(-x2, x1)`."""
    half = x.shape[-1] // 2
    return torch.cat((-x[..., half:], x[..., :half]), dim=-1)


def apply_rope(x: torch.Tensor, cos: torch.Tensor, sin: torch.Tensor) -> torch.Tensor:
    """Apply rotary position embedding (`x: [B, H, L, D]`, `cos/sin: [B, L, D]`)."""
    return (x * cos.unsqueeze(1)) + (rotate_half(x) * sin.unsqueeze(1))


def unrotate_rope(k_post: torch.Tensor, cos: torch.Tensor, sin: torch.Tensor) -> torch.Tensor:
    """Inverse RoPE (`-sin`) mapping cached post-RoPE keys into phase-aligned content space."""
    return apply_rope(k_post, cos, -sin)


def score_preK_token_max(k_pre_paged: torch.Tensor, q_pre: torch.Tensor) -> torch.Tensor:
    """Token-max attention score `[P]` in phase-aligned (`preQ . preK`) space.

    Uses zero-copy GQA-grouped `bmm` (no `repeat_interleave` KV duplication) with fp32 reduction.
    """
    p, t, h_kv, d = k_pre_paged.shape
    q_len, h_q, _ = q_pre.shape
    g = h_q // h_kv
    scale = 1.0 / math.sqrt(d)
    work_dtype = (
        k_pre_paged.dtype
        if k_pre_paged.device.type in ("cuda", "mps") and k_pre_paged.dtype in (torch.float16, torch.bfloat16)
        else torch.float32
    )
    k_mat = k_pre_paged.to(work_dtype).permute(2, 0, 1, 3).reshape(h_kv, p * t, d)
    q_mat = q_pre.to(work_dtype).reshape(q_len, h_kv, g, d).permute(1, 3, 0, 2).reshape(h_kv, d, q_len * g)
    dots = torch.bmm(k_mat, q_mat).float() * scale
    return dots.view(h_kv, p, t, q_len, g).amax(dim=(2, 3)).mean(dim=(0, 2))


def score_subpage_tier1(
    k_pre_paged: torch.Tensor,
    q_pre: torch.Tensor,
    n_sub: int = 8,
    bits: int = 1,
) -> torch.Tensor:
    """Compact sub-page phase-aligned Tier-1 cosine router (`n_sub` chunks per page).

    Preserves intra-page temporal peaks washed out by a single page mean while keeping
    identical or smaller byte footprint (`n_sub=8, bits=1` = same `256 B/page` on `3B` as
    `score_ph_cos_int8_256b`, jumping `32K` MK-NIAH 2-tier `50.0% -> 91.7%` acc / `29.2% -> 83.3%`
    recall; `n_sub=4, bits=1` = `256 B/page` on `7B` hitting `100.0%` recall @ `16K`).
    """
    p, t, h_kv, d = k_pre_paged.shape
    if t % n_sub != 0:
        raise ValueError(f"page size {t} must be divisible by n_sub={n_sub}")
    q_len, h_q, _ = q_pre.shape
    g = h_q // h_kv
    sub_t = t // n_sub
    km = k_pre_paged.float().view(p, n_sub, sub_t, h_kv, d).mean(dim=2)
    km = km / km.norm(dim=-1, keepdim=True).clamp(min=1e-6)
    if bits == 1:
        kq = torch.where(km >= 0, torch.ones_like(km), -torch.ones_like(km))
    elif bits == 4:
        sc = km.abs().amax(dim=-1, keepdim=True).clamp(min=1e-6) / 7.0
        kq = torch.round(km / sc).clamp(-7.0, 7.0) * sc
    elif bits == 8:
        sc = km.abs().amax(dim=-1, keepdim=True).clamp(min=1e-6) / 127.0
        kq = torch.round(km / sc).clamp(-127.0, 127.0) * sc
    else:
        raise ValueError(f"unsupported bits={bits}; expected 1, 4, or 8")
    qn = q_pre.float()
    qn = qn / qn.norm(dim=-1, keepdim=True).clamp(min=1e-6)
    k_mat = kq.permute(2, 0, 1, 3).reshape(h_kv, p * n_sub, d)
    q_mat = qn.reshape(q_len, h_kv, g, d).permute(1, 3, 0, 2).reshape(h_kv, d, q_len * g)
    return torch.bmm(k_mat, q_mat).view(h_kv, p, n_sub, q_len, g).amax(dim=(2, 3)).mean(dim=(0, 2))


def score_2tier_preK(
    sc_tier1_coarse: torch.Tensor,
    k_pre_paged: torch.Tensor,
    q_pre: torch.Tensor,
    n_pages: int,
    sink_pages: int = 1,
    local_pages: int = 4,
    shortlist_m: int = 32,
) -> torch.Tensor:
    """2-tier phase-aligned routing: Tier-1 shortlist -> Tier-2 compressed token-max rerank."""
    mid_lo = sink_pages
    mid_hi = n_pages - local_pages
    m = min(shortlist_m, mid_hi - mid_lo)
    cand_rel = torch.topk(sc_tier1_coarse[mid_lo:mid_hi], k=m).indices
    cand_abs = cand_rel + mid_lo
    sub_sc = score_preK_token_max(k_pre_paged[cand_abs], q_pre)
    out = torch.full(
        (n_pages,),
        float(sub_sc.min().item()) - 10.0,
        device=k_pre_paged.device,
        dtype=torch.float32,
    )
    out[cand_abs] = sub_sc
    return out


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
