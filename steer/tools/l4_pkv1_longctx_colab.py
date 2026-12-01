#!/usr/bin/env python3
"""Colab L4 Zero-Leakage Long-Context (512 & 2048 tok) Repo/Config QA Benchmark.

Eliminates parametric-memory confounding (no_context = 0%) by embedding freshly generated
unseen repository/service facts (ports, commit SHAs, rate limits, owners, module paths)
at uniform depths (10%-90%) inside multi-module technical dossiers.

Compares 4 arms on Qwen/Qwen2.5-7B-Instruct:
  1. no_context             : 7B with no context (verifies ~0% parametric leakage)
  2. full_text_reprefill    : 7B natively prefilling full dossier
  3. pkv1_05b_qa_distilled  : 0.5B -> PKV1 (7x512, trained on disjoint 512-tok QA dossiers) -> 7B KV
                              evaluated at BOTH 512 tokens (in-dist) and 2,048 tokens (4x length gen!)
  4. text_brief_05b_sidecar : 0.5B reads dossier+question -> concise brief -> 7B answers
"""
from __future__ import annotations

import gc
import hashlib
import json
import os
import random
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
    for mod, spec in [("safetensors", "safetensors")]:
        try:
            __import__(mod)
        except ImportError:
            pkgs.append(spec)
    if pkgs:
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


def qa_metrics(pred: str, gold: str) -> tuple[float, float, float]:
    np_ = normalize_answer(pred)
    ng = normalize_answer(gold)
    em = 1.0 if np_ == ng else 0.0
    contains = 1.0 if (ng and ng in np_) else 0.0
    p_toks, g_toks = np_.split(), ng.split()
    common = sum((Counter(p_toks) & Counter(g_toks)).values())
    if common == 0:
        f1 = 0.0
    else:
        prec = common / max(1, len(p_toks))
        rec = common / max(1, len(g_toks))
        f1 = 2 * prec * rec / (prec + rec)
    return em, contains, f1


