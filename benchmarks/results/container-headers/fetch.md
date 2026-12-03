# Small-hash fetch after container compaction

On the Apple M4, shrinking container headers made repeated hash fetches slower even though lookup charged the same work. The revised dispatch gives fetch its own frame and borrows both the receiver and the selected slot. A successful fetch clones the slot once at the point where the result needs an owned value.

## Lookup throughput

Median microseconds for the indexed `hash_lookup/unlimited` script, which imports a 64-entry hash and fetches `k31` 1,000 times. Each release binary ran at 32 launch environments through a fixed executable path. The control repeats the base binary.

| Rust and scanner | Pre-compaction base | Same-binary control | Compact headers | Borrowed fetch |
| --- | ---: | ---: | ---: | ---: |
| 1.98.1 portable | 80.90 | 80.57 | 86.43 | 72.02 |
| 1.98.1 SIMD | 79.82 | 80.07 | 86.51 | 71.94 |
| 1.99.1 portable | 78.11 | 78.06 | 85.37 | 71.50 |
| 1.99.1 SIMD | 78.08 | 78.29 | 84.47 | 70.66 |

All ten lookup rows beat the pre-compaction base on both fastest time and median in all four builds. This includes metered and unlimited execution, the capability fixture, the eight-entry linear scan and the 512- and 2,048-entry dictionaries. A separate sweep of 256 launch environments in 16-byte steps put the fastest indexed and linear calls 9.0–11.3% and 4.2–5.6% ahead of base respectively. Their medians improved 7.5–11.5% and 4.6–8.3%. Hardware counts at N and 3N showed 4.3–5.9% fewer retired instructions on the small-hash rows. All benchmark digests and logical step counts agreed across arms.

On Shannon's Intel Core Ultra 9 285H, all ten lookup medians beat base on Rust 1.98.1 in both scanner modes over 20 launch positions. The indexed unlimited script improved 20.0% portable and 19.6% SIMD.

## Frame probes

The eight-key fetch calls the equality closure from `Hash::find_bytes` inside `collections::lookup`. The distinct `find_linear_bytes` helper serves other hash operations. On Rust 1.98.1 SIMD, the pre-compaction and compact builds both reserve 176 bytes in `members::direct::call`, 400 in `collections::lookup` and 128 in the equality closure.

Two enclosing VM frames also shrank. The local reservation in `Run::until` fell by 96 bytes and the one in `Run::advance` by 608. The following diagnostic builds restored the old reservations with uninitialized locals. Disassembly verified each frame size. These are median time changes against the pre-compaction base across 64 launch environments, with the same compact headers in every probe.

| Eight-key row | Same-binary control | Compact headers | Restore collection method | Also restore until | Also restore advance | Restore all three |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Metered | −0.28% | +4.18% | +4.16% | +0.41% | −0.99% | −0.80% |
| Unlimited | +0.05% | +4.52% | +4.75% | +0.31% | −1.03% | −0.67% |

With the collection frame restored, restoring either enclosing VM frame recovered the eight-key row. This localizes a second sensitivity to the caller stack. The precise hardware mechanism remains open.

Moving fetch out of the large match left the indexed row 8.4% behind base. Passing the direct receiver by reference reduced that to 4.7%. Returning a reference from lookup put the indexed row 10.7% ahead of base and the eight-key row 4.3% ahead, with the same hash search and equality implementations.

## Record and JSON controls

The four M4 suite medians ranged from −0.5% to +0.5% for the 20 record rows and from −0.8% to +0.1% for the 38 JSON rows against the pre-compaction base. Individual stock executables showed larger differences. In the point-record guard, the script imports 500 hashes containing two-integer arrays and reads the outer array's length once.

The table compares the patch with the compact-header build on Rust 1.98.1. Stock changes use 64 randomized launch positions. The relinks pin the import and destruction functions at matching addresses. The SIMD experiment also pins the JSON writer, scanning and budget functions. The portable sweep moves only `import_value` and the SIMD sweep moves only `write_text`, four bytes at a time. Every other symbol retains its address between successive placements in each arm. The last two columns are median paired changes over 32 placements with four runs per placement.

| Row | Stock | Same-binary relink control | Patched relink |
| --- | ---: | ---: | ---: |
| Point records, portable metered | +1.08% | −0.05% | −0.41% |
| Point records, portable unlimited | +1.03% | +0.07% | +0.88% |
| Point records, SIMD metered | +3.05% | +0.68% | +0.19% |
| Point records, SIMD unlimited | +2.89% | +0.33% | −0.54% |
| JSON stringify 256 KiB, SIMD metered | +1.45% | +0.22% | +0.63% |
| JSON stringify 256 KiB, SIMD unlimited | +2.17% | −0.02% | +0.46% |

The ten pinned portable routines had the same disassembly after normalizing relocation operands. Stock point-record instruction counts changed by less than 0.03% against compact headers. Indexed fetch improved at every matched placement in both experiments.

The 1.99.1 compact-header build already carried a 6.4–7.0% point-record import loss, a 3.7–5.3% metered record-update loss and a 2.5–2.6% metered 256 KiB stringify loss against the pre-compaction base. VIBE-251 tracks the record workloads and VIBE-252 tracks stringify.

## Revisions and samples

The pre-compaction base is `9cc23027`, the compact-header build is `6966adea` and the patch is `b53b0b65`. All 233,906 engine/parser golden observations kept their phases and counters when both executables ran with the same fixture paths. Four clock-dependent replay cases differed only in value. The archive contains per-position timings, hardware counts, binary hashes and the matched symbol addresses. [Compressed measurement data](fetch.json.gz)
