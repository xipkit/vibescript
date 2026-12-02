#!/usr/bin/env python3
"""Count hardware events per call of one benchmark case, from runs at N and 3N calls.

Each binary runs `compare FIXTURE N timing` and `compare FIXTURE 3N timing`
pinned to CPU, with the events counted in user space from exec to exit; the
difference divided by 2N cancels startup, compilation and warmup. EVENT is
NAME=EVENT:UMASK[:CMASK] in hex, from Intel's event tables for the PMU that
owns the CPU (cpu_core, cpu_atom or cpu_lowpower on a hybrid part). The
events are counted together, so use no more than the PMU has counters; a
multiplexed count aborts.
"""
import argparse
import ctypes
import json
import os
import pathlib
import statistics
import struct

SYS_PERF_EVENT_OPEN = 298
DISABLED, INHERIT, EXCLUDE_KERNEL, EXCLUDE_HV, ENABLE_ON_EXEC = 1 << 0, 1 << 1, 1 << 5, 1 << 6, 1 << 12
TOTAL_TIME_ENABLED, TOTAL_TIME_RUNNING = 1 << 0, 1 << 1
LIBC = ctypes.CDLL(None, use_errno=True)


def raw_config(spec):
    """The raw config word for EVENT:UMASK[:CMASK]."""
    fields = [int(field, 16) for field in spec.split(':')]
    if not 2 <= len(fields) <= 3:
        raise ValueError(f'expected EVENT:UMASK[:CMASK], got {spec!r}')
    event, umask, cmask = (fields + [0])[:3]
    return event | umask << 8 | cmask << 24


def open_event(pid, pmu_type, config):
    """Opens a counter for `pid`'s user-space events, enabled when it execs."""
    attr = bytearray(128)
    struct.pack_into('IIQQQQQ', attr, 0, pmu_type, len(attr), config, 0, 0,
                     TOTAL_TIME_ENABLED | TOTAL_TIME_RUNNING,
                     DISABLED | INHERIT | EXCLUDE_KERNEL | EXCLUDE_HV | ENABLE_ON_EXEC)
    fd = LIBC.syscall(SYS_PERF_EVENT_OPEN, (ctypes.c_char * len(attr)).from_buffer(attr), pid, -1, -1, 0)
    if fd < 0:
        raise OSError(ctypes.get_errno(), 'perf_event_open')
    return fd


def count(argv, cpu, pmu_type, configs):
    """Runs `argv` on `cpu` and returns its user-space count of each event."""
    read_end, write_end = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(write_end)
        os.sched_setaffinity(0, [cpu])
        os.read(read_end, 1)
        devnull = os.open(os.devnull, os.O_WRONLY)
        os.dup2(devnull, 1)
        os.execv(argv[0], argv)
    os.close(read_end)
    fds = []
    try:
        fds = [open_event(pid, pmu_type, config) for config in configs]
    finally:
        os.write(write_end, b'x')
        os.close(write_end)
        _, status = os.waitpid(pid, 0)
    if status != 0:
        raise SystemExit(f'{argv[0]} exited with status {status}')
    values = []
    for fd in fds:
        value, enabled, running = struct.unpack('QQQ', os.read(fd, 24))
        os.close(fd)
        if running != enabled:
            raise SystemExit('the counters were multiplexed; count fewer events at once')
        values.append(value)
    return values


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('fixture', type=pathlib.Path, help='a JSON list holding one case')
    parser.add_argument('binaries', nargs='+', metavar='LABEL=BINARY')
    parser.add_argument('--event', action='append', required=True, metavar='NAME=EVENT:UMASK[:CMASK]')
    parser.add_argument('--cpu', type=int, required=True)
    parser.add_argument('--pmu', default='cpu_core')
    parser.add_argument('--calls', type=int, default=20000, help='N')
    parser.add_argument('--repeats', type=int, default=3, help='N/3N pairs per binary; the median is reported')
    parser.add_argument('--json', type=pathlib.Path, help='append the per-repeat counts here')
    options = parser.parse_args()
    events = [tuple(entry.split('=', 1)) for entry in options.event]
    names = [name for name, _ in events]
    configs = [raw_config(spec) for _, spec in events]
    pmu_type = int(pathlib.Path(f'/sys/bus/event_source/devices/{options.pmu}/type').read_text())
    binaries = [tuple(entry.split('=', 1)) for entry in options.binaries]
    samples = {label: [] for label, _ in binaries}
    for _ in range(options.repeats):
        for label, binary in binaries:
            argv = [str(pathlib.Path(binary).resolve()), str(options.fixture)]
            low = count(argv + [str(options.calls), 'timing'], options.cpu, pmu_type, configs)
            high = count(argv + [str(3 * options.calls), 'timing'], options.cpu, pmu_type, configs)
            samples[label].append([(h - l) / (2 * options.calls) for h, l in zip(high, low)])
    print(f'{"per call":10}' + ''.join(f'{name:>14}' for name in names))
    first = None
    for label, rows in samples.items():
        medians = [statistics.median(column) for column in zip(*rows)]
        print(f'{label:10}' + ''.join(f'{value:14,.1f}' for value in medians))
        if first is None:
            first = medians
        else:
            print(f'{"  change":10}' + ''.join(f'{value - base:+14,.1f}' for value, base in zip(medians, first)))
    if options.json:
        with options.json.open('a') as log:
            log.write(json.dumps({'fixture': str(options.fixture), 'cpu': options.cpu, 'pmu': options.pmu,
                                  'calls': options.calls, 'events': dict(events), 'binaries': dict(binaries),
                                  'samples': samples}) + '\n')


if __name__ == '__main__':
    main()
