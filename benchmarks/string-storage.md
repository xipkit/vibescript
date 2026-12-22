# Runtime string storage

## Compact runtime strings (VIBE-325)

Runtime strings and symbols of 15–22 bytes use one allocation. On a 64-bit
host, the Arc counts take 16 bytes, the budget owner takes eight, and the
length and atomic rune cache take one each. That leaves 22 payload bytes
in 48 bytes. The existing packed Arc handle keeps a Value at 16 bytes.
Shorter values stay inline. Longer ones keep the vector representation
described below, including its support for substring views.

Clones in a call share the allocation and rune cache. Crossing a budget
copies at most 22 bytes into a new allocation with a cold cache. This
keeps the source budget independent without reserving space for later
promotion. Compiler storage still shares its vector with compiled constants.
A call importing one of these constants can use the compact representation.

A unique local string can grow in place to 22 bytes. A larger append
copies the prefix into a vector and charges both allocations until the copy
succeeds. Starting the vector at 32 bytes when there is room avoids an
extra doubling in long concatenation loops. Tight budgets can still use
the exact length. Builders charge their scratch space separately while
it is live.

### Measurements on Apple M4

The [ordinary programs fixture](ordinary-programs/cases.json) named
`retain-strings-20` actually builds 10,000 **21-byte** strings (16 literal
bytes and five digits). The baseline was `49d905ff`, with the same runtime
as `16bf9c8b`. The compact build was `d067eef8`. Both builds used Rust
1.100.1 on arm64 macOS.

| Per result | Before | After |
| --- | ---: | ---: |
| Live allocations | 20,003 | 10,003 |
| Live requested bytes | 1,192,280 | 742,280 |
| Retained bytes charged | 1,592,232 | 742,232 |
| Logical steps | 250,016 | 250,016 |

A counting system allocator measured live requested bytes immediately
before and after a warmed call in the gate profile. Dropping the result
returned usage to baseline in all three repetitions. These figures exclude
allocator rounding. The `retain-ints` control held 262,280 bytes in both
builds. Subtracting it gives 93 → 48 live bytes per string, or **109 → 64**
with one occupied slot. Spare array capacity brings the measured average
to 119 → 74 bytes per element.

Across 233,906 engine and parser cases, the stable results, step counts and
quota outcomes were unchanged. Peak usage fell in 20,503 cases and retained
bytes fell in 9,935. Four peaks rose because the initial vector capacity
changes subsequent doubling. The two `loop_string_build` modes needed 384
extra bytes each, and two site programs needed eight extra bytes each.

### Timing and tradeoffs

All 300 programs in `scripts/xipkit_bench.py` kept their outputs and step
counts. Tracked peak fell in 52 and rose in none. The seven-round runs on
a busy M4 flagged 36 baseline and 287 compact medians more than 20% above
their best sample. Six alternating before/after rounds at 30% of the
baseline iteration counts gave a median change of +0.8% across programs.
Individual round medians ranged from −10.8% to +26.9%, so the overall
timing is inconclusive.

The focused release comparison used 24 rounds of two baseline launches
and one compact launch, rotating through all six orders with the same
environment padding within each round. Each round compares the new time
to the mean of its two controls. The last column compares the two
identical baseline binaries. Both columns show median paired changes in
elapsed time. Positive values mean slower.

| Case | Compact | Baseline repeat |
| --- | ---: | ---: |
| `retain-strings-20` | −11.8% | −2.4% |
| `retain-json` | +12.9% | −0.4% |
| `string-interpolate` | +7.1% | +2.9% |
| `loop_string_build/metered` | +9.2% | −3.0% |
| `string_concat/metered` | +8.5% | −4.1% |
| `hash_lookup/metered` | +3.0% | −6.1% |

The retention case improved in 21 of 24 rounds. JSON and string building
each slowed in 18. Both also slowed in a separate 32-round paired run.
The JSON fixture retained the same bytes in both builds. Its product
names exceed 22 bytes, while its short keys and SKU values stay inline.
The follow-up below checks how much these timings depend on code placement.

### Compact strings across placements (VIBE-332)

The slowdown survived relinking. These are release builds of `16bf9c8b`
and `d067eef8` with SIMD on OTIS (Apple M4, Rust 1.100.1). The repeat
column compares two launches of the **same** pre-compact executable.
Positive changes mean slower. The three core cases use metering.

