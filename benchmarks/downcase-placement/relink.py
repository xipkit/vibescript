#!/usr/bin/env python3
"""Relink a captured ELF link so that only code placement changes.

`--front PAD...` puts PAD bytes of int3 first in .text with lld's
--symbol-ordering-file, so every function moves by exactly PAD bytes and keeps
its distance from every other; any other movement aborts. PAD 0 replays the
capture unchanged and must reproduce the reference binary's code.

`--shuffle SEED...` links each seed with lld's --shuffle-sections, a random
order of every code section, and checks that the same functions are present.

Each layout goes to OUTPUT/pad-NNNNN/compare or OUTPUT/seed-NNNNN/compare, with
debug sections stripped, and OUTPUT/manifest.json records where the code went.
Everything the linker printed for a layout, warnings included, is in link.log
beside it; a link that fails stops the run with the end of that log.
"""
import argparse
import hashlib
import json
import pathlib
import re
import subprocess

PAD_SYMBOL = 'vibe229_front_pad'
# Every .text input section is aligned to at most this, so pads of a multiple
# of it move each function by exactly the pad.
TEXT_ALIGNMENT = 16
# The scanner and the closure holding case mapping's copy loop.
WATCHED = {
    'ascii_run': re.compile(r'10vibescript4scan9ascii_run$'),
    'copy': re.compile(r'10vibescript4text4case9transforms_0B7_$'),
}
# The lines of a failed link's output to show; its link.log keeps them all.
LOG_TAIL = 20


def text_range(binary):
    """The start and end addresses of `binary`'s .text section."""
    for line in subprocess.check_output(['readelf', '-SW', str(binary)], text=True).splitlines():
        fields = line.replace('[ ', '[').split()
        if len(fields) > 5 and fields[1] == '.text':
            start, size = int(fields[3], 16), int(fields[5], 16)
            return start, start + size
    raise ValueError(f'{binary} has no .text section')


def functions(binary):
    """The addresses of each function symbol in .text, other than the pad.

    Local functions in different objects can share a name, so each name maps
    to all of its addresses, in order.
    """
    start, end = text_range(binary)
    result = {}
    listing = subprocess.check_output(['nm', '--defined-only', str(binary)], text=True)
    for fields in map(str.split, listing.splitlines()):
        if len(fields) == 3 and fields[1] in 'tTwW' and fields[2] != PAD_SYMBOL:
            address = int(fields[0], 16)
            if start <= address < end:
                result.setdefault(fields[2], []).append(address)
    return {name: sorted(addresses) for name, addresses in result.items()}


def text_bytes(binary, scratch):
    """The contents of `binary`'s .text section."""
    subprocess.run(['objcopy', '-O', 'binary', '--only-section=.text', str(binary), str(scratch)],
                   check=True)
    try:
        return scratch.read_bytes()
    finally:
        scratch.unlink()


def link(captured, binary, extra):
    """Replays the captured link into `binary`, without debug sections, adding `extra` arguments.

    The linker's output goes to link.log beside `binary`, and a failed link
    stops the run with the end of it.
    """
    command = list(captured)
    command[command.index('-o') + 1] = str(binary)
    # Debug sections are never loaded; leaving them out keeps hundreds of
    # layouts small without moving any code.
    command.append('-Wl,--strip-debug')
    log = binary.parent / 'link.log'
    with log.open('wb') as output:
        status = subprocess.run(['cc', *command, *extra], stdout=output, stderr=subprocess.STDOUT,
                                check=False).returncode
    if status:
        reason = f'was killed by signal {-status}' if status < 0 else f'exited with status {status}'
        tail = log.read_text(encoding='utf-8', errors='replace').splitlines()[-LOG_TAIL:]
        if not tail:
            raise SystemExit(f'{binary.parent.name}: the link {reason}; {log} is empty')
        raise SystemExit('\n'.join([f'{binary.parent.name}: the link {reason}; the end of {log}:', *tail]))


