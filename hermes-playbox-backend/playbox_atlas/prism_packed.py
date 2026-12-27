"""True bit-packed D4 KV cache codec and uint64 XNOR sub-page Tier-1 index for `playbox_atlas`."""
from __future__ import annotations

from dataclasses import dataclass

import numpy as np
import torch

from .prism_kv import fwht_last


def _nearest_d4_int8_clamped(y: torch.Tensor) -> torch.Tensor:
    """Conway-Sloane D4 nearest-point quantizer clamped to `[-7, 7]` while preserving even parity."""
    r = torch.round(y).clamp(-7.0, 7.0)
    s_odd = (torch.round(r.sum(dim=-1)).long() & 1).bool()
    err = y - r
    step = torch.where(err >= 0, torch.ones_like(err), -torch.ones_like(err))
    step = torch.where((r >= 7.0) & (step > 0), -torch.ones_like(step), step)
    step = torch.where((r <= -7.0) & (step < 0), torch.ones_like(step), step)
    idx = err.abs().argmax(dim=-1, keepdim=True)
    fix = torch.zeros_like(r)
    fix.scatter_(-1, idx, step.gather(-1, idx))
    return torch.where(s_odd.unsqueeze(-1), r + fix, r).to(torch.int8)


def _pack_signed_int4(q: torch.Tensor) -> torch.Tensor:
    """Pack signed int8 tensor in `[-7, 7]` (`[..., D]`, even `D`) into `uint8 [..., D // 2]`."""
    u = (q.to(torch.int16) + 8).to(torch.uint8)
    lo = u[..., 0::2] & 0x0F
    hi = (u[..., 1::2] & 0x0F) << 4
    return (lo | hi).contiguous()


def _unpack_signed_int4(packed: torch.Tensor) -> torch.Tensor:
    """Unpack `uint8 [..., D // 2]` into signed int8 tensor in `[-8, 7]` (`[..., D]`)."""
    lo = (packed & 0x0F).to(torch.int8) - 8
    hi = ((packed >> 4) & 0x0F).to(torch.int8) - 8
    return torch.stack((lo, hi), dim=-1).reshape(*packed.shape[:-1], packed.shape[-1] * 2)


@dataclass
class PackedPrismD4KV:
    """Bit-packed `outliersplit_d4` KV tensor with exact byte accounting."""

    outlier_idx: torch.Tensor
    outlier_vals: torch.Tensor
    scales: torch.Tensor
    q_packed: torch.Tensor
    head_dim: int
    orig_dtype: torch.dtype

    @property
    def shape(self) -> tuple[int, int, int, int]:
        b, h, seq_len, _ = self.q_packed.shape
        return (b, h, seq_len, self.head_dim)

    @property
    def nbytes(self) -> int:
        return sum(
            t.numel() * t.element_size()
            for t in (self.outlier_idx, self.outlier_vals, self.scales, self.q_packed)
        )

    @property
    def dense_fp16_bytes(self) -> int:
        b, h, seq_len, d = self.shape
        return b * h * seq_len * d * 2

    @property
    def compression_ratio(self) -> float:
        return self.dense_fp16_bytes / max(self.nbytes, 1)

    def to(self, device: torch.device | str) -> PackedPrismD4KV:
        return PackedPrismD4KV(
            outlier_idx=self.outlier_idx.to(device),
            outlier_vals=self.outlier_vals.to(device),
            scales=self.scales.to(device),
            q_packed=self.q_packed.to(device),
            head_dim=self.head_dim,
            orig_dtype=self.orig_dtype,
        )


