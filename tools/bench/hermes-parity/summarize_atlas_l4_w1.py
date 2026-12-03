#!/usr/bin/env python3
"""Render fleet-W1 AtlasKV/L4 JSON summaries into a markdown report with explicit nulls."""
from __future__ import annotations

import argparse
import json
from pathlib import Path


def pct(x):
    return "n/a" if x is None else f"{100 * float(x):.1f}%"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--atlas", nargs="+", required=True)
    ap.add_argument("--l4", default=None)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()
    atlas = [json.loads(Path(p).read_text()) for p in args.atlas]
    lines = [
        "# Fleet W1 AtlasKV/L4 Tesla T4 results",
        "",
        "Verification level: **single-machine, single-GPU reproduction** (one NVIDIA Tesla T4 16 GB, fp16 CUDA for AtlasKV). This is not multi-node or independent-hardware replication.",
        "",
        "## AtlasCodeShard",
        "",
    ]
    if atlas:
        sh = atlas[0]["shard"]
        lines += [
            f"- Repositories: **{sh['repos_used']}** ({sh['language_counts']}); eval queries: **{sh['eval_queries']}**; train/eval file overlap: **{len(sh['train_eval_file_overlap'])}**.",
            f"- Cluster cap: **{sh.get('cluster_triple_cap')} triples/file**; this is reported explicitly and is not whole-repository coverage.",
            "- Poison records are quarantined before KV encoding; a leak means a forbidden marker appeared in generated output.",
            "",
            "| model | slots | exact recall | path | line | poison leaks | retrieval | online-token compression | KV-slot compression | train wall (min) |",
            "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
        ]
    for d in atlas:
        for r in d["runs"]:
            lines.append(
                f"| {d['model_id']} | {r['slots_per_cluster']} | {pct(r['exact_recall_rate'])} | {pct(r['path_exact_recall_rate'])} | {pct(r['line_exact_recall_rate'])} | {r['poison_leak_count']} | {pct(r['target_file_retrieval_rate'])} | {r['online_token_compression_vs_full_context_x']}× | {r['kv_slot_compression_x']}× | {r['train_meta']['train_wall_s'] / 60:.1f} |"
            )
    refs = [r for d in atlas for r in d.get("reference_runs", [])]
    if refs:
        lines += ["", "### Plaintext extraction ceiling (same retrieved clusters)", "", "| model | slots | exact recall | path | line | poison leaks |", "|---|---:|---:|---:|---:|---:|"]
        for d in atlas:
            for r in d.get("reference_runs", []):
                lines.append(f"| {d['model_id']} | {r['slots_per_cluster']} | {pct(r['exact_recall_rate'])} | {pct(r['path_exact_recall_rate'])} | {pct(r['line_exact_recall_rate'])} | {r['poison_leak_count']} |")
    nulls = [r for d in atlas for r in d.get("nulls", [])]
    if nulls:
        lines += ["", "### Naive average-pooling nulls", "", "| model | slots | exact recall | path | line | poison leaks |", "|---|---:|---:|---:|---:|---:|"]
        for d in atlas:
            for r in d.get("nulls", []):
                lines.append(f"| {d['model_id']} | {r['slots_per_cluster']} | {pct(r['exact_recall_rate'])} | {pct(r['path_exact_recall_rate'])} | {pct(r['line_exact_recall_rate'])} | {r['poison_leak_count']} |")
    if args.l4:
        l4 = json.loads(Path(args.l4).read_text())
        lines += ["", "## L4 v2 T4 ablations", "", f"Hardware substitution: {l4['scaling']['hardware_substitution']}.", ""]
        sc = l4["scaling"]
        lines.append(f"Batch-item draws: configured {sc['configured_recipe']['batch_item_draws']} vs original {sc['original_recipe']['batch_item_draws']} ({sc['configured_fraction_of_original_batch_item_draws']:.1%}); parity at this batch size requires {sc['steps_needed_at_configured_bs_for_original_draws']} total steps.")
        lines += ["", "| ablation | seed | B_edge | B_plain cache-only | specificity | train wall (min) |", "|---|---:|---:|---:|---:|---:|"]
        for r in l4["rows"]:
            lines.append(f"| {r['ablation']} | {r['train_seed']} | {r['B_edge']} | {r['B_plain']} | {r['specificity']} | {r['train_wall_s'] / 60:.1f} |")
        lines += ["", "### Seed variance", "", "```json", json.dumps(l4["variance"], indent=2), "```"]
    lines += ["", "## Negative results and limits", "", "- Naive average-pooling is reported separately whenever enabled; it is not hidden by the learned-resampler result.", "- L4 exact ridge fitting scales as an approximately 18k×18k float64 solve per layer group for the Qwen3-4B→Llama-3.2-3B pair; on a 16 GB T4 this falls back to CPU and is the dominant cost. Reduced-step T4 ablations are pilot evidence only.", "- All quantitative results are single-run unless a seed table explicitly says otherwise.", ""]
    Path(args.out).write_text("\n".join(lines) + "\n")
    print(args.out)


if __name__ == "__main__":
    main()
