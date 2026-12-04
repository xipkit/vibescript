"""Tests for profile.py's sample ring reader and its attribution of samples to functions.

The ring tests stand in for the forked child, perf_event_open and the
kernel's writes to the mapped ring, so they run anywhere.
"""
import collections
import errno
import mmap
import os
import struct
import unittest
from unittest.mock import patch

import counters
import profile

CHILD = 4242
RING_SIZE = profile.RING_PAGES * mmap.PAGESIZE
PERF_RECORD_THROTTLE = 5


def sample_record(ip):
    return struct.pack('IHHQ', profile.RECORD_SAMPLE, 0, 16, ip)


def lost_record(count):
    return struct.pack('IHHQQ', profile.RECORD_LOST, 0, 24, 1, count)


def throttle_record():
    return struct.pack('IHHQQQ', PERF_RECORD_THROTTLE, 0, 32, 123456789, 1, 1)


class Ring(bytearray):
    """The mapped ring: a page holding the head and tail, then the records."""
    closed = False

    def close(self):
        self.closed = True


class Kernel:
    """Stands in for the forked child, perf_event_open and the ring's writer.

    Each poll of the child writes the next batch of records into the ring and
    the last batch is written as the child exits, so the reader must drain
    the ring once more after the child is gone. Like the kernel, it never
    writes over records the reader has not released through the ring's tail.
    """

    def __init__(self, batches, status=0, refuse=False):
        self.batches = list(batches)
        self.status = status
        self.refuse = refuse
        self.ring = Ring((profile.RING_PAGES + 1) * mmap.PAGESIZE)
        self.head = 0
        self.waits = []
        self.opened = None
        self.fd = None
        self.read_end, self.write_end = os.pipe()
        # The child's copy of the pipe, which tells when it was released.
        self.child_end = os.dup(self.read_end)
        os.set_blocking(self.child_end, False)

    def close(self):
        os.close(self.child_end)

    def released(self):
        """What the child has read from the pipe: None while it still waits, b'' if the pipe closed."""
        try:
            return os.read(self.child_end, 1)
        except BlockingIOError:
            return None

    def pipe(self):
        return self.read_end, self.write_end

    def fork(self):
        return CHILD

    def syscall(self, number, attr, pid, cpu, group, flags):
        self.opened = {'number': number, 'attr': bytes(attr), 'pid': pid, 'cpu': cpu, 'group': group,
                       'flags': flags, 'released': self.released()}
        if self.refuse:
            return -1
        self.fd = os.open(os.devnull, os.O_RDONLY)
        return self.fd

    def mmap(self, fd, length):
        if fd != self.fd or length != len(self.ring):
            raise AssertionError(f'mapped {length} bytes of {fd}')
        return self.ring

    def waitpid(self, pid, options):
        if pid != CHILD:
            raise AssertionError(f'waited for {pid}')
        self.waits.append(options)
        if options == 0:
            return pid, self.status
        if self.batches:
            for record in self.batches.pop(0):
                self.write(record)
        return (pid, self.status) if not self.batches else (0, 0)

    def write(self, record):
        tail = struct.unpack_from('Q', self.ring, profile.DATA_TAIL)[0]
        if self.head + len(record) - tail > RING_SIZE:
            raise AssertionError('the reader left no room for the next record')
        start = self.head % RING_SIZE
        first = min(len(record), RING_SIZE - start)
        self.ring[mmap.PAGESIZE + start:mmap.PAGESIZE + start + first] = record[:first]
        self.ring[mmap.PAGESIZE:mmap.PAGESIZE + len(record) - first] = record[first:]
        self.head += len(record)
        struct.pack_into('Q', self.ring, profile.DATA_HEAD, self.head)


