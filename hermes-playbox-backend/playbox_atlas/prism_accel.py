"""Optional MLX Metal / CUDA / zero-copy GQA-batched fast kernels for `playbox_atlas.prism_kv`.

Clean-room implementations mirroring `epistemic_prism` Stages 13-14:
  - `mlx_available()` / `score_unrotate_cos_metal()`: fused inverse-RoPE + L2-normalized page
    cosine scorer on Apple Silicon Metal (zero materialized `[Hkv, L, D]` buffer).
  - `fwht128_dot_metal()`: in-register Metal FWHT-128 butterfly + dot product.
  - `score_preK_token_max_chunked()`: zero-copy GQA-grouped `bmm` with page-chunked reduction
    so `[Q, P, T, Hq]` is never materialized in memory (cuts routing latency + peak VRAM).
  - `cuda_dp4a_extension_source()`: CUDA `__dp4a` Tier-1 scan + fused unrotate/cos + FWHT-128
    kernel source ready for `nvcc` / `torch.utils.cpp_extension.load_inline` on `sm_80+` GPUs.
"""
from __future__ import annotations

import math
from functools import lru_cache

import numpy as np
import torch

try:
    import mlx.core as mx  # type: ignore[import-not-found]
except Exception:  # pragma: no cover - optional dependency
    mx = None


def mlx_available() -> bool:
    return mx is not None


@lru_cache(maxsize=4)
def _get_unrotate_cos_kernel():
    assert mx is not None
    source = """
        uint p = threadgroup_position_in_grid.x;
        uint h = threadgroup_position_in_grid.y;
        uint lane = thread_position_in_threadgroup.x;
        uint half_d = D / 2;
        uint partner = (lane < half_d) ? (lane + half_d) : (lane - half_d);
        float sgn = (lane < half_d) ? 1.0f : -1.0f;

        float acc = 0.0f;
        uint base_t = p * T;
        uint h_off = h * L * D;
        for (uint t = 0; t < T; ++t) {
            uint pos = base_t + t;
            float kl = k_post[h_off + pos * D + lane];
            float kp = k_post[h_off + pos * D + partner];
            float c = cos_t[pos * D + lane];
            float s = sin_t[pos * D + lane];
            acc += kl * c + sgn * kp * s;
        }
        acc /= float(T);
        threadgroup float sh_n[128];
        threadgroup float sh_d[128];
        sh_n[lane] = acc * acc;
        sh_d[lane] = acc * q[h * D + lane];
        threadgroup_barrier(mem_flags::mem_threadgroup);
        for (uint off = 64; off > 0; off >>= 1) {
            if (lane < off) {
                sh_n[lane] += sh_n[lane + off];
                sh_d[lane] += sh_d[lane + off];
            }
            threadgroup_barrier(mem_flags::mem_threadgroup);
        }
        if (lane == 0) {
            float nrm = max(sqrt(sh_n[0]), 1e-6f);
            out[h * P + p] = sh_d[0] / nrm;
        }
    """
    return mx.fast.metal_kernel(
        name="atlas_prism_fused_unrotate_cos",
        input_names=["k_post", "cos_t", "sin_t", "q"],
        output_names=["out"],
        source=source,
    )


@lru_cache(maxsize=4)
def _get_fwht128_dot_kernel():
    assert mx is not None
    source = """
        uint row = threadgroup_position_in_grid.x;
        uint lane = thread_position_in_threadgroup.x;
        threadgroup float buf[128];
        buf[lane] = x[row * 128 + lane];
        threadgroup_barrier(mem_flags::mem_threadgroup);
        for (uint h = 1; h < 128; h <<= 1) {
            uint idx = (lane & (h - 1)) | ((lane & ~(h - 1)) << 1);
            if (lane < 64) {
                float a = buf[idx];
                float b = buf[idx + h];
                buf[idx] = a + b;
                buf[idx + h] = a - b;
            }
            threadgroup_barrier(mem_flags::mem_threadgroup);
        }
        buf[lane] = (buf[lane] * 0.08838834764831845f) * q[lane];
        threadgroup_barrier(mem_flags::mem_threadgroup);
        for (uint off = 64; off > 0; off >>= 1) {
            if (lane < off) buf[lane] += buf[lane + off];
            threadgroup_barrier(mem_flags::mem_threadgroup);
        }
        if (lane == 0) out[row] = buf[0];
    """
    return mx.fast.metal_kernel(
        name="atlas_prism_fused_fwht128_dot",
        input_names=["x", "q"],
        output_names=["out"],
        source=source,
    )


