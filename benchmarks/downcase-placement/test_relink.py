"""Tests for relink.py's ELF front pads, shuffled layouts and audits.

Most tests stand in for cc, as, objcopy, nm and readelf with a model of lld
that moves the reference binary's functions; the real-link tests need Linux
with gcc or clang, binutils and lld.
"""
import contextlib
import dataclasses
import hashlib
import io
import json
import os
import pathlib
import platform
import random
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import relink

HERE = pathlib.Path(__file__).resolve().parent
RELINK = HERE / 'relink.py'
CAPTURE_LINK = HERE.parent / 'mixed-text-placement' / 'capture_link.py'
ASCII_RUN = '_RNvNtCs9PqQe6m6GaI_10vibescript4scan9ascii_run'
COPY = '_RNCNvNtNtCs9PqQe6m6GaI_10vibescript4text4case9transforms_0B7_'

TEXT_START = 0x1680
REFERENCE_TEXT = bytes(offset % 251 for offset in range(0x270))
# Offsets into .text. The two local functions named helper come from
# different objects, and weak_entry is a weak definition.
REFERENCE_FUNCTIONS = (
    (0x000, 'T', '_start'),
    (0x030, 't', 'deregister_tm_clones'),
    (0x060, 't', 'register_tm_clones'),
    (0x0a0, 't', '__do_global_dtors_aux'),
    (0x0f0, 't', 'frame_dummy'),
    (0x100, 't', 'helper'),
    (0x110, 'T', 'a_entry'),
    (0x120, 't', 'helper'),
    (0x140, 'T', ASCII_RUN),
    (0x1c0, 't', COPY),
    (0x240, 'T', 'main'),
    (0x260, 'W', 'weak_entry'),
)
# Names, so the two helpers count once.
REFERENCE_NAMES = len({name for _, _, name in REFERENCE_FUNCTIONS})

# readelf -SW for a binary lld linked, with .text at index 14 and .init and
# .fini after it.
SECTION_HEADERS = """\
There are 30 section headers, starting at offset 0x1010:

Section Headers:
  [Nr] Name              Type            Address          Off    Size   ES Flg Lk Inf Al
  [ 0]                   NULL            0000000000000000 000000 000000 00      0   0  0
  [ 1] .interp           PROGBITS        00000000000002a8 0002a8 00001c 00   A  0   0  1
  [11] .rodata           PROGBITS        0000000000000578 000578 000004 04  AM  0   0  4
  [13] .eh_frame         PROGBITS        00000000000005b8 0005b8 0000a0 00   A  0   0  8
  [14] .text             PROGBITS        {text:016x} {text_offset:06x} {text_size:06x} 00  AX  0   0 64
  [15] .init             PROGBITS        {init:016x} {init_offset:06x} 00001b 00  AX  0   0  4
  [16] .fini             PROGBITS        {fini:016x} {fini_offset:06x} 00000d 00  AX  0   0  4
  [22] .data             PROGBITS        00000000000039b8 0009b8 000010 00  WA  0   0  8
  [25] .bss              NOBITS          00000000000039e0 0009e0 000001 00  WA  0   0  1
  [27] .symtab           SYMTAB          0000000000000000 000a10 000318 18     29  21  8
Key to Flags:
  W (write), A (alloc), X (execute), M (merge), S (strings), I (info),
  L (link order), O (extra OS processing required), G (group), T (TLS),
  C (compressed), x (unknown), o (OS specific), E (exclude),
  D (mbind), l (large), p (processor specific)
"""


