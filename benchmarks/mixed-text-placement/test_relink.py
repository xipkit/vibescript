"""Tests for Mach-O placement relinking in front-only and JSON writer modes."""
import json
import os
import pathlib
import platform
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import relink

CAPTURE_LINK = pathlib.Path(__file__).resolve().with_name('capture_link.py')
RELINK_SCRIPT = pathlib.Path(__file__).resolve().with_name('relink.py')
# What a patched subprocess.run returns: every command, links included, succeeds.
SUCCEEDED = subprocess.CompletedProcess([], 0)


def fake_link_inputs(directory: pathlib.Path) -> tuple[pathlib.Path, pathlib.Path]:
    """Write minimal link argument JSON and reference binary path."""
    link = directory / 'link.json'
    link.write_text(json.dumps(['input.o', '-o', 'unused', '-lc']))
    reference = directory / 'bench'
    reference.write_bytes(b'')
    return link, reference


def front_only_symbols(root, step):
    """nm's symbols for the reference in `root` and for each front-only placement, `step` bytes apart."""
    def symbols(binary):
        parent = pathlib.Path(binary).parent
        if parent == root:
            return {'__mh_execute_header': (0x100000000, 'T'), '_main': (0x1000008c0, 'T')}
        shift = step * int(parent.name.split('-')[1])
        return {'__mh_execute_header': (0x100000000, 'T'), '_vibe199_pad_a': (0x1000008c0, 'T'),
                '_main': (0x1000008c0 + shift, 'T')}
    return symbols


def fake_cc(outcome):
    """Stands in for subprocess.run. Assembling a pad succeeds, and each link
    prints and exits as `outcome(placement)` says, writing to its stderr as
    cc and ld do."""
    def run(command, check, stdout=None, stderr=None):
        status = 0
        if '-c' not in command:
            if stderr != subprocess.STDOUT:
                raise AssertionError("the linker's messages must go to the link's log")
            printed, status = outcome(pathlib.Path(command[command.index('-o') + 1]).parent.name)
            os.write(stdout.fileno(), printed)
        done = subprocess.CompletedProcess(command, status)
        if check:
            done.check_returncode()
        return done
    return run


