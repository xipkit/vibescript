# Disabling execution accounting (`--no-accounting`)

VIBE-237 adds `CallOptions::accounting` (default `true`) and `--no-accounting` on `vibes run` and the flat CLI form so developers can run trusted scripts without recording step and tracked-memory counters.

Because step and memory quotas require those counters, disabling accounting requires unlimited step and memory quotas (`Limits { steps: None, memory_bytes: None, .. }`, which is the default under `vibes run`'s `xhigh` profile). Combining `--no-accounting` / `accounting: false` with a finite step or memory quota fails before execution. Recursion limits, cooperative cancellation, deadlines, fixed language guards, and allocation ownership isolation remain active.

## Method

- Host: `darwin`, Apple M4, macOS 27.2.1 (`arm64`), `rustc 1.98.1` (`48a229cea`), release profile (thin LTO, 1 codegen unit, `overflow-checks = true`, default SIMD feature enabled).
- Reproducer: `scripts/bench_no_accounting.py` compares the same release binaries in alternating paired rounds (`AB`, `BA`, `BA`, `AB`, ...) with unlimited step and memory quotas (`accounting: true` vs `accounting: false`):
  - **Compiled-once calls** (`examples/compare`, 12 paired rounds, ~75 ms per case per round): verifies identical result JSON/digests, positive stock counters, and all-zero counters (`steps = 0`, `tracked_peak_bytes = 0`, `tracked_retained_bytes = 0`) when accounting is disabled.
  - **Whole-process CLI runs** (`vibes run` vs `vibes run --no-accounting`, 24 paired rounds after 1 warmup per mode): verifies identical stdout, empty stderr, and matching flat-form `--stats` output (`steps=0 peak_bytes=0 retained_bytes=0`).

## Paired results

### Compiled-once execution (unlimited quotas, 12 rounds)

Every case produced identical output digests and reported `0` for `steps`, `tracked_peak_bytes`, and `tracked_retained_bytes` with accounting disabled.

| Case | Stock steps | Stock peak B | Stock µs | No-accounting µs | Median change | Paired median |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `aoc_day2_1057` | 100,349 | 28,680 | 560.25 | 556.85 | -0.61% | -0.02% |
| `numeric_loop` | 15,030 | 1,464 | 34.23 | 30.66 | -10.44% | -11.05% |
| `array_map_select` | 36,525 | 46,904 | 102.24 | 96.94 | -5.19% | -5.11% |
| `record_build` | 54,043 | 235,920 | 256.95 | 241.67 | -5.95% | -5.77% |
| `glue_orders` | 27,418 | 126,448 | 155.96 | 152.17 | -2.43% | -2.74% |
| `json_transform` | 6,111 | 23,990 | 27.46 | 26.93 | -1.92% | -1.86% |
| `json_object_512` | 9,455 | 39,136 | 40.86 | 40.77 | -0.21% | -0.20% |
| `json_object_2048` | 39,050 | 149,728 | 171.16 | 169.09 | -1.21% | -1.37% |

### Whole-process CLI (`vibes run` vs `vibes run --no-accounting`, 24 rounds)

| Case | Stock ms | No-accounting ms | Median change | Paired median | Flat `--stats` (stock -> no-accounting) |
| --- | ---: | ---: | ---: | ---: | --- |
| `aoc_day2_1057` | 3.699 | 3.692 | -0.18% | +0.18% | `steps=100352 peak_bytes=27672 retained_bytes=0` -> `steps=0 peak_bytes=0 retained_bytes=0` |
| `record_totals_cli` | 6.660 | 6.436 | -3.35% | -3.48% | `steps=952744 peak_bytes=32976 retained_bytes=0` -> `steps=0 peak_bytes=0 retained_bytes=0` |

## Notes

- On the 1,057-instruction AoC Day 2 Part Two string-splitting workload, disabling counters is essentially flat (-0.61% compiled-once, -0.18% whole CLI), consistent with the card's prototype observation.
- Tight step-bound loops (`numeric_loop`, -10.44%) and allocation-heavy workloads (`record_build`, -5.95%; `array_map_select`, -5.19%) show modest speedups from skipping step-counter arithmetic and atomic memory-ledger updates while keeping allocation ownership and 16-step cancellation/deadline polling intact.