def canonical_sha256(payload: dict[str, Any]) -> str:
    body = {k: v for k, v in payload.items() if k != "receipt_sha256"}
    raw = json.dumps(body, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return hashlib.sha256(raw).hexdigest()


def make_dossier(rng: random.Random, n_modules: int, target_idx: int) -> dict[str, Any]:
    """Generate a synthetic multi-module repo/service dossier with zero real-world leakage."""
    prefixes = ["kestrel", "banyan", "cobalt", "vesper", "quasar", "tundra", "zenith", "orion", "sable", "marlin", "helix", "cinder", "lumen", "prism", "talon", "vortex"]
    suffixes = ["auth", "gate", "mesh", "sync", "vault", "proxy", "index", "cache", "relay", "store", "queue", "trace", "audit", "meter", "sched", "route"]
    regions = ["us-west-9", "eu-north-7", "ap-south-4", "ca-east-3", "sa-west-6", "me-central-8"]
    owners = ["mira-chen", "tomas-kral", "devon-okafor", "hana-sato", "liam-kovacs", "priya-nair", "noah-lind", "zara-malik"]
    protocols = ["quic-v3", "grpc-tls", "biscuit-rpc", "iroh-stream", "pkv1-wire"]

    used_names: set[str] = set()
    blocks: list[str] = []
    target_info: dict[str, str] = {}

    for i in range(n_modules):
        while True:
            svc = f"{rng.choice(prefixes)}-{rng.choice(suffixes)}-{rng.randint(10, 99)}"
            if svc not in used_names:
                used_names.add(svc)
                break
        port = str(rng.randint(10240, 64999))
        region = rng.choice(regions)
        owner = rng.choice(owners)
        proto = rng.choice(protocols)
        qps = str(rng.randint(120, 9850))
        sha = f"{rng.getrandbits(32):08x}"
        line_no = str(rng.randint(42, 1890))
        block = (
            f"[module {svc}] file=services/{svc}/server.rs:{line_no} "
            f"port={port} region={region} owner={owner} proto={proto} "
            f"max_qps={qps} commit={sha} status=verified.\n"
        )
        blocks.append(block)
        if i == target_idx:
            field = rng.choice(["port", "owner", "region", "max_qps"])
            val_map = {"port": port, "owner": owner, "region": region, "max_qps": qps}
            q_map = {
                "port": f"What port does module {svc} listen on?",
                "owner": f"Who is the owner of module {svc}?",
                "region": f"Which region hosts module {svc}?",
                "max_qps": f"What is the max_qps limit for module {svc}?",
            }
            target_info = {
                "service": svc,
                "field": field,
                "question": q_map[field],
                "answer": val_map[field],
                "depth_frac": round((i + 0.5) / n_modules, 2),
            }

    context = "Repository Service Manifest:\n" + "".join(blocks)
    return {"context": context, **target_info}


def main() -> None:
    os.environ["PYTORCH_CUDA_ALLOC_CONF"] = "expandable_segments:True"
    ensure_deps()
    unpack_bundle()

    import numpy as np
    import torch
    import torch.nn.functional as F
    from transformers import AutoModelForCausalLM, AutoTokenizer

    sys.last_traceback = None
    gc.collect()
    torch.cuda.empty_cache()

    from playbox_steer import l4_swat as S
    from playbox_steer.l4_echelon_hub import ContinualTransceiverSidecar, UniversalKVHub

    t0 = time.perf_counter()
    device = "cuda"
    dtype = torch.bfloat16
    gpu_name = torch.cuda.get_device_name(0)
    total_vram_gb = round(torch.cuda.get_device_properties(0).total_memory / (1024**3), 2)
    print(f"[0/6] GPU: {gpu_name} ({total_vram_gb} GiB)", flush=True)

    sid_name = "Qwen/Qwen2.5-0.5B-Instruct"
    rec_name = "Qwen/Qwen2.5-7B-Instruct"
    tok_s = AutoTokenizer.from_pretrained(sid_name)
    tok_r = AutoTokenizer.from_pretrained(rec_name)

    edge_k = 4
    rng_train = random.Random(1001)
    rng_val_512 = random.Random(2002)
    rng_val_2048 = random.Random(3003)

    # Each module line is ~42 tokens -> 12 modules ~= 512 tokens, 48 modules ~= 2048 tokens
    n_ridge = 128
    n_grid = 192
    n_qa_train = 140
    n_eval_512 = 30
    n_eval_2048 = 20

    print("[1/6] Generating disjoint synthetic repo/config dossiers (train=512t, val=512t & 2048t)...", flush=True)
    ridge_ids: list[list[int]] = []
    for _ in range(n_ridge):
        d = make_dossier(rng_train, n_modules=6, target_idx=0)
        ids = tok_r.encode(d["context"], add_special_tokens=False)
        ridge_ids.append(ids[:n_grid])

    train_qa_items: list[dict[str, Any]] = []
    for i in range(n_qa_train):
        t_idx = i % 11
        d = make_dossier(rng_train, n_modules=11, target_idx=t_idx)
        ctx_ids = tok_r.encode(d["context"], add_special_tokens=False)
        q_ids = tok_r.encode(f"\nQuestion: {d['question']}\nAnswer concisely:", add_special_tokens=False)
        a_ids = tok_r.encode(f" {d['answer']}\n", add_special_tokens=False)
        train_qa_items.append({"ctx_ids": ctx_ids, "q_ids": q_ids, "a_ids": a_ids})

    val_512 = [make_dossier(rng_val_512, n_modules=12, target_idx=i % 12) for i in range(n_eval_512)]
    val_2048 = [make_dossier(rng_val_2048, n_modules=48, target_idx=int((i + 0.5) * 48 / n_eval_2048)) for i in range(n_eval_2048)]
    avg_512 = int(np.mean([len(tok_r.encode(x["context"], add_special_tokens=False)) for x in val_512]))
    avg_2048 = int(np.mean([len(tok_r.encode(x["context"], add_special_tokens=False)) for x in val_2048]))
    print(f"    -> val_512 avg={avg_512} tok (n={len(val_512)}), val_2048 avg={avg_2048} tok (n={len(val_2048)})", flush=True)

    tr_ctx_tensor = torch.tensor(ridge_ids, dtype=torch.long)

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

    kv_r_tr = extract_kv_batched(m_r, g_r, tr_ctx_tensor, bs=4)
    qa_teacher_data: list[dict[str, Any]] = []
    with torch.no_grad():
        for it in train_qa_items:
            ctx_t = torch.tensor([it["ctx_ids"]], device=device, dtype=torch.long)
            m_r(input_ids=ctx_t, attention_mask=torch.ones_like(ctx_t), use_cache=False)
            rk_full, rv_full = g_r.stack()
            g_r.k.clear()
            g_r.v.clear()
            rk0, rv0 = rk_full[:, :, :1].cpu(), rv_full[:, :, :1].cpu()
            rk_body, rv_body = rk_full[:, :, :-edge_k], rv_full[:, :, :-edge_k]
            suffix_ids = torch.tensor([it["ctx_ids"][-edge_k:] + it["q_ids"] + it["a_ids"]], device=device, dtype=torch.long)
            cache_t = S.rope_cache(m_r, rk_body, rv_body, d_r)
            past_len, seq_len = rk_body.shape[2], suffix_ids.shape[1]
            pos = torch.arange(past_len, past_len + seq_len, device=device, dtype=torch.long).unsqueeze(0)
            att = torch.ones((1, past_len + seq_len), device=device, dtype=torch.long)
            t_logits = m_r(input_ids=suffix_ids, attention_mask=att, position_ids=pos, past_key_values=cache_t, use_cache=False).logits
            a_len = len(it["a_ids"])
            qa_teacher_data.append({
                "suffix_ids": suffix_ids.cpu(),
                "rk0": rk0,
                "rv0": rv0,
                "ans_t_logits": t_logits[:, -(a_len + 1) : -1, :].float().cpu(),
                "ans_targets": torch.tensor([it["a_ids"]], dtype=torch.long),
                "a_len": a_len,
            })

    m_r.cpu()
    torch.cuda.empty_cache()

    print("[4/6] Fitting UniversalKVHub (7 bands x k=512) + BiOrth + Stage-2 QA-KL (160 steps)...", flush=True)
    hub = UniversalKVHub(
        n_depth_bands=7,
        k_per_band=512,
        separate_kv_bands=True,
        variance_restore_max_gain=1.35,
        hidden=256,
        hub_id="playbox-05b-7b-longctx-v1",
    )
    kv_fit = {
        "qwen25_05b": (kv_s_tr[0][:, :, 1:, :].to(device), kv_s_tr[1][:, :, 1:, :].to(device)),
        "qwen25_7b": (kv_r_tr[0][:, :, 1:, :].to(device), kv_r_tr[1][:, :, 1:, :].to(device)),
    }
    t_fit0 = time.perf_counter()
    ridge_res = hub.fit_ridge_spokes(kv_fit, ridge_lam=2e-3)
    biorth_res = hub.train_spokes_biorth(kv_fit, steps=24, lr=1.5e-2, key_weight=2.0, rank=16, batch_size=32)

    qa_z_list = []
    with torch.no_grad():
        for sk_i, sv_i in qa_s_kv:
            qa_z_list.append(hub.encode("qwen25_05b", (sk_i.to(device), sv_i.to(device))).cpu())
    del kv_fit, kv_s_tr, kv_r_tr, qa_s_kv
    gc.collect()
    torch.cuda.empty_cache()

    m_r.to(device)
    dec7 = hub.decoders["qwen25_7b"].to(device)
    hub.encoders.cpu()
    opt = torch.optim.AdamW(dec7.parameters(), lr=4e-4, weight_decay=1e-4)
    qa_steps = 160
    grad_accum = 2
    loss_hist: list[float] = []
    np_rng = np.random.default_rng(2026)

    for _ in range(qa_steps):
        opt.zero_grad()
        step_loss = 0.0
        for _ in range(grad_accum):
            i = int(np_rng.integers(0, len(qa_z_list)))
            zb = qa_z_list[i].to(device)
            td = qa_teacher_data[i]
            pk_f, pv_f = dec7(zb)
            pk, pv = pk_f.to(dtype).clone(), pv_f.to(dtype).clone()
            pk[:, :, :1] = td["rk0"].to(device=device, dtype=dtype)
            pv[:, :, :1] = td["rv0"].to(device=device, dtype=dtype)
            cache_s = S.rope_cache(m_r, pk, pv, d_r)
            suffix_ids = td["suffix_ids"].to(device)
            past_len, seq_len = pk.shape[2], suffix_ids.shape[1]
            pos = torch.arange(past_len, past_len + seq_len, device=device, dtype=torch.long).unsqueeze(0)
            att = torch.ones((1, past_len + seq_len), device=device, dtype=torch.long)
            s_logits = m_r(input_ids=suffix_ids, attention_mask=att, position_ids=pos, past_key_values=cache_s, use_cache=False).logits
            a_len = td["a_len"]
            ans_s = s_logits[:, -(a_len + 1) : -1, :].float()
            ans_t = td["ans_t_logits"].to(device)
            ans_y = td["ans_targets"].to(device)
            ls, lt = F.log_softmax(ans_s, dim=-1), F.log_softmax(ans_t, dim=-1)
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
        max_new: int = 16,
        real_first: tuple[torch.Tensor, torch.Tensor] | None = None,
    ) -> str:
        if cache_kv is None:
            cache, past_len = None, 0
        else:
            k, v = cache_kv
            if real_first is not None:
                k, v = k.clone(), v.clone()
                k[:, :, 0], v[:, :, 0] = real_first[0][:, :, 0], real_first[1][:, :, 0]
            cache, past_len = S.rope_cache(model, k, v, rd), k.shape[2]
        cur_ids = prompt_ids
        gen_tokens: list[int] = []
        eos_id = tok.eos_token_id
        for _ in range(max_new):
            seq_len = cur_ids.shape[1]
            pos = torch.arange(past_len, past_len + seq_len, device=device, dtype=torch.long).unsqueeze(0)
            att = torch.ones((1, past_len + seq_len), device=device, dtype=torch.long)
            out = model(input_ids=cur_ids, attention_mask=att, position_ids=pos, past_key_values=cache, use_cache=True)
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

    def eval_suite(items: list[dict[str, Any]], label: str) -> dict[str, Any]:
        print(f"[eval] Running {label} ({len(items)} zero-leakage dossiers)...", flush=True)
        arms = {k: {"em": [], "contains": [], "f1": []} for k in ("no_context", "full_text_reprefill", "pkv1_05b_qa_distilled", "text_brief_05b_sidecar")}
        samples = []
        for idx, it in enumerate(items):
            ctx_ids = torch.tensor([tok_r.encode(it["context"], add_special_tokens=False)], device=device, dtype=torch.long)
            q_ids = torch.tensor([tok_r.encode(f"\nQuestion: {it['question']}\nAnswer concisely:", add_special_tokens=False)], device=device, dtype=torch.long)

            pred_no = greedy_generate_with_kv(m_r, tok_r, None, q_ids, d_r)

            with torch.no_grad():
                m_r(input_ids=ctx_ids, attention_mask=torch.ones_like(ctx_ids), use_cache=False)
                rk_full, rv_full = g_r.stack()
                g_r.k.clear()
                g_r.v.clear()
            pred_full = greedy_generate_with_kv(m_r, tok_r, (rk_full, rv_full), q_ids, d_r)

            ctx_body, edge_ids = ctx_ids[:, :-edge_k], ctx_ids[:, -edge_k:]
            with torch.no_grad():
                m_s(input_ids=ctx_body, attention_mask=torch.ones_like(ctx_body), use_cache=False)
                sk_b, sv_b = g_s.stack()
                g_s.k.clear()
                g_s.v.clear()
                pkt, _ = sidecar.encode_planner_intent("qwen25_05b", (sk_b.float(), sv_b.float()))
                z_dec = sidecar.dequantize_packet(pkt).to(device)
                pk_f, pv_f = hub.decode("qwen25_7b", z_dec)
                pk, pv = pk_f.to(dtype), pv_f.to(dtype)
            pred_pkv1 = greedy_generate_with_kv(
                m_r, tok_r, (pk, pv), torch.cat([edge_ids, q_ids], dim=1), d_r, real_first=(rk_full[:, :, :1], rv_full[:, :, :1])
            )

            bp_ids = torch.tensor([tok_s.encode(f"{it['context']}\nQuestion: {it['question']}\nExtract the exact value:", add_special_tokens=False)], device=device, dtype=torch.long)
            brief = greedy_generate_with_kv(m_s, tok_s, None, bp_ids, d_s, max_new=16)
            rb_ids = torch.tensor([tok_r.encode(f"Brief fact: {brief}\nQuestion: {it['question']}\nAnswer concisely:", add_special_tokens=False)], device=device, dtype=torch.long)
            pred_brief = greedy_generate_with_kv(m_r, tok_r, None, rb_ids, d_r, max_new=16)

            for name, pred in [
                ("no_context", pred_no),
                ("full_text_reprefill", pred_full),
                ("pkv1_05b_qa_distilled", pred_pkv1),
                ("text_brief_05b_sidecar", pred_brief),
            ]:
                em, ct, f1 = qa_metrics(pred, it["answer"])
                arms[name]["em"].append(em)
                arms[name]["contains"].append(ct)
                arms[name]["f1"].append(f1)

            if idx < 4:
                samples.append({
                    "depth": it["depth_frac"],
                    "question": it["question"],
                    "gold": it["answer"],
                    "no_context": pred_no,
                    "full_text": pred_full,
                    "pkv1_qa_distilled": pred_pkv1,
                    "text_brief_7b": pred_brief,
                })
        return {
            "n_eval": len(items),
            "avg_ctx_tokens": int(np.mean([len(tok_r.encode(x["context"], add_special_tokens=False)) for x in items])),
            "arms": {
                k: {
                    "exact_match": round(float(np.mean(v["em"])), 4),
                    "contains": round(float(np.mean(v["contains"])), 4),
                    "token_f1": round(float(np.mean(v["f1"])), 4),
                }
                for k, v in arms.items()
            },
            "samples": samples,
        }

    print("[5/6] Evaluating 512-token (in-dist) and 2,048-token (4x length generalization) suites...", flush=True)
    res_512 = eval_suite(val_512, "512-token repo QA")
    res_2048 = eval_suite(val_2048, "2048-token repo QA (4x length gen)")

    receipt: dict[str, Any] = {
        "schema": "playbox.l4_pkv1_longctx_colab.v1",
        "gpu": gpu_name,
        "peak_vram_gib": round(torch.cuda.max_memory_allocated() / (1024**3), 2),
        "sender_model": sid_name,
        "receiver_model": rec_name,
        "hub_fit": {
            "n_depth_bands": 7,
            "k_per_band": 512,
            "ridge_r2": {k: round(v, 4) for k, v in ridge_res["r2_by_model"].items()},
            "biorth_skipped_nonfinite": biorth_res["skipped_nonfinite"],
            "qa_loss_start": round(float(np.mean(loss_hist[:10])), 4),
            "qa_loss_end": round(float(np.mean(loss_hist[-10:])), 4),
            "fit_wall_sec": fit_wall_sec,
        },
        "zero_leakage_512tok": {k: v for k, v in res_512.items() if k != "samples"},
        "zero_leakage_2048tok": {k: v for k, v in res_2048.items() if k != "samples"},
        "samples_512": res_512["samples"],
        "samples_2048": res_2048["samples"],
        "total_wall_sec": round(time.perf_counter() - t0, 2),
    }
    receipt["receipt_sha256"] = canonical_sha256(receipt)

    out_path = Path("/content/l4_pkv1_longctx_colab_receipt.json")
    out_path.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print("\n=== ZERO-LEAKAGE LONG-CTX RECEIPT ===", flush=True)
    print(json.dumps({k: v for k, v in receipt.items() if not k.startswith("samples_")}, indent=2), flush=True)


if __name__ == "__main__":
    main()
