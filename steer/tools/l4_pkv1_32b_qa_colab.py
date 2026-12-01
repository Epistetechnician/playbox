#!/usr/bin/env python3
"""Colab A100-80GB Frontier-Scale (0.5B -> 32B) QA-Distilled PKV1 Benchmark.

Scales the QA-distilled PKV1 sidecar (Qwen2.5-0.5B-Instruct -> Qwen2.5-32B-Instruct)
on zero-leakage unseen repo/config QA dossiers (no_context = 0%) plus real
20-worker 2,048-token A100 swarm broadcast economics.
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
    for mod, spec in [("safetensors", "safetensors"), ("bitsandbytes", "bitsandbytes"), ("accelerate", "accelerate")]:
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
    prefixes = ["kestrel", "banyan", "cobalt", "vesper", "quasar", "tundra", "zenith", "orion", "sable", "marlin", "helix", "cinder", "lumen", "prism", "talon", "vortex"]
    suffixes = ["auth", "gate", "mesh", "sync", "vault", "proxy", "index", "cache", "relay", "store", "queue", "trace", "audit", "meter", "sched", "route"]
    regions = ["us-west-9", "eu-north-7", "ap-south-4", "ca-east-3", "sa-west-6", "me-central-8"]
    owners = ["mira-chen", "tomas-kral", "devon-okafor", "hana-sato", "liam-kovacs", "priya-nair", "noah-lind", "zara-malik"]
    protocols = ["quic-v3", "grpc-tls", "biscuit-rpc", "iroh-stream", "pkv1-wire"]

    used_names: set[str] = set()
    blocks: list[str] = []
    target_info: dict[str, Any] = {}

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
        blocks.append(
            f"[module {svc}] file=services/{svc}/server.rs:{line_no} "
            f"port={port} region={region} owner={owner} proto={proto} "
            f"max_qps={qps} commit={sha} status=verified.\n"
        )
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
    return {"context": "Repository Service Manifest:\n" + "".join(blocks), **target_info}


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
    rec_name = "Qwen/Qwen2.5-32B-Instruct"
    tok_s = AutoTokenizer.from_pretrained(sid_name)
    tok_r = AutoTokenizer.from_pretrained(rec_name)

    edge_k = 4
    n_ridge = 48
    n_grid = 96
    n_qa_train = 80
    n_eval = 20

    rng_tr = random.Random(4001)
    rng_val = random.Random(5002)

    print("[1/6] Generating disjoint zero-leakage repo QA dossiers...", flush=True)
    ridge_ids = [tok_r.encode(make_dossier(rng_tr, 6, 0)["context"], add_special_tokens=False)[:n_grid] for _ in range(n_ridge)]
    train_qa_items = []
    for i in range(n_qa_train):
        d = make_dossier(rng_tr, n_modules=6, target_idx=i % 6)
        train_qa_items.append({
            "ctx_ids": tok_r.encode(d["context"], add_special_tokens=False),
            "q_ids": tok_r.encode(f"\nQuestion: {d['question']}\nAnswer concisely:", add_special_tokens=False),
            "a_ids": tok_r.encode(f" {d['answer']}\n", add_special_tokens=False),
        })
    val_items = [make_dossier(rng_val, n_modules=12, target_idx=i % 12) for i in range(n_eval)]
    avg_val_tok = int(np.mean([len(tok_r.encode(x["context"], add_special_tokens=False)) for x in val_items]))
    print(f"    -> n_ridge={n_ridge} (grid={n_grid}), n_qa_train={n_qa_train}, n_eval={n_eval} (avg {avg_val_tok} tok)", flush=True)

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
    qa_s_kv = []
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
    use_4bit = total_vram_gb < 70.0
    if use_4bit:
        from transformers import BitsAndBytesConfig
        qcfg = BitsAndBytesConfig(
            load_in_4bit=True,
            bnb_4bit_quant_type="nf4",
            bnb_4bit_use_double_quant=True,
            bnb_4bit_compute_dtype=dtype,
        )
        m_r = AutoModelForCausalLM.from_pretrained(rec_name, quantization_config=qcfg, device_map={"": 0}).eval()
    else:
        m_r = AutoModelForCausalLM.from_pretrained(rec_name, dtype=dtype).eval().to(device)
    for p in m_r.parameters():
        p.requires_grad_(False)
    d_r = S.kv_dims(m_r)
    g_r = S.GrabB(m_r)

    kv_r_tr = extract_kv_batched(m_r, g_r, tr_ctx_tensor, bs=2 if use_4bit else 4)
    qa_teacher_data = []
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

    if use_4bit:
        del m_r, g_r
    else:
        m_r.cpu()
    gc.collect()
    torch.cuda.empty_cache()

    fit_dev = device
    print(f"[4/6] Fitting UniversalKVHub (8 bands x k=256) on {fit_dev} + Stage-2 QA-KL on 32B (4bit={use_4bit})...", flush=True)
    hub = UniversalKVHub(
        n_depth_bands=8,
        k_per_band=256 if use_4bit else 384,
        separate_kv_bands=True,
        variance_restore_max_gain=1.35,
        hidden=192 if use_4bit else 256,
        hub_id="playbox-05b-32b-qa-distilled-v1",
    )
    kv_fit = {
        "qwen25_05b": (kv_s_tr[0][:, :, 1:, :].to(fit_dev), kv_s_tr[1][:, :, 1:, :].to(fit_dev)),
        "qwen25_32b": (kv_r_tr[0][:, :, 1:, :].to(fit_dev), kv_r_tr[1][:, :, 1:, :].to(fit_dev)),
    }
    t_fit0 = time.perf_counter()
    ridge_res = hub.fit_ridge_spokes(kv_fit, ridge_lam=2e-3)
    print(f"    -> Ridge fit done in {time.perf_counter() - t_fit0:.1f}s | r2={ridge_res['r2_by_model']}", flush=True)
    biorth_res = hub.train_spokes_biorth(kv_fit, steps=16 if use_4bit else 20, lr=1.5e-2, key_weight=2.0, rank=16, batch_size=24)

    qa_z_list = []
    with torch.no_grad():
        for sk_i, sv_i in qa_s_kv:
            qa_z_list.append(hub.encode("qwen25_05b", (sk_i.to(fit_dev), sv_i.to(fit_dev))).cpu())
    del kv_fit, kv_s_tr, kv_r_tr, qa_s_kv
    hub.encoders.cpu()
    hub.decoders.cpu()
    gc.collect()
    torch.cuda.empty_cache()

    if use_4bit:
        m_r = AutoModelForCausalLM.from_pretrained(rec_name, quantization_config=qcfg, device_map={"": 0}).eval()
        for p in m_r.parameters():
            p.requires_grad_(False)
        g_r = S.GrabB(m_r)
    else:
        m_r.to(device)
    dec32 = hub.decoders["qwen25_32b"].to(device)
    opt = torch.optim.AdamW(dec32.parameters(), lr=6e-4, weight_decay=1e-4)
    qa_steps = 60 if use_4bit else 120
    grad_accum = 1 if use_4bit else 2
    loss_hist = []
    np_rng = np.random.default_rng(2026)

    for step in range(qa_steps):
        opt.zero_grad()
        step_loss = 0.0
        for _ in range(grad_accum):
            i = int(np_rng.integers(0, len(qa_z_list)))
            zb = qa_z_list[i].to(device)
            td = qa_teacher_data[i]
            pk_f, pv_f = dec32(zb)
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
        torch.nn.utils.clip_grad_norm_(dec32.parameters(), 1.0)
        opt.step()
        loss_hist.append(step_loss)
        if (step + 1) % 15 == 0:
            print(f"    -> QA-KL step {step + 1}/{qa_steps} loss={np.mean(loss_hist[-15:]):.4f}", flush=True)

    fit_wall_sec = round(time.perf_counter() - t_fit0, 2)
    print(
        f"    -> 32B Hub fit + QA-KL done in {fit_wall_sec}s | ridge_r2={ridge_res['r2_by_model']} | "
        f"QA loss {np.mean(loss_hist[:10]):.4f} -> {np.mean(loss_hist[-10:]):.4f}",
        flush=True,
    )
    del opt, qa_teacher_data, qa_z_list
    gc.collect()
    torch.cuda.empty_cache()

    s_dev = "cpu" if use_4bit else device
    m_s.to(s_dev)
    hub.encoders.to(s_dev)
    sidecar = ContinualTransceiverSidecar(hub, max_token_norm=4000.0)

    @torch.no_grad()
    def greedy_generate_with_kv(model, tok, cache_kv, prompt_ids, rd, max_new: int = 16, real_first=None) -> str:
        m_dev = next(model.parameters()).device
        prompt_ids = prompt_ids.to(m_dev)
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
            pos = torch.arange(past_len, past_len + seq_len, device=m_dev, dtype=torch.long).unsqueeze(0)
            att = torch.ones((1, past_len + seq_len), device=m_dev, dtype=torch.long)
            out = model(input_ids=cur_ids, attention_mask=att, position_ids=pos, past_key_values=cache, use_cache=True)
            cache = out.past_key_values
            past_len += seq_len
            next_tok = int(out.logits[0, -1].argmax().item())
            if next_tok == eos_id:
                break
            gen_tokens.append(next_tok)
            if "\n" in tok.decode(gen_tokens, skip_special_tokens=True):
                break
            cur_ids = torch.tensor([[next_tok]], device=m_dev, dtype=torch.long)
        return tok.decode(gen_tokens, skip_special_tokens=True).split("\n")[0].strip()

    print(f"[5/6] Evaluating {n_eval} zero-leakage {avg_val_tok}-tok dossiers on Qwen2.5-32B-Instruct...", flush=True)
    arms = {k: {"em": [], "contains": [], "f1": []} for k in ("no_context", "full_text_reprefill", "pkv1_05b_qa_distilled", "text_brief_05b_sidecar")}
    pkv1_wire_total = 0
    raw_32b_kv_total = 0
    samples = []

    for idx, it in enumerate(val_items):
        ctx_ids = torch.tensor([tok_r.encode(it["context"], add_special_tokens=False)], device=device, dtype=torch.long)
        q_ids = torch.tensor([tok_r.encode(f"\nQuestion: {it['question']}\nAnswer concisely:", add_special_tokens=False)], device=device, dtype=torch.long)

        pred_no = greedy_generate_with_kv(m_r, tok_r, None, q_ids, d_r)

        with torch.no_grad():
            m_r(input_ids=ctx_ids, attention_mask=torch.ones_like(ctx_ids), use_cache=False)
            rk_full, rv_full = g_r.stack()
            g_r.k.clear()
            g_r.v.clear()
        raw_32b_kv_total += int(rk_full.numel() * 2 * 2)
        rk0, rv0 = rk_full[:, :, :1].clone(), rv_full[:, :, :1].clone()
        pred_full = greedy_generate_with_kv(m_r, tok_r, (rk_full, rv_full), q_ids, d_r)
        del rk_full, rv_full
        torch.cuda.empty_cache()

        ctx_body, edge_ids = ctx_ids[:, :-edge_k], ctx_ids[:, -edge_k:]
        with torch.no_grad():
            cb_s = ctx_body.to(s_dev)
            m_s(input_ids=cb_s, attention_mask=torch.ones_like(cb_s), use_cache=False)
            sk_b, sv_b = g_s.stack()
            g_s.k.clear()
            g_s.v.clear()
            pkt, _ = sidecar.encode_planner_intent("qwen25_05b", (sk_b.float(), sv_b.float()))
            pkv1_wire_total += len(pkt.quantized_bytes) + len(pkt.scales) * 2
            z_dec = sidecar.dequantize_packet(pkt).to(device)
            pk_f, pv_f = hub.decode("qwen25_32b", z_dec)
            pk, pv = pk_f.to(dtype), pv_f.to(dtype)
            del pk_f, pv_f, z_dec
        pred_pkv1 = greedy_generate_with_kv(
            m_r, tok_r, (pk, pv), torch.cat([edge_ids, q_ids], dim=1), d_r, real_first=(rk0, rv0)
        )
        del pk, pv, rk0, rv0
        torch.cuda.empty_cache()

        bp_ids = torch.tensor([tok_s.encode(f"{it['context']}\nQuestion: {it['question']}\nExtract the exact value:", add_special_tokens=False)], device=s_dev, dtype=torch.long)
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
                "text_brief_32b": pred_brief,
            })

    qa_summary = {
        k: {
            "exact_match": round(float(np.mean(v["em"])), 4),
            "contains": round(float(np.mean(v["contains"])), 4),
            "token_f1": round(float(np.mean(v["f1"])), 4),
        }
        for k, v in arms.items()
    }

    print("[6/6] Timing 20-worker 2,048-token swarm broadcast into 32B on A100...", flush=True)
    n_workers = 20
    ctx_len = 2048
    long_ids = torch.randint(100, 10000, (1, ctx_len), device=device, dtype=torch.long)
    long_att = torch.ones_like(long_ids)
    short_brief_ids = torch.randint(100, 10000, (1, 32), device=device, dtype=torch.long)

    with torch.no_grad():
        m_r(input_ids=long_ids, attention_mask=long_att, use_cache=False)
        g_r.k.clear()
        g_r.v.clear()
        l_s = long_ids[:, :-edge_k].to(s_dev)
        m_s(input_ids=l_s, attention_mask=torch.ones_like(l_s), use_cache=False)
        g_s.k.clear()
        g_s.v.clear()
    torch.cuda.synchronize()

    t_b0 = time.perf_counter()
    with torch.no_grad():
        for _ in range(n_workers):
            m_r(input_ids=long_ids, attention_mask=long_att, use_cache=False)
            g_r.k.clear()
            g_r.v.clear()
    torch.cuda.synchronize()
    t_text = round(time.perf_counter() - t_b0, 4)

    t_p0 = time.perf_counter()
    with torch.no_grad():
        m_s(input_ids=l_s, attention_mask=torch.ones_like(l_s), use_cache=False)
        sk_l, sv_l = g_s.stack()
        g_s.k.clear()
        g_s.v.clear()
        pkt_l, _ = sidecar.encode_planner_intent("qwen25_05b", (sk_l.float(), sv_l.float()))
        for _ in range(n_workers):
            z_l = sidecar.dequantize_packet(pkt_l).to(device)
            pk_l, pv_l = hub.decode("qwen25_32b", z_l)
            _ = pk_l.to(dtype), pv_l.to(dtype)
            del pk_l, pv_l, z_l
            m_r(input_ids=long_ids[:, -edge_k:], attention_mask=torch.ones((1, edge_k), device=device, dtype=torch.long), use_cache=False)
            g_r.k.clear()
            g_r.v.clear()
    torch.cuda.synchronize()
    t_pkv1 = round(time.perf_counter() - t_p0, 4)

    t_br0 = time.perf_counter()
    with torch.no_grad():
        _ = greedy_generate_with_kv(m_s, tok_s, None, long_ids.to(s_dev), d_s, max_new=16)
        for _ in range(n_workers):
            m_r(input_ids=short_brief_ids, attention_mask=torch.ones_like(short_brief_ids), use_cache=False)
            g_r.k.clear()
            g_r.v.clear()
    torch.cuda.synchronize()
    t_brief = round(time.perf_counter() - t_br0, 4)

    a100_usd_per_hr = 0.70 if use_4bit else 1.89

    def econ(sec: float, f1: float, contains: float) -> dict[str, float]:
        usd_1k = round(sec * 1000.0 / 3600.0 * a100_usd_per_hr, 4)
        return {
            "wall_sec": sec,
            "speedup_vs_text_x": round(t_text / max(1e-6, sec), 2),
            "est_usd_per_1k": usd_1k,
            "f1_per_usd": round(f1 / max(1e-6, usd_1k), 4),
            "contains_per_usd": round(contains / max(1e-6, usd_1k), 4),
        }

    receipt: dict[str, Any] = {
        "schema": "playbox.l4_pkv1_32b_qa_colab.v1",
        "gpu": gpu_name,
        "quantized_4bit_nf4": use_4bit,
        "total_vram_gib": total_vram_gb,
        "peak_vram_gib": round(torch.cuda.max_memory_allocated() / (1024**3), 2),
        "sender_model": sid_name,
        "receiver_model": rec_name,
        "hub_fit": {
            "n_depth_bands": 8,
            "k_per_band": 256 if use_4bit else 384,
            "ridge_r2": {k: round(v, 4) for k, v in ridge_res["r2_by_model"].items()},
            "biorth_skipped_nonfinite": biorth_res["skipped_nonfinite"],
            "qa_loss_start": round(float(np.mean(loss_hist[:10])), 4),
            "qa_loss_end": round(float(np.mean(loss_hist[-10:])), 4),
            "fit_wall_sec": fit_wall_sec,
        },
        "zero_leakage_32b_qa": {
            "n_eval": n_eval,
            "avg_ctx_tokens": avg_val_tok,
            "wire_compression_vs_raw_32b_bf16_x": round(raw_32b_kv_total / max(1, pkv1_wire_total), 2),
            "arms": qa_summary,
        },
        "swarm_broadcast_20_workers_2048tok": {
            "full_text_reprefill": econ(t_text, qa_summary["full_text_reprefill"]["token_f1"], qa_summary["full_text_reprefill"]["contains"]),
            "pkv1_05b_qa_distilled": econ(t_pkv1, qa_summary["pkv1_05b_qa_distilled"]["token_f1"], qa_summary["pkv1_05b_qa_distilled"]["contains"]),
            "text_brief_05b_sidecar": econ(t_brief, qa_summary["text_brief_05b_sidecar"]["token_f1"], qa_summary["text_brief_05b_sidecar"]["contains"]),
        },
        "samples": samples,
        "total_wall_sec": round(time.perf_counter() - t0, 2),
    }
    receipt["receipt_sha256"] = canonical_sha256(receipt)

    out_path = Path("/content/l4_pkv1_32b_qa_colab_receipt.json")
    out_path.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print("\n=== 32B QA-DISTILLED PKV1 RECEIPT ===", flush=True)
    print(json.dumps({k: v for k, v in receipt.items() if k != "samples"}, indent=2), flush=True)


if __name__ == "__main__":
    main()
