"""Regression tests for listing and recording golden cases and checking counter parity."""

from __future__ import annotations

import contextlib
import io
import runpy
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

import golden

Observation = dict[str, str | int]


class ListingTests(unittest.TestCase):
    """Exercise the listing CLI without a build or recorded observations."""

    def setUp(self) -> None:
        """Track which case generators the listing loads."""
        self.generated = Mock(return_value=[{"id": "a"}, {"id": "b"}])
        self.empty = Mock(return_value=[])
        self.corpora = {
            "fixture": golden.Corpus("fixture", "engine", self.generated, "generated cases"),
            "empty": golden.Corpus("empty", "cli", self.empty, "other cases"),
        }

    def _list(self, *args: str) -> list[list[str]]:
        """Capture columns independently of their padding."""
        output = io.StringIO()
        with (patch.object(golden, "CORPORA", self.corpora),
              patch.object(golden, "build", side_effect=AssertionError("built binaries")),
              patch.object(golden, "check_corpus", side_effect=AssertionError("ran cases")),
              contextlib.redirect_stdout(output)):
            self.assertEqual(golden.main(list(args)), 0)
        return [line.split() for line in output.getvalue().splitlines()]

    def test_list_skips_case_generation(self) -> None:
        """A plain listing only needs the corpus descriptions."""
        self.assertEqual(self._list("--list"), [
            ["fixture", "generated", "cases"],
            ["empty", "other", "cases"],
        ])
        self.generated.assert_not_called()
        self.empty.assert_not_called()

    def test_counts_all_corpora(self) -> None:
        """The default listing includes even a corpus with no cases."""
        self.assertEqual(self._list("--counts"), [
            ["Corpus", "Cases", "Sources"],
            ["fixture", "2", "generated", "cases"],
            ["empty", "0", "other", "cases"],
        ])

    def test_counts_selected_corpus_from_definition(self) -> None:
        """Only the selected generator supplies the count next to its source."""
        self.assertEqual(self._list("--list", "--counts", "--corpus", "fixture"), [
            ["Corpus", "Cases", "Sources"],
            ["fixture", "2", "generated", "cases"],
        ])
        self.empty.assert_not_called()

    def test_counts_selected_ids(self) -> None:
        """The count for a partial run includes each selected case once."""
        with tempfile.TemporaryDirectory() as directory:
            selection = Path(directory) / "selection.json"
            selection.write_text('{"fixture": ["b", "b"]}')
            self.assertEqual(self._list("--counts", "--cases", str(selection)), [
                ["Corpus", "Cases", "Sources"],
                ["fixture", "1", "generated", "cases"],
            ])


