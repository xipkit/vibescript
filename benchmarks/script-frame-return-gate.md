# Ordinary script return trial

VIBE-226 closes the VIBE-225 trial. The in-place frame drop improved recursive calls, but the final release binaries exceeded the 3% regression limit. Keep the existing general unwind on master.

Baseline `006c59fb` and candidate `aa848ad2` used Rust 1.99.1 and the unpadded release profile. Each host ran eight rotated 150 ms rounds for all 202 core cases, including metered and unlimited modes in portable and SIMD builds. The Intel Core Ultra 9 285H ran on P-core 4 with ASLR disabled. The Apple M4 ran on OTIS. Direct calls, Fibonacci, block yield, method calls and all sweep increases above 3% received eight paired 500 ms rounds. Percent changes are medians of within-round ratios.

## Metered call confirmations

Times are microseconds per invocation.

| Workload | M4 portable | M4 SIMD | Intel portable | Intel SIMD |
| --- | ---: | ---: | ---: | ---: |
| `function_calls` | 47.00 → 46.19 (-1.54%) | 47.19 → 45.66 (-2.29%) | 65.56 → 63.21 (-3.27%) | 65.90 → 63.17 (-4.32%) |
| `upstream_fibonacci` | 33.20 → 32.06 (-3.59%) | 33.45 → 32.01 (-4.30%) | 43.82 → 42.17 (-3.85%) | 43.27 → 42.05 (-2.75%) |
| `block_yield` | 134.79 → 128.77 (-3.98%) | 132.55 → 129.48 (-2.54%) | 157.57 → 151.47 (-3.87%) | 157.74 → 152.01 (-3.74%) |
| `method_calls` | 94.32 → 92.96 (-1.17%) | 94.03 → 92.82 (-1.19%) | 149.02 → 147.09 (-1.77%) | 149.49 → 147.63 (-1.42%) |

## Regression confirmations

| Host | Workload and mode | Build | Full sweep | 500 ms confirmation |
| --- | --- | --- | ---: | ---: |
| M4 | `numeric_loop/metered` | portable | +4.07% | -1.13% |
| M4 | `json_transform/metered` | portable | +7.16% | -0.61% |
| M4 | `json_transform/unlimited` | portable | +7.45% | -0.87% |
| M4 | `json_transform_cap/metered` | portable | +5.01% | -1.30% |
| M4 | `json_transform_cap/unlimited` | portable | +5.16% | -1.02% |
| Intel | `json_parse_escaped_4k/metered` | portable | +12.40% | +4.60% |
| Intel | `json_parse_escaped_4k/metered` | simd | +3.16% | +3.58% |
| Intel | `json_parse_escaped_4k/unlimited` | portable | +11.04% | +6.28% |
| Intel | `loop_array_build/unlimited` | simd | +3.22% | +1.81% |

Allocation counts, allocated bytes, VM steps and tracked peak and retained bytes matched across all 808 host/build/case comparisons. No fresh-process RSS increase exceeded 3%. The sweep reported zero disturbed rounds on either host.

## Interpreter layout and behavior

In both feature builds the simple loop kept its prologue, mnemonic sequence and local branch targets. Its symbol occupied 13,672 bytes on M4 and 18,384 bytes to the next symbol on Intel, with 848 and 776 bytes of local stack reservation. Frames stayed at 136 bytes. The general dispatcher grew by 148 bytes on M4 and 192 bytes on Intel with the same stack reservations. The program reference, argument binding and frame reclassification used their existing paths.

Of 233,902 paired engine observations, 233,898 were byte-identical. Only the values of four clock-dependent replay fixtures varied. Across 11,775 step and memory limits, the result, error and location matched the baseline for recursion, an early loop return, pooled and nonlocal returns, ensure, and a call during string interpolation. The native CLI returned 152 across recursion and an early return in a required file. A VM test inspected the loaded program after nested script calls and found its file environment unrooted. Host-block reentry, portable and SIMD suites, the local gate and the WASI suite and filesystem witness passed.

VIBE-223 had no published candidate at the time of this comparison. The evidence includes the exact diff, fixture iterations, per-round samples, counters, RSS, executable hashes, layout audit and measurement scripts. [Download the evidence](results/script-frame-return-gate.json.gz).
