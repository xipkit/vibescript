"""Regression checks for the xipkit bench catalog, validation and comparison."""

import copy
import io
import json
import math
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import xipkit_bench as bench


class CatalogTests(unittest.TestCase):
    def test_suite(self):
        cases = bench.load()
        self.assertEqual(len(cases), 300)
        self.assertEqual(sum(k.startswith("program/") for k in cases), 279)
        self.assertGreaterEqual(sum(m["size"] == "large" for _, m in cases.values()), 3)
        for tag in ("accounting", "money", "rounding", "ledger", "records", "reports",
                    "json", "loops", "numerics", "strings", "regex", "classes", "host",
                    "collections", "closures", "recursion", "time", "errors", "modules"):
            self.assertGreaterEqual(sum(tag in m["tags"] for _, m in cases.values()), 3, tag)
        answers = json.loads((bench.SUITE / "answers.json").read_text())
        self.assertEqual(set(answers), set(cases))
        self.assertNotIn(None, answers.values())

    def test_stages_and_integrated_programs(self):
        cases = bench.load()
        for domain, first in [("atlas", "elevation"), ("retail", "demand"), ("mixer", "synthesis")]:
            name = "model/" + domain
            case, meta = cases[name]
            self.assertEqual(meta["size"], "really-large")
            self.assertTrue(9500 <= meta["lines"] <= 10500)
            self.assertEqual(case["source"].count("module "), 5)
            self.assertEqual(case["source"].count("class "), 5)
            stages = [m for key, (_, m) in cases.items() if key.startswith(name + "_")]
            self.assertEqual(len(stages), 5)
            for stage in stages:
                self.assertEqual(stage["size"], "middle")
                self.assertTrue(1000 <= stage["lines"] <= 3000)
            isolated = cases[name + "_" + first][0]
            self.assertEqual(case["args"], isolated["args"])
            expected = isolated["expected"]
            self.assertEqual(case["expected"][:len(expected)], expected)

    def test_generator_rejects_dead_and_miswired_streams(self):
        models = bench.xipkit_models
        ops = models.operators("atlas")
        with self.assertRaisesRegex(ValueError, "unused"):
            models.stage("Test output]\nunused x abs\noutput x delta", ops)
        first = models.stage("First y]\ny x delta", ops)
        second = models.stage("Second z]\nz missing abs", ops)
        with self.assertRaisesRegex(ValueError, "mismatched"):
            models.assemble([first, second])

    def test_reference_results(self):
        answers = json.loads((bench.SUITE / "answers.json").read_text())
        raw = bench.xipkit_inputs.document()
        self.assertGreater(len(raw.encode()), 256 * 1024)
        items = json.loads(raw)
        self.assertEqual(answers["program/feed_stock"], sum(sum(p["stock"]) for p in items))
        self.assertEqual(answers["program/feed_price"],
                         sum(p["price"] * (100 - p.get("discount", 0)) // 100 for p in items))
        self.assertEqual(answers["program/binomial"], math.comb(5000, 2500) % 1000000007)
        self.assertEqual(answers["program/euclid"], sum(math.gcd(65535, i) for i in range(1, 5001)))
        self.assertEqual(answers["program/currency_error"],
                         sum(1 if i % 3 == 0 else i for i in range(1, 5601)))
        self.assertEqual(answers["program/paths"], math.comb(16, 8))

    def test_size_excludes_comments_and_blank_lines(self):
        self.assertEqual(bench.size("x\n" * 19 + "  # note\n\n"), "small")
        self.assertEqual(bench.size("x\n" * 20), "medium")
        self.assertEqual(bench.size("x\n" * 349 + "\n"), "medium")
        self.assertEqual(bench.size("x\n" * 350), "large")

    def test_wrong_answer_including_bool_as_int(self):
        with self.assertRaisesRegex(ValueError, "probe"):
            bench.check(dict(name="probe", expected=[1]), dict(result_json="[true]"))

    def test_missing_row_stops_run(self):
        with patch.object(Path, "write_text"), patch.object(bench.subprocess, "run") as run:
            run.return_value.stdout = '{"name":"a"}\n'
            with self.assertRaisesRegex(ValueError, "failed at b"):
                bench.invoke("compare", Path("unused"), [dict(name="a"), dict(name="b")], "validate")

    def test_local_time_is_independent_of_callers_zone(self):
        with patch.dict(bench.os.environ, TZ="UTC"), patch.object(Path, "write_text"), \
                patch.object(bench.subprocess, "run") as run:
            run.return_value.stdout = '{"name":"clock"}\n'
            bench.invoke("compare", Path("unused"), [dict(name="clock")], "timing")
            self.assertEqual(run.call_args.kwargs["env"]["TZ"], "America/Detroit")
            self.assertEqual(bench.os.environ["TZ"], "UTC")

    def test_compile_samples_exclude_pilot_and_validation(self):
        case = dict(name="probe", expected=42)
        validation = [dict(name="probe", result_json="42", digest="good")]
        samples = [[dict(name="probe", digest="good", ns_per_call=100, compile_ns=t)]
                   for t in (999, 36, 20, 25)]
        args = SimpleNamespace(validate=False, rounds=3, target_ms=1)
        with patch.object(bench, "invoke", side_effect=[validation, *samples]), \
                patch.object(bench.sys, "stderr", io.StringIO()):
            result = bench.measure({"probe": (case, {})}, None, None, args)["probe"]
        self.assertEqual(result["compile_samples_ns"], [36, 20, 25])
        self.assertEqual(result["compile_median_ns"], 25)
        self.assertEqual(result["median_ns"], 100)

    def test_changed_timed_digest_stops_run(self):
        case = dict(name="probe", expected=42)
        validation = [dict(name="probe", result_json="42", digest="good")]
        pilot = [dict(name="probe", digest="good", ns_per_call=50)]
        timed = [dict(name="probe", digest="wrong")]
        args = SimpleNamespace(validate=False, rounds=3, target_ms=1)
        with patch.object(bench, "invoke", side_effect=[validation, pilot, timed]), \
                patch.object(bench.sys, "stderr", io.StringIO()):
            with self.assertRaisesRegex(ValueError, "output changed"):
                bench.measure({"probe": (case, {})}, None, None, args)


class ComparisonTests(unittest.TestCase):
    def setUp(self):
        row = dict(sha256="source", digest="output", tracked_peak_bytes=512,
                   **bench.summarize([99, 100, 101]))
        self.before = dict(programs=dict(example=row))
        self.after = copy.deepcopy(self.before)

    def test_direction_noise_and_memory(self):
        row = self.after["programs"]["example"]
        row.update(bench.summarize([96, 98, 102]))
        row["tracked_peak_bytes"] = 640
        delta = bench.compare(self.before, self.after)["example"]
        self.assertEqual(delta["time_pct"], -2)
        self.assertTrue(delta["within_noise"])
        self.assertEqual(delta["peak_bytes_delta"], 128)
        row.update(bench.summarize([120, 121, 122]))
        self.assertFalse(bench.compare(self.before, self.after)["example"]["within_noise"])

    def test_compile_time_is_separate(self):
        self.before["programs"]["example"]["compile_median_ns"] = 200
        self.after["programs"]["example"]["compile_median_ns"] = 150
        change = bench.compare(self.before, self.after)["example"]
        self.assertEqual(change["time_pct"], 0)
        self.assertEqual(change["compile_pct"], -25)

    def test_incompatible_runs(self):
        for field in ("sha256", "digest"):
            after = copy.deepcopy(self.after)
            after["programs"]["example"][field] = "changed"
            with self.assertRaisesRegex(ValueError, "workload or output"):
                bench.compare(self.before, after)
        with self.assertRaisesRegex(ValueError, "selections"):
            bench.compare(self.before, dict(programs={}))
