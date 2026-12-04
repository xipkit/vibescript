#!/usr/bin/env python3
"""Relink captured Mach-O objects, auditing isolated and whole-code movement."""
import argparse
from collections import Counter
import json
import pathlib
import re
import subprocess

AUDIT_DISPLACEMENT_LIMIT = 8
AUDIT_SAMPLE_LIMIT = 5
# The lines of a failed link's output to show; its link.log keeps them all.
LOG_TAIL = 20


def symbols(binary):
    """Return {name: (address, kind)} from `nm -n` for the given Mach-O binary."""
    result = {}
    for line in subprocess.check_output(['nm', '-n', str(binary)], text=True).splitlines():
        fields = line.split()
        if len(fields) == 3:
            address, kind, name = fields
            result[name] = (int(address, 16), kind)
    return result


def text_addresses(table):
    """Return shifted text symbol addresses, excluding the Mach-O header."""
    addresses = {s: addr for s, (addr, kind) in table.items()
                 if kind.lower() == 't' and s != '__mh_execute_header'}
    if not addresses:
        raise ValueError('expected at least one text symbol to audit')
    return addresses


def write_padding(work, pads, order):
    """Assemble padding symbols and write the linker order file."""
    assembly = '.section __TEXT,__text,regular,pure_instructions\n'
    for name, length in pads:
        assembly += f'.p2align 2\n.globl {name}\n.no_dead_strip {name}\n{name}:\n'
        if length > 0:
            assembly += f'.rept {length // 4}\nnop\n.endr\n'
    assembly += '.subsections_via_symbols\n'
    (work / 'pad.s').write_text(assembly)
    (work / 'order.txt').write_text('\n'.join(order) + '\n')
    subprocess.run(['cc', '-c', '-arch', 'arm64', '-mmacosx-version-min=11.0.0',
                    str(work / 'pad.s'), '-o', str(work / 'pad.o')], check=True)


def run_link(command, work):
    """Runs `cc` with the link `command`, keeping everything it prints in `work`/link.log.

    A failed link raises RuntimeError with the end of that log.
    """
    log = work / 'link.log'
    with log.open('wb') as output:
        status = subprocess.run(['cc', *command], stdout=output, stderr=subprocess.STDOUT, check=False).returncode
    if status:
        reason = f'was killed by signal {-status}' if status < 0 else f'exited with status {status}'
        tail = log.read_text(encoding='utf-8', errors='replace').splitlines()[-LOG_TAIL:]
        if not tail:
            raise RuntimeError(f'the link {reason}; {log} is empty')
        raise RuntimeError('\n'.join([f'the link {reason}; the end of {log}:', *tail]))


def audit_step(mode, current, prior, selected, front_step):
    """Verify exact symbol displacement against the preceding placement."""
    differences = {s: current[s][0] - prior[s][0] for s in current}
    if mode == 'local':
        audited = differences
        unexpected = {s: d for s, d in audited.items() if d != (4 if s == selected else 0)}
    else:
        # Check the actual increment; reject linker alignment rounding.
        audited = {s: d for s, d in differences.items()
                   if (current[s][1].lower() == 't' or prior[s][1].lower() == 't')
                   and s != '__mh_execute_header'}
        unexpected = {s: d for s, d in audited.items() if d != front_step}
    if not unexpected:
        return
    if mode == 'local':
        expectation = f'expected 4 bytes for {selected}, 0 otherwise'
        ordered = sorted(unexpected, key=lambda s: (s != selected, current[s][0], s))
    else:
        expectation = f'expected {front_step} bytes'
        ordered = sorted(unexpected, key=lambda s: (current[s][0], s))
    counts = sorted(Counter(audited.values()).items(), key=lambda item: (-item[1], item[0]))
    shown_counts = ', '.join(f'{shift}: {count}' for shift, count in counts[:AUDIT_DISPLACEMENT_LIMIT])
    if len(counts) > AUDIT_DISPLACEMENT_LIMIT:
        shown_counts += f' (+{len(counts) - AUDIT_DISPLACEMENT_LIMIT} more)'
    shown_samples = ', '.join(f'{s} ({unexpected[s]})' for s in ordered[:AUDIT_SAMPLE_LIMIT])
    if len(ordered) > AUDIT_SAMPLE_LIMIT:
        shown_samples += f' (+{len(ordered) - AUDIT_SAMPLE_LIMIT} more)'
    raise ValueError(
        f'{mode} placement audit failed: {len(unexpected)}/{len(audited)} unexpected ({expectation}); '
        f'observed displacements (bytes): {shown_counts}; sample: {shown_samples}'
    )


