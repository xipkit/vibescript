#!/usr/bin/env python3
"""Time builds at matched layouts on one pinned CPU.

Each VARIANT is LABEL=DIR, a relink.py output directory. Layouts run in a
seeded random order. For each layout and fixture, every round runs the
variants forward and then backward (ABBA for two), one `compare` process per
sample, so a steady drift through the round weighs on every variant alike;
odd rounds start from the other end. The digest, steps and tracked memory of
each case must agree across every variant and layout.
Every sample is appended to OUTPUT as a JSON line.
"""
import argparse
import json
import os
import pathlib
import random
import subprocess
import time

FIELDS = ('digest', 'steps', 'tracked_peak_bytes', 'tracked_retained_bytes')


def layouts(spec):
    """Parses `START:STOP:STEP` or a comma-separated list."""
    if ':' in spec:
        start, stop, step = map(int, spec.split(':'))
        return list(range(start, stop, step))
    return [int(value) for value in spec.split(',')]


def order(variants, round_number):
    """The variants forward then backward, reversed on odd rounds."""
    sequence = variants if round_number % 2 == 0 else variants[::-1]
    return sequence + sequence[::-1]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('output', type=pathlib.Path)
    parser.add_argument('variants', nargs='+', metavar='LABEL=DIR')
    parser.add_argument('--kind', choices=['pad', 'seed'], required=True, help='front pads or shuffle seeds')
    parser.add_argument('--layouts', type=layouts, required=True, metavar='START:STOP:STEP|LIST')
    parser.add_argument('--fixture', type=pathlib.Path, action='append', required=True)
    parser.add_argument('--cpu', type=int, required=True)
    parser.add_argument('--calls', type=int, default=40000, help='timed calls per process')
    parser.add_argument('--rounds', type=int, default=2)
    parser.add_argument('--seed', type=int, default=229)
    options = parser.parse_args()
    variants = [tuple(entry.split('=', 1)) for entry in options.variants]
    if len({label for label, _ in variants}) != len(variants):
        parser.error('variant labels must be unique')
    sequence = list(options.layouts)
    random.Random(options.seed).shuffle(sequence)
    signatures = {}
    with options.output.open('a') as log:
        for layout in sequence:
            for fixture in options.fixture:
                for round_number in range(options.rounds):
                    for label, directory in order(variants, round_number):
                        binary = pathlib.Path(directory) / f'{options.kind}-{layout:05}' / 'compare'
                        run = subprocess.run(
                            ['taskset', '-c', str(options.cpu), str(binary), str(fixture), str(options.calls), 'timing'],
                            check=True, stdout=subprocess.PIPE, text=True)
                        for record in map(json.loads, run.stdout.splitlines()):
                            signature = [record[field] for field in FIELDS]
                            expected = signatures.setdefault(record['name'], signature)
                            if signature != expected:
                                raise SystemExit(f'{label} {options.kind} {layout} {record["name"]}: '
                                                 f'accounting {signature} differs from {expected}')
                            log.write(json.dumps({
                                'kind': options.kind, 'layout': layout, 'label': label, 'case': record['name'],
                                'round': round_number, 'cpu': options.cpu, 'calls': options.calls,
                                'ns': record['ns_per_call'], 'load': os.getloadavg()[0], 'time': time.time(),
                            }) + '\n')
            log.flush()


if __name__ == '__main__':
    main()
