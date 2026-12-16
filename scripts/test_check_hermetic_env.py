#!/usr/bin/env python3
"""Self-test for scripts/check_hermetic_env.py."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from check_hermetic_env import main, scan_text  # noqa: E402

GOOD = """
mod tests {
    #[test]
    fn a() {
        let (_env, _guards) = hermetic_env();
        let _ = resolve_config(&cli, dir);
    }
}
"""

BAD = """
mod tests {
    #[test]
    fn b() {
        let _env = env_lock();
        let _ = resolve_config(&cli, dir);
    }
}
"""

UNRELATED = """
mod tests {
    #[test]
    fn c() {
        assert_eq!(normalize_base_url("x"), "x");
    }
}
"""

BRACES_IN_STRINGS = """
mod tests {
    #[test]
    fn d() {
        let s = "}{";
        let _ = resolve_config(&cli, dir);
    }
}
"""


class ScanTextTest(unittest.TestCase):
    def test_helper_present_passes(self) -> None:
        self.assertEqual(scan_text("f.rs", GOOD), [])

    def test_missing_helper_fails(self) -> None:
        found = scan_text("f.rs", BAD)
        self.assertEqual(len(found), 1)
        self.assertEqual(found[0].name, "b")
        self.assertEqual(found[0].line, 4)

    def test_test_without_resolve_config_is_ignored(self) -> None:
        self.assertEqual(scan_text("f.rs", UNRELATED), [])

    def test_braces_inside_strings_do_not_end_the_body(self) -> None:
        found = scan_text("f.rs", BRACES_IN_STRINGS)
        self.assertEqual(len(found), 1)
        self.assertEqual(found[0].name, "d")


class MainTest(unittest.TestCase):
    def test_missing_file_exits_nonzero(self) -> None:
        self.assertEqual(main(["does-not-exist.rs"]), 1)

    def test_clean_file_exits_zero(self) -> None:
        import tempfile

        with tempfile.NamedTemporaryFile("w", suffix=".rs", delete=False) as fh:
            fh.write(GOOD)
            name = fh.name
        try:
            self.assertEqual(main([name]), 0)
        finally:
            Path(name).unlink()


if __name__ == "__main__":
    unittest.main()
