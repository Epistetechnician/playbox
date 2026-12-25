"""True bit-packed D4 KV cache codec & uint64 XNOR sub-page Tier-1 index for `playbox_atlas`.

Clean-room implementation matching `epistemic_prism` Stages 15-16:
  - `PackedPrismD4KV`: bit-packed representation of `outliersplit_d4`:
      * `outlier_idx`: `uint8 [B, Hkv, K]` — exact top-`K` outlier channel indices per head
      * `outlier_vals`: `float16 [B, Hkv, L, K]` — exact unquantized outlier channel values
      * `scales`: `float16 [B, Hkv, L, D // 32]` — per-group-32 FWHT residual scale
      * `q_packed`: `uint8 [B, Hkv, L, D // 2]` — two signed 4-bit D4 coords (`[-7, 7]`) per byte
        with parity-preserving rounding (`sum(z) % 2 == 0` for every 4-tuple).
      * `nbytes` property reports actual live tensor storage bytes (no bf16 simulation).
  - `PackedSubpageSignIndex`: exact `uint64` bit-packed 1-bit sign summary index (`[P, S, Hkv, D // 64]`
    = exact `512 B/page` on `Qwen2.5-7B` with `S=8, Hkv=4, D=128`), scored via XNOR + popcount
    with optional native C11 shared-library acceleration (exact parity with float sign dot product).
"""
from __future__ import annotations

import ctypes
import subprocess
import tempfile
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import torch

from .prism_kv import fwht_last


def _nearest_d4_int8_clamped(y: torch.Tensor) -> torch.Tensor:
    """Conway-Sloane D4 nearest-point quantizer clamped to `[-7, 7]` while preserving even parity."""
    r = torch.round(y).clamp(-7.0, 7.0)
    s_odd = (torch.round(r.sum(dim=-1)).long() & 1).bool()
    err = y - r
    # Move 1 step toward y if within [-7, 7]; otherwise flip sign away from boundary so parity is exact.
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

    outlier_idx: torch.Tensor   # uint8 [B, Hkv, K]
    outlier_vals: torch.Tensor  # float16 [B, Hkv, L, K]
    scales: torch.Tensor        # float16 [B, Hkv, L, D // 32]
    q_packed: torch.Tensor      # uint8 [B, Hkv, L, D // 2]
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
    ch_energy = xf.abs().amax(dim=2, keepdim=True)  # [B, Hkv, 1, D]
    _, top_idx = torch.topk(ch_energy, k=k, dim=-1)  # [B, Hkv, 1, K]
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


def _load_xnor_c_lib() -> ctypes.CDLL | None:
    """Compile optional single-file C11 XNOR+popcount helper once if clang/gcc exists."""
    c_src = r"""
#include <stddef.h>
#include <stdint.h>
void atlas_subpage_xnor_cpu(
    const uint64_t *k_bits, const uint64_t *q_bits, float *out,
    int P, int S, int Hkv, int Hq, int Q, int W, int D
) {
    int G = Hq / Hkv;
    for (int p = 0; p < P; ++p) {
        float sum_h = 0.0f;
        for (int h = 0; h < Hkv; ++h) {
            for (int g = 0; g < G; ++g) {
                int hq = h * G + g;
                int best = -1000000;
                for (int q = 0; q < Q; ++q) {
                    const uint64_t *qp = q_bits + (((size_t)q * Hq + hq) * (size_t)W);
                    for (int s = 0; s < S; ++s) {
                        const uint64_t *kp = k_bits + ((((size_t)p * S + s) * Hkv + h) * (size_t)W);
                        int dist = 0;
                        for (int w = 0; w < W; ++w) dist += __builtin_popcountll(kp[w] ^ qp[w]);
                        int dot = D - 2 * dist;
                        if (dot > best) best = dot;
                    }
                }
                sum_h += (float)best;
            }
        }
        out[p] = sum_h / (float)Hq;
    }
}
"""
    cc = None
    for cand in ("clang", "gcc"):
        if subprocess.run(["which", cand], capture_output=True, check=False).returncode == 0:
            cc = cand
            break
    if cc is None:
        return None
    cache_dir = Path(tempfile.gettempdir()) / "playbox_atlas_prism_c"
    cache_dir.mkdir(parents=True, exist_ok=True)
    c_path = cache_dir / "subpage_xnor.c"
    so_path = cache_dir / "libsubpage_xnor.so"
    if not so_path.exists():
        c_path.write_text(c_src, encoding="utf-8")
        r = subprocess.run(
            [cc, "-O3", "-std=c11", "-shared", "-fPIC", str(c_path), "-o", str(so_path)],
            capture_output=True,
            text=True,
            check=False,
        )
        if r.returncode != 0:
            raise RuntimeError(f"C11 XNOR compile failed: {r.stderr[:200]}")
    lib = ctypes.CDLL(str(so_path))
    lib.atlas_subpage_xnor_cpu.argtypes = [
        ctypes.POINTER(ctypes.c_uint64),
        ctypes.POINTER(ctypes.c_uint64),
        ctypes.POINTER(ctypes.c_float),
        ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
        ctypes.c_int, ctypes.c_int, ctypes.c_int,
    ]
    lib.atlas_subpage_xnor_cpu.restype = None
    return lib