class RelinkUnitTests(unittest.TestCase):
    """Exercise front-only strides, defaults, validation, and symbol audits."""

    def test_front_only_without_json_writer_symbol(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            link, reference = fake_link_inputs(root)
            output = root / 'placements'
            base_addrs = {
                '__mh_execute_header': (0x100000000, 'T'),
                '_main': (0x1000008c0, 'T'),
                '_helper': (0x100000900, 't'),
                '_const_data': (0x100010000, 's'),
            }

            def fake_symbols(binary):
                name = pathlib.Path(binary).parent.name
                if name == root.name:
                    return dict(base_addrs)
                step = int(name.split('-')[1]) - 1
                shift = 64 * step
                return {
                    '__mh_execute_header': (0x100000000, 'T'),
                    '_vibe199_pad_a': (0x1000008c0, 'T'),
                    '_main': (0x100000900 + shift, 'T'),
                    '_helper': (0x100000940 + shift, 't'),
                    '_const_data': (0x100010000, 's'),
                }

            with patch.object(relink, 'symbols', side_effect=fake_symbols), \
                    patch.object(relink.subprocess, 'run', return_value=SUCCEEDED) as mock_run, \
                    patch('builtins.print'):
                relink.run(link, reference, output, count=3, front_step=64, front_only=True)

            self.assertEqual(mock_run.call_count, 6)
            variants = json.loads((output / 'variants.json').read_text())
            self.assertEqual(list(variants), ['front/01', 'front/02', 'front/03'])
            for index, key in enumerate(variants, start=1):
                entry = variants[key]
                self.assertEqual(entry['pad_bytes'], 64 * index)
                self.assertEqual(entry['text_address'], 0x100000900 + 64 * (index - 1))
                self.assertEqual(entry['path'], str(output / f'front-{index:02}' / 'bench'))
                self.assertNotIn('address', entry)
                self.assertEqual((output / f'front-{index:02}' / 'order.txt').read_text(), '_vibe199_pad_a\n')
                self.assertFalse((output / f'local-{index:02}').exists())

    def test_default_mode_preserves_writer_sweep_and_positional_signature(self) -> None:
        writer = '__RNv_vibescript4json6writer10write_text'
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            link, reference = fake_link_inputs(root)
            output = root / 'placements'

            def fake_symbols(binary):
                parent = pathlib.Path(binary).parent.name
                if parent == root.name:
                    return {
                        '__mh_execute_header': (0x100000000, 'T'),
                        writer: (0x100001000, 't'),
                        '_other': (0x100002000, 'T'),
                    }
                mode, raw_index = parent.split('-')
                step = int(raw_index) - 1
                if mode == 'local':
                    return {
                        '__mh_execute_header': (0x100000000, 'T'),
                        '_vibe199_pad_a': (0x1000008c0, 'T'),
                        writer: (0x1000008c4 + 4 * step, 't'),
                        '_vibe199_pad_b': (0x100000f00 + 4 * step, 'T'),
                        '_other': (0x100002000, 'T'),
                    }
                return {
                    '__mh_execute_header': (0x100000000, 'T'),
                    '_vibe199_pad_a': (0x1000008c0, 'T'),
                    writer: (0x100001004 + 4 * step, 't'),
                    '_other': (0x100002004 + 4 * step, 'T'),
                }

            with patch.object(relink, 'symbols', side_effect=fake_symbols), \
                    patch.object(relink.subprocess, 'run', return_value=SUCCEEDED), \
                    patch('builtins.print'):
                # Match phase200.py's 5-argument positional call.
                relink.run(link, reference, output, 2, 4)

            variants = json.loads((output / 'variants.json').read_text())
            self.assertEqual(list(variants), ['local/01', 'local/02', 'front/01', 'front/02'])
            self.assertEqual(variants['local/01']['address'], 0x1000008c4)
            self.assertEqual(variants['local/02']['address'], 0x1000008c8)
            self.assertEqual(variants['front/01']['address'], 0x100001004)
            self.assertEqual(variants['front/02']['address'], 0x100001008)
            self.assertNotIn('text_address', variants['front/01'])

    def test_default_mode_still_requires_write_text(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            link, reference = fake_link_inputs(root)
            with patch.object(relink, 'symbols', return_value={'_main': (0x1000008c0, 'T')}):
                with self.assertRaisesRegex(ValueError, 'expected one write_text symbol'):
                    relink.run(link, reference, root / 'out')

    def test_stride_and_count_validation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            link, reference = fake_link_inputs(root)
            for bad_stride in (0, -4, 2, 6, 18, True):
                with self.subTest(stride=bad_stride), \
                        self.assertRaisesRegex(ValueError, 'positive multiple of 4'):
                    relink.run(link, reference, root / 'out', front_step=bad_stride, front_only=True)
            for bad_count in (0, 257, True):
                with self.subTest(count=bad_count), \
                        self.assertRaisesRegex(ValueError, 'count must be 1..256'):
                    relink.run(link, reference, root / 'out', count=bad_count, front_only=True)

            cli_err = subprocess.run(
                [sys.executable, str(RELINK_SCRIPT), str(link), str(reference), str(root / 'out'),
                 '--front-only', '--front-step', '14'],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(cli_err.returncode, 2)
            self.assertIn('front-step must be a positive multiple of 4', cli_err.stderr)

    def test_audit_rejects_alignment_rounding_inventory_change_and_empty_text(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            link, reference = fake_link_inputs(root)

            def rounded_symbols(binary):
                parent = pathlib.Path(binary).parent.name
                if parent == root.name:
                    return {'__mh_execute_header': (0x100000000, 'T'), '_main': (0x1000008c0, 'T')}
                # Second step fails to advance by 16 (alignment absorbed the pad).
                addr = 0x1000008d0 if parent == 'front-01' else 0x1000008d0
                return {'__mh_execute_header': (0x100000000, 'T'), '_main': (addr, 'T')}

            with patch.object(relink, 'symbols', side_effect=rounded_symbols), \
                    patch.object(relink.subprocess, 'run', return_value=SUCCEEDED), \
                    self.assertRaisesRegex(ValueError, 'front placement audit failed'):
                relink.run(link, reference, root / 'rounded', count=2, front_step=16, front_only=True)

            def changed_inventory(binary):
                parent = pathlib.Path(binary).parent.name
                if parent == root.name:
                    return {'_main': (0x1000008c0, 'T')}
                return {'_main': (0x1000008d0, 'T'), '_extra': (0x100000900, 't')}

            with patch.object(relink, 'symbols', side_effect=changed_inventory), \
                    patch.object(relink.subprocess, 'run', return_value=SUCCEEDED), \
                    self.assertRaisesRegex(ValueError, 'relink changed symbol inventory'):
                relink.run(link, reference, root / 'inventory', count=2, front_step=16, front_only=True)

            with patch.object(relink, 'symbols', return_value={'__mh_execute_header': (0x100000000, 'T')}), \
                    patch.object(relink.subprocess, 'run', return_value=SUCCEEDED), \
                    self.assertRaisesRegex(ValueError, 'expected at least one text symbol'):
                relink.run(link, reference, root / 'empty-text', count=1, front_step=64, front_only=True)

    def test_audit_summarizes_front_displacement_distribution_and_sample(self) -> None:
        prior = {
            '__mh_execute_header': (0x100000000, 'T'),
            '_const_data': (0x100200000, 's'),
        }
        current = dict(prior)
        for index in range(29):
            addr = 0x100001000 + 16 * index
            prior[f'_moved_{index:04}'] = (addr, 't')
            current[f'_moved_{index:04}'] = (addr + 16, 't')
        for index in range(5621):
            addr = 0x100002000 + 16 * index
            prior[f'_stuck_{index:04}'] = (addr, 'T')
            current[f'_stuck_{index:04}'] = (addr, 'T')

        with self.assertRaises(ValueError) as caught:
            relink.audit_step('front', current, prior, None, 16)
        message = str(caught.exception)
        self.assertIn('front placement audit failed: 5621/5650 unexpected (expected 16 bytes)', message)
        self.assertIn('observed displacements (bytes): 0: 5621, 16: 29', message)
        self.assertIn(
            'sample: _stuck_0000 (0), _stuck_0001 (0), _stuck_0002 (0), _stuck_0003 (0), _stuck_0004 (0) (+5616 more)',
            message,
        )
        self.assertNotIn('_stuck_0005', message)
        self.assertNotIn('_moved_0000', message)
        self.assertNotIn('_const_data', message)
        self.assertNotIn('__mh_execute_header', message)

    def test_audit_summarizes_local_failures_and_caps_displacement_buckets(self) -> None:
        selected = '__RNv_vibescript4json6writer10write_text'
        prior = {
            '__mh_execute_header': (0x100000000, 'T'),
            selected: (0x100001000, 't'),
            '_other': (0x100002000, 'T'),
        }
        with self.assertRaises(ValueError) as caught:
            relink.audit_step('local', dict(prior), prior, selected, 16)
        message = str(caught.exception)
        self.assertEqual(
            message,
            f'local placement audit failed: 1/3 unexpected (expected 4 bytes for {selected}, 0 otherwise); '
            f'observed displacements (bytes): 0: 3; sample: {selected} (0)',
        )

        prior_many = {selected: (0x100002000, 't'), '_still': (0x100003000, 'T')}
        current_many = dict(prior_many)
        for index in range(6):
            addr = 0x100001000 + 16 * index
            prior_many[f'_drifted_{index}'] = (addr, 'T')
            current_many[f'_drifted_{index}'] = (addr + 16, 'T')
        with self.assertRaises(ValueError) as caught:
            relink.audit_step('local', current_many, prior_many, selected, 16)
        message = str(caught.exception)
        self.assertIn(
            f'local placement audit failed: 7/8 unexpected (expected 4 bytes for {selected}, 0 otherwise)',
            message,
        )
        self.assertIn('observed displacements (bytes): 16: 6, 0: 2', message)
        self.assertIn(
            f'sample: {selected} (0), _drifted_0 (16), _drifted_1 (16), _drifted_2 (16), _drifted_3 (16) (+2 more)',
            message,
        )
        self.assertNotIn('_drifted_4', message)

        prior_buckets = {}
        current_buckets = {}
        for index in range(10):
            addr = 0x100001000 + 64 * index
            prior_buckets[f'_sym_{index:02}'] = (addr, 't')
            current_buckets[f'_sym_{index:02}'] = (addr + 4 * index, 't')
        with self.assertRaises(ValueError) as caught:
            relink.audit_step('front', current_buckets, prior_buckets, None, 16)
        message = str(caught.exception)
        self.assertIn('front placement audit failed: 9/10 unexpected (expected 16 bytes)', message)
        self.assertIn(
            'observed displacements (bytes): 0: 1, 4: 1, 8: 1, 12: 1, 16: 1, 20: 1, 24: 1, 28: 1 (+2 more)',
            message,
        )
        self.assertIn(
            'sample: _sym_00 (0), _sym_01 (4), _sym_02 (8), _sym_03 (12), _sym_05 (20) (+4 more)',
            message,
        )


class LinkLogTests(unittest.TestCase):
    """Each placement keeps its link's output in link.log, and a failed link shows the end of it."""

    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = pathlib.Path(directory.name)
        self.link, self.reference = fake_link_inputs(self.root)
        self.output = self.root / 'placements'

    def relink(self, outcome) -> None:
        with patch.object(relink, 'symbols', side_effect=front_only_symbols(self.root, 64)), \
                patch.object(relink.subprocess, 'run', side_effect=fake_cc(outcome)), \
                patch('builtins.print'):
            relink.run(self.link, self.reference, self.output, count=3, front_step=64, front_only=True)

    def failure(self, outcome) -> str:
        """The message relink.run fails with."""
        with self.assertRaises(RuntimeError) as failed:
            self.relink(outcome)
        return str(failed.exception)

    def test_each_placement_keeps_what_its_link_printed(self) -> None:
        printed = {'front-02': b"ld: warning: ignoring duplicate libraries: '-lc'\n"}
        self.relink(lambda placement: (printed.get(placement, b''), 0))
        for placement in ('front-01', 'front-02', 'front-03'):
            self.assertEqual((self.output / placement / 'link.log').read_bytes(), printed.get(placement, b''))

    def test_a_failed_link_raises_the_end_of_its_log(self) -> None:
        printed = ['Undefined symbols for architecture arm64:']
        printed += [line for symbol in range(10) for line in (f'  "_missing_{symbol}", referenced from:',
                                                              '      _main in input.o')]
        printed += ['ld: symbol(s) not found for architecture arm64',
                    'clang: error: linker command failed with exit code 1 (use -v to see invocation)']
        failure = ''.join(line + '\n' for line in printed).encode()
        log = self.output / 'front-02' / 'link.log'
        # The first three lines are only in the log.
        self.assertEqual(self.failure(lambda placement: (failure, 1) if placement == 'front-02' else (b'', 0)),
                         '\n'.join([f'the link exited with status 1; the end of {log}:', *printed[3:]]))
        self.assertEqual(log.read_text().splitlines(), printed)
        self.assertFalse((self.output / 'front-03').exists())

    def test_a_log_that_is_not_utf8_still_shows(self) -> None:
        printed = b"ld: file cannot be open()ed, errno=2 path=caf\xe9.o in 'caf\xe9.o'\n"
        log = self.output / 'front-01' / 'link.log'
        self.assertEqual(self.failure(lambda placement: (printed, 1)),
                         f'the link exited with status 1; the end of {log}:\n'
                         "ld: file cannot be open()ed, errno=2 path=caf\ufffd.o in 'caf\ufffd.o'")

    def test_a_link_killed_by_a_signal_says_so(self) -> None:
        log = self.output / 'front-01' / 'link.log'
        self.assertEqual(self.failure(lambda placement: (b'', -9)), f'the link was killed by signal 9; {log} is empty')


@unittest.skipUnless(platform.system() == 'Darwin' and platform.machine() == 'arm64',
                     'Mach-O relink integration tests require Apple Silicon macOS')
class RelinkMachOIntegrationTests(unittest.TestCase):
    """End-to-end Mach-O relink tests against real clang/ld64/nm."""

    def test_front_only_64_byte_stride_and_alignment_audit_on_real_binary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            src = root / 'prog.c'
            src.write_text(
                '__attribute__((noinline, aligned(64))) int work(int x) { return x + 7; }\n'
                'int main(void) { return work(35) - 42; }\n'
            )
            obj = root / 'prog.o'
            subprocess.run(['cc', '-c', '-O2', '-arch', 'arm64', '-mmacosx-version-min=11.0.0',
                            str(src), '-o', str(obj)], check=True)
            binary = root / 'prog'
            capture_dir = root / 'capture'
            subprocess.run(
                [sys.executable, str(CAPTURE_LINK), '-arch', 'arm64', '-mmacosx-version-min=11.0.0',
                 str(obj), '-o', str(binary), '-Wl,-dead_strip'],
                env={**os.environ, 'VIBE_LINK_CAPTURE': str(capture_dir)},
                check=True,
            )
            link_json = capture_dir / 'link.json'

            # Without --front-only, missing write_text fails.
            with self.assertRaisesRegex(ValueError, 'expected one write_text symbol'):
                relink.run(link_json, binary, root / 'default-out', count=2, front_step=64)

            # A 16-byte front stride is absorbed by work's 64-byte alignment and caught by audit.
            with self.assertRaises(ValueError) as caught:
                relink.run(link_json, binary, root / 'bad-16', count=3, front_step=16, front_only=True)
            audit_error = str(caught.exception)
            self.assertIn(
                'front placement audit failed: 2/2 unexpected (expected 16 bytes); '
                'observed displacements (bytes): 0: 2; sample: ',
                audit_error,
            )
            self.assertIn('_work (0)', audit_error)
            self.assertIn('_main (0)', audit_error)

            # A 64-byte front-only sweep succeeds via CLI and produces runnable binaries.
            out_64 = root / 'ok-64'
            subprocess.run(
                [sys.executable, str(RELINK_SCRIPT), str(link_json), str(binary), str(out_64),
                 '--front-only', '--front-step', '64', '--count', '3'],
                check=True,
            )
            variants = json.loads((out_64 / 'variants.json').read_text())
            self.assertEqual(list(variants), ['front/01', 'front/02', 'front/03'])
            addrs = [variants[k]['text_address'] for k in variants]
            self.assertEqual([addrs[1] - addrs[0], addrs[2] - addrs[1]], [64, 64])
            for index, key in enumerate(variants, start=1):
                self.assertEqual(variants[key]['pad_bytes'], 64 * index)
                subprocess.run([variants[key]['path']], check=True)

    def test_default_mode_succeeds_with_writer_symbol_on_real_binary(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            src = root / 'writer.c'
            src.write_text(
                '__attribute__((noinline)) int json6writer10write_text(int x) { return x + 1; }\n'
                'int main(void) { return json6writer10write_text(0) - 1; }\n'
            )
            obj = root / 'writer.o'
            subprocess.run(['cc', '-c', '-O2', '-arch', 'arm64', '-mmacosx-version-min=11.0.0',
                            str(src), '-o', str(obj)], check=True)
            binary = root / 'writer'
            capture_dir = root / 'capture'
            subprocess.run(
                [sys.executable, str(CAPTURE_LINK), '-arch', 'arm64', '-mmacosx-version-min=11.0.0',
                 str(obj), '-o', str(binary), '-Wl,-dead_strip'],
                env={**os.environ, 'VIBE_LINK_CAPTURE': str(capture_dir)},
                check=True,
            )
            out_dir = root / 'both'
            relink.run(capture_dir / 'link.json', binary, out_dir, count=2, front_step=8)
            variants = json.loads((out_dir / 'variants.json').read_text())
            self.assertEqual(list(variants), ['local/01', 'local/02', 'front/01', 'front/02'])
            self.assertEqual(variants['local/02']['address'] - variants['local/01']['address'], 4)
            self.assertEqual(variants['front/02']['address'] - variants['front/01']['address'], 8)
            for entry in variants.values():
                subprocess.run([entry['path']], check=True)


if __name__ == '__main__':
    unittest.main()
