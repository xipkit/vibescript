# ADR-012: Defer a persistent cache for compiled scripts

## Status

Proposed for review, 2026-12-22. VIBE-328, following VIBE-316.

## Decision

Keep compiling from source on a fresh start. We found no host that
frequently starts with the same inputs, can retrieve a previous compilation
and spends a significant part of its startup time compiling. Defer both
the prototype and the file format.

Hosts that stay up should keep the immutable [`Script`](../../src/lib.rs)
and clone it for independent calls. The [module cache](../require.md)
already reuses compiled modules within a loader.

## Who could get a hit?

* **A running server.** Xip compiles the main script when it opens a kit.
  A thousand requests to that open kit reuse the same script. Checking
  the main script again with a different `require` for each module creates
  distinct inputs. Sharing that check within one load (VIBE-327) can
  help even on the first start.
* **A sleeping kit.** With a five-minute idle timer, a kit waking immediately
  after every idle sleep would wake about 288 times a day.
  At the [4.5 ms benchmark cost](../../benchmarks/ordinary-programs/README.md)
  for a 21,610-byte synthetic main, even free hits on every wake would save
  about 1.3 seconds per day, 4.5 ms at a time. Both the rate and the
  use of a desktop compile time here are assumptions. Deploys and crashes
  can add starts. In a controlled hosted test (XIP-172), a kit's local
  database file survived **0 of 12** idle wakes. A disk cache in the
  same container cannot count on surviving either. Fetching an artifact
  from elsewhere would consume some or all of the saving.
* **One-shot commands.** `vibes run` and `xip call` can reopen unchanged
  source. Running each of many different scripts for the first time
  gives zero hits. We found no recurring batch of unchanged scripts
  where this cost matters. Edits invalidate results for checkers and
  editors too.

## What the timings mean

VIBE-316 measured 36.1 ms compiling 194 site scripts and 7.5 ms running
each once. Its model replaces compilation with hashing source and
recreating allocations. At 12 µs per script that gives
`(36.1 + 7.5) / (194 × 0.012 + 7.5) ≈ 4.4×` for compile plus one call.
The roughly 15× estimate for compilation alone (188 to 12 µs, or 16.4
to 0.9 ms for one generated model) excludes process startup, file I/O,
authentication and actual decoding. We have no measured cache hit time.

### Fresh CLI processes

At `16bf9c8b` the [site benchmark](../../scripts/fixtures.py) selects
196 metered scripts. We ran each in a fresh `vibes run` process on a
shared Apple M4, macOS arm64, Rust 1.98.1, release builds. The stock CLI
took 662.4 ms in total. A second build timed just `engine.compile(&source)`
with `Instant` in [`execute`](../../cli/src/run.rs) and printed elapsed
nanoseconds to stderr. It spent **99.4 ms of 660.8 ms** compiling.
Making that step free on every invocation would give about **1.18×**
(`660.8 / (660.8 − 99.4)`) if the remaining costs stayed fixed.
Launching the process, reading source, selecting the entry point,
checking arguments, execution and output still take time.

We used the paths from `site_benchmark_cases()` with `accounting` true,
under `tests/site`. After one warmup launch per binary, Python timed
`subprocess.run` with captured output, alternating binary order across
scripts and rounds. Times sum per-script medians over five rounds.
All 980 pairs succeeded with identical stdout. For comparison, in one
process the [`compare` harness](../../examples/compare.rs) took 48.0 ms
to compile the same scripts and 8.6 ms for one warm call each (sums of
seven-round medians). The first compile in a new process can also pay
for [lazy builtin initialization](../../benchmarks/startup-parser.md).

## When to reconsider

Measure starts per unchanged set of inputs, how often an entry would
still be available, and compilation's share of time to first response
or command completion on the target host. Compare with keeping a process
alive. Prototype only if the avoidable time matters to that workload.
Then measure hits **and** misses including dependency resolution,
authentication, decoding, writes and eviction. Compare end-to-end latency
and disk use against compiling from source.

## Trust boundary for any future prototype

A hit skips the [static checker](007-static-types.md). A kit that can
replace bytecode and its adjacent checksum could supply instructions the
checker never approved. Treat a saved program as executable code.

1. Only a trusted host may publish successful compilations. Authenticate
   the entire bounded file, including its header and input identity, with
   a key unavailable to kits. Verify before decoding any fields. Decode
   the same bytes that were verified. A checksum or a kit-supplied key
   provides no authority.
2. Independently derive the expected identity from the exact source,
   transitive module contents and origins under current resolution rules,
   compiler build, bytecode format, target, options and host declarations.
   A newly shadowing module must invalidate a hit. On a miss, mismatch,
   failed verification or invalid encoding, compile from current source.
3. Store only portable program data such as bytecode, constants, types
   and debug locations. Bind callbacks, capabilities, module access,
   effect policy and limits from the current host on every load. Keep
   [metered compilation](../compiler-accounting.md) and runtime `require`
   on their existing paths so a disk hit cannot change their charges,
   cancellation or deadline behavior.
4. Budget storage and decoder allocations, version and fuzz the format,
   and compare hits with fresh compiles for results, diagnostics and
   quota boundaries. Test tampering, stale dependencies and changes to
   host permissions before exposing a loader.