| Case | Compact | Slower placements | Repeat | Retired instructions per call, before → compact |
| --- | ---: | ---: | ---: | ---: |
| `retain-json` | +13.21% | 32/32 | +0.10% | 7,617,236 → 7,948,419 |
| `loop_string_build` | +4.41% | 30/32 | −0.13% | 2,144,410 → 2,215,485 |
| `string_concat` | +4.11% | 31/32 | +0.09% | 896,071 → 923,535 |
| `retain-strings-20` | −20.21% | 0/32 | −0.03% | 35,822,658 → 30,370,167 |
| `string-interpolate` | +3.19% | 31/32 | −0.26% | 26,633,457 → 26,983,259 |
| `hash_lookup` | +0.55% | 25/32 | 0.00% | 2,239,838 → 2,229,892 |

On the stock binaries, `scripts/compare.py --rounds 32 --target-ms 19`
timed the three metered core cases. Its first pass flagged both SIMD
builds for load. All four reliability checks passed on the repeat.
String building and concatenation slowed 4.44% and 5.26% with SIMD,
4.57% and 5.63% with the portable scanner. Both passes matched all
107,717 shared expectations in each build.

Sampling the compact build at 1 ms intervals showed JSON spending time
in both `Bytes::copy_small` and `Bytes::small`. The disassembly showed
separate calls even for inline tokens. Keeping the size checks and copy
charge together lets those tokens return without going through the
cleanup path for a heap string. Compact strings still reserve memory
before charging copy work.

Both append profiles showed time in `Kind::clone` and string destruction.
A local addition already stores the result in its slot. When the next
instruction discards the result, the VM can charge that pop at its own
source location and leave the value in the slot. Only callers that keep
the result need a copy.

After these changes (`9719fb18`), JSON improved 10.14% against the
merged compact build (`2d7b07a9`) but still took 1.72% longer than
`16bf9c8b`. The parser already checks whether a token fits inline.
Using that check to copy it directly through the metered byte helper
avoids the general string constructor.

The final sweep compared `2d7b07a9` with `71d8be4f`. It included a
repeat of the merged build and one launch of `16bf9c8b` in each group.
Times are medians of 192 batches per build. The last column compares
the revised time directly with that group's pre-compact launch. It
includes the intervening changes on master.

| Case | Before → revised (µs) | Change | Repeat | Revised vs. pre-compact |
| --- | ---: | ---: | ---: | ---: |
| `retain-json` | 462.82 → 411.97 | −11.59% | +0.31% | +0.10% |
| `loop_string_build` | 117.59 → 110.88 | −6.18% | −0.19% | −1.07% |
| `string_concat` | 44.49 → 40.32 | −9.61% | −0.34% | −5.18% |
| `retain-strings-20` | 1,390.99 → 1,376.11 | −1.24% | +0.06% | −21.09% |
| `string-interpolate` | 1,286.74 → 1,277.80 | −1.25% | −0.10% | −0.21% |
| `hash_lookup` | 84.52 → 83.28 | −0.79% | −1.15% | −5.00% |

JSON and concatenation improved at all 32 placements against the merged
build, and loop string building improved at 31. They retired 5.42%,
6.09% and 3.96% fewer instructions per call, respectively. The remaining
0.10% JSON difference from the pre-compact build is smaller than the
0.31% repeat difference. Load varied on this shared machine. Compare
paired changes within a sweep, since absolute times shifted between runs.

The merged and revised builds both charged 640,088 retained bytes for
10,000 strings and 424,570 for JSON. Across 233,906 engine and parser
cases, all steps, diagnostics and stable observations matched. Four
clock and UUID results varied. In replay `call10334`, one fewer timestamp
digit reduced both peak and retained memory by one byte. Repeating it
with equal timestamp widths restored both counts.

#### Measurement method

The [Mach-O relinker](mixed-text-placement/README.md) used
`--front-only --front-step 64 --count 32` and checked every text symbol
with `nm`. Each of six rounds visited all placements in shuffled order.
Each placement saw all six orders of baseline, identical repeat and
candidate, with the same environment padding within a group. For each
group, divide the candidate time by the mean of the two baseline times.
Take the median of these ratios at each placement, then the median over
placements. The repeat uses the second baseline label divided by the
first. No samples were excluded.

For instruction counts, subtract the shorter process total reported by
`/usr/bin/time -l` from the longer one and divide by the difference in
calls. Both lengths warm up 32 times. Counts are medians of four
differences per stock binary, alternating which build runs first.
[Samples, orders, hashes, profiles and counters](results/string-storage/arm64-compact.json.gz)
include the iteration counts for the three [ordinary programs](ordinary-programs/cases.json)
and three [core fixtures](../scripts/fixtures.py).

## Earlier vector storage

For measurements of the inline representation, see
[Inline strings and symbols](inline-strings.md).

