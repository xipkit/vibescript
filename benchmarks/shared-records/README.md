# Shared record fields (VIBE-324)

Sharing an ordered description saves 36–41% of retained bytes on the three
[VIBE-316 cases](https://github.com/xipkit/vibescript/pull/1570). The
[proposed decision](../../docs/adr/010-share-record-fields.md) keeps the
experiment outside the runtime.

## What the probe measures

[The probe](probe/mod.rs) builds both layouts in one release test binary.
Each slot holds a VM scalar or a reference to a container. Compile-time
assertions check the slot against `Value` (16 bytes), and the control headers
against `Hash` and `Heap<Value>` (72 bytes before reference counts). Both
arms use the VM's allocation ledger. The shared arm puts a reference to
the names and a fixed-size array of values in one sized `Arc` per row.
The 15 widths avoid a fat pointer or unsafe variable-size allocation.

* [Literals](probe/measure.rs) build 10,000 rows at one site with keys
  already available, then drop the whole array. Keys in the control are
  cloned into the pairs. The shared arm allocates the description once per
  call. This isolates the builder and excludes VM dispatch, key expression
  evaluation and the cost of adding a table of sites to the VM.
* [The edit case](probe/mutation.rs) repeatedly builds a four-integer
  literal, inserts a fifth field and drops it. The control grows a real
  `Hash`. The record builds the final map at its growth capacity. Both
  finish with zero bytes live. The conversion raises peak usage from 472
  to 592 bytes, including the live description.
* JSON uses the VM's scanner, key and scalar caches, number and string
  parsers, and metered token copies. Both arms use the same shallow
  container loop. Both do duplicate replacement in pairs. The shared arm
  checks eligibility at the closing brace and moves values out of the
  temporary pairs on a hit. It still pays for the duplicate scans and
  temporary allocation. The probe rejects depths over eight and objects
  wider than 15. It does not implement typed validation or run VM scripts.
  The JSON timings include parsing and dropping, excluding file I/O.
* The JSON inputs include the four untyped [API fixtures](../../scripts/json_fixtures.py),
  the 2,048-product [feed](../../scripts/xipkit_inputs.py) and a control
  with 2,000 distinct ordered key sequences. No description is admitted
  for the latter. A parse can admit at most one description per width.
  Even if each novel sequence repeats twice, all 15 descriptions together
  cost at most `15 × 56 + 16 × (1 + … + 15) = 2,760` tracked bytes.
  Candidate names are inline and the fixed lookup table lives on the stack.

## Results

Shannon, Linux x86-64, Intel Core Ultra 9 285H, Rust 1.98.1, default SIMD,
CPU 2. Ten processes ran a warm-up pair and ten timed pairs each, alternating
which layout ran first. Times are medians per call. Change is the median
of the 100 paired percentage changes. Positive numbers mean slower.
MAD is the median absolute deviation of those changes in percentage points.
Shannon was shared. Small timing differences need a repeat before making a
performance decision. The [samples](samples.json) group each case by process,
then by round as `[pairs_ns, shared_ns]`. The [charges](charges.csv)
include tracked peaks and steps for both arms.

| Case | Retained B, pairs → shared | Time µs, pairs → shared | Change | MAD |
| --- | ---: | ---: | ---: | ---: |
| `literal-1` | 1,462,232 → 1,062,304 | 1,458.01 → 865.83 | -40.6% | 0.3 |
| `literal-2` | 1,782,232 → 1,222,320 | 1,669.85 → 880.86 | -47.2% | 0.6 |
| `literal-4` | 2,422,232 → 1,542,352 | 2,052.52 → 934.13 | -54.4% | 0.5 |
| `literal-8` | 3,702,232 → 2,182,416 | 2,962.39 → 1,024.59 | -65.3% | 0.5 |
| `literal-add-key` | 0 → 0 | 2,725.29 → 1,928.64 | -29.1% | 0.8 |
| `retain-json` | 424,570 → 252,442 | 523.23 → 530.61 | +1.4% | 0.7 |
| `json_api_parse_1k` | 6,976 → 5,056 | 7.76 → 8.50 | +9.6% | 0.6 |
| `json_api_parse_16k` | 109,504 → 66,112 | 248.84 → 237.15 | +1.5% | 8.6 |
| `json_api_parse_256k` | 1,722,704 → 1,026,992 | 2,449.34 → 2,480.91 | +1.3% | 1.7 |
| `json_api_parse_1m` | 6,851,408 → 4,082,096 | 9,814.59 → 9,844.10 | +0.4% | 0.9 |
| `feed` | 2,133,592 → 1,293,560 | 3,191.38 → 3,271.03 | +2.4% | 0.8 |
| `unique` | 720,856 → 720,856 | 593.43 → 631.81 | +6.6% | 1.1 |

The literal builder saved time even with one immediate insertion. That
case includes construction, so it cannot tell us the cost of the edit
alone. Parsing showed no consistent speedup. The smallest API input has
only six rows to amortize cache setup. Unique keys incur lookup costs
without any reuse. Noise in the 16 KiB case was high enough that the two
time medians and the paired changes point in opposite directions. We
included all samples from both sets of five processes.

### Where the 49,731-byte document goes

| Retained component | Pairs (B) | Shared (B) |
| --- | ---: | ---: |
| 400 products and 400 stock objects, including descriptions | 275,200 | 103,072 |
| 400 tag arrays, eight slots for two elements | 86,400 | 86,400 |
| 400 product names, 112 bytes each plus 9,890 bytes of text | 54,690 | 54,690 |
| Outer array with capacity 512 | 8,280 | 8,280 |
| **Total** | **424,570** | **252,442** |

Each control object costs `88 + 8 × 32 = 344` bytes. The first product and
stock object keep that layout. The next 399 pairs of objects cost 160 and
96 bytes apiece, plus two descriptions totaling 240 bytes. Halving just
the product name charges would give 225,097 bytes or 4.53 times the input.
That is a model, independent of the eventual VIBE-325 string design.

### Checks and scope

Before timing, both parsers compare every scalar, key and position against
the stock parser. The control matches stock retained bytes. Both match its
steps. For example, the isolated parse uses 29,537 steps and the complete
`retain-json` script uses 29,565. The probe's shallow stack excludes the
VM's parser frame allocations, so its peaks refer only to the probe.
Tests cover reordered, duplicate and escaped keys, the index boundary,
cache saturation, independent calls, last-owner release, truncated input,
every byte limit through the peak of a small document, aliased overwrites
and atomic insertion and batch deletion at and one byte below their limits.

A separate [diagnostic trace](trace.patch) ran one invocation of each of
the 300 xipkit programs on the stock layout. It marked nonempty distinct
literals and completed JSON objects below 16 fields, restricting JSON to
inline names. Copy-on-write preserved the mark. The first structural edit
of a copy cleared it. There were 87,965 literal candidates and 78,929 JSON
candidates. Only [feed_rekey](../xipkit/program/feed_rekey.vibe) changed
candidate keys, starting with 2,048 deletions. This bounds conversions
from above because it includes cold and mismatched objects. Output
digests, steps, tracked peaks and retained bytes matched the stock run
on all 300. These are stock VM observations. Only the isolated probe times
the experimental layout.

## Replay

Run from the repository root with a fresh scratch directory. The cases
come from commit `7d804fbe` on PR #1570. Fetch that PR if the commit is
missing. The runner extracts the pinned VM into scratch so the test can use
private parser methods. It leaves the checkout unchanged.

```sh
export RUSTUP_TOOLCHAIN=1.98.1
work=$(mktemp -d -p "${TMPDIR:?set TMPDIR to a build directory}")
export TMPDIR="$work" CARGO_TARGET_DIR="$work/target"
git show 7d804fbe0e1c84f21197b6b0a239c789ded24642:benchmarks/ordinary-programs/cases.json > "$work/cases.json"
dir="$PWD/benchmarks/shared-records"
"$dir/run.sh" "$work/probe" "$work/cases.json"
(
  cd "$work/probe"
  export CARGO_TARGET_DIR="$PWD/target"
  for run in 1 2 3 4 5 6 7 8 9 10; do
    taskset -c 2 cargo test --release --locked --lib shared_records:: -- \
      --nocapture --test-threads=1 > "$work/pair-$run.log"
  done
)
```

The `bytes` lines give retained bytes, peak bytes and steps in control/shared
pairs. Each `ns` line gives case, round, control ns and shared ns. CPU pinning
uses Linux `taskset`. Omit it on other systems.

For the VM baseline, start in the Git checkout. At `de3e259e`,
`--tag baseline` selects no programs. Omitting the filter runs all 300.
The timing command needs Git to read revision metadata. Apply the optional
trace only in the extracted copy, after the timing run.

```sh
python3 scripts/xipkit_bench.py > "$work/baseline.json"
cd "$work/probe"
export CARGO_TARGET_DIR="$PWD/target"
cargo build --release --locked --example compare
"$CARGO_TARGET_DIR/release/examples/compare" "$work/cases.json" 0 timing
patch -p1 --fuzz=0 < "$dir/trace.patch"
python3 scripts/xipkit_bench.py --validate 2> "$work/trace.log"
awk -F, '
  $1 == "start" { name = $2 }
  $1 == "end" { name = "" }
  name && $1 == "candidate" { builds[$2]++ }
  name && $1 == "edit" { edits[name FS $2 FS $3]++ }
  END {
    for (i in builds) print i, builds[i]
    for (i in edits) print i, edits[i]
  }
' "$work/trace.log"
```
