"""Tests for VerifiedKVGateway + aiproxy receipt binding."""
from __future__ import annotations

from dataclasses import dataclass

from playbox_router.aiproxy import compute_ledger_sha256, summarize_ledger_for_receipt
from playbox_router.kv_gateway import VerifiedKVGateway


@dataclass
class _DummyCluster:
    inter_key: str
    root_key: str
    text: str
    token_count: int
    slot_count: int


def test_kv_gateway_entity_routing_and_receipt_binding():
    clusters = [
        _DummyCluster("__preamble__", "__preamble__", "Preamble.", 10, 10),
        _DummyCluster("ACME-100", "crm", "ACME-100 SLA-7000 owner rep_A10", 80, 32),
        _DummyCluster("ACME-101", "crm", "ACME-101 SLA-7037 owner rep_B11", 85, 32),
    ]
    gw = VerifiedKVGateway(
        clusters,
        {
            "model_id": "Qwen/Qwen3-1.7B-Base",
            "tensors_sha256": "a" * 64,
            "pq_verified": True,
            "quarantined_dropped": 3,
        },
        entity_aliases={"ACME-100": ["account_0", "rep_A10"]},
    )

    sel, dec = gw.route("For account_0, what is the SLA code?")
    assert dec.entity == "ACME-100"
    assert dec.selected_clusters == ("__preamble__", "ACME-100")
    assert dec.injected_kv_slots == 42
    assert dec.pq_verified is True
    assert dec.quarantined_dropped == 3
    assert len(sel) == 2

    ledger = {
        "schema": "playbox.llm_ledger.v1",
        "room_id": "room-1",
        "run_id": "run-1",
        "cache_mode": "off",
        "failover_policy": "same_model_only",
        "totals": {"requests": 1, "input_tokens": 20, "output_tokens": 5, "cost_usd": 0.001},
    }
    ledger["ledger_sha256"] = compute_ledger_sha256(ledger)
    summary = summarize_ledger_for_receipt(ledger, kv_summary=gw.receipt_summary())
    assert summary["kv_gateway"]["pq_verified"] is True
    assert summary["kv_gateway"]["routes_served"] == 1
    assert summary["kv_gateway"]["total_kv_slots_injected"] == 42
    assert summary["kv_gateway"]["shard_tensors_sha256"] == "a" * 64


def test_kv_gateway_transport_selection_and_intelligence_per_usd():
    assert VerifiedKVGateway.select_transport(supports_kv_injection=True) == "pkv1"
    assert VerifiedKVGateway.select_transport(supports_kv_injection=False, query_known=True) == "text_brief_sidecar"
    assert VerifiedKVGateway.select_transport(supports_kv_injection=False, query_known=False) == "hikvp_text_brief"

    gw = VerifiedKVGateway([], {"model_id": "Qwen/Qwen2.5-32B-Instruct", "tensors_sha256": "b" * 64, "pq_verified": True})
    gw.record_outcome(cost_usd=0.002, f1=0.5, contains=1.0, solved=True, transport="pkv1")
    gw.record_outcome(cost_usd=0.003, f1=0.4, contains=0.5, solved=False, transport="text_brief_sidecar")

    summary = gw.receipt_summary()
    ipu = summary["intelligence_per_usd"]
    assert ipu["outcomes_recorded"] == 2
    assert ipu["solves"] == 1
    assert ipu["total_cost_usd"] == 0.005
    assert ipu["solves_per_usd"] == 200.0
    assert ipu["mean_f1"] == 0.45
    assert ipu["f1_per_usd"] == 90.0
    assert ipu["transport_counts"] == {"pkv1": 1, "text_brief_sidecar": 1}


def test_atlas_code_shard_and_plugin_registration(tmp_path, monkeypatch):
    from playbox_atlas.code_shard import AtlasCodeShard
    from playbox_atlas import plugin

    sample = tmp_path / "demo.py"
    sample.write_text("MAGIC_VAL = 42\n\ndef helper(x):\n    return x + 1\n\ndef compute(y):\n    return helper(y)\n")
    shard = AtlasCodeShard.from_repo(tmp_path)
    res = shard.retrieve("compute", max_nodes=1, expand_hops=True)
    assert res["ok"] is True
    assert len(res["shard_sha256"]) == 64
    assert any("compute" in s for s in res["symbols"])
    assert any("helper" in s for s in res["symbols"])

    monkeypatch.setenv("PLAYBOX_ATLAS_REPO", str(tmp_path))
    plugin._CACHED_CODE_SHARD = None
    registered = {}

    class _Ctx:
        def register_tool(self, *, name, **kwargs):
            registered[name] = kwargs

    plugin.register(_Ctx())
    assert "atlas_code_shard" in registered
    out = plugin.query_code_shard("MAGIC_VAL", max_nodes=1)
    assert out["ok"] is True
    assert "MAGIC_VAL = 42" in out["brief"]


