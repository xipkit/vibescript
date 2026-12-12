# xipkit bench

Measure 300 deterministic Vibescript programs on one runtime revision. From
the repository root, use Python 3.10+ and the project's Rust toolchain.

```sh
python3 scripts/xipkit_bench.py > before.json
# Make the runtime change, then run the same selection on the same machine.
python3 scripts/xipkit_bench.py > after.json
python3 scripts/xipkit_bench.py --compare before.json after.json
```

The first run builds the locked release example with Cargo. With dependencies
cached, set `CARGO_NET_OFFLINE=true` for an offline run. Cargo's cache and
target directory overrides are respected. Progress goes to stderr. Redirect
stdout to a fresh path outside the checkout to keep the recorded Git status
clean. A failed run exits nonzero without emitting a report.

```sh
python3 scripts/xipkit_bench.py --list --tag accounting
python3 scripts/xipkit_bench.py --validate
python3 scripts/xipkit_bench.py --size really-large
python3 scripts/xipkit_bench.py --size middle --match atlas
python3 scripts/xipkit_bench.py --tag json --size small --rounds 15 --target-ms 20
python3 scripts/xipkit_bench.py --source model/mixer
```

Filters intersect. `--validate` uses the faster-building gate profile and
checks answers without timing. Both the local gate and CI run it. Use
`--source ID` to inspect the exact Vibescript the harness compiles, including
generated applications. `--list` includes the measured source line count.

## What's in a run

All [300 entries](manifest.tsv) were written for benchmarking. The 224
borrowed site, kit, core and API programs remain in their own suites.
Counts exclude blank lines, comment lines and the inputs supplied by Python.

| Size filter | Lines | Programs | Work |
| --- | ---: | ---: | --- |
| small | 1–19 | 273 | Focused loops, data transformations and calls |
| medium | 20–349 | 6 | Stateful objects, recursion and multi-step operations |
| large | 350–999 | 3 | Original business applications |
| middle | 1,000–8,999 | 15 | One subsystem per run, currently 1,805–2,074 lines |
| really-large | 9,000+ | 3 | Integrated applications |

The [279 kernels](program/) include the original 73 focused programs with
larger batches for short calls and 206 new programs. For example, the
`feed_` programs read the same 297,464-byte [product export](../../scripts/xipkit_inputs.py)
and exercise projection, grouping, indexing, serialization and invalid input.
Other JSON programs build documents in the VM. The `host_` and `callback_`
programs use the local capability and block probes. No network calls are timed.

The three [original applications](app/) retain their complete JSON reports
and invariants for double-entry reconciliation, warehouse reservations and
incident paging. Every entry has a fixed [answer](answers.json). Feature
tags overlap. Use `--tag` to isolate workloads such as `ledger`, `rounding`,
`classes`, `closures`, `recursion`, `modules`, `host`, `regex` or `time`.

## Integrated applications

The target was **50–150 ms per call** on the M4. That gives sustained work
well beyond the short kernels while keeping a seven-round run practical.
Each application runs five stages in sequence. Standalone stages use
synthetic input records, so each stage can be compiled and exercised without
running the previous stages.

- The [mixer](models/mixer.flow) synthesizes 384 frames, equalizes the
  instruments, controls dynamics, places sources in stereo and masters the
  output to integer PCM. Its 175 paths include delay lines, filters, envelopes,
  side-chain compression and loudness metering.
- The [atlas](models/atlas.flow) builds a 16×10 terrain grid, models drainage,
  classifies land cover, estimates routes and draws color and print layers.
  Its 184 paths include weighted stencils, downhill walks, local travel costs,
  bilinear resampling and error diffusion.
- The [retail planner](models/retail.flow) forecasts 224 days of demand, buys
  stock, allocates perishable lots, settles accounts and compares cash
  scenarios. Its 270 paths include seasonality, packing, FIFO expiry,
  settlement delays, currency rounding and credit limits.

