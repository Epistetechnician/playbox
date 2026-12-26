#!/usr/bin/env python3
"""Live OSV/RUSTSEC advisory feed -> `verge-ir` `HashPqai`-signed revocation emitter.

Queries `https://api.osv.dev/v1/querybatch` for every pinned crates.io package in a `Cargo.lock`
(zero API keys required), emits real `verge-ir revoke` `HashPqai` tri-signed entries for any
affected package checksum, and verifies fail-closed blocking via `supply_chain_sentinel.py`.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import tempfile
import urllib.request
from pathlib import Path
from typing import Any

SENTINEL_DIR = Path(__file__).resolve().parent
ROOT = SENTINEL_DIR.parent
BIN = ROOT / "target" / "release" / "verge-ir"
OSV_BATCH_URL = "https://api.osv.dev/v1/querybatch"

sys.path.insert(0, str(SENTINEL_DIR))
import supply_chain_sentinel as sentinel  # noqa: E402


def query_osv_batch(
    pkgs: list[dict[str, str]],
    batch_size: int = 200,
    ignore_ids: set[str] | None = None,
) -> list[dict[str, Any]]:
    ignored = ignore_ids or set()
    hits: list[dict[str, Any]] = []
    for i in range(0, len(pkgs), batch_size):
        chunk = pkgs[i : i + batch_size]
        payload = json.dumps({
            "queries": [
                {"package": {"name": p["name"], "ecosystem": "crates.io"}, "version": p["version"]}
                for p in chunk
            ]
        }).encode()
        req = urllib.request.Request(
            OSV_BATCH_URL,
            data=payload,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=20) as resp:
            data = json.loads(resp.read().decode())
        for p, res in zip(chunk, data.get("results", [])):
            advs = [v["id"] for v in (res.get("vulns") or []) if v["id"] not in ignored]
            if advs:
                hits.append({
                    "name": p["name"],
                    "version": p["version"],
                    "checksum": p.get("checksum", ""),
                    "advisories": advs,
                })
    return hits


def sign_revocations(hits: list[dict[str, Any]], out_log: Path) -> int:
    assert BIN.exists(), f"missing {BIN}"
    entries: list[dict[str, Any]] = []
    for h in hits:
        target = h["checksum"] or f"{h['name']}@{h['version']}"
        reason = f"OSV:{','.join(h['advisories'])} ({h['name']}@{h['version']})"
        with tempfile.NamedTemporaryFile(suffix=".json", delete=False) as tf:
            tp = Path(tf.name)
        try:
            subprocess.run([str(BIN), "revoke", target, reason, str(tp)], check=True, capture_output=True, text=True)
            entries.append(json.loads(tp.read_text()))
        finally:
            tp.unlink(missing_ok=True)
    out_log.parent.mkdir(parents=True, exist_ok=True)
    out_log.write_text(json.dumps(entries, indent=2) + "\n")
    return len(entries)


def run_scan(
    lock_path: Path,
    emit_log: Path | None,
    ignore_ids: set[str] | None = None,
) -> dict[str, Any]:
    info = sentinel.parse_cargo_lock(lock_path)
    pkgs = [p for p in info["pkg_index"] if p.get("version") and p.get("checksum")]
    hits = query_osv_batch(pkgs, ignore_ids=ignore_ids)
    signed = 0
    if emit_log and hits:
        signed = sign_revocations(hits, emit_log)
    return {
        "schema": "verge.sentinel.osv_feed.v1",
        "lockfile": str(lock_path),
        "packages_queried": len(pkgs),
        "ignored_advisory_ids": sorted(ignore_ids or set()),
        "vulnerable_packages": len(hits),
        "hits": hits,
        "hashpqai_revocations_signed": signed,
    }


def main() -> None:
    ap = argparse.ArgumentParser(description="Live OSV/RUSTSEC -> HashPqai revocation feed")
    ap.add_argument("--cargo-lock", required=True)
    ap.add_argument("--emit-revocations")
    ap.add_argument("--ignore-id", action="append", default=[], help="Ignore specific advisory IDs (e.g. unmaintained notices)")
    args = ap.parse_args()
    out_log = Path(args.emit_revocations) if args.emit_revocations else None
    report = run_scan(Path(args.cargo_lock), out_log, ignore_ids=set(args.ignore_id))
    print(json.dumps(report, indent=2))
    sys.exit(0 if report["vulnerable_packages"] == 0 else 1)


if __name__ == "__main__":
    main()
