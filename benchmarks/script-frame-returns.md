# Where to switch script frames

VIBE-225 keeps frame transitions in `Run::advance`. The ordinary return path is worth specializing in VIBE-226. The simple interpreter keeps its current function, outer frame slice and mutable executing frame as separate arguments. It can run arithmetic, branches and captured-local accesses until it declines an instruction. At that boundary the borrows end and the owner can change the frame stack.

## Decision for VIBE-226

Keep the existing direct `Call` path, including `enter`, and reclassify the new top frame as master does today. Keep `frame.ip` authoritative. Both experimental thin drivers in VIBE-222 lost call or block/method gains. Moving the switch into the hot opcode match changed the generated arms and produced 24 confirmed M4 timing regressions above 3%. Reducing the frame to 128 bytes separately failed the portable Intel capability JSON guard by 8.90%. The experiments here start at `20247675` with master's 136-byte frame, argument copies and program ownership. [VIBE-222 measurements](https://github.com/xipkit/vibescript/pull/1465#issuecomment-7331671680)

Use the existing ordinary `Return` / `Finish` branch in `advance`. Its checks already cover the current target, run boundary, stack return destination, handler guards, constructor, initializer, checked return type and program release. The instruction advances and charges, computes the result (including implicit nil), and checks exports in the existing order. Pooled block turns retain their existing `finish_pooled` path.

Within that branch, specialize removal of **one root-program script frame** when it has finished binding and all six auxiliary stacks are at that frame's bases. These are loops, pending arguments, iterations, addresses, bypasses and text builders. Test each length against its base. An enclosing frame can own entries in any of them. Truncate operands and locals to their respective bases, truncate the frame vector to the returning frame’s index so it drops in place, and push the result through the existing charged buffer operation. A live auxiliary entry, such as a loop left by an early return, takes the existing general unwind.

These conditions explain the work saved. The frame owns its program `Arc` and dropping it releases that reference. Program slot zero has no deferred file release. The stack return destination excludes an abandoned require, a script frame owns no iteration-pool slot, and a frame that has finished binding owns no parameter entry. The next pass through `advance` still processes pending activations, compares the caller's program by `Arc::ptr_eq` and handles host and iteration frames. `programs::pin` can install a new `Arc` for the same program index. Index equality alone would make a dispatch bypass incorrect.

## Which work paid off

Three scratch builds isolated the change. **Bypass** marked the new depth settled after a plain or proven direct call with matching program identity, or after returning to a same-program script caller. **Pop** specialized only the ordinary unwind above. **Both** combined them. Nine core fixtures ran in the native portable release build on Apple M4 and Intel Core Ultra 9 285H (P-core 2). Each fixture used its expected output. Digests, VM steps, tracked peak and retained bytes matched master across the builds on each host.

The table shows median within-round time changes across ten rotated rounds targeting 150 ms per fixture. Each round also ran the baseline binary a second time. Times are metered except for the capability JSON guard.

| Workload | M4 bypass | M4 pop | M4 both | Intel bypass | Intel pop | Intel both |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Direct calls | +7.42% | −4.96% | +3.42% | +5.52% | +0.90% | +5.84% |
| Fibonacci | +0.97% | −5.42% | −5.24% | +6.96% | +0.19% | +8.34% |
| Block yield | +1.70% | −4.53% | −2.86% | −0.01% | −0.12% | +1.47% |
| Method calls | +0.70% | −1.02% | −0.74% | −0.38% | −0.50% | +0.05% |
| Numeric loop | −1.32% | +0.42% | +0.09% | +1.13% | +0.04% | +0.49% |
| Float comparison | +1.15% | −0.66% | +0.62% | +0.68% | −0.73% | +0.99% |
| Branches | +0.46% | +0.67% | +0.34% | −0.06% | −1.18% | +0.25% |
| Range reduce | −0.41% | +0.31% | +0.63% | −0.84% | −1.28% | +0.64% |
| Capability JSON, 512 keys | +0.70% | −0.19% | +1.13% | +0.54% | +0.83% | +0.29% |

The M4 placement check compared the pop probe and baseline at 16 matching front-pad sizes. Symbol addresses confirmed 64-byte increments across placements. Two rounds at each placement included a repeat of the same baseline binary. The median paired changes were −3.43% for direct calls (faster at 15 of 16 placements), −5.44% for Fibonacci (16/16), and −4.20% for block yield (16/16). Their baseline repeats moved +0.54%, −0.16% and −0.37%, respectively. The five non-call control medians ranged from −0.74% to +0.37%. Padding was confined to this experiment.

In the as-built M4 portable binaries, three pairs of runs at 100 and 300 iterations isolated retired instructions per benchmark invocation by subtracting process totals and dividing by 200. Direct calls used 1,406,632 on master, 1,409,612 with the bypass and 1,361,457 with pop. Fibonacci used 860,395, 862,672 and 818,585, respectively. The simple loop kept the same mnemonic sequence in every probe, including the in-place drop below, on each host. Its symbol occupied 13,672 bytes on M4 and 18,384 bytes to the next symbol on Intel, with 848 and 776 bytes of local stack reservation respectively.

## Cost of one direct call and return

