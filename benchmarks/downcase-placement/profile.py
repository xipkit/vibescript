#!/usr/bin/env python3
"""Attribute one hardware event to the functions of a benchmark binary.

Each binary runs at N and 3N calls pinned to CPU, without address space
randomization, while the kernel samples the event's instruction pointer every
PERIOD occurrences. The difference between the two runs, scaled by
PERIOD / 2N, estimates the event per call in each function and in each
64-byte line of code. Samples outside the binary, in the C library or the
vDSO, are reported as such. The kernel throttles sampling above
kernel.perf_event_max_sample_rate, so choose a PERIOD that stays below it.
"""
import argparse
import bisect
import collections
import ctypes
import json
import mmap
import os
import pathlib
import struct
import subprocess
import time

from counters import EXCLUDE_HV, EXCLUDE_KERNEL, DISABLED, ENABLE_ON_EXEC, LIBC, SYS_PERF_EVENT_OPEN, raw_config

ADDR_NO_RANDOMIZE = 0x0040000
# Where Linux loads a position-independent executable on x86_64 when
# randomization is off.
PIE_BASE = 0x555555554000
SAMPLE_IP = 1 << 0
RECORD_LOST, RECORD_SAMPLE = 2, 9
DATA_HEAD, DATA_TAIL = 1024, 1032
# Within the default kernel.perf_event_mlock_kb; the parent drains the ring
# while the child runs.
RING_PAGES = 128


def ring_bytes(ring, offset, length):
    """`length` bytes of the ring's data area from `offset`, across its end if need be."""
    size = RING_PAGES * mmap.PAGESIZE
    begin = offset % size
    first = min(length, size - begin)
    data = ring[mmap.PAGESIZE + begin:mmap.PAGESIZE + begin + first]
    return data + ring[mmap.PAGESIZE:mmap.PAGESIZE + length - first]


def sample(argv, cpu, pmu_type, config, period):
    """Runs `argv` on `cpu` and returns the instruction pointers sampled."""
    read_end, write_end = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(write_end)
        os.sched_setaffinity(0, [cpu])
        LIBC.personality(ADDR_NO_RANDOMIZE)
        os.read(read_end, 1)
        devnull = os.open(os.devnull, os.O_WRONLY)
        os.dup2(devnull, 1)
        os.execv(argv[0], argv)
    os.close(read_end)
    attr = bytearray(128)
    # The kernel refuses to map the buffer of an inherited per-task event, so
    # only the process's main thread is sampled.
    struct.pack_into('IIQQQQQ', attr, 0, pmu_type, len(attr), config, period, SAMPLE_IP, 0,
                     DISABLED | EXCLUDE_KERNEL | EXCLUDE_HV | ENABLE_ON_EXEC)
    fd = LIBC.syscall(SYS_PERF_EVENT_OPEN, (ctypes.c_char * len(attr)).from_buffer(attr), pid, -1, -1, 0)
    if fd < 0:
        os.close(write_end)
        os.waitpid(pid, 0)
        raise OSError(ctypes.get_errno(), 'perf_event_open')
    ring = mmap.mmap(fd, (RING_PAGES + 1) * mmap.PAGESIZE)
    os.write(write_end, b'x')
    os.close(write_end)
    ips, lost, tail = [], 0, 0
    while True:
        done, status = os.waitpid(pid, os.WNOHANG)
        head = struct.unpack_from('Q', ring, DATA_HEAD)[0]
        while tail < head:
            kind, _, length = struct.unpack('IHH', ring_bytes(ring, tail, 8))
            record = ring_bytes(ring, tail, length)
            if kind == RECORD_SAMPLE:
                ips.append(struct.unpack_from('Q', record, 8)[0])
            elif kind == RECORD_LOST:
                lost += struct.unpack_from('Q', record, 16)[0]
            tail += length
        struct.pack_into('Q', ring, DATA_TAIL, tail)
        if done:
            break
        time.sleep(0.002)
    ring.close()
    os.close(fd)
    if status != 0:
        raise SystemExit(f'{argv[0]} exited with status {status}')
    if lost:
        raise SystemExit(f'{lost} samples were lost; raise the period')
    return collections.Counter(ips)


def symbols(binary):
    """The binary's function symbols, sorted by address, and its .text range."""
    listing = subprocess.check_output(['nm', '-n', '--defined-only', str(binary)], text=True)
    starts, names = [], []
    for fields in map(str.split, listing.splitlines()):
        if len(fields) == 3 and fields[1] in 'tTwW':
            starts.append(int(fields[0], 16))
            names.append(fields[2])
    for line in subprocess.check_output(['readelf', '-SW', str(binary)], text=True).splitlines():
        fields = line.replace('[ ', '[').split()
        if len(fields) > 5 and fields[1] == '.text':
            start = int(fields[3], 16)
            return starts, names, (start, start + int(fields[5], 16))
    raise ValueError(f'{binary} has no .text section')


def attribute(ips, binary):
    """Sample counts by function and by 64-byte line of code."""
    starts, names, (text_start, text_end) = symbols(binary)
    functions, lines = collections.Counter(), collections.Counter()
    for ip, samples in ips.items():
        address = ip - PIE_BASE
        if not text_start <= address < text_end:
            functions['(outside the binary)'] += samples
            continue
        functions[names[bisect.bisect_right(starts, address) - 1]] += samples
        lines[address & ~63] += samples
    return functions, lines


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('fixture', type=pathlib.Path, help='a JSON list holding one case')
    parser.add_argument('binaries', nargs='+', metavar='LABEL=BINARY')
    parser.add_argument('--event', required=True, metavar='NAME=EVENT:UMASK[:CMASK]')
    parser.add_argument('--period', type=int, required=True)
    parser.add_argument('--cpu', type=int, required=True)
    parser.add_argument('--pmu', default='cpu_core')
    parser.add_argument('--calls', type=int, default=100000, help='N')
    parser.add_argument('--top', type=int, default=12)
    parser.add_argument('--json', type=pathlib.Path, help='append the per-call estimates here')
    options = parser.parse_args()
    name, spec = options.event.split('=', 1)
    pmu_type = int(pathlib.Path(f'/sys/bus/event_source/devices/{options.pmu}/type').read_text())
    scale = options.period / (2 * options.calls)
    for label, binary in (entry.split('=', 1) for entry in options.binaries):
        binary = pathlib.Path(binary).resolve()
        runs = [sample([str(binary), str(options.fixture), str(calls), 'timing'],
                       options.cpu, pmu_type, raw_config(spec), options.period)
                for calls in (options.calls, 3 * options.calls)]
        difference = runs[1]
        difference.subtract(runs[0])
        functions, lines = attribute(difference, binary)
        print(f'== {label}: {name} {sum(functions.values()) * scale:,.0f} per call')
        for function, samples in functions.most_common(options.top):
            print(f'  {samples * scale:10,.0f}  {function[:110]}')
        print('  by 64-byte line:')
        for line, samples in lines.most_common(options.top):
            print(f'  {samples * scale:10,.0f}  {line:#x}')
        if options.json:
            with options.json.open('a') as log:
                log.write(json.dumps({'label': label, 'binary': str(binary), 'event': {name: spec},
                                      'cpu': options.cpu, 'calls': options.calls, 'period': options.period,
                                      'functions': {f: s * scale for f, s in functions.items()}}) + '\n')


if __name__ == '__main__':
    main()
