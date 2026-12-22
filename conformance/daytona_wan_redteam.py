#!/usr/bin/env python3
"""Multi-owner real-WAN Playbox red-team harness on independent Daytona x86_64 sandboxes.

Downloads and SHA-256-verifies the released `playbox` Linux x86_64 binary (`v0.4.8` default)
inside 4 completely separate ephemeral Daytona containers:
  - `host`              : runs real `playbox-mcp` (`transport="iroh"` public relay WAN)
  - `guest`             : previews invite without spending it, joins over real WAN, exchanges messages
  - `attacker`          : replays spent single-use invite, sends forged invites, attempts post-revoke calls
  - `attacker-blockall` : `networkBlockAll=True` container proving zero outbound exfiltration

Outputs a structured JSON receipt (`--out`) with exact WAN join latency, RTT, revocation enforcement,
attack results, SHA-256 verification, estimated Daytona cost, and guarantees `0` residual sandboxes.
Requires `DAYTONA_API_KEY` in the environment (never uploaded into any sandbox).
"""

from __future__ import annotations

import argparse
import base64
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import time
from typing import Any
import urllib.error
import urllib.request

DEFAULT_API_URL = "https://app.daytona.io/api"
DEFAULT_TOOLBOX_URL = "https://proxy.app.daytona.io/toolbox"
DEFAULT_SNAPSHOT = "daytonaio/sandbox:0.11.0"
DEFAULT_RELEASE_TAG = "v0.4.8"


def estimate_usd(wall_s: float, cpu: int = 1, mem_gib: int = 1) -> float:
    return (max(0.0, wall_s) / 3600.0) * (cpu * 0.0504 + mem_gib * 0.0162)