@dataclasses.dataclass(frozen=True)
class Binary:
    """What the fake tools know of a linked binary: its code and where each function starts in it."""
    text: bytes
    # (offset into .text, nm type, name), in address order.
    functions: tuple

    def init(self):
        """Where .init starts, after .text."""
        return (TEXT_START + len(self.text) + 3) & ~3

    def section_headers(self):
        init = self.init()
        return SECTION_HEADERS.format(text=TEXT_START, text_offset=TEXT_START - 0x1000, text_size=len(self.text),
                                      init=init, init_offset=init - 0x1000, fini=init + 0x1c,
                                      fini_offset=init + 0x1c - 0x1000)

    def symbols(self):
        """nm --defined-only's listing, which also holds symbols outside .text."""
        init = self.init()
        entries = [(TEXT_START + offset, kind, name) for offset, kind, name in self.functions]
        entries += [(init, 't', '_init'), (init + 0x1c, 't', '_fini'), (0x2c4, 'r', '__abi_tag'),
                    (0x39b8, 'D', '__data_start'), (0x39b8, 'W', 'data_start'), (0x39e0, 'b', 'completed.0')]
        return ''.join(f'{address:016x} {kind} {name}\n'
                       for address, kind, name in sorted(entries, key=lambda entry: entry[2].lower()))

    def padded(self, pad):
        """This binary linked with `pad` bytes of int3 ahead of its code."""
        moved = ((offset + pad, kind, name) for offset, kind, name in self.functions)
        return Binary(b'\xcc' * pad + self.text, ((0, 'T', relink.PAD_SYMBOL), *moved))

    def moved(self, name, distance, copy=0):
        """This binary with copy `copy` of function `name` `distance` bytes later."""
        offsets = [index for index, (_, _, function) in enumerate(self.functions) if function == name]
        functions = list(self.functions)
        offset, kind, _ = functions[offsets[copy]]
        functions[offsets[copy]] = (offset + distance, kind, name)
        return dataclasses.replace(self, functions=tuple(sorted(functions)))

    def without(self, name):
        """This binary without the first function named `name`."""
        functions = list(self.functions)
        functions.remove(next(function for function in functions if function[2] == name))
        return dataclasses.replace(self, functions=tuple(functions))

    def adding(self, offset, kind, name):
        """This binary with one more function."""
        return dataclasses.replace(self, functions=tuple(sorted((*self.functions, (offset, kind, name)))))


REFERENCE = Binary(REFERENCE_TEXT, REFERENCE_FUNCTIONS)


class Toolchain:
    """Stands in for the tools relink.py runs. A link places the reference's
    functions as lld would for the pad object and order file, or the shuffle
    seed, it is given."""

    def __init__(self, reference):
        self.binaries = {str(reference): REFERENCE}
        # The pad in each object the fake as assembled.
        self.pads = {}
        self.commands = []
        # A test replaces this to change what a link produced, by layout.
        self.after_link = lambda layout, binary: binary
        # And this to change what the linker printed and its exit status. A
        # link that fails leaves no binary.
        self.linker = lambda layout: (b'', 0)

    def check_output(self, command, text):
        self.commands.append(command)
        binary = self.binaries[command[-1]]
        if command[:-1] == ['readelf', '-SW']:
            return binary.section_headers()
        if command[:-1] == ['nm', '--defined-only']:
            return binary.symbols()
        raise AssertionError(f'unexpected command {command}')

    def run(self, command, check, stdout=None, stderr=None):
        self.commands.append(command)
        if command[0] == 'cc':
            # The linker and the compiler driver print to stderr.
            if stderr != subprocess.STDOUT:
                raise AssertionError("the linker's messages must go to the link's log")
            linked = subprocess.CompletedProcess(command, self.link(command[1:], stdout))
            if check:
                linked.check_returncode()
            return linked
        if not check:
            raise AssertionError(f'{command[0]} must be checked')
        if command[0] == 'as':
            source, output = command[1], command[command.index('-o') + 1]
            pad = re.search(r'^\.fill (\d+),1,0xcc$', pathlib.Path(source).read_text(), re.MULTILINE)
            self.pads[output] = int(pad[1])
            pathlib.Path(output).write_bytes(b'')
        elif command[0] == 'objcopy' and command[1:4] == ['-O', 'binary', '--only-section=.text']:
            pathlib.Path(command[5]).write_bytes(self.binaries[command[4]].text)
        else:
            raise AssertionError(f'unexpected command {command}')
        return subprocess.CompletedProcess(command, 0, '', '')

    def link(self, arguments, log):
        """Links as lld would, printing to the file `log` as a child process does, and returns the exit status."""
        output = pathlib.Path(arguments[arguments.index('-o') + 1])
        printed, status = self.linker(output.parent.name)
        os.write(log.fileno(), printed)
        if status:
            return status
        binary = REFERENCE
        pads = [self.pads[argument] for argument in arguments if argument in self.pads]
        orders = [argument.split('=', 1)[1] for argument in arguments
                  if argument.startswith('-Wl,--symbol-ordering-file=')]
        seeds = [int(argument.rsplit('=', 1)[1]) for argument in arguments
                 if argument.startswith('-Wl,--shuffle-sections=.text*=')]
        if pads:
            # lld puts the sections of the symbols an ordering file names
            # first in their output section.
            if [pathlib.Path(order).read_text() for order in orders] != [relink.PAD_SYMBOL + '\n']:
                raise AssertionError('the pad must be ordered first')
            binary = binary.padded(*pads)
        for seed in seeds:
            ends = [offset for offset, _, _ in binary.functions[1:]] + [len(binary.text)]
            pieces = [(binary.text[offset:end], kind, name)
                      for (offset, kind, name), end in zip(binary.functions, ends)]
            random.Random(seed).shuffle(pieces)
            offsets = [sum(len(code) for code, _, _ in pieces[:index]) for index in range(len(pieces))]
            binary = Binary(b''.join(code for code, _, _ in pieces),
                            tuple((offset, kind, name) for offset, (_, kind, name) in zip(offsets, pieces)))
        self.binaries[str(output)] = self.after_link(output.parent.name, binary)
        output.write_bytes(b'')
        return 0


