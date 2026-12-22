# Inline strings and symbols

Strings and symbols through 14 bytes occupy the existing 16-byte Value slot.
Their payload accepts arbitrary bytes, including zero and invalid UTF-8. The
containing slot already pays for their storage, so a scalar copy, clone or
cross-budget import reserves no additional bytes. Runtime strings of 15–22 bytes use
[one compact allocation](string-storage.md). Longer strings retain their
original vector capacity. Each importing budget pays independently.

Host callers with borrowed bytes can use `Value::bytes_from_slice` and
`Value::symbol_from_slice`. The owned constructors continue to accept any
`Into<Vec<u8>>`. Builders that decode, format or concatenate into a scratch
buffer still charge that buffer while it exists. Finishing an inline value
releases it, including any spare capacity.

## Accounting

The six engine/parser corpora contain 233,902 cases. Across cases that
succeeded in both builds, 113,840 had a lower tracked peak and 58,382 retained
fewer bytes. None increased either counter, and all kept their step counts.
17,680 memory-limited replays now succeed. Another 1,653 still exceed their
memory limit later in execution. Four previously variable clock/UUID cases
kept their outcome class. Recording affected cases twice preserved pre-existing
counter offsets and all observation files.
[Complete paired audit](results/inline-strings/counter-audit.json.gz).

## Lookup, concatenation and array import

The first arm64 build took 7–8% longer on repeated short-key fetches and
12% longer on repeated concatenation. A profile of the eight-entry lookup
showed the keys reaching a variable-length byte comparison. Fetch now keeps
the byte representation through the hash probe and compares equal-length
inline payloads in their fixed-width slots. Length mismatches and identical
empty strings still incur no byte-work charge. Concatenation uses the string
operands it already owns.

The integer-array sum fixture also exercises array import. The release
disassembly showed a general `Kind::clone` call inside the import loop.
Copying the integer payload directly avoids that call on the integer branch.
Running the paired golden audit again after these changes found no new
stable counter or observation differences.

| Metered fixture | Baseline instructions/call | Initial inline storage | Revised |
| --- | ---: | ---: | ---: |
| Sum 1,000 integers | 233,035 | 238,903 | 229,283 |
| Fetch 1,000 times from 64 keys | 2,635,424 | 2,640,212 | 2,591,523 |
| Fetch 128 times from eight keys | 441,676 | 445,440 | 436,019 |

These are medians of three differential arm64 process counts. Each pair ran
700 and 2,100 calls with identical warmups and alternating order.

## Paired benchmarks

The baseline was `20247675` and the measured implementation was `476d6144`.
Both machines ran Rust 1.99.1, the release profile and both scanner modes.
Each of the four suites ran four counterbalanced rounds at the harness’s 25 ms
target. All 32 suite/build/scanner timing reliability checks passed. The table
shows the median of per-case changes in elapsed time, with negative values
indicating faster execution. Each count includes metered and unlimited cases.

| Suite | Cases | Apple M4 SIMD | Apple M4 portable | Intel Core Ultra 9 285H SIMD | Intel portable |
| --- | ---: | ---: | ---: | ---: | ---: |
| Core | 202 | −1.23% | +0.23% | −2.54% | −3.01% |
| JSON | 38 | −2.59% | −1.28% | −9.30% | −9.49% |
| Text | 66 | −2.96% | −1.05% | −3.24% | −2.68% |
| Site | 392 | −4.00% | −4.52% | −11.43% | −9.38% |

Across all 698 cases in both modes on each machine, allocation count,
allocated bytes, tracked peak, retained bytes and logical steps either held
steady or fell. In the 1 MB JSON parse, allocations fell from 77,003 to
64,150, tracked peak from 9,218,403 to 8,415,120 bytes and retained memory
from 8,167,437 to 7,364,416 bytes. Arm64 SIMD process RSS fell from
42.07 MB to 37.96 MB and x86_64 SIMD from 40.93 MB to 37.19 MB.
The Lychrel workload saved 91 of its original 69,681 allocations.

Sixteen paired footprint rounds found 105,166 fewer live bytes and 6,750
fewer allocations when holding 100 compiled scripts on each machine. Across
1,000 calls, the sum of retained bytes fell from 2,241,090 to 1,389,310.
A separate 64-pair cold-process check put 100-script compile time within
1% on both machines. The 1,000 calls took 1.62% less time on arm64 and
8.61% less on x86_64. The stripped CLI grew by 33,408 bytes on arm64 and
46,056 bytes on x86_64. At 100 scripts, process RSS rose by 49,152 bytes
on arm64 and fell by 217,088 bytes on x86_64.