def test_atlas_code_shard_bm25_traceback_and_long_method(tmp_path):
    from playbox_atlas.code_shard import AtlasCodeShard

    body_lines = "\n".join(f"        x += {i}" for i in range(110))
    mod = tmp_path / "executor.py"
    mod.write_text(
        "class MigrationExecutor:\n"
        "    def apply_migration(self, state):\n"
        "        x = 0\n"
        f"{body_lines}\n"
        "        return x + 999\n\n"
        "    def unrelated(self):\n"
        "        return 1\n"
    )
    shard = AtlasCodeShard.from_repo(tmp_path)
    q = 'File "executor.py", line 112, in apply_migration\nAssertionError in MigrationExecutor.apply_migration'
    res = shard.retrieve(q, max_nodes=1)
    assert res["ok"] is True
    assert res["symbols"][0] == "executor.py::MigrationExecutor.apply_migration"
    assert "return x + 999" in res["brief"]


def test_gateway_gated_escalation_budget_and_yield():
    gw = VerifiedKVGateway([], {"model_id": "claude-sonnet-5"})
    ok, reason = gw.should_escalate(
        pass1_applied=True, online_passed=True, shard_chars=10000, full_chars=70000
    )
    assert (ok, reason) == (False, "pass1_verified")

    ok, reason = gw.should_escalate(
        pass1_applied=False, online_passed=False, shard_chars=60000, full_chars=70000
    )
    assert (ok, reason) == (False, "insufficient_context_gain")

    # Approve first escalation when shard is compact and Pass-1 failed
    ok, reason = gw.should_escalate(
        pass1_applied=False, online_passed=False, shard_chars=15000, full_chars=70000
    )
    assert (ok, reason) == (True, "approved")

    # After 5 failed escalations, yield guard blocks further escalations
    for _ in range(5):
        gw.record_outcome(cost_usd=0.10, solved=False, transport="atlas_escalated_raw_text")
    ok, reason = gw.should_escalate(
        pass1_applied=False,
        online_passed=False,
        shard_chars=15000,
        full_chars=70000,
        max_escalation_rate=1.0,
        min_escalation_yield=0.20,
    )
    assert (ok, reason) == (False, "escalation_yield_below_floor")


def test_atlas_code_shard_multilang_and_live_gateway_metering(tmp_path, monkeypatch):
    from playbox_atlas.code_shard import AtlasCodeShard
    from playbox_atlas import plugin

    (tmp_path / "router.rs").write_text(
        "pub struct LeaseGuard;\n\n"
        "impl LeaseGuard {\n"
        "    pub fn verify_lease(&self, id: u64) -> bool {\n"
        "        check_expiry(id)\n"
        "    }\n"
        "}\n\n"
        "fn check_expiry(id: u64) -> bool {\n"
        "    id > 0\n"
        "}\n"
    )
    (tmp_path / "client.ts").write_text(
        "export class GatewayClient {\n"
        "  fetchShard(query: string): string {\n"
        "    return formatPacket(query);\n"
        "  }\n"
        "}\n\n"
        "export const formatPacket = (q: string): string => {\n"
        "  return q.trim();\n"
        "};\n"
    )
    (tmp_path / "worker.go").write_text(
        "package worker\n\n"
        "type Runner struct{}\n\n"
        "func (r *Runner) ExecuteTask(id string) error {\n"
        "    return validateTask(id)\n"
        "}\n\n"
        "func validateTask(id string) error {\n"
        "    return nil\n"
        "}\n"
    )

    shard = AtlasCodeShard.from_repo(tmp_path)
    rs = shard.retrieve("panic at router.rs:5 in LeaseGuard::verify_lease", max_nodes=1, expand_hops=True)
    assert rs["ok"] is True
    assert "router.rs::LeaseGuard::verify_lease" in rs["symbols"]
    assert any("check_expiry" in s for s in rs["symbols"])

    ts = shard.retrieve("client.ts:2 GatewayClient", max_nodes=1, expand_hops=True)
    assert ts["ok"] is True
    assert any("GatewayClient" in s for s in ts["symbols"])
    assert any("formatPacket" in s for s in ts["symbols"])

    go = shard.retrieve("Runner.ExecuteTask worker.go:5", max_nodes=1, expand_hops=True)
    assert go["ok"] is True
    assert "worker.go::Runner.ExecuteTask" in go["symbols"]
    assert any("validateTask" in s for s in go["symbols"])

    monkeypatch.setenv("PLAYBOX_ATLAS_REPO", str(tmp_path))
    plugin._CACHED_CODE_SHARD = None
    registered = {}

    class _Ctx:
        def register_tool(self, *, name, **kwargs):
            registered[name] = kwargs

    plugin.register(_Ctx())
    assert "atlas_code_shard" in registered
    assert "atlas_gateway_receipt" in registered

    out = plugin.query_code_shard("LeaseGuard::verify_lease", max_nodes=1)
    assert out["ok"] is True
    assert out["gateway_transport"] == "text_brief_sidecar"
    rc = plugin.get_gateway_receipt()
    assert rc["intelligence_per_usd"]["outcomes_recorded"] >= 1
    assert rc["intelligence_per_usd"]["transport_counts"].get("text_brief_sidecar", 0) >= 1
