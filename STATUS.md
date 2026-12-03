# Fleet W1 final status (2026-12-03)

Branch: `fleet/w1-playbox-atlaskv-l4`. This supersedes the earlier preservation checkpoint. The canonical result writeup is `docs/reports/fleet-w1-atlaskv-l4/final-report.md`; lightweight JSON/markdown artifacts are under `docs/reports/fleet-w1-atlaskv-l4/`. Large signed binary shards/adapters/checkpoints were deliberately not committed.

## Final gate outcome

**KILL gate triggered for dense-model AtlasKV scaling.** On one NVIDIA Tesla T4 16 GB (fp16), corrected-corpus slots64 exact recall fell from **51/114 = 44.74%** on Qwen3-1.7B-Base to **26/114 = 22.81%** on Qwen3-4B-Base. Both are below the 60% kill threshold and far below the 85% PASS gate. Poison leaks were 0 in all completed learned and null arms.

The measured fixed-recipe two-point relation is **-17.76 exact-recall points per nominal parameter doubling** from 1.7B to 4B at slots64. This is not a fitted universal scaling law: rank remained 32, slots remained 64, and the 4B T4 adaptation used batch size 2 plus adapter activation checkpointing versus batch size 8 at 1.7B.

## Completed AtlasKV artifacts

- `atlas-q17-s32-diverse/`: Qwen3-1.7B slots32 learned recall 46/114 = 40.35%; plaintext ceiling 97/114 = 85.09%; avg-pool null 0/114; 0 poison leaks; KV-slot compression 14.724×; online-token compression 2277.64×; 0.2524 T4 GPU-hours.
- `atlas-q17-s64-diverse/`: Qwen3-1.7B slots64 learned recall 51/114 = 44.74%; avg-pool null 2/114; 0 poison leaks; KV-slot compression 7.439×; online-token compression 2277.64×; 0.2335 T4 GPU-hours. This artifact was preserved from the interrupted prior session.
- `atlas-q4-s64-diverse/`: Qwen3-4B slots64 learned recall 26/114 = 22.81%; plaintext ceiling 102/114 = 89.47%; avg-pool null 3/114; 0 poison leaks; KV-slot compression 7.439×; online-token compression 2277.64×; 0.5332 T4 GPU-hours.

Interpretation: target-file retrieval is 99.12% and plaintext line extraction reaches 98.25% (1.7B) or 100% (4B), so the dominant AtlasKV failure is exact factual extraction from compressed multi-entity KV clusters, especially numeric line facts. The PASS gate's 100× compression criterion is met only under the online-token accounting; strict KV-slot compression is 7.439× at slots64 and 14.724× at slots32.

## L4 v2 final status

Full-recipe L4 ablations were not run on the T4 because recipe parity is a precise hardware/scaling null: the original `(1500+4000)×32=176,000` batch-item draws would require about **25.4 T4 GPU-hours per training seed** at the measured 1.04 s/step batch-size-2 rate, before evaluation; a 4-seed multi-ablation matrix is hundreds of T4-hours. Exact ridge additionally requires GiB-scale fp64 Gram matrices per group and hundreds of TFLOPs of CPU accumulation.

The 50-step NF4-sender/fp16-receiver smoke validated pipeline/throughput only; its negative retention is severe undertraining, not a scientific ablation result. The final report therefore labels full-scale L4 tables as `PriorA100Artifact`, not T4 reproduction. Those artifacts show edge-path variance within 1.35 points across 4 seeds but plain cache-only variance of 12.12 points. KL distillation is the dominant load-bearing switch in the seed-0 ablations. The `no_ridge_edge0` cache-only variance-fix hypothesis remains untested at recipe parity.

## Verification state

Green in the continuation session:

- `cd lean && PATH=$HOME/.elan/bin:$PATH lake build`; Lean sorry scan count 0.
- `cargo fmt --all --check`.
- `cargo clippy --workspace --all-targets -- -D warnings`.
- `cargo test --workspace --no-fail-fast` after tagging the Docker Hub `alpine:3` image through the public ECR mirror; the initial Docker Hub 429 was environmental.
- `pytest hermes-playbox-backend/tests -q`: 42 passed.
- Focused Atlas tests: 6 passed; `PYTHONPATH=steer pytest steer/tests/test_l4_v2.py -q`: 7 passed; `python3 ui/tests/test_hub.py`: passed with approval tests skipped because `playbox-mcp` was not in that invocation environment.

## GPU cleanup

All experiment processes exited normally. Final `nvidia-smi` memory use returned to the VM baseline of approximately **212 MiB**. No GPU job was left running.

## Reproduction notes

Use cached Hugging Face weights and repository tarballs when available:

```bash
export HF_HOME=/home/ubuntu/fleet-artifacts/hf
export PATH=/home/ubuntu/repos/playbox/target/release:$PATH
export PYTORCH_CUDA_ALLOC_CONF=expandable_segments:True
cd /home/ubuntu/repos/playbox
```

The exact completed Qwen3-4B command was:

```bash
.venv/bin/python tools/bench/hermes-parity/run_atlas_code_shard_eval.py \
  --model Qwen/Qwen3-4B-Base \
  --repo-cache /home/ubuntu/fleet-artifacts/atlas-code-repos \
  --outdir /home/ubuntu/fleet-artifacts/atlas-q4-s64-diverse \
  --slots 64 --adapter-epochs 6 --adapter-lr 3e-3 \
  --train-entities-per-file 4 --train-batch-size 2 \
  --include-avg-pool --include-full-context
```
