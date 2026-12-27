"""Phase 3: NullSpace-Echelon L4 SwaT Universal KV Hub & Continual Transceiver Sidecar.

Self-contained PyTorch implementation (CPU, Apple MPS, CUDA) providing:
1. BiOrthNullSpaceOptimizer: Spike-immune rank-r two-sided Bi-Orthogonal Echelon
   with pre-polar FP32 null-space projection (M_perp = M - (M @ Q) @ Q^T) and
   AdamW fallback for 1D parameters.
2. UniversalKVHub: O(N) shared cross-model KV-cache hub (k_hub=256) with
   closed-form Ridge/GCCA prior, zero-initialized residual MLP blocks, and
   O(1) new-model spoke onboarding with 0.0 drift on existing models.
3. continual_adapt_spoke & DualAnytimeGate: Anytime-valid replay-KL +
   plasticity-ratio + orthogonal-leak certification.
4. ContinualTransceiverSidecar: Quantized int8+FP16 PKV1 wire bridge from
   closed-model intent to N heterogeneous open-weights worker KV caches with
   norm-cap guards and commit-and-challenge verification.
"""
from __future__ import annotations

import copy
import hashlib
import json
import math
import struct
from dataclasses import dataclass, field
from typing import Any, Iterable, Literal

import torch
import torch.nn as nn
import torch.nn.functional as F
from torch.optim import Optimizer

NS5_A = 3.4445
NS5_B = -4.7750
NS5_C = 2.0315


# ---------------------------------------------------------------------------
# 1. Bi-Orthogonal Null-Space Echelon Optimizer (Spike-Immune)
# ---------------------------------------------------------------------------

def _pure_gemm_polar_thin(H: torch.Tensor, q_steps: int = 6, c_steps: int = 3, eps: float = 1e-7) -> torch.Tensor:
    """Pure GEMM polar factor for thin (r, n) matrices (r <= n) in FP32."""
    X = H.float()
    norm = X.flatten(-2).norm(dim=-1, keepdim=True).unsqueeze(-1).clamp_min(eps)
    X = X / norm
    for _ in range(q_steps):
        A = X @ X.transpose(-2, -1)
        B = NS5_B * A + NS5_C * (A @ A)
        X = NS5_A * X + B @ X
    for _ in range(c_steps):
        A = X @ X.transpose(-2, -1)
        X = 1.5 * X - 0.5 * (A @ X)
    return X.to(H.dtype)


def _exact_polar_small(H: torch.Tensor, eps: float = 1e-7) -> torch.Tensor:
    """Fast polar factor for a thin r x n matrix H."""
    r, n = H.shape
    if r <= n:
        if H.device.type == "cuda":
            return _pure_gemm_polar_thin(H, eps=eps)
        G = (H.float() @ H.float().T).cpu()
        G = 0.5 * (G + G.T)
        evals, evecs = torch.linalg.eigh(G)
        thresh = (evals.max() * 1e-10).clamp_min(eps * eps)
        inv_sqrt = torch.where(evals > thresh, evals.clamp_min(eps * eps).rsqrt(), torch.zeros_like(evals))
        inv_sqrt_G = ((evecs * inv_sqrt.unsqueeze(0)) @ evecs.T).to(device=H.device, dtype=torch.float32)
        return (inv_sqrt_G @ H.float()).to(H.dtype)
    return _exact_polar_small(H.T, eps=eps).T


def _fast_thin_qr(A: torch.Tensor, eps: float = 1e-7) -> torch.Tensor:
    """Accelerator-native orthonormal basis for tall-skinny A (m x r, m >= r)."""
    if A.device.type == "cuda":
        return _pure_gemm_polar_thin(A.T, q_steps=5, c_steps=3, eps=eps).T
    if A.device.type == "cpu":
        U, _ = torch.linalg.qr(A.float(), mode="reduced")
        return U.to(A.dtype)
    U = A.float()
    for _ in range(2):
        G = (U.T @ U).cpu()
        G = 0.5 * (G + G.T)
        evals, evecs = torch.linalg.eigh(G)
        thresh = (evals.max() * 1e-10).clamp_min(eps * eps)
        inv_sqrt = torch.where(evals > thresh, evals.clamp_min(eps * eps).rsqrt(), torch.zeros_like(evals))
        inv_sqrt_G = ((evecs * inv_sqrt.unsqueeze(0)) @ evecs.T).to(device=A.device, dtype=torch.float32)
        U = U @ inv_sqrt_G
    return U.to(A.dtype)


def _estimate_spectral_norm(
    R: torch.Tensor,
    v_init: torch.Tensor | None = None,
    iters: int = 3,
    eps: float = 1e-8,
) -> tuple[torch.Tensor, torch.Tensor]:
    """Power-iteration spectral norm estimator returning (sigma_hat, updated_v)."""
    m, n = R.shape
    if v_init is None or v_init.shape[0] != n:
        g = torch.Generator(device=R.device).manual_seed(0)
        v = torch.randn(n, device=R.device, dtype=R.dtype, generator=g)
    else:
        v = v_init.to(device=R.device, dtype=R.dtype)
    v = v / v.norm().clamp_min(eps)
    sigma = torch.full((), eps, device=R.device, dtype=R.dtype)
    for _ in range(max(1, iters)):
        u = R @ v
        u_norm = u.norm()
        if u_norm <= eps:
            return torch.zeros((), device=R.device, dtype=R.dtype), v
        u = u / u_norm
        v_next = R.T @ u
        sigma = v_next.norm()
        v = v_next / sigma.clamp_min(eps)
    return sigma, v


def project_right_nullspace_fp32(M: torch.Tensor, Q: torch.Tensor | None) -> torch.Tensor:
    """Exact right projection M_perp = M (I - Q Q^T) accumulated strictly in FP32."""
    if Q is None or Q.numel() == 0:
        return M
    Mf = M.float()
    Qf = Q.float().to(M.device)
    out = Mf - (Mf @ Qf) @ Qf.T
    return out.to(dtype=M.dtype)


def extract_orthonormal_basis(
    activations: torch.Tensor,
    k_rep: int | None = None,
    energy_threshold: float = 0.99,
) -> torch.Tensor:
    """Compute an orthonormal QR basis Q in R^{d x k} in FP32 spanning replay activations."""
    A = activations.detach().float().cpu()
    if A.ndim > 2:
        A = A.reshape(-1, A.shape[-1])
    if A.shape[0] == 0 or A.shape[1] == 0:
        return torch.zeros((A.shape[1], 0), dtype=torch.float32, device=activations.device)
    _, S, Vh = torch.linalg.svd(A, full_matrices=False)
    energy = S * S
    total = float(energy.sum().item())
    if total <= 1e-12:
        return torch.zeros((A.shape[1], 0), dtype=torch.float32, device=activations.device)
    if k_rep is None:
        cum = torch.cumsum(energy, dim=0) / total
        k = int((cum < energy_threshold).sum().item()) + 1
    else:
        k = int(k_rep)
    k = max(0, min(k, Vh.shape[0], A.shape[1]))
    if k == 0:
        return torch.zeros((A.shape[1], 0), dtype=torch.float32, device=activations.device)
    V_top = Vh[:k, :].T.contiguous()
    Q, _ = torch.linalg.qr(V_top, mode="reduced")
    return Q.to(device=activations.device, dtype=torch.float32)


def biorth_nullspace_step(
    M: torch.Tensor,
    rank: int,
    U_prev: torch.Tensor | None = None,
    v_prev: torch.Tensor | None = None,
    power_iters: int = 8,
    tail_safety_cushion: float = 1.03,
    polish: bool = False,
    Q_right: torch.Tensor | None = None,
    eps: float = 1e-7,
) -> tuple[torch.Tensor, torch.Tensor | None, torch.Tensor | None]:
    """Two-sided Bi-Orthogonal Echelon update with pre-polar FP32 null-space projection."""
    # Pre-polar FP32 null-space projection
    M_work = project_right_nullspace_fp32(M.float(), Q_right)
    if M_work.norm() <= eps:
        return torch.zeros_like(M), U_prev, v_prev

    transposed = M_work.shape[0] > M_work.shape[1]
    Y = M_work.T if transposed else M_work  # m x n with m <= n
    m, n = Y.shape
    r = min(rank, m)

    if U_prev is None or U_prev.shape != (m, r):
        g = torch.Generator(device=Y.device).manual_seed(0)
        Omega = torch.randn(n, r, device=Y.device, dtype=Y.dtype, generator=g)
        U = _fast_thin_qr(Y @ Omega, eps=eps)
    else:
        Z = Y.T @ U_prev.to(device=Y.device, dtype=Y.dtype)
        YZ = Y @ Z
        if YZ.norm() <= eps:
            g = torch.Generator(device=Y.device).manual_seed(0)
            Omega = torch.randn(n, r, device=Y.device, dtype=Y.dtype, generator=g)
            U = _fast_thin_qr(Y @ Omega, eps=eps)
        else:
            U = _fast_thin_qr(YZ, eps=eps)

    H = U.T @ Y
    P_H = _exact_polar_small(H, eps=eps)
    R = Y - U @ H
    R_bi = R - (R @ P_H.T) @ P_H

    sigma_hat, v_new = _estimate_spectral_norm(R_bi, v_init=v_prev, iters=power_iters, eps=eps)
    rank_eff = max(1, m - r)
    sigma_frob = R_bi.norm() / math.sqrt(rank_eff)
    sigma_safe = (torch.maximum(sigma_hat, sigma_frob) * tail_safety_cushion).clamp_min(eps)
    tail_mask = (sigma_hat > eps).to(Y.dtype)
    X = U @ P_H + (R_bi / sigma_safe) * tail_mask

    if polish:
        X = 1.5 * X - 0.5 * (X @ X.T) @ X

    out = X.T if transposed else X
    if Q_right is not None and Q_right.numel() > 0:
        out = project_right_nullspace_fp32(out, Q_right)
    return out.to(dtype=M.dtype), U, v_new


