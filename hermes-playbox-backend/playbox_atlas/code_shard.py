"""SHA-bound AST code shard extractor for closed-frontier sidecar routing (`atlas_code_shard`)."""
from __future__ import annotations

import ast
import collections
import hashlib
import math
import pathlib
import re
from dataclasses import dataclass, field
from typing import Any

_STOPWORDS = frozenset({
    "self", "cls", "none", "true", "false", "return", "def", "class", "import",
    "from", "for", "with", "that", "this", "have", "when", "does", "should",
    "args", "kwargs", "value", "error", "traceback", "line", "file", "python",
    "raise", "except", "try", "else", "elif", "pass", "not", "and", "the", "are",
})


def _tokenize_ident(text: str) -> list[str]:
    raw = re.findall(r"[A-Za-z_][A-Za-z0-9_]{2,}", text)
    toks: list[str] = []
    for tok in raw:
        low = tok.lower()
        if low not in _STOPWORDS:
            toks.append(low)
        # Split CamelCase & snake_case subtokens for high-recall matching
        parts = re.findall(r"[A-Z]?[a-z]+|[A-Z]+(?=[A-Z]|$)|[0-9]+", tok)
        for p in parts:
            pl = p.lower()
            if len(pl) >= 3 and pl != low and pl not in _STOPWORDS:
                toks.append(pl)
    return toks


@dataclass(frozen=True)
class ASTCodeNode:
    file: str
    rel_path: str
    name: str
    lineno: int
    end_lineno: int
    code: str
    calls: frozenset[str] = field(default_factory=frozenset)
    qualname: str = ""
    kind: str = "function"


