# Borrowing the input during host-value import

On M4 Rust 1.99.1, borrowing the input reduced point import from 71.7 to 59.6 µs portable and from 70.4 to 59.4 µs SIMD. Import of the larger packet took 19.5–20.8% less time. Both complete script calls beat their pre-compaction binaries.

The input to `CallContext::import` stays alive while the iterative importer builds its result. Previously each frame held an owning reference to its source container, and fetching a child cloned its `Value` before opening the next frame. Borrowing both from the root removes 2,001 temporary Arc increment/decrement pairs when importing 500 point records. The 1,001 frame sources account for one pair each, and fetching the 1,000 non-root containers accounts for the rest. The output containers still own their contents. Buffer reservation, depth checks, key sharing and every metering operation follow the same path.

## Measurements

Median microseconds per call, before → after. Percentages are median paired changes, computed as 100 × (head/base − 1) at each launch position.

| Host | Rust | Scanner | Point import | Point full call | Packet import | Packet full call |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| M4 | 1.98.1 | portable | 71.8 → 56.9 (-21.0%) | 84.8 → 76.1 (-9.9%) | 741.6 → 579.6 (-21.5%) | 1,942.1 → 1,783.9 (-8.4%) |
| M4 | 1.98.1 | SIMD | 70.5 → 56.5 (-19.8%) | 87.1 → 75.7 (-12.8%) | 736.4 → 584.1 (-20.0%) | 1,922.2 → 1,762.1 (-8.4%) |
| M4 | 1.99.1 | portable | 71.7 → 59.6 (-16.2%) | 89.0 → 78.4 (-11.9%) | 739.8 → 595.3 (-19.5%) | 1,937.8 → 1,796.2 (-7.3%) |
| M4 | 1.99.1 | SIMD | 70.4 → 59.4 (-15.6%) | 88.4 → 78.9 (-11.2%) | 750.6 → 594.1 (-20.8%) | 1,929.1 → 1,772.9 (-8.2%) |
| Shannon | 1.98.1 | portable | 112.9 → 90.8 (-19.5%) | 141.6 → 120.8 (-14.5%) | 1,388.0 → 1,100.4 (-20.8%) | 2,602.4 → 2,320.1 (-10.8%) |
| Shannon | 1.98.1 | SIMD | 112.9 → 90.7 (-19.9%) | 141.2 → 120.1 (-15.1%) | 1,386.1 → 1,094.1 (-21.0%) | 2,600.0 → 2,315.4 (-11.0%) |
| Shannon | 1.99.1 | portable | 113.1 → 91.8 (-18.9%) | 142.7 → 123.2 (-13.8%) | 1,374.7 → 1,097.3 (-20.1%) | 2,593.7 → 2,364.0 (-8.8%) |
| Shannon | 1.99.1 | SIMD | 113.3 → 91.7 (-19.1%) | 142.7 → 123.0 (-13.6%) | 1,378.6 → 1,090.0 (-20.9%) | 2,599.9 → 2,362.3 (-9.1%) |

Same-binary changes ranged from -0.8% to +1.0% across these cells. In the same stock sweep on M4 with Rust 1.99.1, point calls also beat the pre-compaction binary by 6.4% portable and 6.2% SIMD. The packet call beat it by about 5% and 6%, respectively.

## Inside import

The Rust 1.99.1 M4 portable probe timed construction at each frame finish. Times below are median microseconds per call. The remainder subtracts finish time from import time within each sample before taking the median.

| Revision | Point import | Finish | Remainder | Packet import | Finish | Remainder |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Before compaction | 90.1 | 32.4 | 57.6 | 808.6 | 165.8 | 642.2 |
| Compact headers | 95.6 | 31.7 | 63.9 | 861.5 | 159.3 | 700.4 |
| Current base | 95.5 | 31.9 | 63.7 | 854.1 | 159.4 | 692.3 |
| Borrowed input | 84.0 | 30.7 | 53.4 | 718.2 | 156.2 | 561.7 |