These are synthetic models. Each row in a `.flow` file defines one named
stream. For example, `season combined cycle:7 sub:combined abs quantile:12:80`
estimates weekly seasonality, computes the absolute deviation from observed
volume and takes a rolling 80th percentile. Bracketed headers name each
stage and its output streams.

The [generator](../../scripts/xipkit_models.py) combines those hand-written
graphs with the [Vibescript operators](models/). In each `.ops` definition,
state above `---` is initialized once. The body below runs per sample.
Adjacent operations share a loop until a spatial operation needs the entire
preceding raster. The emitted source has one function per path, a module and
a class per stage, and typed records between stages. There is no graph
interpreter in the timed call. Generation rejects unused results and
mismatched stage interfaces. Each output stream must vary and its ordered
checksum must match, including intermediate stage results.

## Reading a comparison

The [harness](../../examples/compare.rs) measures `Engine::compile` separately
from execution. That public call includes parsing, checking and bytecode
generation. It provides no separate parser timer. Each fresh timed process
compiles each program once. The report includes `compile_samples_ns` and
`compile_median_ns`. Comparisons include `compile_pct` when both reports have
compile measurements.

Run time includes argument import and a metered VM call. Generating source
and fixtures, building the engine and encoding the final answer for the
harness are outside the timer. The models have a 50 million step budget,
other programs 5 million. All retain the 64 MiB memory limit. The runner
pins the child process to `America/Detroit`.

The runner validates every selected answer, pilots three calls to choose
iterations, then runs seven fresh processes by default, targeting at least
10 ms per program per round. It rotates case order and varies launch padding.
Each process warms up each program and checks the last timed output against
its first call. Each round's first output digest must also match the validated
digest. No timing threshold gates CI.

The report includes samples in ns/call, their median, relative median
absolute deviation (MAD), median divided by fastest sample, logical steps,
and peak and retained bytes charged by the VM. Process RSS is excluded.
Results record Git revision, dirty state, machine, compiler, binary digest
and a SHA-256 over each workload including inputs and expectations.

Comparison requires identical selections, workload hashes and output digests.
It sorts by absolute execution time change. Negative `time_pct` means faster,
positive means slower. `peak_bytes_delta` is after minus before. `within_noise`
flags execution changes within three times the larger relative MAD. Inspect
`median_over_min`, repeat on an idle machine and confirm small effects with
longer runs or the repository's [paired comparison](../README.md).

## Baseline and observed noise

[The baseline](baseline.json) is the first of two consecutive default runs
on OTIS (Apple M4, macOS 27.0.1, Rust 1.98.1) at clean revision
`3416931c`. The two runs used the same release binary.

| Program | Lines | Parse + compile | Execution | Peak tracked bytes |
| --- | ---: | ---: | ---: | ---: |
| Mixer | 9,658 | 42.862 ms | 83.063 ms | 454,389 |
| Terrain atlas | 9,737 | 50.328 ms | 134.235 ms | 207,024 |
| Retail planner | 9,724 | 43.839 ms | 115.769 ms | 408,711 |

In the [previous suite](https://github.com/xipkit/vibescript/tree/925f8aa3/benchmarks/xipkit),
291 of 300 program medians were under 1 ms. The small-program median rose
from 0.084 ms to 2.436 ms, and the fastest program in the new suite took
1.590 ms. These are different workloads. Use the figures to judge batch
size and measurement noise. Rebaseline locally before evaluating a runtime
change.

| Noise measure | Previous suite | This suite |
| --- | ---: | ---: |
| Median relative MAD in first run | 0.68% | 0.62% |
| Median absolute change between runs | 0.97% | 0.65% |
| 95th percentile absolute change | 2.71% | 1.66% |
| Maximum absolute change | 4.22% | 3.20% |
| Outside the three-MAD heuristic | 30/300 | 14/300 |

Both new runs agreed on all output digests, step counts and tracked memory
counters. The noise figures describe execution. Each compile sample measures
only one build of the program, so expect more variation there, especially
for small sources. The complete command took about 80 seconds per run with
the release binary already built.
