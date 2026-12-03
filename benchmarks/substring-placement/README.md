# Portable substring search placement (VIBE-241)

Moving `ops::find` alone reproduced the effect in **2 of 14 portable
substring rows (14%)** on Shannon. Both rows run the same 8 KiB ASCII
`text/include` miss, with metered and unlimited execution. Moving all of
`.text` also moved both `rindex` rows above the same-binary threshold, for
**4 of 14 rows (29%)** with a repeatable whole-program placement effect.
All six comparison rows stayed below the repeatability rule.

The rebuilt stock `include/metered` pair measured 4.373 → 4.489 µs (+2.66%).
For both binaries and both modes, offset 49 within a 64-byte line was
the slowest placement group in the 64-placement sweeps. The table gives the range
across the two rounds for each build's slowest-to-fastest phase contrast,
and the largest contrast from running the same binary throughout.

| Sweep and row | Before | Regex change | Same-binary phase spread |
| --- | ---: | ---: | ---: |
| Whole `.text`, `include/metered` | 1.40–1.86% | 3.58–4.09% | 0.44% |
| Whole `.text`, `include/unlimited` | 1.44–1.66% | 3.69–4.47% | 0.52% |
| `ops::find` only, `include/metered` | 2.00–3.04% | 1.73–2.13% | 0.56% |
| `ops::find` only, `include/unlimited` | 1.80–3.28% | 1.50–2.40% | 0.43% |
| Whole `.text`, `rindex/metered` | 1.77–1.97% | 1.10–1.15% | 0.58% |
| Whole `.text`, `rindex/unlimited` | 1.85–2.18% | 1.00–1.26% | 0.71% |

A separate 32-placement run with five times as many calls confirmed both
`include` rows. The metered phase contrast was 2.99–3.15% on the baseline
and 1.75–1.89% on the regex build, against 0.24% for the same binary.
The corresponding unlimited contrasts were 2.80–3.53% and 1.77–2.11%,
against 0.48%.

Over ungrouped metered `include` layouts, the central placement spread is
8.08% and 8.60% with whole-`.text` movement, against 9.50% for the same binary.
Moving only `ops::find` gives 8.82% and 7.64%, against 7.58% for the same binary.
The repeated 64-byte offset sequence resolves the effect despite that noise.
On `rindex` the order of the two extreme offsets reverses between builds
in the whole-`.text` sweep. Both `rindex` rows fall below the repeatability
rule when only `ops::find` moves.

Hardware sampling on CPU 3, another Lion Cove core, localizes the isolated
effect. On a representative placement at each offset, the change from
offset 17 to 49 in the baseline is about 529 cycles per call, 527 of them
in `ops::find`. From offset 1 to 49 in the regex build it is about 686 cycles,
695 of them in `ops::find`. The byte block from `+0x7a1` to `+0x7d8` gains
about 670 and 840 cycles respectively. These are estimates from two pairs
of user-space cycle samples at 150,000 and 450,000 calls per layout,
subtracting the shorter run to remove setup.

## Builds and fixtures

