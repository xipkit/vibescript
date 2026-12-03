"""Check case selection, timing reliability against saved samples, and measurement output."""

import contextlib
import io
import json
from pathlib import Path
import statistics
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import compare

NAMES = [f"{name}/{mode}" for name in ["numeric_loop", "json_transform", "json_transform_cap", "glue_orders"]
         for mode in ["metered", "unlimited"]]


def summary_for(samples, variants=("rust-portable", "rust-simd")):
    return {
        "rounds": len(samples[0]),
        "cases": {
            f"case-{index}": {
                variant: {"samples_ns": times[:], "median_ns": statistics.median(times)}
                for variant in variants
            }
            for index, times in enumerate(samples)
        },
    }


class TimingReliabilityTests(unittest.TestCase):
    def test_saved_summary_includes_baseline_binaries(self):
        path = compare.ROOT / "benchmarks/results/json-simd-followup/arm64-core-summary.json"
        summary = json.loads(path.read_text())
        reports = compare.timing_reliability(summary)
        self.assertEqual(len(reports), 4)
        for report in reports.values():
            self.assertEqual(report, {
                "disturbed_rounds": [], "pulled_up_medians": 0,
                "case_count": 74, "reliable": True,
            })

    def test_sample_thresholds_are_strict(self):
        summary = summary_for([[100, 120, 120, 120]])
        report = compare.timing_reliability(summary)["rust-portable"]
        self.assertEqual(report["pulled_up_medians"], 0)
        self.assertTrue(report["reliable"])
        summary = summary_for([[100, 140, 140.1, 100]])
        report = compare.timing_reliability(summary)["rust-portable"]
        self.assertEqual(report["disturbed_rounds"], [3])

    def test_five_percent_is_allowed_but_more_warns_per_binary(self):
        summary = summary_for([[100] * 4 for _ in range(20)])
        summary["cases"]["case-0"]["rust-portable"] = {
            "samples_ns": [100, 121, 121, 121], "median_ns": 121,
        }
        report = compare.timing_reliability(summary)["rust-portable"]
        self.assertEqual(report["pulled_up_medians"], 1)
        self.assertTrue(report["reliable"])
        summary["cases"]["case-1"]["rust-portable"] = {
            "samples_ns": [100, 121, 121, 121], "median_ns": 121,
        }
        reports = compare.timing_reliability(summary)
        self.assertEqual(reports["rust-portable"]["pulled_up_medians"], 2)
        self.assertFalse(reports["rust-portable"]["reliable"])
        self.assertTrue(reports["rust-simd"]["reliable"])

    def test_disturbed_round_requires_more_than_half_the_cases(self):
        summary = summary_for([[200, 100, 100, 100], [100] * 4])
        self.assertEqual(compare.timing_reliability(summary)["rust-portable"]["disturbed_rounds"], [])
        summary = summary_for([[200, 100, 100, 100]] * 2)
        report = compare.timing_reliability(summary)["rust-portable"]
        self.assertEqual(report["disturbed_rounds"], [1])
        self.assertTrue(report["reliable"])

    def test_half_the_rounds_disturbed_is_unreliable_even_with_stable_medians(self):
        samples = [[100] * 8 for _ in range(20)]
        for round_index in range(4):
            for offset in range(11):
                samples[(5 * round_index + offset) % 20][round_index] = 200
        report = compare.timing_reliability(summary_for(samples))["rust-portable"]
        self.assertEqual(report["disturbed_rounds"], [1, 2, 3, 4])
        self.assertEqual(report["pulled_up_medians"], 0)
        self.assertFalse(report["reliable"])


def suite(names):
    """Patches the core suite to cases with the given names."""
    return patch.dict(compare.SUITES, {"core": lambda: [{"name": name, "expected": None} for name in names]})


def record(name, timing=100):
    return {
        "name": name, "digest": "digest", "ns_per_call": timing,
        "alloc_bytes": 0, "allocations": 0, "steps": 1,
        "tracked_peak_bytes": 0, "tracked_retained_bytes": 0,
    }


REVISION = "0123456789abcdef0123456789abcdef01234567"


def rss_run(cmd, **kwargs):
    kwargs["stderr"].write("1024 maximum resident set size\n")


