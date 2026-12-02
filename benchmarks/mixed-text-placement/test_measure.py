"""Tests for measure.py's load rejection, accounting check and input checks,
with a fake compare, clock and load average."""
import contextlib
import copy
import hashlib
import io
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import measure

MEASURE = pathlib.Path(__file__).resolve().with_name('measure.py')
CALM, LIMIT = 1.0, 6.0
# How long each compare run takes on the fake clock.
RUN_SECONDS = 20
ESCAPES, FRENCH = 'json/stringify_esc_prose_500k/unlimited', 'json/stringify_french_900k/unlimited'
# Not in the fixture.
RUSSIAN = 'json/stringify_russian_900k/unlimited'
ACCOUNTING = {
    ESCAPES: {'digest': '5bd3a1c07e9f2c44', 'steps': 2052, 'tracked_peak_bytes': 49184,
              'tracked_retained_bytes': 16416},
    FRENCH: {'digest': '0c9e5f16d2a7b83e', 'steps': 3104, 'tracked_peak_bytes': 921648,
             'tracked_retained_bytes': 16416},
    RUSSIAN: {'digest': '7f21b9d04e63ac58', 'steps': 3390, 'tracked_peak_bytes': 1843296,
              'tracked_retained_bytes': 16416},
}
PLACEMENTS = ('local/00', 'local/01')


class Machine:
    """A fake clock and one-minute load average. Sleeping and compare runs
    pass time, and `load` gives the load average at each moment."""

    def __init__(self):
        self.now = 0
        self.load = lambda now: CALM
        self.sleeps = []

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.sleeps.append(seconds)
        self.now += seconds

    def getloadavg(self):
        return (self.load(self.now), CALM, CALM)


class Compare:
    """Stands in for `COMMAND... FIXTURE 0 timing`. Each run takes
    RUN_SECONDS and prints a record for every case of the fixture, timed at
    the number of the run."""

    def __init__(self, machine):
        self.machine = machine
        self.commands = []
        self.started = []
        # Fields that differ, by binary and case, in runs from this one
        # (counting from 0) on.
        self.changes = {}
        self.changes_from_run = 0
        # The cases a binary prints instead of the fixture's, by binary.
        self.printed = {}

    def __call__(self, command, stdout, text, check):
        # measure.py reads compare's stdout and leaves its stderr alone.
        if not check or stdout != subprocess.PIPE or not text or command[-2:] != ['0', 'timing']:
            raise AssertionError(f'unexpected run of {command}')
        changed = len(self.commands) >= self.changes_from_run
        self.commands.append(command)
        self.started.append(self.machine.now)
        self.machine.now += RUN_SECONDS
        binary, fixture = command[-4], pathlib.Path(command[-3])
        names = self.printed.get(binary, [case['name'] for case in json.loads(fixture.read_text())])
        records = []
        for name in names:
            record = {'name': name, **ACCOUNTING[name], 'output_bytes': 12, 'iterations': 240,
                      'ns_per_call': float(len(self.commands))}
            if changed:
                record.update(self.changes.get((binary, name), {}))
            records.append(record)
        return subprocess.CompletedProcess(command, 0, ''.join(json.dumps(record) + '\n' for record in records))


class MeasureTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = pathlib.Path(directory.name)
        self.fixture = self.root / 'cases.json'
        self.fixture.write_text(json.dumps([{'name': ESCAPES}, {'name': FRENCH}]))
        self.output = self.root / 'measurement.json'
        # The baseline's relinked placements by path, the candidate's by command.
        self.variants = {
            'base': {placement: {'path': f'/build/base/{placement}/compare'} for placement in PLACEMENTS},
            'cand': {placement: {'command': ['taskset', '-c', '3', f'/build/cand/{placement}/compare']}
                     for placement in PLACEMENTS},
        }
        self.machine = Machine()
        self.compare = Compare(self.machine)

    def command(self, label, placement):
        entry = self.variants['base' if label == 'control' else label][placement]
        return entry['command'] if 'command' in entry else [entry['path']]

    def binary(self, label, placement):
        return self.command(label, placement)[-1]

    def measure(self, output=None, rounds=2, warmup_rounds=1):
        """Runs measure.py with the fake compare and machine, and returns what
        it saved."""
        output = output or self.output
        with patch.object(measure.subprocess, 'run', side_effect=self.compare), \
                patch.object(measure.os, 'getloadavg', self.machine.getloadavg), \
                patch.object(measure.time, 'monotonic', self.machine.monotonic), \
                patch.object(measure.time, 'sleep', self.machine.sleep), \
                contextlib.redirect_stdout(io.StringIO()):
            measure.measure(self.fixture, self.variants, output, rounds, LIMIT, 199, warmup_rounds)
        return json.loads(output.read_text())

    def rejection(self, error=ValueError):
        """The message measure.py stops with."""
        with self.assertRaises(error) as stopped:
            self.measure()
        return str(stopped.exception)

    def runs(self):
        """Measures cleanly to learn the seed's order, and returns every run as
        (label, placement)."""
        clean = self.measure(self.root / 'clean.json')
        self.compare.commands.clear()
        return [(label, sample['placement']) for sample in clean['samples'] for label in sample['order']]

    def disagreement(self, differs):
        """The first run whose accounting disagrees with the measurement's
        first run, as (index, label, placement). `differs(index, label,
        placement)` says which runs print the changed accounting."""
        runs = self.runs()
        first = differs(0, *runs[0])
        return next((index, *run) for index, run in enumerate(runs) if differs(index, *run) != first)

    def test_each_pair_runs_every_variant_and_a_control_of_the_baseline(self):
        result = self.measure(rounds=2, warmup_rounds=1)
        self.assertEqual(result['rejected'], [])
        # Every round, the warmup included, runs each placement once.
        self.assertEqual([sample['round'] for sample in result['samples']], [0, 0, 1, 1, 2, 2])
        self.assertEqual([sorted(sample['placement'] for sample in result['samples'][index:index + 2])
                          for index in (0, 2, 4)], [list(PLACEMENTS)] * 3)
        self.assertEqual(self.compare.commands, [
            [*self.command(label, sample['placement']), str(self.fixture), '0', 'timing']
            for sample in result['samples'] for label in sample['order']])
        call = 0
        for sample in result['samples']:
            self.assertCountEqual(sample['order'], ['base', 'cand', 'control'])
            self.assertEqual(sample['loads'], [CALM] * 4)
            times = {}
            for label in sample['order']:
                call += 1
                times[label] = {ESCAPES: float(call), FRENCH: float(call)}
            self.assertEqual(sample['times'], times)
        self.assertEqual(result['signatures'], {name: [ACCOUNTING[name][field] for field in measure.FIELDS]
                                                for name in (ESCAPES, FRENCH)})
        self.assertEqual({key: result[key] for key in ('variants', 'fixtures_sha256', 'seed', 'rounds',
                                                       'warmup_rounds', 'load_limit')},
                         {'variants': self.variants, 'seed': 199, 'rounds': 2, 'warmup_rounds': 1,
                          'load_limit': LIMIT,
                          'fixtures_sha256': hashlib.sha256(self.fixture.read_bytes()).hexdigest()})

    def test_a_busy_machine_delays_the_next_pair(self):
        # At the limit for the first 25 seconds, just below it after.
        self.machine.load = lambda now: LIMIT if now < 25 else LIMIT - 0.01
        result = self.measure()
        self.assertEqual(self.machine.sleeps, [10, 10, 10])
        self.assertEqual(self.compare.started[0], 30)
        self.assertEqual(result['rejected'], [])
        self.assertEqual(result['samples'][0]['loads'], [LIMIT - 0.01] * 4)
        self.assertEqual(len(result['samples']), 6)

    def test_a_pair_is_rejected_and_rerun_when_the_load_reaches_the_limit(self):
        # The load reaches the limit as the first pair's second run ends.
        self.machine.load = lambda now: LIMIT if now == 2 * RUN_SECONDS else CALM
        result = self.measure()
        [rejected] = result['rejected']
        self.assertEqual(rejected['loads'], [CALM, CALM, LIMIT, CALM])
        self.assertEqual(rejected['times'], {label: {ESCAPES: float(call), FRENCH: float(call)}
                                             for call, label in enumerate(rejected['order'], start=1)})
        self.assertEqual(self.machine.sleeps, [])
        # The same placement runs again in the same round, and every round
        # still has an accepted sample for each placement.
        first = result['samples'][0]
        self.assertEqual((first['round'], first['placement']), (rejected['round'], rejected['placement']))
        self.assertEqual(first['times'], {label: {ESCAPES: float(call), FRENCH: float(call)}
                                          for call, label in enumerate(first['order'], start=4)})
        self.assertEqual(len(self.compare.commands), 3 * 7)
        self.assertEqual(len(result['samples']), 6)

    def test_ten_minutes_without_an_accepted_pair_stops_the_measurement(self):
        with self.subTest(busy='before every pair'):
            self.machine.load = lambda now: LIMIT
            self.assertEqual(self.rejection(RuntimeError), 'ten minutes without an accepted placement pair')
            # It checks every ten seconds, and once more at ten minutes.
            self.assertEqual(self.machine.sleeps, [10] * 61)
            self.assertEqual(self.compare.commands, [])
            self.assertFalse(self.output.exists())
        with self.subTest(busy='during every pair'):
            self.machine.now = 0
            # Calm whenever a pair starts, at the limit once a run ends.
            self.machine.load = lambda now: CALM if now % (3 * RUN_SECONDS) == 0 else LIMIT
            self.assertEqual(self.rejection(RuntimeError), 'ten minutes without an accepted placement pair')
            # A pair starts every minute, including at ten minutes. Each
            # rejected pair is saved as it ends.
            result = json.loads(self.output.read_text())
            self.assertEqual(result['samples'], [])
            self.assertEqual(len(result['rejected']), 11)
            self.assertEqual(len(self.compare.commands), 3 * 11)
            self.assertEqual({rejected['placement'] for rejected in result['rejected']},
                             {result['rejected'][0]['placement']})

    def test_accounting_must_agree_between_variants(self):
        index, label, placement = self.disagreement(lambda index, label, placement: label == 'cand')
        for field, value in (('digest', '0c9e5f16d2a7b83f'), ('steps', 3105), ('tracked_peak_bytes', 921600),
                             ('tracked_retained_bytes', 0)):
            with self.subTest(field=field):
                self.compare.commands.clear()
                self.compare.changes = {(self.binary('cand', each), FRENCH): {field: value} for each in PLACEMENTS}
                self.assertEqual(self.rejection(), f'accounting mismatch: {label}/{placement}/{FRENCH}')
                self.assertEqual(len(self.compare.commands), index + 1)
                self.assertFalse(self.output.exists())

    def test_accounting_must_agree_between_placements(self):
        # Every variant agrees at each placement, but not across them.
        index, label, placement = self.disagreement(lambda index, label, placement: placement == 'local/01')
        self.compare.changes = {(self.binary(variant, 'local/01'), ESCAPES): {'steps': 2051}
                                for variant in self.variants}
        self.assertEqual(self.rejection(), f'accounting mismatch: {label}/{placement}/{ESCAPES}')
        self.assertEqual(len(self.compare.commands), index + 1)

    def test_accounting_must_agree_between_rounds(self):
        # Every variant agrees within a round, but their accounting drifts
        # after the warmup round.
        drift = 3 * len(PLACEMENTS)
        index, label, placement = self.disagreement(lambda index, label, placement: index >= drift)
        self.compare.changes = {(self.binary(variant, each), ESCAPES): {'tracked_peak_bytes': 49200}
                                for variant in self.variants for each in PLACEMENTS}
        self.compare.changes_from_run = drift
        self.assertEqual(self.rejection(), f'accounting mismatch: {label}/{placement}/{ESCAPES}')
        self.assertEqual(len(self.compare.commands), index + 1)
        # Every pair before the drift was saved.
        self.assertEqual(len(json.loads(self.output.read_text())['samples']), len(PLACEMENTS))

    def test_the_control_must_agree_with_the_baseline(self):
        # The baseline's accounting drifts from a control run on.
        index, placement = next((index, placement) for index, (label, placement) in enumerate(self.runs())
                                if label == 'control' and index > 0)
        self.compare.changes = {(self.binary('base', placement), FRENCH): {'steps': 3105}}
        self.compare.changes_from_run = index
        self.assertEqual(self.rejection(), f'accounting mismatch: control/{placement}/{FRENCH}')
        self.assertEqual(len(self.compare.commands), index + 1)

    def test_every_case_must_appear_exactly_once(self):
        binary = self.binary('cand', 'local/01')
        for name, printed in (('missing', [ESCAPES]), ('nothing', []), ('repeated', [ESCAPES, FRENCH, FRENCH]),
                              ('repeated instead of another', [ESCAPES, ESCAPES]),
                              ('unknown', [ESCAPES, FRENCH, RUSSIAN]),
                              ('unknown instead of another', [ESCAPES, RUSSIAN])):
            with self.subTest(printed=name):
                self.compare.printed = {binary: printed}
                self.assertEqual(self.rejection(), 'missing or duplicate benchmark result')

    def test_variants_must_have_the_same_placements(self):
        base = self.variants['base']
        for name, placements in (('fewer', {'local/00': base['local/00']}),
                                 ('more', {**base, 'local/02': base['local/00']}),
                                 ('others', {'local/00': base['local/00'], 'local/02': base['local/01']})):
            with self.subTest(placements=name):
                self.variants['cand'] = copy.deepcopy(placements)
                self.assertEqual(self.rejection(), 'variants must have matching placement keys')
                self.assertEqual(self.compare.commands, [])

    def test_variant_labels_must_be_unique_and_cannot_be_control(self):
        manifest = self.root / 'variants.json'
        manifest.write_text(json.dumps(self.variants['base']))
        for labels in (['control'], ['base', 'control'], ['base', 'base']):
            with self.subTest(labels=labels):
                run = subprocess.run([sys.executable, str(MEASURE), self.fixture.name, self.output.name,
                                      *(f'{label}={manifest.name}' for label in labels)],
                                     cwd=self.root, capture_output=True, text=True, check=False)
                self.assertEqual(run.returncode, 2)
                self.assertIn(': error: variant labels must be unique and cannot be control', run.stderr)
                self.assertFalse(self.output.exists())


if __name__ == '__main__':
    unittest.main()