VIBE-218 measured a portable `text/include` slowdown from 4.45 to 4.61 µs
during a regex change. This run rebuilt its baseline `74bb1cdf` and the
`805a788d` candidate named in the measurement handoff. Those are the
`compare` examples built on Shannon with Rust 1.98.1, the release profile,
`--no-default-features` and the toolchain's bundled LLD 22.1.8. The original
VIBE-218 build directory had already been cleaned up. [VIBE-218 pull request](https://github.com/xipkit/vibescript/pull/1488)

The workload denominator is the 14 portable rows for `include`, `index`,
`index_short_hit`, `index_short_miss`, `index_unicode`, `index_overlap` and
`rindex` in the text suite, counting metered and unlimited separately.
`start_with`, `end_with` and `split` contribute six comparison rows.
`string.include?` reaches the byte loop in `ops::find`. The string
`index` and `rindex` cases use dedicated ASCII and rune search paths.
[String predicate dispatch](../../src/ops.rs), [String index implementation](../../src/text/index.rs), [Text fixtures](../../scripts/fixtures.py)

## Measurement

- **Whole `.text`.** The ELF front-pad tool adds 0 through 1,008 bytes in
  16-byte steps and verifies that every `.text` function moves by the pad
  size. Its zero-pad link reproduces the stock `.text` bytes.
- **Only `ops::find`.** A fixed-size ELF section holds `ops::find` between a
  leading pad and a complementary trailing pad. Moving the function within
  that section preserves the size and address of every other defined
  symbol across the 64 layouts in each build. The isolated section puts
  `ops::find` in a different code neighborhood from stock.
- **Address and byte audit.** GNU `nm` 2.47 independently verified all 64
  addresses for both builds in both sweeps. The stock entry points are
  `0x621640` and `0x623b50`. All audited placements and both builds have the
  same instruction bytes from `ops::find + 0x7a1` through `+ 0x7d8`,
  including the full final branch. The byte block starts 33 and 49 bytes into
  a 64-byte line in the stock binaries. The sweep covers four offsets
  (1, 17, 33, 49), with 16 distinct function addresses per offset and build.
- **Timing.** All timings ran on CPU 2, a Lion Cove core on the Intel Core
  Ultra 9 285H, under Linux 7.1.6 with the `powersave` governor. At each
  randomly ordered layout, `sweep.py` runs each variant twice per round,
  reversing the order within and between rounds. One process runs a pilot-sized
  batch targeting about 14 ms. The two control labels run the same zero-pad
  executable for that sweep throughout. The 32-placement include-only
  confirmation uses five times as many calls and a new layout order. The
  initial validation checked expected output and the sweeps checked digest,
  steps, tracked peak and retained bytes on every sample.

For each fixture and round, the summary takes the median for each variant and
divides the two moving variants by the mean of the two control medians.
The central placement spread is P95/P05 minus one over the two-round
medians of the 64 placements. The central same-binary spread uses the
same calculation on the control B/A ratios. For the alignment comparison,
each round groups the normalized values by byte offset within 64 bytes
and takes the four medians.
The noise bound is the largest high-to-low spread after grouping the same
control B/A ratios by the same offsets in either build and either round.
A row is repeatable when each build's fastest and slowest offsets, selected
from the combined phase medians, beat that bound in both rounds. This is an
empirical repeatability rule for these sweeps.

## Reproduction and evidence

Build each source revision in a separate checkout or source archive. Set
`TREE` to its absolute source path and `BUILD` to its absolute output path. Run these commands
from the root of the repository containing this report.

```sh
REPORT="$PWD/benchmarks/substring-placement"
ELF="$PWD/benchmarks/downcase-placement"
CAPTURE="$PWD/benchmarks/mixed-text-placement/capture_link.py"
mkdir -p "$BUILD/tmp"
export TMPDIR="$BUILD/tmp"
VIBE_LINK_CAPTURE="$BUILD/link" CARGO_TARGET_DIR="$BUILD/target" \
  cargo +1.98.1 rustc --manifest-path "$TREE/Cargo.toml" --locked --release \
  --example compare --no-default-features -- -C "linker=$CAPTURE"
cp "$BUILD/target/release/examples/compare" "$BUILD/compare"
python3 "$ELF/relink.py" "$BUILD/link/link.json" "$BUILD/compare" \
  "$BUILD/front" --front $(seq 0 16 1008)
python3 "$REPORT/layouts.py" "$BUILD/compare" "$BUILD/front" > "$BUILD/front-addresses.csv"
python3 "$REPORT/layouts.py" "$BUILD/compare" "$BUILD/isolated" \
  --isolate "$BUILD/link/link.json" > "$BUILD/isolated-addresses.csv"
```

Generate the fixture list using the saved iteration counts, then run
`sweep.py`. Building from a differently named source directory can change
the link. Use the measured addresses from that build when grouping results.

```sh
PYTHONPATH=scripts python3 - "$REPORT/evidence.json.gz" "$BUILD/fixtures.json" <<'PY'
import gzip, json, sys
from fixtures import text_benchmark_cases

with gzip.open(sys.argv[1], 'rt') as source:
    counts = json.load(source)['fixtures']
fixtures = [dict(row, iterations=counts[row['name']])
            for row in text_benchmark_cases() if row['name'] in counts]
with open(sys.argv[2], 'w') as output:
    json.dump(fixtures, output)
PY

# BEFORE and REGEX are the build directories. KIND is front or isolated.
# Use a separate output log and control directory for each sweep.
mkdir "$CONTROL"
for pad in $(seq 0 16 1008); do
  name=$(printf 'pad-%05d' "$pad")
  ln -s "$BEFORE/$KIND/pad-00000" "$CONTROL/$name"
done
python3 "$ELF/sweep.py" "$BUILD/$KIND.jsonl" \
  "control-a=$CONTROL" "before=$BEFORE/$KIND" "regex=$REGEX/$KIND" "control-b=$CONTROL" \
  --kind pad --layouts 0:1024:16 --fixture "$BUILD/fixtures.json" \
  --cpu 2 --calls 0 --rounds 2 --seed "$SEED"
python3 "$REPORT/summarize.py" "$REPORT/evidence.json.gz"
```

The front-pad seed was 241 and the isolated seed was 242. The confirmation
used seed 243 with the first four pads of every 128-byte band, and kept the
two `include` rows. The stock pair used eight rounds, zero pads and no
additional control labels. The [evidence archive](evidence.json.gz) contains
the measured addresses and bytes, raw timings, validated signatures, cycle
samples and the stock binary hashes.
