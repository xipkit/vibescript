"""Check footprint driver error reporting and unmeasured launch preparation."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


def write_script(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"#!{sys.executable}\n{body}")
    path.chmod(0o755)


def setup_fake_repo(root: Path, footprint_body: str) -> dict[str, str]:
    (root / "scripts").mkdir(parents=True, exist_ok=True)
    shutil.copyfile(Path(__file__).with_name("footprint.py"), root / "scripts/footprint.py")
    write_script(root / "scripts/cargo", "")
    tools = root / "tools-bin"
    write_script(tools / "rustc", "import sys\nprint('/sysroot' if '--print' in sys.argv else 'test compiler')\n")
    write_script(tools / "cargo", "print('test cargo')\n")
    write_script(tools / "git", "import sys\nprint('0' * 40 if 'rev-parse' in sys.argv else '')\n")
    write_script(tools / "strip", "")
    write_script(root / "target/release/examples/footprint", footprint_body)
    vibes = root / "target/release/vibes"
    vibes.parent.mkdir(parents=True, exist_ok=True)
    vibes.write_bytes(b"vibes-binary")
    return {
        **os.environ,
        "RUSTC": str(tools / "rustc"),
        "PATH": f"{tools}{os.pathsep}{os.environ.get('PATH', '')}",
    }


SPIKE_FOOTPRINT_BODY = """
import json
import os
from pathlib import Path
import sys

log_path = Path(os.environ["FOOTPRINT_LOG"])
seen_dir = Path(os.environ["FOOTPRINT_SEEN"])
seen_dir.mkdir(parents=True, exist_ok=True)

exe = Path(sys.argv[0]).resolve()
stat = exe.stat()
marker = seen_dir / f"{stat.st_dev}-{stat.st_ino}"
first_launch = not marker.exists()
marker.write_text("seen\\n")

with log_path.open("a") as log:
    log.write(json.dumps({
        "exe": str(exe),
        "args": sys.argv[1:],
        "pid": os.getpid(),
        "first_launch": first_launch,
    }) + "\\n")