def run(link, reference, output, count=32, front_step=16, front_only=False):
    """Relink across audited placements and emit `variants.json` for `measure.py`."""
    if not isinstance(count, int) or isinstance(count, bool) or not 1 <= count <= 256:
        raise ValueError('count must be 1..256')
    if not isinstance(front_step, int) or isinstance(front_step, bool) or front_step <= 0 or front_step % 4 != 0:
        raise ValueError('front_step must be a positive multiple of 4')
    link = pathlib.Path(link)
    reference = pathlib.Path(reference)
    output = pathlib.Path(output)
    args = json.loads(link.read_text())
    original = symbols(reference)
    selected = None
    if not front_only:
        matches = [s for s in original if re.search(r'json6writer10write_text$', s)]
        if len(matches) != 1:
            raise ValueError(f'expected one write_text symbol: {matches}')
        selected = matches[0]
    output.mkdir(parents=True, exist_ok=True)
    variants = {}
    modes = ['front'] if front_only else ['local', 'front']
    for mode in modes:
        prior = None
        for index in range(1, count + 1):
            work = output / f'{mode}-{index:02}'
            work.mkdir(exist_ok=True)
            size = 4 * index if mode == 'local' else front_step * index
            pads = [('_vibe199_pad_a', size)]
            order = ['_vibe199_pad_a']
            if mode == 'local':
                pads.append(('_vibe199_pad_b', 4 * (count + 32) - size))
                order.extend([selected, '_vibe199_pad_b'])
            write_padding(work, pads, order)
            binary = work / reference.name
            command = args.copy()
            command[command.index('-o') + 1] = str(binary)
            command += [str(work / 'pad.o'), '-Wl,-order_file,' + str(work / 'order.txt')]
            run_link(command, work)
            current = {s: v for s, v in symbols(binary).items() if not s.startswith('_vibe199_')}
            if current.keys() != original.keys() or any(current[s][1] != original[s][1] for s in current):
                raise ValueError('relink changed symbol inventory')
            text = text_addresses(current)
            if prior is not None:
                audit_step(mode, current, prior, selected, front_step)
            prior = current
            address_key, address_value = (('text_address', min(text.values()))
                                          if front_only else ('address', current[selected][0]))
            variants[f'{mode}/{index:02}'] = {
                'path': str(binary), address_key: address_value, 'pad_bytes': size,
            }
        print(f'{output.name}: {mode}, {count} placements audited', flush=True)
    (output / 'variants.json').write_text(json.dumps(variants, indent=2) + '\n')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('link', type=pathlib.Path)
    parser.add_argument('reference', type=pathlib.Path)
    parser.add_argument('output', type=pathlib.Path)
    parser.add_argument('--count', type=int, default=32)
    parser.add_argument('--front-step', type=int, default=16,
                        help='instruction-aligned front-pad stride in bytes (positive multiple of 4)')
    parser.add_argument('--front-only', action='store_true',
                        help='run only the whole-code front-padding sweep without a JSON writer symbol')
    options = parser.parse_args()
    if not 1 <= options.count <= 256:
        parser.error('count must be 1..256')
    if options.front_step <= 0 or options.front_step % 4 != 0:
        parser.error('front-step must be a positive multiple of 4')
    run(options.link.resolve(), options.reference.resolve(), options.output.resolve(),
        options.count, options.front_step, front_only=options.front_only)