def front(captured, work, pad):
    """Links with `pad` bytes ahead of all code."""
    binary = work / 'compare'
    extra = []
    if pad:
        # The linker keeps an x86 feature such as IBT or shadow stacks only if
        # every object claims it. A pad without this note, which claims them
        # all, would drop .note.gnu.property from a program whose objects all
        # claim one, and the code after it would move.
        (work / 'pad.s').write_text(
            f'.section .text.{PAD_SYMBOL},"axR",@progbits\n.p2align 4\n.globl {PAD_SYMBOL}\n'
            f'{PAD_SYMBOL}:\n.fill {pad},1,0xcc\n'
            '.section .note.gnu.property,"a",@note\n.p2align 3\n'
            # NT_GNU_PROPERTY_TYPE_0 holding GNU_PROPERTY_X86_FEATURE_1_AND.
            '.long 4, 16, 5\n.asciz "GNU"\n.long 0xc0000002, 4, 0xffffffff\n.p2align 3\n')
        subprocess.run(['as', str(work / 'pad.s'), '-o', str(work / 'pad.o')], check=True)
        (work / 'order.txt').write_text(PAD_SYMBOL + '\n')
        extra = [str(work / 'pad.o'), f'-Wl,--symbol-ordering-file={work / "order.txt"}']
    link(captured, binary, extra)
    return binary


def shuffle(captured, work, seed):
    """Links with every code section in an order chosen by `seed`."""
    binary = work / 'compare'
    link(captured, binary, [f'-Wl,--shuffle-sections=.text*={seed}'])
    return binary


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('link', type=pathlib.Path, help="capture_link.py's link.json")
    parser.add_argument('reference', type=pathlib.Path, help='the binary the captured link produced')
    parser.add_argument('output', type=pathlib.Path)
    kinds = parser.add_mutually_exclusive_group(required=True)
    kinds.add_argument('--front', type=int, nargs='+', metavar='PAD')
    kinds.add_argument('--shuffle', type=int, nargs='+', metavar='SEED')
    options = parser.parse_args()
    if options.front and any(pad < 0 or pad % TEXT_ALIGNMENT for pad in options.front):
        parser.error(f'pads must be non-negative multiples of {TEXT_ALIGNMENT}')
    captured = json.loads(options.link.read_text())
    original = functions(options.reference)
    output = options.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    manifest_path = output / 'manifest.json'
    manifest = json.loads(manifest_path.read_text()) if manifest_path.exists() else {}
    kind = 'pad' if options.front else 'seed'
    for value in options.front or options.shuffle:
        work = output / f'{kind}-{value:05}'
        work.mkdir(exist_ok=True)
        binary = front(captured, work, value) if options.front else shuffle(captured, work, value)
        placed = functions(binary)
        if {name: len(a) for name, a in placed.items()} != {name: len(a) for name, a in original.items()}:
            raise SystemExit(f'{work.name}: the relink changed the set of functions')
        if options.front:
            stray = sorted(name for name in original
                           if any(new - old != value for new, old in zip(placed[name], original[name])))
            if stray:
                raise SystemExit(f'{work.name}: {len(stray)} functions did not move by {value}, e.g. {stray[:3]}')
        text = text_bytes(binary, work / 'text.bin')
        if options.front and value == 0 and text != text_bytes(options.reference, output / 'reference-text.bin'):
            raise SystemExit('pad 0 does not reproduce the reference code')
        manifest[work.name] = {
            'path': str(binary),
            'text_sha256': hashlib.sha256(text).hexdigest(),
            'functions': {label: [address for name, addresses in placed.items() if pattern.search(name)
                                  for address in addresses]
                          for label, pattern in WATCHED.items()},
        }
        print(f'{work.name}: {len(placed)} functions audited', flush=True)
    manifest_path.write_text(json.dumps(manifest, indent=2, sort_keys=True) + '\n')


if __name__ == '__main__':
    main()
