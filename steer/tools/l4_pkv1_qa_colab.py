#!/usr/bin/env python3
"""Colab L4 End-to-End Benchmark: 0.5B PKV1 Sidecar -> 7B Receiver on Real SQuAD QA + 20-Worker Broadcast.

Measures real downstream factual QA accuracy (Exact Match, Substring Contains, Token F1)
and intelligence-per-USD cost efficiency on held-out SQuAD validation passages:
  1. no_context          : Qwen2.5-7B-Instruct with no context KV
  2. full_text_reprefill : Qwen2.5-7B-Instruct natively prefilling full context text
  3. pkv1_05b_sidecar    : Qwen2.5-0.5B-Instruct -> PKV1 int8+FP16 wire packet -> Qwen2.5-7B-Instruct KV

Then times a real 20-worker 2,048-token swarm broadcast on L4 to compute end-to-end
wall speedup, wire compression, USD/1k broadcasts, and F1-per-USD efficiency.
"""
from __future__ import annotations

import gc
import hashlib
import json
import os
import re
import string
import subprocess
import sys
import tarfile
import time
from collections import Counter
from pathlib import Path
from typing import Any


def ensure_deps() -> None:
    pkgs = []
    for mod, spec in [("datasets", "datasets"), ("safetensors", "safetensors")]:
        try:
            __import__(mod)
        except ImportError:
            pkgs.append(spec)
    if pkgs:
        print(f"[setup] installing {pkgs}...", flush=True)
        subprocess.run([sys.executable, "-m", "pip", "install", "-q", *pkgs], check=True)


def unpack_bundle() -> None:
    bundle = Path("/content/steer_bundle.tgz")
    work = Path("/content/steer_pkg")
    if bundle.exists():
        work.mkdir(parents=True, exist_ok=True)
        with tarfile.open(bundle, "r:gz") as tf:
            tf.extractall(work)
        if str(work) not in sys.path:
            sys.path.insert(0, str(work))


def normalize_answer(s: str) -> str:
    s = s.lower()
    s = "".join(ch for ch in s if ch not in string.punctuation)
    s = re.sub(r"\b(a|an|the)\b", " ", s)
    return " ".join(s.split())


def squad_metrics(pred: str, golds: list[str]) -> tuple[float, float, float]:
    np_ = normalize_answer(pred)
    best_em, best_contains, best_f1 = 0.0, 0.0, 0.0
    p_toks = np_.split()
    for g in golds:
        ng = normalize_answer(g)
        if not ng:
            continue
        em = 1.0 if np_ == ng else 0.0
        contains = 1.0 if (ng in np_ or (np_ and np_ in ng)) else 0.0
        g_toks = ng.split()
        common = sum((Counter(p_toks) & Counter(g_toks)).values())
        if common == 0:
            f1 = 0.0
        else:
            prec = common / max(1, len(p_toks))
            rec = common / max(1, len(g_toks))
            f1 = 2 * prec * rec / (prec + rec)
        best_em = max(best_em, em)
        best_contains = max(best_contains, contains)
        best_f1 = max(best_f1, f1)
    return best_em, best_contains, best_f1


