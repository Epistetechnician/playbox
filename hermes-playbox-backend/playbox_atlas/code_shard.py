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


_DEFAULT_EXTENSIONS: tuple[str, ...] = (".py", ".rs", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".go")

_CALL_RE = re.compile(r"\b([A-Za-z_][A-Za-z0-9_]*)\s*\(")
_RUST_ITEM_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?"
    r"(?:(fn)\s+([A-Za-z_][A-Za-z0-9_]*)|(struct|enum|trait)\s+([A-Za-z_][A-Za-z0-9_]*)"
    r"|(impl)(?:<[^>]*>)?\s+(?:[A-Za-z0-9_:<>]+\s+for\s+)?([A-Za-z_][A-Za-z0-9_]*))"
)
_TS_ITEM_RE = re.compile(
    r"^\s*(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:async\s+)?"
    r"(?:(function)\s+([A-Za-z_$][A-Za-z0-9_$]*)|(class|interface|type)\s+([A-Za-z_$][A-Za-z0-9_$]*)"
    r"|(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*=\s*(?:async\s+)?\([^)]*\)\s*(?::[^=]+)?=>)"
)
_GO_ITEM_RE = re.compile(
    r"^\s*(?:func\s+(?:\(\s*[A-Za-z_][A-Za-z0-9_]*\s+\*?([A-Za-z_][A-Za-z0-9_]*)\s*\)\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*\("
    r"|type\s+([A-Za-z_][A-Za-z0-9_]*)\s+(struct|interface)\b)"
)


def _find_brace_end(lines: list[str], start_idx: int, max_lines: int) -> int:
    depth = 0
    seen_open = False
    limit = min(len(lines), start_idx + max_lines)
    for idx in range(start_idx, limit):
        for ch in lines[idx]:
            if ch == "{":
                depth += 1
                seen_open = True
            elif ch == "}":
                depth -= 1
                if seen_open and depth <= 0:
                    return idx + 1
        if not seen_open and lines[idx].rstrip().endswith(";"):
            return idx + 1
    return limit


def _extract_brace_nodes(
    fp: pathlib.Path,
    rel: str,
    src: str,
    *,
    max_node_lines: int = 220,
) -> list[ASTCodeNode]:
    ext = fp.suffix.lower()
    lines = src.splitlines()
    nodes: list[ASTCodeNode] = []
    scope_stack: list[tuple[str, int]] = []  # (prefix, end_lineno)

    for idx, line in enumerate(lines):
        lineno = idx + 1
        while scope_stack and lineno > scope_stack[-1][1]:
            scope_stack.pop()
        prefix = scope_stack[-1][0] if scope_stack else ""
        name = ""
        kind = "function"
        qname = ""

        if ext == ".rs":
            m = _RUST_ITEM_RE.match(line)
            if not m:
                continue
            if m.group(1):
                name, kind = m.group(2), "function"
                qname = f"{prefix}::{name}" if prefix else name
            elif m.group(3):
                name, kind = m.group(4), "class"
                qname = name
            elif m.group(5):
                name, kind = m.group(6), "class"
                qname = name
        elif ext in (".ts", ".tsx", ".js", ".jsx", ".mjs"):
            m = _TS_ITEM_RE.match(line)
            if not m:
                continue
            if m.group(1):
                name, kind = m.group(2), "function"
            elif m.group(3):
                name, kind = m.group(4), "class"
            elif m.group(5):
                name, kind = m.group(5), "function"
            qname = f"{prefix}.{name}" if prefix else name
        elif ext == ".go":
            m = _GO_ITEM_RE.match(line)
            if not m:
                continue
            if m.group(2):
                recv, name = m.group(1) or "", m.group(2)
                kind = "function"
                qname = f"{recv}.{name}" if recv else name
            else:
                name, kind = m.group(3), "class"
                qname = name
        else:
            continue

        cap = 90 if kind == "class" else max_node_lines
        end = _find_brace_end(lines, idx, cap)
        seg = "\n".join(lines[idx:end])
        calls = frozenset(c for c in _CALL_RE.findall(seg) if c != name and c.lower() not in _STOPWORDS)
        nodes.append(ASTCodeNode(fp.name, rel, name, lineno, end, seg, calls, qname, kind))
        if kind == "class":
            full_end = _find_brace_end(lines, idx, 2000)
            scope_stack.append((qname, full_end))

    return nodes


class AtlasCodeShard:
    """Indexes Python, Rust, TypeScript/JS, and Go source files into symbol/call nodes and emits SHA-bound shards."""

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
            except OSError:
                continue
            rel = str(fp.relative_to(root)) if root and fp.is_relative_to(root) else fp.name
            if fp.suffix.lower() != ".py":
                nodes.extend(_extract_brace_nodes(fp, rel, src, max_node_lines=max_node_lines))
                continue
            try:
                tree = ast.parse(src)
            except SyntaxError:
                continue
            lines = src.splitlines()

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
    def from_repo(
        cls,
        repo_dir: str | pathlib.Path,
        *,
        max_files: int = 300,
        extensions: tuple[str, ...] = _DEFAULT_EXTENSIONS,
    ) -> "AtlasCodeShard":
        root = pathlib.Path(repo_dir).resolve()
        skip = {".git", ".venv", "venv", "node_modules", "__pycache__", "target", ".tox", "dist", "build"}
        ext_set = {e.lower() for e in extensions}
        files: list[pathlib.Path] = []
        for p in sorted(root.rglob("*")):
            if p.suffix.lower() not in ext_set or not p.is_file():
                continue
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
        # Extract traceback file:line references and mentioned source paths across supported languages
        tb_hits: list[tuple[str, int]] = []
        for m in re.finditer(r'File\s+"([^"]+\.(?:py|rs|tsx?|jsx?|mjs|go))",\s*line\s+(\d+)', query):
            tb_hits.append((m.group(1).replace("\\", "/"), int(m.group(2))))
        for m in re.finditer(r"([A-Za-z0-9_./-]+\.(?:py|rs|tsx?|jsx?|mjs|go)):(\d+)", query):
            tb_hits.append((m.group(1).replace("\\", "/"), int(m.group(2))))
        py_mentions = set(re.findall(r"[A-Za-z0-9_./-]+\.(?:py|rs|tsx?|jsx?|mjs|go)\b", query))
        qual_mentions = set(re.findall(r"[A-Za-z_][A-Za-z0-9_]*(?:\.|::)[A-Za-z_][A-Za-z0-9_]*", query))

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
