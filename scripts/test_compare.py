"""Check case selection, timing reliability against saved samples, and measurement output."""

import contextlib
import hashlib
import io
import json
import os
from pathlib import Path
import statistics
import subprocess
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
RUSTUP_RUSTC = """rustc 1.100.0 (0ef1bc386 2026-11-09)
binary: rustc
commit-hash: 0ef1bc386059596dada8fb65b50425aab2ea637a
commit-date: 2026-11-09
host: x86_64-unknown-linux-gnu
release: 1.100.0
LLVM version: 23.1.5
"""
# The same release and LLVM from another distribution: only the version line tells them apart.
ARCH_RUSTC = """rustc 1.100.0 (0ef1bc386 2026-11-09) (Arch Linux rust 1:1.100.0-1)
binary: rustc
commit-hash: 0ef1bc386059596dada8fb65b50425aab2ea637a
commit-date: 2026-11-09
host: x86_64-unknown-linux-gnu
release: 1.100.0
LLVM version: 23.1.5
"""
IDENTITY = {"revision": REVISION, "uncommitted_changes": "", "rustc": RUSTUP_RUSTC, "build_settings": {}}
BUILT = [name for name, _, _ in compare.BUILDS]
PRESERVED = ["rust-portable", "rust-portable-alloc", "rust-simd", "rust-simd-alloc"]


