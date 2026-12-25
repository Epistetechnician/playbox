"""Sovereign Lake Gold-intersection subscriber/bridge for Playbox rooms.

Ingests verified Gold shard clusters from `lake_query --lake-dir DIR --json`
(or directly from read-only Sovereign Lake shard directories when `lake_query`
is not on PATH), enforces fail-closed validation, and maps accepted clusters
into sanitized Playbox room/egress event payloads with SHA-256 `event_digest`.

This module never mutates the Sovereign Lake directory and never leaks raw
ciphertexts, MACs, signatures, public key blobs, or secret material into
Playbox egress payloads.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

SCHEMA = "playbox.sovereign_lake.gold_intersection.v1"
DEFAULT_LAKE_DIR = Path.home() / ".sovereign-lake" / "shards"
ALLOWED_STATUSES = frozenset({"gold", "verified", "committed", "ok"})
HEX_RE = re.compile(r"^[0-9a-fA-F]+$")

FORBIDDEN_EGRESS_KEYS = frozenset({
    "secret",
    "private_key",
    "sk_hex",
    "seed",
    "token",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "authorization",
    "cookie",
    "ciphertext",
    "ciphertext_hex",
    "plaintext",
    "raw_payload",
    "mac",
    "mac_hex",
    "sig",
    "signature_der_hex",
    "ed25519_sig_hex",
    "mldsa65_sig_hex",
    "slhdsa_sig_hex",
    "ed25519_pk_hex",
    "mldsa65_pk_hex",
    "slhdsa_pk_hex",
    "slhdsa256_pk_hex",
    "signer_pk",
})

_SECRET_VALUE_PATTERNS = (
    re.compile(r"\bsk-[A-Za-z0-9_-]{16,}"),
    re.compile(r"\bghp_[A-Za-z0-9]{20,}"),
    re.compile(r"\bAKIA[0-9A-Z]{16}\b"),
    re.compile(r"\bBearer\s+[A-Za-z0-9._-]{16,}"),
    re.compile(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----"),
)


def _canonical_sha256(obj: dict[str, Any]) -> str:
    canonical = json.dumps(obj, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return hashlib.sha256(canonical).hexdigest()


def _is_nonempty_hex(value: Any, min_len: int = 16) -> bool:
    return isinstance(value, str) and len(value) >= min_len and bool(HEX_RE.match(value))


def _is_positive_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value > 0


def _is_nonneg_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def assert_egress_clean(payload: Any, path: str = "$") -> None:
    """Recursively verify that an egress payload contains no secret or raw crypto keys/values."""
    if isinstance(payload, dict):
        for k, v in payload.items():
            key_str = str(k).lower()
            if key_str in FORBIDDEN_EGRESS_KEYS:
                raise ValueError(f"egress hygiene violation: forbidden key {k!r} at {path}")
            if any(tok in key_str for tok in ("private_key", "secret", "password", "ciphertext")):
                raise ValueError(f"egress hygiene violation: sensitive key {k!r} at {path}")
            assert_egress_clean(v, f"{path}.{k}")
    elif isinstance(payload, list):
        for idx, item in enumerate(payload):
            assert_egress_clean(item, f"{path}[{idx}]")
    elif isinstance(payload, str):
        for pat in _SECRET_VALUE_PATTERNS:
            if pat.search(payload):
                raise ValueError(f"egress hygiene violation: secret-like value at {path}")


def _extract_digest_hex(value: Any) -> str | None:
    if isinstance(value, str) and _is_nonempty_hex(value, 32):
        return value.lower()
    if isinstance(value, dict):
        sha = value.get("sha256_hex")
        if _is_nonempty_hex(sha, 32):
            return sha.lower()
    return None


def _extract_gold_committed(record: dict[str, Any]) -> int | None:
    for key in ("gold_committed", "gold_records_committed", "gold_count"):
        if key in record:
            val = record[key]
            if isinstance(val, int) and not isinstance(val, bool):
                return val
            return None
    manifest = record.get("manifest")
    if isinstance(manifest, dict):
        return _extract_gold_committed(manifest)
    return None


def _extract_clusters(record: dict[str, Any]) -> list[str]:
    out: list[str] = []
    seen: set[str] = set()

    def _add(val: Any) -> None:
        if isinstance(val, str):
            norm = val.strip()
            if norm and norm not in seen:
                seen.add(norm)
                out.append(norm)

    def _from_item(item: Any) -> None:
        if isinstance(item, str):
            _add(item)
        elif isinstance(item, dict):
            _add(
                item.get("state_key")
                or item.get("cluster")
                or item.get("cluster_id")
                or item.get("topic")
                or item.get("name")
            )

    raw = record.get("clusters")
    if isinstance(raw, list) and raw:
        for item in raw:
            _from_item(item)
        if out:
            return out

    matched = record.get("matched_clusters")
    if isinstance(matched, list) and matched:
        for cluster_group in matched:
            if isinstance(cluster_group, list):
                for ev in cluster_group:
                    _from_item(ev)
            else:
                _from_item(cluster_group)
        if out:
            return out

    _add(record.get("cluster") or record.get("cluster_id") or record.get("topic") or record.get("state_key"))
    return out


def _extract_verification_status(record: dict[str, Any], default_mode: str) -> tuple[bool, str, str | None]:
    """Return (ok, signature_verification_label, error_reason)."""
    status = record.get("status")
    if isinstance(status, str):
        norm = status.strip().lower()
        if norm not in ALLOWED_STATUSES:
            return False, "rejected", f"disallowed status {status!r}"
    manifest = record.get("manifest")
    if isinstance(manifest, dict) and isinstance(manifest.get("status"), str):
        norm = manifest["status"].strip().lower()
        if norm not in ALLOWED_STATUSES:
            return False, "rejected", f"disallowed manifest status {manifest['status']!r}"

    for key in ("slh_dsa_verified", "slhdsa_verified", "manifest_verified", "verified"):
        if key in record:
            val = record[key]
            if val is not True:
                return False, "unverified", f"{key} must be True (got {val!r})"
            return True, "verified_by_lake_query", None
    if isinstance(manifest, dict):
        for key in ("slh_dsa_verified", "slhdsa_verified", "manifest_verified", "verified"):
            if key in manifest:
                val = manifest[key]
                if val is not True:
                    return False, "unverified", f"manifest.{key} must be True (got {val!r})"
                return True, "verified_by_lake_query", None

    # No explicit boolean flag: require structural SLH-DSA manifest integrity if raw mode.
    if default_mode == "structural_presence_only":
        if record.get("slhdsa_sig_present") is True and record.get("slhdsa_pk_present") is True:
            return True, "structural_presence_only", None
        return False, "unverified", "missing SLH-DSA signature/key presence metadata"

    return False, "unverified", "missing slh_dsa_verified flag"


def _parse_gold_records(gold_records: Any, shard_name: str) -> tuple[list[str], int | None, list[str]]:
    if not isinstance(gold_records, list):
        raise ValueError(f"shard {shard_name}: gold_shard.enc.json must be a JSON list")
    blind_keys: list[str] = []
    source_counts: list[int] = []
    clusters: list[str] = []
    for rec in gold_records:
        if not isinstance(rec, dict):
            raise ValueError(f"shard {shard_name}: non-object gold record")
        bkey = rec.get("blind_join_key_hex")
        if _is_nonempty_hex(bkey, 16):
            blind_keys.append(bkey.lower())
        sc = rec.get("source_count")
        if _is_positive_int(sc):
            source_counts.append(sc)
        c = rec.get("cluster") or rec.get("cluster_id") or rec.get("topic")
        if isinstance(c, str) and c.strip():
            clusters.append(c.strip())
    return blind_keys, (max(source_counts) if source_counts else None), clusters


def _resolve_shard_id(record: dict[str, Any]) -> str | None:
    shard_id = record.get("shard_id") or record.get("id")
    if isinstance(shard_id, str) and shard_id.strip():
        return shard_id.strip()
    shard_dir = record.get("shard_dir")
    if isinstance(shard_dir, str) and shard_dir.strip():
        name = Path(shard_dir.strip()).name
        if name:
            return name
    return None


def _load_disk_shard_supplement(shard_dir: Path, gold_committed: int) -> dict[str, Any]:
    """Read digests and sanitized metadata from a shard_dir on disk without leaking secrets."""
    supplement: dict[str, Any] = {}
    manifest_path = shard_dir / "manifest.slhdsa.json"
    if manifest_path.is_file():
        try:
            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            raise ValueError(f"shard {shard_dir.name}: invalid {manifest_path.name}: {exc}") from exc
        if not isinstance(manifest, dict):
            raise ValueError(f"{manifest_path.name} must be a JSON object")
        supplement["manifest_digest"] = _extract_digest_hex(
            manifest.get("manifest_digest_sha256") or manifest.get("manifest_digest")
        )
        supplement["records_digest"] = _extract_digest_hex(
            manifest.get("records_digest_sha256") or manifest.get("records_digest")
        )
        sig = manifest.get("sig") if isinstance(manifest.get("sig"), dict) else {}
        pk = manifest.get("signer_pk") if isinstance(manifest.get("signer_pk"), dict) else {}
        signer_id = sig.get("signer_id") or pk.get("id")
        if isinstance(signer_id, str) and signer_id.strip():
            supplement["signer_id"] = signer_id.strip()

    gold_path = shard_dir / "gold_shard.enc.json"
    if gold_path.is_file():
        try:
            gold_records = json.loads(gold_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as exc:
            raise ValueError(f"shard {shard_dir.name}: invalid {gold_path.name}: {exc}") from exc
        blind_keys, source_count_max, _ = _parse_gold_records(gold_records, shard_dir.name)
        if len(gold_records) != gold_committed:
            raise ValueError(
                f"shard {shard_dir.name}: gold_records_committed={gold_committed!r} "
                f"does not match gold_shard record count={len(gold_records)}"
            )
        supplement["blind_join_key_digests"] = blind_keys
        supplement["source_count_max"] = source_count_max

    return supplement


def to_room_egress_event(
    record: dict[str, Any],
    *,
    default_verification_mode: str = "lake_query",
    timestamp_utc: str | None = None,
) -> dict[str, Any]:
    """Validate one Gold shard/cluster record fail-closed and map it to Playbox egress schema."""
    if not isinstance(record, dict):
        raise ValueError("shard record must be a JSON object")

    gold_committed = _extract_gold_committed(record)
    if gold_committed is None or gold_committed <= 0:
        raise ValueError(f"gold_committed must be > 0 (got {gold_committed!r})")

    ok, sig_mode, err = _extract_verification_status(record, default_verification_mode)
    if not ok:
        raise ValueError(err or "shard failed verification check")

    shard_id = _resolve_shard_id(record)
    if not shard_id:
        raise ValueError("missing non-empty shard_id")

    lake_id = record.get("lake_id")
    if not isinstance(lake_id, str) or not lake_id.strip():
        lake_id = "sovereign-live-lake"

    epoch = record.get("epoch", 0)
    if not _is_nonneg_int(epoch):
        raise ValueError(f"invalid epoch {epoch!r}")

    active_tier = record.get("active_tier")
    if not isinstance(active_tier, str) or not active_tier.strip():
        active_tier = "unknown"

    raw_manifest_digest = record.get("manifest_digest_sha256")
    if raw_manifest_digest is None:
        raw_manifest_digest = record.get("manifest_digest")
    manifest_digest = _extract_digest_hex(raw_manifest_digest)
    if raw_manifest_digest is not None and manifest_digest is None:
        raise ValueError("missing valid manifest_digest sha256")

    raw_records_digest = record.get("records_digest_sha256")
    if raw_records_digest is None:
        raw_records_digest = record.get("records_digest")
    records_digest = _extract_digest_hex(raw_records_digest)
    if raw_records_digest is not None and records_digest is None:
        raise ValueError("missing valid records_digest sha256")

    disk_supplement: dict[str, Any] = {}
    shard_dir_raw = record.get("shard_dir")
    if isinstance(shard_dir_raw, str) and shard_dir_raw.strip():
        shard_dir_path = Path(shard_dir_raw.strip())
        if shard_dir_path.is_dir():
            disk_supplement = _load_disk_shard_supplement(shard_dir_path, gold_committed)

    if manifest_digest is None:
        manifest_digest = disk_supplement.get("manifest_digest")
    if records_digest is None:
        records_digest = disk_supplement.get("records_digest")

    if manifest_digest is None:
        raise ValueError("missing valid manifest_digest sha256")
    if records_digest is None:
        raise ValueError("missing valid records_digest sha256")

    signer_id = record.get("signer_id")
    if not isinstance(signer_id, str) or not signer_id.strip():
        signer_id = disk_supplement.get("signer_id") or "unknown"

    clusters = _extract_clusters(record)
    blind_keys = record.get("blind_join_key_digests")
    if not isinstance(blind_keys, list):
        blind_keys = disk_supplement.get("blind_join_key_digests", [])
    else:
        blind_keys = [str(k).lower() for k in blind_keys if _is_nonempty_hex(k, 16)]

    source_count_max = record.get("source_count_max")
    if source_count_max is None:
        source_count_max = disk_supplement.get("source_count_max")
    if source_count_max is not None and not _is_positive_int(source_count_max):
        raise ValueError(f"invalid source_count_max {source_count_max!r}")

    quarantine_events = record.get("quarantine_events", 0)
    if not _is_nonneg_int(quarantine_events):
        raise ValueError(f"invalid quarantine_events {quarantine_events!r}")

    payload: dict[str, Any] = {
        "schema": SCHEMA,
        "event": "gold_intersection_observed",
        "lake_id": lake_id.strip(),
        "shard_id": shard_id.strip(),
        "epoch": epoch,
        "active_tier": active_tier.strip(),
        "gold_committed": gold_committed,
        "quarantine_events": quarantine_events,
        "clusters": clusters,
        "blind_join_key_digests": blind_keys,
        "source_count_max": source_count_max,
        "manifest_digest_sha256": manifest_digest,
        "records_digest_sha256": records_digest,
        "signer_id": signer_id.strip(),
        "signature_verification": sig_mode,
        "egress_sanitized": True,
        "timestamp_utc": timestamp_utc or time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    assert_egress_clean(payload)
    event = dict(payload)
    event["event_digest"] = _canonical_sha256(payload)
    return event


def _unpack_records(payload: Any) -> list[Any]:
    if isinstance(payload, list):
        return payload
    if isinstance(payload, dict):
        for key in ("shards", "clusters", "records", "items"):
            if key in payload:
                val = payload[key]
                if not isinstance(val, list):
                    raise ValueError(f"top-level {key!r} must be a list")
                return val
        return [payload]
    raise ValueError(f"expected JSON object or list, got {type(payload).__name__}")


def ingest_gold_payload(
    payload: Any,
    *,
    default_verification_mode: str = "lake_query",
    strict: bool = False,
    timestamp_utc: str | None = None,
) -> dict[str, Any]:
    """Validate and map parsed JSON shard/cluster payloads into Playbox egress events."""
    items = _unpack_records(payload)
    accepted: list[dict[str, Any]] = []
    rejected: list[dict[str, Any]] = []
    seen_clusters: set[str] = set()
    total_gold = 0

    for idx, item in enumerate(items):
        shard_hint = _resolve_shard_id(item) if isinstance(item, dict) else None
        try:
            ev = to_room_egress_event(
                item,
                default_verification_mode=default_verification_mode,
                timestamp_utc=timestamp_utc,
            )
            accepted.append(ev)
            total_gold += ev["gold_committed"]
            seen_clusters.update(ev["clusters"])
        except ValueError as exc:
            rejected.append({
                "index": idx,
                "shard_id": shard_hint,
                "reason": str(exc),
            })
            if strict:
                raise

    return {
        "schema": SCHEMA,
        "accepted": accepted,
        "rejected": rejected,
        "summary": {
            "accepted_shards": len(accepted),
            "rejected_shards": len(rejected),
            "total_gold_committed": total_gold,
            "clusters": sorted(seen_clusters),
        },
    }


def load_shard_dir(shard_dir: Path) -> dict[str, Any]:
    """Read a Sovereign Lake shard directory read-only and strip sensitive raw fields."""
    manifest_path = shard_dir / "manifest.slhdsa.json"
    gold_path = shard_dir / "gold_shard.enc.json"
    if not manifest_path.is_file():
        raise ValueError(f"missing {manifest_path.name} in {shard_dir.name}")
    if not gold_path.is_file():
        raise ValueError(f"missing {gold_path.name} in {shard_dir.name}")

    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    gold_records = json.loads(gold_path.read_text(encoding="utf-8"))
    if not isinstance(manifest, dict):
        raise ValueError(f"{manifest_path.name} must be a JSON object")
    if not isinstance(gold_records, list):
        raise ValueError(f"{gold_path.name} must be a JSON list")

    gold_committed = _extract_gold_committed(manifest)
    if gold_committed is None or gold_committed != len(gold_records):
        raise ValueError(
            f"shard {shard_dir.name}: manifest gold_records_committed={gold_committed!r} "
            f"does not match gold_shard record count={len(gold_records)}"
        )

    sig = manifest.get("sig") if isinstance(manifest.get("sig"), dict) else {}
    pk = manifest.get("signer_pk") if isinstance(manifest.get("signer_pk"), dict) else {}

    slhdsa_sig_present = _is_nonempty_hex(sig.get("slhdsa_sig_hex"), 64)
    slhdsa_pk_present = _is_nonempty_hex(pk.get("slhdsa_pk_hex"), 32)
    signer_id = sig.get("signer_id") or pk.get("id") or "unknown"

    blind_keys, source_count_max, clusters = _parse_gold_records(gold_records, shard_dir.name)

    # Immediately discard ciphertext_hex, mac_hex, raw signatures, and raw public keys.
    return {
        "shard_id": shard_dir.name,
        "lake_id": manifest.get("lake_id"),
        "epoch": manifest.get("epoch", 0),
        "active_tier": manifest.get("active_tier"),
        "gold_records_committed": gold_committed,
        "quarantine_events": manifest.get("quarantine_events", 0),
        "manifest_digest_sha256": _extract_digest_hex(manifest.get("manifest_digest")),
        "records_digest_sha256": _extract_digest_hex(manifest.get("records_digest")),
        "signer_id": signer_id,
        "slhdsa_sig_present": slhdsa_sig_present,
        "slhdsa_pk_present": slhdsa_pk_present,
        "blind_join_key_digests": blind_keys,
        "source_count_max": source_count_max,
        "clusters": clusters,
    }


def ingest_lake_dir(
    lake_dir: str | Path = DEFAULT_LAKE_DIR,
    *,
    lake_query_bin: str | None = None,
    strict: bool = False,
    timeout: float = 15.0,
) -> dict[str, Any]:
    """Ingest Gold shards via `lake_query --json` when available, else read shard dirs read-only."""
    root = Path(lake_dir)
    if not root.is_dir():
        raise ValueError(f"lake_dir does not exist or is not a directory: {root}")

    resolved_bin = lake_query_bin or shutil.which("lake_query")
    if resolved_bin:
        proc = subprocess.run(
            [resolved_bin, "--lake-dir", str(root), "--json"],
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"lake_query failed ({proc.returncode}): {proc.stderr.strip()[:300]}")
        parsed = json.loads(proc.stdout)
        return ingest_gold_payload(parsed, default_verification_mode="lake_query", strict=strict)

    records: list[Any] = []
    rejected_dirs: list[dict[str, Any]] = []
    for child in sorted(root.iterdir()):
        if not child.is_dir():
            continue
        try:
            records.append(load_shard_dir(child))
        except (ValueError, json.JSONDecodeError, OSError) as exc:
            rejected_dirs.append({"index": len(records) + len(rejected_dirs), "shard_id": child.name, "reason": str(exc)})
            if strict:
                raise

    result = ingest_gold_payload(records, default_verification_mode="structural_presence_only", strict=strict)
    if rejected_dirs:
        result["rejected"].extend(rejected_dirs)
        result["summary"]["rejected_shards"] = len(result["rejected"])
    return result


def emit_bridge_events(event_log_path: str | Path, events: list[dict[str, Any]]) -> int:
    """Append sanitized Gold-intersection events to a canonical JSONL log with fsync."""
    log_path = Path(event_log_path)
    log_path.parent.mkdir(parents=True, exist_ok=True)
    written = 0
    with log_path.open("a", encoding="utf-8") as fh:
        for ev in events:
            assert_egress_clean(ev)
            fh.write(json.dumps(ev, sort_keys=True) + "\n")
            written += 1
        fh.flush()
        os.fsync(fh.fileno())
    return written


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Sovereign Lake Gold-intersection bridge for Playbox")
    ap.add_argument("--lake-dir", default=str(DEFAULT_LAKE_DIR))
    ap.add_argument("--lake-query-bin", default=None)
    ap.add_argument("--emit-log", default=None, help="optional JSONL path to append accepted events")
    ap.add_argument("--strict", action="store_true", help="fail closed on first invalid/unverified shard")
    args = ap.parse_args(argv)

    res = ingest_lake_dir(args.lake_dir, lake_query_bin=args.lake_query_bin, strict=args.strict)
    if args.emit_log and res["accepted"]:
        emit_bridge_events(args.emit_log, res["accepted"])
    print(json.dumps(res, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