def echelon_1s_underestimated_step(
    M: torch.Tensor,
    rank: int,
    tail_scale: float = 0.25,
    polish: bool = True,
    eps: float = 1e-7,
) -> torch.Tensor:
    """Reference 1-sided Echelon with underestimated tail (demonstrates cubic-polish blowup)."""
    transposed = M.shape[0] > M.shape[1]
    Y = (M.T if transposed else M).float()
    m, n = Y.shape
    r = min(rank, m)
    g = torch.Generator(device=Y.device).manual_seed(0)
    Omega = torch.randn(n, r, device=Y.device, dtype=Y.dtype, generator=g)
    U = _fast_thin_qr(Y @ Omega, eps=eps)
    H = U.T @ Y
    R = Y - U @ H
    P_H = _exact_polar_small(H, eps=eps)
    sigma_hat, _ = _estimate_spectral_norm(R, iters=1, eps=eps)
    sigma_use = (sigma_hat * tail_scale).clamp_min(eps)
    X = U @ P_H + R / sigma_use
    if polish:
        X = 1.5 * X - 0.5 * (X @ X.T) @ X
    return (X.T if transposed else X).to(dtype=M.dtype)


class BiOrthNullSpaceOptimizer(Optimizer):
    """Spike-immune continual mapper optimizer.

    Uses rank-r two-sided Bi-Orthogonal Echelon with pre-polar FP32 null-space
    projection for 2D matrix parameters, and AdamW fallback for 1D biases/norms.
    """

    def __init__(
        self,
        params: Iterable[torch.nn.Parameter],
        lr: float = 1e-2,
        rank: int = 16,
        momentum: float = 0.9,
        nesterov: bool = True,
        weight_decay: float = 0.0,
        power_iters: int = 8,
        tail_safety_cushion: float = 1.03,
        polish: bool = False,
        replay_bases: dict[int, torch.Tensor] | None = None,
        adamw_lr: float | None = None,
        adamw_betas: tuple[float, float] = (0.9, 0.999),
        adamw_eps: float = 1e-8,
    ) -> None:
        self.replay_bases: dict[int, torch.Tensor] = replay_bases or {}
        self.skipped_nonfinite_steps: int = 0
        defaults = dict(
            lr=lr,
            rank=rank,
            momentum=momentum,
            nesterov=nesterov,
            weight_decay=weight_decay,
            power_iters=power_iters,
            tail_safety_cushion=tail_safety_cushion,
            polish=polish,
            adamw_lr=adamw_lr if adamw_lr is not None else lr * 0.25,
            adamw_betas=adamw_betas,
            adamw_eps=adamw_eps,
        )
        super().__init__(params, defaults)

    def set_replay_bases(self, replay_bases: dict[int, torch.Tensor]) -> None:
        self.replay_bases = replay_bases

    @torch.no_grad()
    def step(self, closure: Any = None) -> Any:
        loss = None
        if closure is not None:
            with torch.enable_grad():
                loss = closure()

        for group in self.param_groups:
            lr = group["lr"]
            beta = group["momentum"]
            nesterov = group["nesterov"]
            wd = group["weight_decay"]

            for p in group["params"]:
                if p.grad is None:
                    continue
                g = p.grad
                if not bool(torch.isfinite(g).all()):
                    self.skipped_nonfinite_steps += 1
                    continue

                state = self.state[p]
                if p.ndim >= 2 and min(p.shape) >= 4:
                    if "momentum_buffer" not in state:
                        state["momentum_buffer"] = torch.zeros_like(g, dtype=torch.float32)
                    buf = state["momentum_buffer"]
                    gf = g.float()
                    buf.mul_(beta).add_(gf)
                    M = gf.add(buf, alpha=beta) if nesterov else buf
                    M_2d = M.reshape(p.shape[0], -1)
                    Q = self.replay_bases.get(id(p))
                    step_2d, U_new, v_new = biorth_nullspace_step(
                        M_2d,
                        rank=group["rank"],
                        U_prev=state.get("U"),
                        v_prev=state.get("v"),
                        power_iters=group["power_iters"],
                        tail_safety_cushion=group["tail_safety_cushion"],
                        polish=group["polish"],
                        Q_right=Q,
                    )
                    state["U"] = U_new
                    state["v"] = v_new
                    if not bool(torch.isfinite(step_2d).all()):
                        self.skipped_nonfinite_steps += 1
                        continue
                    m_dim, n_dim = M_2d.shape
                    rms_scale = math.sqrt(max(1.0, m_dim / n_dim))
                    if wd > 0.0 and Q is None:
                        p.mul_(1.0 - lr * wd)
                    p.add_(step_2d.reshape_as(p).to(p.dtype), alpha=-lr * rms_scale)
                else:
                    # 1D parameters (biases / LayerNorms): AdamW fallback
                    if "step" not in state:
                        state["step"] = 0
                        state["exp_avg"] = torch.zeros_like(p, dtype=torch.float32)
                        state["exp_avg_sq"] = torch.zeros_like(p, dtype=torch.float32)
                    state["step"] += 1
                    b1, b2 = group["adamw_betas"]
                    alr = group["adamw_lr"]
                    gf = g.float()
                    exp_avg, exp_avg_sq = state["exp_avg"], state["exp_avg_sq"]
                    exp_avg.mul_(b1).add_(gf, alpha=1.0 - b1)
                    exp_avg_sq.mul_(b2).addcmul_(gf, gf, value=1.0 - b2)
                    bc1 = 1.0 - b1 ** state["step"]
                    bc2 = 1.0 - b2 ** state["step"]
                    denom = (exp_avg_sq.sqrt() / math.sqrt(bc2)).add_(group["adamw_eps"])
                    if wd > 0.0:
                        p.mul_(1.0 - alr * wd)
                    p.addcdiv_(exp_avg / bc1, denom, value=-alr)

        return loss


# ---------------------------------------------------------------------------
# 2. Universal O(N) Cross-Model KV-Cache Hub (k_hub=256)
# ---------------------------------------------------------------------------

def _layer_groups(n_layers: int, n_groups: int) -> list[tuple[int, int]]:
    """Partition `n_layers` into `n_groups` contiguous fractional groups."""
    return [(round(g * n_layers / n_groups), round((g + 1) * n_layers / n_groups)) for g in range(n_groups)]


def _flatten_kv_group(k: torch.Tensor, v: torch.Tensor, lo: int, hi: int) -> torch.Tensor:
    """k, v: [B, L, T, kd] -> [B, T, (hi - lo) * 2 * kd]."""
    return torch.stack([k[:, lo:hi], v[:, lo:hi]], dim=2).permute(0, 3, 1, 2, 4).reshape(k.shape[0], k.shape[2], -1)


def _flatten_kv_single(t: torch.Tensor, lo: int, hi: int) -> torch.Tensor:
    """t: [B, L, T, kd] -> [B, T, (hi - lo) * kd]."""
    return t[:, lo:hi].permute(0, 2, 1, 3).reshape(t.shape[0], t.shape[2], -1)


def _unflatten_kv_group(flat: torch.Tensor, lo: int, hi: int, kv_dim: int) -> tuple[torch.Tensor, torch.Tensor]:
    """flat: [B, T, (hi - lo) * 2 * kd] -> (k, v) each [B, hi - lo, T, kd]."""
    B, T, _ = flat.shape
    nl = hi - lo
    kv = flat.view(B, T, nl, 2, kv_dim)
    k = kv[:, :, :, 0, :].permute(0, 2, 1, 3).contiguous()
    v = kv[:, :, :, 1, :].permute(0, 2, 1, 3).contiguous()
    return k, v


def _unflatten_kv_single(flat: torch.Tensor, lo: int, hi: int, kv_dim: int) -> torch.Tensor:
    """flat: [B, T, (hi - lo) * kd] -> [B, hi - lo, T, kd]."""
    B, T, _ = flat.shape
    nl = hi - lo
    return flat.view(B, T, nl, kv_dim).permute(0, 2, 1, 3).contiguous()


def _flatten_block(k: torch.Tensor, v: torch.Tensor, lo: int, hi: int, kind: str) -> torch.Tensor:
    if kind == "k":
        return _flatten_kv_single(k, lo, hi)
    if kind == "v":
        return _flatten_kv_single(v, lo, hi)
    return _flatten_kv_group(k, v, lo, hi)


def _make_blocks(groups: list[tuple[int, int]], separate_kv_bands: bool) -> list[tuple[int, int, str]]:
    if not separate_kv_bands:
        return [(lo, hi, "kv") for lo, hi in groups]
    blocks: list[tuple[int, int, str]] = []
    for lo, hi in groups:
        blocks.append((lo, hi, "k"))
        blocks.append((lo, hi, "v"))
    return blocks


