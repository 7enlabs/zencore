#!/usr/bin/env python3
"""Static check for timestamp literals that rot (issue #643).

#639 was one instance of a class that keeps recurring: a test passed a
hardcoded ``--until`` timestamp, that timestamp expired, and CI went red
on the day it expired instead of on the day the code changed. Any
timestamp literal later compared against the clock rots the same way.

This script fails only on the cases worth failing. A timestamp literal
is flagged when all three hold:

1. It parses as RFC 3339 with a time (``YYYY-MM-DDTHH:MM:SS`` plus a
   timezone offset), not a bare date. Comparing by day hides the exact
   failure #639 had: ``2026-12-01T00:00:00Z`` read at ``01:23Z`` is a
   past timestamp on the same calendar day.
2. It is already in the past relative to the run time.
3. Within the timestamp's own line and the 6 lines above it there is a
   flagging token: ``until``, ``expires``, ``expiry``, ``deadline``,
   ``not_after`` or ``valid_until``. Condition 3 is what keeps it quiet:
   most date literals are fixtures and are fine.

Only files under a ``tests/``, ``benches/`` or ``examples/`` directory
count as test files, so the check fails only where a literal can rot a
build. A timestamp in ``src/`` (for example a clap parse assertion or
a ``tests.rs`` fixture payload) is never a failure, even with a token
nearby.

A fourth, softer output: a future timestamp within ``--days-ahead``
days (default 30) in a test file is reported as a warning but does not
fail, so it shows up in review before it becomes a red build.

Usage: find_rotting_dates.py [ROOT] [--days-ahead N] [--now ISO]
Exit: 0 pass (warnings allowed), 1 expired timestamp found, 2 usage error.
Stdlib only.
"""

from __future__ import annotations

import argparse
import re
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

# RFC 3339 with a time and a timezone offset. Fractional seconds are
# allowed; a bare date and a naive timestamp (no offset) are not.
TIMESTAMP_RE = re.compile(
    r"\d{4}-\d{2}-\d{2}[Tt]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[Zz]|[+-]\d{2}:\d{2})"
)

FLAG_TOKENS = ("until", "expires", "expiry", "deadline", "not_after", "valid_until")

# Lines above the timestamp line that count as context for condition 3.
CONTEXT_LINES = 6

# Directories whose files can rot a build when a literal expires.
TEST_DIRS = ("tests", "benches", "examples")

# Code and config files worth scanning. Documentation is excluded: a
# date in prose does not rot a build.
SCAN_SUFFIXES = (".rs", ".py", ".js", ".mjs", ".ts", ".tsx", ".jsx", ".toml", ".yml", ".yaml", ".json")

SKIP_DIRS = {
    ".git",
    ".hg",
    ".svn",
    ".venv",
    "venv",
    "__pycache__",
    "node_modules",
    "target",
    "mutants.out",
    "mutants.out.old",
}


def is_test_file(path: Path) -> bool:
    """True when the file lives under a tests/, benches/ or examples/ dir."""
    return any(part in TEST_DIRS for part in path.parts)


def parse_timestamp(text: str) -> datetime | None:
    """Parse an RFC 3339 timestamp, or None when it is not a real date."""
    try:
        parsed = datetime.fromisoformat(text.replace("Z", "+00:00").replace("z", "+00:00"))
    except ValueError:
        return None
    if parsed.tzinfo is None:
        return None
    return parsed


def has_flag_token(lines: list[str], index: int) -> bool:
    """True when a flagging token is on the line or the 6 lines above it."""
    start = max(0, index - CONTEXT_LINES)
    window = "\n".join(lines[start : index + 1]).lower()
    return any(token in window for token in FLAG_TOKENS)


def scan_file(path: Path, now: datetime, days_ahead: int) -> tuple[list[str], list[str]]:
    """Return (failures, warnings) for one file, as human-readable lines."""
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError):
        return [], []
    lines = text.splitlines()
    failures: list[str] = []
    warnings: list[str] = []
    for index, line in enumerate(lines):
        for match in TIMESTAMP_RE.finditer(line):
            stamp = parse_timestamp(match.group(0))
            if stamp is None:
                continue
            if not is_test_file(path):
                continue
            if not has_flag_token(lines, index):
                continue
            if stamp < now:
                failures.append(
                    f"{path}:{index + 1}: expired timestamp {match.group(0)} "
                    f"is already past; compute it from now instead of hardcoding it"
                )
            elif stamp - now <= timedelta(days=days_ahead):
                warnings.append(
                    f"{path}:{index + 1}: warning: timestamp {match.group(0)} "
                    f"expires within {days_ahead} days"
                )
    return failures, warnings


def scan_tree(root: Path, now: datetime, days_ahead: int) -> tuple[list[str], list[str]]:
    """Scan a tree in sorted order. Returns (failures, warnings)."""
    failures: list[str] = []
    warnings: list[str] = []
    for path in sorted(root.rglob("*")):
        if not path.is_file():
            continue
        if any(part in SKIP_DIRS for part in path.parts):
            continue
        if path.suffix not in SCAN_SUFFIXES:
            continue
        file_failures, file_warnings = scan_file(path, now, days_ahead)
        failures.extend(file_failures)
        warnings.extend(file_warnings)
    return failures, warnings


def parse_now(value: str | None) -> datetime:
    """Parse an --now value, or return the current UTC time."""
    if value is None:
        return datetime.now(timezone.utc)
    parsed = parse_timestamp(value)
    if parsed is None:
        raise ValueError(f"invalid --now timestamp: {value!r}")
    return parsed


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", nargs="?", default=".", help="tree to scan (default: .)")
    parser.add_argument(
        "--days-ahead",
        type=int,
        default=30,
        help="warn about timestamps expiring within this many days (default: 30)",
    )
    parser.add_argument(
        "--now",
        default=None,
        help="reference time as RFC 3339 (default: current UTC time); for tests and reproduction",
    )
    args = parser.parse_args(argv)
    try:
        now = parse_now(args.now)
    except ValueError as exc:
        print(f"find_rotting_dates: {exc}", file=sys.stderr)
        return 2
    if args.days_ahead < 0:
        print("find_rotting_dates: --days-ahead must be >= 0", file=sys.stderr)
        return 2
    failures, warnings = scan_tree(Path(args.root), now, args.days_ahead)
    for line in failures + warnings:
        print(line)
    print(
        f"find_rotting_dates: {len(failures)} expired, {len(warnings)} expiring soon",
    )
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
