#!/usr/bin/env python3
"""supply-chain-sentinel — Zero-trust DAG airlock, capability-delta firewall,
HashPqai revocation checker, and leaf-transcription ranker for Verge-IR repos.

Commands:
  inventory <repo...> [--out <json>]       Audit lockfiles across repos (pins, hashes, sources)
  cap-diff <old_dir> <new_dir>             Fail-closed gate blocking new ambient authority on bumps
  revoke <id_or_hash> <reason> <log.json>  Append a real verge-ir HashPqai-signed revocation
  verify-dag <repo> <log.json>             Fail closed if any dep matches a signed revocation
  leaf-candidates <repo> [--out <json>]    Rank tiny pure leaf deps ready for verge-ir .wasm PCC
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
VERGE_BIN = ROOT / "target" / "release" / "verge-ir"

# Ambient-authority markers whose *new* introduction on a dep bump fails closed.
CAP_PATTERNS: dict[str, re.Pattern[str]] = {
    "rust_unsafe": re.compile(r"\bunsafe\s*[\{\(fn]"),
    "rust_proc_macro": re.compile(r"\bproc[-_]macro\s*=\s*true\b"),
    "rust_net": re.compile(r"\bstd::net\b|\btcpstream\b|\breqwest\b|\bhyper\b"),
    "rust_fs": re.compile(r"\bstd::fs\b"),
    "rust_exec": re.compile(r"\bstd::process::Command\b"),
    "py_subprocess": re.compile(r"\bsubprocess\b|\bos\.system\b|\bos\.popen\b"),
    "py_net": re.compile(r"\burllib\b|\brequests\b|\bsocket\b|\bhttpx\b"),
    "py_eval": re.compile(r"(?<![.\w])eval\s*\(|(?<![.\w])exec\s*\(|(?<![.\w])__import__\s*\("),
    "py_ctypes": re.compile(r"\bctypes\b|\bcffi\b"),
    "js_exec": re.compile(r"\bchild_process\b|(?<![.\w])eval\s*\(|\bnew\s+Function\s*\("),
    "js_postinstall": re.compile(r'"postinstall"\s*:'),
    "unpinned_git_or_http": re.compile(r"git\+http://|http://|git\s*=\s*\"https?://"),
}

EXCEPTIONS_SCHEMA = "playbox.capability_exceptions.v1"
MIN_REASON_CHARS = 20

SCAN_EXTS = {".rs", ".py", ".js", ".ts", ".mjs", ".toml", ".json"}
SKIP_DIRS = {".git", "target", "node_modules", ".lake", "__pycache__", ".venv", "venv", "dist", "results"}

# Well-known tiny pure leaf crates ideal for permanent transcription into verge-ir .wasm + Lean PCC.
KNOWN_PURE_LEAVES: dict[str, str] = {
    "hex": "pure byte<->hex encoding (<200 LOC, zero ambient authority)",
    "constant_time_eq": "pure XOR-fold equality (<50 LOC, prime Lean BitVec proof target)",
    "itoa": "pure integer->ASCII formatting (zero alloc/IO)",
    "cfg-if": "compile-time branching macro (zero runtime code)",
    "subtle": "constant-time conditional select/eq primitives (high-value formal proof target)",
    "arrayvec": "fixed-capacity stack array (maps directly to bounded verge-ir slices)",
    "zeroize": "memory wipe helper (low-surface TCB leaf)",
    "base64": "pure codec (prime differential-fuzz + .wasm leaf candidate)",
    "crc32fast": "pure checksum kernel (prime NEON/WASM SIMD128 leaf)",
    "blake3": "core hash kernel (already in TCB; keep pinned & verified)",
}


def dual_sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def parse_cargo_lock(path: Path) -> dict[str, Any]:
    pkgs: list[dict[str, Any]] = []
    cur: dict[str, Any] = {}
    for raw in path.read_text(errors="replace").splitlines():
        ln = raw.strip()
        if ln == "[[package]]":
            if cur:
                pkgs.append(cur)
            cur = {}
        elif "=" in ln and cur is not None:
            k, v = ln.split("=", 1)
            k = k.strip()
            v = v.strip().strip('"')
            if k in ("name", "version", "source", "checksum"):
                cur[k] = v
    if cur:
        pkgs.append(cur)

    unpinned = [p["name"] for p in pkgs if p.get("source") and not p.get("checksum")]
    non_registry = [
        {"name": p["name"], "source": p.get("source", "")}
        for p in pkgs
        if p.get("source") and not p["source"].startswith("registry+")
    ]
    return {
        "kind": "cargo",
        "path": str(path),
        "sha256": dual_sha256(path),
        "packages": len(pkgs),
        "unpinned_count": len(unpinned),
        "unpinned_names": unpinned[:20],
        "non_registry_count": len(non_registry),
        "non_registry": non_registry[:20],
        "pkg_index": [{"name": p.get("name", ""), "version": p.get("version", ""), "checksum": p.get("checksum", "")} for p in pkgs],
    }


def parse_uv_lock(path: Path) -> dict[str, Any]:
    txt = path.read_text(errors="replace")
    names = re.findall(r'^name\s*=\s*"([^"]+)"', txt, flags=re.M)
    hashes = re.findall(r'hash\s*=\s*"sha256:([0-9a-f]+)"', txt)
    return {
        "kind": "uv",
        "path": str(path),
        "sha256": dual_sha256(path),
        "packages": len(names),
        "checksum_entries": len(hashes),
        "unpinned_count": 0 if hashes or not names else len(names),
        "non_registry_count": 0,
        "pkg_index": [{"name": n, "version": "", "checksum": ""} for n in names],
    }


def scan_capabilities(root: Path, exclude_prefixes: tuple[str, ...] = ()) -> dict[str, list[str]]:
    found: dict[str, set[str]] = {}
    if root.is_file():
        files = [root]
    else:
        files = [
            p for p in root.rglob("*")
            if p.is_file()
            and not any(part in SKIP_DIRS for part in p.parts)
            and not any(str(p.relative_to(root)).startswith(pref) for pref in exclude_prefixes)
            and (p.suffix in SCAN_EXTS or p.name in ("build.rs", "setup.py"))
        ]
    for f in files:
        rel = str(f.relative_to(root)) if root.is_dir() else f.name
        if f.name == "build.rs":
            found.setdefault("rust_build_script", set()).add(rel)
        if f.name == "setup.py":
            found.setdefault("py_setup_script", set()).add(rel)
        if f.suffix not in SCAN_EXTS:
            continue
        txt = f.read_text(errors="replace")
        for cap, pat in CAP_PATTERNS.items():
            if pat.search(txt):
                found.setdefault(cap, set()).add(rel)
    return {k: sorted(v) for k, v in sorted(found.items())}


def find_lockfiles(repo: Path) -> list[Path]:
    out: list[Path] = []
    for name in ("Cargo.lock", "uv.lock", "package-lock.json"):
        for p in repo.rglob(name):
            if any(part in SKIP_DIRS for part in p.parts):
                continue
            # Keep top-level or immediate subproject locks (skip deep nested vendor caches)
            if len(p.relative_to(repo).parts) <= 3:
                out.append(p)
    return sorted(out)


def cmd_inventory(repos: list[str], out_path: str | None) -> int:
    report: dict[str, Any] = {"schema": "verge.sentinel.inventory.v1", "repos": []}
    for r in repos:
        rp = Path(r).resolve()
        if not rp.exists():
            report["repos"].append({"repo": str(rp), "error": "not found"})
            continue
        locks = []
        total_pkgs = 0
        total_unpinned = 0
        total_non_reg = 0
        for lf in find_lockfiles(rp):
            if lf.name == "Cargo.lock":
                info = parse_cargo_lock(lf)
            elif lf.name == "uv.lock":
                info = parse_uv_lock(lf)
            else:
                info = {"kind": "npm", "path": str(lf), "sha256": dual_sha256(lf), "packages": 0, "unpinned_count": 0, "non_registry_count": 0, "pkg_index": []}
            total_pkgs += info["packages"]
            total_unpinned += info["unpinned_count"]
            total_non_reg += info["non_registry_count"]
            info_slim = {k: v for k, v in info.items() if k != "pkg_index"}
            locks.append(info_slim)
        report["repos"].append({
            "repo": rp.name,
            "path": str(rp),
            "lockfiles": len(locks),
            "total_packages": total_pkgs,
            "total_unpinned": total_unpinned,
            "total_non_registry": total_non_reg,
            "locks": locks,
        })
    txt = json.dumps(report, indent=2) + "\n"
    if out_path:
        Path(out_path).parent.mkdir(parents=True, exist_ok=True)
        Path(out_path).write_text(txt)
    print(txt)
    return 0


def load_exceptions(path: Path, new_caps: dict[str, list[str]]) -> tuple[dict[tuple[str, str], str], list[str]]:
    """Read approved (capability, file) pairs with their reasons, plus every problem found in the list.

    An entry names one exact file. An entry for a file that does not hold the capability is a problem, so nothing can be
    approved ahead of time and entries for deleted files have to be removed.
    """
    try:
        doc = json.loads(path.read_text())
    except (OSError, ValueError) as exc:
        return {}, [f"cannot read {path}: {exc}"]
    if not isinstance(doc, dict) or doc.get("schema") != EXCEPTIONS_SCHEMA or not isinstance(doc.get("exceptions"), list):
        return {}, [f"{path} must be an object with schema {EXCEPTIONS_SCHEMA} and a list of exceptions"]
    approved: dict[tuple[str, str], str] = {}
    problems: list[str] = []
    for idx, entry in enumerate(doc["exceptions"]):
        if not isinstance(entry, dict) or set(entry) != {"path", "capabilities", "reason"}:
            problems.append(f"entry {idx}: needs exactly path, capabilities and reason")
            continue
        file, caps, reason = entry["path"], entry["capabilities"], entry["reason"]
        if not isinstance(file, str) or not isinstance(caps, list) or not caps or not all(isinstance(c, str) for c in caps):
            problems.append(f"entry {idx}: path must be a string and capabilities a non-empty list of strings")
            continue
        if not isinstance(reason, str) or len(reason.strip()) < MIN_REASON_CHARS or not reason.isprintable():
            problems.append(f"entry {idx} ({file}): reason must be one line of at least {MIN_REASON_CHARS} characters")
            continue
        for cap in caps:
            if (cap, file) in approved:
                problems.append(f"entry {idx} ({file}): {cap} is listed twice")
            elif file not in new_caps.get(cap, []):
                problems.append(f"entry {idx} ({file}): the file does not hold {cap}; remove it")
            else:
                approved[cap, file] = reason.strip()
    return approved, problems


def cmd_cap_diff(
    old_dir: str,
    new_dir: str,
    exclude_prefixes: list[str] | None = None,
    exceptions_path: str | None = None,
) -> int:
    excl = tuple(exclude_prefixes or [])
    old_caps = scan_capabilities(Path(old_dir), excl)
    new_caps = scan_capabilities(Path(new_dir), excl)
    approved, problems = load_exceptions(Path(exceptions_path), new_caps) if exceptions_path else ({}, [])
    added_caps: list[str] = []
    expanded: dict[str, list[str]] = {}
    excepted: list[dict[str, str]] = []
    for cap, files in new_caps.items():
        gained = sorted(set(files) - set(old_caps.get(cap, [])))
        excepted += [{"capability": cap, "path": f, "reason": approved[cap, f]} for f in gained if (cap, f) in approved]
        refused = [f for f in gained if (cap, f) not in approved]
        if refused:
            expanded[cap] = refused
            if cap not in old_caps:
                added_caps.append(cap)
    ok = not expanded and not problems
    out = {
        "schema": "verge.sentinel.cap_diff.v1",
        "ok": ok,
        "added_capabilities": added_caps,
        "expanded_capabilities": expanded,
        "excepted": excepted,
        "exception_problems": problems,
        "old_caps": list(old_caps.keys()),
        "new_caps": list(new_caps.keys()),
    }
    print(json.dumps(out, indent=2))
    for e in excepted:
        text = f"{e['path']} gains {e['capability']}: {e['reason']}".replace("%", "%25")
        print(f"::warning title=Capability exception used::{text}", file=sys.stderr)
    if expanded and exceptions_path:
        print(f"To approve a finding, add its file, capabilities and reason to {exceptions_path}.", file=sys.stderr)
    return 0 if ok else 1


def cmd_revoke(target_hash: str, reason: str, log_path: str) -> int:
    assert VERGE_BIN.exists(), f"missing {VERGE_BIN}; build verge-ir --release"
    lp = Path(log_path)
    entries: list[dict[str, Any]] = []
    if lp.exists():
        raw = json.loads(lp.read_text())
        entries = raw if isinstance(raw, list) else [raw]
    with tempfile.NamedTemporaryFile(suffix=".json", delete=False) as tf:
        tmp_p = Path(tf.name)
    try:
        subprocess.run([str(VERGE_BIN), "revoke", target_hash, reason, str(tmp_p)], check=True, capture_output=True, text=True)
        entry = json.loads(tmp_p.read_text())
    finally:
        tmp_p.unlink(missing_ok=True)
    entries.append(entry)
    lp.parent.mkdir(parents=True, exist_ok=True)
    lp.write_text(json.dumps(entries, indent=2) + "\n")
    print(json.dumps({"ok": True, "revoked": target_hash, "total_entries": len(entries), "log": str(lp)}))
    return 0


def cmd_verify_dag(repo: str, log_path: str) -> int:
    rp = Path(repo).resolve()
    lp = Path(log_path)
    revocations = json.loads(lp.read_text())
    if not isinstance(revocations, list):
        revocations = [revocations]
    for idx, e in enumerate(revocations):
        if e.get("schema") != "verge.track_a.revocation.v1":
            print(json.dumps({"schema": "verge.sentinel.verify_dag.v1", "ok": False, "error": f"entry {idx} bad schema"}))
            return 1
        sig = e.get("signature", {})
        if not all(sig.get(k) for k in ("ed25519_sig_hex", "mldsa65_sig_hex", "slhdsa_sig_hex")):
            print(json.dumps({"schema": "verge.sentinel.verify_dag.v1", "ok": False, "error": f"entry {idx} missing HashPqai tri-sig"}))
            return 1
    rev_set = {e["revoked_ir_hash"] for e in revocations}

    hits: list[dict[str, str]] = []
    checked = 0
    for lf in find_lockfiles(rp):
        if lf.name != "Cargo.lock":
            continue
        info = parse_cargo_lock(lf)
        for pkg in info["pkg_index"]:
            checked += 1
            ident = f"{pkg['name']}@{pkg['version']}"
            if pkg["checksum"] in rev_set or ident in rev_set or pkg["name"] in rev_set:
                hits.append({"lockfile": str(lf), "package": ident, "checksum": pkg["checksum"]})
    ok = len(hits) == 0
    print(json.dumps({
        "schema": "verge.sentinel.verify_dag.v1",
        "ok": ok,
        "repo": rp.name,
        "packages_checked": checked,
        "revocations_active": len(rev_set),
        "revoked_hits": hits,
    }, indent=2))
    return 0 if ok else 1


def cmd_leaf_candidates(repo: str, out_path: str | None) -> int:
    rp = Path(repo).resolve()
    seen: dict[str, dict[str, Any]] = {}
    for lf in find_lockfiles(rp):
        if lf.name != "Cargo.lock":
            continue
        info = parse_cargo_lock(lf)
        for pkg in info["pkg_index"]:
            name = pkg["name"]
            if name in KNOWN_PURE_LEAVES:
                entry = seen.setdefault(name, {"name": name, "versions": set(), "rationale": KNOWN_PURE_LEAVES[name], "lockfiles": 0})
                entry["versions"].add(pkg["version"])
                entry["lockfiles"] += 1
    candidates = [
        {"name": k, "versions": sorted(v["versions"]), "lockfiles": v["lockfiles"], "rationale": v["rationale"]}
        for k, v in sorted(seen.items())
    ]
    out = {"schema": "verge.sentinel.leaf_candidates.v1", "repo": rp.name, "count": len(candidates), "candidates": candidates}
    txt = json.dumps(out, indent=2) + "\n"
    if out_path:
        Path(out_path).parent.mkdir(parents=True, exist_ok=True)
        Path(out_path).write_text(txt)
    print(txt)
    return 0


def main() -> None:
    ap = argparse.ArgumentParser(description="Verge-IR supply-chain sentinel")
    sub = ap.add_subparsers(dest="cmd", required=True)

    p_inv = sub.add_parser("inventory")
    p_inv.add_argument("repos", nargs="+")
    p_inv.add_argument("--out")

    p_diff = sub.add_parser("cap-diff")
    p_diff.add_argument("old_dir")
    p_diff.add_argument("new_dir")
    p_diff.add_argument("--exclude-prefix", action="append", default=[])
    p_diff.add_argument("--exceptions", help="JSON list of reviewed exceptions, each for one file")

    p_rev = sub.add_parser("revoke")
    p_rev.add_argument("target_hash")
    p_rev.add_argument("reason")
    p_rev.add_argument("log_path")

    p_vd = sub.add_parser("verify-dag")
    p_vd.add_argument("repo")
    p_vd.add_argument("log_path")

    p_lc = sub.add_parser("leaf-candidates")
    p_lc.add_argument("repo")
    p_lc.add_argument("--out")

    args = ap.parse_args()
    if args.cmd == "inventory":
        sys.exit(cmd_inventory(args.repos, args.out))
    if args.cmd == "cap-diff":
        sys.exit(cmd_cap_diff(args.old_dir, args.new_dir, args.exclude_prefix, args.exceptions))
    if args.cmd == "revoke":
        sys.exit(cmd_revoke(args.target_hash, args.reason, args.log_path))
    if args.cmd == "verify-dag":
        sys.exit(cmd_verify_dag(args.repo, args.log_path))
    if args.cmd == "leaf-candidates":
        sys.exit(cmd_leaf_candidates(args.repo, args.out))


if __name__ == "__main__":
    main()
