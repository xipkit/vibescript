# Benchmarks

For a broad runtime comparison, run [xipkit bench](xipkit/README.md).
It checks and times 300 programs, from arithmetic kernels to 10,000-line applications.

```sh
python3 scripts/xipkit_bench.py > run.json
```

The [array loop report](array-loops/README.md) shows why a discarded loop
result triggered a full copy on every push and measures its impact across
the 300 programs. The [10× runtime audit](runtime-10x/README.md) catalogs
the remaining 10×–3,000× runtime memory and speed scaling cliffs (`VIBE-284`–`VIBE-296`)
with runnable reproducers in [runtime-10x/cases.json](runtime-10x/cases.json).
The [ordinary programs report](ordinary-programs/README.md) covers what limits
programs that hit none of them.

The [runtime architecture report](runtime-architecture/README.md) follows
the same problem through nested writes, measures the effect of retaining a
snapshot, and profiles the VM, regex and JSON workloads on the merged build.

## Paired builds

`scripts/compare.py` builds the Rust implementation twice, with its portable scanners and with explicit SIMD, checks both builds against the golden corpora and the fixture expectations, and then times the shared workloads in `scripts/fixtures.py`:

```sh
python3 scripts/compare.py --validate-only           # validation only
python3 scripts/compare.py --rounds 8                # validation and timing
python3 scripts/compare.py --suite site --rounds 8   # every site program
python3 scripts/compare.py --suite json --rounds 8   # API JSON and record transformations
python3 scripts/compare.py --validate-only --save-baseline DIR   # preserve this build as a baseline
python3 scripts/compare.py --baseline DIR --rounds 12
python3 scripts/compare.py --cases '^json_transform/' --cases '^glue_orders/' --rounds 8   # chosen core cases
```

For timing comparisons on Apple silicon, use `--rounds 32 --target-ms 19`.
All builds use the same launch padding within a round, and the padding changes
between rounds to vary the stack position. On the Apple M4, timings vary enough
with stack position that eight rounds can give noisy medians. The shorter target
keeps the total target time per case close to that of eight rounds.

Every build is an offline release build with thin LTO and one codegen unit. Each workload runs with step and memory limits enabled (`/metered`) and unset (`/unlimited`); both modes still record accounting counters. Pilot runs choose one iteration count per case, shared by every build, so that the slowest build takes about `--target-ms`. The rounds rotate the build order so that each build takes every position equally often; the round count must therefore be a multiple of the number of builds. Compilation and output encoding are outside the timer; argument import and execution are inside, and the final timed output is checked against the validated one. Separate binaries built with the `allocation-stats` feature count allocation volume per call. A fresh process per case measures peak resident set size through Python's child-resource accounting on macOS and Linux. RSS includes the harness, compilation, arguments, output encoding and repeated calls; it is not the call's tracked memory counter.

The JSON suite in `scripts/json_fixtures.py` covers roughly 1 KB, 16 KB, 256 KB and 1 MB API responses, typed packets and arrays of records, filtering/projecting records into JSON requests, and medium/large nested output. Its independently computed expectations participate in validation without adding cases to the recorded golden corpora. Summaries include time, allocation count and volume, logical steps, peak and retained tracked bytes, and per-case process RSS.

Every build writes `benchmarks/bin/build.json` beside its binaries. It records the commit the build started from and any uncommitted changes to tracked files, the `rustc -vV` of the compiler Cargo runs (the one `RUSTC` names, else the one `CARGO_BUILD_RUSTC` names, else `rustc`), the build settings in the environment (`RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS`, `CARGO_TARGET_<triple>_RUSTFLAGS` and `CARGO_PROFILE_*`), and each binary's SHA-256. A compiler or flags set in Cargo configuration files outside the repository are not seen. `--skip-build` reuses the binaries only when the record is there and every binary still has its recorded hash.

`--save-baseline DIR` preserves a build for later comparisons. After validation, it copies the `rust-portable` and `rust-simd` timing and allocation binaries into `DIR`, which must not exist yet, with a `build.json` that describes them. A baseline's revision must describe it, so the option refuses a build with uncommitted changes to tracked files. To preserve an earlier revision, check it out in its own worktree and run `scripts/compare.py --validate-only --save-baseline DIR` there.

