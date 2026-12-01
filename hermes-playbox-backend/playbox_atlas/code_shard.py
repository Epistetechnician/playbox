"""SHA-bound AST code shard extractor for closed-frontier sidecar routing (`atlas_code_shard`)."""
from __future__ import annotations

import ast
import hashlib
import pathlib
import re
from dataclasses import dataclass, field
from typing import Any


@dataclass(frozen=True)
class ASTCodeNode:
    file: str
    rel_path: str
    name: str
    lineno: int
    end_lineno: int
    code: str
    calls: frozenset[str] = field(default_factory=frozenset)


class AtlasCodeShard:
    """Indexes Python source files into AST symbol/call nodes and emits SHA-bound shards."""

    def __init__(self, nodes: list[ASTCodeNode]) -> None:
        self.nodes = nodes

    @classmethod
    def from_files(cls, files: list[pathlib.Path], *, root: pathlib.Path | None = None, max_node_lines: int = 80) -> "AtlasCodeShard":
        nodes: list[ASTCodeNode] = []
        for fp in files:
            try:
                src = fp.read_text(encoding="utf-8", errors="ignore")
                tree = ast.parse(src)
            except (OSError, SyntaxError):
                continue
            lines = src.splitlines()
            rel = str(fp.relative_to(root)) if root and fp.is_relative_to(root) else fp.name
            for node in ast.walk(tree):
                if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                    end = min(node.end_lineno or node.lineno, node.lineno + max_node_lines)
                    seg = "\n".join(lines[node.lineno - 1 : end])
                    calls = frozenset(
                        n.func.id for n in ast.walk(node) if isinstance(n, ast.Call) and isinstance(n.func, ast.Name)
                    )
                    nodes.append(ASTCodeNode(fp.name, rel, node.name, node.lineno, end, seg, calls))
                elif isinstance(node, ast.Assign):
                    for tgt in node.targets:
                        if isinstance(tgt, ast.Name) and tgt.id.isupper():
                            lo = max(1, node.lineno - 1)
                            hi = (node.end_lineno or node.lineno) + 1
                            seg = "\n".join(lines[lo - 1 : hi])
                            nodes.append(ASTCodeNode(fp.name, rel, tgt.id, node.lineno, hi, seg))
        return cls(nodes)

    @classmethod
    def from_repo(cls, repo_dir: str | pathlib.Path, *, max_files: int = 200) -> "AtlasCodeShard":
        root = pathlib.Path(repo_dir).resolve()
        skip = {".git", ".venv", "venv", "node_modules", "__pycache__", "target", ".tox", "dist", "build"}
        files: list[pathlib.Path] = []
        for p in sorted(root.rglob("*.py")):
            if any(part in skip for part in p.parts):
                continue
            files.append(p)
            if len(files) >= max_files:
                break
        return cls.from_files(files, root=root)

    def retrieve(self, query: str, *, max_nodes: int = 3, expand_hops: bool = False) -> dict[str, Any]:
        q_toks = set(re.findall(r"[A-Za-z_][A-Za-z0-9_]{2,}", query))
        scored: list[tuple[int, ASTCodeNode]] = []
        for n in self.nodes:
            sc = 0
            if n.name in query:
                sc += 24
            if n.file in query or n.rel_path in query:
                sc += 6
            for t in q_toks:
                if t in n.name:
                    sc += 6
                elif t in n.code:
                    sc += 1
            if sc > 0:
                scored.append((sc, n))
        scored.sort(key=lambda x: x[0], reverse=True)
        picked = [n for _, n in scored[: max(1, max_nodes)]]
        if expand_hops and picked:
            seen = {(n.rel_path, n.name) for n in picked}
            callees = set().union(*(n.calls for n in picked))
            for n in self.nodes:
                if n.name in callees and (n.rel_path, n.name) not in seen:
                    picked.append(n)
                    seen.add((n.rel_path, n.name))
                    if len(picked) >= max_nodes + 2:
                        break
        body = "\n\n".join(f"# {n.rel_path}:{n.lineno}-{n.end_lineno}::{n.name}\n{n.code}" for n in picked)
        sha = hashlib.sha256(body.encode("utf-8")).hexdigest()
        return {
            "ok": bool(picked),
            "shard_sha256": sha,
            "node_count": len(picked),
            "symbols": [f"{n.rel_path}::{n.name}" for n in picked],
            "brief": f"[atlas_code_shard sha={sha[:12]} nodes={len(picked)}]\n{body}" if picked else "[atlas_code_shard: no matching symbols]",
        }