class RelinkTestCase(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = pathlib.Path(directory.name)
        self.link = self.root / 'link.json'
        self.link.write_text(json.dumps(['-fuse-ld=lld', 'main.o', '-o', 'compare', '-lc']))
        self.reference = self.root / 'compare'
        self.reference.write_bytes(b'')
        self.output = self.root / 'layouts'
        self.tools = Toolchain(self.reference)

    def relink(self, *options):
        """Runs relink.py with the fake tools and returns what it printed."""
        printed = io.StringIO()
        argv = ['relink.py', str(self.link), str(self.reference), str(self.output), *map(str, options)]
        with patch.object(sys, 'argv', argv), \
                patch.object(relink.subprocess, 'run', side_effect=self.tools.run), \
                patch.object(relink.subprocess, 'check_output', side_effect=self.tools.check_output), \
                contextlib.redirect_stdout(printed):
            relink.main()
        return printed.getvalue()

    def rejection(self, *options):
        """The message relink.py stops with."""
        with self.assertRaises(SystemExit) as stopped:
            self.relink(*options)
        return stopped.exception.code

    def manifest(self):
        return json.loads((self.output / 'manifest.json').read_text())

    def links(self):
        return [command for command in self.tools.commands if command[0] == 'cc']


class FunctionListingTests(unittest.TestCase):
    def test_text_range_reads_a_single_digit_section_index(self):
        listing = ('  [Nr] Name              Type            Address          Off    Size   ES Flg Lk Inf Al\n'
                   '  [ 8] .init             PROGBITS        0000000000001000 001000 00001b 00  AX  0   0  4\n'
                   '  [ 9] .text             PROGBITS        0000000000001040 001040 000185 00  AX  0   0 16\n')
        with patch.object(relink.subprocess, 'check_output', return_value=listing):
            self.assertEqual(relink.text_range('compare'), (0x1040, 0x11c5))

    def test_a_binary_without_text_is_refused(self):
        listing = '  [ 1] .interp           PROGBITS        00000000000002a8 0002a8 00001c 00   A  0   0  1\n'
        with patch.object(relink.subprocess, 'check_output', return_value=listing), \
                self.assertRaisesRegex(ValueError, 'compare has no .text section'):
            relink.text_range('compare')

    def test_functions_are_the_code_symbols_in_text(self):
        tools = Toolchain('compare')
        tools.binaries['compare'] = REFERENCE.padded(16)
        with patch.object(relink.subprocess, 'check_output', side_effect=tools.check_output):
            functions = relink.functions('compare')
        # Not the pad, _init and _fini, which are outside .text, the weak
        # data_start, or data.
        self.assertEqual(functions, {
            '_start': [0x1690], 'deregister_tm_clones': [0x16c0], 'register_tm_clones': [0x16f0],
            '__do_global_dtors_aux': [0x1730], 'frame_dummy': [0x1780], 'helper': [0x1790, 0x17b0],
            'a_entry': [0x17a0], ASCII_RUN: [0x17d0], COPY: [0x1850], 'main': [0x18d0], 'weak_entry': [0x18f0],
        })


class FrontPadTests(RelinkTestCase):
    def test_every_function_moves_by_the_pad(self):
        printed = self.relink('--front', 0, 16, 4080)
        pads = (0, 16, 4080)
        self.assertEqual(printed.splitlines(), [f'pad-{pad:05}: {REFERENCE_NAMES} functions audited' for pad in pads])
        manifest = self.manifest()
        self.assertEqual(sorted(manifest), [f'pad-{pad:05}' for pad in pads])
        for pad in pads:
            self.assertEqual(manifest[f'pad-{pad:05}'], {
                'path': str(self.output / f'pad-{pad:05}' / 'compare'),
                'text_sha256': hashlib.sha256(b'\xcc' * pad + REFERENCE_TEXT).hexdigest(),
                'functions': {'ascii_run': [TEXT_START + 0x140 + pad], 'copy': [TEXT_START + 0x1c0 + pad]},
            })

    def test_each_pad_replays_the_captured_link(self):
        self.relink('--front', 0, 32)
        unpadded, padded = self.output / 'pad-00000', self.output / 'pad-00032'
        self.assertEqual(self.links(), [
            ['cc', '-fuse-ld=lld', 'main.o', '-o', str(unpadded / 'compare'), '-lc', '-Wl,--strip-debug'],
            ['cc', '-fuse-ld=lld', 'main.o', '-o', str(padded / 'compare'), '-lc', '-Wl,--strip-debug',
             str(padded / 'pad.o'), f'-Wl,--symbol-ordering-file={padded / "order.txt"}'],
        ])
        self.assertFalse((unpadded / 'pad.s').exists())

    def test_a_function_that_moved_by_other_than_the_pad_is_rejected(self):
        self.tools.after_link = lambda layout, binary: binary.moved('main', 16) if layout == 'pad-00032' else binary
        self.assertEqual(self.rejection('--front', 0, 32, 64),
                         "pad-00032: 1 functions did not move by 32, e.g. ['main']")
        self.assertFalse((self.output / 'pad-00064').exists())

    def test_each_function_sharing_a_name_is_audited(self):
        # The pad's alignment absorbed, so one helper stayed where it was.
        for copy in (0, 1):
            with self.subTest(copy=copy):
                self.tools.after_link = lambda layout, binary, copy=copy: binary.moved('helper', -16, copy)
                self.assertEqual(self.rejection('--front', 16),
                                 "pad-00016: 1 functions did not move by 16, e.g. ['helper']")

    def test_the_relink_must_keep_the_set_of_functions(self):
        changes = {
            'a function is missing': lambda binary: binary.without('frame_dummy'),
            'a copy of a shared name is missing': lambda binary: binary.without('helper'),
            'a shared name has another copy': lambda binary: binary.adding(0x140, 't', 'helper'),
            'a function is new': lambda binary: binary.adding(0x140, 't', 'helper.cold'),
        }
        for change, apply in changes.items():
            with self.subTest(change):
                self.tools.after_link = lambda layout, binary, apply=apply: apply(binary)
                self.assertEqual(self.rejection('--front', 16), 'pad-00016: the relink changed the set of functions')

    def test_pad_zero_must_reproduce_the_reference_code(self):
        self.tools.after_link = lambda layout, binary: dataclasses.replace(binary, text=binary.text[:-1] + b'\x90')
        self.assertEqual(self.rejection('--front', 0), 'pad 0 does not reproduce the reference code')
        # A padded layout's code differs from the reference's by design.
        self.assertEqual(self.relink('--front', 16), f'pad-00016: {REFERENCE_NAMES} functions audited\n')

    def test_pads_must_be_non_negative_multiples_of_the_text_alignment(self):
        for pads in (['8'], ['-16'], ['0', '24']):
            with self.subTest(pads=pads):
                run = subprocess.run([sys.executable, str(RELINK), 'link.json', 'compare', 'out', '--front', *pads],
                                     cwd=self.root, capture_output=True, text=True, check=False)
                self.assertEqual(run.returncode, 2)
                self.assertIn(': error: pads must be non-negative multiples of 16', run.stderr)
        self.assertEqual(self.tools.commands, [])


class ShuffleTests(RelinkTestCase):
    def test_shuffled_layouts_keep_every_function(self):
        printed = self.relink('--shuffle', 3, 7)
        self.assertEqual(printed.splitlines(), [f'seed-{seed:05}: {REFERENCE_NAMES} functions audited'
                                                for seed in (3, 7)])
        for seed, command in zip((3, 7), self.links()):
            work = self.output / f'seed-{seed:05}'
            self.assertEqual(command, ['cc', '-fuse-ld=lld', 'main.o', '-o', str(work / 'compare'), '-lc',
                                       '-Wl,--strip-debug', f'-Wl,--shuffle-sections=.text*={seed}'])
            binary = self.tools.binaries[str(work / 'compare')]
            place = {name: TEXT_START + offset for offset, _, name in binary.functions}
            self.assertNotEqual(place[ASCII_RUN], TEXT_START + 0x140)
            self.assertEqual(self.manifest()[work.name], {
                'path': str(work / 'compare'),
                'text_sha256': hashlib.sha256(binary.text).hexdigest(),
                'functions': {'ascii_run': [place[ASCII_RUN]], 'copy': [place[COPY]]},
            })

    def test_a_shuffled_layout_must_keep_every_function(self):
        self.tools.after_link = lambda layout, binary: binary.without('main')
        self.assertEqual(self.rejection('--shuffle', 7), 'seed-00007: the relink changed the set of functions')


class ManifestTests(RelinkTestCase):
    def test_runs_add_to_one_manifest(self):
        self.relink('--front', 0, 16)
        self.relink('--shuffle', 5)
        self.tools.after_link = lambda layout, binary: binary.moved('main', 16)
        self.assertEqual(self.rejection('--front', 32), "pad-00032: 1 functions did not move by 32, e.g. ['main']")
        self.assertEqual(sorted(self.manifest()), ['pad-00000', 'pad-00016', 'seed-00005'])


class LinkLogTests(RelinkTestCase):
    def test_each_layout_keeps_what_its_link_printed(self):
        printed = {'pad-00016': b'ld.lld: warning: unknown -z value: pad-00016\n',
                   'seed-00003': b'ld.lld: warning: unknown -z value: seed-00003\n'}
        self.tools.linker = lambda layout: (printed.get(layout, b''), 0)
        self.relink('--front', 0, 16)
        self.relink('--shuffle', 3)
        for layout in ('pad-00000', 'pad-00016', 'seed-00003'):
            self.assertEqual((self.output / layout / 'link.log').read_bytes(), printed.get(layout, b''))

    def test_a_failed_link_stops_with_the_end_of_its_log(self):
        printed = [line for symbol in range(10) for line in (f'ld.lld: error: undefined symbol: missing_{symbol}',
                                                             '>>> referenced by main.o:(main)')]
        printed += ['ld.lld: error: too many errors emitted, stopping now (use --error-limit=0 to see all errors)',
                    'collect2: error: ld returned 1 exit status']
        failure = ''.join(line + '\n' for line in printed).encode()
        self.tools.linker = lambda layout: (failure, 1) if layout == 'pad-00032' else (b'', 0)
        log = self.output / 'pad-00032' / 'link.log'
        # The first error's two lines are only in the log.
        self.assertEqual(self.rejection('--front', 0, 32, 64),
                         '\n'.join([f'pad-00032: the link exited with status 1; the end of {log}:', *printed[2:]]))
        self.assertEqual(log.read_text().splitlines(), printed)
        self.assertFalse((self.output / 'pad-00064').exists())

    def test_a_log_that_is_not_utf8_still_shows(self):
        self.tools.linker = lambda layout: (b'ld.lld: error: cannot open caf\xe9.o: No such file or directory\n', 1)
        log = self.output / 'pad-00000' / 'link.log'
        self.assertEqual(self.rejection('--front', 0),
                         f'pad-00000: the link exited with status 1; the end of {log}:\n'
                         'ld.lld: error: cannot open caf\ufffd.o: No such file or directory')

    def test_a_link_killed_by_a_signal_says_so(self):
        self.tools.linker = lambda layout: (b'', -9)
        log = self.output / 'seed-00005' / 'link.log'
        self.assertEqual(self.rejection('--shuffle', 5), f'seed-00005: the link was killed by signal 9; {log} is empty')


REAL_LINK_TOOLS = ('cc', 'as', 'ld.lld', 'nm', 'objcopy', 'readelf')
# Ubuntu's compilers mark objects as ready for IBT and shadow stacks by
# default, and a pad that dropped those properties moved .text; mark them
# everywhere the target has them.
CET = ['-fcf-protection=full'] if platform.machine() == 'x86_64' else []


def properties(binary):
    """The GNU properties in `binary`'s notes, as readelf describes them."""
    notes = subprocess.check_output(['readelf', '--notes', str(binary)], text=True)
    return [line.strip() for line in notes.splitlines() if line.strip().startswith('Properties:')]


@unittest.skipUnless(platform.system() == 'Linux' and all(map(shutil.which, REAL_LINK_TOOLS)),
                     f'real ELF relinks need Linux with {", ".join(REAL_LINK_TOOLS)}')
class RealLinkTests(unittest.TestCase):
    """Relinks a small program with lld, as relink.py relinks compare."""

    SOURCES = {
        'a.c': 'static __attribute__((noinline)) int helper(int x) { return x * 3; }\n'
               'int a_entry(int x) { return helper(x) + 1; }\n',
        'b.c': 'int a_entry(int);\n'
               'static __attribute__((noinline)) int helper(int x) { return x - 5; }\n'
               '__attribute__((noinline, aligned(64))) int wide(int x) { return x ^ 9; }\n'
               'int main(int argc, char **argv) { (void)argv; return a_entry(helper(argc)) + wide(argc) + 3; }\n',
    }

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = pathlib.Path(directory.name)
        objects = []
        for name, source in self.SOURCES.items():
            (self.root / name).write_text(source)
            objects.append(str(self.root / name.replace('.c', '.o')))
            subprocess.run(['cc', '-O2', '-ffunction-sections', *CET, '-c', str(self.root / name),
                            '-o', objects[-1]], check=True)
        self.reference = self.root / 'program'
        # Like Rust's own links: lld, and unreferenced sections collected.
        subprocess.run([sys.executable, str(CAPTURE_LINK), '-fuse-ld=lld', '-Wl,--gc-sections', *objects,
                        '-o', str(self.reference)],
                       env={**os.environ, 'VIBE_LINK_CAPTURE': str(self.root / 'capture')}, check=True)
        subprocess.run([self.reference], check=True)

    def relink(self, *options):
        return subprocess.run([sys.executable, str(RELINK), str(self.root / 'capture' / 'link.json'),
                               str(self.reference), str(self.root / 'layouts'), *map(str, options)],
                              capture_output=True, text=True, check=False)

    def test_pads_and_shuffles_move_code_and_keep_it_working(self):
        for options in (['--front', 0, 64, 4096], ['--shuffle', 1, 2]):
            run = self.relink(*options)
            self.assertEqual(run.returncode, 0, run.stderr)
        manifest = json.loads((self.root / 'layouts' / 'manifest.json').read_text())
        self.assertEqual(sorted(manifest), ['pad-00000', 'pad-00064', 'pad-04096', 'seed-00001', 'seed-00002'])
        for entry in manifest.values():
            subprocess.run([entry['path']], check=True)
            self.assertEqual(properties(entry['path']), properties(self.reference))
        reference_text = self.root / 'reference.bin'
        subprocess.run(['objcopy', '-O', 'binary', '--only-section=.text', str(self.reference), str(reference_text)],
                       check=True)
        self.assertEqual(manifest['pad-00000']['text_sha256'], hashlib.sha256(reference_text.read_bytes()).hexdigest())
        listing = subprocess.check_output(['nm', '--defined-only', manifest['pad-00064']['path']], text=True)
        self.assertEqual(len(re.findall(r' t helper$', listing, re.MULTILINE)), 2)

    def with_captured(self, argument):
        """Adds `argument` to the captured link, as if the program had been linked with it."""
        capture = self.root / 'capture' / 'link.json'
        capture.write_text(json.dumps([*json.loads(capture.read_text()), argument]))

    def test_each_layout_keeps_the_linkers_warnings(self):
        self.with_captured('-Wl,-z,vibe234-unknown')
        run = self.relink('--front', 0, 64)
        self.assertEqual(run.returncode, 0, run.stderr)
        for layout in ('pad-00000', 'pad-00064'):
            self.assertEqual((self.root / 'layouts' / layout / 'link.log').read_text(),
                             'ld.lld: warning: unknown -z value: vibe234-unknown\n')

    def test_a_link_the_linker_refuses_stops_with_its_error(self):
        self.with_captured('-Wl,--vibe234-refused')
        run = self.relink('--front', 0)
        log = self.root / 'layouts' / 'pad-00000' / 'link.log'
        printed = log.read_text()
        self.assertIn("ld.lld: error: unknown argument '--vibe234-refused'\n", printed)
        self.assertEqual(run.returncode, 1)
        self.assertEqual(run.stderr, f'pad-00000: the link exited with status 1; the end of {log}:\n{printed}')

    def test_a_pad_finer_than_a_functions_alignment_is_rejected(self):
        run = self.relink('--front', 16)
        self.assertEqual(run.returncode, 1)
        self.assertRegex(run.stderr, r'^pad-00016: \d+ functions did not move by 16, e\.g\. ')


if __name__ == '__main__':
    unittest.main()
