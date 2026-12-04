# Record import and update after container compaction

On the Apple M4 with Rust 1.99.1, importing 500 point records took 9.5–10.1% longer after VIBE-216. Dropping the imported tree took 8.0–9.0% less time. The metered update loop took an extra 9–11 ns per iteration, which includes both field updates. Returning both header allocations to their previous size classes left both end-to-end regressions in place.

## End-to-end calls

The baseline is `9cc23027` and compact headers are `6966adea`. The point fixture passes 500 hashes containing two-integer arrays to a script that returns the outer length. The update fixture passes the integer 1,000 and repeatedly increments two fields of one hash. Both fixtures collect accounting counters. Only the update fixture sets finite step and memory quotas. [Fixture definitions](../../scripts/fixtures.py)

Times are median microseconds per script call in stock release binaries. Each change is the median of head/base percentage differences paired by launch environment. The repeat columns compare two runs of the baseline executable.

| Host | Rust | Scanner | Points, base → compact (µs) | Change | Repeat | Updates, base → compact (µs) | Change | Repeat |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| OTIS | 1.98.1 | portable | 82.14 → 82.42 | +0.9% | +0.6% | 204.85 → 210.49 | +2.5% | +0.6% |
| OTIS | 1.98.1 | SIMD | 82.94 → 83.92 | +0.9% | +0.2% | 209.84 → 211.52 | +0.6% | −0.1% |
| OTIS | 1.99.1 | portable | 87.89 → 93.14 | +5.7% | −0.1% | 217.19 → 225.47 | +4.3% | −0.1% |
| OTIS | 1.99.1 | SIMD | 87.95 → 93.06 | +6.3% | +0.1% | 215.40 → 224.19 | +4.6% | −0.1% |
| Shannon | 1.98.1 | portable | 160.70 → 145.16 | −9.8% | +0.3% | 261.01 → 262.59 | +0.6% | +0.1% |
| Shannon | 1.98.1 | SIMD | 161.35 → 144.86 | −10.0% | 0.0% | 260.22 → 264.22 | +1.5% | 0.0% |
| Shannon | 1.99.1 | portable | 154.20 → 142.33 | −7.7% | −0.2% | 258.18 → 258.09 | −0.1% | −0.1% |
| Shannon | 1.99.1 | SIMD | 153.51 → 142.48 | −7.3% | 0.0% | 256.42 → 258.19 | +0.4% | 0.0% |

On OTIS the SHA-256 hashes of all eight stock executables matched the VIBE-249 archive. Rust 1.99.1 reproduces the two regressions reported there. The M4 and Shannon differ even on the same compiler. [VIBE-249 measurements](../results/container-headers/fetch.md)

## Heap size probe

The compact array and hash Arc allocations request 80 and 88 bytes, down from 104 and 120. On OTIS those requests map to 80- and 96-byte allocator classes, previously 112 and 128. A macOS malloc interposer restored each request size independently and together while running the original machine code. Every arm below loaded the same interposer. The pass-through arm leaves allocation sizes alone. All percentages compare to the pre-compaction binary with the pass-through interposer.

| M4, Rust 1.99.1 | Base repeat | Compact, pass-through | Restore array size | Restore hash size | Restore both |
| --- | ---: | ---: | ---: | ---: | ---: |
| Points, portable | −0.3% | +4.7% | +4.9% | +4.7% | +6.0% |
| Updates, portable | 0.0% | +3.8% | +3.6% | +3.9% | +3.9% |
| Points, SIMD | +0.2% | +3.8% | +4.3% | +4.8% | +5.2% |
| Updates, SIMD | +0.1% | +4.8% | +4.7% | +4.6% | +4.8% |

The interposer selects by requested size. In a separate count-only audit, the compact point fixture made 501 matching array-size and 500 matching hash-size requests per call. The entire update fixture made zero and one respectively. Differencing runs with one and two timed iterations cancels setup and accounts for one extra warm-up call. All four compiler/scanner combinations gave those counts. This experiment tests system malloc size classes. Field offsets, generated instructions, stack frames, and object lifetimes can also differ between revisions.

## Import, destruction, and repeated writes

In a diagnostic build, clocks surround the positional `ctx.import(arg)` and the top-level VM run. For the points case the probe keeps one reference to the imported root through the VM run, checks that it is the last owner, then times its release. The release interval covers destruction of all descendants. The harness checks the timer counts across every batch of calls. The point fixture only reads the array length, and the update fixture retains no diagnostic copy of its integer argument. The VM interval for updates includes entry, reads, arithmetic, writes and unwind. Clock instrumentation changes executable layout and moves the points' final release to a known boundary.

