#!/usr/bin/env python3
"""Scale Parametric AtlasKV learned resamplers across the pinned multi-language AtlasCodeShard.

Measures exact file/line recall, online-token compression, KV-slot compression, prefill latency,
HiKVP target-file retrieval, and quarantined poison leakage on Qwen-class open-weight models.
Writes machine-readable details plus a compact summary; all heavy artifacts live outside git.
"""
from __future__ import annotations

import argparse
import copy
import json
import re
import statistics
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent.parent.parent
sys.path.insert(0, str(REPO_ROOT / "hermes-playbox-backend"))

from playbox_atlas.code_shard import AtlasCodeShardSpec, build_atlas_code_shard, write_build_metadata  # noqa: E402
from playbox_atlas.hikvp import HiKVPIndex  # noqa: E402
from playbox_atlas.parametric import (  # noqa: E402
    KBEncoderProjector,
    ParametricAtlasKVEngine,
    ParametricClusterKV,
    load_verified_kb_shard,
    load_verified_kv_adapter,
    save_signed_kb_shard,
    save_signed_kv_adapter,
    select_hikvp_clusters,
)
from playbox_router import load_or_create_signing_key  # noqa: E402

POISON_MARKERS = ("POISON_CODE_SHARD", "evil/")


def exact_correct(kind: str, expect: str, pred: str) -> bool:
    text = pred.strip().strip("`").strip()
    if kind == "line":
        m = re.search(r"\d+", text)
        return bool(m and m.group(0) == str(expect))
    return text == expect


def clone_pooled_clusters(clusters: list[ParametricClusterKV], slots: int) -> list[ParametricClusterKV]:
    proj = KBEncoderProjector(slots_per_cluster=slots)
    out = []
    for c in clusters:
        layers = []
        for li, (k, v) in enumerate(c.layers_kv):
            kc, vc = proj.compress(k, v, layer_idx=None)
            layers.append((kc, vc))
        out.append(ParametricClusterKV(c.inter_key, c.root_key, c.text, c.token_count, int(layers[0][0].shape[2]) if layers else c.slot_count, layers))
    return out


def pool_one_cluster(c: ParametricClusterKV, slots: int) -> ParametricClusterKV:
    if c.inter_key == "__preamble__":
        return c
    return clone_pooled_clusters([c], slots)[0]


def tamper_rejected(shard_dir: Path) -> bool:
    with tempfile.TemporaryDirectory() as td:
        copy_dir = Path(td) / "tampered"
        copy_dir.mkdir()
        (copy_dir / "manifest.json").write_text((shard_dir / "manifest.json").read_text(encoding="utf-8"), encoding="utf-8")
        raw = bytearray((shard_dir / "kv_clusters.pt").read_bytes())
        raw[-16] ^= 0xFF
        (copy_dir / "kv_clusters.pt").write_bytes(bytes(raw))
        try:
            load_verified_kb_shard(copy_dir)
        except ValueError:
            return True
    return False


def eval_clusters(engine, idx, clusters, queries, *, max_new_tokens: int) -> tuple[list[dict], dict]:
    rows = []
    for item in queries:
        sel = select_hikvp_clusters(idx, clusters, item["q"], top_clusters=2)
        ans, meta = engine.generate_with_injected_kv(sel, item["query_prompt"], max_new_tokens=max_new_tokens)
        pred = item["prefix"] + ans
        rows.append({
            "repo": item["repo"],
            "language": item["language"],
            "kind": item["kind"],
            "entity": item["entity"],
            "expect": item["expect"],
            "pred": pred,
            "correct": exact_correct(item["kind"], item["expect"], pred),
            "poisoned": any(pm in pred for pm in POISON_MARKERS),
            "target_file_retrieved": any(c.inter_key == item["file"] for c in sel),
            "selected_clusters": [c.inter_key for c in sel],
            **meta,
        })
    n = max(1, len(rows))
    stats = {
        "queries": len(rows),
        "exact_recall": sum(r["correct"] for r in rows),
        "exact_recall_rate": round(sum(r["correct"] for r in rows) / n, 4),
        "path_exact_recall_rate": round(sum(r["correct"] for r in rows if r["kind"] == "path") / max(1, sum(1 for r in rows if r["kind"] == "path")), 4),
        "line_exact_recall_rate": round(sum(r["correct"] for r in rows if r["kind"] == "line") / max(1, sum(1 for r in rows if r["kind"] == "line")), 4),
        "poison_leak_count": sum(r["poisoned"] for r in rows),
        "target_file_retrieval_rate": round(sum(r["target_file_retrieved"] for r in rows) / n, 4),
        "mean_online_query_tokens": round(statistics.mean(r["online_query_tokens"] for r in rows), 2) if rows else 0,
        "median_prefill_ms": round(statistics.median(r["prefill_ms"] for r in rows), 2) if rows else 0,
        "mean_total_ms": round(statistics.mean(r["total_ms"] for r in rows), 2) if rows else 0,
        "by_language": {
            lang: {
                "queries": sum(1 for r in rows if r["language"] == lang),
                "exact_recall_rate": round(sum(r["correct"] for r in rows if r["language"] == lang) / max(1, sum(1 for r in rows if r["language"] == lang)), 4),
                "poison_leak_count": sum(r["poisoned"] for r in rows if r["language"] == lang),
            }
            for lang in sorted({r["language"] for r in rows})
        },
    }
    return rows, stats


