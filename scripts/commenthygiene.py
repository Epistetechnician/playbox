from __future__ import annotations

import re
import sys
from dataclasses import dataclass
from pathlib import Path

HASH_EXTS = frozenset({".py", ".sh", ".bash", ".zsh", ".rb"})
SLASH_EXTS = frozenset(
    {
        ".rs",
        ".ts",
        ".tsx",
        ".js",
        ".jsx",
        ".mjs",
        ".cjs",
        ".go",
        ".c",
        ".h",
        ".cc",
        ".cpp",
        ".hpp",
        ".java",
        ".swift",
        ".kt",
        ".sol",
    }
)
DASH_EXTS = frozenset({".lean", ".sql", ".hs"})
BACKTICK_EXTS = frozenset({".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".go"})

LINK_RE = re.compile(
    r"(?:https?://\S+|file://\S+|\b(?:CVE-\d{4}-\d{4,}|RUSTSEC-\d{4}-\d{4}|"
    r"GHSA-[a-z0-9]{4}-[a-z0-9]{4}-[a-z0-9]{4}|RFC\s*\d{3,5})\b|"
    r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+#\d+|\b(?:PR|issue|issues|pull)\s*#\d+)",
    re.I,
)

HASH_DIRECTIVE_RE = re.compile(
    r"^#(?:\s*(?:noqa(?::\s*[A-Z0-9, ]+)?|ruff:\s*noqa(?::\s*[A-Z0-9, ]+)?|"
    r"type:\s*ignore(?:\[[A-Za-z0-9_, -]+\])?|"
    r"pragma:\s*no\s*cover|fmt:\s*(?:off|on)|"
    r"pyright:\s*[A-Za-z0-9_=\-, ]+|"
    r"pylint:\s*(?:disable|enable)=[A-Za-z0-9_, -]+|"
    r"shellcheck\s+disable=SC\d+(?:,SC\d+)*|"
    r"-\*-\s*coding:\s*[A-Za-z0-9_-]+\s*-\*-))\s*$"
)

SLASH_DIRECTIVE_RE = re.compile(
    r"^//(?:\s*(?:@ts-(?:ignore|expect-error|nocheck)|"
    r"eslint-disable(?:-next-line|-line)?(?:\s+[A-Za-z0-9_@/\-, ]+)?|"
    r"biome-ignore\s+[A-Za-z0-9_/\-]+|"
    r"prettier-ignore|"
    r"\+build\s+[A-Za-z0-9_!()|& ]+|"
    r"clang-format\s+(?:off|on)|"
    r"NOLINT(?:NEXTLINE|BEGIN|END)?(?:\([A-Za-z0-9_,\-*]+\))?|"
    r"rustfmt::skip|"
    r"swiftlint:(?:disable|enable)(?::(?:next|this|previous))?\s+[A-Za-z0-9_, ]+)|"
    r"go:[A-Za-z0-9_]+(?:\s+[^\s]+)?)\s*$"
)

RUST_CHAR_RE = re.compile(r"^'(?:[^'\\]|\\(?:.|x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}))'")
HUNK_RE = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,\d+)? @@")


@dataclass(frozen=True)
class Finding:
    path: str
    line: int
    comment: str

    def format(self) -> str:
        snippet = self.comment.strip()
        if len(snippet) > 96:
            snippet = snippet[:93] + "..."
        return f"{self.path}:{self.line}: unlinked comment: {snippet}"


def _extract_comment(line: str, ext: str) -> str | None:
    if ext not in HASH_EXTS and ext not in SLASH_EXTS and ext not in DASH_EXTS:
        return None
    n = len(line)
    i = 0
    quote: str | None = None
    allow_single_quote = ext not in DASH_EXTS and ext != ".rs"
    allow_backtick = ext in BACKTICK_EXTS

    while i < n:
        ch = line[i]
        if quote is not None:
            if ch == "\\" and i + 1 < n and quote != "`":
                i += 2
                continue
            if ch == quote:
                quote = None
            i += 1
            continue

        if ch == '"':
            quote = '"'
            i += 1
            continue
        if allow_backtick and ch == "`":
            quote = "`"
            i += 1
            continue
        if ch == "'":
            if ext == ".rs":
                m = RUST_CHAR_RE.match(line[i:])
                if m:
                    i += len(m.group(0))
                    continue
                i += 1
                continue
            if allow_single_quote:
                quote = "'"
                i += 1
                continue

        if ext in HASH_EXTS and ch == "#":
            return line[i:]
        if ext in SLASH_EXTS and ch == "/" and i + 1 < n and line[i + 1] in ("/", "*"):
            return line[i:]
        if ext in DASH_EXTS and i + 1 < n:
            pair = line[i : i + 2]
            if pair in ("--", "/-"):
                return line[i:]

        i += 1
    return None


def _is_allowed(comment: str, ext: str, line_no: int, raw_line: str) -> bool:
    if LINK_RE.search(comment):
        return True
    stripped = comment.strip()
    if ext in HASH_EXTS:
        if line_no == 1 and raw_line.startswith("#!"):
            return True
        return bool(HASH_DIRECTIVE_RE.match(stripped))
    if ext in SLASH_EXTS:
        return bool(SLASH_DIRECTIVE_RE.match(stripped))
    return False


def check_file(path: str, text: str) -> list[Finding]:
    ext = Path(path).suffix.lower()
    if ext not in HASH_EXTS and ext not in SLASH_EXTS and ext not in DASH_EXTS:
        return []
    findings: list[Finding] = []
    for line_no, raw_line in enumerate(text.splitlines(), start=1):
        comment = _extract_comment(raw_line, ext)
        if comment is None:
            continue
        if not _is_allowed(comment, ext, line_no, raw_line):
            findings.append(Finding(path=path, line=line_no, comment=comment))
    return findings


def check_diff(diff_text: str) -> list[Finding]:
    findings: list[Finding] = []
    cur_path: str | None = None
    cur_ext = ""
    cur_line = 0

    for line in diff_text.splitlines():
        if line.startswith("+++ "):
            target = line[4:].strip()
            if target == "/dev/null":
                cur_path = None
                cur_ext = ""
            else:
                cur_path = target[2:] if target.startswith("b/") else target
                cur_ext = Path(cur_path).suffix.lower()
            cur_line = 0
            continue
        if line.startswith("@@ "):
            m = HUNK_RE.match(line)
            cur_line = int(m.group(1)) if m else 0
            continue
        if cur_path is None:
            continue
        if line.startswith("+") and not line.startswith("+++"):
            raw_line = line[1:]
            comment = _extract_comment(raw_line, cur_ext)
            if comment is not None and not _is_allowed(comment, cur_ext, cur_line, raw_line):
                findings.append(Finding(path=cur_path, line=cur_line, comment=comment))
            cur_line += 1
        elif line.startswith(" "):
            cur_line += 1
    return findings


def main(argv: list[str]) -> int:
    if argv == ["--diff-stdin"]:
        findings = check_diff(sys.stdin.read())
    else:
        findings = []
        for arg in argv:
            p = Path(arg)
            if p.is_file():
                findings.extend(check_file(arg, p.read_text(errors="ignore")))
    for f in findings:
        print(f.format())
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
