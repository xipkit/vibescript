"""Check peak RSS unit conversion, stderr formatting, exit propagation, and compare.py integration."""

from __future__ import annotations

import contextlib
import io
import json
from pathlib import Path
import resource
import shlex
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import compare
import rss

RSS_SCRIPT = Path(__file__).resolve().with_name("rss.py")
MIB = 1024 * 1024
GIB = 1024 * MIB


def parse_compare_rss(stderr_text: str) -> int:
    """Parse stderr using the same rule as scripts/compare.py."""
    line = next(line for line in stderr_text.splitlines() if "maximum resident set size" in line.lower())
    return int(line.split()[0])


class UnitConversionTests(unittest.TestCase):
    def test_darwin_keeps_ru_maxrss_in_bytes(self):
        for raw in (0, 4096, 13_959_168):
            with self.subTest(raw=raw):
                self.assertEqual(rss.maxrss_to_bytes(raw, "darwin"), raw)

    def test_non_darwin_scales_kibibytes_to_bytes(self):
        for platform in ("linux", "freebsd14"):
            for raw in (0, 1, 16_384):
                with self.subTest(platform=platform, raw=raw):
                    self.assertEqual(rss.maxrss_to_bytes(raw, platform), raw * 1024)
        self.assertEqual(rss.maxrss_to_bytes(16_384, "linux"), rss.maxrss_to_bytes(16_384, "darwin") * 1024)

    def test_default_platform_follows_sys_platform(self):
        for platform, expected in (("darwin", 8192), ("linux", 8192 * 1024)):
            with self.subTest(platform=platform), patch.object(rss.sys, "platform", platform):
                self.assertEqual(rss.maxrss_to_bytes(8192), expected)

    def test_format_report_matches_compare_parser(self):
        for peak in (0, 1024, 30_851_072):
            with self.subTest(peak=peak):
                line = rss.format_report(peak)
                self.assertEqual(line, f"{peak} maximum resident set size bytes")
                self.assertIn("maximum resident set size", line.lower())
                self.assertEqual(parse_compare_rss(line + "\n"), peak)


class MainTests(unittest.TestCase):
    def test_main_converts_children_rusage_for_darwin_and_linux(self):
        for platform, raw_maxrss, expected_bytes in (
            ("darwin", 12_345_678, 12_345_678),
            ("linux", 12_345, 12_345 * 1024),
        ):
            stderr = io.StringIO()
            with self.subTest(platform=platform), \
                 patch.object(rss.sys, "platform", platform), \
                 patch.object(rss.subprocess, "run", return_value=SimpleNamespace(returncode=0)) as run, \
                 patch.object(rss.resource, "getrusage", return_value=SimpleNamespace(ru_maxrss=raw_maxrss)) as getrusage:
                status = rss.main(["child", "--flag"], stderr=stderr)
            self.assertEqual(status, 0)
            run.assert_called_once_with(["child", "--flag"])
            getrusage.assert_called_once_with(resource.RUSAGE_CHILDREN)
            self.assertEqual(stderr.getvalue(), f"{expected_bytes} maximum resident set size bytes\n")
            self.assertEqual(parse_compare_rss(stderr.getvalue()), expected_bytes)

    def test_main_propagates_child_exit_status_and_still_reports_rss(self):
        for exit_code in (0, 1, 7, 137):
            stderr = io.StringIO()
            with self.subTest(exit_code=exit_code), \
                 patch.object(rss.sys, "platform", "linux"), \
                 patch.object(rss.subprocess, "run", return_value=SimpleNamespace(returncode=exit_code)), \
                 patch.object(rss.resource, "getrusage", return_value=SimpleNamespace(ru_maxrss=2048)):
                status = rss.main(["child"], stderr=stderr)
            self.assertEqual(status, exit_code)
            self.assertEqual(stderr.getvalue(), f"{2048 * 1024} maximum resident set size bytes\n")

    def test_main_defaults_to_sys_argv_and_sys_stderr(self):
        stderr = io.StringIO()
        with patch.object(rss.sys, "argv", ["rss.py", "echo", "hi"]), \
             patch.object(rss.sys, "platform", "darwin"), \
             patch.object(rss.subprocess, "run", return_value=SimpleNamespace(returncode=3)) as run, \
             patch.object(rss.resource, "getrusage", return_value=SimpleNamespace(ru_maxrss=65_536)), \
             contextlib.redirect_stderr(stderr):
            status = rss.main()
        self.assertEqual(status, 3)
        run.assert_called_once_with(["echo", "hi"])
        self.assertEqual(stderr.getvalue(), "65536 maximum resident set size bytes\n")