def pack_outliersplit_d4(x: torch.Tensor, top_k_ch: int = 16) -> PackedPrismD4KV:
    """Pack `[B, Hkv, L, D]` KV tensor into true bit-packed `PackedPrismD4KV`."""
    if x.ndim != 4:
        raise ValueError(f"expected 4D [B, Hkv, L, D], got {tuple(x.shape)}")
    _b, _h, seq_len, d = x.shape
    if d <= 0 or (d & (d - 1)) != 0 or d % 32 != 0:
        raise ValueError(f"head_dim must be power of 2 and multiple of 32, got {d}")
    xf = x.float()
    k = min(top_k_ch, max(1, d // 8))
    ch_energy = xf.abs().amax(dim=2, keepdim=True)
    _, top_idx = torch.topk(ch_energy, k=k, dim=-1)
    top_idx_exp = top_idx.expand(-1, -1, seq_len, -1)
    outlier_vals = xf.gather(-1, top_idx_exp).to(torch.float16).contiguous()

    mask = torch.zeros_like(xf, dtype=torch.bool)
    mask.scatter_(-1, top_idx_exp, True)
    resid = torch.where(mask, torch.zeros_like(xf), xf)
    xr = fwht_last(resid)
    g = xr.reshape(*xr.shape[:-1], d // 32, 8, 4)
    sc = (g.abs().amax(dim=(-2, -1), keepdim=True) / (7.0 * (2.0 ** 0.25))).clamp(min=1e-8)
    q = _nearest_d4_int8_clamped(g / sc).reshape(*xr.shape)
    return PackedPrismD4KV(
        outlier_idx=top_idx.squeeze(2).to(torch.uint8).contiguous(),
        outlier_vals=outlier_vals,
        scales=sc.squeeze(-1).squeeze(-1).to(torch.float16).contiguous(),
        q_packed=_pack_signed_int4(q),
        head_dim=d,
        orig_dtype=x.dtype,
    )


def unpack_outliersplit_d4(packed: PackedPrismD4KV) -> torch.Tensor:
    """Reconstruct `[B, Hkv, L, D]` from `PackedPrismD4KV` in `orig_dtype`."""
    b, h, seq_len, d = packed.shape
    q = _unpack_signed_int4(packed.q_packed).float()
    sc = packed.scales.float().unsqueeze(-1).unsqueeze(-1)
    xr = (q.reshape(b, h, seq_len, d // 32, 8, 4) * sc).reshape(b, h, seq_len, d)
    deq = fwht_last(xr)
    idx_exp = packed.outlier_idx.long().unsqueeze(2).expand(-1, -1, seq_len, -1)
    out = deq.scatter(-1, idx_exp, packed.outlier_vals.float())
    return out.to(packed.orig_dtype)


def _pack_sign_bits_u64(x: np.ndarray) -> np.ndarray:
    """Pack `[..., D]` float array (`D` multiple of 64) into `uint64 [..., D // 64]` signs (`>= 0`)."""
    d = x.shape[-1]
    if d % 64 != 0:
        raise ValueError(f"last dim must be multiple of 64, got {d}")
    n_words = d // 64
    bits = (x >= 0).astype(np.uint8).reshape(*x.shape[:-1], n_words, 8, 8)
    packed_u8 = np.packbits(bits, axis=-1, bitorder="little").reshape(*x.shape[:-1], n_words, 8)
    return packed_u8.view(np.uint64).squeeze(-1).copy()


@dataclass
class PackedSubpageSignIndex:
    """Bit-packed `uint64` sub-page 1-bit sign Tier-1 routing index."""

    k_bits: np.ndarray
    n_pages: int
    n_sub: int
    h_kv: int
    head_dim: int

    @property
    def nbytes(self) -> int:
        return int(self.k_bits.nbytes)

    @property
    def bytes_per_page(self) -> int:
        return self.nbytes // max(self.n_pages, 1)


def pack_subpage_sign(k_pre_paged: torch.Tensor, n_sub: int = 8) -> PackedSubpageSignIndex:
    """Pack phase-aligned keys `[P, T, Hkv, D]` into `uint64` sub-page sign Tier-1 index."""
    p, t, h_kv, d = k_pre_paged.shape
    if t % n_sub != 0 or d % 64 != 0:
        raise ValueError(f"require T%{n_sub}==0 and D%64==0, got {tuple(k_pre_paged.shape)}")
    km = k_pre_paged.float().view(p, n_sub, t // n_sub, h_kv, d).mean(dim=2).detach().cpu().numpy()
    k_bits = _pack_sign_bits_u64(km)
    return PackedSubpageSignIndex(k_bits=k_bits, n_pages=p, n_sub=n_sub, h_kv=h_kv, head_dim=d)


_POPCOUNT_LUT = np.array([bin(i).count("1") for i in range(256)], dtype=np.uint8)


def score_packed_subpage_sign(
    index: PackedSubpageSignIndex,
    q_pre: torch.Tensor,
) -> torch.Tensor:
    """Score `PackedSubpageSignIndex` via vectorized XNOR + popcount against `q_pre [Q, Hq, D]`."""
    q_len, h_q, d = q_pre.shape
    if d != index.head_dim:
        raise ValueError(f"head_dim mismatch: q={d} vs index={index.head_dim}")
    q_np = q_pre.detach().cpu().float().numpy()
    q_bits = np.ascontiguousarray(_pack_sign_bits_u64(q_np), dtype=np.uint64)
    k_bits = np.ascontiguousarray(index.k_bits, dtype=np.uint64)
    n_words = d // 64
    g = h_q // index.h_kv
    q_g = q_bits.reshape(q_len, index.h_kv, g, n_words)
    scores = np.zeros((index.n_pages,), dtype=np.float32)
    for h in range(index.h_kv):
        kh = k_bits[:, :, h, :]
        qh = q_g[:, h, :, :]
        xor = np.bitwise_xor(kh[:, :, None, None, :], qh[None, None, :, :, :])
        dist = (
            _POPCOUNT_LUT[xor.view(np.uint8)]
            .reshape(index.n_pages, index.n_sub, q_len, g, -1)
            .sum(axis=-1, dtype=np.int32)
        )
        dot = np.int32(d) - 2 * dist
        scores += dot.max(axis=(1, 2)).sum(axis=-1, dtype=np.float32)
    return torch.from_numpy((scores / float(h_q)).astype(np.float32)).to(q_pre.device)