| M4 phase, Rust 1.99.1 | Portable, base → compact (µs) | Change | Repeat | SIMD, base → compact (µs) | Change | Repeat |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Import points | 63.71 → 70.11 | +10.1% | −0.3% | 63.84 → 69.74 | +9.5% | −0.2% |
| Drop points | 16.82 → 15.24 | −9.0% | −0.1% | 16.62 → 15.35 | −8.0% | −0.7% |
| Execute updates | 207.52 → 215.74 | +4.0% | +0.1% | 205.70 → 215.29 | +4.8% | −0.1% |

In the M4 Rust 1.98.1 clocked builds, import took 7.4% longer portable and 6.3% longer SIMD, while drop took 6.0% and 7.9% less time. Its stock point calls differed by only 0.9% in both scanner modes. Adding the clocks changes the size of the measured differences. The stock comparisons give the end-to-end effect. On Shannon with Rust 1.98.1, import was 6.2–6.4% faster and final drop was 22.0–22.2% faster. On Shannon with Rust 1.99.1, import was 3.7–4.2% faster and drop was 21.7–21.8% faster.

A second experiment used the stock update script with 0, 500 and 1,000 iterations. For each position and binary, subtracting the zero-iteration call removes fixed setup and teardown. Each iteration performs two read-modify-writes. A separate script performs the same arithmetic in two integer locals and returns the same result.

| M4 loop, Rust 1.99.1 | Portable, base → compact (ns/iteration) | Change | Repeat | SIMD, base → compact (ns/iteration) | Change | Repeat |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 500 iterations | 206.1 → 215.8 | +4.1% | −0.3% | 205.9 → 216.0 | +5.2% | +1.1% |
| 1,000 iterations | 208.4 → 217.4 | +4.1% | +0.1% | 207.3 → 217.9 | +5.3% | +0.3% |

At 1,000 iterations the local-variable control changed −0.9% portable and +1.1% SIMD. With unlimited quotas and accounting counters disabled, the stock record-update call still cost 5.6% and 4.6% more on Rust 1.99.1. The point-record call cost 2.6% and 2.5% more in that control. The corresponding base-repeat changes for points were +0.1% and +1.5%.

## Instruction counts and code placement

Using stock Rust 1.99.1 binaries, the point call retired about 0.5–0.6% more instructions and used 5.5–6.7% more cycles. Updates retired about 0.9–1.0% more instructions and used 4.6–4.8% more cycles. Each estimate subtracts the counts at 256 calls from those at 768 and divides by 512. Both runs complete the same 32 warm-up calls. Hardware percentages compare the median per-call count in each arm. The archive includes the raw `/usr/bin/time -l` counts for six positions per compiler, scanner, fixture and arm.

An independent check used VIBE-252's 16 matched code placements for 35 routines, including import, hash construction and destruction. The addresses match across revisions within each placement. All 64 stock relinks matched the binary hashes in its archive. The point call still cost 4.1% more portable and 6.8% more SIMD (base repeats −0.1% and +0.9%). The median paired point time rose at 15 of 16 portable and 14 of 16 SIMD placements. Other routines, stack slots and data addresses can differ. The experiment localizes the cost to import and the update loop. An individual instruction or source change explaining either loss remains open. [Placement experiment](https://github.com/xipkit/vibescript/blob/e124bfcc/benchmarks/container-stringify/README.md)

## Values, counters, and replay

Every launch checked digest, encoded length, logical steps, peak and retained bytes against its revision’s validation run. The validation also checked each script’s integer result against the independently computed answer. The two original fixtures matched their respective revisions' conformance golden counters throughout.

| Fixture | Return | Steps | Peak bytes, base → compact | Retained bytes |
| --- | ---: | ---: | ---: | ---: |
| Point records, unlimited | 500 | 5,011 | 152,960 → 124,936 | 0 |
| Record update, metered | 500,500 | 43,048 | 2,336 → 2,304 | 0 |

The archive contains the individual paired samples, executable hashes, probe counters and compiler/host metadata. Phase vectors are ordered import, final array drop, and VM execution. Counter vectors are digest, output length, steps, peak bytes, and retained bytes. [Raw measurements](samples.json.gz)

To rebuild, select Rust 1.99.1's `cargo` and `rustc` on the path, set `work` to a scratch directory, and run from the repository root. The script builds stock and phase-timed release examples from both historical revisions, with and without SIMD. It also builds the allocator interposer on macOS.

```sh
dir=benchmarks/container-records
"$dir/build.sh" "$work" 199
for experiment in stock heap phase slope accounting; do
    python3 "$dir/measure.py" "$work" "m4-$experiment" "$experiment" 199
done
```

Use `198` with Rust 1.98.1. OTIS used 64 distinct launch paddings drawn from 0–4,080 bytes in 16-byte steps (seed 251). Every position shuffled the arm and scanner order and used one executable path. Each fixture had 32 warm-ups and 64 timed calls per launch. Shannon used `taskset -c 2`, 48 positions and seed 25104. The heap run requires macOS. For the matched-address check, pass `--placed /path/to/placed` to a Rust 1.99.1 stock run after replaying the placement experiment linked above.
