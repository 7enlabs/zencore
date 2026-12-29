#!/usr/bin/env python3
"""Fail when a test can touch the ambient process environment unsafely.

Two rules, both about tests that share one binary and therefore one process
environment:

1. `resolve_config*` reads ZEN_* and the provider key vars straight from the
   process environment. A test that calls it without clearing those vars
   passes on a clean CI runner and fails on a machine that exports ZEN_MODEL.
   Every `#[test]` / `#[tokio::test]` whose body mentions `resolve_config`
   must call `hermetic_env()`.

2. A test that writes `PATH` must hold the crate-wide env lock (#749). Sibling
   tests in the same binary mutate `PATH` and `VERIFY_TIMEOUT_SECS`; a reader
   that runs in between sees a half-mutated env and fails at random under
   `--test-threads=32`. The lock is recognised by one of the markers in
   `LOCK_MARKERS` (`env_lock()`, `ENV_LOCK`, `PATH_LOCK`, `test_env_lock`).

Standard library only, so CI needs no install step. Run from the repo root:
  python3 scripts/check_hermetic_env.py            # scan crates/*/src
  python3 scripts/check_hermetic_env.py FILE...    # scan the given files
"""

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass
from pathlib import Path

DEFAULT_TARGETS = ("crates/zen-cli/src/settings.rs",)
CRATE_ROOT = Path("crates")
TEST_ATTR = re.compile(r"^\s*#\[(?:tokio::)?test\]")
FN_NAME = re.compile(r"\bfn\s+([A-Za-z0-9_]+)")
REQUIRES = "resolve_config"
HELPER = "hermetic_env()"
# Any of these keep a test off the ambient environment: the helper itself, a
# process-wide env lock plus EnvGuard-style restore, or the explicit-home
# variant that never reads the process home.
HERMETIC_MARKERS = (HELPER, "ENV_LOCK", "EnvGuard", "resolve_config_with_home(")
PATH_WRITE = re.compile(r'(?:set_var|remove_var)\s*\(\s*"PATH"')
LOCK_MARKERS = ("env_lock(", "ENV_LOCK", "PATH_LOCK", "env_test_lock", "test_env_lock")
LOCK_HINT = "crate::settings::env_lock()"


@dataclass(frozen=True)
class Finding:
    path: str
    line: int
    name: str
    rule: str = "hermetic"

    def render(self) -> str:
        if self.rule == "path":
            return (
                f"{self.path}:{self.line}: {self.name} writes PATH without "
                f"holding the shared env lock ({LOCK_HINT})"
            )
        return f"{self.path}:{self.line}: {self.name} calls {REQUIRES}* without {HELPER}"


def default_targets() -> list[str]:
    """All crate sources when run from the repo root, else the settings file."""
    files = sorted(CRATE_ROOT.glob("*/src/**/*.rs"))
    return [str(p) for p in files] if files else list(DEFAULT_TARGETS)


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
        if REQUIRES in body and not any(m in body for m in HERMETIC_MARKERS):
            findings.append(Finding(path, j + 1, name))
        if PATH_WRITE.search(body) and not any(m in body for m in LOCK_MARKERS):
            findings.append(Finding(path, j + 1, name, rule="path"))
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
    ap.add_argument("files", nargs="*")
    args = ap.parse_args(argv)
    files = args.files or default_targets()
    findings, missing = scan(files)
    for m in missing:
        print(f"error: {m}: no such file", file=sys.stderr)
    for f in findings:
        print(f.render())
    if findings or missing:
        hermetic = sum(1 for f in findings if f.rule == "hermetic")
        unlocked = sum(1 for f in findings if f.rule == "path")
        print(
            f"\n{hermetic} test(s) read the ambient environment without {HELPER}; "
            f"{unlocked} test(s) write PATH without the shared env lock.",
            file=sys.stderr,
        )
        return 1
    print(f"ok: {len(files)} file(s) clean")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
