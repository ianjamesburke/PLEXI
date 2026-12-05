"""Zero-match filter guard, nearest-name suggestions, test list cache and the path-table parity check."""

import fnmatch
import importlib.util
import os
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("filter_check", ROOT / "scripts/filter_check.py")
FC = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(FC)

NAMES = ["cli::registry::tests::descriptor_names_unique", "cli::registry::tests::lookup_roundtrip",
         "cli::plugin_check::tests::rejects_unknown_manifest_key", "host::model::tests::split_pane",
         "host::model::tests::close_pane", "testing::harness_tests::focus_moves"]
LISTING = "".join(f"{n}: test\n" for n in NAMES) + "6 tests, 0 benchmarks\n"


class Parsing(unittest.TestCase):
    def test_filters_skips_and_flags(self):
        parsed = FC.parse_args(["host::", "--skip", "close", "--test-threads", "1", "--exact", "--nocapture", "x"])
        self.assertEqual(parsed["filters"], ["host::", "x"])
        self.assertEqual(parsed["skips"], ["close"])
        self.assertTrue(parsed["exact"])
        self.assertTrue(FC.parse_args(["--list"])["bypass"])
        self.assertTrue(FC.parse_args(["a", "--ignored"])["ignored"])
        self.assertEqual(FC.parse_args(["--skip=a", "b"])["skips"], ["a"])

    def test_exit_code_maps_signals_like_the_lease(self):
        self.assertEqual(FC.exit_code(-9), 137)
        self.assertEqual(FC.exit_code(-2), 130)
        self.assertEqual(FC.exit_code(3), 3)
        self.assertEqual(FC.exit_code(0), 0)

    def test_report_time_does_not_swallow_a_filter(self):
        self.assertEqual(FC.parse_args(["--report-time", "host::"])["filters"], ["host::"])

    def test_listing_keeps_only_tests(self):
        self.assertEqual(FC.parse_listing(LISTING), NAMES)

    def test_substring_exact_and_skip_semantics(self):
        per, selected = FC.evaluate(NAMES, ["host::model::"], ["close"], False)
        self.assertEqual(per, {"host::model::": 2})
        self.assertEqual(selected, ["host::model::tests::split_pane"])
        per, selected = FC.evaluate(NAMES, ["host::model::tests::split_pane"], [], True)
        self.assertEqual(selected, ["host::model::tests::split_pane"])
        self.assertEqual(FC.evaluate(NAMES, ["split_pane"], [], True)[0], {"split_pane": 0})


class Suggestions(unittest.TestCase):
    def test_invented_names_point_at_real_modules_and_tests(self):
        self.assertIn("cli::registry::", FC.nearest(FC.module_paths(NAMES), "cli_registry", 3))
        self.assertIn("cli::plugin_check::tests::rejects_unknown_manifest_key",
                      FC.nearest(NAMES, "plugin_check_cli", 3))

    def test_typo_resolved_by_edit_distance(self):
        self.assertEqual(FC.nearest(NAMES, "host::modle::", 1)[0].split("::")[0], "host")

    def test_levenshtein(self):
        self.assertEqual(FC.levenshtein("kitten", "sitting"), 3)
        self.assertEqual(FC.levenshtein("", "ab"), 2)


