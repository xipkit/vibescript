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
python3 scripts/xipkit_bench.py --size large
python3 scripts/xipkit_bench.py --tag json --size small --rounds 15 --target-ms 20
python3 scripts/xipkit_bench.py --match app/triage
```

Filters intersect. `--validate` uses the faster-building gate profile and
checks answers without timing. Both the local gate and CI run it.

## What's in a run

The [manifest](manifest.tsv) maps each ID to a size and overlapping feature
tags. Small means 1–19 nonblank, non-comment lines of Vibescript (179 programs),
medium means 20–349 (118), and large means 350+ (3). Count required files and
the driver together for glue workflows. Input data is separate from line count.
For example, a small JSON kernel serializes a 1 MiB packet.

| ID prefix | Count | Source and correctness check |
| --- | ---: | --- |
| `program/` | 73 | [Focused workloads](program/) with fixed [answers](answers.json), including money, rounding, ledger reconciliation, seeded draws, host calls and error recovery |
| `app/` | 3 | [Applications](app/) with internal invariants and complete expected JSON reports in the same answer file |
| `glue/` | 40 | [Kit workflows](../../corpus/glue/) called through their own test functions, including module loading and assertions |
| `site/` | 122 | Selected [showcase, algorithm and language programs](../../tests/site/) with existing expected outputs |
| `core/` | 59 | Metered [runtime fixtures](../../scripts/fixtures.py) with reference results |
| `api/` | 3 | Typed packet parsing, projection and serialization from [API fixtures](../../scripts/json_fixtures.py) |

Each application takes a synthetic [JSON export](../../scripts/xipkit_inputs.py).
Input generation happens before timing. The programs parse, process and
serialize their reports inside the timed call.

- [Month-end close](app/close_books.vibe) posts invoices and payments, reconciles
  deposits, checks double-entry balances and prepares aging and tax reports.
- [Order fulfillment](app/fulfillment.vibe) reserves stock across three
  warehouses, packs carrier loads, audits shipments and orders replenishments.
- [Incident triage](app/triage.vibe) parses logs, suppresses duplicates and
  maintenance events, tracks acknowledgements and resolutions, and batches pages.

To add a kernel, write a zero-argument `run` in `program/`, add the expected
value to `answers.json` and a row to the manifest. Use a reference calculation
or known fixture, and check intermediate invariants where the return value
summarizes a lot of work. The `host_` and `callback_` prefixes bind the existing
local host and block probes. There are no service calls. The harness pins the
child process to `America/Detroit` to match local time in the site fixtures.

## Reading a comparison

[The release harness](../../examples/compare.rs) compiles before timing. Each
measurement includes argument import and a metered VM call. Encoding the final
value for the harness is outside the timer. The runner validates every selected
answer, pilots three calls to choose iterations, then runs seven fresh processes
by default, targeting 10 ms per program per round. It rotates case order and
varies launch padding. Each process warms up each program and checks the last
timed output against its first call. Each round's first output digest must also
match the validated digest. No timing threshold gates CI.

The JSON report includes samples in ns/call, their median, relative median
absolute deviation (MAD), median divided by fastest sample, logical steps,
and peak and retained bytes charged by the VM. Process RSS and compilation
time are excluded. Results record Git revision, dirty state, machine, compiler,
binary digest and a SHA-256 over each workload including inputs and expectations.

Comparison requires identical selections, workload hashes and output digests.
It sorts by absolute change. Negative `time_pct` means faster, positive means
slower. `peak_bytes_delta` is after minus before. `within_noise` flags changes
within three times the larger relative MAD. This is a heuristic. A loaded
machine can shift every sample together. Inspect `median_over_min`, repeat on
an idle machine and confirm small effects with longer runs or the repository's
[paired comparison](../README.md) on relevant fixtures.

## Baseline and observed noise

[The committed baseline](baseline.json) is the first of two consecutive runs
on OTIS (Apple M4, macOS 27.0.1, Rust 1.98.1) at `b507b4f0`. Both used the
same release binary and default settings. The runtime is unchanged from
`b401d0c1`. The 300 outputs, logical step counts and tracked memory counters
matched exactly across runs.

The median relative MAD across programs in the first run was **0.68%**.
Across the two runs, the median absolute change in program medians was
**0.97%**, the 95th percentile was **2.71%** and the largest was **4.22%**.
Even with an identical binary, 30 of 300 deltas fell outside the three-MAD
heuristic. Treat those as leads to remeasure. Establish a fresh local baseline
before judging a change on another machine.

| Application | Median per call | Peak tracked bytes |
| --- | ---: | ---: |
| Month-end close | 6.972 ms | 334,745 |
| Order fulfillment | 3.268 ms | 243,474 |
| Incident triage | 3.921 ms | 183,397 |