In the historical point regression, finishing containers got 0.7 µs faster while the rest of the traversal took 6.3 µs longer. The packet showed the same pattern. Borrowing the input recovered 10.3 µs of non-finish time on points and 130.6 µs on packets relative to the current base. The extra clocks affect absolute times. These intervals locate the loss outside final construction, but leave its exact microarchitectural cause open.

The allocator and stack controls used the same interposer in every arm. Bumping both sizes maps 80- and 88-byte requests to the former 112- and 128-byte allocator classes. The pad is 192 bytes at source. Disassembly of both historical binaries showed the caller frame growing from 208 to 384 bytes. The table gives median positional import times in microseconds, with per-finish clocks off.

| Fixture | Before | Compact | Compact with both sizes bumped | Before, padded | Compact, padded |
| --- | ---: | ---: | ---: | ---: | ---: |
| Point | 71.5 | 76.5 | 76.9 | 71.4 | 77.1 |
| Packet | 784.3 | 809.6 | 811.7 | 784.8 | 807.4 |

Changing either the caller frame or the allocation sizes left the historical import gap in place for both witnesses.

## Values and accounting

The point call returned 500 in 5,011 steps and peaked at 124,936 bytes, with zero retained. The packet produced the exact expected string in 259,605 steps and peaked at 1,632,776 bytes, with 262,256 retained. Both builds made exactly 501 requests of 80 bytes and 500 of 88 bytes per point call. Packet calls made 1,613 and 3,226 respectively. The allocation audit subtracted 32 from 33 timed calls after the same 32 warmups on M4 Rust 1.99.1 portable.

Both scanner modes passed all eight golden corpora. Relative to the starting revision, all 233,906 engine observations had identical step, peak and retained counts. Four replay values differed across runs, all marked varying in the existing corpus. The checked-in counter tables already differ from the starting revision on other cases.

## Replay

The point fixture passes an array of 500 hashes containing two-integer arrays to a script that returns the array length. The packet fixture passes a typed hash containing 1,612 nested records to `JSON.stringify`. For the construction trace only, the same typed packet goes to a script returning an empty string. This removes the extra container import performed by the builtin call. The diagnostic requires exactly one positional import and 1,001 or 4,838 finishes per traced call.

Each executable runs through the same symlink. Every launch position shuffles binary and scanner order, and uses the same environment padding for each pair. The point fixture runs 96 calls after 32 warmups. The packet runs 12 after 12 warmups. Every launch checks the digest, encoded size and counters, and the first position checks the full decoded result against the fixture. Same-binary repeats use the base executable. The stock timings include the entire script call. Coarse diagnostic builds clock the positional import separately. Enabling `FINISH` also clocks each `Frame::finish`, which validates the completed entries, constructs the array or hash and releases the frame. The remainder includes traversal, opening frames, reserving their output buffers, and the inner timers' overhead.

Use the release profile with Rust 1.98.1 or 1.99.1 on the path. The build script gives every source revision, compiler and probe its own target directory. The historical revisions are `9cc23027` (before compaction) and `6966adea` (first compact headers). The change under test is `93395e00` → `fa699783`. The eight historical stock binaries used on OTIS matched the SHA-256 digests recorded in [the original record comparison](../container-records/README.md).

```sh
dir=benchmarks/borrowed-import
"$dir/build.sh" "$work" base head base-probe head-probe
python3 "$dir/measure.py" "$work" stock-199 199 stock
python3 "$dir/measure.py" "$work" phase-199 199 phase
```

Use `198` for the other compiler. On OTIS we included `old compact` in the build and `--historical --positions 48` in each stock run. All other experiments used 32 positions, drawn without replacement from 0 through 4,080 padding bytes in 16-byte increments with seed 255. Shannon ran the driver under `taskset -c 2`. To reproduce the detailed M4 controls, build `old-probe compact-probe` with Rust 1.99.1, then run the same driver with experiments `layout` and `trace`. Both use the portable scanner. [Raw paired samples, binary hashes and counters](samples.json.gz)