`--baseline DIR` adds a saved baseline's binaries to validation and timing, for before-and-after comparisons. Before anything is built, it checks each baseline binary against its recorded hash, and checks that the baseline was built by the current build's compiler, with identical `rustc -vV` output, distribution included, and with the same build settings. A directory without a record, a replaced binary, or any compiler or setting difference stops the run, since a different toolchain or flag can move timings and accounting as much as the change being measured. With `--skip-build`, the current build's own record is the one compared. A run writes its environment, including both build records, raw samples, allocations and `summary.json` to `benchmarks/results/<timestamp>`, or to `--out`.

With a baseline, validation, including a `--validate-only` run, also pairs each fixture's record from a baseline build with the current build of the same flavor and compares the logical steps and the tracked peak and retained bytes each charged. Every difference is saved to `accounting-changes.jsonl`, one line per fixture and flavor with its `before` and `after` counters, and the file is empty when nothing changed. The run prints, for each flavor, how many records differ and how many rose or fell in each counter, then the first ten changed fixtures with their old and new values, giving the values once when both flavors changed alike. A difference does not fail the run, because accounting changes can be intended; the saved list is what makes them reviewable.

`--cases PATTERN` times only the suite's cases whose names the regular expression matches anywhere. Repeat it to add cases, and anchor a name, as in `^json_transform/`, to leave out longer names such as `json_transform_cap/metered`. Validation still checks every case; the pilot, the timed rounds, the allocation counts and RSS run only the chosen ones. A pattern that matches no case in the suite stops the run before anything is built. `summary.json` records the choice under `selection`: the suite, the patterns, how many of the suite's cases were timed, and `partial`, which is true when any were left out. A partial run says so in each binary's reliability verdict and in its `timing_reliability` entry. The reliability thresholds below are fractions of the timed cases, so with fewer than 20 cases a single pulled-up median makes a binary `UNRELIABLE`.

After measuring, each binary reports how many case medians exceed 1.2 times that
case's fastest round and which rounds had more than half the cases exceed 1.4
times their own fastest sample. Round numbers start at one. These diagnostics
are also saved per binary in `summary.json` under `timing_reliability`, with
`pulled_up_medians`, `case_count`, `disturbed_rounds`, and `reliable`. More than
5% pulled-up medians, or at least half the rounds disturbed, produces an
`UNRELIABLE` warning on stderr. Results are still saved and the command exits
successfully; rerun on a quiet machine before drawing performance conclusions.

The [eager match-data report](eager-match-data.md) measures the exact 128-line
log workload and construction/access controls before and after sharing fixed
keys and empty fields. `scripts/bench_match_data.py` reproduces its paired
SIMD/portable measurements with separate timing and allocator binaries.

The M4 container-compaction investigation measures argument import, typed parameter checking and serialization on the 256 KiB nested-record fixture. [Phase timings and matched-address measurements](container-stringify/README.md)

## Adding core benchmark cases

Each workload added to `benchmark_cases()` in `scripts/fixtures.py` also adds
two cases to the `conformance` corpus. Give the workload an independent
`expected` result and list both exact case IDs in a `cases.json` file. For a
workload named `new_workload`, use this selector.

```json
{"conformance": ["new_workload/metered", "new_workload/unlimited"]}
```

From the repository root, record the selected cases using the workflow in the
[golden corpora guide](../tests/golden/README.md).

```sh
python3 scripts/golden.py --record --corpus conformance --cases cases.json
```

On the same machine, build the portable harness and check the selected
observations and accounting counters against the recording.

```sh
./scripts/cargo build --locked --offline --workspace --profile gate --no-default-features --example golden
python3 scripts/golden.py --no-build --corpus conformance --cases cases.json --strict-counters
```

Commit both `tests/golden/conformance.jsonl` and
`tests/golden/conformance.counters.jsonl.gz` with the fixture change.

## Service footprint

`scripts/footprint.py` measures a fresh embedding process at startup, after
`Engine::new`, after four typed host functions and four capability declarations,
after compiling 1, 10 and 100 site programs, after 1,000 calls, and after dropping
the scripts:

```sh
CARGO_BUILD_JOBS=4 python3 scripts/footprint.py --rounds 8 --check --out .cache/mgomes-footprint/service
```

Pass `--baseline /path/to/previous/output` to alternate preserved baseline and
current binaries in fresh processes. The tool verifies baseline binary hashes,
the full compiler identity (including distribution) and `RUSTFLAGS`. After
measuring, it checks that both binaries ran the same workload: the call count,
the source bytes, and a digest of the ordered program names and sources, so an
edited or reordered fixture can't pass as a compiler change. It then writes the
new baseline samples and summary under `baseline/` in the output. Each
executable receives one unmeasured launch before the measured rounds so a
freshly copied binary does not skew round 0, and paired preparation ends on the
candidate so block 0 sees the same preceding-binary transition as later blocks.
Paired runs require an even round count. Their timing summary is the median of
adjacent two-round means, so both binaries run first and second within each
block. This avoids a pooled median falling between distinct cold-start modes.
Raw timings and block samples are retained. `scripts/footprint.py --summarize /path/to/output`
recomputes summaries from saved samples without building or launching binaries.

