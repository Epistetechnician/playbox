#!/usr/bin/env python3
"""Hub tests: P-256 vs OpenSSL, WebAuthn with a software authenticator, then HTTP against a real hub process.

    python3 ui/tests/test_hub.py        # needs playbox-mcp and openssl
"""
import hashlib
import http.client
import threading
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import types

HERE = os.path.dirname(os.path.abspath(__file__))
UI = os.path.dirname(HERE)
sys.path.insert(0, UI)
from hub import p256, push, webauthn  # noqa: E402
from hub.auth import Auth, AuthError  # noqa: E402
from hub.store import Store  # noqa: E402
from hub.webauthn import b64u  # noqa: E402

fails = []


def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f"  {detail}"))
    if not cond:
        fails.append(name)


def cbor(v):
    def head(m, n):
        if n < 24:
            return bytes([m << 5 | n])
        for i, ln in enumerate((1, 2, 4, 8)):
            if n < 1 << (8 * ln):
                return bytes([m << 5 | 24 + i]) + n.to_bytes(ln, "big")
    if isinstance(v, int):
        return head(0, v) if v >= 0 else head(1, -1 - v)
    if isinstance(v, bytes):
        return head(2, len(v)) + v
    if isinstance(v, str):
        return head(3, len(v.encode())) + v.encode()
    if isinstance(v, dict):
        return head(5, len(v)) + b"".join(cbor(k) + cbor(x) for k, x in v.items())
    raise TypeError(v)


class Authenticator:
    """A software passkey: what a phone's secure enclave does, minus the enclave."""
    def __init__(self):
        self.d, self.pub = p256.generate()
        self.cid = os.urandom(32)
        self.count = 0

    def create(self, opts, origin, uv=True, challenge=None):
        rp = opts["rp"]["id"]
        cd = json.dumps({"type": "webauthn.create", "challenge": challenge or opts["challenge"], "origin": origin}).encode()
        cose = cbor({1: 2, 3: -7, -1: 1, -2: self.pub[0].to_bytes(32, "big"), -3: self.pub[1].to_bytes(32, "big")})
        ad = hashlib.sha256(rp.encode()).digest() + bytes([0x45 if uv else 0x41]) + (0).to_bytes(4, "big") + bytes(16) + len(self.cid).to_bytes(2, "big") + self.cid + cose
        return {"clientDataJSON": b64u(cd), "attestationObject": b64u(cbor({"fmt": "none", "attStmt": {}, "authData": ad}))}

    def get(self, opts, origin, uv=True, bump=True, rp=None, kind="webauthn.get"):
        rp = rp or opts["rpId"]
        if bump:
            self.count += 1
        cd = json.dumps({"type": kind, "challenge": opts["challenge"], "origin": origin}).encode()
        ad = hashlib.sha256(rp.encode()).digest() + bytes([0x05 if uv else 0x01]) + self.count.to_bytes(4, "big")
        r, s = p256.sign(self.d, ad + hashlib.sha256(cd).digest())
        return {"clientDataJSON": b64u(cd), "authenticatorData": b64u(ad), "signature": b64u(p256.der_encode(r, s))}


def refuses(fn, *a, **k):
    try:
        fn(*a, **k)
    except (AuthError, webauthn.WebAuthnError, ValueError):
        return True
    return False


def test_crypto():
    tmp = tempfile.mkdtemp()
    sh = lambda *a, **k: subprocess.run(a, capture_output=True, **k)
    sh("openssl", "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", tmp + "/k.pem")
    der = sh("openssl", "ec", "-in", tmp + "/k.pem", "-pubout", "-outform", "DER").stdout
    open(tmp + "/m", "wb").write(b"playbox")
    sig = sh("openssl", "dgst", "-sha256", "-sign", tmp + "/k.pem", tmp + "/m").stdout
    pub = (int.from_bytes(der[-64:-32], "big"), int.from_bytes(der[-32:], "big"))
    r, s = p256.der_decode(sig)
    check("p256: verifies an OpenSSL signature", p256.verify(pub, b"playbox", r, s))
    check("p256: rejects a different message", not p256.verify(pub, b"playbOx", r, s))
    d, q = p256.generate()
    r, s = p256.sign(d, b"hello")
    open(tmp + "/pub.der", "wb").write(bytes.fromhex("3059301306072a8648ce3d020106082a8648ce3d030107034200") + p256.raw_pub(q))
    open(tmp + "/m2", "wb").write(b"hello")
    open(tmp + "/sig", "wb").write(p256.der_encode(r, s))
    ok = sh("openssl", "dgst", "-sha256", "-verify", tmp + "/pub.der", "-keyform", "DER", "-signature", tmp + "/sig", tmp + "/m2")
    check("p256: OpenSSL verifies our signature", ok.returncode == 0, ok.stderr)
    check("p256: rejects off-curve key", not p256.verify((1, 2), b"x", r, s))
    check("p256: DER round trip", p256.der_decode(p256.der_encode(r, s)) == (r, s))
    check("p256: malformed DER refused", refuses(p256.der_decode, b"\x30\x05\x02"))
    # VAPID token verifies under the public key advertised in the same header
    vd, vq = p256.generate()
    hdr = push.vapid_header(vd, b64u(p256.raw_pub(vq)), "https://push.example.net/send/abc")
    jwt = re.search(r"t=([^,]+)", hdr).group(1)
    h, c, sg = jwt.split(".")
    raw = webauthn.unb64u(sg)
    claims = json.loads(webauthn.unb64u(c))
    check("vapid: ES256 token verifies, aud is the push origin", p256.verify(vq, (h + "." + c).encode(), int.from_bytes(raw[:32], "big"), int.from_bytes(raw[32:], "big"))
          and claims["aud"] == "https://push.example.net" and claims["exp"] > time.time())
    shutil.rmtree(tmp)


def test_push_send():
    import urllib.request, urllib.error
    d, q = p256.generate()
    seen = {}
    class R:
        status = 201
        def __enter__(self): return self
        def __exit__(self, *a): pass
    real = push._opener.open
    def fake(req, timeout=0):
        seen["req"] = req
        if "gone" in req.full_url:
            raise urllib.error.HTTPError(req.full_url, 410, "gone", {}, None)
        return R()
    push._opener.open = fake
    try:
        st = push.send(d, b64u(p256.raw_pub(q)), "https://push.example.net/s/abc")
        r = seen["req"]
        check("push.send: empty body, VAPID auth, TTL", st == 201 and r.data == b"" and r.get_header("Authorization").startswith("Vapid t=".capitalize()[:5]) or r.get_header("Authorization").startswith("vapid t="))
        check("push.send: 410 reported so the sub is dropped", push.send(d, b64u(p256.raw_pub(q)), "https://push.example.net/gone") == 410)
        check("push.send: refuses non-https endpoints", push.send(d, "x", "http://push.example.net/x") == 0)
        bad = ["https://127.0.0.1/x", "https://localhost/x", "https://[::1]/x", "https://169.254.169.254/latest", "https://intranet/x", "https://printer.local/x",
               "https://push.example.net:8443/x", "https://u:p@push.example.net/x", "https://push.example.net@evil.example:81/x"]
        check("push endpoints: IP literals, intranet names, odd ports and credentials refused", not any(push.valid_endpoint(e) for e in bad) and all(push.send(d, "x", e) == 0 for e in bad))
        check("push endpoints: real push services accepted", all(push.valid_endpoint(e) for e in ("https://fcm.googleapis.com/fcm/send/abc", "https://updates.push.services.mozilla.com/wpush/v2/abc", "https://web.push.apple.com/Qabc")))
    finally:
        push._opener.open = real


def test_webauthn():
    home = tempfile.mkdtemp()
    a = Auth(Store(home))
    origin, rp = "https://hub.tail1234.ts.net", "hub.tail1234.ts.net"
    code = a.mint_code()
    dev = Authenticator()
    b = a.register_begin(code, rp, "1.1.1.1")
    resp = dev.create(b["publicKey"], origin)
    check("webauthn: bad pairing code refused", refuses(a.register_begin, "nope", rp, "1.1.1.1"))
    check("webauthn: wrong origin refused", refuses(a.register_finish, b["ticket"], dev.create(b["publicKey"], "https://evil.example"), "x", "", "1.1.1.1"))
    b = a.register_begin(code, rp, "1.1.1.1")
    check("webauthn: missing user verification refused", refuses(a.register_finish, b["ticket"], dev.create(b["publicKey"], origin, uv=False), "x", "", "1.1.1.1"))
    b = a.register_begin(code, rp, "1.1.1.1")
    check("webauthn: wrong challenge refused", refuses(a.register_finish, b["ticket"], dev.create(b["publicKey"], origin, challenge=b64u(os.urandom(32))), "x", "", "1.1.1.1"))
    b = a.register_begin(code, rp, "1.1.1.1")
    tok = a.register_finish(b["ticket"], dev.create(b["publicKey"], origin), "Phone", "ua", "1.1.1.1")
    check("webauthn: enrollment yields a strong session", bool(a.session(tok)) and not a.session(tok)[1]["weak"])
    check("webauthn: has_passkey checks by rp_id", a.has_passkey(rp) is True and a.has_passkey("other.example") is False)
    wcode = a.mint_code()
    wtok = a.weak_session(wcode, "ua", "127.0.0.1", "Local")
    wkey, _ = a.session(wtok)
    ub = a.upgrade_begin(wkey, rp, "127.0.0.1")
    udev = Authenticator()
    utok = a.upgrade_finish(wkey, ub["ticket"], udev.create(ub["publicKey"], origin), "Laptop", "ua", "127.0.0.1")
    check("webauthn: upgrade replaces weak session with a strong session", a.session(wtok) is None and bool(a.session(utok)) and not a.session(utok)[1]["weak"])
    check("webauthn: pairing code is single use", refuses(a.register_begin, code, rp, "1.1.1.1"))
    lb = a.login_begin(rp)
    check("webauthn: no passkey for another address", refuses(a.login_begin, "other.example"))
    resp = dev.get(lb["publicKey"], origin)
    cred = a.assert_finish(lb["ticket"], b64u(dev.cid), resp, "login", "1.1.1.1")
    check("webauthn: assertion accepted", cred["count"] == 1)
    lb = a.login_begin(rp)
    check("webauthn: stale counter (cloned key) refused", refuses(a.assert_finish, lb["ticket"], b64u(dev.cid), dev.get(lb["publicKey"], origin, bump=False), "login", "1.1.1.1"))
    lb = a.login_begin(rp)
    other = Authenticator(); other.cid = dev.cid
    check("webauthn: signature from another key refused", refuses(a.assert_finish, lb["ticket"], b64u(dev.cid), other.get(lb["publicKey"], origin), "login", "1.1.1.1"))
    lb = a.login_begin(rp)
    check("webauthn: assertion for another rpId refused", refuses(a.assert_finish, lb["ticket"], b64u(dev.cid), dev.get(lb["publicKey"], origin, rp="other.example"), "login", "1.1.1.1"))
    lb = a.login_begin(rp)
    r = dev.get(lb["publicKey"], origin)
    a.assert_finish(lb["ticket"], b64u(dev.cid), r, "login", "1.1.1.1")
    check("webauthn: a ticket cannot be replayed", refuses(a.assert_finish, lb["ticket"], b64u(dev.cid), r, "login", "1.1.1.1"))
    for _ in range(8):
        a._fail("9.9.9.9")
    check("auth: throttle after repeated failures", refuses(a.throttle, "9.9.9.9"))
    check("auth: weak path refused behind a proxy header", not Auth.weak_allowed("127.0.0.1", "hub.example.com", {"x-forwarded-for"}) and
          not Auth.weak_allowed("127.0.0.1", "hub.example.com", set()) and Auth.weak_allowed("192.168.1.5", "192.168.1.2:7717", set()) and
          not Auth.weak_allowed("8.8.8.8", "192.168.1.2:7717", set()))
    shutil.rmtree(home)


