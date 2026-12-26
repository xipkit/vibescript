# ADR-010: Keep the stack VM and use one register VM if we replace it

## Status

Updated 2026-12-26 after VIBE-334. The direct compiler missed the speed
gate. [Results and recommendation](#direct-compiler-decision-2026-12-26-vibe-334)
follow the original VIBE-317 proposal of 2026-12-22.
The recommendation is to **keep the stack VM**. Both the original
[tier](../../benchmarks/typed-register/README.md) and the
[direct compiler](../../benchmarks/direct-register/README.md) run only in
separate source exports.

## Decision

Keep the [current interpreter](../vm.md). Reject a permanent register tier.
If we revisit dispatch, lower the checked program directly to one typed
register instruction stream in safe Rust. Select the engine at build time
during development. Retain the stack build as a differential oracle until
the replacement proves itself. No runtime translation, machine code
generation or mid-call switches between engines.

The tier wins when it can stay inside a numeric loop. Across 599 programs
the geometric mean was 1.07× on arm64 and 1.09× on x86_64. It slowed site
scripts in aggregate on both machines and missed the 3% regression gate
even on a repeated, isolated operation. These measurements describe the
tier. The direct compiler experiment below measures a different design.

## Why calls decide the architecture

The stack VM already has two dispatch paths. `simple::run` can decline an
instruction before charging it and let `Run::advance` handle it. A tier
introduces a third path with speculative charges and partially executed
instructions. In VIBE-316, an early implementation disagreed at 22,176
step limits.

We extended Able's loop translator with two experiments.

* A direct call can inline up to four levels of straight-line integer
  helpers. Unboxed registers hold the arguments, constants and checked
  arithmetic. We keep a snapshot before the call. If an addition overflows,
  the ordinary call runs from that snapshot and can promote to a big integer.
  Recursion and spare frame, local and operand capacity are checked before
  entry. If an allocation might be needed, the stack VM gets to perform it.
* For pooled `each`, `map` and `reduce`, the iterator still owns the yield,
  frame and finish. Subsequent turns inline the block body, including nested
  helpers and one captured integer. The capture changes only after all guards
  and charges succeed. The ordinary path handles a turn whose budget would
  run out midway.

Both work because the discarded computation has no visible effects. A block
that writes to a receiver, invokes a host or suspends cannot be replayed
after that effect. Resuming inside a nested call would require reconstructing
its frames, live values, handlers, source locations and outstanding charges.
Declining every such region keeps the exit cost on the hot path.

In one validation pass of the 300 XipKit programs, the tier executed
164,335 inline block turns and **zero** direct loop calls. The separate
stack dispatch probe counted 216,062 executions of `Op::Call`. Of those,
206,050 occurred outside a loop in the calling frame, 10,000 had bodies
the inliner could not lower and 12 had unsupported arity. This count
excludes other forms of invocation. Widening the supported arithmetic
would still miss most calls. A replacement should make ordinary calls
cheap using a real register window and the callee's proven entry point.

## Measurements

[Release samples](../../benchmarks/typed-register/samples.json.gz) use
`compare` against unmodified `de3e259e`, with VIBE-316 prototype
`e98f52b6` plus the experiment. Apple M4, macOS arm64, Rust 1.98.1 and
Core Ultra 9 285H, Linux x86_64, Rust 1.100.1. Each row sums per-program
median wall times for one metered call, after warmup. Five alternating
rounds, 5 ms pilot target, rotating case order. Linux ran on CPU 3.
Both machines were shared. Small differences are noisy.

| Suite | arm64 stack → tier (ms) | Speedup | x86_64 stack → tier (ms) | Speedup |
| --- | ---: | ---: | ---: | ---: |
| 18 generated models | 1,092.93 → 598.77 | 1.83× | 1,145.81 → 524.91 | 2.18× |
| 282 smaller programs | 1,166.67 → 1,189.97 | 0.98× | 1,327.15 → 1,202.67 | 1.10× |
| 196 site scripts | 11.67 → 12.38 | 0.94× | 12.44 → 13.43 | 0.93× |
| 103 core cases | 13.33 → 12.89 | 1.03× | 14.78 → 14.33 | 1.03× |

Median model speedups were 2.97× and 3.21× respectively. The VIBE-316
dispatch shares give theoretical ceilings of 6.2×, 3.0×, 4.0× and 2.7×
for these four groups even if dispatch were free.

We repeated the native kernels for 32 rounds with a 19 ms target and
varying environment padding. WASI Preview 1 used Wasmtime 48.0.2 on the
M4, five rounds with a 12 ms target. Speedup is stack time divided by
tier time. The last column switches the tier off and on in the same
arm64 binary as a control.

| Case | arm64 | x86_64 | wasm | arm64 off / on |
| --- | ---: | ---: | ---: | ---: |
| Direct call in loop | 9.30× | 14.63× | 10.59× | 8.39× |
| Block each | 2.00× | 1.69× | 1.94× | 1.84× |
| Block map | 1.22× | 1.46× | 1.27× | 1.29× |
| Block reduce | 1.50× | 1.77× | 1.11× | 1.63× |
| Recursive Fibonacci | 1.01× | 0.97× | 0.98× | 0.99× |
| Member even | 0.60× | 0.74× | unmeasured | 0.74× |

Even the **fastest** `member-even` sample went from 445 to 750 µs on
arm64 and 709 to 942 µs on x86_64. The probe counted 64 exits at
`even?` before disabling that region. The lookup remains on each back edge. With the tier switched off in the same build, direct calls
took 15.34× as long on x86_64 and 11.20× as long on wasm in the five-round
control. Wasm Atlas, Mixer and Retail measured 4.18×, 6.05× and 1.14×
against master.

### Costs during coexistence

| Release compare artifact | Stack bytes | Both engines, bytes | Growth |
| --- | ---: | ---: | ---: |
| arm64 | 8,345,944 | 8,493,992 | 1.8% |
| x86_64 | 45,823,928 | 46,742,056 | 2.0% |
| wasm | 32,997,654 | 33,748,239 | 2.3% |

These are unstripped harness artifacts, including instrumentation. Compiling
the 599 scripts once each took 686.0 → 697.5 ms on arm64 and 845.3 → 802.6 ms
on x86_64, summing medians. The direction varies. Loop translation happens
**after** compilation. Five instrumented cold passes over the 300 programs
on arm64 spent 21–64 ms building loop regions alone. Warm call timing hides
that cost. The compiler and cache also use uncharged memory, so matching
script counters does not establish sandbox safety.

Clean release harness build times were 101 → 325 s on arm64 and 148 → 157 s
on x86_64. Competing builds overlapped the arm64 run. These single samples
cannot isolate the extra Rust compilation cost.

## Correctness evidence

* On all three targets, the 599 validation rows matched master, including
  encoded results, logical steps and tracked peak and retained bytes.
* On arm64 all eight golden suites passed the normal gates. From the same
  fixture directory, 233,906 raw engine records differed only in four replay
  cases marked variable. All 148,667 stable successful counter triples
  matched. The CLI passed 2,867 cases and LSP passed 216 sessions.
  Strict comparison to historical recordings still reports drift, including
  the same 23,060 replay quota differences on master. No goldens changed.
* `zz_quota` ran the original 29 kernels and ten new ones, including nested
  calls, late buffer growth and overflow after successful inline turns.
  For each kernel we swept each axis independently from zero through the
  full step count, each byte through peak, and recursion depths 0–8.
  Tier off and on produced byte-identical output, including diagnostics,
  stack frames and counters. Each target passed 55,914 step and 351 recursion
  cutoffs. Memory cutoffs numbered 106,746 per native target and 130,114 on
  wasm. These results apply to the tested programs and limits.
* With the tier on, the arm64 gate build passed 970 library and 1,299
  integration tests, including 65 cancellation or deadline tests.
* Both native targets observed cancellation and deadline expiry during an
  active inlined call loop and an active captured block. The probes checked
  the error kind and bounded completion. They do not establish identical
  poll locations or latency. The native thread probe did not run on wasm.

## Conditions for reconsideration

VIBE-334 completed the first experiment below and missed its gate. The
remaining conditions apply only if the decision is reopened.

1. First measure an engine with real calls and no inlining. Profile steps
   and time by operation class, including collection and host work. Require
   a repeatable benefit on ordinary programs before funding a full rewrite.
   Flynn proposed at least 1.15× geometric mean and no case over 3% slower
   on both native targets. Run the full paired performance gate and verify
   disputed timings with instruction counts.
2. Lower from the checked program under the compile budget. Bound growth
   per function and per program. Move values on last use so a stale register
   cannot turn a unique array append into repeated copying. Keep uncommon
   operations in shared helpers. Store real continuation state at every
   suspend point.
3. Give each fused operation an ordered map of logical charges, source
   locations and memory events. Batch only across safe boundaries. When a
   quota or poll falls inside, settle the exact prefix and preserve the
   failing location, latched error and handler state. Require the same
   observable byte-limit behavior. A different memory contract would need
   a separate decision before changing any goldens.
4. Before switching defaults, cover every opcode, host suspension and
   resumption, exceptions, copy-on-write, cancellation latency, the golden
   and benchmark suites, exhaustive small limits, sampled large limits and
   differential fuzzing. Measure compile time, idle script size and peak
   memory again. Keep the oracle for one clean release and an agreed fuzz
   budget, then remove it. No permanent second engine.

## Direct compiler decision, 2026-12-26 (VIBE-334)

**Keep the stack VM. Recommend closing VIBE-318 through VIBE-321.** Judge
VIBE-322 separately on memory saved by packing numeric arrays. Mauricio
decides whether to fund further work. The [direct prototype](../../benchmarks/direct-register/README.md)
met the tested safety gates but missed both speed thresholds. The required
geometric mean was 1.15× with no individual case more than 3% slower on
either native target.

### What ran

Two exports of `8cc9513b` selected the engine at build time. In the
experiment the checked compiler assigns frame-relative registers directly
and emits numeric operations and calls into one stream. A proven callee
takes ownership of its arguments in a fresh local window. Return writes
to the caller's first argument register. There is no inlining, replay,
runtime translation, code generation for the host CPU or new unsafe Rust.

This tests a partial lowering with tagged values. Dynamic binding, variable
operand layouts, file scopes, collection operations, host calls, handlers
and suspension still use shared instructions. All 599 programs and 26
kernels ran. In a separate arm64 validation pass 566 of the 599 executed
at least one register instruction, including 194 site scripts. The other
33 used only shared operations. Results cannot predict the speed of a
complete rewrite.

### Safety before timing

* A cursor per nested compiler buffer is bounded by syntax depth. The
  compiler reserves suspended tasks by size. Each emitted instruction
  still occupies 16 bytes, with no extra slots or cache. The two register
  banks reuse the charged locals and operand buffers. Even a fused read of
  two parameters checks both logical growth points and advances through
  their source locations separately.
* For all 39 `zz_quota` programs the stack and register releases produced
  byte-identical outcomes, diagnostics, backtraces and counters. Each
  target passed 55,914 step cutoffs, 351 recursion cutoffs (0–8) and
  every byte from zero through peak (105,775 native, 129,199 WASI).
  The axes were swept independently.
* On both native machines, cancellation and deadlines stopped active loops,
  calls and captured blocks with the expected error within the two-second
  bound. The threaded interrupt test does not run on WASI.
* All 625 validation rows matched the stack build on their respective
  targets, including encoded results, steps, peak and retained memory.
  Native runs used Detroit time. WASI used UTC. The two time-sensitive
  site outputs also matched native when rerun in UTC.
* On arm64, 977 library tests, 1,307 integration tests and all eight normal
  golden suites passed. Of 233,906 raw engine records, only four explicitly
  variable replay values differed. All 148,667 stable successful counter
  triples matched. Both builds showed the same 23,060 replay quota
  differences against historical recordings. No goldens changed.

### Speed and cost

[Paired release samples](../../benchmarks/direct-register/samples.json.gz)
on Apple M4 macOS (Rust 1.98.1), Core Ultra 9 285H Linux CPU 3 (Rust
1.100.1) and wasm32-wasip1 under Wasmtime 48.0.2 on the M4. Six rounds
alternated executable order and rotated the cases with a 5 ms pilot target.
Native launches varied environment padding. Each cell sums per-program
median metered call times after warmup in milliseconds, stack → register.
Speedup is stack time divided by register time. The gate weights programs
equally and excludes the 26 isolated kernels.

| Suite | arm64 | x86_64 | WASI |
| --- | ---: | ---: | ---: |
| 18 models | 602.67 → 690.65 (0.873×) | 963.29 → 973.07 (0.990×) | 1,066.13 → 1,103.83 (0.966×) |
| 282 smaller programs | 680.42 → 710.85 (0.957×) | 1,279.16 → 1,146.70 (1.116×) | 1,286.58 → 1,302.01 (0.988×) |
| 196 site scripts | 7.07 → 7.43 (0.952×) | 11.72 → 12.00 (0.977×) | 11.94 → 12.13 (0.985×) |
| 103 core cases | 7.93 → 8.43 (0.941×) | 14.33 → 14.57 (0.983×) | 14.69 → 14.81 (0.991×) |
| **599-program geometric mean** | **0.947×** | **1.044×** | **0.986×** |
| Medians over 3% slower | 359 | 63 | 100 |

Both hosts were shared. The x86_64 smaller-program timings varied sharply
between rounds, including a large apparent improvement in compilation.
Do not treat each flagged median as a confirmed regression. On x86_64
`loop_float_compare` was over 3% slower in all six pairs (130.0 → 148.6 µs
median). On arm64 `abundant_odd_numbers` was slower in all six pairs
(10.73 → 13.82 µs). Six further macOS hardware-counter pairs over 20,000
timed calls confirmed more work, 6.47 → 7.77 billion instructions retired
per process including startup and warmup.

**Site scripts still lose time.** Twelve further site-only rounds at a
10 ms target measured 7.21 → 7.62 ms (0.947×) on arm64 and 12.09 → 12.29 ms
(0.983×) on x86_64. Twenty native kernel rounds at 20 ms gave mixed call
results. A loop making 10,000 real calls measured 0.967× / 1.235× and
recursive Fibonacci 0.877× / 1.116× respectively. On the M4, retired
instructions changed by −1.0% and +13.2% respectively in separate longer
runs. WASI measured 1.021× and 0.962× in the six-round pass.

| Cost, stack → register | arm64 | x86_64 | WASI |
| --- | ---: | ---: | ---: |
| Compile 599 scripts, sum of medians (ms) | 367.56 → 377.17 | 705.96 → 671.15 | 545.51 → 550.53 |
| Unstripped release compare artifact (bytes) | 8,383,800 → 8,400,280 | 45,992,072 → 46,031,832 | 33,115,709 → 33,160,538 |
| Median peak process RSS, three validation runs (MiB) | 82.58 → 81.52 | 66.29 → 65.51 | 76.16 → 76.50 |
| Largest tracked call peak, identical (bytes) | 5,006,784 | 5,006,784 | 4,567,152 |

RSS includes all 625 inputs and the harness, plus Wasmtime for WASI.
The largest tracked peak was `program/feed_archive`. Warm timings exclude
script compilation and Wasmtime startup.

### Where the work went

The separate dispatch probe counted 215,857 statically placed script
calls in the smaller programs and 4,402 on the sites. The models executed
none. The call instruction includes entry, while the body and return have
their own attribution. The following percentages are **logical steps /
instrumented elapsed time** for one validation pass per program. The probe
reads the clock at dispatch boundaries and overweights short instructions.
Use the uninstrumented samples above for speed.

| Operation class | Models | Smaller | Sites | Core |
| --- | ---: | ---: | ---: | ---: |
| Register reads, literals and math | 25.0 / 21.6 | 13.3 / 16.1 | 32.7 / 27.3 | 26.0 / 29.7 |
| Statically placed calls | 0 / 0 | 1.1 / 0.6 | 2.8 / 1.7 | 0.2 / 0.2 |
| Other calls and returns | <0.1 / <0.1 | 12.7 / 9.9 | 2.9 / 5.1 | 11.2 / 8.4 |
| Shared loads, stores and stack operations | 47.5 / 49.0 | 17.7 / 21.8 | 28.6 / 26.6 | 17.4 / 23.9 |
| Collections, members and dynamic dispatch | 11.1 / 8.5 | 32.0 / 22.0 | 12.2 / 15.5 | 17.0 / 9.6 |
| Host entry | 0 / 0 | 0.6 / 1.0 | 0 / 0 | <0.1 / 0.1 |
| Other, including control flow and setup | 16.4 / 20.9 | 22.6 / 28.5 | 20.9 / 23.7 | 28.2 / 28.2 |

The compiler reached ordinary calls, but their entry cost accounts for
little of the measured work. Much of the movement between locals and
temporaries remains. Paying for explicit window checks and preserving each
charge did not deliver the broad gain needed to justify replacing the VM.