class _ResidualMLP(nn.Module):
    """Zero-initialized residual MLP so training starts exactly at the Ridge prior."""

    def __init__(self, d_in: int, d_out: int, hidden: int = 256) -> None:
        super().__init__()
        self.w_in = nn.Linear(d_in, hidden)
        self.w_out = nn.Linear(hidden, d_out)
        nn.init.zeros_(self.w_out.weight)
        nn.init.zeros_(self.w_out.bias)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        return self.w_out(F.gelu(self.w_in(x)))


class KVSpokeEncoder(nn.Module):
    """Maps a model's (K, V) cache [B, L, T, kd] -> shared hub latent [B, T, k_hub]."""

    def __init__(
        self,
        model_id: str,
        n_layers: int,
        kv_dim: int,
        k_hub: int = 256,
        n_groups: int = 4,
        hidden: int = 256,
        separate_kv_bands: bool = False,
    ) -> None:
        super().__init__()
        if k_hub % n_groups != 0:
            raise ValueError(f"k_hub ({k_hub}) must be divisible by n_groups ({n_groups})")
        self.model_id = model_id
        self.n_layers = n_layers
        self.kv_dim = kv_dim
        self.k_hub = k_hub
        self.n_groups = n_groups
        self.separate_kv_bands = separate_kv_bands
        self.groups = _layer_groups(n_layers, n_groups)
        self.blocks = _make_blocks(self.groups, separate_kv_bands)
        self.n_blocks = len(self.blocks)
        if k_hub % self.n_blocks != 0:
            raise ValueError(f"k_hub ({k_hub}) must be divisible by n_blocks ({self.n_blocks})")
        self.d_group = k_hub // self.n_blocks
        self.d_block = self.d_group

        self.res_blocks = nn.ModuleList()
        for g, (lo, hi, kind) in enumerate(self.blocks):
            mult = 1 if kind in ("k", "v") else 2
            d_in = (hi - lo) * mult * kv_dim
            self.register_buffer(f"W{g}", torch.zeros(d_in, self.d_block))
            self.register_buffer(f"c{g}", torch.zeros(d_in))
            self.register_buffer(f"xs{g}", torch.ones(d_in))
            self.register_buffer(f"b{g}", torch.zeros(self.d_block))
            self.res_blocks.append(_ResidualMLP(d_in, self.d_block, hidden=hidden))

    def forward(self, k: torch.Tensor, v: torch.Tensor) -> torch.Tensor:
        outs = []
        for g, (lo, hi, kind) in enumerate(self.blocks):
            x = _flatten_block(k, v, lo, hi, kind).float()
            xn = (x - getattr(self, f"c{g}")) / getattr(self, f"xs{g}")
            prior = xn @ getattr(self, f"W{g}") + getattr(self, f"b{g}")
            outs.append(prior + self.res_blocks[g](xn))
        return torch.cat(outs, dim=-1)


class _OrthogonalResidualAdapter(nn.Module):
    """Expandable (+delta_r) continual bank strictly projected onto (I - Q_anchor Q_anchor^T)."""

    def __init__(self, d_in_hom: int, d_out: int, delta_r: int, Q_anchor: torch.Tensor) -> None:
        super().__init__()
        self.d_in_hom = d_in_hom
        self.delta_r = delta_r
        self.register_buffer("Q_anchor", Q_anchor.float().clone())
        self.lin_down = nn.Linear(d_in_hom, delta_r, bias=False)
        self.lin_up = nn.Linear(delta_r, d_out, bias=False)
        self.mlp_down = nn.Linear(d_in_hom, delta_r, bias=False)
        self.mlp_up = nn.Linear(delta_r, d_out, bias=False)
        nn.init.zeros_(self.lin_up.weight)
        nn.init.zeros_(self.mlp_up.weight)

    def project_orth(self, z_g: torch.Tensor) -> torch.Tensor:
        ones = torch.ones(*z_g.shape[:-1], 1, device=z_g.device, dtype=z_g.dtype)
        z_hom = torch.cat([z_g, ones], dim=-1)
        Q = self.Q_anchor
        if Q.numel() == 0:
            return z_hom
        # Double-Gram-Schmidt projection in FP32 for <1e-7 anchor leak
        u = z_hom - (z_hom @ Q) @ Q.T
        u = u - (u @ Q) @ Q.T
        return u

    def forward(self, z_g: torch.Tensor) -> torch.Tensor:
        u = self.project_orth(z_g)
        return self.lin_up(self.lin_down(u)) + self.mlp_up(F.gelu(self.mlp_down(u)))

    def max_anchor_leak(self) -> float:
        Q = self.Q_anchor
        if Q.numel() == 0:
            return 0.0
        Qd = Q.double()
        leak_lin = float((self.lin_down.weight.detach().double() @ Qd).norm().item())
        leak_mlp = float((self.mlp_down.weight.detach().double() @ Qd).norm().item())
        return max(leak_lin, leak_mlp)


class KVSpokeDecoder(nn.Module):
    """Maps shared hub latent [B, T, k_hub] -> a model's (K, V) cache ([B, L, T, kd], [B, L, T, kd])."""

    def __init__(
        self,
        model_id: str,
        n_layers: int,
        kv_dim: int,
        k_hub: int = 256,
        n_groups: int = 4,
        hidden: int = 256,
        separate_kv_bands: bool = False,
    ) -> None:
        super().__init__()
        if k_hub % n_groups != 0:
            raise ValueError(f"k_hub ({k_hub}) must be divisible by n_groups ({n_groups})")
        self.model_id = model_id
        self.n_layers = n_layers
        self.kv_dim = kv_dim
        self.k_hub = k_hub
        self.n_groups = n_groups
        self.separate_kv_bands = separate_kv_bands
        self.groups = _layer_groups(n_layers, n_groups)
        self.blocks = _make_blocks(self.groups, separate_kv_bands)
        self.n_blocks = len(self.blocks)
        if k_hub % self.n_blocks != 0:
            raise ValueError(f"k_hub ({k_hub}) must be divisible by n_blocks ({self.n_blocks})")
        self.d_group = k_hub // self.n_blocks
        self.d_block = self.d_group

        self.res_blocks = nn.ModuleList()
        self.orth_banks = nn.ModuleList([nn.ModuleList() for _ in range(self.n_blocks)])
        for g, (lo, hi, kind) in enumerate(self.blocks):
            mult = 1 if kind in ("k", "v") else 2
            d_out = (hi - lo) * mult * kv_dim
            self.register_buffer(f"W{g}", torch.zeros(self.d_block, d_out))
            self.register_buffer(f"b{g}", torch.zeros(d_out))
            self.res_blocks.append(_ResidualMLP(self.d_block, d_out, hidden=hidden))

    def add_orthogonal_bank(self, Q_anchors: list[torch.Tensor], delta_r: int = 64) -> list[_OrthogonalResidualAdapter]:
        added: list[_OrthogonalResidualAdapter] = []
        dev = getattr(self, "W0").device
        for g, (lo, hi, kind) in enumerate(self.blocks):
            mult = 1 if kind in ("k", "v") else 2
            d_out = (hi - lo) * mult * self.kv_dim
            adapter = _OrthogonalResidualAdapter(self.d_block + 1, d_out, delta_r=delta_r, Q_anchor=Q_anchors[g]).to(dev)
            self.orth_banks[g].append(adapter)
            added.append(adapter)
        return added

    def forward(self, z: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor]:
        ks, vs = [], []
        zf = z.float()
        for g, (lo, hi, kind) in enumerate(self.blocks):
            zg = zf[:, :, g * self.d_block:(g + 1) * self.d_block]
            flat = zg @ getattr(self, f"W{g}") + getattr(self, f"b{g}") + self.res_blocks[g](zg)
            for bank in self.orth_banks[g]:
                flat = flat + bank(zg)
            if kind == "k":
                ks.append(_unflatten_kv_single(flat, lo, hi, self.kv_dim))
            elif kind == "v":
                vs.append(_unflatten_kv_single(flat, lo, hi, self.kv_dim))
            else:
                kg, vg = _unflatten_kv_group(flat, lo, hi, self.kv_dim)
                ks.append(kg)
                vs.append(vg)
        return torch.cat(ks, dim=1), torch.cat(vs, dim=1)


def _solve_ridge(X: torch.Tensor, Y: torch.Tensor, lam_rel: float = 1e-2) -> tuple[torch.Tensor, torch.Tensor, torch.Tensor, torch.Tensor]:
    """Float64 centered+scaled ridge regression: Y ~ ((X - c) / xs) @ W + b (Woodbury dual when n < d)."""
    use_cuda = X.device.type == "cuda"
    X64 = X.reshape(-1, X.shape[-1]).double() if use_cuda else X.reshape(-1, X.shape[-1]).double().cpu()
    Y64 = Y.reshape(-1, Y.shape[-1]).double() if use_cuda else Y.reshape(-1, Y.shape[-1]).double().cpu()
    n, d = X64.shape
    mx = X64.mean(0)
    my = Y64.mean(0)
    xs = X64.std(0, unbiased=False).clamp_min(1e-6)
    Xn = (X64 - mx) / xs
    Yc = Y64 - my
    # diag(Xn^T Xn).mean() == ||Xn||_F^2 / d == n (since each column has variance ~1)
    frob_sq = (Xn * Xn).sum()
    lam = lam_rel * (frob_sq / max(1, d)).clamp_min(1e-6)
    if n < d:
        xxt = Xn @ Xn.T
        eye_n = torch.eye(n, dtype=torch.float64, device=X64.device)
        alpha = torch.linalg.solve(xxt + lam * eye_n, Yc)
        W = Xn.T @ alpha
    else:
        xtx = Xn.T @ Xn
        xty = Xn.T @ Yc
        eye_d = torch.eye(d, dtype=torch.float64, device=X64.device)
        W = torch.linalg.solve(xtx + lam * eye_d, xty)
    return W.float().cpu(), mx.float().cpu(), xs.float().cpu(), my.float().cpu()


