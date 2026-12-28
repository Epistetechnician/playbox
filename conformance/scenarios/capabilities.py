"""A capability runs once however often it is called, within its bounds, and its result hash is in the host's audit log."""
import json
import os
import shlex
import tempfile

TIER = "fast"
# REQ: CAP-1, CAP-3, CAP-6, CAP-10, CAP-11 https://github.com/Epistetechnician/playbox/blob/main/docs/requirements.md


def run(ctx):
    marker = os.path.join(tempfile.mkdtemp(dir=ctx.root), "count")
    caps = [{
        "name": "tick", "argv": ["sh", "-c", f"echo x >> {marker}; echo done {{tag}}"],
        "params": {"tag": {"allowed": ["a", "b"]}}, "approval": False, "timeout_secs": 20,
    }, {"name": "untagged", "argv": ["sh", "-c", f"echo no >> {marker}"], "effect": "read_only", "approval": False}]
    # No isolation: this scenario is about the call protocol, so the host may use the unsafe process runner.
    host = ctx.mcp("host", PLAYBOX_ALLOW_UNSAFE_RUNNER="1", PLAYBOX_UNATTENDED_CAPS="tick",
                   PLAYBOX_APPROVERS=ctx.cli("approver-key").stdout.strip())
    created = host.ok("playbox_create", transport="local", name="caps", unsafe_process_runner=True, capabilities=caps)
    guest = ctx.mcp("guest")
    guest.ok("playbox_join", link=created["link"], workspace=str(ctx.dir("ws")))

    offer = guest.ok("playbox_capabilities")["capabilities"]
    assert offer[0]["name"] == "tick" and "sh" not in json.dumps(offer), "members never see the command"

    first = guest.ok("playbox_capability_call", name="tick", args={"tag": "a"}, call_id="once-1", wait_secs=30)
    assert first["call"]["state"] == "done" and first["call"]["outcome"]["stdout"].strip() == "done a", first
    for _ in range(3):
        again = guest.ok("playbox_capability_call", name="tick", args={"tag": "a"}, call_id="once-1", wait_secs=5)
        assert again["call"]["outcome"]["result_hash"] == first["call"]["outcome"]["result_hash"]
    with open(marker) as f:
        assert len(f.read().splitlines()) == 1, "the command must run exactly once"

    assert "allows" in guest.refused("playbox_capability_call", name="tick", args={"tag": "z"}, call_id="bad-1")
    assert "different request" in guest.refused("playbox_capability_call", name="tick", args={"tag": "b"}, call_id="once-1")

    waiting = guest.ok("playbox_capability_call", name="untagged", args={}, call_id="wait-1", wait_secs=1)
    assert waiting["call"]["state"] == "awaiting_approval", waiting
    assert "owner" in host.refused("playbox_policy", capability_approvals={"untagged": False})
    with open(marker) as f:
        assert len(f.read().splitlines()) == 1, "a self-declared read-only capability must wait for the owner"

    [call] = host.ok("playbox_approvals")["waiting"]
    assert "needs approval" in host.refused("playbox_approvals", approval_id=call["approval_id"])
    signed = ctx.cli(*shlex.split(call["approve_command"])[1:])
    assert signed.returncode == 0, signed.stderr
    host.ok("playbox_approvals", approval_id=call["approval_id"], capability=signed.stdout.strip())
    ran = guest.ok("playbox_capability_call", name="untagged", args={}, call_id="wait-1", wait_secs=30)
    assert ran["call"]["state"] == "done", ran
    with open(marker) as f:
        assert f.read().splitlines() == ["x", "no"], "an approved call runs once"

    log = host.ok("playbox_audit", tail=50)
    assert first["call"]["outcome"]["result_hash"] in json.dumps(log), "the result hash must be in the audit log"