class SelectionTests(unittest.TestCase):
    def test_without_patterns_the_whole_suite_is_chosen(self):
        with suite(NAMES):
            cases, selection = compare.select("core", [])
        self.assertEqual([case["name"] for case in cases], NAMES)
        self.assertEqual(selection, {"suite": "core", "patterns": [], "case_count": 8,
                                     "suite_case_count": 8, "partial": False})

    def test_patterns_match_anywhere_and_each_adds_cases_in_suite_order(self):
        patterns = [compare.case_pattern("^glue_orders/"), compare.case_pattern("json_transform")]
        with suite(NAMES):
            cases, selection = compare.select("core", patterns)
        self.assertEqual([case["name"] for case in cases], NAMES[2:])
        self.assertEqual(selection, {"suite": "core", "patterns": ["^glue_orders/", "json_transform"],
                                     "case_count": 6, "suite_case_count": 8, "partial": True})
        with suite(NAMES):
            cases, _ = compare.select("core", [compare.case_pattern("^json_transform/")])
        self.assertEqual([case["name"] for case in cases], ["json_transform/metered", "json_transform/unlimited"])

    def test_patterns_that_choose_every_case_are_a_whole_run(self):
        with suite(NAMES):
            cases, selection = compare.select("core", [compare.case_pattern("metered"), compare.case_pattern("unlimited")])
        self.assertEqual(len(cases), 8)
        self.assertFalse(selection["partial"])

    def test_each_pattern_must_match_a_case(self):
        patterns = [compare.case_pattern(text) for text in ["^glue_orders/", "^json_transfrom/", "nope"]]
        with suite(NAMES), self.assertRaises(ValueError) as raised:
            compare.select("core", patterns)
        self.assertEqual(str(raised.exception), "no core case name matches '^json_transfrom/', 'nope'")


