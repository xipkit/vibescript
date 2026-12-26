"""Exercise argument and pilot checks with a fake compare executable."""
from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

MEASURE = Path(__file__).resolve().with_name("measure.py")
FAST = {"name": "fast", "digest": "same", "ns_per_call": 300_000}
SLOW = {"name": "slow", "digest": "same", "ns_per_call": 2_000_000}
COMPARE = """#!/bin/sh
set -eu
case "$3:$2" in
    validate:0) cat validate.jsonl ;;
    timing:2) cat pilot.jsonl ;;
    timing:0) cp "$1" timed.json; cat timing.jsonl ;;
    *) exit 1 ;;
esac
"""


class TestMeasure(unittest.TestCase):
    """Check argument validation and which batches reach the timed round."""

    def measure(
        self, *pilot: dict, rounds: int = 1, existing_samples: str | None = None
    ) -> subprocess.CompletedProcess[str]:
        """Run the CLI with the supplied pilot rows and round count."""
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        compare = self.root / "compare"
        compare.write_text(COMPARE)
        compare.chmod(0o755)
        cases = [{"name": "fast"}, {"name": "slow"}]
        (self.root / "cases.json").write_text(json.dumps(cases))
        validation = [dict(case, digest="same") for case in cases]
        timing = [dict(row, ns_per_call=100, compile_ns=50) for row in validation]
        for mode, rows in (("validate", validation), ("pilot", pilot), ("timing", timing)):
            (self.root / f"{mode}.jsonl").write_text("".join(json.dumps(row) + "\n" for row in rows))
        if existing_samples is not None:
            (self.root / "samples.json").write_text(existing_samples)
        return subprocess.run(
            [sys.executable, MEASURE, "./compare", "./compare", "cases", "--rounds", str(rounds), "--ms", "1"],
            cwd=self.root, capture_output=True, text=True, check=False,
        )

    def assert_rejected(self, message: str, *pilot: dict) -> None:
        """Check that a bad pilot stops the run before either binary is timed."""
        run = self.measure(*pilot)
        self.assertNotEqual(run.returncode, 0)
        self.assertIn(message, run.stderr)
        self.assertFalse((self.root / "timed.json").exists())
        self.assertFalse((self.root / "samples.json").exists())

    def test_swapped_pilot_rows(self) -> None:
        """Reject swapped rows even when the two cases return the same result."""
        self.assert_rejected("pilot expected fast, got slow", SLOW, FAST)

    def test_changed_pilot_digest(self) -> None:
        """Reject a result change even when every name is in order."""
        self.assert_rejected("pilot output changed for slow", FAST, dict(SLOW, digest="changed"))

    def test_valid_pilot_sizes_each_case(self) -> None:
        """Round counts up to cover the target, with at least one call per case."""
        run = self.measure(FAST, SLOW)
        self.assertEqual(run.returncode, 0, run.stderr)
        batch = json.loads((self.root / "timed.json").read_text())
        self.assertEqual(batch, [{"name": "fast", "iterations": 4}, {"name": "slow", "iterations": 1}])

    def test_nonpositive_rounds_keeps_existing_samples(self) -> None:
        """Reject zero or negative round counts before running binaries or overwriting output."""
        existing = json.dumps({"existing": [[[1.0, 2.0]], [[3.0, 4.0]]]}, indent=2) + "\n"
        for rounds in (0, -1):
            with self.subTest(rounds=rounds):
                run = self.measure(FAST, SLOW, rounds=rounds, existing_samples=existing)
                self.assertEqual(run.returncode, 2)
                self.assertIn("rounds must be positive", run.stderr)
                self.assertEqual((self.root / "samples.json").read_text(), existing)
                self.assertFalse((self.root / "batch.json").exists())
                self.assertFalse((self.root / "timed.json").exists())


if __name__ == "__main__":
    unittest.main()
