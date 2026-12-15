# Array growth in loops

A loop that built an array with `out.push(i)` took 25.93 ms for 4,096 items.
Putting a literal `0` after the push cut that to 0.48 ms. Both loops returned
the same sum. The VM kept the last expression alive even when the program
ignored the loop result. That extra reference caused copy-on-write to copy
the whole array on the next push.

Dropping the unused result lets the array grow in place. Saved snapshots
still force a copy. The compiler can also reuse a typed local for addition
when it has proved the assignment needs no runtime check.

## Where it helps

Median time per call on an Apple M1 Max, comparing `423c50f7` to `f1a0937d`.
The last column counts bytes requested from the allocator over one call.

| Workload | Before | After | Speedup | Requested bytes, before → after |
| --- | ---: | ---: | ---: | ---: |
| `out.push(i)`, 1,024 | 1.763 ms | 0.112 ms | 15.7× | 8,480,960 → 35,072 |
| `out.push(i)`, 2,048 | 6.657 ms | 0.223 ms | 29.8× | 33,736,896 → 67,840 |
| `out.push(i)`, 4,096 | 25.928 ms | 0.439 ms | 59.0× | 134,580,416 → 133,376 |
| Same push followed by `0`, 4,096 | 0.482 ms | 0.474 ms | 1.02× | 133,376 → 133,376 |
| `out << i`, 4,096 | 0.526 ms | 0.395 ms | 1.33× | 134,252,816 → 133,376 |
| Typed `out += [i]`, 4,096 | 26.267 ms | 0.605 ms | 43.4× | 134,973,072 → 525,952 |
| [Countdown](../../tests/upstream/examples/control_flow/while_loop.vibe), benchmark input of 50 | 18.1 µs | 9.75 µs | 1.86× | 30,808 → 9,240 |
| Same countdown, 4,096 | 26.316 ms | 0.670 ms | 39.3× | 134,973,000 → 525,880 |
| Xipkit `record_optional` | 6.927 ms | 2.037 ms | 3.40× | 46,954,487 → 922,343 |
| Xipkit `prefix_sums` | 4.481 ms | 3.583 ms | 1.25× | 3,872,530,304 → 878,576 |

For the 4,096-item push, allocation calls fell from 8,203 to 25 and the VM's
tracked peak fell from 133,392 to 100,560 bytes. A [separate process check](cpu.csv)
measured 1,691 → 32 ms of user plus system CPU time and 7.33 → 6.58 MB peak
RSS. These are medians of six alternating pairs using macOS `wait4`. Each
process ran only this case, including startup, compilation, one validation
call, 32 warmups and 32 measured calls.

## How much of the runtime this covers

Across [300 Xipkit programs](suite.csv), the median speedup was 1.000×.
Summing each program's median gave 2.326 → 2.301 seconds. The difference
is small relative to timing variation.

One call per program requested 7.59 GB → 682 MB (11.1× less). Allocation
counts fell 9.3%, from 6,617,213 to 6,003,121. Only 27 programs requested
fewer bytes. Excluding `prefix_sums`, `buffer_join` and `tuple_index` from
both sides leaves 1.64 GB → 678 MB (2.42×).

The allocator counter includes the entire new size on every reallocation,
even when the allocator extends the buffer in place. The old `<<` path
already avoided copying some arrays but resized them to exact length at
every append. That explains how `prefix_sums` could request gigabytes while
its tracked peak stayed under 1 MB. Tracked peaks fell in 24 programs, stayed
flat in 275 and rose by 384 bytes in `app/triage`. Retained bytes fell in 19
and stayed flat in 281.

Two nested writes still scale quadratically. Doubling the item count from
2,048 to 4,096 took `out["k"] << i` from 6.89 to 26.38 ms and `out[0][i] = i`
from 13.08 to 51.82 ms. Here the parent container still holds the child
during the update. The `group` and `matrix` cases preserve both reproducers.

## Measurement and reproduction

Rust Vibescript 0.101.0, rustc 1.99.1, macOS arm64 (Darwin 27.2.0), default
SIMD release build with thin LTO and one codegen unit. Accounting and quotas
were enabled on both sides, with 64 MiB and 5 million steps per call
(50 million for models). Call timings include argument import and execution.
Startup, compilation and output encoding are outside the timer. Each build
passed the expected answers and produced matching output digests.

[Loop results](loops.csv) use 32 paired rounds, including six programs from
the broader suite. The push with a trailing zero ran separately for 32 pairs.
The nested writes use eight pairs and the full suite uses six. Each pair
alternated which build ran first, with the same launch padding and iteration
count for both builds. The main runs rotated case order and targeted 19 ms
per case for the slower build (2.5 ms for the suite, minimum one call).
The CSVs report median nanoseconds per call and median absolute deviation
as a percentage of that median. Workspace checks overlapped part of the run.
Neither main run tripped the [timing reliability checks](../README.md).

Run the [focused inputs](cases.json) with the same file in both checkouts.
These commands produce a single timing sample and a separate allocation
measurement per case. The [Xipkit harness](../../scripts/xipkit_bench.py)
supplies the full suite.

```sh
cases=benchmarks/array-loops/cases.json
cargo build --locked --release --example compare
target/release/examples/compare "$cases" 0 timing
cargo build --locked --release --features allocation-stats --example compare
target/release/examples/compare "$cases" 1 alloc
```
