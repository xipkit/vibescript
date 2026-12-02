"""Tests for counters.py's event encoding and counting, with a stand-in for the child and perf_event_open."""
import errno
import os
import struct
import unittest
from unittest.mock import patch

import counters

CHILD = 4242


class Kernel:
    """Stands in for the forked child and perf_event_open. Each event opened
    is a pipe holding its final value, time enabled and time running."""

    def __init__(self, counts, status=0, refuse=False):
        self.events = []
        for count in counts:
            read_end, write_end = os.pipe()
            os.write(write_end, struct.pack('QQQ', *count))
            os.close(write_end)
            self.events.append(read_end)
        self.status = status
        self.refuse = refuse
        self.opened = []
        self.waits = []
        self.read_end, self.write_end = os.pipe()
        # The child's copy of the pipe, which tells when it was released.
        self.child_end = os.dup(self.read_end)
        os.set_blocking(self.child_end, False)
        self.unopened = list(self.events)

    def close(self):
        os.close(self.child_end)
        # counters.py closes the events it reads.
        for fd in self.unopened:
            os.close(fd)

    def released(self):
        """What the child has read from the pipe: None while it still waits."""
        try:
            return os.read(self.child_end, 1)
        except BlockingIOError:
            return None

    def pipe(self):
        return self.read_end, self.write_end

    def fork(self):
        return CHILD

    def syscall(self, number, attr, pid, cpu, group, flags):
        self.opened.append({'number': number, 'attr': bytes(attr), 'pid': pid, 'cpu': cpu, 'group': group,
                            'flags': flags, 'released': self.released()})
        if self.refuse:
            return -1
        return self.unopened.pop(0)

    def waitpid(self, pid, options):
        if pid != CHILD:
            raise AssertionError(f'waited for {pid}')
        self.waits.append(options)
        return pid, self.status


class RawConfigTests(unittest.TestCase):
    def test_event_umask_and_counter_mask(self):
        self.assertEqual(counters.raw_config('c0:00'), 0xc0)
        self.assertEqual(counters.raw_config('3c:00'), 0x3c)
        self.assertEqual(counters.raw_config('a2:08'), 0x08a2)
        self.assertEqual(counters.raw_config('c2:02:01'), 0x010002c2)

    def test_other_specs_are_refused(self):
        for spec in ('c0', 'c0:00:01:02'):
            with self.subTest(spec=spec), self.assertRaisesRegex(ValueError, 'expected EVENT:UMASK'):
                counters.raw_config(spec)
        for spec in ('zz:00', ''):
            with self.subTest(spec=spec), self.assertRaisesRegex(ValueError, 'base 16'):
                counters.raw_config(spec)


class CountTests(unittest.TestCase):
    def count(self, kernel, configs):
        self.addCleanup(kernel.close)
        with patch.object(counters.os, 'pipe', kernel.pipe), patch.object(counters.os, 'fork', kernel.fork), \
                patch.object(counters.os, 'waitpid', kernel.waitpid), patch.object(counters, 'LIBC', kernel):
            return counters.count(['/bench/compare', 'case.json', '20000', 'timing'], 2, 4, configs)

    def test_each_event_counts_the_child_and_its_threads_from_exec(self):
        kernel = Kernel([(1_000_000, 50, 50), (2_000, 50, 50)])
        self.assertEqual(self.count(kernel, [0xc0, 0x3c]), [1_000_000, 2_000])
        self.assertEqual(len(kernel.opened), 2)
        for opened, config in zip(kernel.opened, (0xc0, 0x3c)):
            self.assertEqual((opened['number'], opened['pid'], opened['cpu'], opened['group'], opened['flags']),
                             (counters.SYS_PERF_EVENT_OPEN, CHILD, -1, -1, 0))
            fields = struct.unpack_from('IIQQQQQ', opened['attr'])
            self.assertEqual(fields, (4, 128, config, 0, 0,
                                      counters.TOTAL_TIME_ENABLED | counters.TOTAL_TIME_RUNNING,
                                      counters.DISABLED | counters.INHERIT | counters.EXCLUDE_KERNEL
                                      | counters.EXCLUDE_HV | counters.ENABLE_ON_EXEC))
            # The child execs only once every event is open.
            self.assertIsNone(opened['released'])
        self.assertEqual(kernel.released(), b'x')
        self.assertEqual(kernel.waits, [0])

    def test_multiplexed_counters_stop_the_count(self):
        kernel = Kernel([(1_000_000, 50, 50), (2_000, 50, 40)])
        with self.assertRaises(SystemExit) as stopped:
            self.count(kernel, [0xc0, 0x3c])
        self.assertEqual(stopped.exception.code, 'the counters were multiplexed; count fewer events at once')

    def test_a_failing_child_stops_the_count(self):
        kernel = Kernel([(1_000_000, 50, 50)], status=256)
        with self.assertRaises(SystemExit) as stopped:
            self.count(kernel, [0xc0])
        self.assertEqual(stopped.exception.code, '/bench/compare exited with status 256')

    def test_a_refused_event_still_releases_and_reaps_the_child(self):
        kernel = Kernel([], refuse=True)
        with patch.object(counters.ctypes, 'get_errno', return_value=errno.EACCES), \
                self.assertRaises(OSError) as raised:
            self.count(kernel, [0xc0])
        self.assertEqual(raised.exception.errno, errno.EACCES)
        self.assertEqual(kernel.released(), b'x')
        self.assertEqual(kernel.waits, [0])


if __name__ == '__main__':
    unittest.main()
