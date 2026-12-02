"""Check that count.py's differential estimate cancels compare's warmup calls,
and that compare's messages reach stderr."""
import json
import pathlib
import platform
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import count

ROOT = pathlib.Path(__file__).resolve().parents[2]
COUNT = pathlib.Path(__file__).resolve().with_name('count.py')
SETUP = 5_000_000
PER_CALL = 1_000


def fake_time(command, stdout, check):
    """Stand in for `/usr/bin/time -l -o REPORT compare FIXTURE 0 timing`. It
    takes no stderr argument, so compare's messages would reach the terminal."""
    if command[:3] != ['/usr/bin/time', '-l', '-o'] or stdout != subprocess.DEVNULL or not check:
        raise AssertionError(f'unexpected run of {command}')
    [case] = json.loads(pathlib.Path(command[5]).read_text())
    timed = case['iterations']
    calls = timed + min(timed, count.WARMUP)
    pathlib.Path(command[3]).write_text(f'  {SETUP + PER_CALL * calls}  instructions retired\n')
    return subprocess.CompletedProcess(command, 0)


class CountTests(unittest.TestCase):
    def test_warmup_matches_compare(self):
        source = (ROOT / 'examples/compare.rs').read_text()
        warmups = set(re.findall(r'n\.min\((\d+)\)', source))
        self.assertEqual(warmups, {str(count.WARMUP)})

    def test_estimate_excludes_warmup_calls(self):
        for iterations, calls in [(n, calls) for n in (1, 40, 80, 127, 128, 160, 4_800, 32_000)
                                  for calls in (None, 32, 3000)]:
            with self.subTest(iterations=iterations, calls=calls), tempfile.TemporaryDirectory() as directory:
                directory = pathlib.Path(directory)
                fixtures = directory / 'cases.json'
                fixtures.write_text(json.dumps([{'name': 'case', 'iterations': iterations}]))
                output = directory / 'counts.json'
                with patch.object(count.subprocess, 'run', side_effect=fake_time), \
                        patch('builtins.print'):
                    count.count(fixtures, {'binary': 'compare'}, output, runs=2, calls=calls)
                for result in json.loads(output.read_text()):
                    self.assertGreaterEqual(result['n'], count.WARMUP)
                    if calls is not None:
                        self.assertEqual(result['n'], calls)
                    self.assertEqual(result['instructions_per_call'], PER_CALL)

    def test_explicit_calls_cannot_change_the_warmup_count(self):
        with self.assertRaisesRegex(ValueError, 'calls must be at least 32'):
            count.count(pathlib.Path('unused'), {}, pathlib.Path('unused'), runs=1, calls=31)


@unittest.skipUnless(platform.system() == 'Darwin', "needs macOS's /usr/bin/time")
class RealTimeTests(unittest.TestCase):
    def test_a_failing_compare_shows_its_message(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = pathlib.Path(directory)
            compare = directory / 'compare'
            compare.write_text('#!/bin/sh\necho \'Error: "missing source"\' >&2\nexit 1\n')
            compare.chmod(0o755)
            fixtures = directory / 'cases.json'
            fixtures.write_text(json.dumps([{'name': 'case', 'iterations': 128}]))
            run = subprocess.run([sys.executable, str(COUNT), str(fixtures), str(directory / 'counts.json'),
                                  f'binary={compare}'], capture_output=True, text=True, check=False)
        self.assertEqual(run.returncode, 1)
        # compare's message comes first, then the traceback naming the command;
        # time's own report stays in its file.
        self.assertTrue(run.stderr.startswith('Error: "missing source"\nTraceback '), run.stderr)
        # Python 3.15 stopped quoting the command in CalledProcessError's message.
        self.assertRegex(run.stderr, rf"CalledProcessError: Command '?\['/usr/bin/time', '-l', '-o', "
                                     rf"'[^']*/time\.txt', {re.escape(repr(str(compare)))}, '[^']*/case\.json', "
                                     rf"'0', 'timing'\]'? returned non-zero exit status 1\.\n\Z")
        self.assertNotIn('maximum resident set size', run.stderr)


if __name__ == '__main__':
    unittest.main()