class CommandLineTests(unittest.TestCase):
    def main(self, out, *arguments, validate=None):
        """Runs compare.py without building, validating or timing; returns the exit status, output and measure mock.

        `validate` replaces validation, which otherwise does nothing."""
        measure = Mock()
        validate = validate or Mock(return_value={})
        stdout, stderr = io.StringIO(), io.StringIO()
        with tempfile.TemporaryDirectory() as bins:
            for name in ["rust-portable", "rust-simd", "rust-portable-alloc", "rust-simd-alloc"]:
                (Path(bins) / name).write_bytes(b"")
            with suite(NAMES), patch.object(sys, "argv", ["compare.py", "--skip-build", "--out", str(out), *arguments]), \
                 patch.object(compare, "VARIANTS", ["rust-portable", "rust-simd"]), \
                 patch.object(compare, "BINS", Path(bins)), \
                 patch.object(compare, "build", side_effect=AssertionError("built")), \
                 patch.object(compare, "run", return_value=SimpleNamespace(stdout="")), \
                 patch.object(compare, "validate", validate), \
                 patch.object(compare, "measure", measure), \
                 contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                try:
                    compare.main()
                    status = 0
                except SystemExit as exit:
                    status = exit.code
        return status, stdout.getvalue(), stderr.getvalue(), measure

    def test_cases_choose_what_is_timed_and_say_the_run_is_partial(self):
        with tempfile.TemporaryDirectory() as directory:
            status, stdout, _, measure = self.main(Path(directory) / "out", "--cases", "^json_transform/", "--cases", "^glue")
            self.assertEqual(status, 0)
            out, rounds, target_ms, expected, cases, selection = measure.call_args.args
            self.assertEqual([case["name"] for case in cases], NAMES[2:4] + NAMES[6:])
            self.assertEqual(selection, {"suite": "core", "patterns": ["^json_transform/", "^glue"],
                                         "case_count": 4, "suite_case_count": 8, "partial": True})
            self.assertEqual(stdout.splitlines()[0], "Timing 4 of 8 core cases chosen by --cases, a partial run: "
                             "json_transform/metered, json_transform/unlimited, glue_orders/metered, glue_orders/unlimited")

    def test_without_cases_the_whole_suite_is_timed(self):
        with tempfile.TemporaryDirectory() as directory:
            status, stdout, _, measure = self.main(Path(directory) / "out")
            self.assertEqual(status, 0)
            self.assertEqual([case["name"] for case in measure.call_args.args[4]], NAMES)
            self.assertFalse(measure.call_args.args[5]["partial"])
            self.assertEqual(stdout, "")

    def test_a_baseline_joins_validation_under_its_flavors_names_even_when_nothing_is_timed(self):
        with tempfile.TemporaryDirectory() as directory:
            baseline = Path(directory) / "baseline"
            baseline.mkdir()
            (baseline / "revision").write_text(REVISION + "\n")
            for name in ["rust-portable", "rust-simd", "rust-portable-alloc", "rust-simd-alloc"]:
                (baseline / name).write_bytes(f"baseline {name}".encode())
            for arguments in [["--validate-only"], ["--rounds", "4"]]:
                with self.subTest(arguments=arguments):
                    seen = {}

                    def validate(out, revision):
                        seen.update(revision=revision, variants=list(compare.VARIANTS),
                                    bins={path.name: path.read_bytes() for path in compare.BINS.iterdir()})
                        return {}

                    status, _, _, measure = self.main(Path(directory) / arguments[0].strip("-"),
                                                      "--baseline", str(baseline), *arguments, validate=validate)
                    self.assertEqual(status, 0)
                    self.assertEqual(seen["revision"], REVISION)
                    self.assertEqual(seen["variants"], ["rust-portable", "rust-simd", "rust-before-portable", "rust-before-simd"])
                    for flavor in ["portable", "simd"]:
                        for suffix in ["", "-alloc"]:
                            self.assertEqual(seen["bins"][f"rust-before-{flavor}{suffix}"], f"baseline rust-{flavor}{suffix}".encode())
                    self.assertEqual(measure.called, arguments != ["--validate-only"])
                    if measure.called:
                        self.assertEqual(measure.call_args.kwargs["baseline_revision"], REVISION)
            validate = Mock(return_value={})
            self.assertEqual(self.main(Path(directory) / "alone", "--validate-only", validate=validate)[0], 0)
            validate.assert_called_once_with((Path(directory) / "alone").resolve(), None)

    def test_bad_cases_stop_before_anything_runs(self):
        for arguments, message in [
            (["--cases", "json_transform["], "argument --cases: 'json_transform[' is not a regular expression: "),
            (["--cases", "^glue", "--cases", "^json_transfrom/"], "--cases: no core case name matches '^json_transfrom/'"),
            (["--validate-only", "--cases", "^glue"], "--cases chooses cases to time, and --validate-only times none"),
        ]:
            with self.subTest(arguments=arguments), tempfile.TemporaryDirectory() as directory:
                out = Path(directory) / "out"
                status, _, stderr, measure = self.main(out, *arguments)
                self.assertEqual(status, 2)
                # Python versions name the program differently under `python3 -m unittest`.
                self.assertIn(f": error: {message}", stderr)
                self.assertFalse(out.exists())
                measure.assert_not_called()


