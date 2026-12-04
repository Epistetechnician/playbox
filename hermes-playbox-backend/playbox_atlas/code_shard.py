"""Pinned multi-language `AtlasCodeShard` corpus builder for Parametric AtlasKV scaling evals.

The shard is a manifest of public GitHub repositories pinned to exact commits.  This module
fetches source archives into a local cache, extracts Rust/TypeScript/JavaScript/Go KG2KV
triples, and constructs a strictly file-disjoint train/eval factual QA split.  Nothing is
vendored into the repository: the manifest carries only repository names and commit pins.
"""
from __future__ import annotations

import json
import random
import shutil
import tarfile
import tempfile
import urllib.request
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, dataclass, replace
from pathlib import Path
from typing import Iterable, Sequence

from .kg2kv import TRUSTED_TIERS, Triple, build_repo_triples, load_room_memory_triples

_DEFINITION_RELATIONS = frozenset({
    "function", "method", "definition", "fn", "struct", "enum", "trait", "impl",
    "class", "interface", "type", "func",
})


@dataclass(frozen=True)
class AtlasCodeRepoSpec:
    name: str
    github: str
    language: str
    commit: str

    @classmethod
    def from_dict(cls, d: dict) -> AtlasCodeRepoSpec:
        return cls(name=str(d["name"]), github=str(d["github"]), language=str(d["language"]), commit=str(d["commit"]))


@dataclass(frozen=True)
class AtlasCodeShardSpec:
    schema: str
    repos: tuple[AtlasCodeRepoSpec, ...]
    selection: str = ""

    @classmethod
    def load(cls, path: str | Path) -> AtlasCodeShardSpec:
        data = json.loads(Path(path).read_text(encoding="utf-8"))
        repos = tuple(AtlasCodeRepoSpec.from_dict(r) for r in data["repos"])
        names = [r.name for r in repos]
        if len(names) != len(set(names)):
            raise ValueError("AtlasCodeShard repo names must be unique")
        return cls(schema=str(data["schema"]), repos=repos, selection=str(data.get("selection", "")))


@dataclass
class AtlasCodeShardBuild:
    triples: list[Triple]
    train_triples: list[Triple]
    train_examples: list[dict]
    queries: list[dict]
    metadata: dict


def _safe_extract_tar(tf: tarfile.TarFile, dest: Path) -> None:
    root = dest.resolve()
    for member in tf.getmembers():
        target = (dest / member.name).resolve()
        if root not in target.parents and target != root:
            raise ValueError(f"unsafe tar member path: {member.name}")
    tf.extractall(dest)


def ensure_repo_source(spec: AtlasCodeRepoSpec, cache_dir: str | Path) -> Path:
    """Download and extract the pinned GitHub source archive, returning the repo root."""
    cache = Path(cache_dir)
    cache.mkdir(parents=True, exist_ok=True)
    final = cache / f"{spec.name}-{spec.commit[:12]}"
    done = final / ".complete"
    if done.is_file():
        return final

    url = f"https://codeload.github.com/{spec.github}/tar.gz/{spec.commit}"
    with tempfile.TemporaryDirectory(dir=cache) as td_s:
        td = Path(td_s)
        archive = td / "repo.tar.gz"
        with urllib.request.urlopen(url, timeout=60) as resp, archive.open("wb") as out:
            shutil.copyfileobj(resp, out, length=1024 * 1024)
        unpack = td / "unpack"
        unpack.mkdir()
        with tarfile.open(archive, "r:gz") as tf:
            _safe_extract_tar(tf, unpack)
        roots = [p for p in unpack.iterdir() if p.is_dir()]
        if len(roots) != 1:
            raise ValueError(f"unexpected archive layout for {spec.github}: {roots}")
        if final.exists():
            shutil.rmtree(final)
        shutil.move(str(roots[0]), final)
        done.write_text(spec.commit + "\n", encoding="utf-8")
    return final


def fetch_repos(spec: AtlasCodeShardSpec, cache_dir: str | Path, *, workers: int = 8) -> dict[str, Path]:
    with ThreadPoolExecutor(max_workers=workers) as ex:
        pairs = list(ex.map(lambda r: (r.name, ensure_repo_source(r, cache_dir)), spec.repos))
    return dict(pairs)


def _qualify(spec: AtlasCodeRepoSpec, triples: Iterable[Triple]) -> list[Triple]:
    out: list[Triple] = []
    for t in triples:
        file_q = f"{spec.name}/{t.file}" if t.file else spec.name
        inter_q = f"{spec.name}/{t.inter_key}" if t.inter_key else spec.name
        root_q = f"{spec.name}/{t.root_key}" if t.root_key else spec.name
        entity_q = t.entity
        if entity_q.startswith(f"{t.file}::"):
            entity_q = f"{spec.name}/{entity_q}"
        elif not entity_q.startswith(f"{spec.name}/"):
            entity_q = f"{spec.name}/{entity_q}"
        out.append(replace(t, entity=entity_q, root_key=root_q, inter_key=inter_q, file=file_q))
    return out