_XNOR_LIB: ctypes.CDLL | None | bool = False


def _get_xnor_lib() -> ctypes.CDLL | None:
    global _XNOR_LIB
    if _XNOR_LIB is False:
        _XNOR_LIB = _load_xnor_c_lib()
    return _XNOR_LIB if isinstance(_XNOR_LIB, ctypes.CDLL) else None


@dataclass
class PackedSubpageSignIndex:
    """Bit-packed `uint64` sub-page 1-bit sign Tier-1 routing index."""

    k_bits: np.ndarray   # uint64 [P, n_sub, Hkv, D // 64]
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
    *,
    use_c_ext: bool = True,
) -> torch.Tensor:
    """Score `PackedSubpageSignIndex` via exact XNOR + popcount against `q_pre [Q, Hq, D]`."""
    q_len, h_q, d = q_pre.shape
    if d != index.head_dim:
        raise ValueError(f"head_dim mismatch: q={d} vs index={index.head_dim}")
    q_np = q_pre.detach().cpu().float().numpy()
    q_bits = np.ascontiguousarray(_pack_sign_bits_u64(q_np), dtype=np.uint64)
    k_bits = np.ascontiguousarray(index.k_bits, dtype=np.uint64)
    n_words = d // 64
    lib = _get_xnor_lib() if use_c_ext else None
    if lib is not None:
        out_np = np.empty((index.n_pages,), dtype=np.float32)
        lib.atlas_subpage_xnor_cpu(
            k_bits.ctypes.data_as(ctypes.POINTER(ctypes.c_uint64)),
            q_bits.ctypes.data_as(ctypes.POINTER(ctypes.c_uint64)),
            out_np.ctypes.data_as(ctypes.POINTER(ctypes.c_float)),
            index.n_pages, index.n_sub, index.h_kv, h_q, q_len, n_words, d,
        )
        return torch.from_numpy(out_np).to(q_pre.device)
    # Vectorized NumPy XNOR+popcount fallback (exact bit-for-bit parity with C11)
    g = h_q // index.h_kv
    q_g = q_bits.reshape(q_len, index.h_kv, g, n_words)
    scores = np.zeros((index.n_pages,), dtype=np.float32)
    for h in range(index.h_kv):
        kh = k_bits[:, :, h, :]  # [P, S, W]
        qh = q_g[:, h, :, :]     # [Q, G, W]
        xor = np.bitwise_xor(kh[:, :, None, None, :], qh[None, None, :, :, :])
        dist = (
            _POPCOUNT_LUT[xor.view(np.uint8)]
            .reshape(index.n_pages, index.n_sub, q_len, g, -1)
            .sum(axis=-1, dtype=np.int32)
        )
        dot = np.int32(d) - 2 * dist
        scores += dot.max(axis=(1, 2)).sum(axis=-1, dtype=np.float32)
    return torch.from_numpy((scores / float(h_q)).astype(np.float32)).to(q_pre.device)