On Intel, single-stepping the optimized portable benchmark from the sixth entry into `enter` up to the seventh captured one steady-state iteration of the two-integer `add` fixture. The counts include executed instructions in callees. Source line tables and call boundaries partition the 3,143 baseline instructions as follows.

| Work in one iteration | Instructions |
| --- | ---: |
| Entry checks, entry result handling and bookkeeping around locals and pin | 86 |
| Open local slots, including buffer capacity checks | 119 |
| Pin the program and acquire its reference | 35 |
| Bind two arguments, then truncate their caller stack slots | 147 |
| Construct and push the frame | 155 |
| Reclassify the callee and caller and prepare both simple-loop entries | 120 |
| Execute the caller and callee instruction arms, including loop entry and exit | 1,985 |
| Decode and check the ordinary return and the next direct call | 190 |
| Unwind the frame, including its drop | 273 |
| Deliver the return value | 33 |

The buckets include 611 instructions attributed to `charge` or `charge_slowly`, including 42 in the two opcode transitions and 34 in argument binding. The two value clones themselves took 20 instructions, the frame drop took 19, and the two simple-loop prologues and epilogues took 30 combined. These are subsets of the table. The bypass executed 3,153 instructions for the same iteration. Pop executed 3,033. That isolates a return-side saving even on the host where the first timing comparison showed little change.

## Drop the frame in place

The pop probe used `frames.data.pop()`. On Intel the trace showed a 30-instruction call to `memcpy` moving the 136-byte popped frame onto the native stack, followed by its drop. A fourth probe (**trim**) changed only that statement to `frames.data.truncate(current)`. It executed 3,016 instructions for the same iteration, 127 fewer than master. Both versions drop the program reference exactly once.

Eight further paired rounds targeting 500 ms per fixture compared master, pop, trim and a second run of the master binary. Use trim for the implementation trial. Its call gains appeared on both hosts.

| Metered workload | M4 master → trim, µs | Paired change | Intel master → trim, µs | Paired change |
| --- | ---: | ---: | ---: | ---: |
| Direct calls | 47.86 → 46.33 | −2.96% | 67.08 → 65.37 | −1.87% |
| Fibonacci | 33.97 → 32.19 | −5.33% | 44.64 → 42.02 | −4.69% |
| Block yield | 136.17 → 129.88 | −4.46% | 168.83 → 163.08 | −3.77% |
| Method calls | 94.97 → 94.04 | −0.63% | 151.35 → 148.69 | −1.69% |

Among the nine measured fixtures, the largest trim median increase was capability JSON on both hosts (+2.17% M4, +0.57% Intel). Across 16 M4 placements, trim improved direct calls, Fibonacci and block yield at every placement. Their median changes were −4.96%, −5.61% and −4.68%, with same-binary controls of +0.23%, −0.30% and −0.12%. Numeric loop had the largest control-workload increase at +2.23% across placements. The unpadded direct-call fixture still used 14,530 steps, peaked at 1,544 tracked bytes and retained zero. On M4, 51 VM unit tests passed on the trim probe. The native CLI returned 152 from a script combining an early return inside a loop with recursive Fibonacci.

## Implementation gate

VIBE-226 should branch from the then-current master and compare the unpadded release binaries on native M4 and x86_64. Run the portable and SIMD core sweeps in metered and unlimited modes, repeat timing increases above 3% with eight paired 500 ms rounds, and confirm allocation and fresh-process RSS outliers. A confirmed increase above 3% on either host rejects the candidate. The direct-call and Fibonacci gains must also survive in the final build. Include VIBE-223 in a joint comparison if its source is available.

Compare the hot arms, prologue, stack reservation and frame size in both final binaries. Audit results, errors and source locations, step and memory quota boundaries, and tracked peak and retained bytes against master. Exercise early returns with live auxiliary state, pooled blocks, nonlocal returns, ensure, host reentry, required-file environment release and recursion. Run the full local gate and WASI. Close VIBE-226 on findings if the isolated return optimization fails these checks. Carrying the instruction pointer in a register would touch every exit, error and fused branch and would need a separate design decision.

## Reproducing the probes

The evidence archive contains the scratch diffs against the baseline, per-round nanoseconds, the same-binary controls, fixture iterations, output and accounting records, instruction counts, executable hashes, symbol measurements and the instruction trace grouped by function. The diffs apply independently. [Download the evidence](results/script-frame-returns.json.gz).

Build each variant with `cargo build --release --locked --example compare --no-default-features` using a separate target directory and rustc 1.99.1. Select the nine named cases from `scripts/fixtures.py::benchmark_cases()`. Run the release `compare` executable with the fixture JSON, `1 validate` for outputs and counters, then `0 timing` for the per-case iteration counts. Each host used one runner symlink and rotated binary order. Percentages are medians of paired ratios, so they can differ from the ratio of displayed median times.

For the Intel trace, break at the machine-code entry to `vibescript::vm::enter` in the `function_calls/metered` validation run, ignore the first five hits, then single-step until the program counter next equals that entry address. Symbolize executable-relative addresses with `addr2line -afiC` to retain inlined charges. For the placement check, relink each portable build with 64 to 1,024 bytes in front of the text at 64-byte intervals. Verify the shift in text symbols between consecutive links before timing.