def save_build(directory, names, identity=IDENTITY, label="current"):
    """Writes a binary for each name and a build record describing them as built with `identity`; returns the record."""
    directory.mkdir(parents=True, exist_ok=True)
    for name in names:
        (directory / name).write_bytes(f"{label} {name}".encode())
    record = {**identity, "binary_sha256": {
        name: hashlib.sha256((directory / name).read_bytes()).hexdigest() for name in names}}
    (directory / "build.json").write_text(json.dumps(record))
    return record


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
    def main(self, out, *arguments, validate=None, current=IDENTITY, skip_build=True, build=None, prepare=None):
        """Runs compare.py without building, validating or timing; returns the exit status, output and measure mock.

        The run's binaries carry a build record describing them as built with `current`, or none when it is None;
        `prepare` may then change them. Without `skip_build`, `current` is what a build would record instead, and
        `build` replaces building, which otherwise fails the test. `validate` replaces validation, which otherwise
        does nothing."""
        measure = Mock()
        validate = validate or Mock(return_value={})
        stdout, stderr = io.StringIO(), io.StringIO()
        with tempfile.TemporaryDirectory() as bins:
            bins = Path(bins)
            if current is None:
                for name in BUILT:
                    (bins / name).write_bytes(f"current {name}".encode())
            else:
                save_build(bins, BUILT, current)
            if prepare:
                prepare(bins)
            build_option = ["--skip-build"] if skip_build else []
            with suite(NAMES), patch.object(sys, "argv", ["compare.py", *build_option, "--out", str(out), *arguments]), \
                 patch.object(compare, "VARIANTS", ["rust-portable", "rust-simd"]), \
                 patch.object(compare, "BINS", bins), \
                 patch.object(compare, "build_identity", return_value=current), \
                 patch.object(compare, "build", build or Mock(side_effect=AssertionError("built"))), \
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
            baseline_record = save_build(baseline, PRESERVED, label="baseline")
            for arguments in [["--validate-only"], ["--rounds", "4"]]:
                with self.subTest(arguments=arguments):
                    out = Path(directory) / arguments[0].strip("-")
                    seen = {}

                    def validate(out, revision):
                        seen.update(revision=revision, variants=list(compare.VARIANTS),
                                    bins={path.name: path.read_bytes() for path in compare.BINS.iterdir()},
                                    record=json.loads((compare.BINS / "build.json").read_text()))
                        return {}

                    status, _, _, measure = self.main(out, "--baseline", str(baseline), *arguments, validate=validate)
                    self.assertEqual(status, 0)
                    self.assertEqual(seen["revision"], REVISION)
                    self.assertEqual(seen["variants"], ["rust-portable", "rust-simd", "rust-before-portable", "rust-before-simd"])
                    for flavor in ["portable", "simd"]:
                        for suffix in ["", "-alloc"]:
                            self.assertEqual(seen["bins"][f"rust-before-{flavor}{suffix}"], f"baseline rust-{flavor}{suffix}".encode())
                    environment = json.loads((out / "environment.json").read_text())
                    self.assertEqual(environment["build"], seen["record"])
                    self.assertEqual(environment["baseline_build"], baseline_record)
                    self.assertEqual(measure.called, arguments != ["--validate-only"])
                    if measure.called:
                        self.assertEqual(measure.call_args.kwargs["baseline_revision"], REVISION)
            validate = Mock(return_value={})
            self.assertEqual(self.main(Path(directory) / "alone", "--validate-only", validate=validate)[0], 0)
            validate.assert_called_once_with((Path(directory) / "alone").resolve(), None)
            self.assertIsNone(json.loads((Path(directory) / "alone/environment.json").read_text())["baseline_build"])

    def test_a_saved_baseline_preserves_the_validated_build_for_later_comparisons(self):
        with tempfile.TemporaryDirectory() as directory:
            saved = Path(directory) / "saved"

            def validate(out, revision):
                self.assertFalse(saved.exists(), "saved before validation")
                return {}

            status, stdout, _, _ = self.main(Path(directory) / "save", "--validate-only", "--save-baseline", str(saved),
                                             validate=validate)
            self.assertEqual(status, 0)
            self.assertEqual(stdout, f"Saved the build of {REVISION} as a baseline in {saved.resolve()}\n")
            self.assertEqual(sorted(path.name for path in saved.iterdir()), sorted(PRESERVED + ["build.json"]))
            self.assertEqual(json.loads((saved / "build.json").read_text()), {**IDENTITY, "binary_sha256": {
                name: hashlib.sha256(f"current {name}".encode()).hexdigest() for name in PRESERVED}})

            seen = {}

            def validate(out, revision):
                seen.update({path.name: path.read_bytes() for path in compare.BINS.glob("rust-before-*")})
                return {}

            status, _, _, _ = self.main(Path(directory) / "compare", "--validate-only", "--baseline", str(saved),
                                        validate=validate)
            self.assertEqual(status, 0)
            self.assertEqual(seen, {f"rust-before-{name.removeprefix('rust-')}": f"current {name}".encode()
                                    for name in PRESERVED})

    def test_a_baseline_is_saved_only_from_a_committed_build_into_a_new_directory(self):
        with tempfile.TemporaryDirectory() as directory:
            saved = Path(directory) / "saved"
            uncommitted = {**IDENTITY, "uncommitted_changes": " M src/lib.rs\n"}
            for skip_build in [True, False]:
                with self.subTest(skip_build=skip_build):
                    out = Path(directory) / f"uncommitted-{skip_build}"
                    validate = Mock()
                    status, _, stderr, _ = self.main(out, "--validate-only", "--save-baseline", str(saved),
                                                     current=uncommitted, skip_build=skip_build, validate=validate)
                    self.assertEqual(status, 2)
                    self.assertIn(": error: --save-baseline: the build has uncommitted changes to tracked files, so its "
                                  "revision would not describe the baseline; commit them first:\n M src/lib.rs\n", stderr)
                    self.assertFalse(out.exists())
                    self.assertFalse(saved.exists())
                    validate.assert_not_called()
            saved.mkdir()
            (saved / "kept").write_text("")
            out = Path(directory) / "existing"
            validate = Mock()
            status, _, stderr, _ = self.main(out, "--validate-only", "--save-baseline", str(saved), validate=validate)
            self.assertEqual(status, 2)
            self.assertIn(f": error: --save-baseline: {saved} already exists", stderr)
            self.assertFalse(out.exists())
            self.assertEqual([path.name for path in saved.iterdir()], ["kept"])
            validate.assert_not_called()

    def test_a_build_that_fails_validation_or_changes_after_it_leaves_no_usable_baseline(self):
        with tempfile.TemporaryDirectory() as directory:
            saved = Path(directory) / "failed"
            with self.assertRaisesRegex(AssertionError, "differs from the goldens"):
                self.main(Path(directory) / "failed-out", "--validate-only", "--save-baseline", str(saved),
                          validate=Mock(side_effect=AssertionError("golden-simd differs from the goldens")))
            self.assertFalse(saved.exists())

            saved = Path(directory) / "replaced"

            def replace_after_validation(out, revision):
                (compare.BINS / "rust-simd-alloc").write_bytes(b"rebuilt")
                return {}

            with self.assertRaisesRegex(ValueError, "rust-simd-alloc is not the rust-simd-alloc that .*build.json "
                                        "records; it was replaced after that build"):
                self.main(Path(directory) / "replaced-out", "--validate-only", "--save-baseline", str(saved),
                          validate=replace_after_validation)
            self.assertFalse((saved / "build.json").exists())
            status, _, stderr, _ = self.main(Path(directory) / "later", "--validate-only", "--baseline", str(saved))
            self.assertEqual(status, 2)
            self.assertIn(f": error: --baseline: {saved.resolve()} has no build.json recording what built its binaries", stderr)

    def test_a_baseline_without_a_matching_build_record_stops_before_anything_runs(self):
        def rewrite(change):
            def apply(baseline):
                record = json.loads((baseline / "build.json").read_text())
                change(record)
                (baseline / "build.json").write_text(json.dumps(record))
            return apply

        def without(name):
            return lambda baseline: (baseline / name).unlink()

        def revision_file_only(baseline):
            (baseline / "build.json").unlink()
            (baseline / "revision").write_text(REVISION + "\n")

        def replace(name):
            return lambda baseline: (baseline / name).write_bytes(b"rebuilt")

        cases = [
            ("revision file only", revision_file_only, {}, "{baseline} has no build.json recording what built its binaries"),
            ("not JSON", lambda baseline: (baseline / "build.json").write_text("revision"), {}, "{baseline}/build.json is not JSON: "),
            ("missing field", rewrite(lambda record: record.pop("rustc")), {},
             "{baseline}/build.json is not a build record with the fields revision, uncommitted_changes, rustc, "
             "build_settings, binary_sha256"),
            ("short revision", rewrite(lambda record: record.update(revision=REVISION[:8])), {},
             "{baseline}/build.json does not give a full commit hash"),
            ("binary missing", without("rust-portable"), {}, "{baseline}/rust-portable is missing"),
            ("binary unrecorded", rewrite(lambda record: record["binary_sha256"].pop("rust-simd")), {},
             "{baseline}/build.json records no rust-simd"),
            ("binary replaced", replace("rust-simd-alloc"), {},
             "{baseline}/rust-simd-alloc is not the rust-simd-alloc that {baseline}/build.json records; "
             "it was replaced after that build"),
            ("uncommitted changes", rewrite(lambda record: record.update(uncommitted_changes=" M src/lib.rs\n")), {},
             "the baseline was built with uncommitted changes, so its revision does not describe it"),
            ("another distribution", rewrite(lambda record: record.update(rustc=ARCH_RUSTC)), {},
             "the baseline was built by a different compiler; rustc -vV gave\n"
             "  baseline: rustc 1.100.0 (0ef1bc386 2026-11-09) (Arch Linux rust 1:1.100.0-1)\n"
             "  current:  rustc 1.100.0 (0ef1bc386 2026-11-09)\n"),
            ("flags only in the baseline", rewrite(lambda record: record.update(build_settings={"RUSTFLAGS": "-C target-cpu=native"})), {},
             "RUSTFLAGS was '-C target-cpu=native' for the baseline and is unset for the current build\n"),
            ("profile only in the current build", lambda baseline: None, {"CARGO_PROFILE_RELEASE_LTO": "false"},
             "CARGO_PROFILE_RELEASE_LTO was unset for the baseline and is 'false' for the current build\n"),
            ("every difference", rewrite(lambda record: record.update(
                rustc=ARCH_RUSTC, build_settings={"RUSTFLAGS": "-C target-cpu=native", "CARGO_BUILD_RUSTFLAGS": "-g"})),
             {"RUSTFLAGS": "-C target-cpu=x86-64-v3", "CARGO_BUILD_RUSTFLAGS": "-g"},
             "the baseline was built by a different compiler; rustc -vV gave\n"
             "  baseline: rustc 1.100.0 (0ef1bc386 2026-11-09) (Arch Linux rust 1:1.100.0-1)\n"
             "  current:  rustc 1.100.0 (0ef1bc386 2026-11-09)\n"
             "RUSTFLAGS was '-C target-cpu=native' for the baseline and is '-C target-cpu=x86-64-v3' for the current build\n"),
        ]
        for label, change, settings, message in cases:
            for skip_build in [True, False]:
                with self.subTest(label=label, skip_build=skip_build), tempfile.TemporaryDirectory() as directory:
                    baseline = Path(directory) / "baseline"
                    save_build(baseline, PRESERVED, label="baseline")
                    change(baseline)
                    out = Path(directory) / "out"
                    validate = Mock()
                    # Without --skip-build, the mismatch must stop the run before the build that would fail the test.
                    status, _, stderr, measure = self.main(
                        out, "--baseline", str(baseline), current={**IDENTITY, "build_settings": settings},
                        skip_build=skip_build, validate=validate)
                    self.assertEqual(status, 2)
                    self.assertIn(f": error: --baseline: {message.format(baseline=baseline.resolve())}", stderr)
                    self.assertFalse(out.exists())
                    validate.assert_not_called()
                    measure.assert_not_called()

    def test_a_build_paired_with_a_baseline_records_what_was_checked(self):
        with tempfile.TemporaryDirectory() as directory:
            baseline = Path(directory) / "baseline"
            settings = {"RUSTFLAGS": "-C target-cpu=native"}
            baseline_record = save_build(baseline, PRESERVED, {**IDENTITY, "build_settings": settings}, label="baseline")
            built = {}

            def build(out, identity):
                built.update(identity=identity, record=save_build(compare.BINS, BUILT, identity, label="rebuilt"))
                return built["record"]

            out = Path(directory) / "out"
            status, _, stderr, _ = self.main(out, "--validate-only", "--baseline", str(baseline),
                                             current={**IDENTITY, "build_settings": settings}, skip_build=False, build=build)
            self.assertEqual(status, 0, stderr)
            self.assertEqual(built["identity"], {**IDENTITY, "build_settings": settings})
            environment = json.loads((out / "environment.json").read_text())
            self.assertEqual(environment["build"], built["record"])
            self.assertEqual(environment["baseline_build"], baseline_record)

    def test_skip_build_reuses_only_binaries_their_build_record_describes(self):
        for label, current, prepare, message in [
            ("no record", None, None, "{bins} has no build.json recording what built its binaries"),
            ("golden binary replaced", IDENTITY, lambda bins: (bins / "golden-simd").write_bytes(b"other"),
             "{bins}/golden-simd is not the golden-simd that {bins}/build.json records; it was replaced after that build"),
        ]:
            with self.subTest(label=label), tempfile.TemporaryDirectory() as directory:
                out = Path(directory) / "out"
                seen = {}

                def remember(bins):
                    seen["bins"] = bins
                    if prepare:
                        prepare(bins)

                validate = Mock()
                status, _, stderr, _ = self.main(out, "--validate-only", current=current, prepare=remember, validate=validate)
                self.assertEqual(status, 2)
                self.assertIn(f": error: --skip-build: {message.format(bins=seen['bins'])}; build without --skip-build", stderr)
                self.assertFalse(out.exists())
                validate.assert_not_called()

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


