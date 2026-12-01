#!/usr/bin/env python3
"""Colab L4 End-to-End 5-Arm Intelligence-per-USD Benchmark on Held-Out SQuAD QA.

Compares 5 agent-communication strategies on the exact same 40 held-out SQuAD validation items
with Qwen/Qwen2.5-7B-Instruct as the receiver and Qwen/Qwen2.5-0.5B-Instruct as the sidecar:

  1. no_context             : 7B receiver with no context (parametric memory floor)
  2. full_text_reprefill    : 7B receiver natively prefilling full context text (ceiling)
  3. pkv1_05b_qa_distilled  : 0.5B sidecar -> PKV1 wire packet (7 bands x k=512, Stage-2 QA
                              Teacher-KL + Answer-CE distilled) -> 7B receiver KV
  4. same_model_kv_int8     : 7B pre-RoPE KV quantized int8+FP16 (S-ROUTED / same-model KV sharing)
  5. text_brief_05b_sidecar : 0.5B sidecar reads context+question and sends a <=24-tok text brief to 7B

Measures Exact Match, Substring Contains, Token F1, real 20-worker 2,048-token L4 broadcast wall-clock,
wire compression, USD/1k broadcasts, and F1-per-USD efficiency.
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
import torch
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
            tf.extractall(work, filter="data")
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


def quantize_kv_int8(k: torch.Tensor, v: torch.Tensor) -> tuple[bytes, torch.Tensor, bytes, torch.Tensor]:
    """Per-token symmetric int8 + FP16 scale quantization for same-model KV sharing."""
    def _q(t: torch.Tensor) -> tuple[bytes, torch.Tensor]:
        tf = t.float()  # [1, L, T, kd]
        sc = tf.abs().amax(dim=(1, 3), keepdim=True).clamp_min(1e-8) / 127.0  # [1, 1, T, 1]
        sc16 = sc.to(torch.float16)
        q = torch.clamp((tf / sc16.float()).round(), -127, 127).to(torch.int8)
        return q.cpu().numpy().tobytes(), sc16.cpu()
    kb, ks = _q(k)
    vb, vs = _q(v)
    return kb, ks, vb, vs


def dequantize_kv_int8(
    kb: bytes, ks: torch.Tensor, vb: bytes, vs: torch.Tensor, shape: tuple[int, ...], device: str, dtype: torch.dtype
) -> tuple[torch.Tensor, torch.Tensor]:
    def _dq(b: bytes, sc16: torch.Tensor) -> torch.Tensor:
        q = torch.frombuffer(bytearray(b), dtype=torch.int8).view(*shape).to(device=device, dtype=torch.float32)
        return (q * sc16.to(device=device, dtype=torch.float32)).to(dtype)
    return _dq(kb, ks), _dq(vb, vs)


def main() -> None:
    os.environ["PYTORCH_CUDA_ALLOC_CONF"] = "expandable_segments:True"
    ensure_deps()
    unpack_bundle()

    import numpy as np
    import torch
    import torch.nn.functional as F
    from datasets import load_dataset
    from transformers import AutoModelForCausalLM, AutoTokenizer

    sys.last_traceback = None
    gc.collect()
    torch.cuda.empty_cache()

    from playbox_steer import l4_swat as S
    from playbox_steer import l4_swat_v2 as V
    from playbox_steer.l4_echelon_hub import ContinualTransceiverSidecar, UniversalKVHub

    t0 = time.perf_counter()
    device = "cuda"
    dtype = torch.bfloat16
    gpu_name = torch.cuda.get_device_name(0)
    total_vram_gb = round(torch.cuda.get_device_properties(0).total_memory / (1024**3), 2)
    print(f"[0/6] GPU: {gpu_name} ({total_vram_gb} GiB)", flush=True)

    sid_name = "Qwen/Qwen2.5-0.5B-Instruct"
    rec_name = "Qwen/Qwen2.5-7B-Instruct"

    print("[1/6] Loading SQuAD train/val & tokenizers...", flush=True)
    ds_train = load_dataset("rajpurkar/squad", split="train")
    ds_val = load_dataset("rajpurkar/squad", split="validation")

    tok_s = AutoTokenizer.from_pretrained(sid_name)
    tok_r = AutoTokenizer.from_pretrained(rec_name)

    n_grid = 128
    n_train_ridge = 192
    n_train_qa = 160
    n_eval = 40
    edge_k = 4

    # Train contexts + QA pairs (strictly from train split)
    seen_ctx: set[str] = set()
    train_ridge_ids: list[list[int]] = []
    train_qa_items: list[dict[str, Any]] = []
    for row in ds_train:
        ctx = f"Context:\n{row['context']}\n"
        ids = tok_r.encode(ctx, add_special_tokens=False)
        if ctx not in seen_ctx and len(ids) >= n_grid:
            seen_ctx.add(ctx)
            if len(train_ridge_ids) < n_train_ridge:
                train_ridge_ids.append(ids[:n_grid])
        if len(train_qa_items) < n_train_qa and 80 <= len(ids) <= 192 and row["answers"]["text"]:
            ans = row["answers"]["text"][0].strip()
            q_str = f"\nQuestion: {row['question']}\nAnswer concisely:"
            a_str = f" {ans}\n"
            q_ids = tok_r.encode(q_str, add_special_tokens=False)
            a_ids = tok_r.encode(a_str, add_special_tokens=False)
            if 1 <= len(a_ids) <= 20:
                train_qa_items.append({"ctx_ids": ids, "q_ids": q_ids, "a_ids": a_ids})
        if len(train_ridge_ids) >= n_train_ridge and len(train_qa_items) >= n_train_qa:
            break

    # Held-out validation QA items (same 40 items as run 1 for direct apples-to-apples comparison)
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
    print(
        f"    -> {len(train_ridge_ids)} ridge docs (n_grid={n_grid}), "
        f"{len(train_qa_items)} QA-distill items, {len(eval_items)} held-out val QA items",
        flush=True,
    )

    tr_ctx_tensor = torch.tensor(train_ridge_ids, dtype=torch.long)

    print(f"[2/6] Extracting pre-RoPE KV from {sid_name}...", flush=True)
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
            model(input_ids=ib, attention_mask=torch.ones_like(ib), use_cache=False)
            kb, vb = grab.stack()
            grab.k.clear()
            grab.v.clear()
            ks.append(kb.float().cpu())
            vs.append(vb.float().cpu())
        return torch.cat(ks, dim=0), torch.cat(vs, dim=0)

    kv_s_tr = extract_kv_batched(m_s, g_s, tr_ctx_tensor, bs=16)

    # Pre-extract 0.5B sender KV on QA-distill items (ctx_body = ctx[:-edge_k])
    qa_s_kv: list[tuple[torch.Tensor, torch.Tensor]] = []
    with torch.no_grad():
        for it in train_qa_items:
            cb = torch.tensor([it["ctx_ids"][:-edge_k]], device=device, dtype=torch.long)
            m_s(input_ids=cb, attention_mask=torch.ones_like(cb), use_cache=False)
            kb, vb = g_s.stack()
            g_s.k.clear()
            g_s.v.clear()
            qa_s_kv.append((kb.float().cpu(), vb.float().cpu()))

    m_s.cpu()
    torch.cuda.empty_cache()

    print(f"[3/6] Loading {rec_name} & extracting pre-RoPE KV + QA teacher logits...", flush=True)
    m_r = AutoModelForCausalLM.from_pretrained(rec_name, dtype=dtype).eval().to(device)
    for p in m_r.parameters():
        p.requires_grad_(False)
    d_r = S.kv_dims(m_r)
    g_r = S.GrabB(m_r)

    kv_r_tr = extract_kv_batched(m_r, g_r, tr_ctx_tensor, bs=8)

    # Precompute 7B QA teacher logits on answer tokens + BOS real_first KV for each QA-distill item
    qa_teacher_data: list[dict[str, Any]] = []
    with torch.no_grad():
        for it in train_qa_items:
            ctx_t = torch.tensor([it["ctx_ids"]], device=device, dtype=torch.long)
            m_r(input_ids=ctx_t, attention_mask=torch.ones_like(ctx_t), use_cache=False)
            rk_full, rv_full = g_r.stack()
            g_r.k.clear()
            g_r.v.clear()
            rk0 = rk_full[:, :, :1].cpu()
            rv0 = rv_full[:, :, :1].cpu()
            # Teacher forward on (edge_k + q + a) attending to rk_full[:, :, :-edge_k]
            rk_body = rk_full[:, :, :-edge_k]
            rv_body = rv_full[:, :, :-edge_k]
            suffix_ids = torch.tensor([it["ctx_ids"][-edge_k:] + it["q_ids"] + it["a_ids"]], device=device, dtype=torch.long)
            cache_t = S.rope_cache(m_r, rk_body, rv_body, d_r)
            past_len = rk_body.shape[2]
            seq_len = suffix_ids.shape[1]
            pos = torch.arange(past_len, past_len + seq_len, device=device, dtype=torch.long).unsqueeze(0)
            att = torch.ones((1, past_len + seq_len), device=device, dtype=torch.long)
            t_logits = m_r(input_ids=suffix_ids, attention_mask=att, position_ids=pos, past_key_values=cache_t, use_cache=False).logits
            a_len = len(it["a_ids"])
            # Slice logits predicting the answer tokens: positions [-a_len-1 : -1]
            ans_t_logits = t_logits[:, -(a_len + 1) : -1, :].float().cpu()
            qa_teacher_data.append({
                "suffix_ids": suffix_ids.cpu(),
                "rk0": rk0,
                "rv0": rv0,
                "ans_t_logits": ans_t_logits,
                "ans_targets": torch.tensor([it["a_ids"]], dtype=torch.long),
                "a_len": a_len,
            })

    m_r.cpu()
    torch.cuda.empty_cache()

    print("[4/6] Fitting UniversalKVHub (7 bands x k=512) + BiOrth + Stage-2 QA Teacher-KL + Answer-CE...", flush=True)
    hub = UniversalKVHub(
        n_depth_bands=7,
        k_per_band=512,
        separate_kv_bands=True,
        variance_restore_max_gain=1.35,
        hidden=256,
        hub_id="playbox-05b-7b-qa-distilled-v2",
    )
    kv_fit = {
        "qwen25_05b": (kv_s_tr[0][:, :, 1:, :].to(device), kv_s_tr[1][:, :, 1:, :].to(device)),
        "qwen25_7b": (kv_r_tr[0][:, :, 1:, :].to(device), kv_r_tr[1][:, :, 1:, :].to(device)),
    }
    t_fit0 = time.perf_counter()
    ridge_res = hub.fit_ridge_spokes(kv_fit, ridge_lam=2e-3)
    biorth_res = hub.train_spokes_biorth(kv_fit, steps=24, lr=1.5e-2, key_weight=2.0, rank=16, batch_size=32)

    # Encode all QA-distill 0.5B sender KVs to hub latents z
    qa_z_list: list[torch.Tensor] = []
    with torch.no_grad():
        for sk_i, sv_i in qa_s_kv:
            z_i = hub.encode("qwen25_05b", (sk_i.to(device), sv_i.to(device))).cpu()
            qa_z_list.append(z_i)
    del kv_fit, kv_s_tr, kv_r_tr, qa_s_kv
    gc.collect()
    torch.cuda.empty_cache()

    # Stage-2 QA-objective Teacher-KL + Answer-CE distillation on 7B decoder
    m_r.to(device)
    dec7 = hub.decoders["qwen25_7b"].to(device)
    hub.encoders.cpu()
    opt = torch.optim.AdamW(dec7.parameters(), lr=4e-4, weight_decay=1e-4)
    qa_steps = 160
    grad_accum = 2
    loss_hist: list[float] = []
    rng = np.random.default_rng(2026)

    for step in range(qa_steps):
        opt.zero_grad()
        step_loss = 0.0
        for _ in range(grad_accum):
            i = int(rng.integers(0, len(qa_z_list)))
            zb = qa_z_list[i].to(device)
            td = qa_teacher_data[i]
            pk_f, pv_f = dec7(zb)
            pk, pv = pk_f.to(dtype), pv_f.to(dtype)
            pk = pk.clone()
            pv = pv.clone()
            pk[:, :, :1] = td["rk0"].to(device=device, dtype=dtype)
            pv[:, :, :1] = td["rv0"].to(device=device, dtype=dtype)
            cache_s = S.rope_cache(m_r, pk, pv, d_r)
            suffix_ids = td["suffix_ids"].to(device)
            past_len = pk.shape[2]
            seq_len = suffix_ids.shape[1]
            pos = torch.arange(past_len, past_len + seq_len, device=device, dtype=torch.long).unsqueeze(0)
            att = torch.ones((1, past_len + seq_len), device=device, dtype=torch.long)
            s_logits = m_r(input_ids=suffix_ids, attention_mask=att, position_ids=pos, past_key_values=cache_s, use_cache=False).logits
            a_len = td["a_len"]
            ans_s = s_logits[:, -(a_len + 1) : -1, :].float()
            ans_t = td["ans_t_logits"].to(device)
            ans_y = td["ans_targets"].to(device)

            ls = F.log_softmax(ans_s, dim=-1)
            lt = F.log_softmax(ans_t, dim=-1)
            kl = (lt.exp() * (lt - ls)).sum(dim=-1).mean()
            ce = F.cross_entropy(ans_s.reshape(-1, ans_s.shape[-1]), ans_y.reshape(-1))
            loss = (kl + 0.5 * ce) / grad_accum
            loss.backward()
            step_loss += float(loss.item())
        torch.nn.utils.clip_grad_norm_(dec7.parameters(), 1.0)
        opt.step()
        loss_hist.append(step_loss)

    fit_wall_sec = round(time.perf_counter() - t_fit0, 2)
    print(
        f"    -> Hub fit + QA-KL done in {fit_wall_sec}s | ridge_r2={ridge_res['r2_by_model']} | "
        f"QA loss {np.mean(loss_hist[:10]):.4f} -> {np.mean(loss_hist[-10:]):.4f}",
        flush=True,
    )
    del qa_teacher_data, qa_z_list
    gc.collect()
    torch.cuda.empty_cache()

    m_s.to(device)
    hub.encoders.to(device)
    sidecar = ContinualTransceiverSidecar(hub, max_token_norm=4000.0)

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
            if "\n" in tok.decode(gen_tokens, skip_special_tokens=True):
                break
            cur_ids = torch.tensor([[next_tok]], device=device, dtype=torch.long)
        return tok.decode(gen_tokens, skip_special_tokens=True).split("\n")[0].strip()

    print(f"[5/6] Evaluating {len(eval_items)} held-out SQuAD val QA items across all 5 arms...", flush=True)
    arm_names = [
        "no_context",
        "full_text_reprefill",
        "pkv1_05b_qa_distilled",
        "same_model_kv_int8",
        "text_brief_05b_sidecar",
    ]
    arms = {name: {"em": [], "contains": [], "f1": []} for name in arm_names}
    pkv1_wire_total = 0
    int8_wire_total = 0
    brief_wire_total = 0
    raw_7b_kv_total = 0
    sample_outputs: list[dict[str, Any]] = []

    for idx, item in enumerate(eval_items):
        ctx_ids = torch.tensor([tok_r.encode(item["context"], add_special_tokens=False)], device=device, dtype=torch.long)
        q_str = f"\nQuestion: {item['question']}\nAnswer concisely:"
        q_ids = torch.tensor([tok_r.encode(q_str, add_special_tokens=False)], device=device, dtype=torch.long)

        # Arm 1: no_context
        pred_no = greedy_generate_with_kv(m_r, tok_r, None, q_ids, d_r)

        # Arm 2: full_text_reprefill
        with torch.no_grad():
            m_r(input_ids=ctx_ids, attention_mask=torch.ones_like(ctx_ids), use_cache=False)
            rk_full, rv_full = g_r.stack()
            g_r.k.clear()
            g_r.v.clear()
        raw_7b_kv_total += int(rk_full.numel() * 2 * 2)
        pred_full = greedy_generate_with_kv(m_r, tok_r, (rk_full, rv_full), q_ids, d_r)

        # Arm 3: pkv1_05b_qa_distilled
        ctx_body = ctx_ids[:, :-edge_k]
        edge_ids = ctx_ids[:, -edge_k:]
        with torch.no_grad():
            m_s(input_ids=ctx_body, attention_mask=torch.ones_like(ctx_body), use_cache=False)
            sk_b, sv_b = g_s.stack()
            g_s.k.clear()
            g_s.v.clear()
            pkt, _ = sidecar.encode_planner_intent("qwen25_05b", (sk_b.float(), sv_b.float()))
            pkv1_wire_total += len(pkt.quantized_bytes) + len(pkt.scales) * 2
            z_dec = sidecar.dequantize_packet(pkt).to(device)
            pk_f, pv_f = hub.decode("qwen25_7b", z_dec)
            pk, pv = pk_f.to(dtype), pv_f.to(dtype)
            rk0, rv0 = rk_full[:, :, :1], rv_full[:, :, :1]
        pred_pkv1 = greedy_generate_with_kv(
            m_r, tok_r, (pk, pv), torch.cat([edge_ids, q_ids], dim=1), d_r, real_first=(rk0, rv0)
        )

        # Arm 4: same_model_kv_int8 (7B pre-RoPE KV quantized int8+FP16)
        kb, ks, vb, vs = quantize_kv_int8(rk_full, rv_full)
        int8_wire_total += len(kb) + len(vb) + ks.numel() * 2 + vs.numel() * 2
        rk_q, rv_q = dequantize_kv_int8(kb, ks, vb, vs, tuple(rk_full.shape), device, dtype)
        pred_int8 = greedy_generate_with_kv(m_r, tok_r, (rk_q, rv_q), q_ids, d_r)

        # Arm 5: text_brief_05b_sidecar (0.5B reads context + question -> emits concise brief -> 7B answers)
        brief_prompt = f"{item['context']}\nQuestion: {item['question']}\nExtract the exact answer span concisely:"
        bp_ids = torch.tensor([tok_s.encode(brief_prompt, add_special_tokens=False)], device=device, dtype=torch.long)
        brief = greedy_generate_with_kv(m_s, tok_s, None, bp_ids, d_s, max_new=24)
        brief_wire_total += len(brief.encode("utf-8"))
        r_brief_prompt = f"Brief fact: {brief}\nQuestion: {item['question']}\nAnswer concisely:"
        rb_ids = torch.tensor([tok_r.encode(r_brief_prompt, add_special_tokens=False)], device=device, dtype=torch.long)
        pred_brief = greedy_generate_with_kv(m_r, tok_r, None, rb_ids, d_r, max_new=24)

        for name, pred in [
            ("no_context", pred_no),
            ("full_text_reprefill", pred_full),
            ("pkv1_05b_qa_distilled", pred_pkv1),
            ("same_model_kv_int8", pred_int8),
            ("text_brief_05b_sidecar", pred_brief),
        ]:
            em, ct, f1 = squad_metrics(pred, item["answers"])
            arms[name]["em"].append(em)
            arms[name]["contains"].append(ct)
            arms[name]["f1"].append(f1)

        if idx < 5:
            sample_outputs.append({
                "question": item["question"],
                "gold": item["answers"][0],
                "no_context": pred_no,
                "full_text": pred_full,
                "pkv1_qa_distilled": pred_pkv1,
                "same_model_kv_int8": pred_int8,
                "text_brief_05b": brief,
                "text_brief_7b_ans": pred_brief,
            })

    qa_summary = {
        k: {
            "exact_match": round(float(np.mean(v["em"])), 4),
            "contains": round(float(np.mean(v["contains"])), 4),
            "token_f1": round(float(np.mean(v["f1"])), 4),
        }
        for k, v in arms.items()
    }

    # [6/6] Real 20-worker 2,048-token swarm broadcast timing on L4 for all 4 context-carrying arms
    print("[6/6] Timing 20-worker 2,048-token swarm broadcast on L4...", flush=True)
    n_workers = 20
    ctx_len = 2048
    long_ids = torch.randint(100, 10000, (1, ctx_len), device=device, dtype=torch.long)
    long_att = torch.ones_like(long_ids)
    short_brief_ids = torch.randint(100, 10000, (1, 32), device=device, dtype=torch.long)

    # Warmup
    with torch.no_grad():
        m_r(input_ids=long_ids, attention_mask=long_att, use_cache=False)
        g_r.k.clear()
        g_r.v.clear()
        m_s(input_ids=long_ids[:, :-edge_k], attention_mask=torch.ones((1, ctx_len - edge_k), device=device, dtype=torch.long), use_cache=False)
        g_s.k.clear()
        g_s.v.clear()
    torch.cuda.synchronize()

    # 1. Text reprefill (20x 7B prefill of 2048 tokens)
    t_b0 = time.perf_counter()
    with torch.no_grad():
        for _ in range(n_workers):
            m_r(input_ids=long_ids, attention_mask=long_att, use_cache=False)
            g_r.k.clear()
            g_r.v.clear()
    torch.cuda.synchronize()
    t_text = round(time.perf_counter() - t_b0, 4)

    # 2. PKV1 0.5B sidecar (1x 0.5B prefill + encode + 20x dequant/decode + 4-tok edge on 7B)
    t_p0 = time.perf_counter()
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
    t_pkv1 = round(time.perf_counter() - t_p0, 4)

    # 3. Same-model KV int8 broadcast (1x 7B prefill + int8 quant + 20x int8 dequant on 7B)
    t_i0 = time.perf_counter()
    with torch.no_grad():
        m_r(input_ids=long_ids, attention_mask=long_att, use_cache=False)
        rk_l, rv_l = g_r.stack()
        g_r.k.clear()
        g_r.v.clear()
        kb_l, ks_l, vb_l, vs_l = quantize_kv_int8(rk_l, rv_l)
        sh_l = tuple(rk_l.shape)
        for _ in range(n_workers):
            _ = dequantize_kv_int8(kb_l, ks_l, vb_l, vs_l, sh_l, device, dtype)
    torch.cuda.synchronize()
    t_int8 = round(time.perf_counter() - t_i0, 4)

    # 4. 0.5B text-brief sidecar (1x 0.5B prefill 2048 + 16-tok decode + 20x 7B prefill 32-tok brief)
    t_br0 = time.perf_counter()
    with torch.no_grad():
        _ = greedy_generate_with_kv(m_s, tok_s, None, long_ids, d_s, max_new=16)
        for _ in range(n_workers):
            m_r(input_ids=short_brief_ids, attention_mask=torch.ones_like(short_brief_ids), use_cache=False)
            g_r.k.clear()
            g_r.v.clear()
    torch.cuda.synchronize()
    t_brief = round(time.perf_counter() - t_br0, 4)

    l4_usd_per_hr = 0.70

    def econ(sec: float, f1: float, contains: float) -> dict[str, float]:
        usd_1k = round(sec * 1000.0 / 3600.0 * l4_usd_per_hr, 4)
        return {
            "wall_sec": sec,
            "speedup_vs_text_x": round(t_text / max(1e-6, sec), 2),
            "est_usd_per_1k_l4": usd_1k,
            "f1_per_usd": round(f1 / max(1e-6, usd_1k), 4),
            "contains_per_usd": round(contains / max(1e-6, usd_1k), 4),
        }

    economics = {
        "full_text_reprefill": econ(t_text, qa_summary["full_text_reprefill"]["token_f1"], qa_summary["full_text_reprefill"]["contains"]),
        "pkv1_05b_qa_distilled": econ(t_pkv1, qa_summary["pkv1_05b_qa_distilled"]["token_f1"], qa_summary["pkv1_05b_qa_distilled"]["contains"]),
        "same_model_kv_int8": econ(t_int8, qa_summary["same_model_kv_int8"]["token_f1"], qa_summary["same_model_kv_int8"]["contains"]),
        "text_brief_05b_sidecar": econ(t_brief, qa_summary["text_brief_05b_sidecar"]["token_f1"], qa_summary["text_brief_05b_sidecar"]["contains"]),
    }

    receipt: dict[str, Any] = {
        "schema": "playbox.l4_pkv1_qa_e2e_5arm_colab.v1",
        "gpu": gpu_name,
        "total_vram_gib": total_vram_gb,
        "peak_vram_gib": round(torch.cuda.max_memory_allocated() / (1024**3), 2),
        "sender_model": sid_name,
        "receiver_model": rec_name,
        "hub_fit": {
            "n_train_ridge": len(train_ridge_ids),
            "n_train_qa": len(train_qa_items),
            "n_depth_bands": 7,
            "k_per_band": 512,
            "ridge_r2": {k: round(v, 4) for k, v in ridge_res["r2_by_model"].items()},
            "biorth_skipped_nonfinite": biorth_res["skipped_nonfinite"],
            "qa_distill_steps": qa_steps,
            "qa_loss_start": round(float(np.mean(loss_hist[:10])), 4),
            "qa_loss_end": round(float(np.mean(loss_hist[-10:])), 4),
            "fit_wall_sec": fit_wall_sec,
        },
        "heldout_squad_qa": {
            "n_eval": len(eval_items),
            "edge_k": edge_k,
            "arms": qa_summary,
            "wire_compression_vs_raw_7b_bf16": {
                "pkv1_05b_qa_distilled_x": round(raw_7b_kv_total / max(1, pkv1_wire_total), 2),
                "same_model_kv_int8_x": round(raw_7b_kv_total / max(1, int8_wire_total), 2),
                "text_brief_05b_sidecar_x": round(raw_7b_kv_total / max(1, brief_wire_total), 2),
            },
        },
        "swarm_broadcast_20_workers_2048tok": economics,
        "sample_outputs": sample_outputs,
        "total_wall_sec": round(time.perf_counter() - t0, 2),
    }
    receipt["receipt_sha256"] = canonical_sha256(receipt)

    out_path = Path("/content/l4_pkv1_qa_e2e_5arm_receipt.json")
    out_path.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print("\n=== 5-ARM E2E RECEIPT SUMMARY ===", flush=True)
    print(json.dumps({k: v for k, v in receipt.items() if k != "sample_outputs"}, indent=2), flush=True)


if __name__ == "__main__":
    main()