class AtlasCodeShard:
    """Indexes Python source files into AST symbol/call nodes and emits SHA-bound shards."""

    def __init__(self, nodes: list[ASTCodeNode]) -> None:
        self.nodes = nodes
        self._node_tfs: list[collections.Counter[str]] = []
        self._df: collections.Counter[str] = collections.Counter()
        self._node_lens: list[int] = []
        for n in nodes:
            toks = _tokenize_ident(f"{n.rel_path} {n.qualname or n.name} {n.code}")
            tf = collections.Counter(toks)
            self._node_tfs.append(tf)
            self._node_lens.append(max(1, len(toks)))
            for t in tf:
                self._df[t] += 1
        self._avgdl = sum(self._node_lens) / max(1, len(self._node_lens))

    @classmethod
    def from_files(cls, files: list[pathlib.Path], *, root: pathlib.Path | None = None, max_node_lines: int = 220) -> "AtlasCodeShard":
        nodes: list[ASTCodeNode] = []
        for fp in files:
            try:
                src = fp.read_text(encoding="utf-8", errors="ignore")
                tree = ast.parse(src)
            except (OSError, SyntaxError):
                continue
            lines = src.splitlines()
            rel = str(fp.relative_to(root)) if root and fp.is_relative_to(root) else fp.name

            def _visit(node: ast.AST, prefix: str = "") -> None:
                if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                    qname = f"{prefix}.{node.name}" if prefix else node.name
                    kind = "class" if isinstance(node, ast.ClassDef) else "function"
                    # Keep full function bodies up to max_node_lines; cap huge class headers at 90 lines since methods are indexed individually
                    cap = 90 if kind == "class" else max_node_lines
                    end = min(node.end_lineno or node.lineno, node.lineno + cap)
                    seg = "\n".join(lines[node.lineno - 1 : end])
                    calls = frozenset(
                        n.func.id if isinstance(n.func, ast.Name) else n.func.attr
                        for n in ast.walk(node)
                        if isinstance(n, ast.Call) and isinstance(n.func, (ast.Name, ast.Attribute))
                    )
                    nodes.append(ASTCodeNode(fp.name, rel, node.name, node.lineno, end, seg, calls, qname, kind))
                    for child in ast.iter_child_nodes(node):
                        _visit(child, qname)
                    return
                if isinstance(node, ast.Assign) and not prefix:
                    for tgt in node.targets:
                        if isinstance(tgt, ast.Name) and tgt.id.isupper():
                            lo = max(1, node.lineno - 1)
                            hi = (node.end_lineno or node.lineno) + 1
                            seg = "\n".join(lines[lo - 1 : hi])
                            nodes.append(ASTCodeNode(fp.name, rel, tgt.id, node.lineno, hi, seg, frozenset(), tgt.id, "const"))
                    return
                for child in ast.iter_child_nodes(node):
                    _visit(child, prefix)

            _visit(tree)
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
        n_docs = max(1, len(self.nodes))
        q_toks = list(dict.fromkeys(_tokenize_ident(query)))
        q_raw_idents = set(re.findall(r"[A-Za-z_][A-Za-z0-9_]{2,}", query))
        # Extract traceback file:line references and mentioned .py paths
        tb_hits: list[tuple[str, int]] = []
        for m in re.finditer(r'File\s+"([^"]+\.py)",\s*line\s+(\d+)', query):
            tb_hits.append((m.group(1).replace("\\", "/"), int(m.group(2))))
        py_mentions = set(re.findall(r"[A-Za-z0-9_./-]+\.py\b", query))
        qual_mentions = set(re.findall(r"[A-Za-z_][A-Za-z0-9_]*\.[A-Za-z_][A-Za-z0-9_]*", query))

        k1, b = 1.5, 0.75
        scored: list[tuple[float, ASTCodeNode]] = []
        for idx, n in enumerate(self.nodes):
            tf = self._node_tfs[idx]
            dl = self._node_lens[idx]
            sc = 0.0
            # BM25 lexical relevance
            for t in q_toks:
                f = tf.get(t, 0)
                if f > 0:
                    df = self._df.get(t, 1)
                    idf = math.log((n_docs - df + 0.5) / (df + 0.5) + 1.0)
                    sc += idf * (f * (k1 + 1.0)) / (f + k1 * (1.0 - b + b * dl / self._avgdl))
            # Exact symbol / qualname / traceback / path boosts
            if n.qualname and n.qualname in qual_mentions:
                sc += 40.0
            if n.name in q_raw_idents and n.name.lower() not in _STOPWORDS:
                sc += 24.0
            if n.file in query or n.rel_path in query or any(n.rel_path.endswith(pm) for pm in py_mentions):
                sc += 14.0
            for tb_path, tb_line in tb_hits:
                if tb_path.endswith(n.rel_path) or n.rel_path.endswith(tb_path.lstrip("/")):
                    sc += 12.0
                    if n.lineno <= tb_line <= n.end_lineno:
                        sc += 35.0
            # Slightly prefer concrete functions over overlapping class headers on ties
            if n.kind == "function":
                sc *= 1.08
            if sc > 0.0:
                scored.append((sc, n))

        scored.sort(key=lambda x: x[0], reverse=True)
        picked: list[ASTCodeNode] = []
        for _, cand in scored:
            # Skip redundant span if already covered by a picked node in the same file
            if any(p.rel_path == cand.rel_path and p.lineno <= cand.lineno and cand.end_lineno <= p.end_lineno for p in picked):
                continue
            picked.append(cand)
            if len(picked) >= max(1, max_nodes):
                break

        if expand_hops and picked:
            seen = {(n.rel_path, n.qualname or n.name) for n in picked}
            callees = set().union(*(n.calls for n in picked))
            for _, n in scored:
                key = (n.rel_path, n.qualname or n.name)
                if n.name in callees and key not in seen:
                    picked.append(n)
                    seen.add(key)
                    if len(picked) >= max_nodes + 3:
                        break
            if len(picked) < max_nodes + 3:
                for n in self.nodes:
                    key = (n.rel_path, n.qualname or n.name)
                    if n.name in callees and key not in seen:
                        picked.append(n)
                        seen.add(key)
                        if len(picked) >= max_nodes + 3:
                            break

        body = "\n\n".join(f"# {n.rel_path}:{n.lineno}-{n.end_lineno}::{n.qualname or n.name}\n{n.code}" for n in picked)
        sha = hashlib.sha256(body.encode("utf-8")).hexdigest()
        return {
            "ok": bool(picked),
            "shard_sha256": sha,
            "node_count": len(picked),
            "symbols": [f"{n.rel_path}::{n.qualname or n.name}" for n in picked],
            "brief": f"[atlas_code_shard sha={sha[:12]} nodes={len(picked)}]\n{body}" if picked else "[atlas_code_shard: no matching symbols]",
        }