class ValidationTests(unittest.TestCase):
    def validate(self, out, accounts, *arguments):
        """Validates a fixture for each name in `accounts`, where each build charges the counters listed for it; returns stdout."""
        names = list(accounts["rust-portable"])
        cases = [{"name": name, "source": "", "args": [], "expected": 1} for name in names]

        def invoke(variant, fixtures, iterations, mode, path):
            return [{"name": name, "digest": "digest", "result_json": "1",
                     **dict(zip(compare.ACCOUNTING, accounts[variant][name]))} for name in names]

        stdout = io.StringIO()
        with patch.object(compare, "conformance_cases", return_value=cases), \
             patch.object(compare, "benchmark_cases", return_value=[]), \
             patch.object(compare, "json_benchmark_cases", return_value=[]), \
             patch.object(compare, "text_benchmark_cases", return_value=[]), \
             patch.object(compare, "parse_benchmark_cases", return_value=[]), \
             patch.object(compare, "VARIANTS", list(accounts)), \
             patch.object(compare, "invoke", side_effect=invoke), \
             patch.object(compare.golden, "main", return_value=0), \
             contextlib.redirect_stdout(stdout):
            compare.validate(out, *arguments)
        return stdout.getvalue()

    def test_portable_and_simd_builds_must_charge_alike(self):
        accounts = {"rust-portable": {"a": (1, 2, 3), "b": (4, 5, 6)},
                    "rust-simd": {"a": (1, 2, 3), "b": (4, 5, 6)}}
        with tempfile.TemporaryDirectory() as directory:
            stdout = self.validate(Path(directory), accounts)
            self.assertFalse((Path(directory) / "accounting-changes.jsonl").exists())
        self.assertIn("rust-simd: 2 shared cases match expected results\n", stdout)
        self.assertNotIn("Accounting", stdout)
        for field in range(3):
            changed = list(accounts["rust-portable"]["b"])
            changed[field] += 1
            with self.subTest(field=compare.ACCOUNTING[field]), tempfile.TemporaryDirectory() as directory, \
                 self.assertRaisesRegex(AssertionError, "Rust accounting differs between portable and SIMD"):
                self.validate(Path(directory), {**accounts, "rust-simd": {**accounts["rust-simd"], "b": tuple(changed)}})


    def test_a_baseline_reports_each_flavors_accounting_changes_by_fixture(self):
        current = {"a": (10, 100, 0), "b": (20, 200, 8), "c": (30, 300, 0), "d": (5, 50, 0), "e": (1, 1, 1)}
        accounts = {
            "rust-portable": current, "rust-simd": dict(current),
            "rust-before-portable": {**current, "b": (21, 200, 16), "c": (30, 290, 0), "d": (5, 45, 0)},
            "rust-before-simd": {**current, "b": (21, 200, 16), "d": (5, 40, 0)},
        }
        with tempfile.TemporaryDirectory() as directory:
            stdout = self.validate(Path(directory), accounts, REVISION)
            saved = [json.loads(line) for line in (Path(directory) / "accounting-changes.jsonl").read_text().splitlines()]
        self.assertEqual(stdout.splitlines(), [
            f"{variant}: 5 shared cases match expected results" for variant in accounts
        ] + [
            f"Accounting against baseline {REVISION}, every change saved to accounting-changes.jsonl:",
            "rust-portable: 3 of 5 validation records differ from rust-before-portable; steps 0 higher, 1 lower; "
            "tracked_peak_bytes 2 higher, 0 lower; tracked_retained_bytes 0 higher, 1 lower",
            "rust-simd: 2 of 5 validation records differ from rust-before-simd; steps 0 higher, 1 lower; "
            "tracked_peak_bytes 1 higher, 0 lower; tracked_retained_bytes 0 higher, 1 lower",
            "  b (portable, simd): steps 21 -> 20, tracked_retained_bytes 16 -> 8",
            "  c (portable): tracked_peak_bytes 290 -> 300",
            "  d (portable): tracked_peak_bytes 45 -> 50; (simd): tracked_peak_bytes 40 -> 50",
            "golden-portable:",
            "golden-simd:",
        ])

        def change(name, flavor, before, after):
            return {"name": name, "flavor": flavor,
                    "before": dict(zip(compare.ACCOUNTING, before)), "after": dict(zip(compare.ACCOUNTING, after))}

        self.assertEqual(saved, [
            change("b", "portable", (21, 200, 16), (20, 200, 8)),
            change("b", "simd", (21, 200, 16), (20, 200, 8)),
            change("c", "portable", (30, 290, 0), (30, 300, 0)),
            change("d", "portable", (5, 45, 0), (5, 50, 0)),
            change("d", "simd", (5, 40, 0), (5, 50, 0)),
        ])

    def test_an_unchanged_baseline_saves_an_empty_report(self):
        current = {"a": (10, 100, 0), "b": (20, 200, 8)}
        accounts = {variant: dict(current) for variant in
                    ["rust-portable", "rust-simd", "rust-before-portable", "rust-before-simd"]}
        with tempfile.TemporaryDirectory() as directory:
            stdout = self.validate(Path(directory), accounts, REVISION)
            self.assertEqual((Path(directory) / "accounting-changes.jsonl").read_text(), "")
        self.assertIn(f"Accounting against baseline {REVISION}, every change saved to accounting-changes.jsonl:\n"
                      "rust-portable: 0 of 2 validation records differ from rust-before-portable\n"
                      "rust-simd: 0 of 2 validation records differ from rust-before-simd\n"
                      "golden-portable:\n", stdout)

    def test_a_report_shows_the_first_fixtures_and_counts_the_rest(self):
        names = [f"case-{index:02}" for index in range(compare.SHOWN_CHANGES + 2)]
        current = {name: (2, 0, 0) for name in names}
        before = {name: (1, 0, 0) for name in names}
        accounts = {"rust-portable": current, "rust-simd": dict(current),
                    "rust-before-portable": before, "rust-before-simd": dict(before)}
        with tempfile.TemporaryDirectory() as directory:
            stdout = self.validate(Path(directory), accounts, REVISION)
            saved = (Path(directory) / "accounting-changes.jsonl").read_text().splitlines()
        self.assertEqual(len(saved), 2 * len(names))
        listed = [line for line in stdout.splitlines() if line.startswith("  ")]
        self.assertEqual(listed, [f"  {name} (portable, simd): steps 1 -> 2" for name in names[:compare.SHOWN_CHANGES]]
                         + ["  and 2 more fixtures"])
        self.assertIn(f"rust-simd: {len(names)} of {len(names)} validation records differ from rust-before-simd; "
                      f"steps {len(names)} higher, 0 lower; tracked_peak_bytes 0 higher, 0 lower; "
                      "tracked_retained_bytes 0 higher, 0 lower\n", stdout)