Two timing regressions survived focused rechecks. On arm64, 1,000 indexed
fetches from 64 short keys took a median 2.30% longer across 32 binary
placements. The eight-key linear lookup improved at every placement
(median 10.32%) and integer-array sum had a median change of −0.26%.
Each front pad shifted every text symbol by 64 bytes, and each placement
had four counterbalanced samples. The literal-only short-string control
improved, while a 19-byte heap-key fetch also slowed. On x86_64, the
16 KiB ASCII downcase took 5.88% longer with SIMD in the metered run and
5.73% longer in the unlimited run. Both reproduced in all eight rechecks.
Portable downcase improved in the same experiment.

The compressed JSON contains per-case measurements, binary hashes, compiler
versions, repeated cold timings and focused rechecks. [arm64 results](results/inline-strings/arm64.json.gz),
[x86_64 results](results/inline-strings/x86_64.json.gz), and
[arm64 placement and instruction-count samples](results/inline-strings/arm64-hot-paths.json.gz).

The x86_64 downcase output loop uses the same 21 instructions in both
binaries. In the stock binaries its first instruction moves from
`0x3b5240` to `0x3b94a0`. Relinking the loop's enclosing function at 16
positions in each build, 16 bytes apart, kept every other text symbol fixed.
Across four paired repeats per position, the median change was −1.49%
(range −8.62% to +2.51%, slower at four positions). The stock-binary loss
therefore depends on placement. [Loop disassembly and paired placement samples](results/inline-strings/x86_64-downcase.json.gz).
[VIBE-229](downcase-placement/README.md) moved all code together and
shuffled function order: most of the loss is placement and about 2% remains
across random function orders. Case mapping no longer rescans ASCII text,
which makes the case faster than the baseline at every layout measured.

Routing heap-key probes back to the slice comparison moved the 19-byte-key
control from +7.53% to +6.07%, but worsened the short-key control from +2.28%
to +10.80%. The measured implementation retains fixed-width key comparison.

## Indexed fetch on Apple M4

Preparing a statically bound hash builtin used to leave the VM's simple loop
on every call. The compiler now marks these preparations so an ordinary hash
can stay in the loop and charge the instruction there. Objects still resolve
fields before evaluating arguments.

| Metered fixture | With inline strings | With direct preparation | Paired change across 32 placements |
| --- | ---: | ---: | ---: |
| 1,000 fetches from 64 keys | 87.48 µs | 75.95 µs | −13.06% (−16.32% to −11.07%) |
| 128 fetches from eight keys | 14.20 µs | 12.86 µs | −9.39% (−11.04% to −6.39%) |
| Sum 1,000 integers | 9.41 µs | 9.39 µs | 0.00% |

These are release builds of `837a6b25` and `b27b5253`. Each of four
counterbalanced rounds visited 32 text placements, audited with `nm`,
64 bytes apart. Times are medians of the per-call timings from 128 batches per build. Percent changes
are medians of the 32 within-placement paired changes. Against the pre-inline
build (`20247675`), indexed fetch improved 10.92% and linear fetch improved
17.87%. Both improved at every placement.

The pre-inline disassembly reads a tag and heap pointer from the key slot.
With inline strings, the VM moves the 16-byte value onto the operand stack,
and the probe reads the representation and length from that slot before
hashing. Copying the inline key into a fresh 16-byte-aligned local before
the probe took 1.90% longer for literal keys and 2.41% longer for pre-bound
keys in 12 paired rounds. That experiment leaves the hardware cause unresolved.

A diagnostic binary selected the old or new preparation at compile time for
the same script. Indexed fetch improved 10.97% across its 32 placements.
The 19-byte heap key and the pre-bound short key improved 9.78% and 12.07%
in stock placement. Importing the 64-entry argument alone and doing its first
fetch were within 0.4% in both key sizes.

A separate 32-placement sweep interleaved each build with a second run of
the identical baseline binary for all 20 fixtures. Indexed fetch improved
13.49%, with a +0.16% baseline repeat. All seven direct hash builtins
improved. The object fallback changed +0.36% in a separate same-binary check.

Across 392 site cases, the median paired time was 4.56% lower with SIMD and
4.59% lower with the portable scanner than before inline strings. Against
the preceding inline build the SIMD suite changed +0.55%. All 233,902 golden
cases kept their counters and diagnostics. Four previously variable replay
cases differed only in their returned value.
[Raw samples, binary hashes, disassembly and import controls](results/inline-strings/arm64-fetch.json.gz).
