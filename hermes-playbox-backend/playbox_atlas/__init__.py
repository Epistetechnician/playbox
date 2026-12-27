"""AtlasKV-inspired hierarchical KG2KV + HiKVP repo & room memory index with Playbox provenance.

Adapts the two core primitives of HKUST-KnowComp/AtlasKV (ICLR 2026, MIT) to model-agnostic
agent harnesses (working with Claude, Gemini, GPT, and open-weights models alike):
1. `KG2KV`: converts source code structure (AST modules, classes, methods, functions, imports,
   call-graph edges, docstrings) and verified Playbox room memory (`cue / lesson / evidence`) into
   compact `(entity, relation, value)` triples tagged with cryptographic provenance & trust tier.
2. `HiKVP`: organizes keys into a 3-level hierarchy (`Root [package/domain] -> Inter [file/class]
   -> Leaf [symbol/fact triple]`) and performs sub-linear top-k hierarchical beam pruning with
   optional 1-hop call-graph expansion and strict Playbox quarantine enforcement.
"""
from .aiproxy_embed import AiproxyEmbedder, AiproxyReranker
from .hikvp import HiKVPIndex, QueryHit, format_brief
from .kg2kv import Triple, append_verified_lesson, build_repo_triples, load_room_memory_jsonl, load_room_memory_triples
from .plugin import query_atlas, register
from .prism_accel import (
    fwht128_dot_metal,
    mlx_available,
    score_preK_token_max_chunked,
    score_preK_token_max_metal,
    score_unrotate_cos_metal,
)
from .prism_kv import (
    apply_rope,
    fwht_last,
    nearest_d4,
    quant_dequant_outliersplit_d4,
    robust_z_and_snr,
    score_2tier_preK,
    score_ph_1bit_32b,
    score_ph_cos_int8_256b,
    score_ph_quest_512b,
    score_preK_token_max,
    score_subpage_tier1,
    select_pages_2tier,
    snr_fuse_pages,
    unrotate_rope,
)
from .prism_packed import (
    PackedPrismD4KV,
    PackedSubpageSignIndex,
    pack_outliersplit_d4,
    pack_subpage_sign,
    score_packed_subpage_sign,
    unpack_outliersplit_d4,
)
from .rns_covariance import AtlasKVRidgeResult, atlaskv_rns_ridge_solve, benchmark_long_context_recall

__all__ = [
    "AiproxyEmbedder",
    "AiproxyReranker",
    "AtlasKVRidgeResult",
    "HiKVPIndex",
    "PackedPrismD4KV",
    "PackedSubpageSignIndex",
    "QueryHit",
    "Triple",
    "append_verified_lesson",
    "apply_rope",
    "atlaskv_rns_ridge_solve",
    "benchmark_long_context_recall",
    "build_repo_triples",
    "format_brief",
    "fwht128_dot_metal",
    "fwht_last",
    "load_room_memory_jsonl",
    "load_room_memory_triples",
    "mlx_available",
    "nearest_d4",
    "pack_outliersplit_d4",
    "pack_subpage_sign",
    "quant_dequant_outliersplit_d4",
    "query_atlas",
    "register",
    "robust_z_and_snr",
    "score_2tier_preK",
    "score_packed_subpage_sign",
    "score_ph_1bit_32b",
    "score_ph_cos_int8_256b",
    "score_ph_quest_512b",
    "score_preK_token_max",
    "score_preK_token_max_chunked",
    "score_preK_token_max_metal",
    "score_subpage_tier1",
    "score_unrotate_cos_metal",
    "select_pages_2tier",
    "snr_fuse_pages",
    "unpack_outliersplit_d4",
    "unrotate_rope",
]
