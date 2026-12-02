"""Tests for summarize.py's grouping by case and kind of layout, and its paired changes."""
import contextlib
import gzip
import io
import json
import pathlib
import sys
import tempfile
import unittest
from unittest.mock import patch

import summarize

EVIDENCE = pathlib.Path(__file__).resolve().with_name('evidence.json.gz')


def row(case, kind, layout, label, ns):
    return {'case': case, 'kind': kind, 'layout': layout, 'label': label, 'ns': ns}


class SummarizeTests(unittest.TestCase):
    def test_cases_and_kinds_of_layout_are_summarized_apart(self):
        # Pad 16 and seed 16 are different layouts.
        rows = [row('a', 'pad', layout, label, ns) for layout in (0, 16)
                for label, ns in (('base', 100.0), ('cand', 110.0))]
        rows += [row('a', 'seed', layout, label, ns) for layout in (16, 32)
                 for label, ns in (('base', 200.0), ('cand', 180.0))]
        rows += [row('b', 'pad', 0, label, ns) for label, ns in (('base', 50.0), ('cand', 50.0))]
        summary = summarize.summarize(rows)
        self.assertEqual(list(summary), ['a (pad)', 'a (seed)', 'b (pad)'])
        self.assertEqual([summary[key]['layouts'] for key in summary], [2, 2, 1])
        self.assertEqual(summary['a (pad)']['variants']['base']['median'], 100.0)
        self.assertAlmostEqual(summary['a (pad)']['variants']['cand']['paired']['median'], 0.10)
        self.assertEqual(summary['a (seed)']['variants']['base']['median'], 200.0)
        self.assertAlmostEqual(summary['a (seed)']['variants']['cand']['paired']['median'], -0.10)
        self.assertEqual(summary['b (pad)']['variants']['cand']['paired']['median'], 0.0)
        # A layout where the times are equal is not slower.
        self.assertEqual(summary['b (pad)']['variants']['cand']['paired']['slower'], 0)

    def test_a_layout_is_the_median_of_its_samples(self):
        rows = [row('a', 'pad', 0, 'base', ns) for ns in (100.0, 104.0, 300.0)]
        rows += [row('a', 'pad', 16, 'base', ns) for ns in (200.0, 200.0)]
        rows += [row('a', 'pad', 0, 'cand', 114.4), row('a', 'pad', 16, 'cand', 190.0)]
        variants = summarize.summarize(rows)['a (pad)']['variants']
        self.assertEqual(variants['base']['median'], 152.0)
        self.assertEqual((variants['base']['min'], variants['base']['max']), (104.0, 200.0))
        paired = variants['cand']['paired']
        self.assertAlmostEqual(paired['median'], 0.025)
        self.assertAlmostEqual(paired['min'], -0.05)
        self.assertAlmostEqual(paired['max'], 0.10)
        self.assertEqual(paired['slower'], 1)

    def test_only_layouts_every_variant_ran_are_compared(self):
        rows = [row('a', 'pad', layout, 'base', 100.0 + layout) for layout in (0, 16, 32)]
        rows += [row('a', 'pad', layout, 'cand', 100.0 + layout) for layout in (16, 32, 48)]
        summary = summarize.summarize(rows)['a (pad)']
        self.assertEqual(summary['layouts'], 2)
        self.assertEqual(summary['variants']['base']['min'], 116.0)
        self.assertEqual(summary['variants']['cand']['max'], 132.0)
        self.assertEqual(summary['variants']['cand']['paired']['max'], 0.0)

    def test_a_group_whose_variants_share_no_layout_is_left_out(self):
        rows = [row('a', 'pad', 0, 'base', 100.0), row('a', 'pad', 16, 'cand', 100.0)]
        rows += [row('a', 'seed', 1, label, 100.0) for label in ('base', 'cand')]
        self.assertEqual(list(summarize.summarize(rows)), ['a (seed)'])

    def test_the_first_variant_logged_is_the_baseline(self):
        rows = [row('a', 'pad', 0, label, ns) for label, ns in (('cand', 120.0), ('base', 100.0), ('fix', 90.0))]
        summary = summarize.summarize(rows)['a (pad)']
        self.assertEqual(summary['baseline'], 'cand')
        self.assertEqual(list(summary['variants']), ['cand', 'base', 'fix'])
        self.assertNotIn('paired', summary['variants']['cand'])
        self.assertAlmostEqual(summary['variants']['fix']['paired']['median'], -0.25)
        self.assertEqual(summary['variants']['base']['paired']['slower'], 0)

    def test_spread_reports_the_5th_and_95th_percentiles(self):
        self.assertEqual(summarize.spread([7.0]), {'median': 7.0, 'p5': 7.0, 'p95': 7.0, 'min': 7.0, 'max': 7.0})
        # 41, 39, ..., 1: the 5th percentile lies a tenth of the way from 1 to 3.
        spread = summarize.spread([float(value) for value in range(41, 0, -2)])
        self.assertEqual((spread['median'], spread['min'], spread['max']), (21.0, 1.0, 41.0))
        self.assertAlmostEqual(spread['p5'], 1.2)
        self.assertAlmostEqual(spread['p95'], 40.8)

    def test_the_report_names_each_group_and_its_paired_changes(self):
        with tempfile.TemporaryDirectory() as directory:
            samples = pathlib.Path(directory) / 'front.jsonl'
            samples.write_text(''.join(json.dumps(row('a', 'pad', layout, label, ns)) + '\n' for layout in (0, 16)
                                       for label, ns in (('base', 100.0), ('cand', 110.0))))
            printed = io.StringIO()
            with patch.object(sys, 'argv', ['summarize.py', str(samples)]), contextlib.redirect_stdout(printed):
                summarize.main()
        self.assertEqual(printed.getvalue().splitlines(), [
            'front.jsonl a (pad): 2 layouts',
            '  base     median   100.0 ns  p5   100.0  p95   100.0  min   100.0  max   100.0  p95/p5  0.00%',
            '  cand     median   110.0 ns  p5   110.0  p95   110.0  min   110.0  max   110.0  p95/p5  0.00%',
            '           vs base: median +10.00%  p5 +10.00%  p95 +10.00%  range +10.00..+10.00%  slower at 2/2',
        ])


