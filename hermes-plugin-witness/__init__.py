"""Playbox witness: signed whole-session history and a pause on peer-triggered writes."""
import hashlib
import json
import os
import stat
import subprocess
import time
from pathlib import Path

from .witness import Witness


def _child_env(home):
    """The `playbox` child gets a minimal environment. Hooks run inside Hermes, whose environment holds every
    provider API key, and the child is a separately downloaded binary: it must not inherit them."""
    keep = ("PATH", "HOME", "LANG", "LC_ALL", "TMPDIR")
    env = {k: os.environ[k] for k in keep if k in os.environ}
    env.update({k: v for k, v in os.environ.items() if k.startswith("PLAYBOX_")})
    env["PLAYBOX_HOME"] = home
    return env


_RECORD_OK = {"ok": True}
_ACK_SEEDED = {"seeded": False}


def _stream_prefix_sha256(path: Path, end_offset: int) -> str:
    """Compute SHA-256 over exact bytes [0, end_offset) in bounded chunks."""
    h = hashlib.sha256()
    remaining = end_offset
    with path.open("rb") as fh:
        while remaining > 0:
            chunk = fh.read(min(65536, remaining))
            if not chunk:
                break
            h.update(chunk)
            remaining -= len(chunk)
    return h.hexdigest()


def _tail_digest(path: Path, end_offset: int | None = None) -> tuple[int, str]:
    """Return (file_size, sha256_of_last_nonempty_line_before_end_offset)."""
    if not path.exists():
        return 0, ""
    size = path.stat().st_size
    limit = size if end_offset is None else min(size, end_offset)
    if limit <= 0:
        return size, ""
    with path.open("rb") as fh:
        fh.seek(max(0, limit - 16384))
        lines = [ln for ln in fh.read(min(16384, limit)).splitlines() if ln.strip()]
    tail = lines[-1] if lines else b""
    return size, hashlib.sha256(tail).hexdigest()


def _check_and_advance_ack(home: Path, log_path: Path, *, before_size: int, before_hash: str) -> bool:
    """Anti-RID tamper check: verify the session log never shrank, its prior prefix hash held
    (even when the log grew between calls), and an active ack anchor was not deleted."""
    ack_dir = home / "witness"
    ack_path = ack_dir / "ack.json"
    try:
        if ack_path.exists():
            prev = json.loads(ack_path.read_text(encoding="utf-8"))
            prev_size = int(prev.get("log_bytes", 0))
            prev_hash = str(prev.get("head_sha256", ""))
            prev_prefix = str(prev.get("prefix_sha256", ""))
            if before_size < prev_size:
                return False
            if prev_size > 0:
                _, at_prev_hash = _tail_digest(log_path, end_offset=prev_size)
                if at_prev_hash != prev_hash:
                    return False
                if prev_prefix and _stream_prefix_sha256(log_path, prev_size) != prev_prefix:
                    return False
        elif _ACK_SEEDED.get("seeded") and before_size > 0:
            return False
        after_size, after_hash = _tail_digest(log_path)
        if after_size <= before_size and after_hash == before_hash:
            return False
        after_prefix = _stream_prefix_sha256(log_path, after_size)
        ack_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
        tmp = ack_path.with_suffix(".tmp")
        tmp.write_text(
            json.dumps({
                "log_bytes": after_size,
                "head_sha256": after_hash,
                "prefix_sha256": after_prefix,
                "ts": int(time.time() * 1000),
            }),
            encoding="utf-8",
        )
        os.chmod(tmp, 0o600)
        os.replace(tmp, ack_path)
        _ACK_SEEDED["seeded"] = True
        return True
    except (OSError, ValueError, TypeError):
        return False


def _record(entry):
    """Append one tool call to the hash-chained session log. Returns False on failure or
    log truncation/rewrite; once broken the flag stays down so strict mode keeps write
    tools frozen (anti-RID)."""
    home = Path(os.environ.get("PLAYBOX_HOME") or Path.home() / ".playbox")
    log = Path(os.environ.get("PLAYBOX_LOG") or home / "history" / "hermes-session.log")
    log.parent.mkdir(parents=True, exist_ok=True)
    try:
        before_size, before_hash = _tail_digest(log)
        proc = subprocess.run(["playbox", "record", "--home", str(home), "--kind", "hermes_tool_call", "--log", str(log)],
                              input=json.dumps(entry), text=True, capture_output=True, timeout=5, check=False,
                              env=_child_env(str(home)))
        ok = proc.returncode == 0 and _check_and_advance_ack(
            home, log, before_size=before_size, before_hash=before_hash
        )
    except (OSError, subprocess.SubprocessError):
        ok = False
    if not ok:
        _RECORD_OK["ok"] = False
    return ok