class UniversalKVHub(nn.Module):
    """O(N) Shared Cross-Model KV-Cache Hub."""

    def __init__(
        self,
        k_hub: int = 256,
        n_groups: int = 4,
        hidden: int = 256,
        hub_id: str = "universal-kv-v1",
        separate_kv_bands: bool = False,
        n_depth_bands: int | None = None,
        k_per_band: int | None = None,
        variance_restore_max_gain: float = 1.0,
    ) -> None:
        super().__init__()
        if n_depth_bands is not None:
            n_groups = int(n_depth_bands)
        if k_per_band is not None:
            k_hub = int(n_groups) * int(k_per_band)
        self.k_hub = k_hub
        self.n_groups = n_groups
        self.n_depth_bands = n_groups
        self.separate_kv_bands = separate_kv_bands
        self.variance_restore_max_gain = float(variance_restore_max_gain)
        self.hidden = hidden
        self.hub_id = hub_id
        self.hub_id_hash = hashlib.sha256(hub_id.encode()).hexdigest()[:16]
        self.encoders = nn.ModuleDict()
        self.decoders = nn.ModuleDict()
        self.specs: dict[str, tuple[int, int]] = {}

    def register_model(self, model_id: str, n_layers: int, kv_dim: int, device: torch.device | str | None = None) -> None:
        self.specs[model_id] = (n_layers, kv_dim)
        enc = KVSpokeEncoder(
            model_id, n_layers, kv_dim, k_hub=self.k_hub, n_groups=self.n_groups,
            hidden=self.hidden, separate_kv_bands=self.separate_kv_bands,
        )
        dec = KVSpokeDecoder(
            model_id, n_layers, kv_dim, k_hub=self.k_hub, n_groups=self.n_groups,
            hidden=self.hidden, separate_kv_bands=self.separate_kv_bands,
        )
        if device is not None:
            enc = enc.to(device)
            dec = dec.to(device)
        self.encoders[model_id] = enc
        self.decoders[model_id] = dec

    def encode(self, model_id: str, kv: tuple[torch.Tensor, torch.Tensor]) -> torch.Tensor:
        return self.encoders[model_id](kv[0], kv[1])

    def decode(self, model_id: str, z: torch.Tensor) -> tuple[torch.Tensor, torch.Tensor]:
        return self.decoders[model_id](z)

    def translate(self, src_id: str, dst_id: str, kv: tuple[torch.Tensor, torch.Tensor]) -> tuple[torch.Tensor, torch.Tensor]:
        return self.decode(dst_id, self.encode(src_id, kv))

    @torch.no_grad()
    def fit_ridge_spokes(
        self,
        anchor_kv_caches: dict[str, tuple[torch.Tensor, torch.Tensor]],
        ridge_lam: float = 1e-2,
    ) -> dict[str, Any]:
        """Fit shared GCCA-style consensus hub latents + per-model Ridge spokes."""
        model_ids = list(anchor_kv_caches.keys())
        if len(model_ids) < 2:
            raise ValueError("fit_ridge_spokes requires at least 2 models")
        for mid in model_ids:
            k, _ = anchor_kv_caches[mid]
            if mid not in self.specs:
                self.register_model(mid, k.shape[1], k.shape[3], device=k.device)

        ref_enc = self.encoders[model_ids[0]]
        n_blocks = ref_enc.n_blocks
        d_b = ref_enc.d_block
        z_blocks = []
        ref_dev = next(iter(anchor_kv_caches.values()))[0].device
        for g in range(n_blocks):
            Xs_std = []
            for mid in model_ids:
                k, v = anchor_kv_caches[mid]
                lo, hi, kind = self.encoders[mid].blocks[g]
                mult = 1 if kind in ("k", "v") else 2
                xg = _flatten_block(k, v, lo, hi, kind).reshape(-1, (hi - lo) * mult * self.specs[mid][1]).float().to(ref_dev)
                xg_std = (xg - xg.mean(0)) / xg.std(0, unbiased=False).clamp_min(1e-6)
                # MAXVAR Whitened GCCA: ridge-whiten each model view so every canonical direction
                # has unit spectral weight regardless of model hidden/KV dimension (0.5B vs 8B vs 32B).
                n_tok_m, d_m = xg_std.shape
                if d_m <= n_tok_m:
                    cov = xg_std.T @ xg_std
                    evals, evecs = torch.linalg.eigh(cov)
                    lam_w = max(ridge_lam, 1e-4) * evals.mean().clamp_min(1e-6)
                    inv_sqrt = (evals.clamp_min(0.0) + lam_w).rsqrt()
                    u_m = (xg_std @ evecs) * inv_sqrt.unsqueeze(0)
                else:
                    gram_m = xg_std @ xg_std.T
                    evals, evecs = torch.linalg.eigh(gram_m)
                    lam_w = max(ridge_lam, 1e-4) * evals.mean().clamp_min(1e-6)
                    ev_pos = evals.clamp_min(0.0)
                    u_m = evecs * (ev_pos / (ev_pos + lam_w)).sqrt().unsqueeze(0)
                Xs_std.append(u_m)
            X_cat = torch.cat(Xs_std, dim=1)
            n_tok, d_tot = X_cat.shape
            k_take = min(d_b, n_tok, d_tot)
            if min(n_tok, d_tot) > 2048:
                # Randomized subspace SVD O(N * D * k) avoids 32k x 32k Gram blowup on large calibration sets
                q_sub = min(min(n_tok, d_tot), k_take + 64)
                U, _, _ = torch.svd_lowrank(X_cat, q=q_sub, niter=6)
                u_top = U[:, :k_take]
            elif d_tot > n_tok:
                gram = X_cat @ X_cat.T
                evals, evecs = torch.linalg.eigh(gram)
                pos = evals[-k_take:].flip(0) > 1e-8
                u_top = evecs[:, -k_take:].flip(1) * pos.to(evecs.dtype).unsqueeze(0)
            else:
                U, _, _ = torch.linalg.svd(X_cat, full_matrices=False)
                u_top = U[:, :k_take]
            Zg = torch.zeros(n_tok, d_b, dtype=torch.float32, device=ref_dev)
            Zg[:, :k_take] = u_top * math.sqrt(n_tok)
            z_blocks.append(Zg.cpu())

        B_sz, T_sz = next(iter(anchor_kv_caches.values()))[0].shape[0], next(iter(anchor_kv_caches.values()))[0].shape[2]
        Z_hub = torch.cat(z_blocks, dim=-1).view(B_sz, T_sz, self.k_hub)

        r2_by_model: dict[str, float] = {}
        for mid in model_ids:
            k, v = anchor_kv_caches[mid]
            dev = k.device
            self._fit_single_spoke_from_latents(mid, (k, v), Z_hub.to(dev), ridge_lam=ridge_lam)
            rk, rv = self.decode(mid, self.encode(mid, (k, v)))
            num = ((rk - k.float()) ** 2).sum() + ((rv - v.float()) ** 2).sum()
            den = ((k.float() - k.float().mean()) ** 2).sum() + ((v.float() - v.float().mean()) ** 2).sum()
            r2_by_model[mid] = float(1.0 - num / den.clamp_min(1e-8))
        return {"hub_latents": Z_hub, "r2_by_model": r2_by_model}

    @torch.no_grad()
    def _fit_single_spoke_from_latents(
        self,
        model_id: str,
        kv: tuple[torch.Tensor, torch.Tensor],
        hub_latents: torch.Tensor,
        ridge_lam: float = 1e-2,
    ) -> None:
        k, v = kv
        dev = k.device
        enc = self.encoders[model_id]
        dec = self.decoders[model_id]
        for g, (lo, hi, kind) in enumerate(enc.blocks):
            xg = _flatten_block(k, v, lo, hi, kind).float()
            zg = hub_latents[:, :, g * enc.d_block:(g + 1) * enc.d_block].float()
            W_e, c_e, xs_e, b_e = _solve_ridge(xg, zg, lam_rel=ridge_lam)
            getattr(enc, f"W{g}").copy_(W_e.to(dev))
            getattr(enc, f"c{g}").copy_(c_e.to(dev))
            getattr(enc, f"xs{g}").copy_(xs_e.to(dev))
            getattr(enc, f"b{g}").copy_(b_e.to(dev))

            W_d, c_d, xs_d, b_d = _solve_ridge(zg, xg, lam_rel=ridge_lam)
            # Fold centering/scaling into W_d, b_d since zg is already standardized
            W_d_eff = (W_d / xs_d[:, None]).to(dev)
            b_d_eff = (b_d - (c_d / xs_d) @ W_d).to(dev)
            if self.variance_restore_max_gain > 1.0:
                zg_flat = zg.reshape(-1, enc.d_block)
                xg_flat = xg.reshape(-1, xg.shape[-1])
                x_hat = zg_flat @ W_d_eff + b_d_eff
                std_true = xg_flat.std(0, unbiased=False).clamp_min(1e-6)
                std_pred = x_hat.std(0, unbiased=False).clamp_min(1e-6)
                gain = (std_true / std_pred).clamp(1.0, self.variance_restore_max_gain)
                my = xg_flat.mean(0)
                W_d_eff = W_d_eff * gain[None, :]
                b_d_eff = my + (b_d_eff - my) * gain
            getattr(dec, f"W{g}").copy_(W_d_eff)
            getattr(dec, f"b{g}").copy_(b_d_eff)

    @torch.no_grad()
    def fit_new_model_spoke(
        self,
        new_model_id: str,
        anchor_kv_caches: tuple[torch.Tensor, torch.Tensor],
        hub_latents: torch.Tensor | None = None,
        reference_model_id: str | None = None,
        reference_kv: tuple[torch.Tensor, torch.Tensor] | None = None,
        ridge_lam: float = 1e-2,
    ) -> float:
        """Onboard a (M+1)-th model in O(1) without touching any existing model spoke."""
        k, v = anchor_kv_caches
        if new_model_id not in self.specs:
            self.register_model(new_model_id, k.shape[1], k.shape[3], device=k.device)
        if hub_latents is None:
            if reference_model_id is None or reference_kv is None:
                raise ValueError("Provide either hub_latents or (reference_model_id, reference_kv)")
            hub_latents = self.encode(reference_model_id, reference_kv)
        self._fit_single_spoke_from_latents(new_model_id, (k, v), hub_latents.to(k.device), ridge_lam=ridge_lam)
        rk, rv = self.decode(new_model_id, hub_latents.to(k.device))
        num = ((rk - k.float()) ** 2).sum() + ((rv - v.float()) ** 2).sum()
        den = ((k.float() - k.float().mean()) ** 2).sum() + ((v.float() - v.float().mean()) ** 2).sum()
        return float(1.0 - num / den.clamp_min(1e-8))

    @torch.enable_grad()
    def train_spokes_biorth(
        self,
        anchor_kv_caches: dict[str, tuple[torch.Tensor, torch.Tensor]],
        steps: int = 30,
        lr: float = 2e-2,
        key_weight: float = 2.0,
        rank: int = 16,
        batch_size: int | None = None,
    ) -> dict[str, Any]:
        """Refine residual MLP blocks using BiOrthNullSpaceOptimizer with key_weight."""
        params = [p for m in (self.encoders, self.decoders) for p in m.parameters() if p.requires_grad]
        opt = BiOrthNullSpaceOptimizer(params, lr=lr, rank=rank, weight_decay=0.0)
        losses = []
        mids = list(anchor_kv_caches.keys())
        n_total = next(iter(anchor_kv_caches.values()))[0].shape[0]
        dev = next(iter(self.decoders.values())).W0.device
        perm_gen = torch.Generator().manual_seed(0)
        for step_idx in range(steps):
            if batch_size is not None and batch_size < n_total:
                perm = torch.randperm(n_total, generator=perm_gen)
                batches = [perm[i : i + batch_size] for i in range(0, n_total, batch_size)]
            else:
                batches = [None]
            step_loss = 0.0
            for idx_b in batches:
                opt.zero_grad()
                total_loss = torch.zeros((), device=dev)
                sub_kv = (
                    {mid: (anchor_kv_caches[mid][0][idx_b].to(dev), anchor_kv_caches[mid][1][idx_b].to(dev)) for mid in mids}
                    if idx_b is not None
                    else {mid: (anchor_kv_caches[mid][0].to(dev), anchor_kv_caches[mid][1].to(dev)) for mid in mids}
                )
                latents = {mid: self.encode(mid, sub_kv[mid]) for mid in mids}
                z_mean = sum(latents.values()) / len(mids)
                for mid in mids:
                    tk, tv = sub_kv[mid]
                    pk, pv = self.decode(mid, z_mean)
                    k_loss = F.mse_loss(pk, tk.float())
                    v_loss = F.mse_loss(pv, tv.float())
                    total_loss = total_loss + (key_weight * k_loss + v_loss) / (key_weight + 1.0)
                    total_loss = total_loss + 0.1 * F.mse_loss(latents[mid], z_mean.detach())
                total_loss.backward()
                opt.step()
                step_loss += float(total_loss.item())
            losses.append(step_loss / max(1, len(batches)))
        return {"losses": losses, "skipped_nonfinite": opt.skipped_nonfinite_steps}

    @torch.enable_grad()
    def distill_receiver_spoke_kl(
        self,
        receiver_id: str,
        receiver_model: Any,
        receiver_dims: dict[str, int],
        sender_latents: list[torch.Tensor],
        real_kv: tuple[torch.Tensor, torch.Tensor],
        r_ids: torch.Tensor,
        c_ids: torch.Tensor,
        teacher_logits: torch.Tensor,
        logits_with_fn: Any,
        with_edge_fn: Any,
        masked_kl_fn: Any,
        edge_k: int = 4,
        steps: int = 80,
        batch_size: int = 4,
        grad_accum: int = 2,
        lr: float = 1.5e-2,
        rank: int = 16,
        mse_weight: float = 0.02,
    ) -> dict[str, Any]:
        """Stage-2 Teacher-KL distillation of receiver spoke decoder via BiOrthNullSpaceOptimizer."""
        dec = self.decoders[receiver_id]
        dev = next(dec.parameters()).device
        rk_all, rv_all = real_kv
        n_total = rk_all.shape[0]
        params = [p for blk in dec.res_blocks for p in blk.parameters() if p.requires_grad]
        opt = BiOrthNullSpaceOptimizer(params, lr=lr, rank=rank, weight_decay=0.0)
        losses: list[float] = []
        bs = min(batch_size, n_total)
        batch_gen = torch.Generator().manual_seed(0)
        for step_idx in range(steps):
            opt.zero_grad()
            step_loss = 0.0
            for acc_i in range(grad_accum):
                idx = torch.randint(0, n_total, (bs,), generator=batch_gen)
                z_src = sender_latents[(step_idx + acc_i) % len(sender_latents)][idx].to(dev)
                rk_b = rk_all[idx].to(dev)
                rv_b = rv_all[idx].to(dev)
                r_ids_b = r_ids[idx].to(dev)
                c_ids_b = c_ids[idx].to(dev)
                r_mask_b = torch.ones_like(r_ids_b, dtype=torch.bool)
                c_mask_b = torch.ones_like(c_ids_b, dtype=torch.bool)
                bt = {"r_ids": r_ids_b, "r_mask": r_mask_b, "c_ids": c_ids_b, "c_mask": c_mask_b}
                ctx_mask, ids, in_mask, score = with_edge_fn(bt, edge_k)
                pk, pv = dec(z_src)
                logits_mapped = logits_with_fn(
                    receiver_model,
                    (pk.to(rk_b.dtype), pv.to(rv_b.dtype)),
                    ctx_mask,
                    ids,
                    in_mask,
                    receiver_dims,
                    real_first=(rk_b, rv_b),
                )
                kl_loss = masked_kl_fn(logits_mapped, teacher_logits[idx].to(dev), score)
                if mse_weight > 0.0:
                    mse_loss = (
                        2.0 * F.mse_loss(pk[:, :, 1:], rk_b[:, :, 1:].float())
                        + F.mse_loss(pv[:, :, 1:], rv_b[:, :, 1:].float())
                    ) / 3.0
                    loss = (kl_loss + mse_weight * mse_loss) / grad_accum
                else:
                    loss = kl_loss / grad_accum
                loss.backward()
                step_loss += float(kl_loss.item()) / grad_accum
            opt.step()
            losses.append(step_loss)
        return {"losses": losses, "skipped_nonfinite": opt.skipped_nonfinite_steps}


