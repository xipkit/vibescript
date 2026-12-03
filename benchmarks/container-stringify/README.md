# M4 nested-record stringify after container compaction

Argument import accounts for most of the extra time in the metered
`json_api_stringify_256k` API call. At matched code addresses, copying the
host packet into the call budget cost an extra 29.6 µs portable and 36.4 µs
SIMD. The JSON writer differences were 4.4 µs and 2.1 µs respectively.
Removing the writer from the original executables also preserved the slowdown.

The comparison is `9cc23027` (base) versus `6966adea` (compact headers) on
OTIS, Apple M4, macOS 27.0.1, Rust 1.99.1, release with thin LTO. VIBE-251
tracks import costs on the separate point-record fixture. The nested packet
here provides a second workload against which to check a change to import.

## End-to-end API time

Both columns of percentages are medians of **paired** time differences in
percent, one head/base or repeat/base ratio per launch environment. Before
and after times are individual medians. The repeat arm runs the base binary
again at the same position.

| Uninstrumented build | Before (µs) | After (µs) | Change | Base repeat |
| --- | ---: | ---: | ---: | ---: |
| Portable, stock placement | 1,955.6 | 2,008.4 | +2.50% | −0.13% |
| SIMD, stock placement | 1,947.2 | 1,995.4 | +3.08% | +0.36% |
| Portable, matched addresses | 1,961.9 | 2,003.1 | +2.04% | +0.52% |
| SIMD, matched addresses | 1,959.7 | 1,986.9 | +1.56% | −0.01% |

## Where the call spends the difference

A diagnostic build timed the positional `ctx.import(arg)` in `bind_entry`,
the typed parameter check in `check_entry`, and the script-facing call to
`stringify_with_limit`. Each timer fired exactly once per measured call.
The remaining time includes VM setup, cleanup and dropping the imported
packet. Each row below uses the same 16 matched placements. Medians of
paired differences need not add to the median total.

| Phase | Portable before → after (µs) | Paired change | Base repeat | SIMD before → after (µs) | Paired change | Base repeat |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Import | 715.6 → 752.2 | +4.04% | +0.40% | 712.6 → 754.3 | +5.08% | +0.35% |
| Check argument type | 468.6 → 468.3 | −0.73% | −0.52% | 468.5 → 466.8 | −0.63% | −0.24% |
| Serialize | 629.4 → 635.1 | +0.72% | −0.67% | 612.8 → 618.2 | +0.34% | −0.57% |
| Remaining call time | 155.1 → 149.4 | −4.73% | −0.40% | 156.8 → 151.4 | −2.55% | −0.46% |

Import slowed at 15 of 16 placements portable and all 16 SIMD, taking the
median of each placement's four paired changes. The corresponding writer
counts were 11 and 9. Resampling the 16 placements as groups (7,000
bootstrap draws, seed 252) gave descriptive 95% intervals of +3.0% to +5.3%
and +3.9% to +5.6% for import. Both writer intervals included zero
(−0.3% to +1.5% and −0.4% to +1.7%). These intervals describe the sampled
placements on this machine.

A fresh extraction and rebuild of both revisions reproduced all 35 entry
addresses at every placement. In that replay, matched import took 4.29%
longer portable and 4.78% longer SIMD. The writer took 0.94% and 0.88%
longer, and the uninstrumented whole call took 1.73% and 1.70% longer.

Adding the clocks also changes code generation. At matched addresses the
instrumented total grew 1.32% portable and 1.92% SIMD. A separate sweep
used the saved VIBE-216 executables from the original VIBE-249 measurement
and changed only the script. Every call still received the same host packet.

| Script on saved binaries | Portable change (base repeat) | SIMD change (base repeat) |
| --- | ---: | ---: |
| Original typed parameter, one write | +2.78% (−0.12%) | +2.50% (+0.28%) |
| Typed parameter, return an empty string | +3.80% (+0.40%) | +2.64% (−1.13%) |
| Parameter typed as `any`, return an empty string | +6.17% (+0.57%) | +6.96% (+0.64%) |
| Extra write, estimated as (four writes − one write) / 3 | +0.05% (+0.26%) | +1.60% (+0.38%) |

The empty-body controls include import and destruction. The marginal-write
control keeps one import and one entry check per call. The four-write and
one-write scripts return identical bytes. Their step counts are 467,622
and 259,605 on both revisions. The direct timers separate import from cleanup.
The results localize the cost to import, while its instruction- or
allocator-level cause remains open.

## Measurement and replay

The existing fixture generates 1,612 records, each with a tags array and a
detail hash. Both revisions produced the independently expected 261,330-byte
UTF-8 string, with digest `c3e2dd778822d12c` for its JSON-encoded return
value. The original call used 259,605 steps and retained 262,256 tracked
bytes on both. Peak tracked bytes fell from 1,774,720 to 1,632,776.

Portable stack samples identified the import loop, type visitor, hash
search, value destruction, writer and scanner among the hot routines.
The linker experiment orders 35 routine entries into slots sized for the
largest implementation in each slot. Rust 1.99.1's object text alignment
otherwise constrains where the linker can place individual entries. The
experiment changes the text section alignment to four bytes in copies of
the runtime and example objects. Instructions, data sections and relocation
records in the input objects are preserved. Padding before each routine
makes its final address match across both revisions, scanner modes and
clock configurations. The entire group moves in eight-byte steps over
16 placements. `nm` checks every selected entry between its surrounding pad
symbols on every relink. The archive records preferred Mach-O addresses. The runtime ASLR slide can
differ on each launch. Other functions, stack frames
and heap allocations can still differ across binaries.

Each sweep uses a fixed launcher path and 64 distinct, randomly ordered
environment sizes from 0 through 4,080 bytes of padding in 16-byte steps.
The paired configurations share each environment. Each placement gets
four sizes. Configuration order is shuffled within each round. Each
process validates once, warms up for ten calls, then times ten more.
Compilation, parsing the host packet and encoding the result for comparison
take place outside the call timer. The primary and script-control sweeps
use separate seeds. [Raw times, addresses, binary hashes and counters](m4.json.gz)

To replay on arm64 macOS, use Rust 1.99.1 and a Cargo cache populated for
the locked dependencies. Set `BUILD` to a fresh absolute directory on the
build drive and run these commands from the repository root.

```sh
benchmarks/container-stringify/capture.sh "$BUILD"
export TMPDIR="$BUILD/tmp"
python3 benchmarks/container-stringify/place.py "$BUILD"
python3 benchmarks/container-stringify/measure.py "$BUILD"
python3 benchmarks/container-stringify/controls.py "$BUILD" "$BUILD/stock"
```

The capture script extracts both revisions and applies the phase probe only
to its scratch sources. The last command uses rebuilt stock executables.
To repeat the script controls with the saved executables, pass their
directory as its second argument. The raw outputs are `addresses.json`,
`samples.json` and `controls.json` in the build directory.
