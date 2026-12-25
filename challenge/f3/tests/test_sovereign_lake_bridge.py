"""Tests for challenge/f3/sovereign_lake_bridge.py."""
from __future__ import annotations

import json
import os
import shutil
import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HERE))
import sovereign_lake_bridge as B  # noqa: E402


def _fixture_shard(
    shard_id: str,
    *,
    gold_committed: int = 2,
    slh_dsa_verified: bool = True,
    status: str = "gold",
    clusters: list[str] | None = None,
    extra: dict | None = None,
) -> dict:
    rec = {
        "shard_id": shard_id,
        "lake_id": "sovereign-live-lake",
        "epoch": 3,
        "active_tier": "lattice_pq",
        "gold_committed": gold_committed,
        "quarantine_events": 12,
        "slh_dsa_verified": slh_dsa_verified,
        "status": status,
        "clusters": clusters if clusters is not None else ["frontier::ai_agents", "frontier::macro_markets"],
        "manifest_digest_sha256": "a" * 64,
        "records_digest_sha256": "b" * 64,
        "signer_id": "signer-alpha",
        "source_count_max": 3,
        # Sensitive fields that must NOT leak into egress output:
        "ciphertext_hex": "deadbeef" * 8,
        "mac_hex": "cafebabe" * 8,
        "slhdsa_sig_hex": "11" * 64,
        "slhdsa_pk_hex": "22" * 32,
    }
    if extra:
        rec.update(extra)
    return rec


def test_happy_path_gold_clusters_and_egress_sanitization():
    payload = {
        "shards": [
            _fixture_shard("20261225T060615Z", gold_committed=1, clusters=["frontier::ai_agents"]),
            _fixture_shard("20261225T063312Z", gold_committed=3, clusters=["frontier::ai_agents", "frontier::macro_markets"]),
        ]
    }
    res = B.ingest_gold_payload(payload, timestamp_utc="2026-12-25T06:45:00Z")
    assert res["summary"]["accepted_shards"] == 2
    assert res["summary"]["rejected_shards"] == 0
    assert res["summary"]["total_gold_committed"] == 4
    assert res["summary"]["clusters"] == ["frontier::ai_agents", "frontier::macro_markets"]

    for ev in res["accepted"]:
        assert ev["schema"] == B.SCHEMA
        assert ev["event"] == "gold_intersection_observed"
        assert ev["egress_sanitized"] is True
        assert ev["signature_verification"] == "verified_by_lake_query"
        assert len(ev["event_digest"]) == 64
        # Raw crypto blobs and secrets must never appear in egress events
        for forbidden in ("ciphertext_hex", "mac_hex", "slhdsa_sig_hex", "slhdsa_pk_hex", "sig", "signer_pk"):
            assert forbidden not in ev
        B.assert_egress_clean(ev)


def test_fail_closed_rejects_unverified_quarantined_zero_gold_and_malformed():
    payload = [
        _fixture_shard("unverified", slh_dsa_verified=False),
        _fixture_shard("quarantined", status="quarantined"),
        _fixture_shard("zero_gold", gold_committed=0),
        _fixture_shard("bad_digest", extra={"manifest_digest_sha256": "not-hex"}),
        _fixture_shard("missing_id", extra={"shard_id": ""}),
        "not-a-dict",
        _fixture_shard("valid_one", gold_committed=2, clusters=["frontier::macro_markets"]),
    ]
    res = B.ingest_gold_payload(payload, strict=False)
    assert res["summary"]["accepted_shards"] == 1
    assert res["summary"]["rejected_shards"] == 6
    assert res["accepted"][0]["shard_id"] == "valid_one"
    assert res["summary"]["clusters"] == ["frontier::macro_markets"]

    with pytest.raises(ValueError):
        B.ingest_gold_payload([_fixture_shard("unverified", slh_dsa_verified=False)], strict=True)


def test_egress_hygiene_blocks_secret_keys_and_token_values():
    with pytest.raises(ValueError, match="forbidden key"):
        B.assert_egress_clean({"api_key": "harmless"})
    with pytest.raises(ValueError, match="sensitive key"):
        B.assert_egress_clean({"my_private_key_blob": "xyz"})
    with pytest.raises(ValueError, match="secret-like value"):
        fake_tok = "sk-" + "1234567890abcdefghijklmnop"
        B.assert_egress_clean({"note": f"leak {fake_tok}"})


def test_emit_bridge_events_writes_canonical_jsonl(tmp_path):
    res = B.ingest_gold_payload([_fixture_shard("s1", clusters=["frontier::ai_agents"])])
    out = tmp_path / "bridge_events.jsonl"
    n = B.emit_bridge_events(out, res["accepted"])
    assert n == 1
    lines = out.read_text(encoding="utf-8").splitlines()
    assert len(lines) == 1
    parsed = json.loads(lines[0])
    assert parsed["event_digest"] == res["accepted"][0]["event_digest"]