# ---------------------------------------------------------------------------
# 3. Continual Adaptation & Dual Anytime Gate Certification
# ---------------------------------------------------------------------------

@dataclass
class DualAnytimeGate:
    max_replay_kl: float = 0.02
    min_plasticity_ratio: float = 0.85
    max_orth_leak: float = 1e-5

    def evaluate(
        self,
        replay_kl: float,
        plasticity_ratio: float,
        max_orth_leak: float,
        skipped_nonfinite: int,
        task_a_loss_before: float,
        task_a_loss_after: float,
        task_b_gain: float,
        unconstrained_task_b_gain: float,
    ) -> "ContinualGateReceipt":
        if max_orth_leak > self.max_orth_leak:
            verdict: Literal["KEEP", "REJECT_DRIFT", "REJECT_PLASTICITY_STARVED", "REJECT_ORTH_LEAK"] = "REJECT_ORTH_LEAK"
            promoted = False
        elif replay_kl > self.max_replay_kl:
            verdict = "REJECT_DRIFT"
            promoted = False
        elif plasticity_ratio < self.min_plasticity_ratio:
            verdict = "REJECT_PLASTICITY_STARVED"
            promoted = False
        else:
            verdict = "KEEP"
            promoted = True
        return ContinualGateReceipt(
            promoted=promoted,
            verdict=verdict,
            replay_kl=float(replay_kl),
            plasticity_ratio=float(plasticity_ratio),
            max_orth_leak=float(max_orth_leak),
            skipped_nonfinite=int(skipped_nonfinite),
            task_a_loss_before=float(task_a_loss_before),
            task_a_loss_after=float(task_a_loss_after),
            task_b_gain=float(task_b_gain),
            unconstrained_task_b_gain=float(unconstrained_task_b_gain),
        )