The fixture is the 100 largest self-contained site programs with a no-argument
`run`, totaling 159,089 source bytes. Sources live in read-only binary pages;
fixture loading and report serialization do not allocate inside the measured
phases. Calls rotate through all 100 scripts and drop each result. The startup
snapshot includes the Rust process runtime and measurement setup. Registration
also installs discard writers and deterministic entropy.

Separate release binaries measure timing/RSS and allocator requests. The report
includes cumulative allocation counts and bytes, currently live and peak live
requested Rust heap bytes, current process RSS, cold engine/first-compile time,
later compilation/call times, and the stripped release `vibes` binary's size.
Reallocations count as requests for their new size; live heap subtracts their old
size. Allocator bookkeeping, native allocations and thread stacks are outside
these heap counters but may contribute to RSS. RSS is sampled through Mach on
macOS and `/proc/self/statm` on Linux; unsupported platforms report null.
Raw rounds, build logs, revision/toolchain details and binary hashes accompany
the median summary. RSS after dropping scripts exposes allocator residency
separately from live script storage.

`--check` bounds engine construction at 16 allocations / 4 KiB, first compilation
at 16,000 allocations, and average incremental retained script storage at 28 KiB.
The workspace's isolated
`tests/footprint.rs` test enforces the same limits and checks that a 4 MiB call
followed by 1,000 small calls does not retain its temporary buffers. These are
generous heap guards; timing and RSS are reported without brittle CI thresholds.

`scripts/footprint_maps.py /path/to/footprint .cache/mgomes-footprint/maps` pauses the
uninstrumented example after 100 compilations and 1,000 calls, records native
allocator statistics, and captures `vmmap` on macOS or `/proc/<pid>/smaps` on
Linux. `--trim` adds snapshots after native allocator pressure relief; it is a
diagnostic option and does not affect normal service measurements. Raw mappings,
per-region data, executable hashes and category totals accompany each snapshot.
Use `--summarize .cache/mgomes-footprint/maps` to regenerate derived category totals from
saved mappings.

The [bootstrap service footprint report](footprint.md) records arm64 and x86_64
measurements, implementation tradeoffs, and the rejected trials.
The [startup parser report](startup-parser.md) revisits borrowed signature tokens
and compact positions with paired measurements and controls for runtime outliers.
The [performance improvement roadmap](roadmap.md) charts prioritized memory and
runtime optimization lanes (`VIBE-212`–`VIBE-223`) from current baselines.
The [script frame return design](script-frame-returns.md) isolates the cost of direct
calls and ordinary returns on M4 and Intel for the R2 follow-up.
The [no-accounting report](no-accounting.md) compares unlimited execution with and
without step/memory counters (`--no-accounting`, `scripts/bench_no_accounting.py`).

## History

Until September 2026 these benchmarks also built Go Vibescript v0.70.0, then the compatibility reference, with and without Go's SIMD experiment. Three reports compared the builds on an Apple M4 while the Rust implementation still covered a subset of the language: the initial comparison, a first optimization pass (copy-on-write arrays, shared host strings, faster Unicode and JSON scans), and indexed hashes with the website corpus. The Rust core ran the integer loop about nine times faster than Go and parsed a 2,048-key JSON object in 0.34 ms against Go's 0.50 ms, while counting Unicode characters stayed about 1.5 times slower. The reports, their raw results and the Go harness remain in the repository history (`git log -- benchmarks/results`).

The [JSON SIMD report](json-simd.md) records the initial results. Its [follow-up](json-simd-followup.md) covers regression fixes, complete paired arm64/x86_64 measurements, accounting changes and CPU profiles.

The [typed-VM rebase report](json-simd-rebase.md) compares the integrated JSON implementation with upstream `6bad12f`.

The [mixed-text case-mapping report](case-mapping/README.md) measures Unicode
casing and ASCII controls on SIMD and portable builds while preserving step and
memory accounting. The [x86_64 downcase placement report](downcase-placement/README.md)
separates code placement from code changes with relinked layouts on Linux, and
stops ASCII case mapping from rescanning its input.
The [portable substring placement report](substring-placement/README.md)
measures the effect of moving the scalar `include?` loop on Shannon.