def checkout(directory):
    """Commits a file named `tracked` in a new repository in the directory; returns the repository and its revision."""
    root = directory / "repo"
    git = ["git", "-C", str(root), "-c", "user.name=Test", "-c", "user.email=test@example.com",
           "-c", "commit.gpgsign=false"]
    subprocess.run(["git", "-c", "init.defaultBranch=main", "init", "-q", str(root)], check=True)
    (root / "tracked").write_text("1\n")
    subprocess.run([*git, "add", "tracked"], check=True)
    subprocess.run([*git, "commit", "-q", "-m", "initial"], check=True)
    return root, subprocess.run([*git, "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()


class BuildRecordTests(unittest.TestCase):
    def test_identity_describes_the_checkout_the_compiler_and_the_build_settings(self):
        with tempfile.TemporaryDirectory() as directory:
            root, revision = checkout(Path(directory))
            rustc = Path(directory) / "rustc"
            rustc.write_text("#!/bin/sh\nprintf 'rustc 9.9.9 (stand-in)\\nrun in: %s\\nargs: %s\\n' \"$PWD\" \"$*\"\n")
            rustc.chmod(0o755)
            settings = {
                "RUSTFLAGS": "-C target-cpu=native", "CARGO_ENCODED_RUSTFLAGS": "-Ctarget-cpu=native\x1f-g",
                "CARGO_BUILD_RUSTFLAGS": "-g", "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS": "-C opt-level=2",
                "CARGO_PROFILE_RELEASE_LTO": "false", "CARGO_PROFILE_RELEASE_CODEGEN_UNITS": "16",
            }
            unrelated = {"CARGO_HOME": "/cargo", "CARGO_TARGET_DIR": "/target", "RUSTC_WRAPPER": "sccache",
                         "RUST_LOG": "debug", "RUSTDOCFLAGS": "-D warnings", "MY_RUSTFLAGS": "-g"}
            environment = {"PATH": os.environ["PATH"], "RUSTC": str(rustc), **settings, **unrelated}
            with patch.object(compare, "ROOT", root), patch.dict(os.environ, environment, clear=True):
                # Untracked files are not part of the build's source.
                (root / "untracked").write_text("")
                identity = compare.build_identity()
                (root / "tracked").write_text("2\n")
                changed = compare.build_identity()
        self.assertEqual(identity, {
            "revision": revision, "uncommitted_changes": "",
            "rustc": f"rustc 9.9.9 (stand-in)\nrun in: {root.resolve()}\nargs: -vV\n",
            "build_settings": settings,
        })
        self.assertEqual(changed["uncommitted_changes"], " M tracked\n")

    def test_identity_asks_the_compiler_cargo_runs(self):
        with tempfile.TemporaryDirectory() as directory:
            root, _ = checkout(Path(directory))
            path = Path(directory) / "bin"
            path.mkdir()
            compilers = {"RUSTC": Path(directory) / "rustc-env", "CARGO_BUILD_RUSTC": Path(directory) / "rustc-config",
                         "PATH": path / "rustc"}
            for name, compiler in compilers.items():
                compiler.write_text(f"#!/bin/sh\nprintf 'rustc 9.9.9 (from {name})\\n'\n")
                compiler.chmod(0o755)
            search = f"{path}{os.pathsep}{os.environ['PATH']}"
            # Cargo prefers RUSTC, then build.rustc, which CARGO_BUILD_RUSTC sets, then rustc on PATH.
            for names, chosen in [([], "PATH"), (["CARGO_BUILD_RUSTC"], "CARGO_BUILD_RUSTC"), (["RUSTC"], "RUSTC"),
                                  (["RUSTC", "CARGO_BUILD_RUSTC"], "RUSTC")]:
                environment = {"PATH": search, **{name: str(compilers[name]) for name in names}}
                with self.subTest(names=names), patch.object(compare, "ROOT", root), \
                     patch.dict(os.environ, environment, clear=True):
                    self.assertEqual(compare.build_identity()["rustc"], f"rustc 9.9.9 (from {chosen})\n")

    def test_a_build_records_every_binary_and_an_interrupted_one_leaves_no_record(self):
        identity = {**IDENTITY, "build_settings": {"RUSTFLAGS": "-g"}}
        for failing in [None, 3]:
            with self.subTest(failing=failing), tempfile.TemporaryDirectory() as directory:
                root, bins, out = Path(directory) / "repo", Path(directory) / "bins", Path(directory) / "out"
                out.mkdir()
                save_build(bins, BUILT, label="earlier")
                builds = []

                def cargo(cmd, **kwargs):
                    if len(builds) == failing:
                        raise subprocess.CalledProcessError(101, cmd)
                    example = cmd[cmd.index("--example") + 1]
                    features = cmd[cmd.index("--features") + 1] if "--features" in cmd else ""
                    builds.append((example, features))
                    binary = root / "target/release/examples" / example
                    binary.parent.mkdir(parents=True, exist_ok=True)
                    binary.write_bytes(f"{example} {features}".encode())

                stdout = io.StringIO()
                with patch.object(compare, "ROOT", root), patch.object(compare, "BINS", bins), \
                     patch.object(compare, "run", side_effect=cargo), contextlib.redirect_stdout(stdout):
                    if failing:
                        with self.assertRaises(subprocess.CalledProcessError):
                            compare.build(out, identity)
                    else:
                        record = compare.build(out, identity)
                if failing:
                    self.assertFalse((bins / "build.json").exists())
                    continue
                self.assertEqual(builds, [("compare", ""), ("compare", "simd"), ("compare", "allocation-stats"),
                                          ("compare", "simd,allocation-stats"), ("golden", ""), ("golden", "simd")])
                self.assertEqual(record, {**identity, "binary_sha256": {
                    name: hashlib.sha256((bins / name).read_bytes()).hexdigest() for name in BUILT}})
                self.assertEqual((bins / "rust-simd-alloc").read_bytes(), b"compare simd,allocation-stats")
                self.assertEqual(json.loads((bins / "build.json").read_text()), record)
                self.assertEqual(compare.load_build(bins, BUILT), record)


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
