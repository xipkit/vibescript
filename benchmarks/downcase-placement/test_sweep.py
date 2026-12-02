"""Tests for sweep.py's layout and variant order and its accounting check, with a fake compare,
and that a failing compare's message reaches stderr."""
import json
import os
import pathlib
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import sweep

SWEEP = pathlib.Path(__file__).resolve().with_name('sweep.py')
METERED, UNLIMITED = 'text/downcase/metered', 'text/downcase/unlimited'
ACCOUNTING = {'digest': '5bd3a1c07e9f2c44', 'steps': 2052, 'tracked_peak_bytes': 49184,
              'tracked_retained_bytes': 16416}


class Compare:
    """Stands in for `taskset -c CPU compare FIXTURE CALLS timing`. It prints
    a record for each case of the fixture, timed at the number of the call."""

    def __init__(self):
        self.commands = []
        # Accounting that differs, by variant directory, layout directory (or
        # None for every layout) and case.
        self.changes = {}
        # The sweep's log, and how many lines it held at each call.
        self.log = None
        self.logged = []

    def __call__(self, command, check, stdout, text):
        # sweep.py reads compare's stdout and leaves its stderr alone.
        if stdout != subprocess.PIPE:
            raise AssertionError("sweep.py must read compare's stdout")
        self.commands.append(command)
        if self.log:
            self.logged.append(len(self.log.read_text().splitlines()))
        binary = pathlib.Path(command[3])
        variant, layout = binary.parent.parent.name, binary.parent.name
        records = []
        for case in json.loads(pathlib.Path(command[4]).read_text()):
            record = {'name': case['name'], **ACCOUNTING, 'ns_per_call': float(len(self.commands))}
            record.update(self.changes.get((variant, None, case['name']), {}))
            record.update(self.changes.get((variant, layout, case['name']), {}))
            records.append(record)
        return subprocess.CompletedProcess(command, 0, ''.join(json.dumps(record) + '\n' for record in records))


class LayoutTests(unittest.TestCase):
    def test_layouts_are_a_range_or_a_list(self):
        self.assertEqual(sweep.layouts('0:4096:16'), list(range(0, 4096, 16)))
        self.assertEqual(sweep.layouts('1:65:1'), list(range(1, 65)))
        self.assertEqual(sweep.layouts('48,0,16'), [48, 0, 16])
        self.assertEqual(sweep.layouts('7'), [7])


class OrderTests(unittest.TestCase):
    def test_two_variants_alternate_abba_and_baab(self):
        self.assertEqual(sweep.order(['a', 'b'], 0), ['a', 'b', 'b', 'a'])
        self.assertEqual(sweep.order(['a', 'b'], 1), ['b', 'a', 'a', 'b'])
        self.assertEqual(sweep.order(['a', 'b'], 2), ['a', 'b', 'b', 'a'])
        # Over two rounds each variant takes each of the four positions once.
        for variant in 'ab':
            positions = [index for round_number in (0, 1)
                         for index, label in enumerate(sweep.order(['a', 'b'], round_number)) if label == variant]
            self.assertEqual(sorted(positions), [0, 1, 2, 3])

    def test_every_variant_runs_twice_at_the_same_mean_position(self):
        # So a steady drift through a round weighs on every variant alike.
        for count in range(1, 5):
            variants = [f'v{index}' for index in range(count)]
            for round_number in range(4):
                with self.subTest(variants=count, round=round_number):
                    sequence = sweep.order(variants, round_number)
                    for variant in variants:
                        positions = [index for index, label in enumerate(sequence) if label == variant]
                        self.assertEqual(len(positions), 2)
                        self.assertEqual(sum(positions), 2 * count - 1)


class SweepTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = pathlib.Path(directory.name)
        self.metered = self.root / 'metered.json'
        self.metered.write_text(json.dumps([{'name': METERED}]))
        self.both = self.root / 'both.json'
        self.both.write_text(json.dumps([{'name': METERED}, {'name': UNLIMITED}]))
        self.base, self.cand = self.root / 'base', self.root / 'cand'
        self.compare = Compare()

    def sweep(self, output, *options):
        """Runs sweep.py with the fake compare and returns the rows it logged."""
        argv = ['sweep.py', str(output), f'base={self.base}', f'cand={self.cand}', *map(str, options)]
        with patch.object(sys, 'argv', argv), patch.object(sweep.subprocess, 'run', side_effect=self.compare):
            sweep.main()
        return [json.loads(line) for line in output.read_text().splitlines()]

    def rejection(self, *options):
        """The message sweep.py stops with."""
        with self.assertRaises(SystemExit) as stopped:
            self.sweep(self.root / 'rejected.jsonl', *options)
        return stopped.exception.code

    def layout_order(self):
        return list(dict.fromkeys(int(pathlib.Path(command[3]).parent.name.split('-')[1])
                                  for command in self.compare.commands))

    def test_each_layout_runs_every_fixture_and_round_forward_and_backward(self):
        output = self.root / 'front.jsonl'
        output.write_text(json.dumps({'earlier': 'sample'}) + '\n')
        self.compare.log = output
        rows = self.sweep(output, '--kind', 'pad', '--layouts', '0:64:16', '--fixture', self.metered,
                          '--fixture', self.both, '--cpu', 3, '--calls', 500, '--rounds', 2, '--seed', 11)
        layouts = self.layout_order()
        self.assertEqual(sorted(layouts), [0, 16, 32, 48])
        directories = {'base': self.base, 'cand': self.cand}
        rounds = [(0, ['base', 'cand', 'cand', 'base']), (1, ['cand', 'base', 'base', 'cand'])]
        runs = [(layout, fixture, round_number, label) for layout in layouts for fixture in (self.metered, self.both)
                for round_number, labels in rounds for label in labels]
        self.assertEqual(self.compare.commands, [
            ['taskset', '-c', '3', str(directories[label] / f'pad-{layout:05}' / 'compare'), str(fixture), '500',
             'timing'] for layout, fixture, _, label in runs])
        self.assertEqual(rows[0], {'earlier': 'sample'})
        expected = [{'kind': 'pad', 'layout': layout, 'label': label, 'case': case['name'], 'round': round_number,
                     'cpu': 3, 'calls': 500, 'ns': float(call)}
                    for call, (layout, fixture, round_number, label) in enumerate(runs, start=1)
                    for case in json.loads(fixture.read_text())]
        self.assertEqual([{key: value for key, value in row.items() if key not in ('load', 'time')}
                          for row in rows[1:]], expected)
        for row in rows[1:]:
            self.assertIsInstance(row['load'], float)
            self.assertIsInstance(row['time'], float)
        # Each layout's samples are on disk before the next layout starts.
        per_layout = len(rows[1:]) // len(layouts)
        self.assertEqual(self.compare.logged[::len(runs) // len(layouts)],
                         [1 + per_layout * index for index in range(len(layouts))])

    def test_the_layout_order_is_shuffled_by_the_seed(self):
        orders = {}
        for name, seed in (('first', 11), ('again', 11), ('other', 12)):
            self.compare.commands.clear()
            self.sweep(self.root / f'{name}.jsonl', '--kind', 'seed', '--layouts', '1:9:1', '--fixture', self.metered,
                       '--cpu', 0, '--rounds', 1, '--seed', seed)
            orders[name] = self.layout_order()
        self.assertEqual(sorted(orders['first']), list(range(1, 9)))
        self.assertNotEqual(orders['first'], sorted(orders['first']))
        self.assertEqual(orders['again'], orders['first'])
        self.assertNotEqual(orders['other'], orders['first'])
        self.assertTrue(all(pathlib.Path(command[3]).parent.name.startswith('seed-0000')
                            for command in self.compare.commands))

    def test_accounting_must_agree_between_variants(self):
        options = ('--kind', 'pad', '--layouts', '0:64:16', '--fixture', self.both, '--cpu', 2, '--seed', 11)
        for field, value in (('digest', '5bd3a1c07e9f2c45'), ('steps', 2053), ('tracked_peak_bytes', 49200),
                             ('tracked_retained_bytes', 0)):
            with self.subTest(field=field):
                # At every layout, so the candidate always agrees with itself.
                self.compare.commands.clear()
                self.compare.changes = {('cand', None, UNLIMITED): {field: value}}
                changed = {**ACCOUNTING, field: value}
                message = self.rejection(*options)
                first = self.layout_order()[0]
                self.assertEqual(message, f'cand pad {first} {UNLIMITED}: accounting '
                                          f'{[changed[f] for f in sweep.FIELDS]} '
                                          f'differs from {[ACCOUNTING[f] for f in sweep.FIELDS]}')
                self.assertEqual(len(self.compare.commands), 2)

    def test_accounting_must_agree_between_layouts(self):
        options = ('--kind', 'pad', '--layouts', '0:64:16', '--fixture', self.metered, '--cpu', 2, '--seed', 11)
        self.sweep(self.root / 'clean.jsonl', *options)
        last = self.layout_order()[-1]
        self.compare.commands.clear()
        self.compare.changes = {('base', f'pad-{last:05}', METERED): {'steps': 2051}}
        changed = {**ACCOUNTING, 'steps': 2051}
        self.assertEqual(self.rejection(*options),
                         f'base pad {last} {METERED}: accounting {[changed[f] for f in sweep.FIELDS]} '
                         f'differs from {[ACCOUNTING[f] for f in sweep.FIELDS]}')
        # Every sample before the mismatch is kept.
        rows = [json.loads(line) for line in (self.root / 'rejected.jsonl').read_text().splitlines()]
        self.assertEqual(len(rows), len(self.compare.commands) - 1)

    def test_variant_labels_must_be_unique(self):
        run = subprocess.run([sys.executable, str(SWEEP), 'out.jsonl', 'a=one', 'a=two', '--kind', 'pad',
                              '--layouts', '0', '--fixture', 'case.json', '--cpu', '0'],
                             cwd=self.root, capture_output=True, text=True, check=False)
        self.assertEqual(run.returncode, 2)
        self.assertIn(': error: variant labels must be unique', run.stderr)
        self.assertFalse((self.root / 'out.jsonl').exists())

    @unittest.skipUnless(platform.system() == 'Linux' and shutil.which('taskset'), 'needs Linux and taskset')
    def test_a_failing_compare_shows_its_message(self):
        compare = self.base / 'pad-00000' / 'compare'
        compare.parent.mkdir(parents=True)
        compare.write_text('#!/bin/sh\necho \'Error: "missing source"\' >&2\nexit 1\n')
        compare.chmod(0o755)
        run = subprocess.run([sys.executable, str(SWEEP), 'out.jsonl', f'base={self.base}', f'cand={self.cand}',
                              '--kind', 'pad', '--layouts', '0', '--fixture', str(self.metered),
                              '--cpu', str(min(os.sched_getaffinity(0)))],
                             cwd=self.root, capture_output=True, text=True, check=False)
        self.assertEqual(run.returncode, 1)
        # compare's message comes first, then the traceback naming the command.
        self.assertTrue(run.stderr.startswith('Error: "missing source"\nTraceback '), run.stderr)
        # Python 3.15 stopped quoting the command in CalledProcessError's message.
        self.assertRegex(run.stderr, rf"CalledProcessError: Command '?\['taskset', '-c', '\d+', "
                                     rf"{re.escape(repr(str(compare)))}, {re.escape(repr(str(self.metered)))}, "
                                     rf"'40000', 'timing'\]'? returned non-zero exit status 1\.\n\Z")
        self.assertEqual((self.root / 'out.jsonl').read_text(), '')


if __name__ == '__main__':
    unittest.main()