class SubprocessTests(unittest.TestCase):
    def run_rss(self, *child_command: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(RSS_SCRIPT), *child_command],
            capture_output=True,
            text=True,
        )

    def test_subprocess_forwards_arguments_streams_and_exit_status(self):
        child_code = (
            "import sys; "
            "print(' '.join(sys.argv[2:])); "
            "print('child diagnostic', file=sys.stderr); "
            "sys.exit(int(sys.argv[1]))"
        )
        for exit_code in (0, 7, 42):
            with self.subTest(exit_code=exit_code):
                result = self.run_rss(sys.executable, "-c", child_code, str(exit_code), "alpha", "beta")
                self.assertEqual(result.returncode, exit_code)
                self.assertEqual(result.stdout, "alpha beta\n")
                self.assertIn("child diagnostic\n", result.stderr)
                peak = parse_compare_rss(result.stderr)
                self.assertGreaterEqual(peak, MIB)
                self.assertLess(peak, GIB)

    def test_subprocess_reports_real_peak_rss_in_bytes_not_kibibytes(self):
        minimal = self.run_rss(sys.executable, "-c", "pass")
        self.assertEqual(minimal.returncode, 0, minimal.stderr)
        minimal_peak = parse_compare_rss(minimal.stderr)

        allocate = (
            "buf = bytearray(16 * 1024 * 1024); "
            "buf[::4096] = b'\\x01' * (len(buf) // 4096)"
        )
        allocated = self.run_rss(sys.executable, "-c", allocate)
        self.assertEqual(allocated.returncode, 0, allocated.stderr)
        allocated_peak = parse_compare_rss(allocated.stderr)

        # A missing or extra 1024x conversion shifts both values and the 16 MiB delta by three orders of magnitude.
        self.assertGreaterEqual(minimal_peak, MIB)
        self.assertLess(minimal_peak, GIB)
        delta = allocated_peak - minimal_peak
        self.assertGreaterEqual(delta, 8 * MIB, f"minimal={minimal_peak}, allocated={allocated_peak}")
        self.assertLess(delta, 512 * MIB, f"minimal={minimal_peak}, allocated={allocated_peak}")

    def _run_compare_measure(self, out: Path, bins: Path, child_exit: int) -> dict:
        stub = bins / "rust-portable"
        stub.write_text(f"#!/bin/sh\nexec {shlex.quote(sys.executable)} -c 'import sys; sys.exit({child_exit})'\n")
        stub.chmod(0o755)

        cases = [{"name": "rss_case", "expected": None}]
        selection = {"suite": "core", "patterns": [], "case_count": 1, "suite_case_count": 1, "partial": False}

        def invoke(variant, fixtures, iterations, mode, path, *, padding_bytes=None):
            return [{
                "name": "rss_case", "digest": "digest", "ns_per_call": 100,
                "alloc_bytes": 0, "allocations": 0, "steps": 1,
                "tracked_peak_bytes": 0, "tracked_retained_bytes": 0,
            }]

        stdout, stderr = io.StringIO(), io.StringIO()
        with patch.object(compare, "VARIANTS", ["rust-portable"]), \
             patch.object(compare, "BINS", bins), \
             patch.object(compare, "invoke", side_effect=invoke), \
             contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            compare.measure(out, 1, 1, {"rss_case": "digest"}, cases, selection)
        return json.loads((out / "summary.json").read_text())

    def test_compare_measure_parses_real_rss_script_output(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory) / "out"
            bins = Path(directory) / "bins"
            out.mkdir()
            bins.mkdir()
            summary = self._run_compare_measure(out, bins, child_exit=0)
            rss_file = out / "rss-rust-portable-0.txt"
            parsed = parse_compare_rss(rss_file.read_text())
        self.assertEqual(summary["peak_rss_bytes"]["rust-portable"]["rss_case"], parsed)
        self.assertEqual(summary["cases"]["rss_case"]["rust-portable"]["peak_rss_bytes"], parsed)
        self.assertGreaterEqual(parsed, MIB)
        self.assertLess(parsed, GIB)

    def test_compare_measure_fails_when_child_exits_nonzero(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory) / "out"
            bins = Path(directory) / "bins"
            out.mkdir()
            bins.mkdir()
            with self.assertRaises(subprocess.CalledProcessError) as raised:
                self._run_compare_measure(out, bins, child_exit=17)
        self.assertEqual(raised.exception.returncode, 17)


if __name__ == "__main__":
    unittest.main()
