"""Unit tests for scripts/find_rotting_dates.py (stdlib unittest)."""
import sys
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import find_rotting_dates as frd  # noqa: E402

NOW = datetime(2026, 12, 1, 1, 32, tzinfo=timezone.utc)
PAST = "2026-11-15T08:00:00Z"
FUTURE_SOON = "2026-12-20T08:00:00Z"  # 19 days after NOW
FUTURE_FAR = "2027-06-01T08:00:00Z"


def _tree(files: dict[str, str]) -> Path:
    root = Path(tempfile.mkdtemp(prefix="rotting-dates-"))
    for rel, body in files.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(body, encoding="utf-8")
    return root


def _scan(root: Path, now: datetime = NOW, days_ahead: int = 30):
    return frd.scan_tree(root, now, days_ahead)


class TestFlagging(unittest.TestCase):
    def test_past_with_token_in_tests_dir_fails(self):
        root = _tree(
            {
                "crates/zen-cli/tests/dry.rs": (
                    'let args = vec!["--until",\n'
                    f'    "{PAST}",\n'
                    "];\n"
                )
            }
        )
        failures, warnings = _scan(root)
        self.assertEqual(len(failures), 1)
        self.assertIn("dry.rs:2", failures[0])
        self.assertIn(PAST, failures[0])
        self.assertEqual(warnings, [])

    def test_past_with_token_in_src_does_not_fail(self):
        # A clap parse assertion has no clock comparison; src is never a failure.
        root = _tree(
            {
                "crates/zen-cli/src/cli.rs": (
                    'let args = vec!["--until",\n'
                    f'    "{PAST}",\n'
                    "];\n"
                )
            }
        )
        failures, warnings = _scan(root)
        self.assertEqual(failures, [])
        self.assertEqual(warnings, [])

    def test_past_without_token_does_not_fail(self):
        root = _tree(
            {
                "crates/zen-cli/tests/fixture.rs": (
                    f'let created_at = "{PAST}";\n'
                    'assert_eq!(created_at, "2026-11-15T08:00:00Z");\n'
                )
            }
        )
        failures, warnings = _scan(root)
        self.assertEqual(failures, [])
        self.assertEqual(warnings, [])

    def test_bare_date_with_token_does_not_fail(self):
        root = _tree(
            {
                "crates/zen-cli/tests/dates.rs": (
                    'let args = vec!["--until", "2026-11-15"];\n'
                )
            }
        )
        failures, warnings = _scan(root)
        self.assertEqual(failures, [])
        self.assertEqual(warnings, [])

    def test_naive_timestamp_without_offset_is_ignored(self):
        root = _tree(
            {
                "crates/zen-cli/tests/dates.rs": (
                    'let args = vec!["--until", "2026-11-15T08:00:00"];\n'
                )
            }
        )
        failures, warnings = _scan(root)
        self.assertEqual(failures, [])
        self.assertEqual(warnings, [])

    def test_invalid_date_is_ignored(self):
        root = _tree(
            {
                "crates/zen-cli/tests/dates.rs": (
                    'let args = vec!["--until", "2026-13-45T99:99:99Z"];\n'
                )
            }
        )
        failures, warnings = _scan(root)
        self.assertEqual(failures, [])
        self.assertEqual(warnings, [])

    def test_future_within_days_ahead_warns_but_passes(self):
        root = _tree(
            {
                "crates/zen-cli/tests/soon.rs": (
                    'let args = vec!["--until",\n'
                    f'    "{FUTURE_SOON}",\n'
                    "];\n"
                )
            }
        )
        failures, warnings = _scan(root)
        self.assertEqual(failures, [])
        self.assertEqual(len(warnings), 1)
        self.assertIn("warning", warnings[0])
        self.assertIn(FUTURE_SOON, warnings[0])

    def test_future_beyond_days_ahead_is_silent(self):
        root = _tree(
            {
                "crates/zen-cli/tests/far.rs": (
                    'let args = vec!["--until",\n'
                    f'    "{FUTURE_FAR}",\n'
                    "];\n"
                )
            }
        )
        failures, warnings = _scan(root)
        self.assertEqual(failures, [])
        self.assertEqual(warnings, [])

    def test_token_seven_lines_above_does_not_flag(self):
        lines = ['"--until",'] + ["// filler"] * 6 + [f'"{PAST}",']
        root = _tree({"crates/zen-cli/tests/gap.rs": "\n".join(lines) + "\n"})
        failures, warnings = _scan(root)
        self.assertEqual(failures, [])

    def test_token_six_lines_above_flags(self):
        lines = ['"--until",'] + ["// filler"] * 5 + [f'"{PAST}",']
        root = _tree({"crates/zen-cli/tests/gap.rs": "\n".join(lines) + "\n"})
        failures, _ = _scan(root)
        self.assertEqual(len(failures), 1)

    def test_token_on_the_timestamp_line_itself_flags(self):
        root = _tree(
            {
                "crates/zen-cli/tests/same.rs": (
                    f'let deadline = "{PAST}";\n'
                )
            }
        )
        failures, _ = _scan(root)
        self.assertEqual(len(failures), 1)

    def test_src_tests_rs_is_not_a_test_file(self):
        # zen-mcp/src/tests.rs holds fixture payloads, not integration tests.
        root = _tree(
            {
                "crates/zen-mcp/src/tests.rs": (
                    'let args = vec!["--until",\n'
                    f'    "{PAST}",\n'
                    "];\n"
                )
            }
        )
        failures, warnings = _scan(root)
        self.assertEqual(failures, [])
        self.assertEqual(warnings, [])

    def test_python_test_file_outside_tests_dir_is_not_a_test_file(self):
        # tools/ztask/test_ztask.py uses a fake clock; its literals cannot rot a build.
        root = _tree(
            {
                "tools/ztask/test_ztask.py": (
                    'def test_lease():\n'
                    f'    assert ev["lease_until"] == "{PAST}"\n'
                )
            }
        )
        failures, warnings = _scan(root)
        self.assertEqual(failures, [])
        self.assertEqual(warnings, [])

    def test_clean_tree_passes(self):
        root = _tree(
            {
                "crates/zen-cli/tests/ok.rs": (
                    'let created_at = "2026-11-15T08:00:00Z";\n'
                )
            }
        )
        failures, warnings = _scan(root)
        self.assertEqual(failures, [])
        self.assertEqual(warnings, [])


