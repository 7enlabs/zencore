#!/usr/bin/env python3
"""Fail when a settings test can read the ambient environment.

`resolve_config*` reads ZEN_* and the provider key vars straight from the
process environment. A test that calls it without clearing those vars passes
on a clean CI runner and fails on a machine that exports ZEN_MODEL, which is
how the settings suite stayed green while being non-hermetic.

The rule: every `#[test]` / `#[tokio::test]` function whose body mentions
`resolve_config` must call `hermetic_env()`.

Standard library only, so CI needs no install step. Run from the repo root:
  python3 scripts/check_hermetic_env.py            # scan the default file
  python3 scripts/check_hermetic_env.py FILE...    # scan the given files
"""

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass
from pathlib import Path

DEFAULT_TARGETS = ("crates/zen-cli/src/settings.rs",)
TEST_ATTR = re.compile(r"^\s*#\[(?:tokio::)?test\]")
FN_NAME = re.compile(r"\bfn\s+([A-Za-z0-9_]+)")
REQUIRES = "resolve_config"
HELPER = "hermetic_env()"


@dataclass(frozen=True)
class Finding:
    path: str
    line: int
    name: str

    def render(self) -> str:
        return f"{self.path}:{self.line}: {self.name} calls {REQUIRES}* without {HELPER}"


def _strip_noise(line: str) -> str:
    """Drop string literals and trailing comments so braces count correctly."""
    out = []
    i = 0
    quote = ""
    while i < len(line):
        ch = line[i]
        if quote:
            if ch == "\\":
                i += 2
                continue
            if ch == quote:
                quote = ""
            i += 1
            continue
        if ch in "\"'":
            quote = ch
            i += 1
            continue
        if ch == "/" and i + 1 < len(line) and line[i + 1] == "/":
            break
        out.append(ch)
        i += 1
    return "".join(out)


def _body(lines: list[str], start: int) -> tuple[str, int]:
    """Return (body text, last line index) of the fn starting at `start`."""
    depth = 0
    opened = False
    i = start
    while i < len(lines):
        clean = _strip_noise(lines[i])
        depth += clean.count("{") - clean.count("}")
        if "{" in clean:
            opened = True
        if opened and depth <= 0:
            return "\n".join(lines[start : i + 1]), i
        i += 1
    return "\n".join(lines[start:]), len(lines) - 1


def scan_text(path: str, text: str) -> list[Finding]:
    lines = text.split("\n")
    findings: list[Finding] = []
    i = 0
    while i < len(lines):
        if not TEST_ATTR.match(lines[i]):
            i += 1
            continue
        j = i
        while j < len(lines) and not FN_NAME.search(lines[j]):
            j += 1
        if j >= len(lines):
            break
        name = FN_NAME.search(lines[j]).group(1)
        body, last = _body(lines, j)
        if REQUIRES in body and HELPER not in body:
            findings.append(Finding(path, j + 1, name))
        i = last + 1
    return findings


def scan(paths: list[str]) -> tuple[list[Finding], list[str]]:
    findings: list[Finding] = []
    missing: list[str] = []
    for raw in paths:
        p = Path(raw)
        if not p.is_file():
            missing.append(raw)
            continue
        findings.extend(scan_text(raw, p.read_text(encoding="utf-8")))
    return findings, missing


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("files", nargs="*", default=list(DEFAULT_TARGETS))
    args = ap.parse_args(argv)
    findings, missing = scan(args.files)
    for m in missing:
        print(f"error: {m}: no such file", file=sys.stderr)
    for f in findings:
        print(f.render())
    if findings or missing:
        print(
            f"\n{len(findings)} test(s) read the ambient environment. "
            f"Start each one with `let (_env, _guards) = {HELPER};`.",
            file=sys.stderr,
        )
        return 1
    print(f"ok: every {REQUIRES}* test in {len(args.files)} file(s) is hermetic")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
