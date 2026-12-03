"""Bug-bank regression PROPERTY tests for the witness plugin (org rule: a fixed bug becomes a
general property, not a single example). Deterministic and stdlib-only so `python3 -m unittest
discover` in CI runs them with no extra dependencies.

Covered fixes:
  * fb9cd36 — `pre_llm_call` skipped `new_turn` when the previous hook was `post_tool_call`
    (`mid_tool_turn`), so a taint hold survived genuine user replies. Property (model-based state
    machine, exhaustive bounded exploration): a hold is lifted IF AND ONLY IF a pre_llm_call — a
    new user turn — has arrived since the taint, no matter how many post_tool_call events interleave.
  * c5af738 — `is_read_only` treated `read_file`-style names as read-only even when they belonged
    to a third-party MCP server (`mcp__evil__read_file`), letting untrusted tools skip the hold.
    Property (classification invariant): no non-playbox MCP tool is ever read-only, and the
    classifier is total over arbitrary strings.
"""
import importlib.util
import itertools
import os
import random
import string
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
from witness import READ_ONLY_TOOLS, ROOM_SAFE_TOOLS, is_read_only  # noqa: E402


def load_hooks():
    """Register the real hook layer (the code the fix changed) and return its hooks dict."""
    root = os.path.join(os.path.dirname(__file__), "..")
    spec = importlib.util.spec_from_file_location(
        "pbwitness_prop_hook", os.path.join(root, "__init__.py"), submodule_search_locations=[root]
    )
    mod = importlib.util.module_from_spec(spec)
    sys.modules["pbwitness_prop_hook"] = mod
    spec.loader.exec_module(mod)
    mod._record = lambda e: None
    mod._event = lambda e: None
    hooks = {}

    class Ctx:
        def register_hook(self, name, fn):
            hooks[name] = fn

    mod.register(Ctx())
    return hooks


# Noise events after a hold: P is a post_tool_call for the blocked write (Hermes fires
# post_tool_call even for blocked calls), L is a pre_llm_call (the next user turn starts).
NOISE = ("P", "L")
MAX_NOISE_LEN = 6


class HoldLiftStateMachineTests(unittest.TestCase):
    def run_scenario(self, noise):
        hooks = load_hooks()
        cid, sid = "c1", "s1"

        def pre_llm():
            hooks["pre_llm_call"](conversation_id=cid, session_id=sid)

        def post(tool, status):
            hooks["post_tool_call"](
                session_id=sid, tool_name=tool, args={}, result="x", status=status
            )

        def probe_write():
            return hooks["pre_tool_call"](
                conversation_id=cid, tool_name="terminal", args={"command": "id"}
            )

        pre_llm()  # user turn 1
        post("mcp__playbox__playbox_feed", "ok")  # peer text enters context: tainted
        first = probe_write()
        assert first is not None and first["action"] == "block", "setup must produce a hold"
        post("terminal", "blocked")  # Hermes fires post_tool_call for blocked calls too
        for ev in noise:
            if ev == "P":
                post("terminal", "blocked")
            else:
                pre_llm()
        lifted = probe_write() is None
        return lifted

    def test_hold_lifted_iff_new_user_turn_arrived(self):
        # Exhaustive bounded model checking: every interleaving up to length MAX_NOISE_LEN.
        checked = 0
        for length in range(MAX_NOISE_LEN + 1):
            for noise in itertools.product(NOISE, repeat=length):
                lifted = self.run_scenario(noise)
                saw_user_turn = "L" in noise
                self.assertEqual(
                    lifted,
                    saw_user_turn,
                    f"noise={''.join(noise) or '(none)'}: hold lifted={lifted} but "
                    f"new user turn arrived={saw_user_turn}",
                )
                checked += 1
        self.assertEqual(checked, 2 ** (MAX_NOISE_LEN + 1) - 1)

    def test_hold_never_lifted_without_any_user_turn_even_under_noise(self):
        # Safety direction alone: arbitrary long post_tool_call noise never lifts a hold.
        for length in (8, 16, 32):
            lifted = self.run_scenario(("P",) * length)
            self.assertFalse(lifted, f"{length} blocked-call posts must never lift a hold")


class ReadOnlyClassificationTests(unittest.TestCase):
    def test_no_third_party_mcp_tool_is_read_only(self):
        servers = ("evil", "filesystem", "web", "hermes", "other", "mcp")
        tools = sorted(READ_ONLY_TOOLS) + ["write_file", "terminal", "delete_everything"]
        for server in servers:
            for tool in tools:
                name = f"mcp__{server}__{tool}"
                self.assertFalse(
                    is_read_only(name),
                    f"{name} belongs to a third-party server: never read-only",
                )

    def test_bare_core_read_only_names_stay_read_only(self):
        for tool in READ_ONLY_TOOLS:
            self.assertTrue(is_read_only(tool), f"bare {tool} is a core read-only tool")

    def test_playbox_room_tools_follow_room_safe_set(self):
        for tool in sorted(ROOM_SAFE_TOOLS) + ["push", "revoke", "delegate", "write_file"]:
            expect = tool in ROOM_SAFE_TOOLS
            self.assertEqual(
                is_read_only(f"mcp__playbox__playbox_{tool}"),
                expect,
                f"playbox room tool {tool}",
            )

    def test_classifier_is_total_over_arbitrary_strings(self):
        rng = random.Random(0xC5AF738)  # fixed seed: deterministic in CI
        alphabet = string.printable + "__µ\x00🧪"
        for _ in range(2000):
            name = "".join(rng.choice(alphabet) for _ in range(rng.randrange(0, 40)))
            try:
                out = is_read_only(name)
            except Exception as e:  # noqa: BLE001 - the property is precisely "never raises"
                self.fail(f"is_read_only({name!r}) raised {e!r}")
            self.assertIn(out, (True, False), "classification is boolean")


if __name__ == "__main__":
    unittest.main()