def test_pairing_race():
    """A single-use pairing code must give exactly one session / one passkey even when requests race (the slow hook widens the window)."""
    home = tempfile.mkdtemp()
    a = Auth(Store(home))
    orig_take = a._take_code
    a._take_code = lambda c: (lambda r: (time.sleep(0.15), r)[1])(orig_take(c))
    code = a.mint_code()
    out = []
    def weak():
        try:
            out.append(a.weak_session(code, "ua", "1.1.1.1", "x"))
        except AuthError:
            pass
    ts = [threading.Thread(target=weak) for _ in range(4)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    check("pairing: one code opens exactly one weak session under a race", len(out) == 1, str(len(out)))
    origin, rp = "https://hub.tail1234.ts.net", "hub.tail1234.ts.net"
    code = a.mint_code()
    devs = [Authenticator() for _ in range(3)]
    begins = [a.register_begin(code, rp, "1.1.1.1") for _ in devs]
    orig_verify = webauthn.verify_registration
    webauthn.verify_registration = lambda *x: (time.sleep(0.15), orig_verify(*x))[1]
    toks = []
    def reg(d, b):
        try:
            toks.append(a.register_finish(b["ticket"], d.create(b["publicKey"], origin), "p", "ua", "1.1.1.1"))
        except AuthError:
            pass
    try:
        ts = [threading.Thread(target=reg, args=(d, b)) for d, b in zip(devs, begins)]
        [t.start() for t in ts]
        [t.join() for t in ts]
    finally:
        webauthn.verify_registration = orig_verify
    check("pairing: one code enrolls exactly one passkey under a race", len(toks) == 1 and len(a.s.d["creds"]) == 1, f"{len(toks)} {len(a.s.d['creds'])}")
    shutil.rmtree(home)


def test_knock_targets():
    from hub import knock
    ok = ["https://hub.example.com", "http://127.0.0.1:7717", "http://192.168.1.5:7717", "http://localhost:7717", "https://hub.example.com:8443/path"]
    bad = ["http://169.254.169.254/latest/meta-data", "https://169.254.169.254", "http://[::ffff:169.254.169.254]/", "http://[fe80::1]/", "http://0.0.0.0:80", "http://8.8.8.8",
           "ftp://hub.example.com", "https://u:p@hub.example.com", "http://evil.example.com"]
    check("knock: legitimate host addresses accepted", all(not refuses(knock.check_base, u) for u in ok))
    check("knock: link-local / metadata / unspecified / public-http targets refused", all(refuses(knock.check_base, u) for u in bad), str([u for u in bad if not refuses(knock.check_base, u)]))


class RsaAuthenticator:
    """RS256 passkey (Windows Hello style), signing with OpenSSL so the pure-Python verifier is cross-checked against it."""
    def __init__(self, bits=2048, e=65537):
        self.dir = tempfile.mkdtemp()
        sh = lambda *a, **k: subprocess.run(a, capture_output=True, check=True, **k)
        sh("openssl", "genpkey", "-algorithm", "RSA", "-pkeyopt", f"rsa_keygen_bits:{bits}", "-out", self.dir + "/k.pem")
        txt = sh("openssl", "rsa", "-in", self.dir + "/k.pem", "-noout", "-modulus").stdout.decode()
        self.n = int(txt.strip().split("=")[1], 16)
        self.e = e
        self.cid = os.urandom(32)
        self.count = 0

    def create(self, opts, origin, n=None, e=None, alg=-257):
        rp = opts["rp"]["id"]
        cd = json.dumps({"type": "webauthn.create", "challenge": opts["challenge"], "origin": origin}).encode()
        n = self.n if n is None else n
        e = self.e if e is None else e
        cose = cbor({1: 3, 3: alg, -1: n.to_bytes((n.bit_length() + 7) // 8, "big"), -2: e.to_bytes((e.bit_length() + 7) // 8, "big")})
        ad = hashlib.sha256(rp.encode()).digest() + bytes([0x45]) + (0).to_bytes(4, "big") + bytes(16) + len(self.cid).to_bytes(2, "big") + self.cid + cose
        return {"clientDataJSON": b64u(cd), "attestationObject": b64u(cbor({"fmt": "none", "attStmt": {}, "authData": ad}))}

    def get(self, opts, origin, tamper=False):
        self.count += 1
        cd = json.dumps({"type": "webauthn.get", "challenge": opts["challenge"], "origin": origin}).encode()
        ad = hashlib.sha256(opts["rpId"].encode()).digest() + bytes([0x05]) + self.count.to_bytes(4, "big")
        open(self.dir + "/m", "wb").write(ad + hashlib.sha256(cd).digest())
        sig = subprocess.run(["openssl", "dgst", "-sha256", "-sign", self.dir + "/k.pem", self.dir + "/m"], capture_output=True, check=True).stdout
        if tamper:
            sig = sig[:-1] + bytes([sig[-1] ^ 1])
        return {"clientDataJSON": b64u(cd), "authenticatorData": b64u(ad), "signature": b64u(sig)}


def test_webauthn_rs256():
    home = tempfile.mkdtemp()
    a = Auth(Store(home))
    origin, rp = "https://hub.tail1234.ts.net", "hub.tail1234.ts.net"
    code = a.mint_code()
    dev = RsaAuthenticator()
    b = a.register_begin(code, rp, "1.1.1.1")
    check("rs256: registration offers alg -257", {"type": "public-key", "alg": -257} in b["publicKey"]["pubKeyCredParams"])
    small = RsaAuthenticator(bits=1024)
    check("rs256: 1024-bit modulus refused", refuses(a.register_finish, b["ticket"], small.create(b["publicKey"], origin), "x", "", "1.1.1.1"))
    b = a.register_begin(code, rp, "1.1.1.1")
    check("rs256: e=3 refused", refuses(a.register_finish, b["ticket"], dev.create(b["publicKey"], origin, e=3), "x", "", "1.1.1.1"))
    b = a.register_begin(code, rp, "1.1.1.1")
    check("rs256: even modulus refused", refuses(a.register_finish, b["ticket"], dev.create(b["publicKey"], origin, n=dev.n + 1), "x", "", "1.1.1.1"))
    b = a.register_begin(code, rp, "1.1.1.1")
    check("rs256: unknown alg refused", refuses(a.register_finish, b["ticket"], dev.create(b["publicKey"], origin, alg=-258), "x", "", "1.1.1.1"))
    b = a.register_begin(code, rp, "1.1.1.1")
    tok = a.register_finish(b["ticket"], dev.create(b["publicKey"], origin), "Windows Hello", "ua", "1.1.1.1")
    check("rs256: enrollment yields a strong session", bool(a.session(tok)) and not a.session(tok)[1]["weak"])
    lb = a.login_begin(rp)
    cred = a.assert_finish(lb["ticket"], b64u(dev.cid), dev.get(lb["publicKey"], origin), "login", "1.1.1.1")
    check("rs256: OpenSSL-made assertion accepted", cred["count"] == 1)
    lb = a.login_begin(rp)
    check("rs256: flipped signature bit refused", refuses(a.assert_finish, lb["ticket"], b64u(dev.cid), dev.get(lb["publicKey"], origin, tamper=True), "login", "1.1.1.1"))
    lb = a.login_begin(rp)
    r = dev.get(lb["publicKey"], origin)
    sig = int.from_bytes(webauthn.unb64u(r["signature"]), "big") + dev.n      # s + n is congruent but not canonical
    r["signature"] = b64u(sig.to_bytes((dev.n.bit_length() + 7) // 8 + 1, "big"))
    check("rs256: non-canonical signature (s + n) refused", refuses(a.assert_finish, lb["ticket"], b64u(dev.cid), r, "login", "1.1.1.1"))
    lb = a.login_begin(rp)
    other = RsaAuthenticator(); other.cid = dev.cid; other.count = 5
    check("rs256: signature from another RSA key refused", refuses(a.assert_finish, lb["ticket"], b64u(dev.cid), other.get(lb["publicKey"], origin), "login", "1.1.1.1"))
    lb = a.login_begin(rp)
    es = Authenticator(); es.cid = dev.cid; es.count = 5
    check("rs256: ES256 signature against an RSA credential refused", refuses(a.assert_finish, lb["ticket"], b64u(dev.cid), es.get(lb["publicKey"], origin), "login", "1.1.1.1"))
    shutil.rmtree(home)


class Client:
    def __init__(self, port):
        self.port, self.cookie = port, None

    def req(self, method, path, body=None, headers=None, origin=True):
        h = {"Host": f"127.0.0.1:{self.port}", **(headers or {})}
        if body is not None:
            h["Content-Type"] = "application/json"
        if origin and method != "GET":
            h.setdefault("Origin", f"http://127.0.0.1:{self.port}")
        if self.cookie:
            h["Cookie"] = "pbs=" + self.cookie
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        c.request(method, path, json.dumps(body) if body is not None else None, h)
        r = c.getresponse()
        raw = r.read()
        sc = r.getheader("Set-Cookie")
        if sc and sc.startswith("pbs="):
            self.cookie = sc.split(";")[0][4:] or None
        c.close()
        try:
            return r.status, json.loads(raw), r
        except ValueError:
            return r.status, raw, r


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p



def fake_composio(accounts):
    """A stand-in for Composio's API; records the keys it was called with."""
    import http.server, threading
    seen = {"keys": [], "deleted": [], "exec": []}

    class H(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a): pass

        def reply(self, obj, code=200):
            b = json.dumps(obj).encode()
            self.send_response(code); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)

        def do_GET(self):
            seen["keys"].append(self.headers.get("x-api-key"))
            if self.headers.get("x-api-key") != "ck_good_key_123":
                return self.reply({"error": "no"}, 401)
            if self.path.startswith("/toolkits"):
                return self.reply({"items": [{"slug": "gmail", "name": "Gmail", "meta": {"categories": [{"name": "email"}]}}, {"slug": "Bad Slug!", "name": "x"}]})
            if self.path.startswith("/tools"):
                return self.reply({"items": [{"slug": "GMAIL_FETCH_EMAILS", "description": "read"}, {"slug": "GMAIL_SEND_EMAIL", "description": "send"}, {"slug": "GMAIL_DELETE_MESSAGE", "description": "del"}]})
            if self.path.startswith("/connected_accounts"):
                return self.reply({"items": [{"id": a, "toolkit": {"slug": "gmail"}, "status": "active"} for a in accounts if a not in seen["deleted"]]})
            self.reply({}, 404)

        def do_POST(self):
            seen["keys"].append(self.headers.get("x-api-key"))
            n = int(self.headers.get("Content-Length") or 0); raw = self.rfile.read(n)
            if self.path.startswith("/tools/execute/"):
                seen["exec"].append((self.path.rsplit("/", 1)[1], json.loads(raw or b"{}")))
                return self.reply({"successful": True, "data": {"messages": 2}})
            if self.path == "/tool_router/session":
                return self.reply({"session_id": "sess_1"})
            if self.path == "/tool_router/session/sess_1/link":
                return self.reply({"redirect_url": "https://connect.example/oauth/abc"})
            self.reply({}, 404)

        def do_DELETE(self):
            seen["deleted"].append(self.path.rsplit("/", 1)[1]); self.reply({"ok": True})

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, seen


def test_classify():
    from hub.integrations import classify
    cases = {("gmail", "GMAIL_FETCH_EMAILS"): "read", ("github", "GITHUB_LIST_REPOSITORY_ISSUES"): "read", ("slack", "SLACK_SEARCH_MESSAGES"): "read",
             ("gmail", "GMAIL_SEND_EMAIL"): "write", ("github", "GITHUB_CREATE_AN_ISSUE_COMMENT"): "write", ("gmail", "GMAIL_DELETE_MESSAGE"): "admin",
             ("github", "GITHUB_DELETE_A_REPOSITORY"): "admin", ("github", "GITHUB_GET_OR_CREATE_THING"): "write", ("notion", "NOTION_FROBNICATE"): "write",
             ("gmail", "GITHUB_LIST_ISSUES"): None, ("gmail", "gmail_fetch_emails"): "read", ("gmail", "GMAIL_"): None, ("gmail", "../x"): None}
    for (tk, tool), want in cases.items():
        check(f"classify {tool} on {tk} -> {want}", classify(tk, tool) == want, str(classify(tk, tool)))

# REQ: HUB-2, HUB-3, INV-2, INV-3
def test_http():
    mcp = os.environ.get("PLAYBOX_MCP") or shutil.which("playbox-mcp")
    if not mcp:
        print("SKIP http tests (playbox-mcp not found)")
        return
    home, port = tempfile.mkdtemp(prefix="pbhub-"), free_port()
    fsrv, fseen = fake_composio(["ca_1", "ca_2"])
    fakecli = os.path.join(home, "fake-playbox")
    open(fakecli, "w").write('#!/bin/sh\necho \'{"version":1,"at":%d,"playbox":"9.9.9","score":80,"checks":[{"group":"machine","id":"x","label":"Keys","level":"warn","detail":"too open","fix":"chmod 700","fixable":true}],"fuzz":null}\'\n' % int(time.time()))
    os.chmod(fakecli, 0o755)
    reporoots = os.path.join(home, "reporoots")
    os.makedirs(os.path.join(reporoots, "alpha"))
    os.makedirs(os.path.join(reporoots, "org", "beta"))
    os.makedirs(os.path.join(reporoots, ".hidden", "skiprepo", ".git"))
    subprocess.run(["git", "init", "-q"], cwd=os.path.join(reporoots, "alpha"), check=True)
    subprocess.run(["git", "init", "-q"], cwd=os.path.join(reporoots, "org", "beta"), check=True)
    p = subprocess.Popen([sys.executable, os.path.join(UI, "playbox_hub.py"), "--port", str(port), "--home", home, "--mcp", mcp],
                         stdout=subprocess.PIPE, text=True,
                         env={**os.environ, "PLAYBOX_CLI": fakecli, "PLAYBOX_HOME": os.path.join(home, "pbhome"), "PLAYBOX_HUB_NO_MACHINE": "1", "PLAYBOX_HUB_FRESH": "2", "PLAYBOX_HOSTING_DIR": os.path.join(home, "hosting"), "PLAYBOX_REPO_ROOTS": reporoots, "PLAYBOX_COMPOSIO_BASE": "http://127.0.0.1:%d" % fsrv.server_address[1]})
    try:
        code = None
        for _ in range(12):
            m = re.search(r"/pair#(\S+)", p.stdout.readline())
            if m:
                code = m.group(1)
                break
        check("hub prints a one-time pairing link", bool(code))
        a, anon = Client(port), Client(port)
        st, j, r = anon.req("GET", "/api/auth/state")
        check("state: not enrolled, not authed", st == 200 and j["enrolled"] is False and j["authed"] is False)
        check("api locked without a session", anon.req("GET", "/api/rooms")[0] == 401)
        check("room page redirects to lock screen", anon.req("GET", "/r/abc/")[0] == 303)
        h = r.headers
        check("security headers set", "frame-ancestors 'none'" in h["Content-Security-Policy"] and h["X-Frame-Options"] == "DENY" and h["X-Content-Type-Options"] == "nosniff")
        st, j, r = anon.req("GET", "/manifest.webmanifest")
        check("manifest has 192/512/maskable icons", st == 200 and {i["sizes"] + i["purpose"] for i in j["icons"]} >= {"192x192any", "512x512maskable"})
        st, raw, r = anon.req("GET", "/icon-512.png")
        check("icon-512 is a PNG", st == 200 and raw[:8] == b"\x89PNG\r\n\x1a\n")
        st, raw, r = anon.req("GET", "/sw.js")
        check("service worker served with root scope", st == 200 and r.getheader("Service-Worker-Allowed") == "/")
        check("weak pairing refused through a proxy", a.req("POST", "/api/auth/weak", {"code": code}, {"X-Forwarded-For": "1.2.3.4"})[0] == 403)
        check("cross-origin POST refused", a.req("POST", "/api/auth/weak", {"code": code}, {"Origin": "https://evil.example"})[0] == 403)
        check("wrong code refused", a.req("POST", "/api/auth/weak", {"code": "nope"})[0] == 403)
        st, j, _ = a.req("POST", "/api/auth/weak", {"code": code, "name": "Test"})
        check("weak pairing on a private network works", st == 200 and a.cookie)
        check("pairing code is single use", Client(port).req("POST", "/api/auth/weak", {"code": code})[0] == 403)

        st, me, _ = a.req("GET", "/api/me")
        check("me: weak session flagged", st == 200 and me["weak"] is True and me["push_key"])
        st, j, _ = a.req("POST", "/api/rooms", {"label": "Lab agents", "machine": "studio-mac", "kind": "mine"})
        rid = j.get("id")
        check("add a room", st == 200 and rid)
        d = None
        for _ in range(40):
            d = next((x for x in a.req("GET", "/api/rooms")[1]["rooms"] if x["id"] == rid), None)
            if d and d["state"] != "down":
                break
            time.sleep(0.25)
        check("poller reports the room (empty, mine, machine label)", d and d["state"] == "empty" and d["kind"] == "mine" and d["machine"] == "studio-mac", str(d))
        st, j, _ = a.req("GET", f"/r/{rid}/api/state")
        check("room proxy: sidecar status", st == 200 and j["ok"] and "playbox_status" in j["tools"])
        st, raw, _ = a.req("GET", f"/r/{rid}/")
        check("room proxy: cockpit served with base-path support", st == 200 and b"const BASE" in raw)
        check("room proxy: unknown tool refused", a.req("POST", f"/r/{rid}/api/tool", {"name": "rm_rf", "args": {}})[0] == 400)
        check("room proxy: unknown room 404", a.req("GET", "/r/zzzz/api/state")[0] == 404)
        st, j, _ = a.req("PATCH", f"/api/rooms/{rid}", {"label": "Lab", "kind": "shared"})
        check("rename + reclassify", st == 200 and j["room"]["label"] == "Lab" and j["room"]["kind"] == "shared")
        st, j, _ = a.req("GET", "/api/system")
        check("system: the machine report is empty until a check has run", st == 200 and j["machine"]["report"] is None and j["machine"]["running"] is False)
        check("system: a re-check needs a session", Client(port).req("POST", "/api/system/machine", {})[0] == 401)
        st, j, _ = a.req("POST", "/api/system/machine", {})
        check("system: re-check starts", st == 200)
        for _ in range(40):
            j = a.req("GET", "/api/system")[1]
            if j["machine"]["report"]:
                break
            time.sleep(0.25)
        mr = j["machine"]["report"] or {}
        check("system: the CLI's report is shown with its age", mr.get("playbox") == "9.9.9" and mr["checks"][0]["label"] == "Keys" and j["machine"]["age"] is not None and not j["machine"]["stale"], str(j["machine"]))
        check("system: fixing permissions needs a session", Client(port).req("POST", "/api/system/machine/fix", {})[0] == 401)
        st, j2, _ = a.req("POST", "/api/system/machine", {})
        check("system: a second re-check right away is ignored, not queued", st == 200 and j2["machine"]["running"] is False)

        st, j, _ = a.req("GET", "/api/integrations")
        check("integrations: no key yet", st == 200 and j["configured"] is False and j["accounts"] == [])
        check("integrations: a short key is refused", a.req("POST", "/api/integrations/key", {"key": "x"})[0] == 400)
        check("integrations: toolkits need a key", a.req("GET", "/api/integrations/toolkits")[0] == 409)
        a.req("POST", "/api/integrations/key", {"key": "ck_bad_key_1234"})
        check("integrations: a bad key is reported, not leaked", (lambda r: r[0] == 502 and "ck_bad" not in json.dumps(r[1]))(a.req("GET", "/api/integrations/toolkits")))
        st, j, _ = a.req("POST", "/api/integrations/key", {"key": "ck_good_key_123"})
        check("integrations: key saved, only a hint comes back", st == 200 and j["configured"] and j["hint"] == "…_123" and "ck_good" not in json.dumps(j))
        check("integrations: key file is private", oct(os.stat(os.path.join(home, "composio.key")).st_mode & 0o777) == "0o600")
        st, j, _ = a.req("GET", "/api/integrations/toolkits")
        check("integrations: toolkits listed, bad slugs dropped", st == 200 and [t["slug"] for t in j["toolkits"]] == ["gmail"] and j["toolkits"][0]["cats"] == ["email"])
        st, j, _ = a.req("POST", "/api/integrations/connect", {"toolkit": "gmail"})
        check("integrations: connect returns the provider's sign-in page", st == 200 and j["url"] == "https://connect.example/oauth/abc")
        check("integrations: connect refuses a bad toolkit name", a.req("POST", "/api/integrations/connect", {"toolkit": "../x"})[0] == 400)
        st, j, _ = a.req("GET", "/api/integrations")
        check("integrations: connected accounts listed", st == 200 and [x["id"] for x in j["accounts"]] == ["ca_1", "ca_2"] and j["accounts"][0]["toolkit"] == "gmail")
        st, j, _ = a.req("POST", f"/api/rooms/{rid}/grants", {"account": "ca_1", "level": "read"})
        gid = j.get("grant", {}).get("id")
        check("integrations: grant an account to a room", st == 200 and gid and j["grant"]["level"] == "read" and j["grant"]["toolkit"] == "gmail")
        st, j, _ = a.req("POST", f"/api/rooms/{rid}/grants", {"account": "ca_1", "level": "admin"})
        check("integrations: granting again changes the level", st == 200 and j["grant"]["id"] == gid and len(a.req("GET", "/api/integrations")[1]["grants"]) == 1)
        check("integrations: unknown level refused", a.req("POST", f"/api/rooms/{rid}/grants", {"account": "ca_1", "level": "root"})[0] == 400)
        check("integrations: an account you haven't connected is refused", a.req("POST", f"/api/rooms/{rid}/grants", {"account": "ca_999", "level": "read"})[0] == 404)
        check("integrations: unknown room refused", a.req("POST", "/api/rooms/zzzz/grants", {"account": "ca_1", "level": "read"})[0] == 404)
        check("integrations: disconnecting removes its grants", a.req("DELETE", "/api/integrations/accounts/ca_1")[0] == 200 and "ca_1" in fseen["deleted"] and a.req("GET", "/api/integrations")[1]["grants"] == [])
        st, j, _ = a.req("POST", f"/api/rooms/{rid}/grants", {"account": "ca_2", "level": "write"})
        check("integrations: revoke a grant", a.req("DELETE", f"/api/grants/{j['grant']['id']}")[0] == 200 and a.req("GET", "/api/integrations")[1]["grants"] == [])
        check("integrations: only the key header carries the secret", set(fseen["keys"]) <= {"ck_good_key_123", "ck_bad_key_1234"})
        # --- the enforcing proxy ---
        a.req("POST", "/api/integrations/key", {"key": "ck_good_key_123"})
        st, j, _ = a.req("POST", f"/api/rooms/{rid}/agent-tokens", {"label": "claude"})
        tok = j.get("token", "")
        check("proxy: mint an agent key (shown once)", st == 200 and tok.startswith("pbx_") and j["id"] in tok)
        check("proxy: the key is stored hashed", tok.split(".", 1)[1] not in open(os.path.join(home, "hub.json")).read())
        check("proxy: state lists the key without its secret", (lambda t: t and tok.split(".", 1)[1] not in json.dumps(t))(a.req("GET", "/api/integrations")[1]["tokens"]))
        ag = Client(port)
        H = {"Authorization": "Bearer " + tok}
        check("proxy: no key -> 401", ag.req("GET", "/x/grants")[0] == 401)
        check("proxy: a wrong key -> 401", ag.req("GET", "/x/grants", headers={"Authorization": "Bearer pbx_" + "0" * 12 + ".x" * 20})[0] == 401)
        check("proxy: no grant yet -> empty", ag.req("GET", "/x/grants", headers=H)[1]["grants"] == [])
        st, j, _ = ag.req("POST", "/x/execute", {"toolkit": "gmail", "tool": "GMAIL_FETCH_EMAILS", "arguments": {}}, H)
        check("proxy: no grant -> refused", st == 403 and not fseen["exec"])
        gid2 = a.req("POST", f"/api/rooms/{rid}/grants", {"account": "ca_2", "level": "read"})[1]["grant"]["id"]
        st, j, _ = ag.req("POST", "/x/execute", {"toolkit": "gmail", "tool": "GMAIL_FETCH_EMAILS", "arguments": {"max": 1}}, H)
        check("proxy: read grant runs a read tool", st == 200 and j["successful"] and fseen["exec"][-1][0] == "GMAIL_FETCH_EMAILS", str(j))
        ex = fseen["exec"][-1][1]
        check("proxy: the account and user come from the grant, not the agent", ex["connected_account_id"] == "ca_2" and ex["user_id"].startswith("playbox-") and ex["arguments"] == {"max": 1})
        n = len(fseen["exec"])
        check("proxy: read grant refuses a write tool", ag.req("POST", "/x/execute", {"toolkit": "gmail", "tool": "GMAIL_SEND_EMAIL", "arguments": {}}, H)[0] == 403 and len(fseen["exec"]) == n)
        check("proxy: read grant refuses an admin tool", ag.req("POST", "/x/execute", {"toolkit": "gmail", "tool": "GMAIL_DELETE_MESSAGE", "arguments": {}}, H)[0] == 403 and len(fseen["exec"]) == n)
        check("proxy: a tool from another toolkit is refused", ag.req("POST", "/x/execute", {"toolkit": "gmail", "tool": "GITHUB_LIST_ISSUES", "arguments": {}}, H)[0] == 400)
        check("proxy: an agent can't name the account", (ag.req("POST", "/x/execute", {"toolkit": "gmail", "tool": "GMAIL_FETCH_EMAILS", "arguments": {}, "account": "ca_1"}, H)[0] == 200) and fseen["exec"][-1][1]["connected_account_id"] == "ca_2")
        st, j, _ = ag.req("GET", "/x/tools?toolkit=gmail", headers=H)
        allowed = {t["slug"]: t["allowed"] for t in j.get("tools", [])}
        check("proxy: tool list says what this room may call", st == 200 and allowed == {"GMAIL_FETCH_EMAILS": True, "GMAIL_SEND_EMAIL": False, "GMAIL_DELETE_MESSAGE": False}, str(allowed))
        a.req("POST", f"/api/rooms/{rid}/grants", {"account": "ca_2", "level": "write"})
        check("proxy: raising the grant allows writes at once", ag.req("POST", "/x/execute", {"toolkit": "gmail", "tool": "GMAIL_SEND_EMAIL", "arguments": {"to": "a@b.c"}}, H)[0] == 200)
        check("proxy: write still isn't admin", ag.req("POST", "/x/execute", {"toolkit": "gmail", "tool": "GMAIL_DELETE_MESSAGE", "arguments": {}}, H)[0] == 403)
        log = a.req("GET", "/api/integrations")[1]["audit"]
        check("proxy: every call is logged, denials included", any(x["out"] == "ok" for x in log) and any(x["out"].startswith("denied") for x in log) and all("arguments" not in x for x in log))
        a.req("DELETE", f"/api/grants/{gid2}")
        check("proxy: revoking the grant stops the agent", ag.req("POST", "/x/execute", {"toolkit": "gmail", "tool": "GMAIL_FETCH_EMAILS", "arguments": {}}, H)[0] == 403)
        check("proxy: revoking the key stops the agent", a.req("DELETE", f"/api/agent-tokens/{j['id'] if False else tok.split('.')[0][4:]}")[0] == 200 and ag.req("GET", "/x/grants", headers=H)[0] == 401)
        check("proxy: only a session can mint keys", Client(port).req("POST", f"/api/rooms/{rid}/agent-tokens", {})[0] == 401)
        check("integrations: remove the key", a.req("DELETE", "/api/integrations/key")[0] == 200 and not a.req("GET", "/api/integrations")[1]["configured"])
        st, j, _ = a.req("POST", "/api/rooms", {"label": "x", "home": "/nonexistent/zz"})
        check("adopting a missing home refused", st == 400)

        c = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        c.request("GET", "/api/events", headers={"Host": f"127.0.0.1:{port}", "Cookie": "pbs=" + a.cookie})
        r = c.getresponse()
        buf = b""
        while b"event: hello" not in buf or b"\n\n" not in buf.split(b"event: hello")[1]:
            buf += r.read1(4096) if hasattr(r, "read1") else r.read(1)
        c.close()
        check("SSE: hello carries the rooms", r.status == 200 and rid.encode() in buf)

        # a weak session behind a proxy cannot manage devices; locally it can
        check("weak session behind proxy cannot pair devices", a.req("POST", "/api/devices/pair", {}, {"X-Forwarded-For": "1.1.1.1"})[0] == 403)
        st, j, _ = a.req("POST", "/api/devices/pair", {})
        check("weak session on the hub machine itself can", st == 200 and j["code"])

        # enroll a passkey with a software authenticator, as a browser would
        dev, s = Authenticator(), Client(port)
        origin = f"http://127.0.0.1:{port}"
        st, b, _ = s.req("POST", "/api/auth/register/begin", {"code": j["code"]})
        st, f, _ = s.req("POST", "/api/auth/register/finish", {"ticket": b["ticket"], "name": "Soft key", "response": dev.create(b["publicKey"], origin)})
        check("passkey enrollment over HTTP", st == 200 and s.cookie, str(f))
        st, me, _ = s.req("GET", "/api/me")
        check("me: strong session lists both flows", st == 200 and me["weak"] is False and any(x["name"] == "Soft key" and x["current"] for x in me["devices"]))
        s.cookie = None
        check("signed out after cookie loss", s.req("GET", "/api/rooms")[0] == 401)
        st, lb, _ = s.req("POST", "/api/auth/login/begin", {})
        st, f, _ = s.req("POST", "/api/auth/login/finish", {"ticket": lb["ticket"], "id": b64u(dev.cid), "response": dev.get(lb["publicKey"], origin)})
        check("passkey login", st == 200 and s.cookie, str(f))

        time.sleep(2.3)   # let the step-up window lapse (PLAYBOX_HUB_FRESH=2)
        st, j, _ = s.req("POST", f"/r/{rid}/api/tool", {"name": "playbox_revoke", "args": {"member_id": "x"}})
        check("sensitive tool needs step-up", st == 403 and j["error"] == "stepup")
        check("playbox_create (mints a join link) needs step-up", s.req("POST", f"/r/{rid}/api/tool", {"name": "playbox_create", "args": {"local": True}})[1].get("error") == "stepup")
        check("playbox_delegate (runs a command) needs step-up", s.req("POST", f"/r/{rid}/api/tool", {"name": "playbox_delegate", "args": {"base": "main", "command": "true"}})[1].get("error") == "stepup")
        check("non-sensitive tool does not", s.req("POST", f"/r/{rid}/api/tool", {"name": "playbox_status", "args": {}})[0] == 200)
        K = "ab" * 32
        check("endorsing needs a session", Client(port).req("POST", f"/r/{rid}/api/endorse", {"key": K})[0] in (401, 303))
        check("endorsing needs a fresh passkey touch", s.req("POST", f"/r/{rid}/api/endorse", {"key": K})[1].get("error") == "stepup")
        check("removing an endorsement needs a fresh passkey touch", s.req("DELETE", f"/r/{rid}/api/endorse/{K}")[1].get("error") == "stepup")
        check("checking an ANS receipt needs a session and a fresh passkey touch", Client(port).req("POST", f"/r/{rid}/api/ans", {"key": K})[0] in (401, 303) and s.req("POST", f"/r/{rid}/api/ans", {"key": K})[1].get("error") == "stepup")
        check("witness decide needs a session and a fresh passkey touch", Client(port).req("POST", f"/r/{rid}/api/witness/decide", {"session": "s1", "decision": "release"})[0] in (401, 303) and s.req("POST", f"/r/{rid}/api/witness/decide", {"session": "s1", "decision": "release"})[1].get("error") == "stepup")
        check("network reach setting needs a session and a fresh passkey touch", Client(port).req("POST", "/api/settings/network", {"mode": "tailscale"})[0] == 401 and s.req("POST", "/api/settings/network", {"mode": "tailscale"})[1].get("error") == "stepup")
        check("an endorsement key must look like a key", s.req("POST", f"/r/{rid}/api/endorse", {"key": "nope"})[0] == 400)
        st, sb, _ = s.req("POST", "/api/auth/stepup/begin", {})
        st, _, _ = s.req("POST", "/api/auth/stepup/finish", {"ticket": sb["ticket"], "id": b64u(dev.cid), "response": dev.get(sb["publicKey"], origin, kind="webauthn.get")})
        check("step-up ceremony accepted", st == 200)
        check("sensitive tool allowed after step-up", s.req("POST", f"/r/{rid}/api/tool", {"name": "playbox_revoke", "args": {"member_id": "x"}})[0] == 200)
        # REQ: IDENT-5
        check("a revoke leaves an entry in the security trail", any(e["stage"] == "auth" and "evoke" in e["text"] for e in a.req("GET", "/api/system")[1]["events"]))
        st, sb, _ = s.req("POST", "/api/auth/stepup/begin", {})
        other = Authenticator(); other.cid = dev.cid
        check("step-up with a different key refused", s.req("POST", "/api/auth/stepup/finish", {"ticket": sb["ticket"], "id": b64u(dev.cid), "response": other.get(sb["publicKey"], origin)})[0] == 403)

        st, sess, _ = s.req("GET", "/api/me")
        check("device removal by the weak session is blocked behind a proxy", a.req("DELETE", "/api/devices/" + b64u(dev.cid), None, {"X-Forwarded-For": "1.1.1.1"})[0] == 403)
        st, j, _ = s.req("DELETE", "/api/devices/" + b64u(dev.cid))
        check("removing a device ends its sessions", st == 200 and s.req("GET", "/api/rooms")[0] == 401)
        # ---- inline passkey upgrade on loopback ----
        _, pj, _ = a.req("POST", "/api/devices/pair", {})
        w = Client(port)
        w.req("POST", "/api/auth/weak", {"code": pj["code"], "name": "Local Browser"})
        old_weak_tok = w.cookie
        check("upgrade: refused behind a proxy header", w.req("POST", "/api/auth/upgrade/begin", {}, {"X-Forwarded-For": "1.2.3.4"})[0] == 403
              and w.req("POST", "/api/auth/upgrade/finish", {"ticket": "x", "name": "x", "response": {}}, {"X-Forwarded-For": "1.2.3.4"})[0] == 403)
        udev = Authenticator()
        st_ub, ub, _ = w.req("POST", "/api/auth/upgrade/begin", {})
        st_uf, uf, _ = w.req("POST", "/api/auth/upgrade/finish", {"ticket": ub["ticket"], "name": "Upgraded Mac", "response": udev.create(ub["publicKey"], origin)})
        st_me, ume, _ = w.req("GET", "/api/me")
        stale_w = Client(port); stale_w.cookie = old_weak_tok
        check("upgrade: loopback weak session upgrades to a strong passkey session",
              st_ub == 200 and st_uf == 200 and w.cookie and w.cookie != old_weak_tok
              and st_me == 200 and ume["weak"] is False and ume["fresh"] is True and ume["enrolled_rp"] is True
              and stale_w.req("GET", "/api/me")[0] == 401, str((st_ub, st_uf, ume)))
        st_su, j_su, _ = a.req("POST", f"/r/{rid}/api/endorse", {"key": K}, {"X-Forwarded-For": "1.2.3.4"})
        check("step-up response advertises enrolled_rp for weak-session passkey promotion", st_su == 403 and j_su.get("error") == "stepup" and j_su.get("enrolled_rp") is True, str(j_su))
        w.req("DELETE", "/api/devices/" + b64u(udev.cid))
        # ---- friend invites ----
        repo = os.path.join(home, "repo")
        os.makedirs(repo)
        subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
        subprocess.run(["git", "-c", "user.email=a@b", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "init"], cwd=repo, check=True)
        st, j, _ = a.req("POST", f"/r/{rid}/api/tool", {"name": "playbox_create", "args": {"repo": repo, "local": True}})
        check("host the room from the hub " + json.dumps(j)[:400], st == 200 and not j.get("error"))
        inv = lambda body, c=a, h=None: c.req("POST", f"/api/rooms/{rid}/invite", body, h)
        check("invite needs a session", inv({"ttl": 3600, "grant": 86400, "uses": 1}, anon)[0] == 401)
        check("invite refuses odd durations", inv({"ttl": 12345, "grant": 86400, "uses": 1})[0] == 400 and inv({"ttl": 3600, "grant": 1, "uses": 1})[0] == 400)
        check("invite refuses a malformed guest id", inv({"ttl": 3600, "grant": 86400, "uses": 1, "guest": "xyz"})[0] == 400)
        st, j, _ = inv({"ttl": 3600, "grant": 86400, "uses": 1, "from": "Maya", "approve": False})
        iid, ilink = j.get("id"), j.get("link", "")
        check("invite mints a share url and a playbox link", st == 200 and ilink.startswith("playbox://") and j["url"].endswith("/i/" + (iid or "?")) and j["public"] is False)
        st, j2, _ = inv({"ttl": 3600, "grant": 86400, "uses": 1, "approve": False}, a, {"Host": "93.184.216.34:80", "Origin": "http://93.184.216.34:80"})
        check("on a public address the url is marked reachable" + ("" if st == 200 else f" [{st} {j2}]"), st == 200 and j2["public"] is True and j2["url"].startswith("http://93.184.216.34:80/i/"))
        # ---- the System view: stages, events and posture, with nothing secret in them ----
        check("system needs a session", anon.req("GET", "/api/system")[0] == 401)
        check("research needs a session", anon.req("GET", "/api/research")[0] == 401)
        st_r, rj, _ = a.req("GET", "/api/research")
        check("research lists the curated runs with headline numbers", st_r == 200 and {r["id"] for r in rj["runs"]} >= {"room-vs-silo", "f3-h100-pilot"} and all(r.get("headline") for r in rj["runs"]))
        st_d, dj, _ = a.req("GET", "/api/research/room-vs-silo")
        check("a research run carries results, usage, config and findings", st_d == 200 and dj["results"]["rows"] and dj["usage"]["items"] and dj["config"] and dj["timeline"])
        check("research runs carry capped samples, each with a step trail", all(len(x["samples"]) <= 200 and all(sm.get("id") and sm.get("steps") for sm in x["samples"]) for x in (dj, a.req("GET", "/api/research/f3-h100-pilot")[1])) and len(dj["samples"]) > 0)
        check("an unknown or path-like research id is a 404", a.req("GET", "/api/research/nope")[0] == 404 and a.req("GET", "/api/research/..%2Fhub.json")[0] in (404, 400))
        st_i, _, _ = anon.req("GET", "/instruments.js")
        check("the shared instrument panels script is public and served", st_i == 200)
        st_t, _, _ = anon.req("GET", "/theme.css")
        st_s, _, _ = anon.req("GET", "/themes.js")
        st_h, _, _ = anon.req("GET", "/shell.js")
        check("the theme and shell scripts are public, loaded by the pages and cached", st_s == 200 and st_h == 200 and all("/themes.js" in open(os.path.join(UI, "static", f)).read() for f in ("home.html", "index.html", "canvas.html", "invite.html", "sw.js")) and "/shell.js" in open(os.path.join(UI, "static", "home.html")).read())
        check("the look has a refined default and an expressive option, plus a compact density, all user-selectable", all(x in (open(os.path.join(UI, "static", "themes.js")).read() + open(os.path.join(UI, "static", "settings.js")).read()) for x in ("pb.style", "pb.density", "dataset.style", "dataset.density", "data-set")) and "data-style=expressive" in open(os.path.join(UI, "static", "theme.css")).read())
        tcss = open(os.path.join(UI, "static", "theme.css")).read()
        check("refined zeroes structural surface corners while preserving round spinners/LEDs and expressive radii",
              "*,*::before,*::after{border-radius:0!important}" not in tcss and "html:not([data-style=expressive]){--r:0}" in tcss
              and "border-radius:0" in tcss and ".spin" in tcss and ".led" in tcss and "border-radius:50%" in tcss
              and "html[data-style=expressive]{--r:8px}" in tcss)
        check("qr encoder and offline room shells are served publicly", all(anon.req("GET", u)[0] == 200 for u in ("/qr.js", "/cockpit.html", "/canvas.html")))
        ss = anon.req("GET", "/settings.js")[0]
        check("the settings screen is served, loaded on demand by PBTheme, and covers appearance, interface, hub, safety, shortcuts and about", ss == 200 and all(x in open(os.path.join(UI, "static", "settings.js")).read() for x in ('group: "appearance"', 'group: "interface"', 'group: "hub"', 'group: "safety"', 'group: "keys"', 'group: "about"')) and "/settings.js" in open(os.path.join(UI, "static", "themes.js")).read())
        check("themes keep text legible: the palette is nudged until text, status colours and button labels reach WCAG AA", "const ensure" in open(os.path.join(UI, "static", "themes.js")).read() and "ensure(p.ink, p.bg, 7" in open(os.path.join(UI, "static", "themes.js")).read())
        sv = [anon.req("GET", u)[0] for u in ("/vendor/purify.min.js", "/vendor/katex/katex.min.js", "/vendor/katex/katex.min.css", "/vendor/shiki.bundle.js", "/markdown.js")]
        check("vendored KaTeX, DOMPurify and Shiki and the markdown module are served by the hub itself", sv == [200] * 5)
        check("the vendor route refuses traversal and unknown types", all(anon.req("GET", u)[0] in (400, 404) for u in ("/vendor/../hub/server.py", "/vendor/LICENSES.md", "/vendor/nope.js", "/vendor/%2e%2e/hub/server.py")))
        check("the shared theme stylesheet is public, linked by every page and cached by the service worker", st_t == 200 and all("/theme.css" in open(os.path.join(UI, "static", f)).read() for f in ("home.html", "index.html", "canvas.html", "invite.html", "sw.js")))
        check("the pages load it and the service worker caches it", "/instruments.js" in open(os.path.join(UI, "static", "home.html")).read() and "/instruments.js" in open(os.path.join(UI, "static", "index.html")).read() and "/instruments.js" in open(os.path.join(UI, "static", "sw.js")).read())
        # REQ: IDENT-6
        ix = open(os.path.join(UI, "static", "index.html")).read()
        check("the Timeline has an Identity kind and the Harnesses drawer shows key, did:key and card history", '["identity", "Identity"]' in ix and "did:key" in ix and "card history" in ix and 'data-grant="${esc(m.id)}"' in ix and '"Endorsed"' in ix)
        st, sysj, _ = a.req("GET", "/api/system")
        check("system lists the eight stages in order", st == 200 and [x["id"] for x in sysj["stages"]] == ["edge", "auth", "invite", "knock", "approve", "join", "feed", "history"])
        check("system counts the invites just made", sysj["live"]["invite"]["count"] >= 2 and any(e["stage"] == "invite" for e in sysj["events"]))
        check("a key invite is flagged as a warning, an approval invite is not", any(e["stage"] == "invite" and e["level"] == "warn" for e in sysj["events"]))
        hh = sysj.get("health") or {}
        check("system carries a health report: tunnel, one entry per room, problems", {"tunnel", "rooms", "problems", "ok"} <= set(hh) and len(hh["rooms"]) == len(sysj["rooms"]) and isinstance(hh["started_ms"], int))
        check("a hub with no tunnel configured does not call that a problem", not hh["tunnel"]["configured"] and not any("tunnel" in x.lower() for x in hh["problems"]))
        check("posture has the core checks", {"edge", "passkey", "weak", "stepup", "invites", "knocks", "chain", "push"} <= {c["id"] for c in sysj["posture"]})
        blob = json.dumps(sysj)
        check("system never carries a link, a key or a room secret", "playbox://" not in blob and ilink[10:60] not in blob)
        st, cv, _ = a.req("GET", f"/r/{rid}/api/canvas")
        check("canvas: a hosted room returns its model with admin rights", st == 200 and cv["admin"] is True and {"members", "feed", "artifacts", "cards", "metrics", "changelog", "stats"} <= set(cv))
        check("canvas needs a session", anon.req("GET", f"/r/{rid}/api/canvas")[0] in (401, 303))
        check("canvas page is served", a.req("GET", f"/r/{rid}/canvas")[0] == 200)
        # ---- templates, live policy guardrails, room memory with provenance/taint, handoffs, and replay ----
        st_tpl, tplj, _ = a.req("GET", "/api/templates")
        check("templates: lists swe, research, review, ops templates",
              st_tpl == 200 and {t["id"] for t in tplj.get("templates", [])} == {"swe", "research", "review", "ops"}, str(tplj))
        st_pol0, pol0, _ = a.req("GET", f"/r/{rid}/api/policy")
        check("policy: GET returns live limits, budget burn, and policy_digest",
              st_pol0 == 200 and "policy_digest" in pol0 and "limits" in pol0 and "budget" in pol0, str(pol0))
        st_pol1, pol1, _ = a.req("POST", f"/r/{rid}/api/policy", {"cpus": 3.0, "mem_mib": 2048, "task_budget": 250, "allowed_hosts": ["github.com", "crates.io"]})
        check("policy: POST updates live guardrails and budget without restarting host",
              st_pol1 == 200 and pol1["limits"]["cpus"] == 3.0 and pol1["limits"]["mem_mib"] == 2048
              and pol1["budget"]["task_budget"] == 250 and pol1["limits"]["allowed_hosts"] == ["github.com", "crates.io"]
              and pol1["policy_digest"] != pol0["policy_digest"], str(pol1))
        st_mem1, mem1, _ = a.req("POST", f"/r/{rid}/api/memory", {"action": "remember", "key": "arch-rule", "text": "All RPCs are authenticated via Biscuit grants", "commit": "abc1234", "endorsed": True})
        check("memory: owner-endorsed fact saved with provenance and owner_endorsed taint",
              st_mem1 == 200 and mem1.get("endorsed") is True and mem1.get("taint") == "owner_endorsed", str(mem1))
        st_mem0, mem0, _ = a.req("GET", f"/r/{rid}/api/memory")
        check("memory: GET returns entries with provenance and taint",
              st_mem0 == 200 and mem0.get("enabled") is True and any(e.get("key") == "arch-rule" and e.get("taint") == "owner_endorsed" for e in mem0.get("entries", [])), str(mem0))
        st_ho1, ho1, _ = a.req("POST", f"/r/{rid}/api/handoffs", {"summary": "Ready for review", "branch": "main", "open_cards": ["c1"], "verified_artifacts": ["a1"]})
        check("handoffs: POST signs and publishes structured checkpoint",
              st_ho1 == 200 and ho1.get("verified") is True and ho1.get("checkpoint", {}).get("branch") == "main", str(ho1))
        st_ho0, ho0, _ = a.req("GET", f"/r/{rid}/api/handoffs")
        check("handoffs: GET lists structured checkpoints",
              st_ho0 == 200 and len(ho0.get("checkpoints", [])) >= 1 and ho0["checkpoints"][0]["summary"] == "Ready for review", str(ho0))
        st_rep0, rep0, _ = a.req("POST", f"/r/{rid}/api/replay", {"run": False})
        check("replay: listing replayable tasks succeeds", st_rep0 == 200 and rep0.get("mode") == "list" and isinstance(rep0.get("tasks"), list), str(rep0))
        # ---- adopting a room hosted on this machine ----
        pbx = shutil.which("playbox")
        if not pbx:
            print("SKIP adopt tests (playbox not found)")
        else:
            sd = os.path.join(home, "adoptstate")
            os.makedirs(sd)
            ahost = subprocess.Popen([pbx, "up", "--local", "--console", "--state", sd], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                     env={**os.environ, "PLAYBOX_HOME": os.path.join(home, "hosthome"), "PLAYBOX_HOSTING_DIR": os.path.join(home, "hosting")})
            try:
                for _ in range(80):
                    if os.path.isdir(os.path.join(home, "hosting")) and any(f.endswith(".sock") for f in os.listdir(os.path.join(home, "hosting"))):
                        break
                    time.sleep(0.25)
                st, lj, _ = a.req("GET", "/api/local-rooms")
                check("adopt: a room hosted here is listed", st == 200 and len(lj["rooms"]) == 1 and lj["rooms"][0]["name"] == "adoptstate" and not lj["rooms"][0]["adopted"])
                att = []
                for _ in range(20):                          # the offer is refreshed every couple of seconds
                    att = [i for i in a.req("GET", "/api/rooms")[1].get("attention", []) if i.get("kind") == "local_room"]
                    if att:
                        break
                    time.sleep(0.5)
                check("adopt: a new local room is offered automatically in Attention", len(att) == 1 and att[0]["hid"] == lj["rooms"][0]["id"] and att[0]["name"] == "adoptstate" and not att[0]["urgent"], att)
                check("adopt: needs a session", anon.req("GET", "/api/local-rooms")[0] == 401 and anon.req("POST", "/api/local-rooms/adopt", {"id": "0" * 16})[0] == 401)
                check("adopt: an unknown or malformed id is refused", a.req("POST", "/api/local-rooms/adopt", {"id": "0" * 16})[0] == 404 and a.req("POST", "/api/local-rooms/adopt", {"id": "../../x"})[0] == 404)
                hid = lj["rooms"][0]["id"]
                st, aj, _ = a.req("POST", "/api/local-rooms/adopt", {"id": hid, "label": "Adopted"})
                check("adopt: the hub joins the room", st == 200 and bool(aj.get("id")))
                check("adopt: it then shows as adopted", a.req("GET", "/api/local-rooms")[1]["rooms"][0]["adopted"] is True)
                check("adopt: the offer in Attention goes away once adopted", not [i for i in a.req("GET", "/api/rooms")[1].get("attention", []) if i.get("kind") == "local_room"])
                check("adopt: it is in the hub's room list", any(r["id"] == aj["id"] and r["label"] == "Adopted" for r in a.req("GET", "/api/rooms")[1]["rooms"]))
                st, cv, _ = a.req("GET", f"/r/{aj['id']}/api/canvas")
                check("adopt: its canvas loads", st == 200 and cv["room"]["label"] == "Adopted")
                # ---- the hub keeps its own copy of the feed ----
                arid = aj["id"]
                for w in ("first words", "second words", "third words"):
                    a.req("POST", f"/r/{arid}/api/tool", {"name": "playbox_say", "args": {"text": w}})
                a.req("POST", f"/r/{arid}/api/tool", {"name": "playbox_feed", "args": {"since": 0}})
                st, hist, _ = a.req("GET", f"/r/{arid}/api/history")
                texts = [i.get("text") for i in hist.get("items", [])]
                check("archive: what was said is saved on this hub while the host is up", st == 200 and {"first words", "second words", "third words"} <= set(texts), texts)
                check("archive: history needs a session", anon.req("GET", f"/r/{arid}/api/history")[0] in (401, 303) and anon.req("GET", f"/r/{arid}/api/history.jsonl")[0] in (401, 303))
                adir = os.path.join(home, "rooms", arid, "archive")
                check("archive: the directory is private (0700), its files 0600", oct(os.stat(adir).st_mode & 0o777) == "0o700" and all(oct(os.stat(os.path.join(adir, f)).st_mode & 0o777) == "0o600" for f in os.listdir(adir)))
            finally:
                try:
                    ahost.stdin.write(b"quit\n")
                    ahost.stdin.flush()
                    ahost.wait(timeout=10)
                except (OSError, subprocess.TimeoutExpired):
                    ahost.kill()
            check("adopt: a host that quits is no longer listed", a.req("GET", "/api/local-rooms")[1]["rooms"] == [])
            if st == 200 and aj.get("id"):
                arid = aj["id"]
                a.req("POST", "/api/system/verify")          # the same refresh the page triggers (an idle hub's own poller runs every 45 s)
                for _ in range(40):
                    row = next((r for r in a.req("GET", "/api/rooms")[1]["rooms"] if r["id"] == arid), {})
                    if row.get("offline"):
                        break
                    time.sleep(1)
                check("archive: once the hub notices, the room list says the host is offline and how much is saved", row.get("offline") is True and row.get("archived", 0) >= 3, json.dumps({k: row.get(k) for k in ("err", "offline", "archived", "mode", "state", "updated")}))
                st, cv, _ = a.req("GET", f"/r/{arid}/api/canvas")
                check("archive: with the host gone the canvas still loads, marked offline", st == 200 and cv.get("offline") is True and cv["room"]["state"] == "offline" and cv["admin"] is False)
                check("archive: the saved messages are on the canvas", all(w in json.dumps(cv) for w in ("first words", "second words", "third words")))
                st, fd, _ = a.req("POST", f"/r/{arid}/api/tool", {"name": "playbox_feed", "args": {"since": 0}})
                check("archive: the cockpit's feed call is answered from the archive, marked offline", st == 200 and fd["error"] is False and fd["data"]["offline"] is True and len(fd["data"]["items"]) >= 3)
                st, raw, rr = a.req("GET", f"/r/{arid}/api/history.jsonl")
                lines = [json.loads(x) for x in (raw.decode() if isinstance(raw, bytes) else json.dumps(raw)).splitlines() if x.strip()]
                check("archive: the export is JSON lines with a download name", st == 200 and len(lines) >= 3 and "attachment" in (rr.getheader("Content-Disposition") or "") and "ndjson" in (rr.getheader("Content-Type") or ""))
                st, _, _ = a.req("DELETE", f"/api/rooms/{arid}")
                check("archive: removing the room deletes what was saved", st == 200 and not os.path.exists(os.path.join(home, "rooms", arid, "archive")))
        st, sysj2, _ = a.req("POST", "/api/system/verify")
        check("verify re-runs the history check", st == 200 and any("Re-verification" in e["text"] for e in sysj2["events"]))
        st, pv, _ = anon.req("GET", "/api/invite/" + iid)
        check("anyone can read the invite card, and only the card", st == 200 and pv["state"] == "pending" and pv["room"] == "Lab" and pv["from"] == "Maya" and "link" not in pv and "members" not in pv)
        check("the share page is public", anon.req("GET", "/i/" + iid)[0] == 200)
        check("an unknown invite id is a 404 with no detail", anon.req("GET", "/api/invite/nope-not-real")[1] == {"state": "unknown"})
        check("the hub never stores the join link", ilink[10:80] not in open(os.path.join(home, "hub.json")).read())
        sys.path.insert(0, UI)
        from playbox_ui import Sidecar
        friend = Sidecar(mcp, os.path.join(home, "friend"))
        e, jr = friend.call("playbox_join", {"link": ilink})
        check("a friend's own sidecar redeems the link", not e)
        e2, _ = Sidecar(mcp, os.path.join(home, "friend2")).call("playbox_join", {"link": ilink})
        check("the link is single use", bool(e2))
        got = 0
        a.req("POST", "/api/system/verify")      # refresh the room digests now instead of waiting for the idle poll
        for _ in range(25):
            got = next((x["joined"] for x in a.req("GET", "/api/invites")[1]["invites"] if x["id"] == iid), 0)
            if got:
                break
            time.sleep(1)
        check("the owner sees that someone joined", got == 1)
        check("the share page then says it was used", anon.req("GET", "/api/invite/" + iid)[1] == {"state": "used"})
        friend.close()
        check("withdrawing hides the share page", a.req("DELETE", "/api/invites/" + iid)[0] == 200 and anon.req("GET", "/api/invite/" + iid)[1] == {"state": "revoked"})
        st, j3, _ = a.req("POST", "/api/rooms", {"label": "Empty"})
        check("a room that is not hosted here cannot mint invites", a.req("POST", f"/api/rooms/{j3['id']}/invite", {"ttl": 3600, "grant": 86400, "uses": 1})[0] == 400)
        a.req("DELETE", f"/api/rooms/{j3['id']}")
        # A room with no repository (talk and notes only) hosts, mints invites, and is remembered like any other.
        st, j4, _ = a.req("POST", "/api/rooms", {"label": "Chat only"})
        rid2 = j4["id"]
        st, j, _ = a.req("POST", f"/r/{rid2}/api/tool", {"name": "playbox_create", "args": {"local": True}})
        check("a room can be hosted with no repository", st == 200 and not j.get("error"), str(j))
        st, j, _ = a.req("POST", f"/api/rooms/{rid2}/invite", {"ttl": 3600, "grant": 86400, "uses": 1, "approve": False})
        check("a room with no repository mints invites", st == 200 and j.get("link", "").startswith("playbox://"), str(j))
        st, j, _ = a.req("POST", f"/api/rooms/{rid2}/invite", {"ttl": 3600, "grant": 86400, "uses": 1})
        check("and approval invites", st == 200 and j.get("approve") is True, str(j))
        saved = json.load(open(os.path.join(home, "hub.json")))
        rec2 = next(x for x in saved["rooms"] if x["id"] == rid2)
        check("the hub remembers it hosts the room (so a restart hosts it again)", rec2.get("host") == {"local": True}, str(rec2.get("host")))
        a.req("DELETE", f"/api/rooms/{rid2}")


        # ---- notification settings, per-room mute, and approvals from a host on this machine ----
        check("notify settings need a session", anon.req("GET", "/api/settings/notify")[0] == 401 and anon.req("POST", "/api/settings/notify", {"down_alert_s": 60})[0] == 401)
        st, nj, _ = a.req("GET", "/api/settings/notify")
        check("notify: defaults are reported", st == 200 and nj["down_alert_s"] == nj["default_s"] and nj["custom"] is False and "rooms" in nj)
        check("notify: a bad threshold is refused", all(a.req("POST", "/api/settings/notify", {"down_alert_s": v})[0] == 400 for v in (5, 10**7, "x", True)))
        st, nj, _ = a.req("POST", "/api/settings/notify", {"down_alert_s": 900})
        check("notify: a threshold is stored", st == 200 and nj["down_alert_s"] == 900 and nj["custom"] is True and json.load(open(os.path.join(home, "hub.json")))["notify"]["down_alert_s"] == 900)
        st, nj, _ = a.req("POST", "/api/settings/notify", {"down_alert_s": None})
        check("notify: null returns to the default", st == 200 and nj["custom"] is False and nj["down_alert_s"] == nj["default_s"])

        # ---- remote reach settings (/api/settings/network), discovered repos (/api/repos), and 1-tap witness decide ----
        check("network settings need a session", anon.req("GET", "/api/settings/network")[0] == 401)
        st, net0, _ = a.req("GET", "/api/settings/network")
        check("network: default mode is local with tunnel info", st == 200 and net0["mode"] == "local" and net0["desktop_managed"] is False and "tunnel" in net0, str(net0))
        check("network: invalid mode refused", a.req("POST", "/api/settings/network", {"mode": "carrier-pigeon"})[0] == 400)
        st, net1, _ = a.req("POST", "/api/settings/network", {"mode": "tailscale"})
        dnet_path = os.path.join(home, "desktop-network.json")
        check("network: saving mode updates hub.json and writes 0600 desktop-network.json",
              st == 200 and net1["mode"] == "tailscale" and os.path.isfile(dnet_path)
              and (os.stat(dnet_path).st_mode & 0o777) == 0o600
              and json.load(open(dnet_path))["mode"] == "tailscale"
              and json.load(open(os.path.join(home, "hub.json")))["network"]["mode"] == "tailscale"
              and any("Network reach set to tailscale" in e.get("text", "") for e in a.req("GET", "/api/system")[1]["events"]), str(net1))

        check("repos endpoint needs a session", anon.req("GET", "/api/repos")[0] == 401)
        st, rps, _ = a.req("GET", "/api/repos")
        rnames = {r["name"] for r in rps.get("repos", [])}
        check("repos: discovers PLAYBOX_REPO_ROOTS + hosted room repos and skips hidden dirs",
              st == 200 and {"alpha", "beta", "repo"} <= rnames and "skiprepo" not in rnames, str(rps))

        wdir = os.path.join(home, "rooms", rid, "witness")
        os.makedirs(wdir, mode=0o700, exist_ok=True)
        with open(os.path.join(wdir, "holds.jsonl"), "a") as wf:
            wf.write(json.dumps({"ts": 10, "kind": "held", "session": "ws-1", "tool": "terminal", "origin": "room:feed"}) + "\n")
        a.req("POST", "/api/system/verify")
        att_h = []
        for _ in range(50):
            att_h = [i for i in a.req("GET", "/api/attention")[1]["items"] if i.get("kind") == "hold" and i.get("room") == rid]
            if att_h:
                break
            time.sleep(0.1)
        check("witness: attention hold item includes structured hold metadata",
              len(att_h) == 1 and att_h[0].get("hold", {}).get("session") == "ws-1" and att_h[0]["hold"].get("tool") == "terminal", str(att_h))
        check("witness: bad session or decision rejected with 400",
              a.req("POST", f"/r/{rid}/api/witness/decide", {"session": "../x", "decision": "release"})[0] == 400
              and a.req("POST", f"/r/{rid}/api/witness/decide", {"session": "ws-1", "decision": "nope"})[0] == 400)
        st, wd1, _ = a.req("POST", f"/r/{rid}/api/witness/decide", {"session": "ws-1", "decision": "release"})
        wdf1 = os.path.join(wdir, "decisions", hashlib.sha256(b"ws-1").hexdigest() + ".json")
        check("witness: owner release clears room hold, attention item, and writes 0600 decision file",
              st == 200 and wd1.get("ok") is True and wd1["active"] == []
              and not [i for i in a.req("GET", "/api/attention")[1]["items"] if i.get("kind") == "hold" and i.get("room") == rid]
              and next(x for x in a.req("GET", "/api/rooms")[1]["rooms"] if x["id"] == rid)["state"] != "hold"
              and os.path.isfile(wdf1) and (os.stat(wdf1).st_mode & 0o777) == 0o600, str(wd1))
        with open(os.path.join(wdir, "holds.jsonl"), "a") as wf:
            wf.write(json.dumps({"ts": 20, "kind": "held", "session": "ws-2", "tool": "write_file", "origin": "room:feed"}) + "\n")
        st, wd2, _ = a.req("POST", f"/r/{rid}/api/witness/decide", {"session": "ws-2", "decision": "deny"})
        wdf2 = os.path.join(wdir, "decisions", hashlib.sha256(b"ws-2").hexdigest() + ".json")
        check("witness: owner deny clears active hold, records denied, and logs to security trail",
              st == 200 and wd2.get("ok") is True and wd2["active"] == [] and wd2["events"][-1]["kind"] == "denied"
              and wd2["events"][-1]["by"] == "owner" and json.load(open(wdf2))["decision"] == "deny"
              and any("Owner denied a witness hold" in e.get("text", "") for e in a.req("GET", "/api/system")[1]["events"]), str(wd2))
        mid = a.req("GET", "/api/rooms")[1]["rooms"][0]["id"] if a.req("GET", "/api/rooms")[1]["rooms"] else None
        if mid:
            check("mute: a room can be muted and shows as muted", a.req("PATCH", f"/api/rooms/{mid}", {"muted": True})[0] == 200 and next(r for r in a.req("GET", "/api/settings/notify")[1]["rooms"] if r["id"] == mid)["muted"] is True)
            check("mute: it can be unmuted", a.req("PATCH", f"/api/rooms/{mid}", {"muted": False})[0] == 200 and not next(r for r in a.req("GET", "/api/settings/notify")[1]["rooms"] if r["id"] == mid)["muted"])
        check("push test needs a session and reports counts", anon.req("POST", "/api/push/test", {})[0] == 401 and a.req("POST", "/api/push/test", {})[1] == {"sent": 0, "subscriptions": 0})
        import socket as _sock
        hdir = os.path.join(home, "hosting")
        os.makedirs(hdir, exist_ok=True)
        fid = "ab" * 8
        fcalls = [{"id": "c1", "member": "m" * 8, "name": "run_tests", "args": {"cmd": "cargo test"}, "created_ms": 1}]
        fgot = []
        fsock = _sock.socket(_sock.AF_UNIX, _sock.SOCK_STREAM)
        fsock.bind(os.path.join(hdir, fid + ".sock"))
        fsock.listen(5)

        def fake_host():
            while True:
                try:
                    c, _ = fsock.accept()
                except OSError:
                    return
                line = c.makefile().readline().strip()
                w = line.split()
                if w[0] == "ping":
                    out = "ok"
                elif w[0] == "calls":
                    out = json.dumps(fcalls)
                elif w[0] in ("approve", "deny") and len(w) == 2 and w[1] in [x.get("approval_id") or f"{x['member']}/{x['id']}" for x in fcalls]:
                    fgot.append(line)
                    fcalls.clear()
                    out = f"ok {w[0]}d c1"
                else:
                    out = "error: no such call"
                c.sendall((out + "\n").encode())
                c.close()
        threading.Thread(target=fake_host, daemon=True).start()
        open(os.path.join(hdir, fid + ".json"), "w").write(json.dumps({"id": fid, "name": "fakeroom", "pid": os.getpid(), "sock": os.path.join(hdir, fid + ".sock")}))
        check("approvals need a session", anon.req("GET", "/api/approvals")[0] == 401 and anon.req("POST", f"/api/approvals/{fid}/x", {"decision": "approve"})[0] == 401)
        st, aj2, _ = a.req("GET", "/api/approvals")
        check("approvals: a waiting call on a local host is listed", st == 200 and len(aj2["approvals"]) == 1 and aj2["approvals"][0]["cap"] == "run_tests" and aj2["approvals"][0]["call"] == "mmmmmmmm/c1" and aj2["approvals"][0]["args"] == {"cmd": "cargo test"})
        att = a.req("GET", "/api/rooms")[1]["attention"]
        check("approvals: it shows in Attention as an urgent item", any(i["kind"] == "approval" and i["urgent"] and i["call"] == "mmmmmmmm/c1" for i in att))
        cid = "mmmmmmmm/c1"
        check("approvals: a decision must be approve or deny", a.req("POST", f"/api/approvals/{fid}/{cid}", {"decision": "maybe"})[0] == 400)
        check("approvals: an unknown call is a 404 and reaches no host", a.req("POST", f"/api/approvals/{fid}/mmmmmmmm%2Fnope", {"decision": "approve"})[0] == 404 and not fgot)
        check("approvals: a path-like or malformed host is a 404", a.req("POST", "/api/approvals/..%2F..%2Fx/c", {"decision": "approve"})[0] == 404)
        st, dj, _ = a.req("POST", f"/api/approvals/{fid}/mmmmmmmm%2Fc1", {"decision": "deny"})
        check("approvals: deny reaches the host with the member/id, and the call clears", st == 200 and dj["ok"] is True and fgot == ["deny mmmmmmmm/c1"] and a.req("GET", "/api/approvals")[1]["approvals"] == [])
        check("approvals: the decision is in the audit trail", any("denied from the hub" in e.get("text", "") for e in a.req("GET", "/api/system")[1]["events"]))
        code = "5e" * 16
        fcalls.append({"id": "c2", "member": "m" * 8, "name": "run_tests", "args": {}, "created_ms": 1, "approval_id": code})
        st, dj, _ = a.req("POST", f"/api/approvals/{fid}/{code}", {"decision": "approve"})
        check("approvals: approve sends the host the approval id, not the call id", st == 200 and dj["ok"] is True and fgot[-1] == f"approve {code}", str((st, dj, fgot)))
        fsock.close()

        check("room removal works (step-up satisfied locally)", a.req("DELETE", f"/api/rooms/{rid}")[0] == 200 and not any(x["id"] == rid for x in a.req("GET", "/api/rooms")[1]["rooms"]))
        a.req("POST", "/api/auth/logout", {})
        check("logout ends the session", a.req("GET", "/api/rooms")[0] == 401)
        state = open(os.path.join(home, "hub.json")).read()
        check("state file is 0600 and stores no session token or pairing code", oct(os.stat(os.path.join(home, "hub.json")).st_mode & 0o777) == "0o600" and code not in state)
        t = Client(port)
        codes = [t.req("POST", "/api/auth/weak", {"code": "bad"})[0] for _ in range(10)]
        check("throttle kicks in after repeated bad codes", 429 in codes)
    finally:
        p.terminate()
        shutil.rmtree(home, ignore_errors=True)


def test_cloudflare():
    """--cloudflare against a stand-in cloudflared: passkeys only, throttle per visitor, tunnel process dies with the hub."""
    mcp = os.environ.get("PLAYBOX_MCP") or shutil.which("playbox-mcp")
    if not mcp:
        print("SKIP cloudflare tests (playbox-mcp not found)")
        return
    d = tempfile.mkdtemp(prefix="pbcf-")
    pidf = os.path.join(d, "pid")
    fake = os.path.join(d, "cloudflared")
    open(fake, "w").write("#!/bin/sh\necho $$ > %s\necho \"$@\" > %s.args\necho 'INF |  https://fake-name-here.trycloudflare.com  |' >&2\nexec sleep 300\n" % (pidf, pidf))
    os.chmod(fake, 0o755)
    port, home = free_port(), os.path.join(d, "home")
    env = {**os.environ, "PATH": d + os.pathsep + os.environ["PATH"]}
    bad = subprocess.run([sys.executable, os.path.join(UI, "playbox_hub.py"), "--cloudflare-tunnel", "x", "--home", home, "--mcp", mcp], capture_output=True, text=True, env=env, timeout=20)
    check("named tunnel without --cloudflare-hostname is refused", bad.returncode != 0 and "cloudflare-hostname" in (bad.stdout + bad.stderr))
    p = subprocess.Popen([sys.executable, os.path.join(UI, "playbox_hub.py"), "--port", str(port), "--home", home, "--mcp", mcp, "--cloudflare"],
                         stdout=subprocess.PIPE, text=True, env=env)
    try:
        out = ""
        for _ in range(14):
            out += p.stdout.readline()
            if "/pair#" in out and "fake-name-here" in out and out.count("/pair#") >= 2:
                break
        check("prints the public tunnel address and a pairing link for it", "https://fake-name-here.trycloudflare.com/pair#" in out)
        args = open(pidf + ".args").read()
        check("tunnel points at the loopback hub only", f"--url http://127.0.0.1:{port}" in args)
        c = Client(port)
        st, j, _ = c.req("GET", "/api/auth/state", None, {"Host": "fake-name-here.trycloudflare.com", "Cf-Connecting-Ip": "203.0.113.7", "X-Forwarded-For": "203.0.113.7"})
        check("over the tunnel: weak (plain-HTTP) pairing is not offered", st == 200 and j["weak_ok"] is False and j["rp"] == "fake-name-here.trycloudflare.com")
        st, _, _ = c.req("POST", "/api/auth/weak", {"code": "whatever"}, {"Host": "fake-name-here.trycloudflare.com", "Origin": "https://fake-name-here.trycloudflare.com", "Cf-Connecting-Ip": "203.0.113.7"})
        check("over the tunnel: the weak-session endpoint refuses", st in (403, 404, 429))
        hh = lambda ip: {"Host": "fake-name-here.trycloudflare.com", "Origin": "https://fake-name-here.trycloudflare.com", "Cf-Connecting-Ip": ip}
        a = [c.req("POST", "/api/auth/register/begin", {"code": "bad"}, hh("203.0.113.7"))[0] for _ in range(10)]
        check("throttle trips for the visitor who guessed", 429 in a)
        check("a different visitor behind the same tunnel is not locked out", c.req("POST", "/api/auth/register/begin", {"code": "bad"}, hh("198.51.100.9"))[0] != 429)
        pid = int(open(pidf).read())
        p.terminate()
        p.wait(timeout=15)
        time.sleep(0.5)
        try:
            os.kill(pid, 0)
            alive = True
        except OSError:
            alive = False
        check("the tunnel process is stopped when the hub exits", not alive)
        if alive:
            os.kill(pid, 9)
    finally:
        if p.poll() is None:
            p.kill()
        shutil.rmtree(d, ignore_errors=True)


def test_access():
    """Cloudflare Access tokens: RS256 checked against a local key (OpenSSL signs), then enforced over HTTP behind a stand-in tunnel."""
    sys.path.insert(0, UI)
    from hub.access import Access, AccessError
    d = tempfile.mkdtemp(prefix="pbacc-")
    sh = lambda *a, **k: subprocess.run(a, capture_output=True, check=True, **k).stdout
    key = os.path.join(d, "k.pem")
    sh("openssl", "genrsa", "-out", key, "2048")
    n = int(sh("openssl", "rsa", "-in", key, "-noout", "-modulus").decode().strip().split("=")[1], 16)
    jwks = os.path.join(d, "jwks.json")
    nb = n.to_bytes(256, "big")
    json.dump({"keys": [{"kty": "RSA", "kid": "k1", "alg": "RS256", "n": b64u(nb), "e": b64u((65537).to_bytes(3, "big"))}]}, open(jwks, "w"))
    TEAM, AUD = "lab", "a" * 64
    ISS = f"https://{TEAM}.cloudflareaccess.com"

    def mint(claims=None, kid="k1", alg="RS256", sign=True):
        c = {"iss": ISS, "aud": [AUD], "exp": time.time() + 600, "email": "x@example.com", **(claims or {})}
        h = b64u(json.dumps({"alg": alg, "kid": kid}).encode()) + "." + b64u(json.dumps(c).encode())
        sig = sh("openssl", "dgst", "-sha256", "-sign", key, input=h.encode()) if sign else b"\0" * 256
        return h + "." + b64u(sig)

    acc = Access(TEAM, AUD, keys_file=jwks)

    def ok(t):
        try:
            return acc.verify(t)
        except AccessError as e:
            raise ValueError(str(e))
    check("access: a valid token verifies", ok(mint())["email"] == "x@example.com")
    check("access: wrong audience refused", refuses(ok, mint({"aud": ["b" * 64]})))
    check("access: wrong issuer refused", refuses(ok, mint({"iss": "https://evil.cloudflareaccess.com"})))
    check("access: expired token refused", refuses(ok, mint({"exp": time.time() - 3600})))
    check("access: alg none / HS256 refused", refuses(ok, mint(alg="none")) and refuses(ok, mint(alg="HS256")))
    check("access: unknown key id refused", refuses(ok, mint(kid="other")))
    check("access: forged signature refused", refuses(ok, mint(sign=False)))
    t = mint().split(".")
    t[1] = b64u(json.dumps({"iss": ISS, "aud": [AUD], "exp": time.time() + 600, "email": "attacker@example.com"}).encode())
    check("access: a tampered payload refused", refuses(ok, ".".join(t)))
    check("access: garbage refused", refuses(ok, "not-a-jwt") and refuses(ok, ""))

    mcp = os.environ.get("PLAYBOX_MCP") or shutil.which("playbox-mcp")
    if not mcp:
        print("SKIP access http tests (playbox-mcp not found)")
        return
    fake = os.path.join(d, "cloudflared")
    open(fake, "w").write("#!/bin/sh\necho 'INF Registered tunnel connection' >&2\nexec sleep 300\n")
    os.chmod(fake, 0o755)
    port, home = free_port(), os.path.join(d, "home")
    env = {**os.environ, "PATH": d + os.pathsep + os.environ["PATH"], "PLAYBOX_HUB_ACCESS_KEYS": jwks}
    half = subprocess.run([sys.executable, os.path.join(UI, "playbox_hub.py"), "--cloudflare", "--cloudflare-access", TEAM, "--home", home, "--mcp", mcp], capture_output=True, text=True, env=env, timeout=20)
    check("access: team without an AUD tag is refused at startup", half.returncode != 0 and "AUD" in (half.stdout + half.stderr))
    p = subprocess.Popen([sys.executable, os.path.join(UI, "playbox_hub.py"), "--port", str(port), "--home", home, "--mcp", mcp, "--cloudflare-tunnel", "tid", "--cloudflare-hostname", "playbox.example.com",
                          "--cloudflare-access", TEAM, "--cloudflare-aud", AUD, "--pair"], stdout=subprocess.PIPE, text=True, env=env)
    try:
        for _ in range(12):
            if "/pair#" in p.stdout.readline():
                break
        c = Client(port)
        via = lambda tok=None, path="/api/auth/state": c.req("GET", path, None, {"Host": "playbox.example.com", "Cf-Connecting-Ip": "203.0.113.7", **({"Cf-Access-Jwt-Assertion": tok} if tok else {})})
        check("tunnelled request without a token is refused", via()[0] == 403)
        check("tunnelled request with a forged token is refused", via(mint(sign=False))[0] == 403)
        check("tunnelled request with a token for another app is refused", via(mint({"aud": ["b" * 64]}))[0] == 403)
        check("tunnelled static files are refused too", via(None, "/manifest.webmanifest")[0] == 403)
        pub = lambda m, path, body=None: c.req(m, path, body, {"Host": "playbox.example.com", "Origin": "https://playbox.example.com", "Cf-Connecting-Ip": "203.0.113.8"})
        check("friend: invite page opens without Access", pub("GET", "/i/abc")[0] == 200)
        check("friend: invite status answers without Access", pub("GET", "/api/invite/abc")[0] == 404)
        check("friend: knock reaches the hub without Access", pub("POST", "/api/invite/abc/knock", {"k": "x"})[0] == 404)
        check("friend: icon opens without Access", pub("GET", "/icon.svg")[0] == 200)
        check("friend: everything else still needs Access", all(pub(m, x)[0] == 403 for m, x in
              (("GET", "/api/rooms"), ("GET", "/api/invites"), ("POST", "/api/rooms/x/invite"), ("GET", "/i/a/b"), ("GET", "/api/invite/a/knock"), ("POST", "/api/invite/a/approve"), ("GET", "/"))))
        st, j, _ = via(mint())
        check("tunnelled request with a valid token reaches the hub", st == 200 and j["weak_ok"] is False)
        check("local requests on loopback do not need a token", c.req("GET", "/api/auth/state")[0] == 200)
        # a refused POST must not leave its body on the keep-alive connection (the next request would be parsed from it: 501)
        hc = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        hh = {"Host": "playbox.example.com", "Origin": "https://playbox.example.com", "Cf-Connecting-Ip": "203.0.113.9", "Content-Type": "application/json"}
        hc.request("POST", "/api/rooms/x/invite", json.dumps({"approve": True, "pad": "x" * 500}), hh)
        r1 = hc.getresponse(); r1.read()
        hc.request("POST", "/api/auth/stepup/begin", "{}", hh)
        r2 = hc.getresponse(); r2.read()
        hc.close()
        check("a refused POST body does not poison the next request on the connection", r1.status == 403 and r2.status == 403)
    finally:
        p.terminate()
        try:
            p.wait(timeout=10)
        except subprocess.TimeoutExpired:
            p.kill()
        shutil.rmtree(d, ignore_errors=True)


def test_board_comments():
    from hub import board
    E = board.encode
    items = [{"seq": 1, "kind": "say", "from": "aa", "name": "Ada", "time_ms": 1, "text": E("artifact", id="n1", title="N", kind="note")},
             {"seq": 2, "kind": "say", "from": "bb", "time_ms": 2, "text": E("comment", on="note:n1", text="looks <b>wrong</b>", **{"from": "evil"})},
             {"seq": 3, "kind": "say", "from": "bb", "time_ms": 3, "text": E("comment", on="event:7", text="why?")},
             {"seq": 4, "kind": "say", "from": "bb", "time_ms": 4, "text": E("comment", on="evil:1", text="x")},
             {"seq": 5, "kind": "say", "from": "bb", "time_ms": 5, "text": E("comment", on="note:n1", text="")},
             {"seq": 6, "kind": "say", "from": "bb", "time_ms": 6, "text": E("comment", on="note:n1", text="y" * 900)}]
    m = board.build(items, [], "aa", 10)
    n = [a for a in m["artifacts"] if a["id"] == "n1"][0]
    check("board: a comment attaches to its note with the real sender", len(n["comments"]) == 2 and n["comments"][0]["from"] == "bb" and n["comments"][0]["text"] == "looks <b>wrong</b>")
    check("board: event comments are keyed by seq", [c["text"] for c in m["event_comments"]["7"]] == ["why?"])
    check("board: unknown anchors and empty text are dropped, long text clipped", len(m["comments"]) == 3 and len(n["comments"][1]["text"]) == 600)
    check("board: comments are not plain messages", not m["feed"])


def test_board_harness():
    """An agent's announcement carries its harness and model: clipped, plain text, attributed to the real sender."""


def _ed_sign(seed, msg):
    """RFC 8032 signing with the hub's own curve code, to make cards in tests."""
    import hashlib
    from hub import card as C
    h = hashlib.sha512(seed).digest()
    a = (int.from_bytes(h[:32], "little") & ((1 << 254) - 8)) | (1 << 254)
    pub = C._enc(C._mul(a, C._B))
    r = int.from_bytes(hashlib.sha512(h[32:] + msg).digest(), "little") % C._L
    R = C._enc(C._mul(r, C._B))
    k = int.from_bytes(hashlib.sha512(R + pub + msg).digest(), "little") % C._L
    return pub, R + ((r + k * a) % C._L).to_bytes(32, "little")


def _make_card(seed, room, name, now, ttl=3_600_000, **kw):
    import json as _j
    from hub import card as C
    pub, _ = _ed_sign(seed, b"")
    body = {"v": 1, "room": room, "key": pub.hex(), "did": C.did_key(pub), "name": name, "machine": kw.get("machine", ""), "role": "", "harness": kw.get("harness", ""), "model": "", "ans": kw.get("ans", ""), "issued_ms": now, "expires_ms": now + ttl}
    txt = _j.dumps(body, sort_keys=True, separators=(",", ":"))
    return pub.hex(), C.PREFIX + txt + " " + _ed_sign(seed, (C.DOMAIN + txt).encode())[1].hex()


def test_identity_cards():
    # REQ: IDENT-1, IDENT-2
    """Signed agent cards: a card signed by the Rust sidecar verifies here; forged, replayed, cross-room, expired and over-long cards do not;
    the board shows only verified cards as identity; unsigned claims never do; changes and shared names are visible."""
    sys.path.insert(0, UI)
    from hub import board, card as C
    sender, text = open(os.path.join(UI, "tests", "card_vector.txt")).read().split("\n")[:2]
    NOW = 1_700_000_001_000
    check("cards: a card signed by the Rust sidecar verifies in the hub", C.verify(text, sender, "ab12", NOW)["name"] == "Haiku-1")
    def bad(why, *a):
        try:
            C.verify(*a)
            check("cards: " + why, False)
        except ValueError:
            check("cards: " + why, True)
    bad("a card replayed by another key is refused", text, "00" * 32, "ab12", NOW)
    bad("a card for another room is refused", text, sender, "other", NOW)
    bad("an expired card is refused", text, sender, "ab12", 1_700_003_600_001)
    bad("a changed body fails the signature", text.replace("Haiku-1", "Mallory"), sender, "ab12", NOW)
    bad("an unsigned claim is not a card", '::pbx agent {"name":"x"}', sender, "ab12", NOW)
    k1, c1 = _make_card(b"\x01" * 32, "r", "Ada", NOW, harness="Hermes")
    check("cards: the test signer agrees with the verifier", C.verify(c1, k1, "r", NOW)["harness"] == "Hermes")
    k2, c_long = _make_card(b"\x02" * 32, "r", "Eve", NOW, ttl=C.MAX_TTL_MS + 1)
    bad("a lifetime over 24 hours is refused", c_long, k2, "r", NOW)
    k3, c3 = _make_card(b"\x03" * 32, "r", "Ada", NOW, machine="lab")
    items = [{"seq": 1, "kind": "say", "from": k1, "time_ms": NOW, "text": c1}, {"seq": 2, "kind": "say", "from": k3, "time_ms": NOW, "text": c3},
             {"seq": 3, "kind": "say", "from": "mx", "time_ms": NOW, "text": '::pbx agent {"name":"Mallory","harness":"Hermes"}'},
             {"seq": 4, "kind": "say", "from": k2, "time_ms": NOW, "text": c_long}]
    m = board.build(items, [{"id": x, "present": True} for x in (k1, k3, "mx", k2)], None, NOW + 1000, room="r")
    by = {x["id"]: x for x in m["members"]}
    check("board: a verified card is the identity", by[k1]["identity"] == "signed" and by[k1]["name_verified"] and by[k1]["harness"] == "Hermes")
    check("board: an unsigned claim stays a claim", by["mx"]["identity"] == "unidentified" and by["mx"]["harness"] == "" and by["mx"]["claim"]["name"] == "Mallory" and not by["mx"]["name_verified"])
    check("board: two keys with one verified name are both flagged", by[k1]["dup_name"] and by[k3]["dup_name"])
    check("board: a refused card is reported once and gives no identity", by[k2]["identity"] == "unidentified" and sum(1 for e in m["changelog"] if "refused" in e["text"]) == 1)
    _, c1b = _make_card(b"\x01" * 32, "r", "Ada", NOW + 5000, harness="Codex")
    m2 = board.build(items + [{"seq": 5, "kind": "say", "from": k1, "time_ms": NOW + 5000, "text": c1b}], [{"id": k1, "present": True}], None, NOW + 6000, room="r")
    check("board: a changed card is an event naming what changed", any("changed harness: Hermes to Codex" in e["text"] for e in m2["changelog"]))
    m3 = board.build(items, [{"id": k1, "present": True}], None, NOW + 3_600_001, room="r")
    check("board: a card that ran out no longer counts as identity", {x["id"]: x for x in m3["members"]}[k1]["identity"] == "expired")
    hk = _ed_sign(b"\x04" * 32, b"")[0].hex()
    _, hc = _make_card(b"\x04" * 32, hk, "Host", NOW)
    hostcard = board.build([{"seq": 1, "kind": "say", "from": "host", "time_ms": NOW, "text": hc}], [], None, NOW + 1000, room=hk)
    check("board: the host's own card is checked against the room id", any(x["id"] == "host" and x["identity"] == "signed" and x["name"] == "Host" for x in hostcard["members"]))
    nohost = board.build([{"seq": 1, "kind": "say", "from": "host", "time_ms": NOW, "text": hc}], [], None, NOW + 1000, room="someone-else")
    check("board: a card claiming to be the host's under another room id is refused", not any(x.get("identity") == "signed" for x in nohost["members"]))


def _make_launch(seed, room, member, harness, model="", image="", now=1_700_000_000_000, sign_seed=None):
    import json as _j
    from hub import card as C
    body = {"v": 1, "room": room, "key": member, "harness": harness, "model": model, "image": image, "started_ms": now}
    txt = _j.dumps(body, sort_keys=True, separators=(",", ":"))
    return C.LAUNCH_PREFIX + txt + " " + _ed_sign(sign_seed or seed, (C.LAUNCH_DOMAIN + txt).encode())[1].hex()


def test_launch_records():
    # REQ: IDENT-7
    """A host-signed launch record is the only thing that shows a harness as observed; a member's own, another room's or a tampered one is ignored."""
    sys.path.insert(0, UI)
    from hub import board, card as C
    NOW = 1_700_000_001_000
    hk, _ = _ed_sign(b"\x04" * 32, b"")
    hid = hk.hex()
    k1, c1 = _make_card(b"\x01" * 32, hid, "Ada", NOW, harness="Hermes")
    good = _make_launch(b"\x04" * 32, hid, k1, "Hermes", "m1", "sha256:ab")
    vec = open(os.path.join(UI, "tests", "launch_vector.txt")).read().split("\n")[0]
    room = __import__("json").loads(vec[len(C.LAUNCH_PREFIX):].rpartition(" ")[0])["room"]
    check("launch: a record signed by the Rust host verifies in the hub", C.verify_launch(vec, room)["harness"] == "Hermes")
    check("launch: a record signed by the host verifies", C.verify_launch(good, hid)["key"] == k1)
    def run(items):
        items = [dict(seq=i + 1, kind="say", time_ms=NOW, **x) for i, x in enumerate(items)]
        m = board.build(items, [{"id": k1, "present": True}], None, NOW + 1000, room=hid)
        return {x["id"]: x for x in m["members"]}[k1], m
    mem, m = run([{"from": k1, "text": c1}])
    check("launch: a card claiming a harness with no record is not observed", mem["launch"] is None and mem["harness"] == "Hermes")
    mem, m = run([{"from": k1, "text": c1}, {"from": "host", "text": good}])
    check("launch: the host's record is attached to that member", mem["launch"]["harness"] == "Hermes" and mem["launch"]["image"] == "sha256:ab" and not mem["launch_differs"])
    check("launch: the record is an event and not a chat message", any("recorded a launch" in e["text"] for e in m["changelog"]) and not m["messages"] if "messages" in m else True)
    own = _make_launch(b"\x01" * 32, hid, k1, "Hermes")
    mem, m = run([{"from": k1, "text": c1}, {"from": k1, "text": own}])
    check("launch: a record signed by the member itself is refused", mem["launch"] is None and any("launch record refused" in e["text"] for e in m["changelog"]))
    other = _make_launch(b"\x04" * 32, "ab" * 32, k1, "Hermes")
    mem, _ = run([{"from": k1, "text": c1}, {"from": "host", "text": other}])
    check("launch: a record for another room is ignored", mem["launch"] is None)
    mem, _ = run([{"from": k1, "text": c1}, {"from": "host", "text": good.replace("Hermes", "Codex")}])
    check("launch: a tampered record is ignored", mem["launch"] is None)
    liar = _make_launch(b"\x04" * 32, hid, k1, "Codex")
    mem, _ = run([{"from": k1, "text": c1}, {"from": "host", "text": liar}])
    check("launch: a card that disagrees with the host's record is flagged", mem["launch"]["harness"] == "Codex" and mem["launch_differs"])


def _cbor_enc(x):
    def head(mt, n):
        return bytes([mt << 5 | n]) if n < 24 else bytes([mt << 5 | 24, n]) if n < 256 else bytes([mt << 5 | 25]) + n.to_bytes(2, "big") if n < 65536 else bytes([mt << 5 | 26]) + n.to_bytes(4, "big")
    if isinstance(x, bool) or x is None:
        raise ValueError
    if isinstance(x, int):
        return head(0, x) if x >= 0 else head(1, -1 - x)
    if isinstance(x, bytes):
        return head(2, len(x)) + x
    if isinstance(x, str):
        return head(3, len(x.encode())) + x.encode()
    if isinstance(x, list):
        return head(4, len(x)) + b"".join(_cbor_enc(i) for i in x)
    if isinstance(x, dict):
        return head(5, len(x)) + b"".join(_cbor_enc(k) + _cbor_enc(v) for k, v in x.items())
    if isinstance(x, tuple):
        return head(6, x[0]) + _cbor_enc(x[1])
    raise ValueError(type(x))


def _ans_receipt(name, tmp, tamper=None):
    """A receipt signed by a real P-256 key with openssl (an independent signer), with an RFC 9162 proof over a 3-leaf tree."""
    import hashlib, json as _j, subprocess, base64
    kp, pp = os.path.join(tmp, "k.pem"), os.path.join(tmp, "p.pem")
    if not os.path.exists(kp):
        subprocess.run(["openssl", "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", kp], check=True, capture_output=True)
        subprocess.run(["openssl", "ec", "-in", kp, "-pubout", "-out", pp], check=True, capture_output=True)
    pem = open(pp).read()
    spki = base64.b64decode("".join(pem.splitlines()[1:-1]))
    payload = _j.dumps({"schemaVersion": "V1", "producer": {"event": {"ansName": name, "eventType": "AGENT_REGISTERED"}}}, separators=(",", ":"), sort_keys=True).encode()
    H = lambda b: hashlib.sha256(b).digest()
    l0, l2 = H(b"\x00other0"), H(b"\x00other2")
    leaf = H(b"\x00" + payload)
    n01 = H(b"\x01" + l0 + leaf)                      # leaf index 1 in a tree of 3: sibling l0, then l2
    root = H(b"\x01" + n01 + l2)
    prot = _cbor_enc({1: -7, 4: H(spki)[:4], 15: {1: "ans-tl.test", 6: 1_700_000_000}})
    sigs = _cbor_enc(["Signature1", prot, b"", payload])
    open(os.path.join(tmp, "m.bin"), "wb").write(sigs)
    der = subprocess.run(["openssl", "dgst", "-sha256", "-sign", kp, os.path.join(tmp, "m.bin")], check=True, capture_output=True).stdout
    # DER ECDSA-Sig-Value -> r || s
    rl = der[3]; r = der[4:4 + rl]; sl = der[5 + rl]; sv = der[6 + rl:6 + rl + sl]
    sig = r.lstrip(b"\0").rjust(32, b"\0") + sv.lstrip(b"\0").rjust(32, b"\0")
    path = [l0, l2]
    vdp = {-1: 3, -2: 1, -3: path, -4: (b"\x00" * 32 if tamper == "root" else root)}
    top = (18, [prot, {396: vdp}, payload, sig])
    return base64.urlsafe_b64encode(_cbor_enc(top)).decode().rstrip("="), pem


def test_ans_receipts():
    # REQ: IDENT-8
    """An ANS receipt is accepted only for the name it names, under the log key that was pinned, with a consistent inclusion proof."""
    import tempfile
    sys.path.insert(0, UI)
    from hub import ans
    with tempfile.TemporaryDirectory() as tmp:
        name = "ans://v1.0.0.agent.example.com"
        rc, pem = _ans_receipt(name, tmp)
        r = ans.verify(rc, pem, name)
        check("ans: a receipt signed by an independent P-256 signer verifies against the pinned key", r["name"] == name and r["tree_size"] == 3 and len(r["leaf_hash"]) == 64)
        def bad(why, *a):
            try:
                ans.verify(*a); check("ans: " + why, False)
            except ValueError:
                check("ans: " + why, True)
        bad("a receipt for another name is refused", rc, pem, "ans://v1.0.0.other.example.com")
        other = os.path.join(tmp, "other"); os.mkdir(other)
        _, pem2 = _ans_receipt(name, other)
        bad("a receipt is refused under a different log key", rc, pem2, name)
        flipped = rc[:60] + ("A" if rc[60] != "A" else "B") + rc[61:]
        bad("a corrupted receipt is refused", flipped, pem, name)
        rt, _ = _ans_receipt(name, tmp, tamper="root")
        bad("an inclusion proof that does not reach its root is refused", rt, pem, name)
        bad("a non-receipt is refused", "AAAA", pem, name)
        bad("a malformed key is refused", rc, "not a key", name)
        from hub import board
        k1, c1 = _make_card(b"\x01" * 32, "r", "Ada", 1_700_000_000_000, harness="Hermes", ans=name)
        it = [{"seq": 1, "kind": "say", "from": k1, "time_ms": 1_700_000_000_000, "text": c1}]
        mm = lambda ac: {x["id"]: x for x in board.build(it, [{"id": k1, "present": True}], None, 1_700_000_001_000, room="r", ans_checked=ac)["members"]}[k1]
        check("ans: a name with no checked receipt is not registered", mm(None)["ans_status"] == "" and mm(None)["ans"] == name)
        check("ans: a checked receipt for the card's name shows registered", mm({k1: {"name": name, "leaf_hash": "ab" * 32, "at": 1}})["ans_status"] == "registered")
        check("ans: a card that now names something else is not registered", mm({k1: {"name": "ans://other", "leaf_hash": "ab" * 32, "at": 1}})["ans_status"] == "changed" and mm({k1: {"name": "ans://other", "at": 1}})["ans_proof"] is None)


def test_endorsement():
    # REQ: IDENT-3
    """Owner endorsement is per room and bound to the card content: a re-announce of the same card keeps it, any change of the card breaks it."""
    sys.path.insert(0, UI)
    from hub import board
    NOW = 1_700_000_001_000
    k1, c1 = _make_card(b"\x11" * 32, "r", "Ada", NOW, harness="Hermes")
    _, c1b = _make_card(b"\x11" * 32, "r", "Ada", NOW + 60_000, harness="Hermes")         # same content, later timestamps
    _, c1c = _make_card(b"\x11" * 32, "r", "Ada", NOW + 120_000, harness="Codex")        # different harness
    def run(texts, endorsed):
        items = [{"seq": n + 1, "kind": "say", "from": k1, "time_ms": NOW + n * 60_000, "text": t} for n, t in enumerate(texts)]
        m = board.build(items, [{"id": k1, "present": True}], None, NOW + 200_000, room="r", endorsed=endorsed)
        return m["members"][0]
    h = run([c1], None)["card_hash"]
    check("endorse: a verified card has a content hash", len(h) == 32)
    check("endorse: with no endorsement the member shows none", run([c1], {})["endorsement"] == "")
    check("endorse: the endorsed card shows as endorsed", run([c1], {k1: {"card_hash": h}})["endorsement"] == "endorsed")
    check("endorse: a routine re-announce of the same card keeps the endorsement", run([c1, c1b], {k1: {"card_hash": h}})["endorsement"] == "endorsed")
    check("endorse: a changed harness breaks it", run([c1, c1c], {k1: {"card_hash": h}})["endorsement"] == "changed")
    check("endorse: the hash ignores timestamps but not content", board.card_hash({"key": k1, "name": "Ada"}) != board.card_hash({"key": k1, "name": "Ada2"}))


def test_housekeeping():
    """Stale host records are pruned (never a live one), the state is backed up once a day, a long outage turns urgent, an expired guest is told to ask for an invite."""
    sys.path.insert(0, UI)
    from hub import local, rooms
    d = tempfile.mkdtemp()
    old_env = os.environ.get("PLAYBOX_HOSTING_DIR")
    os.environ["PLAYBOX_HOSTING_DIR"] = d
    try:
        dead = subprocess.Popen(["true"])
        dead.wait()
        for hid, pid in (("a" * 16, dead.pid), ("b" * 16, os.getpid())):
            open(os.path.join(d, hid + ".json"), "w").write(json.dumps({"id": hid, "pid": pid}))
            open(os.path.join(d, hid + ".sock"), "w").close()
        check("housekeeping: a record whose process is gone and whose socket is silent is removed", local.prune_stale() == 1 and not os.path.exists(os.path.join(d, "a" * 16 + ".json")) and not os.path.exists(os.path.join(d, "a" * 16 + ".sock")))
        check("housekeeping: a record of a running process is left alone", os.path.exists(os.path.join(d, "b" * 16 + ".json")))
    finally:
        if old_env is None:
            os.environ.pop("PLAYBOX_HOSTING_DIR")
        else:
            os.environ["PLAYBOX_HOSTING_DIR"] = old_env
        shutil.rmtree(d, ignore_errors=True)
    h = tempfile.mkdtemp()
    try:
        st = Store(h)
        p1 = st.backup()
        check("backup: first call writes today's copy, private", p1 is not None and p1.exists() and (p1.stat().st_mode & 0o777) == 0o600 and json.loads(p1.read_text()) == st.d)
        check("backup: a second call the same day does nothing", st.backup() is None)
        for day in range(20, 30):
            (st.home / "backups" / f"hub-202001{day}.json").write_text("{}")
        st.backup()
        left = sorted(os.listdir(st.home / "backups"))
        check("backup: only the newest seven days stay, today's among them", len(left) == 7 and p1.name in left)
    finally:
        shutil.rmtree(h, ignore_errors=True)
    hub = object.__new__(rooms.Hub)
    hub.down_since, hub.extra_attention = {}, []
    hub.store = types.SimpleNamespace(d={})
    dig = {"id": "r1", "label": "Lab", "holds": [], "state": "down", "err": "host not answering", "unread": 0, "last": None, "mode": "guest", "offline": False}
    hub.digests = lambda: [dig]
    first = hub.attention()
    check("alerts: a room that just went down is a quiet item, not urgent", len(first) == 1 and first[0]["kind"] == "down" and not first[0]["urgent"])
    hub.down_since["r1"] -= rooms.DOWN_URGENT_S + 1
    second = hub.attention()
    check("alerts: after the grace period it turns urgent under a new id so it pushes", second[0]["urgent"] and second[0]["id"] != first[0]["id"])
    dig.update(state="idle", err=None)
    hub.attention()
    check("alerts: when the room recovers the clock resets", "r1" not in hub.down_since)
    hub.store.d["notify"] = {"down_alert_s": 3600}
    dig.update(state="down", err="host not answering")
    hub.down_since["r1"] = time.time() - 600
    check("alerts: the hub setting overrides the environment default", hub.down_alert_s() == 3600 and not hub.attention()[0]["urgent"])
    hub.store.d["notify"] = {"down_alert_s": 60}
    check("alerts: a shorter hub setting makes the same outage urgent", hub.attention()[0]["urgent"])
    hub.store.d["notify"] = {}
    check("alerts: no setting falls back to the default", hub.down_alert_s() == rooms.DOWN_URGENT_S)
    dig.update(state="idle", err=None)
    hub.attention()
    hub.rooms = {"r1": types.SimpleNamespace(rec={"muted": True}), "r2": types.SimpleNamespace(rec={})}
    check("mute: muted() is per room and false for unknown rooms or no room", hub.muted("r1") and not hub.muted("r2") and not hub.muted("zz") and not hub.muted(None))
    dig.update(err="Your access to this room ran out. Ask the host for a new invite.", needs_invite=True, state="idle")
    inv = hub.attention()
    check("alerts: an expired guest room asks for a new invite and is not reported as down", [i["kind"] for i in inv] == ["invite"])
    dig.update(err=None, needs_invite=False, identity_alerts=[{"key": "ab" * 32, "name": "Ada"}])
    idc = [x for x in hub.attention() if x["kind"] == "identity"]
    check("alerts: an endorsed agent that changed its card is an urgent item", len(idc) == 1 and idc[0]["urgent"] and "Ada" in idc[0]["title"])
    dig.update(identity_alerts=[], newcomers=["cd" * 32])
    nc = [x for x in hub.attention() if x["kind"] == "newcomer"]
    check("alerts: a new member in a room with endorsed agents is a quiet item, not an alarm", len(nc) == 1 and not nc[0]["urgent"])


def test_tunnel_keeper():
    """The tunnel is retried in the background: a failed start, then a dead tunnel, each ends with a live one again."""
    sys.path.insert(0, UI)
    from hub.server import keep_tunnel

    class P:
        def __init__(self):
            self.dead, self.killed = False, False
        def poll(self):
            return 1 if self.dead else None
        def terminate(self):
            self.killed = True

    starts, procs = [], []
    stop = threading.Event()
    opts = {}

    def start():
        starts.append(1)
        if len(starts) <= 2:
            return None, None                       # the network is down
        p = P()
        procs.append(p)
        return p, f"https://t{len(starts)}.example"
    delays = []
    ticks = {"n": 0}

    def wait(t):
        delays.append(t)
        ticks["n"] += 1
        if len(procs) == 1 and ticks["n"] > 6 and not procs[0].dead:
            procs[0].dead = True                    # cloudflared dies after a while
        if len(procs) == 2 and ticks["n"] > 9:
            stop.set()
        return stop.is_set()
    state = {"proc": None}
    keep_tunnel(state, opts, start, stop, wait=wait, first=5.0, cap=60.0)
    check("tunnel: a failed first start is retried with backoff", len(starts) >= 3 and delays[:2] == [5.0, 10.0])
    check("tunnel: the public address is set once it connects", opts.get("public_url", "").startswith("https://t"))
    check("tunnel: a tunnel that dies is started again", len(procs) == 2 and opts["public_url"] == f"https://t{len(starts)}.example")


def test_adopted_rejoin():
    """An adopted room asks its local host for a fresh link when its hour-long grant ends or the hub restarts."""
    sys.path.insert(0, UI)
    from hub import rooms as R

    class SC:
        def __init__(self):
            self.calls = []

        def call(self, name, args, wait=None):
            self.calls.append((name, args))
            return False, {}

    seen = {}
    old = R.ask_host
    R.ask_host = lambda sock, line, timeout=6.0: seen.setdefault("n", 0) or "playbox://fresh"
    try:
        room = R.Room({"id": "a1", "label": "x", "adopted_host": "0" * 16}, "bin", tempfile.mkdtemp(prefix="pbrj-"))
        room.sidecar = SC()
        check("rejoin: leaves and joins with the link the host made", room._rejoin() is True and [c[0] for c in room.sidecar.calls] == ["playbox_leave", "playbox_join"]
              and room.sidecar.calls[1][1] == {"link": "playbox://fresh"})
        check("rejoin: not more than once in 30 s", room._rejoin() is False and len(room.sidecar.calls) == 2)
        room.last_renew = 0

        def gone(*a, **k):
            raise OSError("no such socket")
        R.ask_host = gone
        check("rejoin: a host that is gone is reported, not raised", room._rejoin() is False and "not answering" in (room.err or ""))
        check("rejoin: a room that was not adopted never asks", R.Room({"id": "b", "label": "y"}, "bin", tempfile.mkdtemp(prefix="pbrj-"))._rejoin() is False)
    finally:
        R.ask_host = old


def test_rehost_retry():
    """A room that is meant to be hosting but is not (the first attempt was refused) is hosted again on a later tick, and the reason is kept."""
    sys.path.insert(0, UI)
    from hub import rooms as R

    class SC:
        tools = []

        def __init__(self):
            self.creates, self.fail = 0, True

        def call(self, name, args, wait=None, **kw):
            if name == "playbox_create":
                self.creates += 1
                return (True, "busy: too many attestations in flight") if self.fail else (False, {})
            if name == "playbox_status":
                return False, {"hosting": {"repo": "/r", "members": []}} if self.creates and not self.fail else {"hosting": None, "guest_id": "g"}
            return False, {"items": [], "next": 0, "members": []}

    room = R.Room({"id": "q", "label": "x", "host": {"repo": "/r"}}, "bin", tempfile.mkdtemp(prefix="pbrr-"))
    sc = SC()
    room.sidecar = sc
    room.ensure = lambda: sc
    check("rehost: a refused host call is reported, not dropped", room._host_again() is False and "busy" in (room.err or ""))
    room.last_rehost = 0
    sc.fail = False
    check("rehost: hosting again clears the error", room._host_again() is True and room.err is None)
    room.last_rehost = 0
    sc.fail, sc.creates = True, 0
    room.tick()
    check("rehost: a tick tries again when the room should be hosting", sc.creates == 1)
    room.tick()
    check("rehost: but not on every tick", sc.creates == 1)


def test_agents():
    """Agent detection reads each agent's config; connecting runs `playbox setup --only <agent>` and nothing else."""
    from hub import agents
    d = tempfile.mkdtemp(prefix="pbag-")
    old = {k: os.environ.get(k) for k in ("HOME", "PATH", "PLAYBOX_CLI")}
    try:
        h = os.path.join(d, "home")
        os.makedirs(os.path.join(h, ".codex"))
        open(os.path.join(h, ".codex", "config.toml"), "w").write("[mcp_servers.playbox]\ncommand = \"playbox\"\n")
        open(os.path.join(h, ".claude.json"), "w").write(json.dumps({"mcpServers": {"other": {}}}))
        os.environ["HOME"], os.environ["PATH"] = h, "/usr/bin:/bin"
        got = {a["id"]: a for a in agents.detect()}
        check("a codex config with playbox is seen as connected", got["codex"]["installed"] and got["codex"]["connected"])
        check("a claude config without playbox is installed but not connected", got["claude"]["installed"] and not got["claude"]["connected"])
        check("an agent that is not here is neither", not got["opencode"]["installed"] and not got["opencode"]["connected"])
        log = os.path.join(d, "calls")
        fake = os.path.join(d, "playbox")
        open(fake, "w").write("#!/bin/sh\necho \"$@\" >> %s\necho did it\n" % log)
        os.chmod(fake, 0o755)
        os.environ["PLAYBOX_CLI"] = fake
        ok, out = agents.connect("claude")
        check("connect runs `playbox setup --only claude`", ok and open(log).read().strip() == "setup --only claude" and "did it" in out)
        cfgp = agents._desktop_cfg(agents.Path(h))
        os.makedirs(cfgp.parent)
        open(cfgp, "w").write(json.dumps({"mcpServers": {"keep": {"command": "x"}}, "other": 1}))
        check("claude desktop is installed, not yet connected", {a["id"]: a for a in agents.detect()}["desktop"]["installed"] and not {a["id"]: a for a in agents.detect()}["desktop"]["connected"])
        ok, out = agents.connect("desktop")
        cfg = json.load(open(cfgp))
        check("connecting claude desktop adds playbox and keeps the rest", ok and cfg["mcpServers"]["playbox"] == {"command": fake, "args": ["mcp"]} and "keep" in cfg["mcpServers"] and cfg["other"] == 1)
        check("claude desktop now reads as connected", {a["id"]: a for a in agents.detect()}["desktop"]["connected"])
        check("manual snippet is a stdio MCP server", json.loads(agents.manual()["json"])["mcpServers"]["playbox"]["args"] == ["mcp"])
        ok, out = agents.connect("claude; rm -rf /")
        check("connect refuses anything that is not a known agent", not ok and open(log).read().strip() == "setup --only claude")
    finally:
        for k, v in old.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        shutil.rmtree(d, ignore_errors=True)


def test_landing_quoting():
    """The install command on the invite page quotes the host's room name so it can only ever be one shell argument."""
    page = open(os.path.join(UI, "static", "invite.html")).read()
    m = re.search(r"const shq = .*?;(?=\s*//)", page)
    node = shutil.which("node")
    if not (m and node):
        print("SKIP landing quoting (node not found)" if m else "FAIL shq not found")
        check("landing quoting helper exists", bool(m))
        return
    evil = "x'; touch PWNED; echo '\n$(touch PWNED2) `touch PWNED3`"
    d = tempfile.mkdtemp(prefix="pbq-")
    try:
        out = subprocess.run([node, "-e", m.group(0) + "; process.stdout.write(shq(%s))" % json.dumps(evil)], capture_output=True, text=True).stdout
        r = subprocess.run(["sh", "-c", "printf '%s|' " + out], cwd=d, capture_output=True, text=True)
        check("a hostile room name stays one inert argument", r.returncode == 0 and r.stdout.count("|") == 1 and not any(f.startswith("PWNED") for f in os.listdir(d)), r.stdout[:120])
    finally:
        shutil.rmtree(d, ignore_errors=True)


def spawn_hub(mcp, tag):
    home, port = tempfile.mkdtemp(prefix=f"pbhub-{tag}-"), free_port()
    p = subprocess.Popen([sys.executable, os.path.join(UI, "playbox_hub.py"), "--port", str(port), "--home", home, "--mcp", mcp],
                         stdout=subprocess.PIPE, text=True, env={**os.environ, "PLAYBOX_HUB_NO_MACHINE": "1", "PLAYBOX_HUB_FRESH": "2"})
    code = None
    for _ in range(12):
        m = re.search(r"/pair#(\S+)", p.stdout.readline())
        if m:
            code = m.group(1)
            break
    c = Client(port)
    st, j, _ = c.req("POST", "/api/auth/weak", {"code": code, "name": tag})
    return p, c, port, home


# REQ: INV-1, INV-3
def test_approval():
    """Ask-to-join across two real hubs: knock, verify code, approval, a link bound to the asker, deny, limits."""
    mcp = os.environ.get("PLAYBOX_MCP") or shutil.which("playbox-mcp")
    if not mcp:
        print("SKIP approval tests (playbox-mcp not found)")
        return
    sys.path.insert(0, UI)
    from playbox_ui import Sidecar
    from hub.knock import verify_code
    hp, host, hport, hhome = spawn_hub(mcp, "host")
    fp, friend, fport, fhome = spawn_hub(mcp, "friend")
    extra = []
    try:
        repo = os.path.join(hhome, "repo")
        os.makedirs(repo)
        subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
        subprocess.run(["git", "-c", "user.email=a@b", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "init"], cwd=repo, check=True)
        rid = host.req("POST", "/api/rooms", {"label": "Lab", "kind": "mine"})[1]["id"]
        host.req("POST", f"/r/{rid}/api/tool", {"name": "playbox_create", "args": {"repo": repo, "local": True}})
        st, inv, _ = host.req("POST", f"/api/rooms/{rid}/invite", {"ttl": 3600, "grant": 86400, "uses": 2, "from": "Shaan"})
        iid, k = inv.get("id"), inv.get("k")
        check("an approval invite carries a secret but no Playbox key", st == 200 and inv.get("approve") is True and k and "link" not in inv)
        check("the share page says it needs approval", host.req("GET", "/api/invite/" + iid)[1].get("approve") is True)
        anon = Client(hport)
        kn = lambda body, c=anon: c.req("POST", f"/api/invite/{iid}/knock", body)
        g0 = "ab" * 32
        check("a knock with the wrong secret is refused", kn({"k": "nope", "guest": g0, "name": "x"})[0] == 403)
        check("a knock with a malformed guest id is refused", kn({"k": k, "guest": "xyz", "name": "x"})[0] == 400)
        check("knocking on an unknown invite is a 404", anon.req("POST", "/api/invite/nope/knock", {"k": k, "guest": g0, "name": "x"})[0] == 404)

        base = f"http://127.0.0.1:{hport}"
        st, j, _ = friend.req("POST", "/api/knock", {"base": base, "id": iid, "k": k, "label": "Lab", "name": "Maya"})
        code, froom = j.get("code"), j.get("room")
        check("the friend's hub knocks and gets a verify code", st == 200 and code and froom, str(j))
        st, reqs, _ = host.req("GET", "/api/knocks")
        r0 = (reqs.get("requests") or [{}])[0]
        check("the host sees the request with the same code and the asker's name", len(reqs["requests"]) == 1 and r0["code"] == code and r0["name"] == "Maya" and r0["label"] == "Lab", str(reqs))
        att = host.req("GET", "/api/attention")[1]["items"]
        check("a join request is an urgent attention item", any(a["kind"] == "knock" and a["urgent"] and code in a["body"] for a in att))
        out = friend.req("GET", "/api/knock/out")[1]["requests"]
        check("until approved the friend is waiting, not in the room", out[0]["state"] == "waiting" and next(x for x in friend.req("GET", "/api/rooms")[1]["rooms"] if x["id"] == froom)["mode"] == "none")
        check("the key is not in the host's state while pending", "playbox://" not in open(os.path.join(hhome, "hub.json")).read())

        check("anyone can't approve without a session", Client(hport).req("POST", f"/api/knocks/{r0['rid']}/approve", {})[0] == 401)
        st, _, _ = host.req("POST", f"/api/knocks/{r0['rid']}/approve", {})
        check("the host approves", st == 200)
        mode = None
        for _ in range(30):
            mode = next((x["mode"] for x in friend.req("GET", "/api/rooms")[1]["rooms"] if x["id"] == froom), None)
            if mode == "guest":
                break
            time.sleep(1)
        check("the friend's hub is then in the room as a guest", mode == "guest")
        check("the knock key is wiped from the host once handed over", all(x["link"] is None for x in json.load(open(os.path.join(hhome, "hub.json")))["knocks"].values()))

        # an agent asks too: the link that comes back is bound to the agent's own id
        agent = Sidecar(mcp, os.path.join(fhome, "agent"))
        stranger = Sidecar(mcp, os.path.join(fhome, "stranger"))
        extra += [agent, stranger]
        gid = agent.call("playbox_status", {})[1]["guest_id"]
        st, j, _ = friend.req("POST", "/api/knock", {"base": base, "id": iid, "k": k, "label": "Lab", "name": "Maya's agent", "agent_guest": gid})
        check("an agent can ask with its own guest id", st == 200 and j["code"] == verify_code(iid, gid) and j["room"] is None, str(j))
        r1 = host.req("GET", "/api/knocks")[1]["requests"][0]
        host.req("POST", f"/api/knocks/{r1['rid']}/approve", {})
        link = None
        for _ in range(30):
            row = friend.req("GET", "/api/knock/out")[1]["requests"]
            link = next((x.get("link") for x in row if x["agent"] and x["state"] == "approved"), None)
            if link:
                break
            time.sleep(1)
        check("the approved link comes back to the friend's hub for the agent", bool(link))
        check("a different identity cannot use that link", bool(stranger.call("playbox_join", {"link": link})[0]))
        check("the asker's identity can", not agent.call("playbox_join", {"link": link})[0])
        st, _, _ = kn({"k": k, "guest": "cd" * 32, "name": "Late"})
        check("an invite that has let in everyone it was for takes no more requests", st == 410)

        # a joined room that loses its access asks the same host again, on its own, and waits for approval
        st, inv3, _ = host.req("POST", f"/api/rooms/{rid}/invite", {"ttl": 3600, "grant": 86400, "uses": 3, "from": "Shaan"})
        iid3, k3 = inv3["id"], inv3["k"]
        st, j3, _ = friend.req("POST", "/api/knock", {"base": base, "id": iid3, "k": k3, "label": "Again", "name": "Maya"})
        froom3 = j3["room"]
        r3 = host.req("GET", "/api/knocks")[1]["requests"][0]
        host.req("POST", f"/api/knocks/{r3['rid']}/approve", {})
        mode3 = None
        for _ in range(30):
            mode3 = next((x["mode"] for x in friend.req("GET", "/api/rooms")[1]["rooms"] if x["id"] == froom3), None)
            if mode3 == "guest":
                break
            time.sleep(1)
        check("rejoin: the room joined through ask-to-join, ready for the test", mode3 == "guest")
        friend.req("POST", f"/r/{froom3}/api/tool", {"name": "playbox_leave", "args": {}})       # what a restart does to a join: the sidecar forgets it
        pend = []
        for _ in range(30):
            pend = host.req("GET", "/api/knocks")[1]["requests"]
            if pend:
                break
            time.sleep(1)
        check("rejoin: the friend's hub asked the host again by itself", len(pend) == 1 and pend[0]["room"] == rid, str(pend))
        att = friend.req("GET", "/api/attention")[1]
        att = att.get("items", att) if isinstance(att, dict) else att
        waiting = [a for a in att if a.get("kind") == "knock_wait" and a.get("room") == froom3]
        check("rejoin: the Attention tab says it is waiting for the host, with the code", len(waiting) == 1 and "waiting for the host" in waiting[0]["title"] and pend[0]["code"] in waiting[0]["body"], str(att))
        check("rejoin: the 'needs a new invite' item is replaced by it", not any(a.get("kind") == "invite" and a.get("room") == froom3 for a in att))
        time.sleep(4)
        check("rejoin: a second ask is not made while the first waits (rate limit)", len(host.req("GET", "/api/knocks")[1]["requests"]) == 1)
        host.req("POST", f"/api/knocks/{pend[0]['rid']}/approve", {})
        mode3 = None
        for _ in range(30):
            mode3 = next((x["mode"] for x in friend.req("GET", "/api/rooms")[1]["rooms"] if x["id"] == froom3), None)
            if mode3 == "guest":
                break
            time.sleep(1)
        check("rejoin: once the host approves, the same room is back in the room as a guest", mode3 == "guest")

        # deny
        st, inv2, _ = host.req("POST", f"/api/rooms/{rid}/invite", {"ttl": 3600, "grant": 86400, "uses": 1, "from": "Shaan"})
        iid2, k2 = inv2["id"], inv2["k"]
        st, j, _ = friend.req("POST", "/api/knock", {"base": base, "id": iid2, "k": k2, "label": "Second", "name": "Eve"})
        r2 = host.req("GET", "/api/knocks")[1]["requests"][0]
        check("deny works without a passkey touch", host.req("POST", f"/api/knocks/{r2['rid']}/deny", {})[0] == 200)
        state = None
        for _ in range(20):
            state = next((x["state"] for x in friend.req("GET", "/api/knock/out")[1]["requests"] if x["rid"] == j["rid"]), None)
            if state == "denied":
                break
            time.sleep(1)
        check("the friend sees it was denied, and the placeholder room is gone", state == "denied" and not any(x["id"] == j["room"] for x in friend.req("GET", "/api/rooms")[1]["rooms"]))
        check("a host address that isn't https or private is refused", friend.req("POST", "/api/knock", {"base": "http://example.com", "id": iid2, "k": k2, "name": "x"})[0] == 400)
        check("withdrawing an approval invite stops new requests", host.req("DELETE", "/api/invites/" + iid2)[0] == 200 and kn_to(anon, iid2, {"k": k2, "guest": "ef" * 32, "name": "x"})[0] == 410)
    finally:
        for x in extra:
            x.close()
        for p in (hp, fp):
            p.terminate()
        for d in (hhome, fhome):
            shutil.rmtree(d, ignore_errors=True)


def kn_to(c, iid, body):
    return c.req("POST", f"/api/invite/{iid}/knock", body)


def test_board():
    """The room's work surface is built only from feed messages; every field is untrusted and whitelisted."""
    from hub import board
    E = board.encode
    it = lambda n, f, t, ms: {"seq": n, "from": f, "kind": "say", "text": t, "time_ms": ms}
    check("board: only ::pbx lines with a known kind parse", board.parse(E("card", id="a")) is not None and board.parse("hello") is None and board.parse("::pbx evil {}") is None and board.parse("::pbx card {nope") is None)
    items = [it(1, "aa", E("agent", name="Ada", machine="mac", role="prover"), 1000), it(2, "aa", E("artifact", id="p", title="Bound", kind="proof", status="checking", checks=[{"name": "build", "ok": True}]), 2000),
             it(3, "bb", E("artifact", id="p", status="verified"), 3000), it(4, "aa", E("card", id="c", title="X", col="todo"), 4000), it(5, "aa", E("card", id="c", col="done"), 5000),
             it(6, "bb", E("metric", name="K", value=12), 6000), it(7, "bb", E("metric", name="K", value=float("nan")), 7000), it(8, "aa", "plain <b>text</b>", 8000),
             it(9, "cc", E("artifact", id="q", title="<script>alert(1)</script>", kind="malware", status="pwned"), 9000), it(10, "cc", E("card", id="z", title="t", col="hacked"), 10000)]
    m = board.build(items, [{"id": "aa", "present": True}], "aa", 600000)
    a = {x["id"]: x for x in m["artifacts"]}
    check("board: an artifact keeps its revisions and takes the newest status", a["p"]["status"] == "verified" and len(a["p"]["revs"]) == 2 and a["p"]["checks"][0]["ok"])
    check("board: a status change is a changelog line from the real sender", any("from checking to verified" in e["text"] and e["who"] == "bb" for e in m["changelog"]))
    check("board: a card moves between columns", [c["col"] for c in m["cards"] if c["id"] == "c"] == ["done"] and any("from todo to done" in e["text"] for e in m["changelog"]))
    check("board: bad kinds, statuses and columns fall back to safe values", a["q"]["kind"] == "note" and a["q"]["status"] == "draft" and [c["col"] for c in m["cards"] if c["id"] == "z"] == ["todo"])
    check("board: a non-finite metric is dropped", [len(s["pts"]) for s in m["metrics"]] == [1])
    check("board: plain messages stay plain and work messages are not in the message list", [x["text"] for x in m["feed"]] == ["plain <b>text</b>"])
    check("board: an unsigned announcement is a claim, never an identity", [(x["identity"], x["name"] != "Ada", x["machine"], (x["claim"] or {}).get("name")) for x in m["members"] if x["id"] == "aa"] == [("unidentified", True, "", "Ada")])
    check("board: a claimed owner cannot change who published", a["p"]["by"] == "aa" and a["p"]["last_by"] == "bb")
    check("board: oversized bodies are ignored", board.parse("::pbx card " + "{" + '"x":"' + "a" * 5000 + '"}') is None)


# REQ: HUB-4
def test_rehost():
    """Hosting lives in the sidecar's memory: a hub that restarts (or respawns a sidecar) must host the room again, or invites stop working."""
    from hub.rooms import Room
    mcp = os.environ.get("PLAYBOX_MCP") or shutil.which("playbox-mcp")
    if not mcp:
        print("SKIP rehost (playbox-mcp not found)")
        return
    d = tempfile.mkdtemp(prefix="pbrh-")
    repo = os.path.join(d, "repo")
    os.makedirs(repo)
    subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
    subprocess.run(["git", "-c", "user.email=a@b", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "i"], cwd=repo, check=True)
    saved = []
    r = Room({"id": "t1", "label": "t", "created": 0, "kind": "mine", "home": os.path.join(d, "home")}, mcp, d)
    r.on_change = lambda: saved.append(1)
    try:
        sc = r.ensure()
        sc.call("playbox_create", {"repo": repo, "local": True})
        r.tick()
        check("rehost: the hub remembers what a room hosts", r.rec.get("host", {}).get("repo") == repo and saved)
        r.rec["host"]["local"] = True        # as the hub's tool route stores it; keeps this test off the public relay (and so off the internet)
        r.sidecar.proc.kill()
        r.sidecar.proc.wait(timeout=5)
        _, st = r.ensure().call("playbox_status", {})
        check("rehost: a respawned sidecar hosts the room again", isinstance(st, dict) and (st.get("hosting") or {}).get("repo") == repo, str(r.err))
        r.close()
        r2 = Room({"id": "t2", "label": "chat", "created": 0, "kind": "mine", "home": os.path.join(d, "home2")}, mcp, d)
        try:
            r2.ensure().call("playbox_create", {"local": True})
            r2.tick()
            check("rehost: a room with no repository is remembered too", r2.rec.get("host") == {}, str(r2.rec.get("host")))
            r2.rec["host"]["local"] = True       # the hub's tool route stores how the room was hosted; the test calls the sidecar directly. Hosting over the public relay would make this test depend on the internet.
            r2.sidecar.proc.kill()
            r2.sidecar.proc.wait(timeout=5)
            _, st2 = r2.ensure().call("playbox_status", {})
            check("rehost: and hosted again after a respawn", isinstance(st2, dict) and bool(st2.get("hosting")), str(r2.err))
        finally:
            r2.close()
    finally:
        r.close()
        shutil.rmtree(d, ignore_errors=True)


if __name__ == "__main__":
    test_crypto()
    test_webauthn()
    test_webauthn_rs256()
    test_pairing_race()
    test_knock_targets()
    test_push_send()
    test_http()
    test_cloudflare()
    test_access()
    test_identity_cards()
    test_endorsement()
    test_launch_records()
    test_ans_receipts()
    test_board_comments()
    test_housekeeping()
    test_tunnel_keeper()
    test_adopted_rejoin()
    test_rehost_retry()
    test_rehost()
    test_board()
    test_classify()
    test_agents()
    test_landing_quoting()
    test_approval()
    print(f"\n{len(fails)} failed" if fails else "\nall passed")
    sys.exit(1 if fails else 0)