Heap-sized runtime strings keep their `Vec<u8>` in their owning Arc and create a separate
shared vector owner only when imported into another budget. Host values and
compiler strings use the shared representation from creation. Imports, compiled
constants, and bytecode literal deduplication still share the original buffer;
an imported value does not keep its source call's budget alive.

The one-word string handle preserves the size of `Value` and VM frames. Its
tag selects the owned or shared Arc layout. Both layouts combine their storage
and header charges, which always belong to the same budget. Sharing uses a
`OnceLock` to transfer vector ownership once, including concurrent imports.

### Measurements

Baseline: `690d834b64203f2667fa46fa178519689fd5464f`. After: the source patch in
the evidence archive, SHA-256
`91b9139100acd4668bb93a0bdaefb1b35c90413065893c942e0906945ae11083`.
Measurements use an Apple M1 Max, arm64 macOS 27.0.1, Rust 1.98.1. The normal
`scripts/compare.py --suite json --rounds 8 --baseline <preserved binaries>`
rotates all four before/after portable/SIMD variants. Allocation instrumentation
is separate from timing; RSS is sampled in fresh processes. No rounds are
excluded. These are local arm64 measurements, not x86_64 performance claims.

The 1 MB metered workloads below show before → after. Requested bytes are
decimal MB; timings are medians in milliseconds.

| Workload | Allocations | Allocated MB | SIMD ms | Portable ms |
| --- | ---: | ---: | ---: | ---: |
| Parse | 89,841 → 77,003 | 8.250 → 7.942 | 8.696 → 8.730 | 8.817 → 8.680 |
| Typed shape | 89,842 → 77,004 | 6.608 → 6.300 | 10.998 → 11.324 | 11.167 → 11.083 |
| Typed array | 89,831 → 76,996 | 6.608 → 6.299 | 11.011 → 11.414 | 11.147 → 11.085 |
| Projection | 98,430 → 85,594 | 8.581 → 8.273 | 15.292 → 15.338 | 15.303 → 14.974 |
| Stringify | 83,407 → 83,406 | 8.770 → 8.052 | 11.422 → 11.370 | 11.453 → 11.316 |

Parsing removes approximately 14% of allocations and 4–5% of allocated bytes;
projection removes 13% of allocations. Stringify's allocation count is almost
unchanged, while its smaller imported headers reduce allocated bytes by 8.2%.
The timing tradeoff remains visible: SIMD typed-array parsing is 3.66% slower,
and typed-shape parsing is 2.96% slower. Across all 38 cases, SIMD median changes
range from −2.32% to +3.66%; portable changes range from −3.81% to −0.56%.

[All measurements](results/string-storage/summary.json) include both accounting
modes, every input size, allocation counts, requested bytes, tracked memory,
RSS, and all timing samples. The [evidence archive](results/string-storage/arm64-evidence.tgz)
contains raw measurements, inputs, build metadata, and the source patch.

### Accounting

On 64-bit targets, a new runtime string allocates a 72-byte header instead of
the previous two headers totaling 96 bytes. It reserves 112 bytes: the 72-byte
owner plus a possible future 40-byte shared vector owner. That promotion must
remain possible after the creating call has ended. Imported and compiler
strings reserve 80 bytes instead of 96 bytes. Buffer-capacity charging is
unchanged.

Consequently, lower actual allocations do not imply lower tracked memory for
every operation. The 1 MB parse case's tracked peak rises from 9,013,059 to
9,218,403 bytes; stringify's falls from 10,520,461 to 9,802,125 bytes. This
conservative accounting includes promotion headroom before the allocation
happens and keeps each call's ownership independent.

The paired audit covers all 233,882 engine/parser cases. It finds no stable
non-quota observation changes and no step-count changes among cases that
succeed in both builds. Memory counters change in 92,956 cases. Among tightly
limited replay cases, 3,203 now succeed, one newly exceeds its memory limit,
and 1,654 still exceed a memory limit at a different point. No compile outcome
changes. The same four clock/UUID-dependent replay cases retain their existing
variable observations.

Affected counters are recorded twice through the golden runner. Observations,
unaffected counters, and pre-existing counter offsets are preserved. The
[complete audit](results/string-storage/counter-audit.json.gz) retains every
counter delta and quota transition.

### Verification

Both scanner variants pass all 107,693 shared fixture expectations with equal
accounting. All six engine/parser golden corpora pass. Five strict-provenance
Miri tests cover both handle layouts, concurrent sharing/imports, independent
budget lifetimes, rejected imports, empty buffers, and spare capacity. Existing
compiler-constant and cross-call lifetime regressions also pass under Miri.