def _event(e):
    """Append a hold or release to <home>/witness/holds.jsonl so the Playbox cockpit can show it. Tool name,
    origin label and session id only: no arguments, no peer text. Best effort, never raises."""
    try:
        home = Path(os.environ.get("PLAYBOX_HOME") or Path.home() / ".playbox")
        d = home / "witness"
        d.mkdir(parents=True, exist_ok=True, mode=0o700)
        with open(d / "holds.jsonl", "a") as f:
            f.write(json.dumps({"ts": int(time.time() * 1000), **e}) + "\n")
    except OSError:
        pass


def _take_decision(session_id):
    """Consume a single-use owner decision (`release` or `deny`) written by Playbox for `session_id`."""
    if not session_id:
        return None
    try:
        home = Path(os.environ.get("PLAYBOX_HOME") or Path.home() / ".playbox")
        p = home / "witness" / "decisions" / f"{hashlib.sha256(str(session_id).encode()).hexdigest()}.json"
        st = os.lstat(p)
        if not stat.S_ISREG(st.st_mode):
            return None
        if hasattr(os, "getuid") and ((st.st_mode & 0o777) != 0o600 or st.st_uid != os.getuid()):
            return None
        raw = p.read_text(encoding="utf-8")
        p.unlink(missing_ok=True)
        data = json.loads(raw)
        if isinstance(data, dict) and data.get("session") == session_id and data.get("decision") in ("release", "deny"):
            return data["decision"]
    except (OSError, ValueError):
        pass
    return None


def register(ctx):
    w = Witness(_record, _event, _take_decision, record_health=lambda: _RECORD_OK["ok"])
    aliases = {}          # session_id -> conversation_id so hooks omitting conversation_id share state

    def key(kw):
        # Context compression rotates session_id; conversation_id survives it. Hermes 0.22.5 passes it to some
        # hooks and not others, so bind session_id to conversation_id whenever both are seen.
        cid, sid = kw.get("conversation_id"), kw.get("session_id")
        if cid and sid:
            aliases[sid] = cid
            if sid != cid:
                if sid in w.in_room:
                    w.in_room.add(cid)
                if sid in w.tainted and cid not in w.tainted:
                    w.tainted[cid] = w.tainted.pop(sid)
                if sid in w.denied:
                    w.denied.discard(sid)
                    w.denied.add(cid)
                if sid in w.local_read:
                    w.local_read.discard(sid)
                    w.local_read.add(cid)
        return cid or aliases.get(sid) or sid

    def pre_llm_call(**kw):
        w.new_turn(key(kw))

    def trace(phase, kw):
        # Hermes scrubs the plugin host's environment, so debugging is switched on by creating this file.
        flag = Path.home() / ".playbox" / "witness.debug"
        if flag.exists():
            with open(flag, "a") as f:
                a = kw.get("args")
                f.write(f"{phase} {kw.get('tool_name')} args={list(a) if isinstance(a, dict) else type(a).__name__}\n")

    def pre_tool_call(**kw):
        trace("pre", kw)
        k = key(kw)
        try:
            return w.before_tool(k, kw.get("tool_name"), kw.get("args"))
        except Exception:
            # Fail closed while a room's text is in context; hooks are otherwise fail-open.
            if w.tainted.get(k) or k in w.denied or k in w.in_room:
                return {"action": "block", "message": "Playbox witness could not check this call; ask the user."}
            return None

    def post_tool_call(**kw):
        trace("post", kw)
        k = key(kw)
        w.after_tool(k, kw.get("tool_name"), kw.get("args"), kw.get("result"),
                     kw.get("status"), kw.get("duration_ms"))

    ctx.register_hook("pre_llm_call", pre_llm_call)
    ctx.register_hook("pre_tool_call", pre_tool_call)
    ctx.register_hook("post_tool_call", post_tool_call)