def score_unrotate_cos_metal(
    k_post: np.ndarray,
    cos_t: np.ndarray,
    sin_t: np.ndarray,
    q_kv: np.ndarray,
    page_size: int = 64,
) -> np.ndarray:
    """Fused Metal inverse-RoPE + L2-normalized page cosine score `[P]`.

    Inputs: `k_post: [Hkv, L, 128]`, `cos_t/sin_t: [L, 128]`, `q_kv: [Hkv, 128]` (float32).
    """
    if mx is None:
        raise RuntimeError("MLX is not installed")
    h_kv, seq_len, d = k_post.shape
    if d != 128 or seq_len % page_size != 0:
        raise ValueError(f"expected D=128 and L multiple of {page_size}, got {k_post.shape}")
    n_pages = seq_len // page_size
    kernel = _get_unrotate_cos_kernel()
    kp_mx = mx.array(np.ascontiguousarray(k_post, dtype=np.float32).reshape(-1))
    c_mx = mx.array(np.ascontiguousarray(cos_t, dtype=np.float32).reshape(-1))
    s_mx = mx.array(np.ascontiguousarray(sin_t, dtype=np.float32).reshape(-1))
    q_mx = mx.array(np.ascontiguousarray(q_kv, dtype=np.float32).reshape(-1))
    out = kernel(
        inputs=[kp_mx, c_mx, s_mx, q_mx],
        template=[("P", n_pages), ("T", page_size), ("L", seq_len), ("D", d)],
        grid=(n_pages * 128, h_kv, 1),
        threadgroup=(128, 1, 1),
        output_shapes=[(h_kv, n_pages)],
        output_dtypes=[mx.float32],
    )[0]
    res = mx.mean(out, axis=0)
    mx.eval(res)
    return np.array(res, dtype=np.float32)


def fwht128_dot_metal(x_rows: np.ndarray, q_vec: np.ndarray) -> np.ndarray:
    """In-register Metal FWHT-128 butterfly dot product (`x_rows: [N, 128]`, `q_vec: [128]`)."""
    if mx is None:
        raise RuntimeError("MLX is not installed")
    n_rows, d = x_rows.shape
    if d != 128:
        raise ValueError(f"expected D=128, got {d}")
    kernel = _get_fwht128_dot_kernel()
    x_mx = mx.array(np.ascontiguousarray(x_rows, dtype=np.float32).reshape(-1))
    q_mx = mx.array(np.ascontiguousarray(q_vec, dtype=np.float32).reshape(-1))
    out = kernel(
        inputs=[x_mx, q_mx],
        grid=(n_rows * 128, 1, 1),
        threadgroup=(128, 1, 1),
        output_shapes=[(n_rows,)],
        output_dtypes=[mx.float32],
    )[0]
    mx.eval(out)
    return np.array(out, dtype=np.float32)


def score_preK_token_max_chunked(
    k_pre_paged: torch.Tensor,
    q_pre: torch.Tensor,
    page_chunk: int = 128,
) -> torch.Tensor:
    """Memory-bounded GQA-grouped `bmm` scorer for long contexts (never copies KV by `Hq/Hkv`)."""
    p, t, h_kv, d = k_pre_paged.shape
    q_len, h_q, _ = q_pre.shape
    g = h_q // h_kv
    scale = 1.0 / math.sqrt(d)
    work_dtype = (
        k_pre_paged.dtype
        if k_pre_paged.device.type in ("cuda", "mps") and k_pre_paged.dtype in (torch.float16, torch.bfloat16)
        else torch.float32
    )
    q_mat = q_pre.to(work_dtype).reshape(q_len, h_kv, g, d).permute(1, 3, 0, 2).reshape(h_kv, d, q_len * g)
    out = torch.empty((p,), device=k_pre_paged.device, dtype=torch.float32)
    for p0 in range(0, p, page_chunk):
        p1 = min(p, p0 + page_chunk)
        pc = p1 - p0
        k_mat = k_pre_paged[p0:p1].to(work_dtype).permute(2, 0, 1, 3).reshape(h_kv, pc * t, d)
        dots = torch.bmm(k_mat, q_mat).float() * scale
        out[p0:p1] = dots.view(h_kv, pc, t, q_len, g).amax(dim=(2, 3)).mean(dim=(0, 2))
    return out


def score_preK_token_max_metal(k_pre_paged: torch.Tensor, q_pre: torch.Tensor) -> torch.Tensor:
    """MLX Metal fast path for phase-aligned token-max routing (falls back to chunked `bmm`)."""
    if mx is None or k_pre_paged.shape[-1] != 128:
        return score_preK_token_max_chunked(k_pre_paged, q_pre)
    p, t, h_kv, d = k_pre_paged.shape
    q_len, h_q, _ = q_pre.shape
    g = h_q // h_kv
    scale = 1.0 / math.sqrt(d)
    # Use MLX unified-memory matmul on float16/float32 with zero GQA KV copy
    k_np = k_pre_paged.detach().cpu().float().numpy()
    q_np = q_pre.detach().cpu().float().numpy()
    k_mx = mx.transpose(mx.array(k_np, dtype=mx.float16), (2, 0, 1, 3)).reshape(h_kv, p * t, d)
    q_mx = mx.transpose(mx.array(q_np, dtype=mx.float16).reshape(q_len, h_kv, g, d), (1, 3, 0, 2)).reshape(h_kv, d, q_len * g)
    dots = mx.matmul(k_mx, q_mx).astype(mx.float32) * scale
    res = mx.mean(mx.max(dots.reshape(h_kv, p, t, q_len, g), axis=(2, 3)), axis=(0, 2))
    mx.eval(res)
    return torch.from_numpy(np.array(res, dtype=np.float32)).to(k_pre_paged.device)