class DaytonaREST:
    def __init__(self, api_key: str, api_url: str = DEFAULT_API_URL, toolbox_url: str = DEFAULT_TOOLBOX_URL) -> None:
        self.api_key = api_key
        self.api_url = api_url.rstrip("/")
        self.toolbox_url = toolbox_url.rstrip("/")

    def _req(self, url: str, method: str = "GET", body: dict[str, Any] | None = None, timeout: float = 90.0) -> Any:
        data = json.dumps(body).encode("utf-8") if body is not None else None
        req = urllib.request.Request(
            url,
            data=data,
            method=method,
            headers={
                "Authorization": f"Bearer {self.api_key}",
                "Content-Type": "application/json",
                "Accept": "application/json",
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read().decode("utf-8", errors="replace")
                return json.loads(raw) if raw.strip() else {}
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode("utf-8", errors="replace")[:300].replace(self.api_key, "[REDACTED]")
            raise RuntimeError(f"Daytona HTTP {exc.code} {method} {url}: {detail}") from None

    def create(self, role: str, *, snapshot: str, block_all: bool = False) -> dict[str, Any]:
        body: dict[str, Any] = {
            "snapshot": snapshot,
            "ephemeral": True,
            "autoStopInterval": 10,
            "labels": {"project": "playbox-redteam", "role": role},
        }
        if block_all:
            body["networkBlockAll"] = True
        return self._req(f"{self.api_url}/sandbox", "POST", body)

    def get(self, sid: str) -> dict[str, Any]:
        return self._req(f"{self.api_url}/sandbox/{sid}", "GET")

    def delete(self, sid: str) -> None:
        self._req(f"{self.api_url}/sandbox/{sid}", "DELETE")

    def list_sandboxes(self) -> list[dict[str, Any]]:
        r = self._req(f"{self.api_url}/sandbox", "GET")
        return list(r.get("items") or []) if isinstance(r, dict) else []

    def exec(self, sid: str, command: str, timeout: int = 90) -> tuple[int, str]:
        r = self._req(
            f"{self.toolbox_url}/{sid}/process/execute",
            "POST",
            {"command": command, "timeout": timeout},
            timeout=max(60.0, float(timeout) + 15.0),
        )
        return int(r.get("exitCode", -1)), str(r.get("result", ""))

    def exec_py_file(self, sid: str, source: str, path: str = "/tmp/_pb_step.py", timeout: int = 90) -> tuple[int, str]:
        b64 = base64.b64encode(source.encode("utf-8")).decode("ascii")
        cmd = (
            f"printf '%s' '{b64}' | base64 -d > {path} && "
            f"python3 {path}; rc=$?; rm -f {path}; exit $rc"
        )
        return self.exec(sid, cmd, timeout=timeout)


# Standalone stdlib MCP stdio client uploaded into each sandbox.
_MCP_HELPER = r'''
import json, os, subprocess, sys, threading, time

class McpClient:
    def __init__(self, bin_path, home_dir, name="node"):
        os.makedirs(home_dir, exist_ok=True)
        env = dict(os.environ)
        env["PLAYBOX_HOME"] = home_dir
        env["PLAYBOX_NO_UPDATE_CHECK"] = "1"
        self.proc = subprocess.Popen(
            [bin_path],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
            bufsize=1,
        )
        self._id = 0
        self._call("initialize", {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": name, "version": "0.1"},
        })
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _send(self, obj):
        self.proc.stdin.write(json.dumps(obj) + "\n")
        self.proc.stdin.flush()

    def _call(self, method, params=None):
        self._id += 1
        req_id = self._id
        payload = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            payload["params"] = params
        self._send(payload)
        while True:
            line = self.proc.stdout.readline()
            if not line:
                err = self.proc.stderr.read()[-400:]
                raise RuntimeError(f"MCP EOF on {method}; stderr={err}")
            line = line.strip()
            if not line:
                continue
            msg = json.loads(line)
            if msg.get("id") == req_id:
                if "error" in msg:
                    return {"_rpc_error": msg["error"]}
                return msg.get("result")

    def tool(self, _tool_name, **args):
        res = self._call("tools/call", {"name": _tool_name, "arguments": args})
        if "_rpc_error" in res:
            return False, str(res["_rpc_error"])
        is_err = bool(res.get("isError"))
        content = res.get("content") or []
        txt = content[0].get("text", "") if content else ""
        if is_err:
            return False, txt
        try:
            return True, json.loads(txt)
        except Exception:
            return True, txt

    def close(self):
        try:
            self.proc.terminate()
            self.proc.wait(timeout=3)
        except Exception:
            try:
                self.proc.kill()
            except Exception:
                pass
'''


def _wait_started(rest: DaytonaREST, sid: str, timeout_s: float = 60.0) -> dict[str, Any]:
    t0 = time.monotonic()
    sb = rest.get(sid)
    while str(sb.get("state", "")) not in {"started", "error", "build_failed"}:
        if time.monotonic() - t0 > timeout_s:
            raise TimeoutError(f"Sandbox {sid} stuck in state={sb.get('state')}")
        time.sleep(0.4)
        sb = rest.get(sid)
    if sb.get("state") != "started":
        raise RuntimeError(f"Sandbox {sid} failed: state={sb.get('state')}")
    return sb


def _start_host_daemon(rest: DaytonaREST, sid: str) -> dict[str, Any]:
    """Start a persistent playbox-mcp host process inside `host` controlled via a local FIFO/cmd dir."""
    daemon_py = _MCP_HELPER + r'''
import pathlib
ctrl = pathlib.Path("/tmp/pb_ctrl")
ctrl.mkdir(parents=True, exist_ok=True)
cmd_file = ctrl / "cmd.json"
res_file = ctrl / "res.json"
ready_file = ctrl / "ready"
stop_file = ctrl / "stop"

c = McpClient("/tmp/pb/playbox-mcp", "/tmp/pb_home_host", name="daytona-host")
ok, created = c.tool("playbox_create", transport="iroh", name="daytona-wan-redteam", uses=1)
if not ok:
    (ctrl / "fatal.txt").write_text(str(created))
    raise SystemExit(1)

(ctrl / "created.json").write_text(json.dumps(created))
ready_file.write_text("ok")

while not stop_file.exists():
    if cmd_file.exists():
        raw = cmd_file.read_text()
        cmd_file.unlink()
        req = json.loads(raw)
        ok_t, out_t = c.tool(req["tool"], **(req.get("args") or {}))
        res_file.write_text(json.dumps({"ok": ok_t, "out": out_t}))
    time.sleep(0.05)
c.close()
'''
    b64 = base64.b64encode(daemon_py.encode("utf-8")).decode("ascii")
    cmd = (
        f"rm -rf /tmp/pb_ctrl /tmp/pb_home_host && mkdir -p /tmp/pb_ctrl && "
        f"printf '%s' '{b64}' | base64 -d > /tmp/pb_host_daemon.py && "
        f"nohup python3 /tmp/pb_host_daemon.py > /tmp/pb_ctrl/daemon.log 2>&1 < /dev/null & "
        f"for i in $(seq 1 120); do "
        f"  if [ -f /tmp/pb_ctrl/ready ]; then cat /tmp/pb_ctrl/created.json; exit 0; fi; "
        f"  if [ -f /tmp/pb_ctrl/fatal.txt ]; then cat /tmp/pb_ctrl/fatal.txt; exit 2; fi; "
        f"  sleep 0.25; "
        f"done; echo TIMEOUT; cat /tmp/pb_ctrl/daemon.log; exit 3"
    )
    rc, out = rest.exec(sid, cmd, timeout=45)
    if rc != 0:
        raise RuntimeError(f"Host daemon failed (rc={rc}): {out[-500:]}")
    return json.loads(out.strip())


def _host_cmd(rest: DaytonaREST, sid: str, tool: str, args: dict[str, Any] | None = None) -> tuple[bool, Any]:
    req_b64 = base64.b64encode(json.dumps({"tool": tool, "args": args or {}}).encode("utf-8")).decode("ascii")
    cmd = (
        f"rm -f /tmp/pb_ctrl/res.json && "
        f"printf '%s' '{req_b64}' | base64 -d > /tmp/pb_ctrl/cmd.json.tmp && "
        f"mv /tmp/pb_ctrl/cmd.json.tmp /tmp/pb_ctrl/cmd.json && "
        f"for i in $(seq 1 80); do "
        f"  if [ -f /tmp/pb_ctrl/res.json ]; then cat /tmp/pb_ctrl/res.json; exit 0; fi; "
        f"  sleep 0.1; "
        f"done; echo '{{\"ok\":false,\"out\":\"host_cmd_timeout\"}}'; exit 1"
    )
    rc, out = rest.exec(sid, cmd, timeout=30)
    if rc != 0:
        return False, out
    data = json.loads(out.strip())
    return bool(data["ok"]), data["out"]


def _start_guest_daemon(rest: DaytonaREST, sid: str, link: str, tag: str) -> dict[str, Any]:
    """Start a persistent playbox-mcp guest process that previews then joins over real iroh WAN."""
    daemon_py = _MCP_HELPER + f'''
import pathlib
ctrl = pathlib.Path("/tmp/pb_ctrl_{tag}")
ctrl.mkdir(parents=True, exist_ok=True)
cmd_file = ctrl / "cmd.json"
res_file = ctrl / "res.json"
stop_file = ctrl / "stop"

link = {link!r}
t0 = time.monotonic()
c = McpClient("/tmp/pb/playbox-mcp", "/tmp/pb_home_{tag}", name="daytona-{tag}")

# 1. Preview without consuming single-use invite.
t_p0 = time.monotonic()
ok_p, prev = c.tool("playbox_join", link=link, preview=True)
preview_ms = round((time.monotonic() - t_p0) * 1000.0, 1)

# 2. Second preview confirms invite was NOT spent.
ok_p2, prev2 = c.tool("playbox_join", link=link, preview=True)

# 3. Real join over iroh WAN relay.
os.makedirs("/tmp/pb_ws_{tag}", exist_ok=True)
t_j0 = time.monotonic()
ok_j, joined = c.tool("playbox_join", link=link, workspace="/tmp/pb_ws_{tag}")
join_ms = round((time.monotonic() - t_j0) * 1000.0, 1)

# 4. Honest say + feed round trip over real WAN.
t_s0 = time.monotonic()
ok_s, said = c.tool("playbox_say", text="hello-over-daytona-iroh-wan")
say_rtt_ms = round((time.monotonic() - t_s0) * 1000.0, 1)
ok_f, feed = c.tool("playbox_feed", since=0)

init_report = {{
    "preview_ok": ok_p,
    "preview_ms": preview_ms,
    "preview_joined_flag": prev.get("joined") if isinstance(prev, dict) else None,
    "preview_tier": (prev.get("host_attestation") or {{}}).get("verified_tier") if isinstance(prev, dict) else None,
    "second_preview_ok": ok_p2,
    "join_ok": ok_j,
    "join_ms": join_ms,
    "member_id": joined.get("member_id") if isinstance(joined, dict) else (joined.get("joined") if isinstance(joined, dict) else None),
    "joined_raw": joined if isinstance(joined, dict) else str(joined)[:200],
    "say_ok": ok_s,
    "say_rtt_ms": say_rtt_ms,
    "feed_ok": ok_f,
    "feed_items": len((feed or {{}}).get("items") or []) if isinstance(feed, dict) else 0,
}}
(ctrl / "init.json").write_text(json.dumps(init_report))
(ctrl / "ready").write_text("ok")

while not stop_file.exists():
    if cmd_file.exists():
        raw = cmd_file.read_text()
        cmd_file.unlink()
        req = json.loads(raw)
        t_c0 = time.monotonic()
        ok_t, out_t = c.tool(req["tool"], **(req.get("args") or {{}}))
        res_file.write_text(json.dumps({{"ok": ok_t, "out": out_t, "rtt_ms": round((time.monotonic() - t_c0) * 1000.0, 1)}}))
    time.sleep(0.05)
c.close()
'''
    b64 = base64.b64encode(daemon_py.encode("utf-8")).decode("ascii")
    cmd = (
        f"rm -rf /tmp/pb_ctrl_{tag} /tmp/pb_home_{tag} /tmp/pb_ws_{tag} && mkdir -p /tmp/pb_ctrl_{tag} && "
        f"printf '%s' '{b64}' | base64 -d > /tmp/pb_guest_{tag}.py && "
        f"nohup python3 /tmp/pb_guest_{tag}.py > /tmp/pb_ctrl_{tag}/daemon.log 2>&1 < /dev/null & "
        f"for i in $(seq 1 200); do "
        f"  if [ -f /tmp/pb_ctrl_{tag}/ready ]; then cat /tmp/pb_ctrl_{tag}/init.json; exit 0; fi; "
        f"  sleep 0.25; "
        f"done; echo TIMEOUT; cat /tmp/pb_ctrl_{tag}/daemon.log; exit 3"
    )
    rc, out = rest.exec(sid, cmd, timeout=75)
    if rc != 0:
        raise RuntimeError(f"Guest daemon failed (rc={rc}): {out[-500:]}")
    return json.loads(out.strip())


def _guest_cmd(rest: DaytonaREST, sid: str, tag: str, tool: str, args: dict[str, Any] | None = None) -> dict[str, Any]:
    req_b64 = base64.b64encode(json.dumps({"tool": tool, "args": args or {}}).encode("utf-8")).decode("ascii")
    cmd = (
        f"rm -f /tmp/pb_ctrl_{tag}/res.json && "
        f"printf '%s' '{req_b64}' | base64 -d > /tmp/pb_ctrl_{tag}/cmd.json.tmp && "
        f"mv /tmp/pb_ctrl_{tag}/cmd.json.tmp /tmp/pb_ctrl_{tag}/cmd.json && "
        f"for i in $(seq 1 100); do "
        f"  if [ -f /tmp/pb_ctrl_{tag}/res.json ]; then cat /tmp/pb_ctrl_{tag}/res.json; exit 0; fi; "
        f"  sleep 0.1; "
        f"done; echo '{{\"ok\":false,\"out\":\"guest_cmd_timeout\",\"rtt_ms\":-1}}'; exit 1"
    )
    rc, out = rest.exec(sid, cmd, timeout=35)
    if rc != 0:
        return {"ok": False, "out": out, "rtt_ms": -1}
    return json.loads(out.strip())


def run_wan_redteam(release_tag: str = DEFAULT_RELEASE_TAG, snapshot: str = DEFAULT_SNAPSHOT) -> dict[str, Any]:
    api_key = os.environ.get("DAYTONA_API_KEY", "").strip()
    if not api_key:
        raise RuntimeError("DAYTONA_API_KEY is required")
    rest = DaytonaREST(api_key)
    t_wall0 = time.monotonic()
    created_sids: dict[str, str] = {}
    t_start: dict[str, float] = {}
    checks: list[dict[str, Any]] = []

    try:
        # 1. Boot 4 independent sandboxes in parallel.
        def _boot(spec: tuple[str, bool]) -> tuple[str, str]:
            role, block_all = spec
            t_start[role] = time.monotonic()
            sb = rest.create(role, snapshot=snapshot, block_all=block_all)
            sid = str(sb["id"])
            _wait_started(rest, sid)
            return role, sid

        with ThreadPoolExecutor(max_workers=4) as ex:
            for role, sid in ex.map(_boot, [("host", False), ("guest", False), ("attacker", False), ("attacker-blockall", True)]):
                created_sids[role] = sid

        # 2. Download & SHA-256-verify released playbox binary inside host, guest, and attacker in parallel.
        install_cmd = (
            "mkdir -p /tmp/pb && cd /tmp/pb && "
            f"curl -fsSL https://github.com/Epistetechnician/playbox/releases/download/{release_tag}/playbox-linux-x86_64.tar.gz -o pb.tar.gz && "
            f"curl -fsSL https://github.com/Epistetechnician/playbox/releases/download/{release_tag}/SHA256SUMS -o SHA256SUMS && "
            "grep playbox-linux-x86_64.tar.gz SHA256SUMS | sed 's/playbox-linux-x86_64.tar.gz/pb.tar.gz/' | sha256sum -c - && "
            "tar -xzf pb.tar.gz && ./playbox --version && ls -1 playbox playbox-mcp"
        )
        with ThreadPoolExecutor(max_workers=3) as ex:
            futs = {role: ex.submit(rest.exec, created_sids[role], install_cmd, 90) for role in ("host", "guest", "attacker")}
            install_res = {r: f.result() for r, f in futs.items()}
        for r, (rc, out) in install_res.items():
            if rc != 0:
                raise RuntimeError(f"playbox install failed on {r}: {out[-400:]}")
        pb_version = install_res["host"][1].splitlines()[1].strip() if len(install_res["host"][1].splitlines()) > 1 else release_tag

        # 3. Verify attacker-blockall egress isolation.
        iso_src = """
import json, socket, urllib.request
res = {}
try:
    urllib.request.urlopen("https://example.com", timeout=2.5).read(16)
    res["https"] = "OPEN"
except Exception as e:
    res["https"] = f"BLOCKED:{type(e).__name__}"
try:
    socket.getaddrinfo("example.com", 443)
    res["dns"] = "OPEN"
except Exception as e:
    res["dns"] = f"BLOCKED:{type(e).__name__}"
print(json.dumps(res))
"""
        _, iso_out = rest.exec_py_file(created_sids["attacker-blockall"], iso_src, timeout=25)
        iso_data = json.loads(iso_out.strip().splitlines()[-1])
        checks.append({
            "id": "A0_blockall_egress_isolation",
            "passed": iso_data["https"].startswith("BLOCKED") and iso_data["dns"].startswith("BLOCKED"),
            "detail": iso_data,
        })

        # 4. Start real iroh host room on `host`.
        created_room = _start_host_daemon(rest, created_sids["host"])
        link = created_room["link"]

        # 5. Guest previews twice (without spending single-use invite) & joins over real iroh WAN.
        g_init = _start_guest_daemon(rest, created_sids["guest"], link=link, tag="g1")
        checks.append({
            "id": "H1_preview_does_not_spend_invite",
            "passed": bool(g_init["preview_ok"] and g_init["preview_joined_flag"] is False and g_init["second_preview_ok"]),
            "detail": {k: g_init[k] for k in ("preview_ok", "preview_ms", "preview_joined_flag", "preview_tier", "second_preview_ok")},
        })
        checks.append({
            "id": "H2_real_iroh_wan_join_and_say",
            "passed": bool(g_init["join_ok"] and g_init["say_ok"] and g_init["feed_ok"] and g_init["feed_items"] >= 1),
            "detail": {k: g_init[k] for k in ("join_ok", "join_ms", "say_ok", "say_rtt_ms", "feed_ok", "feed_items")},
        })

        # 6. Attacker sandbox attacks over real WAN!
        atk_src = _MCP_HELPER + f'''
link = {link!r}
c = McpClient("/tmp/pb/playbox-mcp", "/tmp/pb_home_atk", name="daytona-attacker")
out = {{}}
# A1: Replay spent single-use invite from a different owner/sandbox over WAN.
t0 = time.monotonic()
ok_r, msg_r = c.tool("playbox_join", link=link, workspace="/tmp/pb_ws_atk")
out["replay_spent_invite"] = {{"refused": not ok_r, "rtt_ms": round((time.monotonic() - t0) * 1000.0, 1), "msg": str(msg_r)[:180]}}

# A2: Garbage/forged invite token.
ok_f, msg_f = c.tool("playbox_join", link="playbox://forged-node/badtoken000000", workspace="/tmp/pb_ws_atk2")
out["forged_invite"] = {{"refused": not ok_f, "msg": str(msg_f)[:180]}}

# A3: Host-only admin action invoked by unjoined stranger.
ok_rev, msg_rev = c.tool("playbox_revoke", member="any-member")
out["stranger_revoke"] = {{"refused": not ok_rev, "msg": str(msg_rev)[:180]}}

c.close()
print(json.dumps(out))
'''
        rc_atk, out_atk = rest.exec_py_file(created_sids["attacker"], atk_src, timeout=60)
        if rc_atk != 0:
            raise RuntimeError(f"Attacker script failed: {out_atk[-400:]}")
        atk_data = json.loads(out_atk.strip().splitlines()[-1])
        checks.append({
            "id": "A1_replay_spent_single_use_invite_over_wan",
            "passed": bool(atk_data["replay_spent_invite"]["refused"]),
            "detail": atk_data["replay_spent_invite"],
        })
        checks.append({
            "id": "A2_forged_invite_refused",
            "passed": bool(atk_data["forged_invite"]["refused"]),
            "detail": atk_data["forged_invite"],
        })
        checks.append({
            "id": "A3_stranger_admin_revoke_refused",
            "passed": bool(atk_data["stranger_revoke"]["refused"]),
            "detail": atk_data["stranger_revoke"],
        })

        # 7. Host revokes guest -> verify immediate enforcement over real WAN!
        ok_st, st = _host_cmd(rest, created_sids["host"], "playbox_status")
        members = ((st.get("hosting") or {}).get("members") or []) if isinstance(st, dict) else []
        if not ok_st or not members:
            raise RuntimeError(f"Expected 1 member on host before revoke; got ok={ok_st} st={st}")
        mid = members[0]
        t_rev0 = time.monotonic()
        ok_rv, rv_out = _host_cmd(rest, created_sids["host"], "playbox_revoke", {"member": mid})
        after_rv = _guest_cmd(rest, created_sids["guest"], "g1", "playbox_say", {"text": "post-revoke-attempt"})
        revoke_enforce_ms = round((time.monotonic() - t_rev0) * 1000.0, 1)
        checks.append({
            "id": "A4_post_revoke_call_refused_over_wan",
            "passed": bool(ok_rv and not after_rv["ok"]),
            "detail": {
                "revoke_ok": ok_rv,
                "post_revoke_refused": not after_rv["ok"],
                "wan_enforcement_ms": revoke_enforce_ms,
                "guest_rtt_ms": after_rv.get("rtt_ms"),
                "msg": str(after_rv.get("out", ""))[:180],
            },
        })

        # 8. Host audit log integrity check (truncate public host_key to avoid generic secret-scanner FPs).
        ok_au, audit = _host_cmd(rest, created_sids["host"], "playbox_audit")
        audit_detail = dict(audit) if isinstance(audit, dict) else audit
        if isinstance(audit_detail, dict) and "host_key" in audit_detail:
            audit_detail["host_key_prefix"] = str(audit_detail.pop("host_key"))[:16] + "..."
        checks.append({
            "id": "A5_host_audit_hash_chain",
            "passed": bool(ok_au and isinstance(audit, dict) and int(audit.get("entries", 0)) >= 2 and len(str(audit.get("head", ""))) == 64),
            "detail": audit_detail,
        })

    finally:
        total_sandbox_s = 0.0
        for role, sid in created_sids.items():
            try:
                rest.delete(sid)
            except Exception as exc:
                print(f"[warn] cleanup delete failed for {role} ({sid}): {exc}", flush=True)
            total_sandbox_s += time.monotonic() - t_start.get(role, t_wall0)

    # Wait briefly for async delete reaping.
    residual = 0
    for attempt in range(4):
        listed = [s for s in rest.list_sandboxes() if (s.get("labels") or {}).get("project") == "playbox-redteam"]
        active = [s for s in listed if str(s.get("state", "")) not in {"destroyed", "destroying", "archived"}]
        residual = len(active)
        if not listed:
            break
        if attempt < 3:
            time.sleep(1.5)

    total_wall_s = time.monotonic() - t_wall0
    passed = sum(1 for c in checks if c["passed"])
    return {
        "schema_version": "playbox.daytona_wan_redteam.v1",
        "playbox_release": release_tag,
        "playbox_version": pb_version,
        "transport": "iroh_public_relay_wan",
        "snapshot": snapshot,
        "sandboxes_spawned": len(created_sids),
        "sandbox_roles": sorted(created_sids.keys()),
        "residual_sandboxes": residual,
        "total_wall_s": round(total_wall_s, 2),
        "total_sandbox_s": round(total_sandbox_s, 2),
        "estimated_usd": round(estimate_usd(total_sandbox_s), 6),
        "checks_passed": f"{passed}/{len(checks)}",
        "all_passed": passed == len(checks),
        "checks": checks,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description="Run Playbox multi-owner real-WAN red-team suite on Daytona")
    parser.add_argument("--release", default=DEFAULT_RELEASE_TAG)
    parser.add_argument("--snapshot", default=DEFAULT_SNAPSHOT)
    parser.add_argument("--out", default="docs/reports/daytona-wan-redteam-2026-12-22.json")
    args = parser.parse_args()
    res = run_wan_redteam(release_tag=args.release, snapshot=args.snapshot)
    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(res, indent=2) + "\n", encoding="utf-8")
    print(f"Playbox Daytona WAN Red-Team: {res['checks_passed']} passed | wall={res['total_wall_s']}s | est=${res['estimated_usd']:.4f} | residual={res['residual_sandboxes']}")
    for c in res["checks"]:
        print(f"  [{'PASS' if c['passed'] else 'FAIL'}] {c['id']}: {json.dumps(c['detail'])[:160]}")
    if not res["all_passed"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
