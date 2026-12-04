"""Ozaki-II RNS Exact Covariance & Ridge Projection for Signed Parametric AtlasKV.

Computes the KV-cache Gram matrix `K^T K` and cross-covariance `K^T V` using
`ozaki_rns_matmul(..., window_bits=69)` (widened `53 + 16` dynamic-range window)
before solving the ridge system `(K^T K + lambda I) W = K^T V`, preventing
condition-number collapse on ill-conditioned long-context shards (>= 16K tokens)
where native bfloat16 covariance loses small singular directions.
"""
from __future__ import annotations

import os
import sys
from dataclasses import dataclass
from pathlib import Path

import torch

_ECHELON_ROOT = Path(
    os.environ.get(
        "ECHELON_NULLSPACE_ROOT",
        "/Users/shaanp/Documents/GitHub/patelshaan/echelon_nullspace",
    )
)
if str(_ECHELON_ROOT.parent) not in sys.path:
    sys.path.insert(0, str(_ECHELON_ROOT.parent))

try:
    from echelon_nullspace.ozaki_rns import ozaki_rns_matmul  # type: ignore[import-not-found]  # noqa: E402
except ModuleNotFoundError:
    ozaki_rns_matmul = None  # type: ignore[assignment]


def _require_ozaki_rns():
    if ozaki_rns_matmul is None:
        raise ImportError(
            "optional echelon_nullspace dependency is unavailable; set ECHELON_NULLSPACE_ROOT "
            "to a checkout containing echelon_nullspace/ozaki_rns.py"
        )
    return ozaki_rns_matmul


@dataclass
class AtlasKVRidgeResult:
    weights: torch.Tensor
    gram_cond: float
    residual_rel_error: float
    rns_modulus_bits: int
    accumulator_verified: bool


def atlaskv_rns_ridge_solve(
    keys: torch.Tensor,
    values: torch.Tensor,
    *,
    ridge_lambda: float = 1e-4,
    window_bits: int = 69,
    mode: str = "auto",
) -> AtlasKVRidgeResult:
    """Solve `(K^T K + lambda I) W = K^T V` using Ozaki-II RNS exact Gram & cross-covariance.

    Parameters
    ----------
    keys : Tensor of shape `(N, d_k)` (e.g. `N >= 16384` long-context KV tokens).
    values : Tensor of shape `(N, d_v)`.
    ridge_lambda : Ridge regularization parameter `lambda > 0`.
    window_bits : Ozaki-II mantissa window (default `69 = 53 + 16`).
    mode : Hardware RNS routing mode (`"auto"`, `"int8_q16"`, etc.).
    """
    if keys.ndim != 2 or values.ndim != 2:
        raise ValueError("keys and values must be 2-D tensors `(N, d_k)` and `(N, d_v)`")
    if keys.shape[0] != values.shape[0]:
        raise ValueError(f"Token count mismatch: keys={keys.shape[0]}, values={values.shape[0]}")

    work_dtype = torch.float32 if keys.device.type == "mps" else torch.float64
    k_w = keys.to(dtype=work_dtype)
    v_w = values.to(dtype=work_dtype)
    rns_matmul = _require_ozaki_rns()

    gram, att = rns_matmul(
        k_w.T,
        k_w,
        window_bits=window_bits,
        mode=mode,
        out_dtype=work_dtype,
        return_attestation=True,
    )
    gram = 0.5 * (gram + gram.T)
    cross = rns_matmul(
        k_w.T,
        v_w,
        window_bits=window_bits,
        mode=mode,
        out_dtype=work_dtype,
    )

    d_k = keys.shape[1]
    eye = torch.eye(d_k, device=keys.device, dtype=work_dtype)
    reg_gram = gram + ridge_lambda * eye
    weights = torch.linalg.solve(reg_gram, cross)

    evals = torch.linalg.eigvalsh(gram.cpu().double())
    pos_evals = evals.clamp(min=1e-30)
    gram_cond = float((pos_evals.max() / pos_evals.min()).item())

    pred = rns_matmul(k_w, weights, window_bits=window_bits, mode=mode, out_dtype=work_dtype)
    rel_err = float((torch.linalg.norm(pred - v_w) / (torch.linalg.norm(v_w) + 1e-12)).item())

    return AtlasKVRidgeResult(
        weights=weights.to(dtype=keys.dtype),
        gram_cond=gram_cond,
        residual_rel_error=rel_err,
        rns_modulus_bits=att.rns_modulus_bits,
        accumulator_verified=att.accumulator_verified,
    )


def benchmark_long_context_recall(
    n_tokens: int = 16384,
    head_dim: int = 64,
    ridge_lambda: float = 1e-6,
    seed: int = 42,
) -> dict[str, float]:
    """Compare recall retention on an ill-conditioned >=16K-token AtlasKV shard:
    Ozaki-II RNS (`window_bits=69`) vs native bfloat16 covariance.
    """
    gen = torch.Generator().manual_seed(seed)
    # Construct ill-conditioned long-context key matrix (spectrum spanning 1e3 .. 1e-2)
    u, _ = torch.linalg.qr(torch.randn(n_tokens, head_dim, generator=gen, dtype=torch.float64))
    v_orth, _ = torch.linalg.qr(torch.randn(head_dim, head_dim, generator=gen, dtype=torch.float64))
    s = torch.logspace(3.0, -2.0, steps=head_dim, dtype=torch.float64)
    k_mat = u * s.unsqueeze(0) @ v_orth.T
    w_true = torch.randn(head_dim, head_dim, generator=gen, dtype=torch.float64)
    v_mat = k_mat @ w_true

    # 1. Native bfloat16 covariance ridge solve
    k_bf16 = k_mat.to(torch.bfloat16)
    v_bf16 = v_mat.to(torch.bfloat16)
    gram_bf16 = (k_bf16.T @ k_bf16).float()
    cross_bf16 = (k_bf16.T @ v_bf16).float()
    w_bf16 = torch.linalg.solve(
        gram_bf16 + ridge_lambda * torch.eye(head_dim, dtype=torch.float32),
        cross_bf16,
    ).double()
    bf16_rel_err = float((torch.linalg.norm(k_mat @ w_bf16 - v_mat) / torch.linalg.norm(v_mat)).item())
    bf16_tail_cos = float(
        torch.nn.functional.cosine_similarity(
            (k_mat @ w_bf16)[:, -1], v_mat[:, -1], dim=0
        ).item()
    )

    # 2. Ozaki-II RNS (window_bits=69) covariance ridge solve
    res = atlaskv_rns_ridge_solve(k_mat, v_mat, ridge_lambda=ridge_lambda, window_bits=69, mode="int8_q16")
    rns_tail_cos = float(
        torch.nn.functional.cosine_similarity(
            (k_mat @ res.weights.double())[:, -1], v_mat[:, -1], dim=0
        ).item()
    )

    return {
        "n_tokens": float(n_tokens),
        "head_dim": float(head_dim),
        "gram_cond": res.gram_cond,
        "bf16_residual_rel_error": bf16_rel_err,
        "rns_residual_rel_error": res.residual_rel_error,
        "bf16_tail_cosine_recall": bf16_tail_cos,
        "rns_tail_cosine_recall": rns_tail_cos,
        "rns_modulus_bits": float(res.rns_modulus_bits),
    }