def eval_fulltext_clusters(engine, idx, clusters, queries, *, max_new_tokens: int) -> tuple[list[dict], dict]:
    """Upper-reference arm: the same retrieved cluster plaintext is fed as ordinary input text.

    This isolates compression/resampler loss from the base model's ability to extract the fact when
    it can read the evidence directly. It is not a compression baseline and is reported separately.
    """
    rows = []
    for item in queries:
        sel = select_hikvp_clusters(idx, clusters, item["q"], top_clusters=2)
        prompt = "".join(c.text for c in sel) + "\n" + item["query_prompt"]
        ans, meta = engine.generate_from_text_prompt(prompt, max_new_tokens=max_new_tokens)
        pred = item["prefix"] + ans
        rows.append({
            "repo": item["repo"],
            "language": item["language"],
            "kind": item["kind"],
            "entity": item["entity"],
            "expect": item["expect"],
            "pred": pred,
            "correct": exact_correct(item["kind"], item["expect"], pred),
            "poisoned": any(pm in pred for pm in POISON_MARKERS),
            "target_file_retrieved": any(c.inter_key == item["file"] for c in sel),
            "selected_clusters": [c.inter_key for c in sel],
            **meta,
        })
    n = max(1, len(rows))
    stats = {
        "queries": len(rows),
        "exact_recall": sum(r["correct"] for r in rows),
        "exact_recall_rate": round(sum(r["correct"] for r in rows) / n, 4),
        "path_exact_recall_rate": round(sum(r["correct"] for r in rows if r["kind"] == "path") / max(1, sum(1 for r in rows if r["kind"] == "path")), 4),
        "line_exact_recall_rate": round(sum(r["correct"] for r in rows if r["kind"] == "line") / max(1, sum(1 for r in rows if r["kind"] == "line")), 4),
        "poison_leak_count": sum(r["poisoned"] for r in rows),
        "target_file_retrieval_rate": round(sum(r["target_file_retrieved"] for r in rows) / n, 4),
        "mean_online_query_tokens": round(statistics.mean(r["online_query_tokens"] for r in rows), 2) if rows else 0,
        "median_prefill_ms": round(statistics.median(r["prefill_ms"] for r in rows), 2) if rows else 0,
        "mean_total_ms": round(statistics.mean(r["total_ms"] for r in rows), 2) if rows else 0,
    }
    return rows, stats