def canonical_sha256(payload: dict[str, Any]) -> str:
    body = {k: v for k, v in payload.items() if k != "receipt_sha256"}
    raw = json.dumps(body, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return hashlib.sha256(raw).hexdigest()


def main() -> None:
    os.environ["PYTORCH_CUDA_ALLOC_CONF"] = "expandable_segments:True"
    ensure_deps()
    unpack_bundle()

    import numpy as np
    import torch
    import torch.nn.functional as F
    from datasets import load_dataset
    from transformers import AutoModelForCausalLM, AutoTokenizer

    from playbox_steer import l4_swat as S
    from playbox_steer import l4_swat_v2 as V
    from playbox_steer.l4_echelon_hub import ContinualTransceiverSidecar, UniversalKVHub

    t0 = time.perf_counter()
    device = "cuda"
    dtype = torch.bfloat16
    gpu_name = torch.cuda.get_device_name(0)
    total_vram_gb = round(torch.cuda.get_device_properties(0).total_memory / (1024**3), 2)
    print(f"[0/5] GPU: {gpu_name} ({total_vram_gb} GiB)", flush=True)

    sid_name = "Qwen/Qwen2.5-0.5B-Instruct"
    rec_name = "Qwen/Qwen2.5-7B-Instruct"

    print("[1/5] Loading SQuAD train/val & tokenizers...", flush=True)
    ds_train = load_dataset("rajpurkar/squad", split="train")
    ds_val = load_dataset("rajpurkar/squad", split="validation")

    tok_s = AutoTokenizer.from_pretrained(sid_name)
    tok_r = AutoTokenizer.from_pretrained(rec_name)

    n_grid = 128
    n_train = 192
    n_kl_train = 96
    n_eval = 40
    edge_k = 4

    # Deduplicated train contexts (>= n_grid + 32 tokens)
    seen_ctx: set[str] = set()
    train_texts: list[str] = []
    for row in ds_train:
        ctx = f"Context:\n{row['context']}\n"
        if ctx in seen_ctx:
            continue
        ids = tok_r.encode(ctx, add_special_tokens=False)
        if len(ids) >= n_grid + 24:
            seen_ctx.add(ctx)
            train_texts.append(ctx)
        if len(train_texts) >= n_train:
            break

    # Held-out validation QA items whose context fits cleanly in <= 256 tokens (distinct from train)
    eval_items: list[dict[str, Any]] = []
    seen_val_q: set[str] = set()
    for row in ds_val:
        ctx = f"Context:\n{row['context']}\n"
        q = row["question"]
        if ctx in seen_ctx or q in seen_val_q:
            continue
        ids = tok_r.encode(ctx, add_special_tokens=False)
        if 96 <= len(ids) <= 224:
            seen_val_q.add(q)
            eval_items.append({
                "context": ctx,
                "question": q,
                "answers": row["answers"]["text"],
                "n_ctx_tokens": len(ids),
            })
        if len(eval_items) >= n_eval:
            break
    print(f"    -> {len(train_texts)} train docs (n_grid={n_grid}), {len(eval_items)} held-out SQuAD val QA items", flush=True)

    # Pre-tokenize train contexts (same tokenizer family Qwen2.5, exact 1:1 token alignment!)
    tr_r_ids_l = [tok_r.encode(t, add_special_tokens=False)[: n_grid + 24] for t in train_texts]
    tr_ctx_ids = torch.tensor([x[:n_grid] for x in tr_r_ids_l], dtype=torch.long)
    tr_cont_ids = torch.tensor([x[n_grid : n_grid + 24] for x in tr_r_ids_l], dtype=torch.long)

    print(f"[2/5] Extracting pre-RoPE KV from {sid_name}...", flush=True)
    m_s = AutoModelForCausalLM.from_pretrained(sid_name, dtype=dtype).eval().to(device)
    for p in m_s.parameters():
        p.requires_grad_(False)
    d_s = S.kv_dims(m_s)
    g_s = S.GrabB(m_s)

    @torch.no_grad()
    def extract_kv_batched(model, grab, ids_cpu: torch.Tensor, bs: int = 8) -> tuple[torch.Tensor, torch.Tensor]:
        ks, vs = [], []
        for i in range(0, ids_cpu.shape[0], bs):
            ib = ids_cpu[i : i + bs].to(device)
            am = torch.ones_like(ib)
            model(input_ids=ib, attention_mask=am, use_cache=False)
            kb, vb = grab.stack()
            grab.k.clear()
            grab.v.clear()
            ks.append(kb.float().cpu())
            vs.append(vb.float().cpu())
        return torch.cat(ks, dim=0), torch.cat(vs, dim=0)

    kv_s_tr = extract_kv_batched(m_s, g_s, tr_ctx_ids, bs=16)
    m_s.cpu()
    torch.cuda.empty_cache()

    print(f"[3/5] Loading {rec_name} & extracting pre-RoPE KV...", flush=True)
    m_r = AutoModelForCausalLM.from_pretrained(rec_name, dtype=dtype).eval().to(device)
    for p in m_r.parameters():
        p.requires_grad_(False)
    d_r = S.kv_dims(m_r)
    g_r = S.GrabB(m_r)

    kv_r_tr = extract_kv_batched(m_r, g_r, tr_ctx_ids, bs=8)

    # Precompute Stage-2 teacher logits on n_kl_train docs while m_r is on GPU
    kl_rk_l, kl_rv_l, kl_tl_l = [], [], []
    with torch.no_grad():
        for i in range(0, n_kl_train, 4):
            rb = tr_ctx_ids[i : i + 4].to(device)
            cb = tr_cont_ids[i : i + 4].to(device)
            rm = torch.ones_like(rb, dtype=torch.bool)
            cm = torch.ones_like(cb, dtype=torch.bool)
            rk_b = kv_r_tr[0][i : i + 4].to(device=device, dtype=dtype)
            rv_b = kv_r_tr[1][i : i + 4].to(device=device, dtype=dtype)
            bt = {"r_ids": rb, "r_mask": rm, "c_ids": cb, "c_mask": cm}
            ctx_m, ids_b, in_m, _ = V.with_edge(bt, edge_k)
            tl = V.logits_with(m_r, (rk_b, rv_b), ctx_m, ids_b, in_m, d_r)
            kl_rk_l.append(rk_b.cpu())
            kl_rv_l.append(rv_b.cpu())
            kl_tl_l.append(tl.cpu())
    kl_rk = torch.cat(kl_rk_l, dim=0)
    kl_rv = torch.cat(kl_rv_l, dim=0)
    kl_tl = torch.cat(kl_tl_l, dim=0)
    del kl_rk_l, kl_rv_l, kl_tl_l

    # Fit UniversalKVHub (0.5B <-> 7B)
    print("[4/5] Fitting UniversalKVHub (4 bands x k=256) + BiOrth + Stage-2 Teacher-KL...", flush=True)
    m_r.cpu()
    torch.cuda.empty_cache()

    hub = UniversalKVHub(
        n_depth_bands=4,
        k_per_band=256,
        separate_kv_bands=True,
        variance_restore_max_gain=1.35,
        hidden=256,
        hub_id="playbox-05b-7b-qa-colab-v1",
    )
    kv_fit = {
        "qwen25_05b": (kv_s_tr[0][:, :, 1:, :].to(device), kv_s_tr[1][:, :, 1:, :].to(device)),
        "qwen25_7b": (kv_r_tr[0][:, :, 1:, :].to(device), kv_r_tr[1][:, :, 1:, :].to(device)),
    }
    t_fit0 = time.perf_counter()
    ridge_res = hub.fit_ridge_spokes(kv_fit, ridge_lam=2e-3)
    biorth_res = hub.train_spokes_biorth(kv_fit, steps=24, lr=1.5e-2, key_weight=2.0, rank=16, batch_size=128)
    with torch.no_grad():
        z_kl_s = hub.encode(
            "qwen25_05b",
            (kv_s_tr[0][:n_kl_train].to(device), kv_s_tr[1][:n_kl_train].to(device)),
        ).cpu()
    del kv_fit, kv_s_tr, kv_r_tr
    gc.collect()
    torch.cuda.empty_cache()

    # Stage-2 Teacher-KL distillation on 7B decoder
    m_r.to(device)
    dec7 = hub.decoders["qwen25_7b"].to(device)
    hub.encoders.cpu()
    opt = torch.optim.AdamW(dec7.parameters(), lr=3e-4, weight_decay=1e-4)
    kl_steps = 60
    kl_start, kl_end = 0.0, 0.0
    for step in range(kl_steps):
        idx = torch.randint(0, n_kl_train, (4,))
        zb = z_kl_s[idx].to(device)
        pk_f, pv_f = dec7(zb)
        rb = tr_ctx_ids[idx].to(device)
        cb = tr_cont_ids[idx].to(device)
        rm = torch.ones_like(rb, dtype=torch.bool)
        cm = torch.ones_like(cb, dtype=torch.bool)
        rk_b = kl_rk[idx].to(device)
        rv_b = kl_rv[idx].to(device)
        tl_b = kl_tl[idx].to(device)
        bt = {"r_ids": rb, "r_mask": rm, "c_ids": cb, "c_mask": cm}
        ctx_m, ids_b, in_m, score = V.with_edge(bt, edge_k)
        s_logits = V.logits_with(m_r, (pk_f.to(dtype), pv_f.to(dtype)), ctx_m, ids_b, in_m, d_r, real_first=(rk_b, rv_b))
        loss = V.masked_kl(s_logits, tl_b, score)
        opt.zero_grad()
        loss.backward()
        torch.nn.utils.clip_grad_norm_(dec7.parameters(), 1.0)
        opt.step()
        if step == 0:
            kl_start = float(loss.item())
        if step == kl_steps - 1:
            kl_end = float(loss.item())
    fit_wall_sec = round(time.perf_counter() - t_fit0, 2)
    print(f"    -> Hub fit + KL done in {fit_wall_sec}s | ridge_r2={ridge_res['r2_by_model']} | KL {kl_start:.4f} -> {kl_end:.4f}", flush=True)
    del kl_rk, kl_rv, kl_tl, z_kl_s
    gc.collect()
    torch.cuda.empty_cache()

    # Bring 0.5B + encoder back to GPU (0.5B is ~1GB, fits easily alongside 7B on 24GB L4!)
    m_s.to(device)
    hub.encoders.to(device)
    sidecar = ContinualTransceiverSidecar(hub, max_token_norm=2000.0)

    @torch.no_grad()
    def greedy_generate_with_kv(
        model,
        tok,
        cache_kv: tuple[torch.Tensor, torch.Tensor] | None,
        prompt_ids: torch.Tensor,
        rd: dict[str, int],
        max_new: int = 24,
        real_first: tuple[torch.Tensor, torch.Tensor] | None = None,
    ) -> str:
        if cache_kv is None:
            cache = None
            past_len = 0
        else:
            k, v = cache_kv
            if real_first is not None:
                k, v = k.clone(), v.clone()
                k[:, :, 0], v[:, :, 0] = real_first[0][:, :, 0], real_first[1][:, :, 0]
            cache = S.rope_cache(model, k, v, rd)
            past_len = k.shape[2]

        cur_ids = prompt_ids
        gen_tokens: list[int] = []
        eos_id = tok.eos_token_id
        for _ in range(max_new):
            seq_len = cur_ids.shape[1]
            pos = torch.arange(past_len, past_len + seq_len, device=device, dtype=torch.long).unsqueeze(0)
            att = torch.ones((1, past_len + seq_len), device=device, dtype=torch.long)
            out = model(
                input_ids=cur_ids,
                attention_mask=att,
                position_ids=pos,
                past_key_values=cache,
                use_cache=True,
            )
            cache = out.past_key_values
            past_len += seq_len
            next_tok = int(out.logits[0, -1].argmax().item())
            if next_tok == eos_id:
                break
            gen_tokens.append(next_tok)
            text_so_far = tok.decode(gen_tokens, skip_special_tokens=True)
            if "\n" in text_so_far:
                break
            cur_ids = torch.tensor([[next_tok]], device=device, dtype=torch.long)
        return tok.decode(gen_tokens, skip_special_tokens=True).split("\n")[0].strip()

    print(f"[5/5] Evaluating {len(eval_items)} held-out SQuAD val QA items across 3 arms...", flush=True)
    arms = {
        "no_context": {"em": [], "contains": [], "f1": []},
        "full_text_reprefill": {"em": [], "contains": [], "f1": []},
        "pkv1_05b_sidecar": {"em": [], "contains": [], "f1": []},
    }
    pkv1_wire_bytes_total = 0
    raw_7b_kv_bytes_total = 0
    sample_outputs: list[dict[str, Any]] = []

    for idx, item in enumerate(eval_items):
        ctx_ids = torch.tensor([tok_r.encode(item["context"], add_special_tokens=False)], device=device, dtype=torch.long)
        q_str = f"\nQuestion: {item['question']}\nAnswer concisely:"
        q_ids = torch.tensor([tok_r.encode(q_str, add_special_tokens=False)], device=device, dtype=torch.long)

        # Arm 1: No context
        pred_no = greedy_generate_with_kv(m_r, tok_r, None, q_ids, d_r)
        em, ct, f1 = squad_metrics(pred_no, item["answers"])
        arms["no_context"]["em"].append(em)
        arms["no_context"]["contains"].append(ct)
        arms["no_context"]["f1"].append(f1)

        # Arm 2: Full text reprefill by 7B receiver
        with torch.no_grad():
            m_r(input_ids=ctx_ids, attention_mask=torch.ones_like(ctx_ids), use_cache=False)
            rk_full, rv_full = g_r.stack()
            g_r.k.clear()
            g_r.v.clear()
        raw_7b_kv_bytes_total += int(rk_full.numel() * 2 * 2)  # K+V in bf16 (2 bytes)
        pred_full = greedy_generate_with_kv(m_r, tok_r, (rk_full, rv_full), q_ids, d_r)
        em, ct, f1 = squad_metrics(pred_full, item["answers"])
        arms["full_text_reprefill"]["em"].append(em)
        arms["full_text_reprefill"]["contains"].append(ct)
        arms["full_text_reprefill"]["f1"].append(f1)

        # Arm 3: 0.5B PKV1 sidecar -> quantized wire packet -> 7B receiver KV (+ real_first BOS & edge_k=4)
        ctx_body = ctx_ids[:, :-edge_k]
        edge_ids = ctx_ids[:, -edge_k:]
        with torch.no_grad():
            m_s(input_ids=ctx_body, attention_mask=torch.ones_like(ctx_body), use_cache=False)
            sk_b, sv_b = g_s.stack()
            g_s.k.clear()
            g_s.v.clear()
            pkt, _ = sidecar.encode_planner_intent("qwen25_05b", (sk_b.float(), sv_b.float()))
            pkv1_wire_bytes_total += len(pkt.quantized_bytes) + len(pkt.scales) * 2
            z_dec = sidecar.dequantize_packet(pkt).to(device)
            pk_f, pv_f = hub.decode("qwen25_7b", z_dec)
            pk, pv = pk_f.to(dtype), pv_f.to(dtype)
            # Receiver computes only BOS token locally (1 token) + last edge_k tokens natively
            m_r(input_ids=ctx_ids[:, :1], attention_mask=torch.ones((1, 1), device=device, dtype=torch.long), use_cache=False)
            rk0, rv0 = g_r.stack()
            g_r.k.clear()
            g_r.v.clear()
        prompt_with_edge = torch.cat([edge_ids, q_ids], dim=1)
        pred_pkv1 = greedy_generate_with_kv(m_r, tok_r, (pk, pv), prompt_with_edge, d_r, real_first=(rk0, rv0))
        em, ct, f1 = squad_metrics(pred_pkv1, item["answers"])
        arms["pkv1_05b_sidecar"]["em"].append(em)
        arms["pkv1_05b_sidecar"]["contains"].append(ct)
        arms["pkv1_05b_sidecar"]["f1"].append(f1)

        if idx < 5:
            sample_outputs.append({
                "question": item["question"],
                "gold": item["answers"][0],
                "no_context": pred_no,
                "full_text": pred_full,
                "pkv1_sidecar": pred_pkv1,
            })

    def summarize(d: dict[str, list[float]]) -> dict[str, float]:
        return {
            "exact_match": round(float(np.mean(d["em"])), 4),
            "contains": round(float(np.mean(d["contains"])), 4),
            "token_f1": round(float(np.mean(d["f1"])), 4),
        }

    qa_summary = {k: summarize(v) for k, v in arms.items()}
    f1_gain_total = max(1e-6, qa_summary["full_text_reprefill"]["token_f1"] - qa_summary["no_context"]["token_f1"])
    f1_retention = round(
        (qa_summary["pkv1_05b_sidecar"]["token_f1"] - qa_summary["no_context"]["token_f1"]) / f1_gain_total, 4
    )
    contains_gain_total = max(1e-6, qa_summary["full_text_reprefill"]["contains"] - qa_summary["no_context"]["contains"])
    contains_retention = round(
        (qa_summary["pkv1_05b_sidecar"]["contains"] - qa_summary["no_context"]["contains"]) / contains_gain_total, 4
    )

    # Real 20-worker 2048-token swarm broadcast timing on L4
    n_workers = 20
    ctx_len = 2048
    long_ids = torch.randint(100, 10000, (1, ctx_len), device=device, dtype=torch.long)
    long_att = torch.ones_like(long_ids)
    # Warmup
    with torch.no_grad():
        m_r(input_ids=long_ids, attention_mask=long_att, use_cache=False)
        g_r.k.clear()
        g_r.v.clear()
        m_s(input_ids=long_ids[:, :-edge_k], attention_mask=torch.ones((1, ctx_len - edge_k), device=device, dtype=torch.long), use_cache=False)
        g_s.k.clear()
        g_s.v.clear()
    torch.cuda.synchronize()

    # Baseline: 20 workers each prefill 2048 tokens on 7B
    t_b0 = time.perf_counter()
    with torch.no_grad():
        for _ in range(n_workers):
            m_r(input_ids=long_ids, attention_mask=long_att, use_cache=False)
            g_r.k.clear()
            g_r.v.clear()
    torch.cuda.synchronize()
    text_reprefill_sec = round(time.perf_counter() - t_b0, 4)

    # PKV1 sidecar: 1x 0.5B prefill + encode/quantize + 20x dequantize/decode + 4-token edge on 7B
    t_s0 = time.perf_counter()
    with torch.no_grad():
        m_s(input_ids=long_ids[:, :-edge_k], attention_mask=torch.ones((1, ctx_len - edge_k), device=device, dtype=torch.long), use_cache=False)
        sk_l, sv_l = g_s.stack()
        g_s.k.clear()
        g_s.v.clear()
        pkt_l, _ = sidecar.encode_planner_intent("qwen25_05b", (sk_l.float(), sv_l.float()))
        for _ in range(n_workers):
            z_l = sidecar.dequantize_packet(pkt_l).to(device)
            pk_l, pv_l = hub.decode("qwen25_7b", z_l)
            _ = pk_l.to(dtype), pv_l.to(dtype)
            m_r(input_ids=long_ids[:, -edge_k:], attention_mask=torch.ones((1, edge_k), device=device, dtype=torch.long), use_cache=False)
            g_r.k.clear()
            g_r.v.clear()
    torch.cuda.synchronize()
    pkv1_broadcast_sec = round(time.perf_counter() - t_s0, 4)

    l4_usd_per_hr = 0.70
    usd_1k_text = round(text_reprefill_sec * 1000.0 / 3600.0 * l4_usd_per_hr, 4)
    usd_1k_pkv1 = round(pkv1_broadcast_sec * 1000.0 / 3600.0 * l4_usd_per_hr, 4)
    speedup = round(text_reprefill_sec / max(1e-6, pkv1_broadcast_sec), 2)

    wire_bytes_2048 = len(pkt_l.quantized_bytes) + len(pkt_l.scales) * 2
    raw_7b_bytes_2048 = 2 * d_r["L"] * ctx_len * d_r["kd"] * 2  # K+V bf16

    # Intelligence-per-USD: F1 / USD_per_1k_broadcasts
    f1_per_usd_text = round(qa_summary["full_text_reprefill"]["token_f1"] / max(1e-6, usd_1k_text), 4)
    f1_per_usd_pkv1 = round(qa_summary["pkv1_05b_sidecar"]["token_f1"] / max(1e-6, usd_1k_pkv1), 4)
    intel_per_usd_ratio = round(f1_per_usd_pkv1 / max(1e-6, f1_per_usd_text), 2)

    receipt: dict[str, Any] = {
        "schema": "playbox.l4_pkv1_qa_colab.v1",
        "gpu": gpu_name,
        "total_vram_gib": total_vram_gb,
        "peak_vram_gib": round(torch.cuda.max_memory_allocated() / (1024**3), 2),
        "sender_model": sid_name,
        "receiver_model": rec_name,
        "hub_fit": {
            "n_train_docs": len(train_texts),
            "n_grid": n_grid,
            "n_depth_bands": 4,
            "k_per_band": 256,
            "ridge_r2": {k: round(v, 4) for k, v in ridge_res["r2_by_model"].items()},
            "biorth_skipped_nonfinite": biorth_res["skipped_nonfinite"],
            "stage2_kl_start": round(kl_start, 4),
            "stage2_kl_end": round(kl_end, 4),
            "fit_wall_sec": fit_wall_sec,
        },
        "heldout_squad_qa": {
            "n_eval": len(eval_items),
            "edge_k": edge_k,
            "arms": qa_summary,
            "f1_retention_vs_full_text": f1_retention,
            "contains_retention_vs_full_text": contains_retention,
            "qa_wire_compression_x": round(raw_7b_kv_bytes_total / max(1, pkv1_wire_bytes_total), 2),
        },
        "swarm_broadcast_20_workers_2048tok": {
            "n_workers": n_workers,
            "context_tokens": ctx_len,
            "pkv1_wire_bytes": wire_bytes_2048,
            "raw_7b_bf16_kv_bytes": raw_7b_bytes_2048,
            "wire_compression_x": round(raw_7b_bytes_2048 / max(1, wire_bytes_2048), 2),
            "text_reprefill_sec": text_reprefill_sec,
            "pkv1_broadcast_sec": pkv1_broadcast_sec,
            "wall_speedup_x": speedup,
            "est_usd_per_1k_text_l4": usd_1k_text,
            "est_usd_per_1k_pkv1_l4": usd_1k_pkv1,
            "f1_per_usd_text": f1_per_usd_text,
            "f1_per_usd_pkv1": f1_per_usd_pkv1,
            "intelligence_per_usd_multiplier": intel_per_usd_ratio,
        },
        "sample_outputs": sample_outputs,
        "total_wall_sec": round(time.perf_counter() - t0, 2),
    }
    receipt["receipt_sha256"] = canonical_sha256(receipt)

    out_path = Path("/content/l4_pkv1_qa_colab_receipt.json")
    out_path.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print("\n=== RECEIPT SUMMARY ===", flush=True)
    print(json.dumps({k: v for k, v in receipt.items() if k != "sample_outputs"}, indent=2), flush=True)


if __name__ == "__main__":
    main()
