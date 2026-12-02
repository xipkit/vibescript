# x86_64 ASCII downcase placement (VIBE-229)

VIBE-215 measured the 16 KiB ASCII `text/downcase` case 5.88% slower metered
and 5.73% slower unlimited with the x86_64 SIMD build at `476d6144` than at
`20247675`, on an Intel Core Ultra 9 285H. Its copy loop has the same 21
instructions in both binaries. This report separates code placement from a
real difference in the code, finds where the time goes, and measures a change
that takes the case out of reach of either.

## Findings

- **Most of the stock loss is placement.** Moving all code together by 256
  front pads, 16 bytes apart across a whole 4 KiB cycle, the candidate's
  paired change is +2.7%, ranging from −7.2% to +9.3%. Each binary alone
  spans about 9% between its 5th and 95th percentile pads. The stock
  binaries, at +7.0% to +7.9% in two separate runs, sit near the top of that
  range.
- **A smaller part is not.** The candidate is slower at 205 of the 256 pads,
  and at 49 of 64 random function orders, where its median change is +2.0%.
  It retires 146
  more instructions per call (+0.39%). The case mapping and scanner loops are
  the same instructions, so these come from the string value code VIBE-215
  rewrote, which the call runs to import its argument, read its bytes and
  build its result. Branch mispredictions and L1 data misses do not change.
- **The time that moves is front-end time, mostly in the ASCII scanner.** At
  the stock placement, 448 of the candidate's 560 extra cycles per call are
  in `scan::ascii_run`; the copy loop the card names accounts for 139. Within
  each build, where only the layout changes, cycles follow the issue slots the
  front end leaves empty (r = 0.95 to 0.98 over 24 random orders) and fall as
  more uops come from the decoded uop cache (r = −0.74 to −0.91).
- **The case scanned its input three times.** `transform` counted the
  string's characters with `ops::runes`, which looks for the ASCII run in each
  4 KiB chunk, and then both of its walks looked again. A 16 KiB call entered
  the scanner's 64-byte loop twelve times and the copy loop four times, for 64
  or 128 iterations each. Every entry starts the loop over in the front end,
  where its placement decides how its first iterations are delivered, and
  the exits mispredict: dropping eight of the entries drops 10 of the 20
  mispredicted branches per call.
- **Valid text with one character per byte is all ASCII, so the walks now
  copy it directly.** The pieces and the steps charged are unchanged. This
  removes 7,662 instructions and two of the three scans per call. At every
  one of the 256 front pads and 64 random orders, on each of the three x86
  core types tested, the changed build is faster than `20247675`: by a median
  of 11.1% metered and 12.1% unlimited over the front pads of the performance
  core.
- **No second x86 machine was reachable.** The 285H has three x86 core
  microarchitectures, and all three agree. They share a package and memory,
  so they do not stand in for another vendor or another machine.

## Builds and machine

The baseline is `20247675`, the candidate `476d6144`, and the change is the
candidate plus this card's commit; master's sources were identical to the
candidate's. All are `examples/compare` with Rust 1.99.1, the release profile
(thin LTO, one codegen unit, overflow checks), `--no-default-features
--features simd`, linked by Rust's bundled lld. Both loops sit 0x190 bytes
later than in VIBE-215's binaries, so the stock placement here is itself
another placement: the copy loop starts at `0x3b53d0` in the baseline and
`0x3b9630` in the candidate and the change, and `ascii_run` at `0x60b9f0` and
`0x613600`.

The machine runs Linux 7.1.6 with the `powersave` governor. Its performance
cores (CPUs 0–5) are Lion Cove, its efficiency cores (6–13) Skymont and its
two low-power cores (14–15) Crestmont. Every process is pinned to one core.
A sample is one `compare FIXTURE CALLS timing` process: 40,000 calls on a
performance core, 20,000 on an efficiency core and 10,000 on a low-power
core. Every sample's digest, steps, tracked peak and retained bytes are
checked against the first; they never differed, between builds or layouts.
Teammates' single-core benchmarks and this card's own builds ran on other
cores during some sweeps; each sample records the load average.

## Separating placement from code

`relink.py` replays the captured link. A front pad puts int3 bytes first in
`.text`, so every function moves by exactly the pad and keeps its distance
from every other; the script checks every function's address after each link,
and pad 0 reproduces the stock binary's code byte for byte. A shuffle seed
links the code sections in a random order, so each function also lands at a
new distance from the others. At each layout, `sweep.py` runs the builds
forward and backward for two rounds, four samples each. `summarize.py` takes
each layout's median; a paired change compares two builds at the same
layout.

Performance core, CPU 2, metered (unlimited in parentheses):

