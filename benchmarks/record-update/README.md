# Repeated two-field hash updates

A direct mutation of a local variable can publish its result through the local slot it already resolved. The VM can do this when the address has no parent containers, no other addresses are pending, and neither a handler nor a type guard needs to observe a failed write. It drops the binding's old reference before applying the mutation, so the existing copy-on-write check still sees the correct owner count. All other addresses follow the existing publication path.

On OTIS with Rust 1.99.1 this saved 21–23 ns per two-field iteration, against the 9–11 ns loss measured after header compaction. The hash header is still 72 bytes, or 88 bytes including the Arc counts. [Original regression and fixtures](../container-records/README.md)

## Metered script

Each script call creates one hash, increments its count and accumulates its total. Times below are median nanoseconds per loop iteration after subtracting the same binary's zero-iteration call at the same launch position. Change and repeat are medians of paired percentage differences. Repeat runs the base binary a second time. [Raw samples and binary hashes](samples.json.gz)

| Host | Rust | Scanner | 1,000 loops, before → after (ns) | Change | Base repeat | 500 loops, before → after (ns) |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| OTIS M4 | 1.98.1 | portable | 211.3 → 195.2 | −7.6% | −0.1% | 207.8 → 192.3 |
| OTIS M4 | 1.98.1 | SIMD | 213.3 → 194.2 | −9.0% | −0.4% | 208.7 → 193.4 |
| OTIS M4 | 1.99.1 | portable | 216.5 → 195.5 | −9.7% | +0.6% | 214.6 → 194.0 |
| OTIS M4 | 1.99.1 | SIMD | 217.1 → 194.4 | −10.4% | +0.1% | 216.1 → 192.3 |
| Shannon | 1.98.1 | portable | 261.4 → 250.7 | −4.0% | 0.0% | 261.5 → 251.0 |
| Shannon | 1.98.1 | SIMD | 261.4 → 251.6 | −3.7% | −0.2% | 261.0 → 251.4 |
| Shannon | 1.99.1 | portable | 278.6 → 268.7 | −3.6% | 0.0% | 278.2 → 269.1 |
| Shannon | 1.99.1 | SIMD | 278.0 → 267.0 | −3.2% | +0.1% | 278.3 → 266.5 |

With step and memory accounting disabled, the 1,000-iteration call on Rust 1.99.1 took 9.6% less time portable and 11.3% less SIMD on OTIS. On Shannon it took 4.8% and 3.3% less.

## Isolating the cost

The M4 probe uses the same two string keys and integer values throughout. The read loop calls `ops::index` on an existing hash. The assignment loop captures the local and selector, then calls `assign_top` with an already computed integer. It includes the actual hash update. The replacement loop calls `Hash::insert` directly on an existing mutable hash. Each row measures two operations. The loops omit VM dispatch and have different callers, so their timings cannot be added to reconstruct a script call. [Probe source](probe.rs)

| M4, Rust 1.99.1 | Before compaction | Compact headers | PR base | Direct local publication |
| --- | ---: | ---: | ---: | ---: |
| Read, portable | 24.9 | 24.4 | 24.4 | 24.4 |
| Read, SIMD | 24.8 | 24.4 | 24.3 | 24.2 |
| Assign, portable | 98.8 | 105.2 | 104.2 | 97.6 |
| Assign, SIMD | 100.0 | 104.5 | 104.0 | 98.4 |
| Replace, portable | 24.8 | 25.9 | 25.8 | 25.9 |
| Replace, SIMD | 24.7 | 25.9 | 25.8 | 25.6 |

After compaction the standalone read got slightly faster. Direct hash replacement cost about 1.2 ns more per pair. Going through assignment added 4.5–6.5 ns per pair compared with its pre-compaction time. Direct local publication recovered 5.6–6.6 ns in that probe. The end-to-end VM saving is larger. The probes localize the work they exercise, but cannot attribute the full historical loss to one instruction.

## Instructions and placement