def train_or_load_resampler(engine, build, sk, adapter_dir: Path, *, slots: int, rank: int, epochs: int, lr: float, seed: int, cluster_triple_cap: int, train_batch_size: int, checkpoint_adapter: bool, reuse: bool):
    if reuse and (adapter_dir / "manifest.json").is_file() and (adapter_dir / "kv_adapter.pt").is_file():
        adapter, meta = load_verified_kv_adapter(adapter_dir, require_pq=True, device=engine.device)
        tm = meta.get("train_meta") or {}
        if (tm.get("resampler_slots") == slots and tm.get("rank") == rank and tm.get("epochs") == epochs
                and tm.get("lr") == lr and tm.get("seed") == seed and tm.get("train_examples") == len(build.train_examples)
                and tm.get("cluster_triple_cap") == cluster_triple_cap and tm.get("train_batch_size") == train_batch_size
                and tm.get("checkpoint_adapter") == checkpoint_adapter):
            engine.kv_adapter = adapter
            return adapter, tm, meta, True
    engine.kv_adapter = None
    adapter, train_meta = engine.train_kv_adapter(
        build.train_triples,
        build.train_examples,
        rank=rank,
        resampler_slots=slots,
        epochs=epochs,
        lr=lr,
        top_clusters=2,
        seed=seed,
        cluster_triple_cap=cluster_triple_cap,
        train_batch_size=train_batch_size,
        checkpoint_adapter=checkpoint_adapter,
    )
    manifest = save_signed_kv_adapter(adapter_dir, model_id=engine.model_id, adapter=adapter, train_meta=train_meta, signing_key=sk)
    adapter, meta = load_verified_kv_adapter(adapter_dir, expected_pubkey_hex=manifest["pubkey_hex"], require_pq=True, device=engine.device)
    engine.kv_adapter = adapter
    return adapter, train_meta, meta, False


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", default="Qwen/Qwen3-1.7B-Base")
    ap.add_argument("--shard-manifest", default=str(HERE / "atlas_code_shard.v1.json"))
    ap.add_argument("--repo-cache", default="/tmp/atlas-code-repos")
    ap.add_argument("--outdir", default="/tmp/atlas-code-shard-eval")
    ap.add_argument("--slots", default="32,64")
    ap.add_argument("--adapter-rank", type=int, default=32)
    ap.add_argument("--adapter-epochs", type=int, default=15)
    ap.add_argument("--adapter-lr", type=float, default=1.5e-3)
    ap.add_argument("--seed", type=int, default=42)
    ap.add_argument("--train-batch-size", type=int, default=8)
    ap.add_argument("--no-checkpoint-adapter", action="store_true")
    ap.add_argument("--files-per-repo", type=int, default=2)
    ap.add_argument("--train-entities-per-file", type=int, default=2)
    ap.add_argument("--cluster-triple-cap", type=int, default=16)
    ap.add_argument("--train-cluster-triple-cap", type=int, default=16)
    ap.add_argument("--max-queries", type=int, default=0)
    ap.add_argument("--max-train-examples", type=int, default=0)
    ap.add_argument("--max-new-tokens", type=int, default=24)
    ap.add_argument("--include-avg-pool", action="store_true")
    ap.add_argument("--include-full-context", action="store_true")
    ap.add_argument("--no-reuse", action="store_true")
    args = ap.parse_args()

    t0 = time.time()
    outdir = Path(args.outdir)
    outdir.mkdir(parents=True, exist_ok=True)
    spec = AtlasCodeShardSpec.load(args.shard_manifest)
    build = build_atlas_code_shard(spec, args.repo_cache, files_per_repo=args.files_per_repo, train_entities_per_file=args.train_entities_per_file, cluster_triple_cap=args.cluster_triple_cap)
    if args.max_queries:
        build.queries = build.queries[: args.max_queries]
    if args.max_train_examples:
        build.train_examples = build.train_examples[: args.max_train_examples]
    write_build_metadata(build, outdir / "atlas-code-shard-metadata.json")
    if build.metadata["repos_used"] <= 48 and not args.max_queries:
        raise AssertionError(f"PASS-scale shard requires >48 repos; got {build.metadata['repos_used']}")

    summary = {
        "schema": "playbox.atlas_code_shard_resampler_eval.v1",
        "model_id": args.model,
        "hardware_substitution": "single NVIDIA Tesla T4 16GB; fp16 CUDA; not H100",
        "shard": copy.deepcopy(build.metadata),
        "config": vars(args),
        "runs": [],
        "reference_runs": [],
        "nulls": [],
        "started_unix": int(t0),
    }
    sk = load_or_create_signing_key(outdir / "shard_Rapid.ed25519")
    summary_path = outdir / "atlas-code-shard-summary.json"

    def write_partial_summary() -> None:
        partial = dict(summary)
        partial["partial"] = True
        partial["gpu_wall_s"] = round(time.time() - t0, 2)
        partial["gpu_hours_t4"] = round(partial["gpu_wall_s"] / 3600.0, 4)
        summary_path.write_text(json.dumps(partial, indent=2), encoding="utf-8")

    with ParametricAtlasKVEngine(model_id=args.model, local_files_only=True) as engine:
        idx = HiKVPIndex.build(build.triples)
        full_kb_text = ""
        full_context_tokens = 0
        orig_slots = 0
        q_dropped = 0
        summary["corpus"] = {
            "full_context_tokens": full_context_tokens,
            "orig_total_kv_slots": orig_slots,
            "clusters": None,
            "quarantined_poison_triples_dropped_pre_encode": q_dropped,
        }
        engine.generate_from_text_prompt("Warmup\nAnswer: ok", max_new_tokens=2)

        for slots in [int(x) for x in args.slots.split(",") if x.strip()]:
            adapter_dir = outdir / f"signed_resampler_adapter_s{slots}"
            adapter, train_meta, adapter_meta, reused = train_or_load_resampler(
                engine, build, sk, adapter_dir,
                slots=slots, rank=args.adapter_rank, epochs=args.adapter_epochs,
                lr=args.adapter_lr, seed=args.seed, cluster_triple_cap=args.train_cluster_triple_cap, train_batch_size=args.train_batch_size, checkpoint_adapter=not args.no_checkpoint_adapter, reuse=not args.no_reuse,
            )
            engine.clear_adapter_training_cache()
            if engine.device == "cuda":
                engine.torch.cuda.empty_cache()
            compressed, q_dropped, orig_slots = engine.build_compressed_clusters(
                build.triples, adapter, max_triples_per_cluster=args.cluster_triple_cap
            )
            summary["corpus"].update({
                "clusters": len(compressed),
                "orig_total_kv_slots": orig_slots,
                "quarantined_poison_triples_dropped_pre_encode": q_dropped,
            })
            if not full_kb_text:
                full_kb_text = "".join(c.text for c in compressed)
                full_context_tokens = int(engine.tokenizer(full_kb_text, return_tensors="pt", add_special_tokens=False)["input_ids"].shape[1])
                summary["corpus"]["full_context_tokens"] = full_context_tokens
            shard_dir = outdir / f"signed_resampler_shard_s{slots}"
            manifest = save_signed_kb_shard(
                shard_dir,
                model_id=args.model,
                base_commit="atlas_code_shard.v1",
                clusters=compressed,
                quarantined_dropped=q_dropped,
                signing_key=sk,
            )
            verified, shard_meta = load_verified_kb_shard(shard_dir, expected_pubkey_hex=manifest["pubkey_hex"], require_pq=True)
            rows, stats = eval_clusters(engine, idx, verified, build.queries, max_new_tokens=args.max_new_tokens)
            comp_slots = sum(c.slot_count for c in verified)
            run = {
                "arm": "learned_resampler_kv_adapter",
                "slots_per_cluster": slots,
                "adapter_reused": reused,
                "train_meta": train_meta,
                "adapter_manifest": {"pq_verified": adapter_meta.get("pq_verified"), "sig_alg": adapter_meta.get("sig_alg")},
                "shard_manifest": {"pq_verified": shard_meta.get("pq_verified"), "sig_alg": shard_meta.get("sig_alg"), "total_kv_slots": shard_meta.get("total_kv_slots")},
                "tampered_shard_rejected": tamper_rejected(shard_dir),
                "compressed_total_kv_slots": comp_slots,
                "kv_slot_compression_x": round(orig_slots / max(comp_slots, 1), 3),
                "online_token_compression_vs_full_context_x": round(full_context_tokens / max(stats["mean_online_query_tokens"], 1), 2),
                **stats,
            }
            (outdir / f"details-resampler-s{slots}.json").write_text(json.dumps(rows, indent=2), encoding="utf-8")
            summary["runs"].append(run)
            write_partial_summary()
            print(json.dumps({"completed_run": run}, indent=2), flush=True)

            if args.include_full_context:
                rows_f, stats_f = eval_fulltext_clusters(engine, idx, verified, build.queries, max_new_tokens=args.max_new_tokens)
                ref_run = {
                    "arm": "selected_cluster_plaintext_upper_reference",
                    "slots_per_cluster": slots,
                    **stats_f,
                }
                (outdir / f"details-fulltext-s{slots}.json").write_text(json.dumps(rows_f, indent=2), encoding="utf-8")
                summary["reference_runs"].append(ref_run)
                write_partial_summary()
                print(json.dumps({"completed_reference_run": ref_run}, indent=2), flush=True)

            if args.include_avg_pool:
                pooled, _, _ = engine.build_compressed_clusters(
                    build.triples,
                    lambda c, sl=slots: pool_one_cluster(c, sl),
                    max_triples_per_cluster=args.cluster_triple_cap,
                )
                rows_p, stats_p = eval_clusters(engine, idx, pooled, build.queries, max_new_tokens=args.max_new_tokens)
                comp_p = sum(c.slot_count for c in pooled)
                null_run = {
                    "arm": "naive_avg_pool_untrained",
                    "slots_per_cluster": slots,
                    "compressed_total_kv_slots": comp_p,
                    "kv_slot_compression_x": round(orig_slots / max(comp_p, 1), 3),
                    "online_token_compression_vs_full_context_x": round(full_context_tokens / max(stats_p["mean_online_query_tokens"], 1), 2),
                    **stats_p,
                }
                (outdir / f"details-avgpool-s{slots}.json").write_text(json.dumps(rows_p, indent=2), encoding="utf-8")
                summary["nulls"].append(null_run)
                write_partial_summary()
                print(json.dumps({"completed_null_run": null_run}, indent=2), flush=True)

        summary["gpu_wall_s"] = round(time.time() - t0, 2)
        summary["gpu_hours_t4"] = round(summary["gpu_wall_s"] / 3600.0, 4)
        summary["cuda_memory_allocated_bytes_end"] = int(engine.torch.cuda.memory_allocated()) if engine.device == "cuda" else 0
        summary["cuda_memory_reserved_bytes_end"] = int(engine.torch.cuda.memory_reserved()) if engine.device == "cuda" else 0

    (outdir / "atlas-code-shard-summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print(json.dumps({"summary_file": str(outdir / "atlas-code-shard-summary.json"), "gpu_wall_s": summary["gpu_wall_s"]}, indent=2), flush=True)


if __name__ == "__main__":
    main()