| Layouts | Baseline median | Candidate | Change |
|---|---:|---:|---:|
| Stock, 8 rounds | 1,514 ns | +7.65% (+7.18%) | |
| 256 front pads | 1,587 ns | +2.73% (+2.66%), slower at 205 | −11.08% (−12.05%), slower at 0 |
| 64 shuffles | 1,623 ns | +2.00% (+1.99%), slower at 49 | −10.67% (−10.57%), slower at 0 |

Over the front pads the candidate's paired change ranges from −7.15% to
+9.27% and the change's from −19.43% to −2.45%; over the shuffles, from
−8.14% to +11.35% and from −20.82% to −1.61%. An earlier run of only the
baseline and the candidate agreed: +2.54% over the 256 pads, slower at 209,
and +2.67% over the 64 shuffles, slower at 52.

The other two core types are far less sensitive to placement. Across the
front pads, Skymont, which has no decoded uop cache, spans 1.7% between its
5th and 95th percentile pads, against 9% on Lion Cove:

| Core, layouts | Candidate | Change |
|---|---:|---:|
| Skymont, 256 front pads | +1.11% (+1.03%), slower at 250 | −10.76% (−10.89%), slower at 0 |
| Skymont, 64 shuffles | +1.10% (+1.05%), slower at 51 | −9.81% (−9.97%), slower at 0 |
| Crestmont, 64 front pads, metered | +2.67%, slower at 64 | −9.71%, slower at 0 |
| Crestmont, 32 shuffles, metered | +0.62%, slower at 22 | −10.64%, slower at 0 |

The Crestmont front pads cover the first 1,008 bytes in 16-byte steps.

## Where the cycles go

`counters.py` counts events per call as the difference between runs of 3N
and N calls, which cancels startup, compilation and warmup. On the
performance core at the stock placement:

| Per call | Baseline | Candidate | Change |
|---|---:|---:|---:|
| Instructions | 37,388.5 | 37,534.5 | 29,872.5 |
| Cycles | 8,007 | 8,612 | 7,535 |
| Uops from the decoded uop cache | 9,690 | 8,065 | 7,942 |
| Uops from the legacy decoders | 7,720 | 9,882 | 11,395 |
| Uops from the loop stream detector | 15,228 | 16,432 | 8,469 |
| Empty issue slots (`IDQ_BUBBLES.CORE`) | 7,759 | 12,648 | 11,294 |
| Branch mispredictions | 20 | 19 | 10 |
| L1 data misses | 0 | 0 | 0 |

Averaged over shuffle seeds 1–24, the candidate delivers 2,304 fewer uops per
call from the uop cache than the baseline and 2,619 more from the legacy
decoders. Those seeds happen to favor the baseline: the candidate takes 4.2%
more cycles at the median layout, and the timed sweep agrees on them (+3.9%).

`profile.py` samples cycles every 100,003 and attributes them to functions:

| Cycles per call | Stock baseline | Stock candidate | 16 shuffles, baseline | 16 shuffles, candidate | 16 shuffles, change |
|---|---:|---:|---:|---:|---:|
| `scan::ascii_run` | 1,448 | 1,896 | 1,727 | 1,826 | 606 |
| Copy loop's closure in `transform` | 1,622 | 1,761 | 1,813 | 1,796 | 1,887 |
| `case::call`, with the first walk | 879 | 909 | 942 | 1,010 | 891 |
| String value code VIBE-215 rewrote | 243 | 301 | 256 | 313 | 318 |
| Total | 8,187 | 8,747 | 8,452 | 8,805 | 7,573 |

The string value code is `Bytes::new`, `Bytes::import`, `Bytes::from_parts`,
`Bytes::share`, `CallContext::open` and `vm::simple::run`, which inlines
them. Over random layouts the copy loop costs the same in both builds; the
scanner and the first walk, which calls it, do not.

## The change

`transform` already mapped invalid text byte by byte, a 4 KiB chunk at a
time, without looking for ASCII runs. Valid text whose character count equals
its length is all ASCII, so it now takes the same path. Each walk then cuts
the same 4 KiB pieces it found by scanning, charges each the same step per 64
bytes, and checkpoints after each chunk as before, so steps, limits,
cancellation and tracked memory are unchanged. A unit test checks that a walk
gives the same pieces, output and steps whether or not it looks for runs, for
every transform and lengths around the chunk and vector widths.

The portable scanner is untouched, and the portable build skips the same two
scans. Its scanner costs more, so it saves more: 26,950 instructions per call,
from 66,466.5 to 39,516.5. Stock binaries on the performance core, eight
rounds against the baseline, metered (unlimited in parentheses):