class SampleTests(unittest.TestCase):
    def sample(self, kernel):
        self.addCleanup(kernel.close)
        with patch.object(profile.os, 'pipe', kernel.pipe), patch.object(profile.os, 'fork', kernel.fork), \
                patch.object(profile.os, 'waitpid', kernel.waitpid), patch.object(profile, 'LIBC', kernel), \
                patch.object(profile.mmap, 'mmap', kernel.mmap), patch.object(profile.time, 'sleep'):
            return profile.sample(['/bench/compare', 'case.json', '100000', 'timing'], 3, 4, 0x3c, 100003)

    def test_ring_bytes_continue_from_the_start_of_the_ring(self):
        ring = bytearray(b'\xee' * mmap.PAGESIZE + bytes(offset % 251 for offset in range(RING_SIZE)))
        data = ring[mmap.PAGESIZE:]
        self.assertEqual(profile.ring_bytes(ring, 8, 8), data[8:16])
        self.assertEqual(profile.ring_bytes(ring, RING_SIZE - 4, 8), data[-4:] + data[:4])
        self.assertEqual(profile.ring_bytes(ring, 2 * RING_SIZE - 16, 24), data[-16:] + data[:8])
        self.assertEqual(profile.ring_bytes(ring, 3 * RING_SIZE + 16, 8), data[16:24])

    def test_samples_are_read_as_the_ring_wraps(self):
        # Two and a bit times round the ring, whatever the page size, with
        # records profile.py skips.
        count = 2 * RING_SIZE // len(sample_record(0)) + 2000
        ips = [profile.PIE_BASE + 0x1000 + 64 * (index % 50) for index in range(count)]
        records = [sample_record(ip) for ip in ips]
        for index in range(9000, len(records), 9000):
            records.insert(index, throttle_record())
        kernel = Kernel([records[start:start + 6000] for start in range(0, len(records), 6000)])
        self.assertEqual(self.sample(kernel), collections.Counter(ips))
        self.assertGreater(kernel.head, 2 * RING_SIZE)
        self.assertTrue(kernel.ring.closed)

    def test_lost_samples_are_counted_across_the_wrap(self):
        # The lost record starts 16 bytes before the end of the ring, so its
        # count is in the ring's first 8 bytes.
        before = RING_SIZE // 16 - 1
        kernel = Kernel([[sample_record(profile.PIE_BASE)] * (before // 2),
                         [sample_record(profile.PIE_BASE)] * (before - before // 2),
                         [lost_record(7)], [sample_record(profile.PIE_BASE)] * 3])
        with self.assertRaises(SystemExit) as stopped:
            self.sample(kernel)
        self.assertEqual(stopped.exception.code, '7 samples were lost; raise the period')
        self.assertEqual(kernel.head, RING_SIZE + 8 + 3 * 16)

    def test_the_event_samples_the_childs_user_space_ip_from_exec(self):
        kernel = Kernel([[sample_record(profile.PIE_BASE + 0x40)]])
        self.assertEqual(self.sample(kernel), collections.Counter({profile.PIE_BASE + 0x40: 1}))
        opened = kernel.opened
        self.assertEqual((opened['number'], opened['pid'], opened['cpu'], opened['group'], opened['flags']),
                         (counters.SYS_PERF_EVENT_OPEN, CHILD, -1, -1, 0))
        self.assertEqual(len(opened['attr']), 128)
        pmu_type, size, config, period, sample_type, read_format, flags = struct.unpack_from('IIQQQQQ',
                                                                                             opened['attr'])
        self.assertEqual((pmu_type, size, config, period, sample_type, read_format), (4, 128, 0x3c, 100003,
                                                                                    profile.SAMPLE_IP, 0))
        # The kernel refuses to map an inherited event's ring.
        self.assertEqual(flags, counters.DISABLED | counters.EXCLUDE_KERNEL | counters.EXCLUDE_HV
                         | counters.ENABLE_ON_EXEC)
        self.assertEqual(opened['attr'][48:], bytes(80))
        # The child execs only once the event is open.
        self.assertIsNone(opened['released'])
        self.assertEqual(kernel.released(), b'x')

    def test_a_failing_child_stops_the_profile(self):
        kernel = Kernel([[sample_record(profile.PIE_BASE)]], status=256)
        with self.assertRaises(SystemExit) as stopped:
            self.sample(kernel)
        self.assertEqual(stopped.exception.code, '/bench/compare exited with status 256')

    def test_a_refused_event_reaps_the_child(self):
        kernel = Kernel([], refuse=True)
        with patch.object(profile.ctypes, 'get_errno', return_value=errno.EACCES), \
                self.assertRaises(OSError) as raised:
            self.sample(kernel)
        self.assertEqual(raised.exception.errno, errno.EACCES)
        self.assertEqual(kernel.waits, [0])
        self.assertEqual(kernel.released(), b'')


# nm -n and readelf -SW for a small program lld linked: .text runs from
# 0x1680 to 0x17ee, and the two helpers are local functions from different
# objects.
SYMBOLS = """\
00000000000002c4 r __abi_tag
0000000000000578 R _IO_stdin_used
00000000000005b8 r __FRAME_END__
0000000000001680 T _start
00000000000016b0 t deregister_tm_clones
00000000000016e0 t register_tm_clones
0000000000001720 t __do_global_dtors_aux
0000000000001770 t frame_dummy
0000000000001780 t helper
0000000000001790 T a_entry
00000000000017a0 t helper
00000000000017c0 T wide
00000000000017d0 T main
00000000000017f0 t _init
000000000000180c t _fini
0000000000002820 d __do_global_dtors_aux_fini_array_entry
00000000000039b8 D __data_start
00000000000039b8 W data_start
"""
SECTION_HEADERS = """\
  [Nr] Name              Type            Address          Off    Size   ES Flg Lk Inf Al
  [ 0]                   NULL            0000000000000000 000000 000000 00      0   0  0
  [13] .eh_frame         PROGBITS        00000000000005b8 0005b8 0000a0 00   A  0   0  8
  [14] .text             PROGBITS        0000000000001680 000680 00016e 00  AX  0   0 64
  [15] .init             PROGBITS        00000000000017f0 0007f0 00001b 00  AX  0   0  4
  [16] .fini             PROGBITS        000000000000180c 00080c 00000d 00  AX  0   0  4
"""


def listing(command, text):
    if command[:-1] == ['nm', '-n', '--defined-only']:
        return SYMBOLS
    if command[:-1] == ['readelf', '-SW']:
        return SECTION_HEADERS
    raise AssertionError(f'unexpected command {command}')


class AttributeTests(unittest.TestCase):
    def test_samples_go_to_the_function_holding_them_and_their_line(self):
        ips = collections.Counter({
            0x17d4: 5, 0x17ed: 1,  # main, up to the last byte of .text
            0x1784: 2, 0x17a8: 3,  # both helpers
            0x1680: -2,            # fewer at 3N calls than at N
        })
        with patch.object(profile.subprocess, 'check_output', side_effect=listing):
            functions, lines = profile.attribute(
                collections.Counter({profile.PIE_BASE + address: count for address, count in ips.items()}),
                'compare')
        self.assertEqual(functions, collections.Counter({'main': 6, 'helper': 5, '_start': -2}))
        self.assertEqual(lines, collections.Counter({0x17c0: 6, 0x1780: 5, 0x1680: -2}))

    def test_samples_outside_text_are_counted_apart(self):
        ips = collections.Counter({
            profile.PIE_BASE + 0x167f: 1,  # just before .text
            profile.PIE_BASE + 0x17ee: 4,  # the end of .text
            profile.PIE_BASE + 0x17f4: 1,  # _init
            0x7ffff7dd1234: 6,             # the C library
            0x7ffff7fc1000: 1,             # the vDSO
            profile.PIE_BASE + 0x17c4: 2,  # wide
        })
        with patch.object(profile.subprocess, 'check_output', side_effect=listing):
            functions, lines = profile.attribute(ips, 'compare')
        self.assertEqual(functions, collections.Counter({'(outside the binary)': 13, 'wide': 2}))
        self.assertEqual(lines, collections.Counter({0x17c0: 2}))

    def test_a_binary_without_text_is_refused(self):
        def no_text(command, text):
            return SYMBOLS if command[0] == 'nm' else SECTION_HEADERS.replace('.text', '.data')

        with patch.object(profile.subprocess, 'check_output', side_effect=no_text), \
                self.assertRaisesRegex(ValueError, 'compare has no .text section'):
            profile.attribute(collections.Counter(), 'compare')


if __name__ == '__main__':
    unittest.main()