@dataclass
class ContinualGateReceipt:
    promoted: bool
    verdict: Literal["KEEP", "REJECT_DRIFT", "REJECT_PLASTICITY_STARVED", "REJECT_ORTH_LEAK"]
    replay_kl: float
    plasticity_ratio: float
    max_orth_leak: float
    skipped_nonfinite: int
    task_a_loss_before: float
    task_a_loss_after: float
    task_b_gain: float
    unconstrained_task_b_gain: float


def _proxy_kl_from_kv(pred_k: torch.Tensor, pred_v: torch.Tensor, ref_k: torch.Tensor, ref_v: torch.Tensor, proj_head: torch.Tensor) -> float:
    """Compute symmetric KL on next-token logit proxies induced by predicted vs reference KV."""
    # Pool across layers/tokens into a compact distribution proxy [B*T, V]
    pk = pred_k.float().mean(1).reshape(-1, pred_k.shape[-1])
    rk = ref_k.float().mean(1).reshape(-1, ref_k.shape[-1])
    pv = pred_v.float().mean(1).reshape(-1, pred_v.shape[-1])
    rv = ref_v.float().mean(1).reshape(-1, ref_v.shape[-1])
    p_feat = torch.cat([pk, pv], dim=-1)
    r_feat = torch.cat([rk, rv], dim=-1)
    p_log = F.log_softmax(p_feat @ proj_head, dim=-1)
    r_log = F.log_softmax(r_feat @ proj_head, dim=-1)
    kl = (r_log.exp() * (r_log - p_log)).sum(dim=-1).mean()
    return float(kl.clamp_min(0.0).item())