class TestMain(unittest.TestCase):
    def test_main_exit_1_on_expired(self):
        root = _tree(
            {
                "crates/zen-cli/tests/dry.rs": (
                    'let args = vec!["--until",\n'
                    f'    "{PAST}",\n'
                    "];\n"
                )
            }
        )
        self.assertEqual(
            frd.main([str(root), "--now", "2026-12-01T01:32:00Z"]), 1
        )

    def test_main_exit_0_on_clean_tree(self):
        root = _tree({"crates/zen-cli/tests/ok.rs": "fn ok() {}\n"})
        self.assertEqual(
            frd.main([str(root), "--now", "2026-12-01T01:32:00Z"]), 0
        )

    def test_main_exit_0_with_warning_only(self):
        root = _tree(
            {
                "crates/zen-cli/tests/soon.rs": (
                    'let args = vec!["--until",\n'
                    f'    "{FUTURE_SOON}",\n'
                    "];\n"
                )
            }
        )
        self.assertEqual(
            frd.main([str(root), "--now", "2026-12-01T01:32:00Z"]), 0
        )

    def test_main_exit_2_on_bad_now(self):
        root = _tree({"crates/zen-cli/tests/ok.rs": "fn ok() {}\n"})
        self.assertEqual(frd.main([str(root), "--now", "not-a-date"]), 2)

    def test_main_exit_2_on_negative_days_ahead(self):
        root = _tree({"crates/zen-cli/tests/ok.rs": "fn ok() {}\n"})
        self.assertEqual(frd.main([str(root), "--days-ahead", "-1"]), 2)

    def test_days_ahead_boundary_is_inclusive(self):
        soon = (NOW + timedelta(days=30)).strftime("%Y-%m-%dT%H:%M:%SZ")
        root = _tree(
            {
                "crates/zen-cli/tests/edge.rs": (
                    'let args = vec!["--until",\n'
                    f'    "{soon}",\n'
                    "];\n"
                )
            }
        )
        _, warnings = _scan(root, days_ahead=30)
        self.assertEqual(len(warnings), 1)


if __name__ == "__main__":
    unittest.main()