| Case | Candidate | Change |
|---|---:|---:|
| SIMD `downcase` | +7.00% (+7.91%) | −7.09% (−6.16%) |
| SIMD `upcase` | +6.16% | −9.11% |
| Portable `downcase` | +1.81% | −28.22% |

`scripts/compare.py --suite text --rounds 8 --baseline` against master's
binaries, with Rust 1.100.0 and the harness pinned to CPU 2, found no
disturbed rounds. `downcase` took 15.3% less time with SIMD and 29.7% less
portable, metered, and `upcase` 11.8% and 30.2% less; unlimited agreed within
0.3 points. The `sub` and `gsub` cases, whose blocks downcase short strings,
moved by at most 1.3%. The median change over all 66 text cases was −0.18%
with SIMD and −0.11% portable. Steps, tracked peak and retained bytes,
allocations and allocated bytes were identical in every case, and the golden
corpora report the same counters as master.

## Reproduction

Build each revision in its own detached worktree and target directory,
capturing the link with the mixed-text tool, which works for ELF links too:

```sh
TMPDIR="$BUILD/tmp" VIBE_LINK_CAPTURE="$BUILD/link" CARGO_TARGET_DIR="$BUILD/target" \
  cargo +1.99.1 rustc --manifest-path "$TREE/Cargo.toml" --locked --release \
  --example compare --no-default-features --features simd -- \
  -C "linker=$TOOLS/../mixed-text-placement/capture_link.py"
cp "$BUILD/target/release/examples/compare" "$BUILD/compare"
python3 "$TOOLS/relink.py" "$BUILD/link/link.json" "$BUILD/compare" "$BUILD/layouts" --front $(seq 0 16 4080)
python3 "$TOOLS/relink.py" "$BUILD/link/link.json" "$BUILD/compare" "$BUILD/layouts" --shuffle $(seq 1 64)
```

Relinking needs `cc`, `as`, `nm`, `readelf` and `objcopy`; each link takes
about a second. Each layout's `link.log` holds what its link printed, and a
link that fails stops the run with the end of that log. Write the case's fixture from `scripts/fixtures.py`, then time
and summarize:

```sh
python3 -c 'import json, sys; sys.path.insert(0, "scripts"); from fixtures import text_benchmark_cases
json.dump([c for c in text_benchmark_cases() if c["name"] == "text/downcase/metered"], open(sys.argv[1], "w"))' "$BUILD/metered.json"
python3 "$TOOLS/sweep.py" front.jsonl base=$BASE/layouts candidate=$CANDIDATE/layouts change=$CHANGE/layouts \
  --kind pad --layouts 0:4096:16 --fixture "$BUILD/metered.json" --cpu 2
python3 "$TOOLS/summarize.py" front.jsonl
```

`counters.py` and `profile.py` read the performance counters of the core they
run on through `perf_event_open`, which needs `kernel.perf_event_paranoid` at
2 or lower. Take event codes from Intel's tables for that core type; on a
hybrid part pass the matching `--pmu`.

The `test_*.py` files check the tools with stand-ins for the toolchain,
`compare`, the forked child and the kernel's sample ring, so they need
neither a real link nor performance counters. On Linux with lld,
`test_relink.py` also relinks a small program for real, and
`test_summarize.py` checks that the evidence below still gives the tables
above. The `Downcase placement` workflow runs them on Linux:

```sh
python3 -m unittest discover -s benchmarks/downcase-placement -p 'test_*.py'
```

## Evidence

[`evidence.json.gz`](evidence.json.gz) holds every timing sample with its
layout, round, CPU and load average; each layout's function addresses; the
instruction, front-end and profile counts; the stock loops' disassembly; and
the builds' revisions, toolchain and SHA-256 hashes. The sweeps are stored by
column; this turns one back into `sweep.py` rows for `summarize.py`:

```sh
python3 - "$TOOLS/evidence.json.gz" front-three front.jsonl <<'PYTHON'
import gzip, json, sys
sweep = json.load(gzip.open(sys.argv[1], 'rt'))['sweeps'][sys.argv[2]]
keys = [key for key, value in sweep.items() if isinstance(value, list)]
with open(sys.argv[3], 'w') as out:
    for values in zip(*(sweep[key] for key in keys)):
        out.write(json.dumps(dict(zip(keys, values))) + '\n')
PYTHON
python3 "$TOOLS/summarize.py" front.jsonl
```

The sweeps are `front-three` and `shuffle-three` for the tables above,
`front-stock` and `shuffle-stock` for the earlier two-build run, and `e-` and
`lp-` for the Skymont and Crestmont cores; `stock` holds the stock-binary
rounds.