@torch.enable_grad()
def continual_adapt_spoke(
    hub: UniversalKVHub,
    model_id: str,
    task_a_anchors: tuple[torch.Tensor, torch.Tensor],
    task_b_caches: tuple[torch.Tensor, torch.Tensor],
    k_rep: int | None = None,
    mode: Literal["nullspace", "expandable_nullspace", "unconstrained", "saturated_q"] = "nullspace",
    steps: int = 25,
    lr: float = 3e-2,
    rank: int = 16,
    delta_r: int = 64,
    anchor_tail_damp: float = 4.0,
    key_weight: float = 2.0,
    gate: DualAnytimeGate | None = None,
    unconstrained_task_b_gain: float | None = None,
) -> ContinualGateReceipt:
    """Adapt a spoke decoder on Task-B while protecting Task-A anchors via NullSpace-Echelon."""
    gate = gate or DualAnytimeGate()
    dec = hub.decoders[model_id]
    ak, av = task_a_anchors
    bk, bv = task_b_caches

    with torch.no_grad():
        z_a = hub.encode(model_id, (ak, av))
        z_b = hub.encode(model_id, (bk, bv))
        ref_ak, ref_av = dec(z_a)
        gen = torch.Generator(device=ak.device).manual_seed(42)
        proj_head = torch.randn(2 * ak.shape[-1], 32, generator=gen, device=ak.device, dtype=torch.float32) * 0.5

    def _kv_loss(pk: torch.Tensor, pv: torch.Tensor, tk: torch.Tensor, tv: torch.Tensor) -> torch.Tensor:
        return (key_weight * F.mse_loss(pk, tk.float()) + F.mse_loss(pv, tv.float())) / (key_weight + 1.0)

    with torch.no_grad():
        task_a_before = float(_kv_loss(*dec(z_a), ak, av).item())
        task_b_before = float(_kv_loss(*dec(z_b), bk, bv).item())

    # If unconstrained baseline gain is not provided, measure it on a temporary copy
    if unconstrained_task_b_gain is None:
        if mode == "unconstrained":
            pass
        else:
            hub_tmp = copy.deepcopy(hub)
            rec_tmp = continual_adapt_spoke(
                hub_tmp, model_id, task_a_anchors, task_b_caches,
                k_rep=0, mode="unconstrained", steps=steps, lr=lr, rank=rank,
                key_weight=key_weight, gate=gate, unconstrained_task_b_gain=1.0,
            )
            unconstrained_task_b_gain = max(rec_tmp.task_b_gain, 1e-6)

    d_g = dec.d_block
    if mode == "expandable_nullspace":
        # Allocate +delta_r orthogonal residual bank projected strictly onto (I - Q_anchor Q_anchor^T)
        # in homogeneous coordinates [z_g, 1] so Task-A affine span stays invariant while Task-B
        # captures both affine mean shifts and nonlinear residual structure.
        Q_hom_list: list[torch.Tensor] = []
        k_hom = k_rep if k_rep is not None else max(4, min(32, delta_r // 2, int(0.20 * (d_g + 1))))
        with torch.no_grad():
            base_bk, base_bv = dec(z_b)
            for g in range(dec.n_blocks):
                zg_a = z_a[:, :, g * d_g:(g + 1) * d_g].float()
                ones_a = torch.ones(*zg_a.shape[:-1], 1, device=zg_a.device, dtype=torch.float32)
                zh_a = torch.cat([zg_a, ones_a], dim=-1)
                Q_hom = extract_orthonormal_basis(zh_a, k_rep=k_hom)
                Q_hom_list.append(Q_hom)

        added_banks = dec.add_orthogonal_bank(Q_hom_list, delta_r=delta_r)

        # Closed-form anchor-damped SVD rank-delta_r warm-start on orthogonalized Task-B residuals
        with torch.no_grad():
            for g, (lo, hi, kind) in enumerate(dec.blocks):
                bank = added_banks[g]
                zg_a = z_a[:, :, g * d_g:(g + 1) * d_g].float()
                zg_b = z_b[:, :, g * d_g:(g + 1) * d_g].float()
                ua = bank.project_orth(zg_a).reshape(-1, d_g + 1).double().cpu()
                ub = bank.project_orth(zg_b).reshape(-1, d_g + 1).double().cpu()
                tgt_flat = _flatten_block(bk, bv, lo, hi, kind).float()
                base_flat = _flatten_block(base_bk, base_bv, lo, hi, kind).float()
                res_b = (tgt_flat - base_flat).reshape(-1, tgt_flat.shape[-1]).double().cpu()

                gram = ub.T @ ub + anchor_tail_damp * (ua.T @ ua)
                lam = 1e-2 * gram.diagonal().mean().clamp_min(1e-6)
                W_full = torch.linalg.solve(gram + lam * torch.eye(d_g + 1, dtype=torch.float64), ub.T @ res_b)
                # Factor W_full ([d_g+1, d_out]) into rank-delta_r (lin_down, lin_up)
                U_w, S_w, Vh_w = torch.linalg.svd(W_full, full_matrices=False)
                r_take = min(delta_r, S_w.shape[0])
                s_sqrt = S_w[:r_take].sqrt()
                # Project U_w strictly into nullspace of Q_anchor in FP64 so ||lin_down @ Q||_F < 1e-7
                Qd = bank.Q_anchor.double().cpu()
                U_take = U_w[:, :r_take]
                if Qd.numel() > 0:
                    U_take = U_take - Qd @ (Qd.T @ U_take)
                    U_take = U_take - Qd @ (Qd.T @ U_take)
                bank.lin_down.weight.zero_()
                bank.lin_up.weight.zero_()
                bank.lin_down.weight[:r_take].copy_((U_take * s_sqrt.unsqueeze(0)).T.float().to(zg_b.device))
                bank.lin_up.weight[:, :r_take].copy_((Vh_w[:r_take, :].T * s_sqrt.unsqueeze(0)).float().to(zg_b.device))
                if Qd.numel() > 0:
                    md = bank.mlp_down.weight.data.double().cpu()
                    md = md - (md @ Qd) @ Qd.T
                    md = md - (md @ Qd) @ Qd.T
                    bank.mlp_down.weight.data.copy_(md.float().to(zg_b.device))

        adapt_params = [
            p
            for bank in added_banks
            for p in (bank.mlp_down.weight, bank.mlp_up.weight)
        ]
        bank_replay_bases = {id(bank.mlp_down.weight): bank.Q_anchor for bank in added_banks}
        opt = BiOrthNullSpaceOptimizer(
            adapt_params, lr=lr, rank=min(rank, delta_r), weight_decay=0.0, replay_bases=bank_replay_bases
        )
        for _ in range(steps):
            opt.zero_grad()
            pk_b, pv_b = dec(z_b)
            pk_a_cur, pv_a_cur = dec(z_a)
            loss_b = _kv_loss(pk_b, pv_b, bk, bv) + anchor_tail_damp * _kv_loss(pk_a_cur, pv_a_cur, ref_ak, ref_av)
            loss_b.backward()
            opt.step()

        with torch.no_grad():
            for bank in added_banks:
                Qd = bank.Q_anchor.double()
                if Qd.numel() > 0:
                    md = bank.mlp_down.weight.data.double()
                    md = md - (md @ Qd) @ Qd.T
                    bank.mlp_down.weight.data.copy_(md.float())
            pk_a, pv_a = dec(z_a)
            task_a_after = float(_kv_loss(pk_a, pv_a, ak, av).item())
            replay_kl = _proxy_kl_from_kv(pk_a, pv_a, ref_ak, ref_av, proj_head)
            task_b_after = float(_kv_loss(*dec(z_b), bk, bv).item())
            task_b_gain = max(0.0, task_b_before - task_b_after)
            max_leak = max(bank.max_anchor_leak() for bank in added_banks)

        plasticity_ratio = task_b_gain / max(unconstrained_task_b_gain or 1e-6, 1e-6)
        receipt = gate.evaluate(
            replay_kl=replay_kl,
            plasticity_ratio=plasticity_ratio,
            max_orth_leak=max_leak,
            skipped_nonfinite=opt.skipped_nonfinite_steps,
            task_a_loss_before=task_a_before,
            task_a_loss_after=task_a_after,
            task_b_gain=task_b_gain,
            unconstrained_task_b_gain=float(unconstrained_task_b_gain or 0.0),
        )
        if not receipt.promoted:
            for g in range(dec.n_blocks):
                del dec.orth_banks[g][-1]
        return receipt

    # Build orthonormal basis Q per group on z_a (for w_in) and gelu(w_in(z_a)) (for w_out)
    replay_bases: dict[int, torch.Tensor] = {}
    d_g = dec.d_group
    if mode != "unconstrained":
        for g, blk in enumerate(dec.res_blocks):
            zg_a = z_a[:, :, g * d_g:(g + 1) * d_g]
            if k_rep is None:
                k_in = int(0.95 * d_g) if mode == "saturated_q" else max(1, int(0.25 * d_g))
                k_out = int(0.95 * blk.w_out.in_features) if mode == "saturated_q" else max(1, int(0.25 * blk.w_out.in_features))
            else:
                k_in = k_rep
                k_out = k_rep
            Q_in = extract_orthonormal_basis(zg_a, k_rep=k_in)
            with torch.no_grad():
                h_a = F.gelu(blk.w_in(zg_a))
            Q_out = extract_orthonormal_basis(h_a, k_rep=k_out)
            replay_bases[id(blk.w_in.weight)] = Q_in
            replay_bases[id(blk.w_out.weight)] = Q_out

    # Snapshot initial weights to measure exact orthogonal leak ||Delta_W @ Q||_F
    w_in_init = {g: blk.w_in.weight.detach().clone() for g, blk in enumerate(dec.res_blocks)}
    w_out_init = {g: blk.w_out.weight.detach().clone() for g, blk in enumerate(dec.res_blocks)}
    b_in_init = {g: blk.w_in.bias.detach().clone() for g, blk in enumerate(dec.res_blocks) if blk.w_in.bias is not None}
    b_out_init = {g: blk.w_out.bias.detach().clone() for g, blk in enumerate(dec.res_blocks) if blk.w_out.bias is not None}

    # Only adapt decoder residual blocks (and freeze biases under nullspace protection so Task-A stays invariant)
    adapt_params = []
    for blk in dec.res_blocks:
        adapt_params.append(blk.w_in.weight)
        adapt_params.append(blk.w_out.weight)
        if mode == "unconstrained":
            adapt_params.append(blk.w_in.bias)
            adapt_params.append(blk.w_out.bias)

    opt = BiOrthNullSpaceOptimizer(
        adapt_params, lr=lr, rank=rank, replay_bases=replay_bases, weight_decay=0.0,
    )
    for _ in range(steps):
        opt.zero_grad()
        pk_b, pv_b = dec(z_b)
        loss_b = _kv_loss(pk_b, pv_b, bk, bv)
        loss_b.backward()
        opt.step()

    with torch.no_grad():
        pk_a, pv_a = dec(z_a)
        task_a_after = float(_kv_loss(pk_a, pv_a, ak, av).item())
        replay_kl = _proxy_kl_from_kv(pk_a, pv_a, ref_ak, ref_av, proj_head)
        task_b_after = float(_kv_loss(*dec(z_b), bk, bv).item())
        task_b_gain = max(0.0, task_b_before - task_b_after)

        max_leak = 0.0
        for g, blk in enumerate(dec.res_blocks):
            for w_cur, w0 in ((blk.w_in.weight, w_in_init[g]), (blk.w_out.weight, w_out_init[g])):
                Q_g = replay_bases.get(id(w_cur))
                if Q_g is not None and Q_g.numel() > 0:
                    delta_w = (w_cur.detach() - w0).float()
                    leak = float((delta_w @ Q_g.float().to(delta_w.device)).norm().item())
                    max_leak = max(max_leak, leak)

    if mode == "unconstrained" and unconstrained_task_b_gain is None:
        unconstrained_task_b_gain = max(task_b_gain, 1e-6)
    plasticity_ratio = task_b_gain / max(unconstrained_task_b_gain or 1e-6, 1e-6)

    receipt = gate.evaluate(
        replay_kl=replay_kl,
        plasticity_ratio=plasticity_ratio,
        max_orth_leak=max_leak,
        skipped_nonfinite=opt.skipped_nonfinite_steps,
        task_a_loss_before=task_a_before,
        task_a_loss_after=task_a_after,
        task_b_gain=task_b_gain,
        unconstrained_task_b_gain=float(unconstrained_task_b_gain or 0.0),
    )
    if not receipt.promoted:
        with torch.no_grad():
            for g, blk in enumerate(dec.res_blocks):
                blk.w_in.weight.copy_(w_in_init[g])
                blk.w_out.weight.copy_(w_out_init[g])
                if g in b_in_init and blk.w_in.bias is not None:
                    blk.w_in.bias.copy_(b_in_init[g])
                if g in b_out_init and blk.w_out.bias is not None:
                    blk.w_out.bias.copy_(b_out_init[g])
    return receipt


# ---------------------------------------------------------------------------
# 4. ContinualTransceiverSidecar (PKV1 Wire Bridge + Commit-and-Challenge)
# ---------------------------------------------------------------------------

MAGIC_PKV1 = b"PKV1"


def _signed_pkv1_text(
    hub: str,
    src: str,
    n_tokens: int,
    k: int,
    scales_blake3: str,
    body_blake3: str,
    signer: str,
    commit: str | None = None,
) -> bytes:
    base = (
        f"playbox.pkv1.v1\nhub {hub}\nsrc {src}\nn_tokens {n_tokens}\n"
        f"k {k}\nscales {scales_blake3}\nbody {body_blake3}\nsigner {signer}\n"
    )
    if commit:
        base += f"commit {commit}\n"
    return base.encode()


@dataclass
class HubKVPacket:
    hub_id_hash: str
    sender_id: str
    n_tokens: int
    k_hub: int
    quantized_bytes: bytes
    scales: list[float]
    anchor_commit_sha256: str
    body_sha256: str
    magic: bytes = MAGIC_PKV1
    ed25519_sig: str | None = None
    signer: str | None = None
    scales_blake3: str | None = None
    body_blake3: str | None = None
    commit: str | None = None

    def sign(self, private_key: object, commit: str | None = None) -> "HubKVPacket":
        """Sign this PKV1 packet with a member's Ed25519 room key for `playbox-net` `Op::Latent` broadcast."""
        import blake3
        from cryptography.hazmat.primitives import serialization

        scales_f16 = torch.tensor(self.scales, dtype=torch.float16).numpy().tobytes()
        self.scales_blake3 = blake3.blake3(scales_f16).hexdigest()
        self.body_blake3 = blake3.blake3(self.quantized_bytes).hexdigest()
        self.commit = commit if commit is not None else self.anchor_commit_sha256
        self.signer = (
            private_key.public_key()
            .public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
            .hex()
        )
        msg = _signed_pkv1_text(
            self.hub_id_hash,
            self.sender_id,
            self.n_tokens,
            self.k_hub,
            self.scales_blake3,
            self.body_blake3,
            self.signer,
            self.commit,
        )
        self.ed25519_sig = private_key.sign(msg).hex()
        return self

    def verify_signature(self, trusted_signers: set[str] | None = None) -> bool:
        """Verify the Ed25519 signature and BLAKE3 payload hashes (matching `crates/playbox-net/src/latent.rs`)."""
        import blake3
        from cryptography.exceptions import InvalidSignature
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey

        if not self.signer or not self.ed25519_sig or not self.scales_blake3 or not self.body_blake3:
            raise ValueError("PKV1 packet is missing room signature metadata")
        if trusted_signers is not None and self.signer not in trusted_signers:
            raise ValueError("PKV1 signer is not in trusted_signers")
        scales_f16 = torch.tensor(self.scales, dtype=torch.float16).numpy().tobytes()
        if blake3.blake3(scales_f16).hexdigest() != self.scales_blake3:
            raise ValueError("PKV1 scales_blake3 mismatch")
        if blake3.blake3(self.quantized_bytes).hexdigest() != self.body_blake3:
            raise ValueError("PKV1 body_blake3 mismatch")
        commit = self.commit if self.commit is not None else self.anchor_commit_sha256
        msg = _signed_pkv1_text(
            self.hub_id_hash,
            self.sender_id,
            self.n_tokens,
            self.k_hub,
            self.scales_blake3,
            self.body_blake3,
            self.signer,
            commit,
        )
        try:
            Ed25519PublicKey.from_public_bytes(bytes.fromhex(self.signer)).verify(
                bytes.fromhex(self.ed25519_sig),
                msg,
            )
        except (ValueError, InvalidSignature) as exc:
            raise ValueError("invalid PKV1 Ed25519 signature") from exc
        return True

    def to_bytes(self) -> bytes:
        scales_f16 = torch.tensor(self.scales, dtype=torch.float16).numpy().tobytes()
        head = {
            "hub_id_hash": self.hub_id_hash,
            "sender_id": self.sender_id,
            "n_tokens": self.n_tokens,
            "k_hub": self.k_hub,
            "anchor_commit_sha256": self.anchor_commit_sha256,
            "body_sha256": self.body_sha256,
        }
        if self.ed25519_sig is not None:
            head["ed25519_sig"] = self.ed25519_sig
        if self.signer is not None:
            head["signer"] = self.signer
        if self.scales_blake3 is not None:
            head["scales_blake3"] = self.scales_blake3
        if self.body_blake3 is not None:
            head["body_blake3"] = self.body_blake3
        if self.commit is not None:
            head["commit"] = self.commit
        hb = json.dumps(head, sort_keys=True, separators=(",", ":")).encode()
        return self.magic + struct.pack(">I", len(hb)) + hb + scales_f16 + self.quantized_bytes

    @classmethod
    def from_bytes(cls, blob: bytes) -> "HubKVPacket":
        if len(blob) < 8 or blob[:4] != MAGIC_PKV1:
            raise ValueError("not a PKV1 packet")
        (hlen,) = struct.unpack(">I", blob[4:8])
        if hlen > len(blob) - 8:
            raise ValueError("truncated PKV1 header")
        head = json.loads(blob[8:8 + hlen].decode())
        n_tokens = int(head["n_tokens"])
        k_hub = int(head["k_hub"])
        scales_bytes = n_tokens * 2
        rest = blob[8 + hlen:]
        if len(rest) != scales_bytes + n_tokens * k_hub:
            raise ValueError("PKV1 payload length mismatch")
        scales_arr = torch.frombuffer(bytearray(rest[:scales_bytes]), dtype=torch.float16).float().tolist()
        qbytes = rest[scales_bytes:]
        return cls(
            hub_id_hash=head["hub_id_hash"],
            sender_id=head["sender_id"],
            n_tokens=n_tokens,
            k_hub=k_hub,
            quantized_bytes=qbytes,
            scales=scales_arr,
            anchor_commit_sha256=head["anchor_commit_sha256"],
            body_sha256=head["body_sha256"],
            ed25519_sig=head.get("ed25519_sig"),
            signer=head.get("signer"),
            scales_blake3=head.get("scales_blake3"),
            body_blake3=head.get("body_blake3"),
            commit=head.get("commit"),
        )


class ContinualTransceiverSidecar:
    """Bridges closed-model intent/caches to N heterogeneous open-weights worker KV caches."""

    def __init__(self, hub: UniversalKVHub, max_token_norm: float = 100.0) -> None:
        self.hub = hub
        self.max_token_norm = max_token_norm

    def encode_planner_intent(
        self,
        sender_id: str,
        planner_kv: tuple[torch.Tensor, torch.Tensor],
        salt_hex: str = "00" * 16,
    ) -> tuple[HubKVPacket, torch.Tensor]:
        """Encode planner KV [1, L, T, kd] into quantized int8+FP16 PKV1 packet."""
        with torch.no_grad():
            z = self.hub.encode(sender_id, planner_kv).float()  # [B, T, k_hub]
        if z.shape[0] != 1:
            raise ValueError("encode_planner_intent expects batch size B=1")
        z_tok = z[0].cpu()  # [T, k_hub]
        n_tokens, k_hub = z_tok.shape
        scales_t = z_tok.abs().max(dim=-1).values.clamp_min(1e-8) / 127.0
        scales_f16 = scales_t.to(torch.float16)
        scales_eff = scales_f16.float().clamp_min(1e-8)
        q = torch.clamp((z_tok / scales_eff[:, None]).round(), -127, 127).to(torch.int8)
        qbytes = q.numpy().tobytes()
        body_sha = hashlib.sha256(qbytes).hexdigest()
        commit_sha = hashlib.sha256(salt_hex.encode() + qbytes).hexdigest()
        pkt = HubKVPacket(
            hub_id_hash=self.hub.hub_id_hash,
            sender_id=sender_id,
            n_tokens=n_tokens,
            k_hub=k_hub,
            quantized_bytes=qbytes,
            scales=scales_f16.float().tolist(),
            anchor_commit_sha256=commit_sha,
            body_sha256=body_sha,
        )
        return pkt, z

    def dequantize_packet(self, packet: HubKVPacket) -> torch.Tensor:
        """Validate packet integrity + receiver-side spectral/norm cap and dequantize."""
        if packet.magic != MAGIC_PKV1:
            raise ValueError("invalid PKV1 magic")
        if packet.hub_id_hash != self.hub.hub_id_hash:
            raise ValueError("packet hub_id_hash mismatch")
        if packet.k_hub != self.hub.k_hub:
            raise ValueError("packet k_hub mismatch")
        if len(packet.quantized_bytes) != packet.n_tokens * packet.k_hub:
            raise ValueError("packet body length mismatch")
        if hashlib.sha256(packet.quantized_bytes).hexdigest() != packet.body_sha256:
            raise ValueError("packet body_sha256 mismatch")
        scales = torch.tensor(packet.scales, dtype=torch.float32)
        if not bool(torch.isfinite(scales).all()) or bool((scales <= 0).any()):
            raise ValueError("non-finite or non-positive scale in packet")
        q = torch.frombuffer(bytearray(packet.quantized_bytes), dtype=torch.int8).view(packet.n_tokens, packet.k_hub).float()
        z_tok = q * scales[:, None]
        tok_norms = z_tok.norm(dim=-1)
        if float(tok_norms.max().item()) > self.max_token_norm:
            raise ValueError(f"oversized token norm {float(tok_norms.max().item()):.2f} > cap {self.max_token_norm}")
        return z_tok.unsqueeze(0)  # [1, T, k_hub]

    def verify_anchor_challenge(
        self,
        packet: HubKVPacket,
        revealed_hub_tensor: torch.Tensor,
        min_cosine: float = 0.85,
    ) -> bool:
        """Commit-and-challenge check catching forged/lying payloads."""
        try:
            z_pkt = self.dequantize_packet(packet)
        except ValueError:
            return False
        rev = revealed_hub_tensor.detach().float().cpu()
        if not bool(torch.isfinite(rev).all()):
            return False
        if rev.reshape(-1).shape != z_pkt.reshape(-1).shape:
            return False
        cos = F.cosine_similarity(z_pkt.reshape(1, -1), rev.reshape(1, -1)).item()
        return bool(cos >= min_cosine)

    def decode_for_worker(self, worker_id: str, packet: HubKVPacket) -> tuple[torch.Tensor, torch.Tensor]:
        """Decode verified PKV1 packet directly into worker KV shape (zero prompt re-prefill)."""
        z_pkt = self.dequantize_packet(packet)
        dev = next(self.hub.decoders[worker_id].parameters()).device
        with torch.no_grad():
            return self.hub.decode(worker_id, z_pkt.to(dev))

    def measure_fleet_savings(self, packet: HubKVPacket, worker_ids: list[str]) -> dict[str, float]:
        """Measure wire compression vs raw FP32 KV caches and re-prefill FLOPs saved."""
        wire_bytes = len(packet.to_bytes())
        raw_fp32_bytes = 0
        for wid in worker_ids:
            nl, kd = self.hub.specs[wid]
            raw_fp32_bytes += 2 * nl * packet.n_tokens * kd * 4
        avg_raw_per_worker = raw_fp32_bytes / max(1, len(worker_ids))
        return {
            "wire_bytes": float(wire_bytes),
            "raw_fp32_bytes_fleet": float(raw_fp32_bytes),
            "avg_raw_fp32_bytes_per_worker": float(avg_raw_per_worker),
            "compression_ratio_vs_single_fp32": float(avg_raw_per_worker / max(1, wire_bytes)),
            "compression_ratio_fleet": float(raw_fp32_bytes / max(1, wire_bytes)),
        }

    def broadcast_to_room(
        self,
        member: object,
        private_key: object,
        sender_id: str,
        planner_kv: tuple[torch.Tensor, torch.Tensor],
        salt_hex: str = "00" * 16,
        commit: str | None = None,
    ) -> tuple[int, HubKVPacket, torch.Tensor]:
        """Encode planner KV, sign PKV1 with the member's Ed25519 key, and post via `playbox-net` room `Op::Latent`."""
        pkt, z_true = self.encode_planner_intent(sender_id, planner_kv, salt_hex=salt_hex)
        pkt.sign(private_key, commit=commit)
        seq = member.send(pkt.to_bytes())
        return seq, pkt, z_true

    def pull_and_decode_from_room(
        self,
        member: object,
        worker_id: str,
        since: int = 0,
        trusted_signers: set[str] | None = None,
    ) -> tuple[list[tuple[int, HubKVPacket, tuple[torch.Tensor, torch.Tensor]]], int]:
        """Pull verified `PKV1` envelopes from a `playbox-net` room and decode each into `worker_id` KV tensors."""
        items, next_cursor = member.pull(self.hub.hub_id_hash, since=since)
        decoded: list[tuple[int, HubKVPacket, tuple[torch.Tensor, torch.Tensor]]] = []
        for it in items:
            pkt = HubKVPacket.from_bytes(it["envelope"])
            pkt.verify_signature(trusted_signers=trusted_signers)
            kv = self.decode_for_worker(worker_id, pkt)
            decoded.append((int(it["seq"]), pkt, kv))
        return decoded, int(next_cursor)
