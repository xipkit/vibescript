"""Tests for validate.py's binary, case, output and accounting checks across a
placement cohort, with a fake compare."""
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
ESCAPES, PARSE = 'json/stringify_esc_prose_500k/unlimited', 'json/parse_escaped_4k/unlimited'
# What compare prints for each case in validate mode. A parse case captures no
# output streams, so its record has no stdout_hex or stderr_hex.
RECORDS = [
    {'name': ESCAPES, 'digest': '5bd3a1c07e9f2c44', 'output_bytes': 12, 'steps': 2052,
     'tracked_peak_bytes': 49184, 'tracked_retained_bytes': 16416, 'result_json': '"tab\\there"',
     'stdout_hex': '6f6b0a', 'stderr_hex': ''},
    {'name': PARSE, 'digest': 'parse', 'output_bytes': 4, 'steps': 0, 'tracked_peak_bytes': 0,
     'tracked_retained_bytes': 0, 'result_json': 'true'},
]


def records():
    return copy.deepcopy(RECORDS)


def summary(record):
    """What validate.py keeps of a record as evidence."""
    exact = [record.get(key) for key in ('result_json', 'stdout_hex', 'stderr_hex')]
    return {'signature': [record[field] for field in validate.FIELDS],
            'output_sha256': hashlib.sha256(json.dumps(exact, ensure_ascii=False).encode()).hexdigest()}