def test_verified_shard_summary_schema_and_disk_digests(tmp_path):
    shard_dir = tmp_path / "20261225T063312Z"
    shard_dir.mkdir()
    (shard_dir / "manifest.slhdsa.json").write_text(
        json.dumps({
            "lake_id": "sovereign-live-lake",
            "epoch": 0,
            "active_tier": "lattice_pq",
            "gold_records_committed": 2,
            "manifest_digest": {"sha256_hex": "c" * 64},
            "records_digest": {"sha256_hex": "d" * 64},
            "signer_pk": {"id": "sovereign-lake-signer"},
        }),
        encoding="utf-8",
    )
    (shard_dir / "gold_shard.enc.json").write_text(
        json.dumps([
            {"blind_join_key_hex": "ab" * 32, "source_count": 3, "ciphertext_hex": "ff" * 16, "mac_hex": "ee" * 16},
            {"blind_join_key_hex": "cd" * 32, "source_count": 5, "ciphertext_hex": "ff" * 16, "mac_hex": "ee" * 16},
        ]),
        encoding="utf-8",
    )

    payload = {
        "shards_verified": 1,
        "total_clusters_matched": 2,
        "state_key_filter": None,
        "shards": [
            {
                "shard_dir": str(shard_dir),
                "lake_id": "sovereign-live-lake",
                "active_tier": "lattice_pq",
                "epoch": 0,
                "total_events_seen": 37,
                "gold_records_committed": 2,
                "quarantine_events": 35,
                "dropped_low_mdl": 0,
                "rejected_adversarial": 0,
                "ratchet_count": 0,
                "manifest_verified": True,
                "matched_clusters": [
                    [
                        {"state_key": "frontier::ai_agents", "source_name": "arxiv_cs_ai_cr", "summary": "raw"},
                        {"state_key": "frontier::ai_agents", "source_name": "polymarket_gamma", "summary": "raw2"},
                    ],
                    [
                        {"state_key": "frontier::macro_markets", "source_name": "coinbase_spot", "summary": "raw3"},
                    ],
                ],
            }
        ],
    }

    res = B.ingest_gold_payload(payload, strict=True, timestamp_utc="2026-12-25T06:48:00Z")
    assert res["summary"]["accepted_shards"] == 1
    assert res["summary"]["rejected_shards"] == 0
    assert res["summary"]["total_gold_committed"] == 2
    assert res["summary"]["clusters"] == ["frontier::ai_agents", "frontier::macro_markets"]

    ev = res["accepted"][0]
    assert ev["shard_id"] == "20261225T063312Z"
    assert ev["gold_committed"] == 2
    assert ev["clusters"] == ["frontier::ai_agents", "frontier::macro_markets"]
    assert ev["manifest_digest_sha256"] == "c" * 64
    assert ev["records_digest_sha256"] == "d" * 64
    assert ev["signer_id"] == "sovereign-lake-signer"
    assert ev["source_count_max"] == 5
    assert ev["blind_join_key_digests"] == ["ab" * 32, "cd" * 32]
    assert ev["signature_verification"] == "verified_by_lake_query"
    B.assert_egress_clean(ev)

    # Fail-closed when manifest_verified is False or digests are unavailable on disk/summary
    bad_unverified = {**payload["shards"][0], "manifest_verified": False}
    with pytest.raises(ValueError, match="manifest_verified"):
        B.ingest_gold_payload({"shards": [bad_unverified]}, strict=True)

    missing_disk = {**payload["shards"][0], "shard_dir": str(tmp_path / "nonexistent")}
    with pytest.raises(ValueError, match="manifest_digest"):
        B.ingest_gold_payload({"shards": [missing_disk]}, strict=True)


def test_live_sovereign_lake_shards_if_present():
    if os.environ.get("PLAYBOX_LIVE_LAKE_TEST") != "1":
        pytest.skip("set PLAYBOX_LIVE_LAKE_TEST=1 to run against live shards")
    lake_dir = Path("/Users/shaanp/.sovereign-lake/shards")
    if not lake_dir.is_dir():
        pytest.skip("live Sovereign Lake shards directory not present")
    res = B.ingest_lake_dir(lake_dir, strict=True)
    assert res["summary"]["accepted_shards"] >= 4
    assert res["summary"]["rejected_shards"] == 0
    assert res["summary"]["total_gold_committed"] >= 6
    has_lake_query = shutil.which("lake_query") is not None
    expected_sig_mode = "verified_by_lake_query" if has_lake_query else "structural_presence_only"
    if has_lake_query:
        assert len(res["summary"]["clusters"]) >= 1
        assert "frontier::ai_agents" in res["summary"]["clusters"]
    for ev in res["accepted"]:
        assert ev["signature_verification"] == expected_sig_mode
        B.assert_egress_clean(ev)
        assert "ciphertext_hex" not in ev
        assert "mac_hex" not in ev
        assert "slhdsa_sig_hex" not in ev