class CounterParityTests(unittest.TestCase):
    """Exercise the counter comparison command with isolated observation files."""

    stable: Observation = {
        "corpus": "fixture", "id": "stable", "phase": "ok",
        "steps": 1, "peak": 2, "retained": 3,
    }

    def _compare(self, first: list[Observation], second: list[Observation]) -> str:
        """Run the extensionless script against a temporary corpus and capture stdout."""
        script = Path(__file__).resolve().with_name("check-golden-counters")
        output = io.StringIO()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            corpus = SimpleNamespace(name="fixture", golden=root / "cases.jsonl",
                                     counters=root / "counters.jsonl.gz")
            golden.write_jsonl(corpus.golden, [{"id": "outcome-varies", "varies": "ok"}])
            golden.write_jsonl(corpus.counters, [["counters-vary"]])

            first_path, second_path = root / "simd.jsonl", root / "portable.jsonl"
            golden.write_jsonl(first_path, first)
            golden.write_jsonl(second_path, second)
            argv = [str(script), str(first_path), str(second_path)]
            with (patch.object(golden, "CORPORA", {corpus.name: corpus}),
                  patch.object(sys, "argv", argv), contextlib.redirect_stdout(output)):
                runpy.run_path(str(script), run_name="__main__")
        return output.getvalue()

    def test_counter_mismatch(self) -> None:
        """A difference in any one accounting field identifies the failing case."""
        for field, changed in [("steps", [4, 2, 3]), ("peak", [1, 4, 3]), ("retained", [1, 2, 4])]:
            with self.subTest(field=field):
                with self.assertRaises(SystemExit) as error:
                    self._compare([self.stable], [{**self.stable, field: 4}])
                self.assertEqual(error.exception.code, f"fixture/stable: accounting differs: [1, 2, 3] != {changed}")

    def test_id_mismatch(self) -> None:
        """Matching counters cannot hide different case IDs on the same line."""
        with self.assertRaises(SystemExit) as error:
            self._compare([self.stable], [{**self.stable, "id": "different"}])
        self.assertEqual(error.exception.code,
                         "Case ids differ at line 1: ('fixture', 'stable') != ('fixture', 'different')")

    def test_truncated_input(self) -> None:
        """An extra observation on either side rejects a matching prefix."""
        complete = [self.stable, {**self.stable, "id": "extra"}]
        truncated = [self.stable]
        for first, second in [(complete, truncated), (truncated, complete)]:
            with self.subTest(first_length=len(first)):
                with self.assertRaises(SystemExit) as error:
                    self._compare(first, second)
                self.assertEqual(error.exception.code, "Observation counts differ at line 2")

    def test_zero_stable_cases(self) -> None:
        """Matching compile-only observations do not count as compared counters."""
        compiled: Observation = {"corpus": "fixture", "id": "compile-only", "phase": "compiled"}
        with self.assertRaises(SystemExit) as error:
            self._compare([compiled], [compiled])
        self.assertEqual(error.exception.code, "No stable accounting counters were compared")

    def test_recorded_varying_cases_are_skipped(self) -> None:
        """Both forms of variability are skipped and the stable case is compared."""
        varying = [{**self.stable, "id": case_id} for case_id in ("outcome-varies", "counters-vary")]
        changed = [{**row, "steps": 4} for row in varying]
        first = [*varying, self.stable]

        self.assertEqual(self._compare(first, [*changed, self.stable]),
                         "SIMD and portable accounting counters match for 1 cases\n")
        with self.assertRaises(SystemExit) as error:
            self._compare(first, [*changed, {**self.stable, "steps": 4}])
        self.assertEqual(error.exception.code, "fixture/stable: accounting differs: [1, 2, 3] != [4, 2, 3]")


class RecordingTests(unittest.TestCase):
    def test_compile_failures_are_never_quota_drift(self):
        quota = {"error": {"phase": "call", "kind": "Steps"}}
        compile_error = {"error": {"phase": "compile", "kind": "Type"}}
        for expected, got in [(quota, compile_error), (compile_error, quota)]:
            differences = []
            golden.compare_case({"id": "case", "_quota": True}, expected, got, None, None,
                                lambda *entry: differences.append(entry))
            self.assertEqual(differences[0][0], "observable differences")
        differences = []
        golden.compare_case({"id": "case", "_quota": True}, quota, {"ok": ["int", "1"]}, None, None,
                            lambda *entry: differences.append(entry))
        self.assertEqual(differences[0][0], "quota outcomes that followed accounting drift")

    def test_selected_recording_preserves_other_observations_and_counters(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            corpus = SimpleNamespace(inline=False, golden=root / "cases.jsonl", counters=root / "counters.jsonl.gz")
            golden.write_jsonl(corpus.golden, [{"id": "a", "ok": ["nil"]}, {"id": "b", "ok": ["int", "1"]}])
            golden.write_jsonl(corpus.counters, [["a", 1, 2, 3], ["b", 4, 5, 6]])
            golden.record_corpus(corpus, ["a"], {"a": {"compiled": True}}, {}, {}, None, preserve=True)
            self.assertEqual(golden.read_jsonl(corpus.golden), [{"id": "a", "compiled": True}, {"id": "b", "ok": ["int", "1"]}])
            self.assertEqual(golden.read_jsonl(corpus.counters), [["b", 4, 5, 6]])

    def test_selected_lsp_recording_keeps_unselected_reply_contents(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            corpus = SimpleNamespace(inline=False, golden=root / "cases.jsonl", counters=root / "counters.jsonl.gz")
            golden.write_jsonl(corpus.golden, [{"id": "a", "replies": [0]}, {"id": "b", "replies": [1]}])
            table = golden.Replies([{"reply": "old"}, {"reply": "keep"}])
            replacement = table.add("new")
            with patch.object(golden, "GOLDEN", root):
                golden.record_corpus(corpus, ["a"], {"a": {"replies": [replacement]}}, {}, {}, table, preserve=True)
            records = golden.read_jsonl(corpus.golden)
            replies = golden.read_jsonl(root / "lsp.replies.jsonl.gz")
            self.assertEqual([[replies[index]["reply"] for index in row["replies"]] for row in records], [["new"], ["keep"]])


if __name__ == "__main__":
    unittest.main()
