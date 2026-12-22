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
The timing differences warrant a check across binary placements.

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