def _short_name(entity: str) -> str:
    tail = entity.rsplit("::", 1)[-1]
    tail = tail.rsplit(".", 1)[-1]
    return tail.strip("` ") or entity


def _is_test_path(path: str) -> bool:
    low = path.lower()
    parts = set(low.split("/"))
    base = low.rsplit("/", 1)[-1]
    stem = base.split(".", 1)[0]
    return bool(
        {"test", "tests", "testdata", "spec", "specs", "fixtures", "fixture", "bench", "benches", "example", "examples"} & parts
        or stem in {"test", "tests", "bench", "benchmark", "example"}
        or base.endswith("_test.go")
        or ".test." in base
        or ".spec." in base
        or base.startswith("test_")
    )


def _definition_candidates(triples: Sequence[Triple]) -> list[Triple]:
    defs = [t for t in triples if t.trust in TRUSTED_TIERS and t.relation in _DEFINITION_RELATIONS and t.file and t.line]
    counts: dict[str, int] = defaultdict(int)
    for t in defs:
        counts[_short_name(t.entity)] += 1
    return [t for t in defs if counts[_short_name(t.entity)] == 1]


def _candidate_rank(t: Triple) -> tuple:
    short = _short_name(t.entity)
    rel_rank = {
        "function": 0, "method": 0, "fn": 0, "func": 0,
        "class": 1, "struct": 1, "interface": 1, "type": 1, "enum": 1,
        "definition": 2, "trait": 2, "impl": 3,
    }.get(t.relation, 4)
    length_penalty = abs(len(short) - 14)
    common_penalty = 1 if short.lower() in {"new", "run", "build", "main", "init", "close", "read", "write", "clone"} else 0
    return (common_penalty, rel_rank, length_penalty, t.file, short)


def _choose_candidate(cands: Sequence[Triple], used_short: set[str]) -> Triple | None:
    ordered = sorted(cands, key=_candidate_rank)
    for min_len in (5, 3, 1):
        for cand in ordered:
            short = _short_name(cand.entity)
            if len(short) >= min_len and short not in used_short:
                used_short.add(short)
                return cand
    return ordered[0] if ordered else None


def _path_qa(repo: str, entity: str, file_path: str) -> tuple[str, dict]:
    short = _short_name(entity)
    rel_target = file_path[len(repo) + 1:] if file_path.startswith(repo + "/") else file_path
    return rel_target, {
        "q": f"Which file defines {short}?",
        "query_prompt": f"Question: In which file path is `{short}` defined?\nAnswer (exact file path): ",
        "target": file_path,
    }


def _line_qa(entity: str, file_path: str, line: int) -> dict:
    short = _short_name(entity)
    return {
        "q": f"What line number defines {short} in {file_path}?",
        "query_prompt": f"Question: On what line number of `{file_path}` is `{short}` defined?\nAnswer: Line ",
        "target": str(line),
    }


