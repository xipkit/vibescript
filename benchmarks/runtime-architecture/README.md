# Where the runtime still copies

The [follow-up measurements](follow-up.md) cover discarded assignments,
large match contexts, repeated offset scans and ordered hash deletion.

After [the array loop fix](../array-loops/README.md), building one array
took linear time. Putting that array inside a hash made the same loop
quadratic again. Doubling the length from 2,048 to 4,096 almost quadrupled
the time spent on `groups["k"] << i`.

The [VM](../../src/address.rs) kept the selected child alive twice, once in
the parent and once as the receiver. Copy-on-write cloned the child on every
update. On the merged baseline, value and buffer cloning, extension and
destruction accounted for 3,765 of 4,018 samples in this loop and 3,761 of
3,956 in the matrix write.

The [new write path](../../docs/vm.md#nested-writes) releases redundant
references from the root down. It stops at the first shared parent. A saved
snapshot still forces a copy when the next write needs one. Handlers, type
guards and pending writes to the same root keep the original path intact.

## Results from the merged baseline

These [focused measurements](focus.csv) compare Rust Vibescript 0.101.0 at
`59185d86` (PR #1534) with `af254be6`. Each row gives median time and total
bytes requested from the allocator per call.

| Workload | Before | After | Speedup | Requested bytes, before → after |
| --- | ---: | ---: | ---: | ---: |
| Write a row, 2,048 cells | 13.033 ms | 0.475 ms | 27.4× | 67,341,960 → 69,256 |
| Write a row, 4,096 cells | 51.339 ms | 0.954 ms | 53.8× | 268,897,928 → 134,792 |
| Append through a hash, 2,048 items | 6.789 ms | 0.425 ms | 16.0× | 33,737,368 → 76,920 |
| Append through a hash, 4,096 items | 26.230 ms | 0.845 ms | 31.0× | 134,580,888 → 150,648 |
| Save the first 2,048 items, then append 2,048 more | 26.193 ms | 0.991 ms | 26.4× | 134,580,984 → 183,608 |
| Append through a hash and an array, 4,096 items | 26.604 ms | 1.100 ms | 24.2× | 134,974,200 → 151,224 |
| Xipkit packet builder, 12 shards | 4.537 ms | 2.245 ms | 2.02× | 10,438,610 → 398,930 |
| Same packet builder, all items in one shard | 24.274 ms | 1.858 ms | 13.1× | 118,506,098 → 347,218 |

The stock packet builder groups 3,840 integers and checks a JSON round trip.
The one-shard variant changes only the key distribution. The stock version
made 7,837 → 349 allocation requests. Its tracked peak stayed at 203,774
bytes. The old copies were short-lived.

[Process measurements](cpu.csv) include startup, compilation, one validation
call, 32 warmups, 32 measured calls and output. Each row below is the median
of six alternating pairs on macOS, using `wait4` for user plus system CPU
time and peak resident memory.

| Workload | CPU before | CPU after | Peak RSS in bytes, before → after |
| --- | ---: | ---: | ---: |
| Write a row, 4,096 cells | 3,410.96 ms | 68.48 ms | 7,004,160 → 6,676,480 |
| Append through a hash, 4,096 items | 1,882.98 ms | 66.21 ms | 7,708,672 → 6,553,600 |
| Stock packet builder | 334.42 ms | 161.31 ms | 7,651,328 → 7,200,768 |

Across [300 Xipkit programs](suite.csv), median speedup was 0.998×.
The sum of per-program medians was 2.239 → 2.241 seconds. Both differences
are smaller than the typical timing variation. One call per program requested
681,590,759 → 663,516,055 bytes, down 2.65%. Requests fell from 6,003,121
to 5,980,007. Only `packet_builder`, `matrix_diagonal` and `sparse_edges`
requested fewer bytes. The last two ran 1.95× and 1.32× faster in the
focused measurements. Tracked peak fell by 768 bytes in `matrix_diagonal`
and rose by 1,280 bytes in `sparse_edges`. All other peaks and every retained
byte count stayed the same.

Five suite programs used fewer steps, including `deep_copy` and `record_copy`,
where the VM could skip a second presence check. The regression tests
[bound allocation and step growth](../../tests/footprint.rs) and
[check aliases and error recovery](../../tests/address.rs).

## What to tackle next

I profiled the merged baseline separately from the timing runs. Each macOS
`sample` recording covered five seconds at a requested interval of 1 ms
during repeated calls to one compiled program. Counts below use the function
at the top of the stack.

### CPU in larger programs

[The simple instruction loop](../../src/vm/simple.rs) accounted for
2,187/3,412 samples in Atlas, 2,551/3,948 in Mixer and 1,656/3,960 in Retail.
That includes inlined operations. The fraction spent just selecting the next
instruction is smaller.

The [controls](controls.csv) use the same three programs in three modes.
Removing step and memory limits while keeping counters took slightly longer
in each case. Turning both limits and counters off reduced time by 4–6%
relative to the default. Each program produced the same digest across modes.

| Median time per call | Limits and counters | Counters only | Both off |
| --- | ---: | ---: | ---: |
| Atlas | 220.9 ms | 233.5 ms | 209.5 ms |
| Mixer | 133.6 ms | 140.5 ms | 127.7 ms |
| Retail | 177.8 ms | 181.1 ms | 167.9 ms |

A separate instrumented build of `59185d86` counted [instruction pairs](pairs.csv)
over one validation call per suite program. It matched every result digest,
step count and tracked peak and retained byte count. Of 157,959,673 dispatches,
12,401,523 (7.85%) paired a constant with the following binary operator and
8,338,853 (5.28%) paired a store with the following pop. These counts give a
ceiling on dispatches saved by skipping one per pair. They do not predict
CPU savings.

The counts include one entry per completed simple loop iteration, so existing
fused operations count once. Pairs require consecutive instruction offsets
in the same invocation of the simple loop. `start` includes the first
instruction and any nonconsecutive jump. `general,all` counts dispatches
handed to the general loop separately.

I tried combining `Store` with an immediately following `Pop` in an isolated
release build of the baseline. After refreshing pending addresses, the VM
moved the stack value directly into the local slot and charged the pop step.
The control and prototype matched all 300 answers and counters.

| Model | Original median | Prototype median | Median paired time reduction | Faster pairs |
| --- | ---: | ---: | ---: | ---: |
| Atlas | 227.57 ms | 223.78 ms | 1.58% | 13/16 |
| Mixer | 138.50 ms | 135.34 ms | 2.10% | 15/16 |
| Retail | 182.27 ms | 179.11 ms | 1.66% | 15/16 |

The [16 paired rounds](store-pop.csv) used one timed call per model.
These are small gains. The prototype stays outside the nested-write change.
Before adopting it, test cancellation and quota exhaustion at both instruction
boundaries. For a larger CPU experiment, measure how often the same typed
local, constant and arithmetic operation occur together. A specialized
sequence could avoid moving intermediate values through the stack while
preserving each original charge and error location.

### Allocation volume in regex matches

In [literal_skip](../xipkit/program/literal_skip.vibe), the caller reads only
`begin(0)`. The [match constructor](../../src/regex/matches.rs) also builds
`pre_match` through [window](../../src/regex.rs). Copying 72,000 bytes before
each of 600 hits accounts for 43.2 MB of the 44.13 MB requested. Cutting the
prefix to 18,000 bytes reduced requests to 11.57 MB. Keeping the full prefix
and taking 100 hits instead reduced them to 7.54 MB. The control names give
the number of repeated log lines and the number of searches.

The next memory experiment should follow the [lazy match design](../../docs/lazy-match-data.md).
Read offsets without constructing the full hash, then measure both this loop
and a caller that keeps complete matches. The latter needs the same protected
hash and budget behavior at publication. Expect some search cost to remain.
ASCII scanning accounted for 1,493 of 3,741 samples and `memmove` for 617.

### Peak memory in JSON round trips

[feed_archive](../xipkit/program/feed_archive.vibe) keeps the first tree alive
while parsing the encoded copy to check equality. Removing that assertion
lowered the tracked peak from 5,285,680 to 3,429,344 bytes and requests from
5,249,560 to 3,149,400 bytes. This control does less work and returns the same
length. It measures the cost of keeping both trees live. Indexed JSON parsing
accounted for 569 of 3,787 samples, linear hash lookup for 275 and JSON step
accounting for 224. Measure a parse-only caller alongside the full round trip
before changing the object representation.

## Measurement and reproduction

Apple M1 Max, arm64 macOS 27.2.1, rustc 1.99.1. Both releases used default SIMD,
thin LTO and one codegen unit. Limits were 64 MiB and 5 million steps per call
(50 million for models), with counters enabled unless indicated. Per-call
timings include argument import and execution. Startup, compilation and output
encoding fall outside that timer. Separate allocation builds measured one call,
counting the full new size on reallocation even for in-place growth.

The focused run used 32 paired rounds. The suite used six, with a pilot setting
a shared iteration count targeting 2.5 ms for the slower build and at least
one call. We alternated build order and varied launch padding between pairs.
The controls used 12 rounds on the baseline. Each run rotated case order.
The CSVs give median nanoseconds and median absolute deviation as a percentage
of the median. Local checks overlapped measurements. The runs passed the
[timing reliability checks](../README.md). Median deviation across suite
programs was 0.72% before and 0.66% after.

Use the same [ten inputs](cases.json) in both checkouts. These commands take
one timing and allocation sample per input. For the process measurements,
pass a single case in a JSON array and replace `0 timing` with `32 timing`.
The [Xipkit harness](../../scripts/xipkit_bench.py) supplies the 300 programs
and expected answers. The four extra rows in the focused run use its original
inputs with five iterations each.

```sh
cases=benchmarks/runtime-architecture/cases.json
cargo build --locked --release --example compare
target/release/examples/compare "$cases" 0 timing
cargo build --locked --release --features allocation-stats --example compare
target/release/examples/compare "$cases" 1 alloc
```