class Compare:
    """Stands in for `compare FIXTURE 0 validate`. Each binary prints a record
    for every case of the fixture."""

    def __init__(self):
        self.commands = []
        # Fields that differ, by binary and case.
        self.changes = {}
        # The records a binary prints instead, by binary.
        self.printed = {}

    def __call__(self, command, check, stdout, text):
        # validate.py reads compare's stdout and leaves its stderr alone.
        if not check or stdout != subprocess.PIPE or not text:
            raise AssertionError(f'unexpected run of {command}')
        self.commands.append(command)
        binary, fixture = command[0], pathlib.Path(command[1])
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
        self.fixture = self.root / 'validation-cases.json'
        self.fixture.write_text(json.dumps([{'name': ESCAPES}, {'name': PARSE}]))
        self.output = self.root / 'validation.json'
        # The unmoved build is the reference for every phase, so validate.py
        # runs it once.
        reference = self.binary('reference')
        self.groups = {'reference': {'local/00': reference, 'local/01': reference},
                       'simd-head-string': {'local/00': self.binary('string-00'),
                                            'local/01': self.binary('string-01')},
                       'simd-head-run': {'local/00': self.binary('run-00'), 'local/01': self.binary('run-01')}}
        self.compare = Compare()

    def binary(self, name):
        path = self.root / name
        path.write_bytes(f'compare relinked as {name}'.encode())
        return {'path': str(path), 'sha256': hashlib.sha256(path.read_bytes()).hexdigest()}

    def path(self, label, phase):
        return self.groups[label][phase]['path']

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

    def test_a_matching_cohort_saves_its_evidence(self):
        self.assertEqual(self.validate().splitlines(), [f'{label}: all outputs and accounting matched'
                                                        for label in self.groups])
        paths = list(dict.fromkeys(entry['path'] for variants in self.groups.values()
                                   for entry in variants.values()))
        self.assertEqual(len(paths), 5)
        self.assertEqual(self.compare.commands, [[path, str(self.fixture), '0', 'validate'] for path in paths])
        evidence = json.loads(self.output.read_text())
        self.assertEqual(evidence['fixtures_sha256'], hashlib.sha256(self.fixture.read_bytes()).hexdigest())
        results = {record['name']: summary(record) for record in RECORDS}
        self.assertEqual(evidence['results'], {
            label: {phase: {'sha256': entry['sha256'], 'results': results} for phase, entry in variants.items()}
            for label, variants in self.groups.items()})

    def test_a_binary_must_match_its_recorded_hash(self):
        path = pathlib.Path(self.path('simd-head-run', 'local/01'))
        path.write_bytes(path.read_bytes() + b'\0')
        self.assertEqual(self.rejection(), f'binary changed: {path}')
        self.assertNotIn(str(path), [command[0] for command in self.compare.commands])

    def test_a_binary_already_run_must_still_match_its_recorded_hash(self):
        self.groups['reference']['local/01'] = {**self.groups['reference']['local/01'], 'sha256': '0' * 64}
        self.assertEqual(self.rejection(), f"binary changed: {self.path('reference', 'local/01')}")
        self.assertEqual(len(self.compare.commands), 1)

    def test_every_case_must_appear_exactly_once(self):
        escapes, parse = RECORDS
        unknown = {**parse, 'name': 'json/parse_escaped_8k/unlimited'}
        for name, printed in (('missing', [escapes]), ('nothing', []), ('repeated', [escapes, parse, parse]),
                              ('repeated instead of another', [escapes, escapes]),
                              ('unknown', [escapes, parse, unknown]),
                              ('unknown instead of another', [escapes, unknown])):
            for label in ('reference', 'simd-head-run'):
                with self.subTest(printed=name, label=label):
                    self.compare.printed = {self.path(label, 'local/00'): copy.deepcopy(printed)}
                    self.assertEqual(self.rejection(), 'missing or duplicate case')

    def test_every_record_must_carry_the_full_output(self):
        # Even when every binary leaves it out of the same record, so they agree.
        for label, variants in self.groups.items():
            for entry in variants.values():
                printed = records()
                del printed[1]['result_json']
                self.compare.printed[entry['path']] = printed
        self.assertEqual(self.rejection(), 'validation omitted full output')

    def test_output_and_accounting_must_match_within_a_group(self):
        path = self.path('simd-head-string', 'local/01')
        for field, value in (('result_json', '"tab\\u0009here"'), ('stdout_hex', '6f6b'), ('stderr_hex', '0a'),
                             ('digest', '5bd3a1c07e9f2c45'), ('steps', 2053), ('tracked_peak_bytes', 49200),
                             ('tracked_retained_bytes', 0)):
            with self.subTest(field=field):
                self.compare.changes = {(path, ESCAPES): {field: value}}
                self.assertEqual(self.rejection(), f'output/accounting mismatch: simd-head-string/local/01/{ESCAPES}')

    def test_a_record_must_not_gain_or_lose_an_output_stream(self):
        # A stream that wasn't captured differs from one that was captured empty.
        lost, gained = records(), records()
        del lost[0]['stderr_hex']
        gained[1]['stdout_hex'] = ''
        path = self.path('simd-head-string', 'local/01')
        for name, printed, case in (('lost', lost, ESCAPES), ('gained', gained, PARSE)):
            with self.subTest(stream=name):
                self.compare.printed = {path: printed}
                self.assertEqual(self.rejection(), f'output/accounting mismatch: simd-head-string/local/01/{case}')

    def test_every_group_must_match_the_first(self):
        # A group that agrees with itself still has to agree with the rest.
        for field, value in (('result_json', '"tab\\u0009here"'), ('steps', 2053)):
            with self.subTest(field=field):
                self.compare.changes = {(entry['path'], PARSE): {field: value}
                                        for entry in self.groups['simd-head-run'].values()}
                self.assertEqual(self.rejection(), f'output/accounting mismatch: simd-head-run/local/00/{PARSE}')

    def test_the_command_line_validates_real_binaries(self):
        # As run.sh runs it, against executables that print the records.
        lines = ''.join(json.dumps(record) + '\n' for record in RECORDS)
        groups = {}
        for label in ('simd-base-string', 'simd-head-string'):
            path = self.root / label
            path.write_text(f"#!/bin/sh\n# {label}\ncat <<'EOF'\n{lines}EOF\n")
            path.chmod(0o755)
            groups[label] = {'local/00': {'path': str(path),
                                          'sha256': hashlib.sha256(path.read_bytes()).hexdigest()}}
        manifest = self.root / 'groups.json'
        manifest.write_text(json.dumps(groups))
        run = subprocess.run([sys.executable, str(VALIDATE), self.fixture.name, manifest.name, self.output.name],
                             cwd=self.root, capture_output=True, text=True, check=False)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(run.stdout.splitlines(), [f'{label}: all outputs and accounting matched' for label in groups])
        results = {record['name']: summary(record) for record in RECORDS}
        self.assertEqual(json.loads(self.output.read_text())['results'], {
            label: {'local/00': {'sha256': variants['local/00']['sha256'], 'results': results}}
            for label, variants in groups.items()})

        self.output.unlink()
        changed = pathlib.Path(groups['simd-head-string']['local/00']['path'])
        changed.write_text(changed.read_text().replace('"steps": 2052', '"steps": 2053'))
        groups['simd-head-string']['local/00']['sha256'] = hashlib.sha256(changed.read_bytes()).hexdigest()
        manifest.write_text(json.dumps(groups))
        run = subprocess.run([sys.executable, str(VALIDATE), self.fixture.name, manifest.name, self.output.name],
                             cwd=self.root, capture_output=True, text=True, check=False)
        self.assertEqual(run.returncode, 1)
        self.assertEqual(run.stdout, 'simd-base-string: all outputs and accounting matched\n')
        self.assertTrue(run.stderr.endswith(
            f'ValueError: output/accounting mismatch: simd-head-string/local/00/{ESCAPES}\n'), run.stderr)
        self.assertFalse(self.output.exists())


if __name__ == '__main__':
    unittest.main()