class MeasurementReportTests(unittest.TestCase):
    def test_invoke_passes_padding_to_the_child_and_saves_it_on_every_sample(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            original = "existing padding"
            for padding_bytes in (0, 528):
                with self.subTest(padding_bytes=padding_bytes), \
                     patch.dict(compare.os.environ, {"VIBESCRIPT_COMPARE_PADDING": original}), \
                     patch.object(compare, "run") as run:
                    raw_samples = [record("first"), record("second")]

                    def write_records(cmd, *, stdout, **kwargs):
                        for sample in raw_samples:
                            stdout.write(json.dumps(sample) + "\n")

                    run.side_effect = write_records
                    path = out / "round-00-rust-portable.jsonl"
                    samples = compare.invoke("rust-portable", out / "inputs.json", 0, "timing", path,
                                             padding_bytes=padding_bytes)

                    command = run.call_args.args[0]
                    self.assertEqual(command[0], out / "compare-runner")
                    self.assertEqual(len(run.call_args.kwargs["env"]["VIBESCRIPT_COMPARE_PADDING"]), padding_bytes)
                    self.assertEqual(compare.os.environ["VIBESCRIPT_COMPARE_PADDING"], original)
                    expected = [{**sample, "padding_bytes": padding_bytes} for sample in raw_samples]
                    self.assertEqual(samples, expected)
                    self.assertEqual([json.loads(line) for line in path.read_text().splitlines()], expected)

    def test_measure_saves_and_prints_each_binary_and_warns_only_when_unreliable(self):
        for noisy in (False, True):
            with self.subTest(noisy=noisy), tempfile.TemporaryDirectory() as directory:
                out = Path(directory)
                names = [f"case-{index}" for index in range(20)]

                def invoke(variant, fixtures, iterations, mode, path, *, padding_bytes=None):
                    records = []
                    for index, case in enumerate(json.loads(fixtures.read_text())):
                        timing = 100
                        if noisy and variant == "rust-portable" and path.name.startswith("round-"):
                            round_index = int(path.name.split("-")[1])
                            if round_index == 1 or (index < 2 and round_index in (2, 3, 4)):
                                timing = 200
                        records.append(record(case["name"], timing))
                    return records

                stdout, stderr = io.StringIO(), io.StringIO()
                with suite(names):
                    cases, selection = compare.select("core", [])
                with patch.object(compare, "VARIANTS", ["rust-portable", "rust-simd"]), \
                     patch.object(compare, "invoke", side_effect=invoke), \
                     patch.object(compare, "run", side_effect=rss_run), \
                     contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                    compare.measure(out, 8, 1, {name: "digest" for name in names}, cases, selection)

                summary = json.loads((out / "summary.json").read_text())
                self.assertEqual(summary["round_padding_bytes"], [0, 528, 1056, 1584, 2112, 2640, 3168, 3696])
                self.assertEqual(summary["selection"], {"suite": "core", "patterns": [], "case_count": 20,
                                                        "suite_case_count": 20, "partial": False})
                portable = summary["timing_reliability"]["rust-portable"]
                self.assertEqual(portable, {
                    "disturbed_rounds": [2] if noisy else [],
                    "pulled_up_medians": 2 if noisy else 0,
                    "case_count": 20, "reliable": not noisy, "partial": False,
                })
                self.assertEqual(summary["cases"]["case-0"]["rust-portable"]["samples_ns"],
                                 [100, 200, 200, 200, 200, 100, 100, 100] if noisy else [100] * 8)
                self.assertIn(f"rust-portable: disturbed rounds {portable['disturbed_rounds']} of 8; "
                              f"medians >1.2x own best: {portable['pulled_up_medians']}/20; "
                              f"{'UNRELIABLE' if noisy else 'ok'}\n", stdout.getvalue())
                self.assertIn("rust-simd: disturbed rounds [] of 8; medians >1.2x own best: 0/20; ok\n", stdout.getvalue())
                self.assertNotIn("Median timing changes", stdout.getvalue())
                if noisy:
                    self.assertIn("WARNING: rust-portable timing is UNRELIABLE", stderr.getvalue())
                    self.assertNotIn("rust-simd", stderr.getvalue())
                else:
                    self.assertEqual(stderr.getvalue(), "")

    def test_a_partial_run_times_only_its_cases_and_every_report_says_so(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            chosen = ["json_transform/metered", "json_transform/unlimited", "glue_orders/metered", "glue_orders/unlimited"]
            timed, measured = [], []

            def invoke(variant, fixtures, iterations, mode, path, *, padding_bytes=None):
                names = [case["name"] for case in json.loads(fixtures.read_text())]
                timed.append((path.name, names))
                return [record(name) for name in names]

            def rss(cmd, **kwargs):
                measured.append([case["name"] for case in json.loads(Path(cmd[3]).read_text())])
                rss_run(cmd, **kwargs)

            with suite(NAMES):
                cases, selection = compare.select("core", [compare.case_pattern("^json_transform/"),
                                                           compare.case_pattern("^glue_orders/")])
            stdout, stderr = io.StringIO(), io.StringIO()
            with patch.object(compare, "VARIANTS", ["rust-portable", "rust-simd"]), \
                 patch.object(compare, "invoke", side_effect=invoke), \
                 patch.object(compare, "run", side_effect=rss), \
                 contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                compare.measure(out, 4, 1, {name: "digest" for name in NAMES}, cases, selection)

            # The pilots, every timed round and the allocation counts run only the chosen cases.
            self.assertEqual(len(timed), 2 + 4 * 2 + 2)
            for name, names in timed:
                self.assertEqual(names, chosen, name)
            self.assertEqual(measured, [[name] for name in chosen] * 2)
            summary = json.loads((out / "summary.json").read_text())
            self.assertEqual(list(summary["cases"]), chosen)
            self.assertEqual(summary["selection"], {"suite": "core", "patterns": ["^json_transform/", "^glue_orders/"],
                                                    "case_count": 4, "suite_case_count": 8, "partial": True})
            for variant in ["rust-portable", "rust-simd"]:
                self.assertEqual(summary["timing_reliability"][variant], {
                    "disturbed_rounds": [], "pulled_up_medians": 0, "case_count": 4, "reliable": True, "partial": True,
                })
                self.assertIn(f"{variant}: disturbed rounds [] of 4; medians >1.2x own best: 0/4; "
                              "ok (partial run: 4 of 8 core cases)\n", stdout.getvalue())
            self.assertEqual(stderr.getvalue(), "")

    def test_paired_partial_report_shows_reliability_for_both_binaries(self):
        """Report median deltas even when either side of a pair has noisy samples."""
        name = "json_transform/metered"
        medians = {"rust-before-portable": 100, "rust-portable": 125,
                   "rust-before-simd": 200, "rust-simd": 150}
        noisy = {"rust-before-portable", "rust-simd"}
        round_launches = []

        def invoke(variant, fixtures, iterations, mode, path, *, padding_bytes=None):
            if path.name.startswith("round-"):
                round_launches.append((variant, padding_bytes))
            else:
                self.assertIsNone(padding_bytes)
            records = []
            for case in json.loads(fixtures.read_text()):
                timing = 100
                if case["name"] == name:
                    timing = medians[variant.removesuffix("-alloc")]
                    if variant in noisy and path.name.startswith("round-00-"):
                        timing /= 2
                records.append(record(case["name"], timing))
            return records

        with tempfile.TemporaryDirectory() as directory, suite(NAMES):
            out = Path(directory)
            cases, selection = compare.select("core", [compare.case_pattern("^json_transform/")])
            stdout, stderr = io.StringIO(), io.StringIO()
            with patch.object(compare, "VARIANTS", list(medians)), \
                 patch.object(compare, "invoke", side_effect=invoke), \
                 patch.object(compare, "run", side_effect=rss_run), \
                 contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
                compare.measure(out, 4, 1, {case["name"]: "digest" for case in cases}, cases, selection,
                                baseline_revision=REVISION)
            summary = json.loads((out / "summary.json").read_text())

        self.assertEqual(summary["round_padding_bytes"], [0, 528, 1056, 1584])
        self.assertEqual(round_launches, [
            (variant, padding_bytes)
            for order, padding_bytes in zip(summary["order"], summary["round_padding_bytes"])
            for variant in order
        ])
        self.assertEqual({variant: timing["median_ns"] for variant, timing in summary["cases"][name].items()}, medians)
        self.assertEqual(summary["cases"][name]["rust-before-portable"]["samples_ns"], [50, 100, 100, 100])
        self.assertEqual(stdout.getvalue().splitlines()[-10:], [
            f"Median timing changes from baseline {REVISION} to current",
            "Timing coverage: 2 of 8 core cases (partial run). All timings in summary.json.",
            "portable timing reliability (baseline: UNRELIABLE, current: ok)",
            "  Largest slowdowns (1 of 1)",
            f"    {name}: +25.00% (100.00 -> 125.00 ns)",
            "  No speedups",
            "simd timing reliability (baseline: ok, current: UNRELIABLE)",
            "  No slowdowns",
            "  Largest speedups (1 of 1)",
            f"    {name}: -25.00% (200.00 -> 150.00 ns)",
        ])

    def test_full_paired_report_shows_the_largest_changes_in_each_direction(self):
        """Rank percentages ahead of absolute deltas and cap each direction independently."""
        timings = {}
        for percent in (10, 30, 20, 60, 40, 50):
            baseline = 100 if percent == 60 else 1000
            for direction, sign in [("slower", 1), ("faster", -1)]:
                timings[f"{direction}-{percent}"] = {
                    "rust-before-portable": {"median_ns": baseline},
                    "rust-portable": {"median_ns": baseline * (100 + sign * percent) / 100},
                    "rust-before-simd": {"median_ns": 1000},
                    "rust-simd": {"median_ns": 1000},
                }
        timings["slower-060"] = timings["slower-60"]
        timings["faster-10"]["rust-before-simd"]["median_ns"] = 0
        size = len(timings)
        summary = {
            "selection": {"suite": "core", "case_count": size, "suite_case_count": size, "partial": False},
            "cases": timings,
            "timing_reliability": {variant: {"reliable": True} for variant in timings["slower-10"]},
        }
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            compare.report_timing_changes(summary, REVISION)

        self.assertIn(f"Timing coverage: {size} of {size} core cases. All timings in summary.json.", stdout.getvalue())
        self.assertIn("Largest slowdowns (5 of 7)", stdout.getvalue())
        self.assertIn("Largest speedups (5 of 6)", stdout.getvalue())
        self.assertEqual([line.strip().split(":")[0] for line in stdout.getvalue().splitlines() if line.startswith("    ")], [
            "slower-060", "slower-60", "slower-50", "slower-40", "slower-30",
            "faster-60", "faster-50", "faster-40", "faster-30", "faster-20",
        ])
        self.assertEqual(stdout.getvalue().splitlines()[-4:], [
            "simd timing reliability (baseline: ok, current: ok)",
            "  Cases with zero baseline median: 1 (relative change unavailable)",
            "  No slowdowns",
            "  No speedups",
        ])


if __name__ == "__main__":
    unittest.main()