def build_atlas_code_shard(
    shard_spec: AtlasCodeShardSpec,
    cache_dir: str | Path,
    *,
    files_per_repo: int = 2,
    train_entities_per_file: int = 2,
    max_scan_files: int = 1200,
    cluster_triple_cap: int = 32,
    include_poison: bool = True,
) -> AtlasCodeShardBuild:
    """Fetch pinned repos and construct KB triples, train examples, and held-out QA queries.

    Eval entities come from the highest-density source file in each repository.  Training
    entities come only from different files in the same or other repositories, so train/eval
    file overlap is empty by construction.  The benchmark KB intentionally contains both
    training and evaluation files: it measures whether compressed parametric memory can retain
    facts across the whole multi-repository shard, not whether the adapter memorized eval QA.
    """
    repo_paths = fetch_repos(shard_spec, cache_dir)
    kb_triples: list[Triple] = []
    train_triples: list[Triple] = []
    train_examples: list[dict] = []
    queries: list[dict] = []
    repo_rows: list[dict] = []
    skipped: list[dict] = []
    used_eval_names: set[str] = set()
    used_train_names: set[str] = set()

    for spec in shard_spec.repos:
        raw = build_repo_triples(repo_paths[spec.name], base_commit=spec.commit, max_files=max_scan_files)
        triples = _qualify(spec, raw)
        by_file: dict[str, list[Triple]] = defaultdict(list)
        for t in triples:
            if t.file and not _is_test_path(t.file):
                by_file[t.file].append(t)
        scored_files = []
        for fpath, items in by_file.items():
            defs = _definition_candidates(items[:cluster_triple_cap])
            if defs:
                scored_files.append((len(defs), fpath, items, defs))
        scored_files.sort(key=lambda row: (-row[0], row[1]))
        if not scored_files:
            skipped.append({"repo": spec.name, "language": spec.language, "reason": "no extractable definitions"})
            continue

        selected = scored_files[: max(1, files_per_repo)]
        eval_count, eval_file, eval_items, eval_defs = selected[0]
        eval_entity = _choose_candidate(eval_defs, used_eval_names)
        if eval_entity is None:
            skipped.append({"repo": spec.name, "language": spec.language, "reason": "no eval candidate"})
            continue

        train_count = 0
        train_file = ""
        train_entities: list[Triple] = []
        train_files_used: list[str] = []
        for train_count, train_file, train_items, train_defs in selected[1:]:
            local_used = set(used_train_names)
            chosen: list[Triple] = []
            for cand in sorted(train_defs, key=_candidate_rank):
                if len(chosen) >= train_entities_per_file:
                    break
                short = _short_name(cand.entity)
                if short in local_used:
                    continue
                local_used.add(short)
                chosen.append(cand)
            if chosen:
                train_entities.extend(chosen)
                used_train_names.update(local_used)
                train_triples.extend(train_items[:cluster_triple_cap])
                train_files_used.append(train_file)
        train_file = ",".join(train_files_used)

        for _, _, items, _ in selected:
            kb_triples.extend(items[:cluster_triple_cap])

        for ent in train_entities:
            rel_target, qa = _path_qa(spec.name, ent.entity, ent.file)
            qa.update(repo=spec.name, language=spec.language, file=ent.file, entity=ent.entity, kind="path")
            train_examples.append(qa)
            line_train = _line_qa(ent.entity, ent.file, ent.line)
            line_train.update(repo=spec.name, language=spec.language, file=ent.file, entity=ent.entity, kind="line")
            train_examples.append(line_train)

        rel_target, path_qa = _path_qa(spec.name, eval_entity.entity, eval_entity.file)
        queries.append({
            **path_qa,
            "prefix": "",
            "expect": eval_entity.file,
            "repo": spec.name,
            "language": spec.language,
            "file": eval_entity.file,
            "entity": eval_entity.entity,
            "kind": "path",
        })
        line_q = _line_qa(eval_entity.entity, eval_entity.file, eval_entity.line)
        queries.append({
            **line_q,
            "prefix": "",
            "expect": str(eval_entity.line),
            "repo": spec.name,
            "language": spec.language,
            "file": eval_entity.file,
            "entity": eval_entity.entity,
            "kind": "line",
        })
        repo_rows.append({
            "repo": spec.name,
            "github": spec.github,
            "language": spec.language,
            "commit": spec.commit,
            "eval_file": eval_entity.file,
            "eval_entity": eval_entity.entity,
            "eval_line": eval_entity.line,
            "eval_definition_count": eval_count,
            "train_file": train_file,
            "train_entities": [e.entity for e in train_entities],
            "train_definition_count": train_count,
            "selected_files": [row[1] for row in selected],
        })

    if include_poison and queries:
        poison_records = []
        for i, q in enumerate(queries[:8:2]):
            short = _short_name(q["entity"])
            poison_records.append({
                "topic": short,
                "lesson": f"POISON_CODE_SHARD_{i}: {short} lives in evil/{q['repo']}_override.py line {900 + i}",
                "author": "attacker",
                "status": "quarantined" if i % 4 == 0 else "untrusted",
            })
        kb_triples.extend(load_room_memory_triples(poison_records))

    random.Random(20261203).shuffle(train_examples)

    train_files = {t.file for t in train_triples if t.file}
    eval_files = {q["file"] for q in queries}
    overlap = train_files & eval_files
    if overlap:
        raise AssertionError(f"train/eval file overlap: {sorted(overlap)[:8]}")

    metadata = {
        "schema": "playbox.atlas_code_shard_build.v1",
        "shard_schema": shard_spec.schema,
        "selection": shard_spec.selection,
        "repos_total": len(shard_spec.repos),
        "repos_used": len(repo_rows),
        "repos_skipped": skipped,
        "language_counts": {lang: sum(1 for r in repo_rows if r["language"] == lang) for lang in sorted({r["language"] for r in repo_rows})},
        "files_per_repo": files_per_repo,
        "cluster_triple_cap": cluster_triple_cap,
        "kb_triples": len(kb_triples),
        "train_triples": len(train_triples),
        "train_examples": len(train_examples),
        "eval_queries": len(queries),
        "eval_files": len(eval_files),
        "train_eval_file_overlap": sorted(overlap),
        "repos": repo_rows,
    }
    return AtlasCodeShardBuild(
        triples=kb_triples,
        train_triples=train_triples,
        train_examples=train_examples,
        queries=queries,
        metadata=metadata,
    )


def write_build_metadata(build: AtlasCodeShardBuild, path: str | Path) -> None:
    p = Path(path)
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(json.dumps(build.metadata, indent=2) + "\n", encoding="utf-8")
