# Reusing match text and hash indexes

The runtime copied the prefix before each regex hit, counted that prefix
again at each capture boundary and rebuilt the lookup index after deleting
one key. These costs grew with the input even when the answer was a single
offset or a single value.

This pass compares Rust Vibescript 0.101.0 at `1dfca42f` with `ea9b4f69`.
Both include [the nested-write improvement](README.md) on top of PR #1534
(`59185d86`).

## Results

Across [300 Xipkit programs](revised-suite.csv), one call per program
requested 663,516,055 → 609,017,343 bytes, down **8.2%**. Three programs
accounted for the entire reduction. Only `literal_skip` lowered its tracked
peak (294,950 → 217,272 bytes), and retained bytes were unchanged throughout.
The sum of per-program median times fell from 2.271 to 2.241 seconds.
Median speedup was **1.006×**, within ordinary timing variation.

| Workload | Before | After | Speedup | Requested bytes per call, before → after |
| --- | ---: | ---: | ---: | ---: |
| Settle 600 of 800 payments | 6.886 ms | 1.407 ms | 4.89× | 7,282,015 → 230,847 |
| Match bank transactions | 4.325 ms | 1.127 ms | 3.84× | 4,442,780 → 238,436 |
| Find 600 offsets after a 72 KB prefix | 5.425 ms | 3.861 ms | 1.41× | 44,129,552 → 886,352 |
| Read one capture in a 1 MB string | 72.53 µs | 25.85 µs | 2.81× | 1,003,224 → 3,080 |
| Find the 32nd capture after 20,000 Unicode characters | 899.82 µs | 119.12 µs | 7.55× | 68,409 → 8,337 |

These [24 paired rechecks](rechecks.csv) used the default SIMD build.
All three Xipkit programs in the table improved in every pair. In the
[12 paired regex rounds](match-windows.csv), the 32-capture case took
917 → 121 µs with SIMD and 1,468 → 129 µs with the portable build. The gain
depends on the long shared prefix. Saving full matches for a 128-line
log and then reading one capture took 522 → 519 µs in the recheck.

**Regressions.** `character_mirror` took 7.3% longer, `exception_text` 6.6%,
`log_split` 6.4% and `word_frequency` 5.0%. Each was slower in at least
23 of 24 pairs. `substitution`, `feed_stock` and `feed_index` took 4–5%
longer. The slowdowns in `character_mirror` and `word_frequency` were
already visible with the new string representation before the hash change.
Ordinary string access is the main cost to investigate next.

## What changed and what still costs memory

- [Match contexts](../../docs/vm.md#match-context-and-character-offsets)
  share large slices of their input. The public match still has seven fields
  and the VM value still occupies 16 bytes. Captures keep their existing copy
  rules. Counting the common prefix once reduced the 32-capture case from
  1,322,549 to 21,612 charged steps.
- [Ordered hashes](../../docs/vm.md#deleting-an-ordered-hash-entry) reuse a
  private index at the same capacity. Deletion still shifts ordered elements
  and renumbers positions. Only the following collision cluster needs key
  hashes. The tracked peak for settlement stayed at 59,788 bytes despite
  the 31.5× reduction in requested bytes.
- A discarded assignment moves the operand into the local slot. The VM
  preserves both original step charges, cancellation checks and source
  locations. The [isolated experiment](README.md) measured a 1.6–2.1%
  reduction in model time.

**A returned slice can retain its input.** With 100,000 bytes on either side
of `!`, returning only `text.match(/!/).as(match_data).pre_match` raised
retained bytes from 100,112 to 200,081. The tracked peak fell from 403,341
to 203,117. With a 10,000-byte prefix and the same total size, both builds
retained 10,112 bytes. A view requires at least 4 KiB and capacity no larger
than twice its visible length plus 14 bytes. Crossing into another execution
copies just the visible range.

## CPU time and resident memory

[Six alternating process pairs](process.csv) included startup, compilation,
one validation call, 32 warmups, 32 timed calls and output. These medians
use macOS `wait4` user plus system CPU time and maximum resident size.

| Workload | CPU time, before → after | Peak RSS in bytes, before → after |
| --- | ---: | ---: |
| Settlement | 448.11 → 95.13 ms | 6,848,512 → 6,864,896 |
| Bank matching | 283.30 → 75.88 ms | 6,946,816 → 6,914,048 |
| Literal skip | 354.64 → 253.03 ms | 7,372,800 → 6,930,432 |
| 32 captures | 61.99 → 11.42 ms | 7,102,464 → 6,979,584 |
| One capture in 1 MB | 8.83 → 6.01 ms | 10,010,624 → 9,527,296 |
| Character mirror | 224.89 → 242.65 ms | 11,108,352 → 11,067,392 |

## Measurement and reproduction

Apple M1 Max, arm64 macOS 27.2.1, rustc 1.99.1. The release builds used
default SIMD or `--no-default-features` on the same CPU. Per-call timings
include argument import and execution. Startup, compilation and output
encoding fall outside that timer. Separate allocator builds measured one
call and count the full new allocation on resize. Counters stayed on.
Calls used 64 MiB and 5 million steps (50 million for models).
`_unlimited` removes both caps.

Pairs alternated build order and varied launch padding. We rotated case
order and used a shared call count from a one-call pilot targeting 2.5 ms
for the suite, 19 ms for regex and 25 ms for rechecks on the slower build.
The rechecks include two groups of outliers and controls selected
after each suite run. The timing CSVs show median nanoseconds and median
absolute deviation as a percent of the median. Local checks ran concurrently. The first portable run failed
the [timing reliability check](../README.md) and was repeated.
We repeated the full suite after the build load eased. Both six-pair runs
passed, with median speedups of 1.005× and 1.006×. The tables use the
second run. All reported timings passed the reliability check. The typical
deviation across suite programs was 1.21% before and 1.20% after.

Build the [comparison binary](../../examples/compare.rs) in each checkout
with `cargo build --locked --release --example compare`. Save a copy, then
rebuild with `--features allocation-stats` and save that separately. Use
the same [Xipkit programs](../../scripts/xipkit_bench.py) and the updated
[match workloads](../../scripts/bench_match_data.py) with both binaries.
For example, to repeat the capture comparison with independent calibration,
run the following from the checkout containing the new fixtures.

```sh
python3 scripts/bench_match_data.py --case unicode_32 --rounds 12 \
  --baseline "$before" --candidate "$after" \
  --baseline-alloc "$before_alloc" --candidate-alloc "$after_alloc" \
  --out /tmp/vibes-match-results
```

Each program's result matched its expected value. The paired golden run
covered 233,906 observations. All stable results, quota outcomes and memory
counters agreed. Thirty-two stable cases used fewer steps. The optional
`--strict-quota` run flags the same 22,999 historical replay differences on
both revisions. The [golden policy](../../tests/golden/README.md) classifies
these as accounting drift in the normal gate.