On M4 the stock Rust 1.99.1 portable call retired 5.12 million instructions before and 4.86 million after the change. Each scanner retired 5.0% fewer instructions, with 9.3% fewer cycles portable and 10.2% fewer SIMD. On Rust 1.98.1 the instruction counts fell by 5.0% in both modes. Counts subtract the 128-call process total from the 512-call process total and divide by 384. Both lengths use 32 warm-ups. Eight paired launch positions cover each compiler and scanner.

For Rust 1.99.1, 16 front pads moved the text symbols in each binary by verified 64-byte increments. The candidate won at all 16 placements in each scanner. Median paired call time fell 9.2% portable and 9.7% SIMD, with same-binary repeats of +0.7% and −0.3%. Four shuffled environment sizes per placement separate instruction position from launch padding. A 16-byte stride was absorbed by object alignment in these builds and failed the placement audit. [Mach-O relinker](../mixed-text-placement/relink.py)

An independent run of Flynn’s `envsweep.py` launched the four stock revisions with an environment growing in 64-byte steps over 64 positions, alternating binary order. The historical executables matched the SHA-256 hashes in the VIBE-251 archive. With 96 timed calls per launch, median portable call times were 208.3 µs before compaction, 216.2 µs after compaction, 218.4 µs at the PR base and 197.0 µs with direct local publication. The SIMD sequence was 207.7, 218.6, 217.9 and 197.4 µs.

## Values and accounting

The 1,000-iteration fixture returned 500,500 and matched the checked-in golden at 43,048 steps, 2,304 peak bytes and zero retained bytes on both hosts, compilers and scanners. Direct writes to an aliased value, a rescued out-of-bounds write, a pending outer assignment and mutation through a nested alias also returned the same values and counters before and after.

The six engine and parser corpora ran 233,906 observations per binary on OTIS. Each scanner matched all 148,607 stable successful cases' steps, peak bytes and retained bytes between base and change. Four replay cases marked variable differed in value, and one also varied in tracked bytes in the SIMD comparison. Checked-in corpus counters already have drift on the base, so the full-corpus accounting comparison uses base and change with the same fixture paths.

## Replay

The stock comparison uses `93395e00` and `718d6dd4`. Select the desired compiler's `cargo` and `rustc` on PATH. From the repository root, set `work` to a fresh scratch directory and `compiler` to `198` or `199`. The build uses locked offline dependencies. The 1.99.1 stock build on macOS also captures and relinks both scanner modes.

```sh
dir=benchmarks/record-update
"$dir/build.sh" "$work" stock base 93395e00
"$dir/build.sh" "$work" stock head 718d6dd4
python3 "$dir/measure.py" "$work" stock-run stock "$compiler"
```

OTIS used 64 random environment paddings drawn from 0–4,080 bytes in 16-byte increments, seed 256. At each position the driver shuffles the arm and scanner order and launches through the same path. Each stock row has 32 warm-ups and 64 timed calls. Shannon ran with `taskset -c 2` and `--positions 48` on its Core Ultra 9 285H.

For the M4 placement and operation probes, select Rust 1.99.1. The probe builds add a diagnostic module only to the scratch source. Use `hardware` with either compiler on macOS.

```sh
"$dir/build.sh" "$work" probe old 9cc23027
"$dir/build.sh" "$work" probe compact 6966adea
"$dir/build.sh" "$work" probe base 93395e00
"$dir/build.sh" "$work" probe head 718d6dd4
python3 "$dir/measure.py" "$work" path-run probe 199 --positions 48
python3 "$dir/measure.py" "$work" placement-run pad 199
python3 "$dir/measure.py" "$work" counter-run hardware 199 --positions 8
```

Sample rows begin with position (in 16-byte units), scanner and arm. Stock and placement rows end in fixture name and ns/call. Probe rows end in operation and ns/two operations. Hardware rows end in two pairs of raw instruction and cycle counts, for 128 and 512 calls respectively.