elapsed = 5_000_000 if first_launch else 400_000
print(json.dumps({
    "stage": "compiled_1",
    "allocations": 100,
    "allocated_bytes": 1000,
    "live_bytes": 500,
    "peak_live_bytes": 800,
    "rss_bytes": 4096,
    "elapsed_ns": elapsed,
}))
print(json.dumps({
    "calls": 1000,
    "steps": 10,
    "tracked_peak_bytes": 20,
    "tracked_retained_bytes_sum": 30,
    "source_bytes": 40,
    "programs_digest": "0123456789abcdef",
}))
""".lstrip()


def workload_body(programs_digest: str | None) -> str:
    """A fake footprint binary whose workload reports the given programs digest."""
    workload = {"calls": 1000, "steps": 10, "tracked_peak_bytes": 20, "tracked_retained_bytes_sum": 30, "source_bytes": 40}
    if programs_digest is not None:
        workload["programs_digest"] = programs_digest
    stage = {"stage": "compiled_1", "allocations": 100, "allocated_bytes": 1000, "live_bytes": 500,
             "peak_live_bytes": 800, "rss_bytes": 4096, "elapsed_ns": 400_000}
    return f"import json\nprint(json.dumps({stage!r}))\nprint(json.dumps({workload!r}))\n"


class FootprintDriverTests(unittest.TestCase):
    def test_budget_failure_reports_both_captured_streams(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            env = setup_fake_repo(
                root,
                "import sys\n"
                "print('{\"stage\":\"engine_new\",\"allocations\":42}')\n"
                "if '--check' in sys.argv:\n"
                "    print('panicked: Engine::new allocation count', file=sys.stderr)\n"
                "    sys.exit(101)\n",
            )
            result = subprocess.run(
                [sys.executable, "scripts/footprint.py", "--out", "report", "--rounds", "1", "--check"],
                cwd=root,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn('{"stage":"engine_new","allocations":42}', result.stderr)
            self.assertIn("panicked: Engine::new allocation count", result.stderr)
            self.assertIn("exit status 101", result.stderr)

    def test_standalone_run_prepares_binary_before_measured_rounds(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log_path = root / "invocations.jsonl"
            env = {
                **setup_fake_repo(root, SPIKE_FOOTPRINT_BODY),
                "FOOTPRINT_LOG": str(log_path),
                "FOOTPRINT_SEEN": str(root / "seen"),
            }
            result = subprocess.run(
                [sys.executable, "scripts/footprint.py", "--out", "solo", "--rounds", "2"],
                cwd=root,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            records = [json.loads(line) for line in log_path.read_text().splitlines()]
            self.assertEqual(len(records), 6)
            self.assertEqual(len({record["pid"] for record in records}), 6)
            for offset, variant in [(0, "timing"), (3, "allocations")]:
                batch = records[offset:offset + 3]
                expected_exe = str((root / "solo" / variant).resolve())
                self.assertEqual([record["exe"] for record in batch], [expected_exe] * 3)
                self.assertEqual([record["first_launch"] for record in batch], [True, False, False])
            summary = json.loads((root / "solo/summary.json").read_text())
            self.assertEqual(summary["stages"]["compiled_1"]["elapsed_samples_ns"], [400_000, 400_000])
            for index in range(2):
                rows = [json.loads(line) for line in (root / f"solo/timing-{index:02}.jsonl").read_text().splitlines()]
                self.assertEqual(rows[0]["elapsed_ns"], 400_000)

    def test_paired_run_prepares_both_binaries_and_removes_first_launch_spike(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log_path = root / "invocations.jsonl"
            env = {
                **setup_fake_repo(root, SPIKE_FOOTPRINT_BODY),
                "FOOTPRINT_LOG": str(log_path),
                "FOOTPRINT_SEEN": str(root / "seen"),
            }
            base_run = subprocess.run(
                [sys.executable, "scripts/footprint.py", "--out", "base", "--rounds", "2"],
                cwd=root,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(base_run.returncode, 0, base_run.stdout + base_run.stderr)
            log_path.unlink()

            paired_run = subprocess.run(
                [sys.executable, "scripts/footprint.py", "--out", "paired", "--baseline", "base", "--rounds", "4", "--check"],
                cwd=root,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(paired_run.returncode, 0, paired_run.stdout + paired_run.stderr)
            records = [json.loads(line) for line in log_path.read_text().splitlines()]
            self.assertEqual(len(records), 20)
            self.assertEqual(len({record["pid"] for record in records}), 20)
            for offset, variant in [(0, "timing"), (10, "allocations")]:
                batch = records[offset:offset + 10]
                b = str((root / "base" / variant).resolve())
                c = str((root / "paired" / variant).resolve())
                # Preparation runs [baseline, candidate] so block 0 begins after
                # candidate, matching the transition into every subsequent block.
                self.assertEqual(
                    [record["exe"] for record in batch],
                    [b, c, c, b, b, c, c, b, b, c],
                )
                self.assertEqual(
                    [record["first_launch"] for record in batch],
                    [False, True] + [False] * 8,
                )
                expected_args = (
                    [[], [], ["--check"], [], [], ["--check"], ["--check"], [], [], ["--check"]]
                    if variant == "allocations"
                    else [[]] * 10
                )
                self.assertEqual([record["args"] for record in batch], expected_args)

            cand_summary = json.loads((root / "paired/summary.json").read_text())
            base_summary = json.loads((root / "paired/baseline/summary.json").read_text())
            for summary in (cand_summary, base_summary):
                self.assertEqual(summary["stages"]["compiled_1"]["elapsed_samples_ns"], [400_000] * 4)
                self.assertEqual(summary["stages"]["compiled_1"]["elapsed_block_samples_ns"], [400_000.0, 400_000.0])

            # Copy baseline onto brand-new inodes that have never run before and
            # verify preparation also clears a freshly copied baseline binary.
            shutil.copytree(root / "base", root / "base-fresh")
            log_path.unlink()
            fresh_base_run = subprocess.run(
                [sys.executable, "scripts/footprint.py", "--out", "paired-fresh-base", "--baseline", "base-fresh", "--rounds", "4"],
                cwd=root,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(fresh_base_run.returncode, 0, fresh_base_run.stdout + fresh_base_run.stderr)
            records = [json.loads(line) for line in log_path.read_text().splitlines()]
            self.assertEqual([record["first_launch"] for record in records[:10]], [True, True] + [False] * 8)
            for path in (root / "paired-fresh-base/summary.json", root / "paired-fresh-base/baseline/summary.json"):
                summary = json.loads(path.read_text())
                self.assertEqual(summary["stages"]["compiled_1"]["elapsed_samples_ns"], [400_000] * 4)
                self.assertEqual(summary["stages"]["compiled_1"]["elapsed_block_samples_ns"], [400_000.0, 400_000.0])

            resum = subprocess.run(
                [sys.executable, "scripts/footprint.py", "--summarize", "paired"],
                cwd=root,
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(resum.returncode, 0, resum.stdout + resum.stderr)
            self.assertEqual(json.loads((root / "paired/summary.json").read_text()), cand_summary)
            self.assertEqual(json.loads((root / "paired/baseline/summary.json").read_text()), base_summary)

    def test_paired_run_rejects_a_baseline_with_different_programs(self):
        # An edited fixture of the same length keeps the call count and source
        # bytes, so only the programs digest tells the revisions apart. A
        # baseline from before the digest was recorded can't show it matches.
        for baseline_digest in ["fedcba9876543210", None]:
            with self.subTest(baseline_digest=baseline_digest), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                env = setup_fake_repo(root, workload_body(baseline_digest))
                base_run = subprocess.run(
                    [sys.executable, "scripts/footprint.py", "--out", "base", "--rounds", "2"],
                    cwd=root,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(base_run.returncode, 0, base_run.stdout + base_run.stderr)
                write_script(root / "target/release/examples/footprint", workload_body("0123456789abcdef"))

                paired_run = subprocess.run(
                    [sys.executable, "scripts/footprint.py", "--out", "paired", "--baseline", "base", "--rounds", "2"],
                    cwd=root,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(paired_run.returncode, 0, paired_run.stdout + paired_run.stderr)
                self.assertIn(
                    f"baseline workload programs_digest {baseline_digest!r} differs from '0123456789abcdef'",
                    paired_run.stderr,
                )


if __name__ == "__main__":
    unittest.main()
