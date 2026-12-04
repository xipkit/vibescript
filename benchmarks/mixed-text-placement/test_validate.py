"""Tests for validate.py's case, output and accounting checks across targets,
with a fake compare."""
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

import validate

VALIDATE = pathlib.Path(__file__).resolve().with_name('validate.py')
FRENCH, PARSE = 'json/stringify_french_900k/unlimited', 'json/parse_russian_900k/unlimited'
# What compare prints for each case in validate mode. A parse case captures no
# output streams, so its record has no stdout_hex or stderr_hex.
RECORDS = [
    {'name': FRENCH, 'digest': '5bd3a1c07e9f2c44', 'output_bytes': 9, 'steps': 2052,
     'tracked_peak_bytes': 49184, 'tracked_retained_bytes': 16416, 'result_json': '"\\u00e9t\\u00e9"',
     'stdout_hex': '6f6b0a', 'stderr_hex': ''},
    {'name': PARSE, 'digest': 'parse', 'output_bytes': 4, 'steps': 0, 'tracked_peak_bytes': 0,
     'tracked_retained_bytes': 0, 'result_json': 'true'},
]
# WASI's 32-bit pointers make its tracked bytes smaller.
WASI_ACCOUNTING = {'tracked_peak_bytes': 24592, 'tracked_retained_bytes': 8208}


def records():
    return copy.deepcopy(RECORDS)


def summary(record):
    """What validate.py keeps of a record as evidence."""
    exact = [record.get(key) for key in ('result_json', 'stdout_hex', 'stderr_hex')]
    return {'signature': [record[field] for field in validate.FIELDS],
            'output_sha256': hashlib.sha256(json.dumps(exact, ensure_ascii=False).encode()).hexdigest()}


class Compare:
    """Stands in for `COMMAND... FIXTURE 0 validate`, where the command is a
    native compare or wasmtime running the WASI one. Each binary prints a
    record for every case of the fixture."""

    def __init__(self):
        self.commands = []
        # Fields that differ, by binary and case.
        self.changes = {}
        # The records a binary prints instead, by binary.
        self.printed = {}

    def __call__(self, command, check, stdout, text):
        # validate.py reads compare's stdout and leaves its stderr alone.
        if not check or stdout != subprocess.PIPE or not text or command[-2:] != ['0', 'validate']:
            raise AssertionError(f'unexpected run of {command}')
        self.commands.append(command)
        binary, fixture = command[-4], pathlib.Path(command[-3])
        if binary in self.printed:
            printed = self.printed[binary]
        else:
            by_name = {record['name']: record for record in records()}
            printed = [{**by_name[case['name']], **self.changes.get((binary, case['name']), {})}
                       for case in json.loads(fixture.read_text())]
        return subprocess.CompletedProcess(command, 0, ''.join(json.dumps(record) + '\n' for record in printed))


class ValidateTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = pathlib.Path(directory.name)
        self.fixture = self.root / 'guards.json'
        self.fixture.write_text(json.dumps([{'name': FRENCH}, {'name': PARSE}]))
        self.output = self.root / 'validation.json'
        wasmtime = ['/opt/wasmtime', '-C', 'cache-config=/build/cache.toml', '--dir', '/build']
        self.groups = {
            'simd': {'head': ['/build/current/compare'], 'signed': ['/build/signed/compare'],
                     'legacy': ['/build/base']},
            'portable': {label: [f'/build/{directory}-portable/release/examples/compare']
                         for label, directory in (('head', 'current'), ('signed', 'signed'), ('legacy', 'legacy'))},
            'wasi': {label: [*wasmtime, f'/build/{directory}-wasi/wasm32-wasip1/release/vibescript-wasi-compare.wasm']
                     for label, directory in (('head', 'current'), ('signed', 'signed'), ('legacy', 'legacy'))},
        }
        self.compare = Compare()
        self.compare.changes = {(command[-1], record['name']): WASI_ACCOUNTING
                                for command in self.groups['wasi'].values() for record in RECORDS}

    def binary(self, target, label):
        return self.groups[target][label][-1]

    def validate(self):
        """Runs validate.py with the fake compare and returns what it printed."""
        printed = io.StringIO()
        with patch.object(validate.subprocess, 'run', side_effect=self.compare), \
                contextlib.redirect_stdout(printed):
            validate.validate(self.fixture, self.groups, self.output)
        return printed.getvalue()

    def rejection(self):
        """The message validate.py stops with. It saves no evidence."""
        with self.assertRaises(ValueError) as stopped:
            self.validate()
        self.assertFalse(self.output.exists())
        return str(stopped.exception)

    def test_matching_targets_save_their_evidence(self):
        self.assertEqual(self.validate().splitlines(), [f'{target}/{label}: 2 exact outputs and accounting matched'
                                                        for target, variants in self.groups.items()
                                                        for label in variants])
        self.assertEqual(self.compare.commands, [[*command, str(self.fixture), '0', 'validate']
                                                 for variants in self.groups.values()
                                                 for command in variants.values()])
        evidence = json.loads(self.output.read_text())
        self.assertEqual(evidence['commands'], self.groups)
        self.assertEqual(evidence['fixtures_sha256'], hashlib.sha256(self.fixture.read_bytes()).hexdigest())
        native = {record['name']: summary(record) for record in RECORDS}
        wasi = {record['name']: summary({**record, **WASI_ACCOUNTING}) for record in RECORDS}
        self.assertEqual(evidence['results'], {target: {label: wasi if target == 'wasi' else native
                                                        for label in variants}
                                               for target, variants in self.groups.items()})

    def test_every_case_must_appear_exactly_once(self):
        french, parse = RECORDS
        unknown = {**parse, 'name': 'json/parse_french_900k/unlimited'}
        for name, printed in (('missing', [french]), ('nothing', []), ('repeated', [french, parse, parse]),
                              ('repeated instead of another', [french, french]),
                              ('unknown', [french, parse, unknown]), ('unknown instead of another', [french, unknown])):
            for target, label in (('simd', 'head'), ('wasi', 'signed')):
                with self.subTest(printed=name, binary=f'{target}/{label}'):
                    self.compare.printed = {self.binary(target, label): copy.deepcopy(printed)}
                    self.assertEqual(self.rejection(), 'missing or duplicate case')

    def test_output_must_match_within_a_target(self):
        for field, value in (('result_json', '"\\u00e9t\\u00e8"'), ('stdout_hex', '6f6b'), ('stderr_hex', '0a')):
            with self.subTest(field=field):
                self.compare.changes[(self.binary('portable', 'signed'), FRENCH)] = {field: value}
                self.assertEqual(self.rejection(), f'output mismatch: portable/signed/{FRENCH}')

    def test_output_must_match_across_targets(self):
        # Even when every WASI build agrees with the others.
        for command in self.groups['wasi'].values():
            self.compare.changes[(command[-1], PARSE)] = {**WASI_ACCOUNTING, 'result_json': 'false'}
        self.assertEqual(self.rejection(), f'output mismatch: wasi/head/{PARSE}')

    def test_a_record_must_not_gain_or_lose_an_output_stream(self):
        # A stream that wasn't captured differs from one that was captured empty.
        lost, gained = records(), records()
        del lost[0]['stderr_hex']
        gained[1]['stdout_hex'] = ''
        for name, printed, case in (('lost', lost, FRENCH), ('gained', gained, PARSE)):
            with self.subTest(stream=name):
                self.compare.printed = {self.binary('simd', 'legacy'): printed}
                self.assertEqual(self.rejection(), f'output mismatch: simd/legacy/{case}')

    def test_accounting_must_match_within_a_target(self):
        for target in self.groups:
            for field, value in (('digest', '5bd3a1c07e9f2c45'), ('steps', 2053), ('tracked_peak_bytes', 49200),
                                 ('tracked_retained_bytes', 0)):
                with self.subTest(target=target, field=field):
                    binary = self.binary(target, 'legacy')
                    accounting = WASI_ACCOUNTING if target == 'wasi' else {}
                    self.compare.changes[(binary, FRENCH)] = {**accounting, field: value}
                    self.assertEqual(self.rejection(), f'accounting mismatch: {target}/legacy/{FRENCH}')
                    self.compare.changes[(binary, FRENCH)] = accounting

    def test_the_command_line_validates_real_commands(self):
        # As the optimization notes run it, against executables that print the records.
        lines = ''.join(json.dumps(record) + '\n' for record in RECORDS)
        compare = self.root / 'compare'
        compare.write_text(f"#!/bin/sh\ncat <<'EOF'\n{lines}EOF\n")
        compare.chmod(0o755)
        changed = self.root / 'changed'
        changed.write_text(compare.read_text().replace('"true"', '"false"'))
        changed.chmod(0o755)
        groups = self.root / 'validation-groups.json'
        groups.write_text(json.dumps({'simd': {'head': [str(compare)]},
                                      'portable': {'head': ['/bin/sh', str(compare)]}}))
        run = subprocess.run([sys.executable, str(VALIDATE), self.fixture.name, groups.name, self.output.name],
                             cwd=self.root, capture_output=True, text=True, check=False)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(run.stdout, 'simd/head: 2 exact outputs and accounting matched\n'
                                     'portable/head: 2 exact outputs and accounting matched\n')
        results = {record['name']: summary(record) for record in RECORDS}
        self.assertEqual(json.loads(self.output.read_text())['results'],
                         {'simd': {'head': results}, 'portable': {'head': results}})

        self.output.unlink()
        groups.write_text(json.dumps({'simd': {'head': [str(compare)]}, 'portable': {'head': [str(changed)]}}))
        run = subprocess.run([sys.executable, str(VALIDATE), self.fixture.name, groups.name, self.output.name],
                             cwd=self.root, capture_output=True, text=True, check=False)
        self.assertEqual(run.returncode, 1)
        self.assertEqual(run.stdout, 'simd/head: 2 exact outputs and accounting matched\n')
        self.assertTrue(run.stderr.endswith(f'ValueError: output mismatch: portable/head/{PARSE}\n'), run.stderr)
        self.assertFalse(self.output.exists())


if __name__ == '__main__':
    unittest.main()
