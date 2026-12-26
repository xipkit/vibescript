# Where ordinary programs spend their time (VIBE-316)

The [10× runtime audit](../runtime-10x/README.md) looked for cases that cost far
more than they should. This report asks what limits programs that have no such
case. It was measured at `de3e259e` on an Apple M4 with Rust 1.100.0.

## Baseline

`python3 scripts/xipkit_bench.py` runs the 300 programs. One call
of each takes 1,420.6 ms in total, and compiling them takes 365.6 ms. Together
the calls run 261.8 million steps, at 3.7 to 12.0 ns per step between the first
and last deciles.

| Program | One call | Compile | Tracked peak |
| --- | ---: | ---: | ---: |
| Atlas model | 143.8 ms | 56.2 ms | 207 KB |
| Mixer model | 86.4 ms | 47.8 ms | 453 KB |
| Retail model | 119.1 ms | 49.1 ms | 408 KB |

An idle compiled script holds about 11.4 KB for 1.6 KB of source.

## Shares

The profile was sampled for about the same time per program, so that long
programs do not hide short ones. "Dispatch" is the interpreter loop, cloning and
dropping values, and step and memory accounting. The ceiling is the speedup if
all of that cost nothing.

| Group | Dispatch share | Ceiling |
| --- | ---: | ---: |
| Generated models | 84% | 6.2× |
| 282 smaller programs | 67% | 3.0× |
| Site scripts | 75% | 4.0× |
| Core language cases | 63% | 2.7× |

No change to dispatch alone can make the whole suite ten times faster. The rest
is work inside strings, regexes, hashes, JSON and the allocator.

Removing the accounting altogether saved 5% on the models and 3% on the smaller
programs, so the limits are not what makes programs slow.

## Costs of single operations

[cases.json](cases.json) isolates one operation per case. For timings, divide
`ns_per_call` by `items`, the number of repetitions in one call. Subtract
`loop-baseline`, or `member-baseline` for the `member-` cases, to remove the
surrounding loop.

```sh
cargo build --release --locked --example compare
target/release/examples/compare benchmarks/ordinary-programs/cases.json 0 timing
```

The table shows results at `de3e259e`. For a new estimate,
[measure retained bytes per item](#retained-bytes-per-item) on your checkout.

| Case | ns per item | Case | Tracked bytes retained per item |
| --- | ---: | --- | ---: |
| `loop-baseline` | 23 | `retain-ints` | 26 |
| `call-in-loop` | 83 | `retain-strings-20` | 159 |
| `call-fib-20` | 74 | `retain-records-4` | 242 |
| `block-map` | 53 | `retain-records-8` | 370 |
| `block-each` | 62 | `retain-json` | 8.5 per byte of text |
| `block-reduce` | 61 | | |
| `string-interpolate` | 100 | | |
| `method-in-loop` | 159 | | |
| `record-build-read` | 162 | | |
| `hash-count` | 349 | | |

Members the VM calls directly are much cheaper than those it looks up by name:

| Direct | ns | By name | ns |
| --- | ---: | --- | ---: |
| `member-even` | 45 | `member-to-s` | 120 |
| `member-hash-fetch` | 53 | `member-hash-fetch-default` | 221 |
| `member-array-fetch` | 38 | `member-array-fetch-default` | 206 |
| | | `member-clamp` | 130 |
| | | `member-divmod` | 236 |

These are medians of seven runs. `compile-kit` is a 21.6 KB kit of 150 small
functions and takes about 4.5 ms to compile.

### Retained bytes per item

Run this from the repository root. In `validate` mode, `compare` reports
`tracked_retained_bytes` for one call. Divide by the matching case's `items`
in `cases.json`. For `retain-json`, `items` counts bytes of input text.

```sh
python3 - <<'PY'
import json
import subprocess
from pathlib import Path

cases = Path("benchmarks/ordinary-programs/cases.json")
compare = ["cargo", "run", "--release", "--locked", "--example", "compare", "--"]
output = subprocess.check_output([*compare, cases, "0", "validate"])
rows = map(json.loads, output.splitlines())
retained = {row["name"]: row["tracked_retained_bytes"] for row in rows}
for case in json.loads(cases.read_bytes()):
    name = case["name"]
    if name.startswith("retain-"):
        unit = "input byte" if name == "retain-json" else "item"
        print(f"{name} {retained[name] / case['items']:.1f} bytes per {unit}")
PY
```

## Earlier findings

Every case in the 10× audit was run again at this revision. None of the scaling
problems remains.