class EvidenceTests(unittest.TestCase):
    """The README's tables come from the evidence's sweeps."""

    @classmethod
    def setUpClass(cls):
        with gzip.open(EVIDENCE, 'rt') as evidence:
            cls.sweeps = json.load(evidence)['sweeps']

    def summary(self, name):
        """A sweep stored by column, summarized as sweep.py's rows would be."""
        sweep = self.sweeps[name]
        keys = [key for key, value in sweep.items() if isinstance(value, list)]
        return summarize.summarize([dict(zip(keys, values)) for values in zip(*(sweep[key] for key in keys))])

    def changes(self, summary):
        """Each variant's paired median change in percent and how many layouts it was slower at."""
        return {label: (round(100 * v['paired']['median'], 2), v['paired']['slower'])
                for label, v in summary['variants'].items() if 'paired' in v}

    def test_front_pads(self):
        summary = self.summary('front-three')
        metered, unlimited = summary['text/downcase/metered (pad)'], summary['text/downcase/unlimited (pad)']
        self.assertEqual(metered['layouts'], 256)
        self.assertEqual(round(metered['variants']['base']['median']), 1587)
        self.assertEqual(self.changes(metered), {'cand': (2.73, 205), 'fix': (-11.08, 0)})
        self.assertEqual(self.changes(unlimited), {'cand': (2.66, 205), 'fix': (-12.05, 0)})
        paired = {label: metered['variants'][label]['paired'] for label in ('cand', 'fix')}
        self.assertEqual([round(100 * paired['cand'][end], 2) for end in ('min', 'max')], [-7.15, 9.27])
        self.assertEqual([round(100 * paired['fix'][end], 2) for end in ('min', 'max')], [-19.43, -2.45])

    def test_shuffles(self):
        summary = self.summary('shuffle-three')
        metered, unlimited = summary['text/downcase/metered (seed)'], summary['text/downcase/unlimited (seed)']
        self.assertEqual(metered['layouts'], 64)
        self.assertEqual(round(metered['variants']['base']['median']), 1623)
        self.assertEqual(self.changes(metered), {'cand': (2.00, 49), 'fix': (-10.67, 0)})
        self.assertEqual(self.changes(unlimited)['fix'], (-10.57, 0))
        self.assertEqual(self.changes(unlimited)['cand'][0], 1.99)
        paired = {label: metered['variants'][label]['paired'] for label in ('cand', 'fix')}
        self.assertEqual([round(100 * paired['cand'][end], 2) for end in ('min', 'max')], [-8.14, 11.35])
        self.assertEqual([round(100 * paired['fix'][end], 2) for end in ('min', 'max')], [-20.82, -1.61])


if __name__ == '__main__':
    unittest.main()