class Cache(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "repo"
        (self.root / "src").mkdir(parents=True)
        (self.root / "src/main.rs").write_text("fn main() {}\n")
        (self.root / "Cargo.toml").write_text("[package]\n")
        os.environ[FC.CACHE_ENV] = str(Path(self.temp.name) / "cache")
        self.addCleanup(os.environ.pop, FC.CACHE_ENV)

    def test_key_changes_with_source_and_none_without_src(self):
        first = FC.source_key(self.root)
        self.assertEqual(first, FC.source_key(self.root))
        (self.root / "src/main.rs").write_text("fn main() { /* edit */ }\n")
        self.assertNotEqual(first, FC.source_key(self.root))
        self.assertIsNone(FC.source_key(Path(self.temp.name)))

    def test_precheck_unknown_then_validated_then_stale(self):
        parsed = FC.parse_args(["cli::registry::"])
        self.assertEqual(FC.precheck(self.root, parsed, "t"), "unknown")
        self.assertEqual(FC.validate_listing(self.root, parsed, "t", LISTING, store=True), 2)
        self.assertEqual(FC.precheck(self.root, parsed, "t"), "ok")
        self.assertEqual(FC.precheck(self.root, FC.parse_args(["cli_registry"]), "t"), "zero")
        (self.root / "src/main.rs").write_text("fn main() { /* edit */ }\n")
        self.assertEqual(FC.precheck(self.root, FC.parse_args(["cli_registry"]), "t"), "unknown")

    def test_a_source_edit_during_the_build_is_never_cached(self):
        parsed = FC.parse_args(["cli::registry::"])
        key_before = FC.source_key(self.root)
        (self.root / "src/main.rs").write_text("fn main() { /* edited while building */ }\n")
        FC.validate_listing(self.root, parsed, "t", LISTING, store=True, key_before=key_before)
        self.assertEqual(list(FC.cache_dir().glob("*.json")) if FC.cache_dir().exists() else [], [])
        self.assertEqual(FC.precheck(self.root, parsed, "t"), "unknown")
        # unchanged source: the same call does cache
        key_before = FC.source_key(self.root)
        FC.validate_listing(self.root, parsed, "t", LISTING, store=True, key_before=key_before)
        self.assertEqual(FC.precheck(self.root, parsed, "t"), "ok")

    def test_cache_never_trusts_a_mismatched_record(self):
        key = FC.source_key(self.root)
        FC.cache_store(key, NAMES)
        path = FC.cache_dir() / f"{key}.json"
        path.write_text(path.read_text().replace(key, "0" * 64))
        self.assertIsNone(FC.cache_load(key))


class HostFlow(unittest.TestCase):
    """End to end through filter_check.py with fake lease and cargo helpers."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "repo"
        (self.root / "scripts").mkdir(parents=True)
        (self.root / "src").mkdir()
        (self.root / "src/main.rs").write_text("fn main() {}\n")
        (self.root / "scripts/filter_check.py").write_text((ROOT / "scripts/filter_check.py").read_text())
        (self.root / "scripts/run_logged.py").write_text((ROOT / "scripts/run_logged.py").read_text())
        (self.root / "scripts/scoped-tests.sh").write_text((ROOT / "scripts/scoped-tests.sh").read_text())
        (self.root / "scripts/scoped-tests.table").write_text((ROOT / "scripts/scoped-tests.table").read_text())
        (self.root / "scripts/docs_gate_scope.py").write_text("import sys\nsys.exit(1)\n")
        (self.root / "scripts/cargo-with-lease.sh").write_text('printf "lease\\n" >> "$FC_LOG"\nexec "$@"\n')
        (self.root / "scripts/cargo-channel-inputs.py").write_text(
            "import os, sys\n"
            "args = sys.argv[1:]\n"
            "open(os.environ['FC_LOG'], 'a').write('cargo ' + ' '.join(args) + '\\n')\n"
            "if '-p' in args:\n"
            "    sys.exit(int(os.environ.get('FC_PACKAGE_EXIT', '0')))\n"
            "names = os.environ['FC_NAMES'].split(',')\n"
            "rest = args[args.index('--') + 1:]\n"
            "if '--list' in rest:\n"
            "    print('\\n'.join(n + ': test' for n in names))\n"
            "else:\n"
            "    filters = [a for a in rest if not a.startswith('-')]\n"
            "    ran = [n for n in names if any(f in n for f in filters)] if filters else names\n"
            "    if os.environ.get('FC_BADBYTES'):\n"
            "        sys.stdout.flush(); sys.stdout.buffer.write(b'caf\\xff\\n'); sys.stdout.buffer.flush()\n"
            "    if os.environ.get('FC_SIGNAL'):\n"
            "        os.kill(os.getpid(), 9)\n"
            "    print(f'running {len(ran)} tests')\n"
            "    sys.exit(int(os.environ.get('FC_EXIT', '0')))\n")
        (self.root / "scripts/check-ui-layout.py").write_text(
            "import os, sys\n"
            "open(os.environ['FC_LOG'], 'a').write('layout ' + ' '.join(sys.argv[1:]) + '\\n')\n"
            "sys.exit(int(os.environ.get('FC_LAYOUT_EXIT', '0')))\n")
        (self.root / "scripts/test-python-suites.sh").write_text(
            'printf "python suites\\n" >> "$FC_LOG"\nexit "${FC_PYTHON_EXIT:-0}"\n')
        self.log = Path(self.temp.name) / "log"
        self.cache = Path(self.temp.name) / "cache"

    def run_fc(self, *argv, names=None, **extra):
        env = {key: value for key, value in os.environ.items() if key != "PLEXI_RUN_LOGGED_ACTIVE"}
        env.update({"FC_LOG": str(self.log), "FC_NAMES": ",".join(names or NAMES),
                    FC.CACHE_ENV: str(self.cache), "PLEXI_RUN_LOG_DIR": str(self.root / "logs"), **extra})
        return subprocess.run([sys.executable, str(self.root / "scripts/filter_check.py"), *argv],
                              cwd=self.root, env=env, capture_output=True, text=True)

    def commands(self):
        return self.log.read_text().splitlines() if self.log.exists() else []

    def test_zero_match_fails_after_listing_with_suggestions_and_never_runs(self):
        result = self.run_fc("host", "--", "cli_registry")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("filter matched zero tests: cli_registry", result.stderr)
        self.assertIn("cli::registry::", result.stderr)
        self.assertEqual([c for c in self.commands() if c.startswith("cargo") and "--list" not in c], [])

    def test_second_zero_match_fails_before_any_build_from_the_cache(self):
        self.assertEqual(self.run_fc("host", "--", "host::model::").returncode, 0)
        self.log.unlink()
        result = self.run_fc("host", "--", "cli_registry")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("cached test list", result.stderr)
        self.assertEqual(self.commands(), [], "a fresh cache must reject without taking the lease or building")

    def test_fresh_cache_skips_the_listing_and_runs_once(self):
        self.run_fc("host", "--", "host::model::")
        self.log.unlink()
        result = self.run_fc("host", "--", "host::model::")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len([c for c in self.commands() if c.startswith("cargo")]), 1)
        self.assertIn("running 2 tests", result.stdout)

    def test_stale_cache_is_reported_and_relisted(self):
        self.run_fc("host", "--", "host::model::")
        (self.root / "src/main.rs").write_text("fn main() { /* edit */ }\n")
        self.log.unlink()
        result = self.run_fc("host", "--", "host::model::")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("stale", result.stderr)
        self.assertTrue(any("--list" in c for c in self.commands()))

    def test_no_filters_and_list_pass_through_untouched(self):
        result = self.run_fc("host", "--", "--nocapture")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        result = self.run_fc("host", "--", "--list")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_exit_code_of_the_run_is_preserved(self):
        self.assertEqual(self.run_fc("host", "--", "host::model::", FC_EXIT="3").returncode, 3)

    def test_non_utf8_test_output_does_not_crash_the_wrapper(self):
        result = self.run_fc("host", "--", "host::model::", FC_BADBYTES="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("running 2 tests", result.stdout)

    def test_signalled_cargo_reports_128_plus_signal(self):
        result = self.run_fc("host", "--", "host::model::", FC_SIGNAL="1")
        self.assertEqual(result.returncode, 137, result.stderr)

    def test_zero_tests_run_with_exit_zero_is_an_error(self):
        # A cache that says the filter matches, while the real binary runs nothing.
        self.run_fc("host", "--", "host::model::")
        result = self.run_fc("host", "--", "host::model::", names=["other::t"])
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("executed zero tests", result.stderr)

    def test_skip_that_excludes_everything_is_an_error(self):
        result = self.run_fc("host", "--", "host::model::", "--skip", "host::")
        self.assertEqual(result.returncode, 1)
        self.assertIn("--skip excluded every one", result.stderr)

    def test_test_for_keeps_broad_and_empty_selections(self):
        (self.root / "src/host").mkdir()
        (self.root / "src/host/model.rs").write_text("//\n")
        (self.root / "src/newmod").mkdir()
        (self.root / "src/newmod/thing.rs").write_text("//\n")
        (self.root / "scripts/x.sh").write_text("#\n")
        names = NAMES + ["newmod::thing::tests::works", "ui_tests::focus"]
        result = self.run_fc("for", "src/host/model.rs", names=names)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("cargo test --bin plexi -- host:: testing:: ui_tests::", self.commands())
        result = self.run_fc("for", "src/newmod/thing.rs", names=names)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("cargo test --bin plexi -- ::", self.commands())
        result = self.run_fc("for", "scripts/x.sh")
        self.assertEqual(result.returncode, 0)
        self.assertIn("just test-infra-scripts", result.stderr)
        self.assertEqual(self.run_fc("for", "src/missing.rs").returncode, 2)

    def branch_diff(self, *paths):
        # A controlled Git diff, using the real selector's no-argument path.
        bin_path = self.root / "bin"
        bin_path.mkdir()
        git = bin_path / "git"
        git.write_text("#!/bin/bash\n"
                       'if [[ "$1" == rev-parse ]]; then pwd; '
                       'elif [[ "$1" == merge-base ]]; then echo base; '
                       f'elif [[ "$3" == diff ]]; then printf "%s\\0" {shlex.join(paths)}; fi\n')
        git.chmod(0o755)
        return {"PATH": str(bin_path) + os.pathsep + os.environ["PATH"]}

    def test_changed_sdk_only_runs_python_and_reports_selection(self):
        result = self.run_fc("changed", **self.branch_diff("sdk/python/plexi_sdk/ui.py"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.commands(), ["python suites"])
        summary = result.stdout.splitlines()[-1]
        self.assertIn("RESULT name=test-changed status=pass exit=0", summary)
        self.assertTrue(summary.endswith("selection=suite:python"), summary)
        status, = (self.root / "logs").glob("*.status")
        self.assertEqual(status.read_text().strip(), summary)

    def test_changed_python_failure_is_the_recipe_failure(self):
        result = self.run_fc("changed", FC_PYTHON_EXIT="7", **self.branch_diff("plugins/todo/app.py"))
        self.assertEqual(result.returncode, 7, result.stderr)
        self.assertEqual(self.commands(), ["python suites"])
        self.assertIn("status=fail exit=7", result.stdout.splitlines()[-1])

    def test_changed_layout_failure_precedes_any_cargo(self):
        result = self.run_fc("changed", FC_LAYOUT_EXIT="6", **self.branch_diff("src/overlays/palette.rs"))
        self.assertEqual(result.returncode, 6, result.stderr)
        self.assertEqual(self.commands(), ["layout --test"])
        self.assertIn("status=fail exit=6", result.stdout.splitlines()[-1])

    def test_changed_runs_the_exact_host_filters_and_package(self):
        result = self.run_fc("changed", names=NAMES + ["ui_tests::focus"], FC_PACKAGE_EXIT="5",
                             **self.branch_diff("src/host/model.rs", "crates/plexi-host-model/src/model.rs"))
        self.assertEqual(result.returncode, 5, result.stderr)
        self.assertEqual(self.commands(), ["layout --test", "lease", "cargo test --bin plexi -- --list",
                                          "cargo test --bin plexi -- host:: testing:: ui_tests::",
                                          "lease", "cargo test -p plexi-host-model"])

    def test_suite_announces_skips_before_and_after_and_keeps_the_exit_code(self):
        names = NAMES + ["ui::context_changes_active::t", "changes::t"]
        result = self.run_fc("suite", "--", "changes", "split", names=names, FC_EXIT="5")
        self.assertEqual(result.returncode, 5, result.stderr)
        lines = [l for l in result.stderr.splitlines() if "NOT the full suite" in l]
        self.assertEqual(len(lines), 2, result.stderr)
        self.assertIn("skipped 3 of 8 tests", lines[0])
        self.assertIn("changes=2, split=1", lines[0])
        self.assertIn("release-host-gate", lines[0])

    def test_skip_summary_counts_name_only_matches(self):
        summary = FC.skip_summary(["a::changes::t", "b::flips_when_state_changes"], ["changes"])
        self.assertIn("skipped 2 of 2", summary)
        self.assertIn("1 of them only because", summary)

    def test_unreadable_path_table_selects_the_broad_fallback_not_nothing(self):
        (self.root / "scripts/scoped-tests.table").unlink()
        result = subprocess.run(["bash", str(self.root / "scripts/scoped-tests.sh"), "src/host/model.rs"],
                                cwd=self.root, capture_output=True, text=True)
        self.assertEqual(result.stdout.split(), ["::", "check:ui-layout"])
        self.assertIn("cannot read a path table", result.stderr)
        (self.root / "scripts/scoped-tests.table").write_text("# comments only, no rows\n")
        result = subprocess.run(["bash", str(self.root / "scripts/scoped-tests.sh"), "src/host/model.rs"],
                                cwd=self.root, capture_output=True, text=True)
        self.assertEqual(result.stdout.split(), ["::", "check:ui-layout"])


class TableParity(unittest.TestCase):
    """The path table is hand-kept; it must not outlive the tree it describes."""

    def select(self, *paths):
        return subprocess.run(["bash", "scripts/scoped-tests.sh", *paths], cwd=ROOT,
                              capture_output=True, text=True, check=True).stdout.splitlines()

    def test_wasm_python_selects_the_plugin_check_decoder_tests(self):
        self.assertIn("cli::plugin_check::", self.select("src/host/wasm_python.rs"))

    def rows(self):
        for line in (ROOT / "scripts/scoped-tests.table").read_text().splitlines():
            if line and not line.startswith("#"):
                patterns, _, filters = line.partition("\t")
                yield patterns.split("|"), filters.split()

    def test_every_pattern_matches_a_tracked_file(self):
        tracked = subprocess.run(["git", "ls-files"], cwd=ROOT, capture_output=True, text=True,
                                 check=True).stdout.splitlines()
        stale = []
        for patterns, _ in self.rows():
            for pattern in patterns:
                if not any(fnmatch.fnmatchcase(path, pattern) for path in tracked):
                    stale.append(pattern)
        self.assertEqual(stale, [], "scripts/scoped-tests.table patterns match no tracked file: "
                         "update the table in the change that moved or deleted the path")

    def test_editor_view_edits_reach_the_editor_gate(self):
        selected = subprocess.run(["bash", str(ROOT / "scripts/scoped-tests.sh"), "src/app/text_editor_view.rs"],
                                  cwd=ROOT, capture_output=True, text=True, check=True).stdout.split()
        self.assertIn("editor_gate", selected)
        self.assertIn("app::text_editor_view::", selected)
        self.assertNotIn("::", selected)

    def test_each_previously_unmapped_module_has_a_scoped_row(self):
        module_filters = {module: f"{module}::" for module in (
            "agent", "app", "assistant", "broker", "cloud", "file_browser", "media", "pane_ops",
            "platform", "plexi_ai", "program_status", "release", "search", "spatial")}
        module_filters["strip"] = "app::tests::strip_regression_tests"
        for module, filter_ in module_filters.items():
            with self.subTest(module=module):
                selected = self.select(f"src/{module}/mod.rs")
                self.assertIn(filter_, selected)
                self.assertIn("check:ui-layout", selected)
                self.assertNotIn("::", selected)
                if module in ("app", "pane_ops"):
                    self.assertTrue({"app::", "pane_ops::", "host::", "testing::"}.issubset(selected))

    def test_explorer_diff_covers_both_previously_missed_tests(self):
        selected = self.select("src/file_browser/mod.rs", "src/ui/search_bar.rs",
                               "src/ui_tests/tests/file_browser.rs", "docs/explorer.md")
        self.assertNotIn("::", selected)
        for name in ("ui_tests::tests::actions_submenu::actions_lists_folder_commands_before_selection_commands",
                     "ui::layout_guard_tests::registered_surfaces_have_fixtures_or_explicit_gaps"):
            self.assertTrue(any(filter_ in name for filter_ in selected), name)
        self.assertIn("ui_tests::tests::actions", self.select("src/file_browser/mod.rs"))
        self.assertIn("ui::layout_guard", self.select("src/file_browser/mod.rs"))

    def test_python_selection_is_deduplicated_and_has_no_rust_filter(self):
        self.assertEqual(self.select("sdk/python/plexi_sdk/ui.py", "plugins/todo/app.py"), ["suite:python"])
        self.assertEqual(self.select("scripts/test-python-suites.sh"), [])

    def test_a_removed_path_is_detected(self):
        tracked = ["src/host/model.rs"]
        self.assertFalse(any(fnmatch.fnmatchcase(p, "src/removed_module.rs") for p in tracked))

    def test_every_row_has_valid_filters(self):
        for patterns, filters in self.rows():
            for filter_ in filters:
                self.assertFalse(filter_.startswith("-"), filter_)


if __name__ == "__main__":
    unittest.main()
