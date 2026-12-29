# Golden corpora

The Rust implementation is the reference. These files record what it observably does on every corpus that was once validated against Go v0.70.0, so validation needs no Go toolchain. `scripts/golden.py` runs each case against a build and fails on any observable difference:

```sh
python3 scripts/golden.py                          # build, then check every corpus
python3 scripts/golden.py --corpus replay,cli      # check some corpora
python3 scripts/golden.py --record --corpus parse  # accept a deliberate change
```

It builds `examples/golden.rs`, the engine harness, and the `vibes` binary with the `gate` profile (release optimizations with parallel code generation); `--harness`, `--bin` and `--no-build` check other builds. With `CARGO_PROFILE_GATE_DEBUG_ASSERTIONS=true` in the environment, the builds also check debug assertions, such as the one that the removed-spelling rules' parser reads every source the compiler accepts; `scripts/parse-sweep.py --harness` takes such a build too. A full check takes about a minute on ten cores after the build. `./scripts/check` runs it, and `scripts/compare.py --validate-only` runs the engine corpora against its portable and SIMD builds.

To check or re-record only affected cases, pass `--cases FILE`, where the JSON file maps corpus names to lists of exact case ids, for example `{"conformance": ["case_id"]}`. Use it with `--record --corpus conformance` to preserve every unselected observation and counter. Selected recordings still run twice, validate independent fixture expectations, and preserve the contents of unselected LSP replies when their shared table is renumbered.

## Case counts and sources

Run `python3 scripts/golden.py --counts` to see the current case count for each corpus alongside its sources. The runner reads the case definitions without building or running the harness or `vibes`. To compare totals with a partial run, pass the same `--corpus` and `--cases` filters. Use `--list` for names and sources alone.

| Corpus | Sources |
| --- | --- |
| `conformance` | Generated cases in `scripts/fixtures.py` and the host-binding, required-file, capability, block and signature generators, site and upstream programs, and benchmark cases |
| `language` | `tests/language.json` |
| `rejections` | Runtime errors in `tests/language-errors.json` and compile errors in `tests/syntax-errors.json`, including static rejections marked with `static_error` |
| `compatibility` | Selected differences from Go in `docs/compatibility-cases.json`, the generators' policy cases, `docs/*-differences.json` and `docs/computed-call-gaps.json` |
| `replay` | Calls and compiles recorded from Go v0.70.0's test suite in `replay/` |
| `parse` | Parse-only cases from `scripts/mutations.py`, which deletes, duplicates or inserts a token in a site or upstream program, or cuts it after a line |
| `cli` | `vibes` help and flag errors, the bundled language guide, `run`, `analyze` and `fmt` on each program in `tests/site`, `tests/upstream` and `examples`, `fmt` on generated whitespace files and whole trees, and `test` on a small suite |
| `lsp` | One case per `vibes lsp` session from `scripts/lsp_sessions.py` over `tests/site`, `tests/upstream/examples` and `tests/lsp`, plus the malformed-message session |

## Format

Each `<corpus>.jsonl` or `.jsonl.gz` file has one JSON object per line, sorted by case id. The id is stable, and the source lives elsewhere, so a rewritten source is checked against the same observation. An engine case records one of:

- `"ok"`: the result as a typed-v1 node, which keeps value kinds, exact float bits, raw bytes and hash order (see [the site corpus](../site/README.md)). A NaN is `["float", "nan"]`, since scripts cannot observe its sign or payload and CPUs differ in them. Times and ranges have their own nodes; other values are `["opaque", kind, rendering]`.
- `"compiled": true` for a compile-only case that compiles.
- `"error"`: `phase` (`compile`, `call` or `setup`), `kind`, the script-visible `class`, `message`, and `at`, the one-based line and character column.

Output a case wrote is `"stdout"` and `"stderr"`, as text, or `{"hex": ...}` when it is not UTF-8. Values, messages and output longer than 4 KiB are recorded as `{"sha256", "bytes"}`. A command records `status`, `stdout`, `stderr` and, for `fmt -w`, a digest of the rewritten tree; paths under its scratch directory read `$TREE`. A language-server session records one index per message into `lsp.replies.jsonl.gz`, the distinct replies with request ids removed.

The runner fixes what a result could otherwise take from the host. Scripts draw entropy from a seeded generator unless a case fixes it. Every process takes its local zone, America/Detroit where the Go results were recorded, and the zones scripts name from the bundled tz database. `--record` runs every case twice; a case whose observation still differs between the runs, because it reads the clock, records only its outcome, such as `{"varies": "ok"}`, and is checked only for that. The goldens pass on macOS arm64, where they were recorded, and on Linux x86_64.

`language` keeps its goldens where they already were: the expected values and output in `tests/language.json`. Cases that carry an independent expectation, in `tests/language.json` or a fixture generator, are also checked against it, and `--record` refuses a build that misses one or crashes.

Accounting counters are separate, in `<corpus>.counters.jsonl.gz`: `[id, steps, peak bytes, retained bytes]` for each case that returned, or `[id]` when they varied. Changes are reported as counter drift and fail only with `--strict-counters`. A change that alters accounting on purpose, such as removing a runtime check the checker proves, re-records the counters of the affected corpora with `--record` and keeps every observation; its commit says why the counters moved, and [the counter log](#counter-log) lists it. Counters also differ slightly between platforms: on Linux x86_64 about 4,800 cases report drift, most of them eight bytes of peak memory. A `replay` case recorded under Go's tight quota whose runtime outcome changes to or from a step or memory quota error is reported as accounting drift too, and fails only with `--strict-quota`. A compile failure is always an observable difference, even when the other outcome is a quota error.

## The replay corpus

`replay/` holds what a Rust-only replay needs from a recording of every `Script.Call` and `Engine.Compile` that Go v0.70.0's test suite made: `programs.jsonl.gz` has the 7,452 distinct sources, `inputs.jsonl.gz` the 1,314 distinct argument sets as typed-v1 nodes, and `cases.jsonl.gz` one line per case with its Go test, program, entry point, arguments and limits. 15,969 calls run with generous limits, 38,393 under the quota Go's test set, and 2,465 sources are only compiled. A one-off importer, since removed, built these files from the recorder's fixtures; the Go outcomes are not kept.

## Static types

Every source in these corpora is written in the language of [ADR-007](../../docs/adr/007-static-types.md) and [ADR-008](../../docs/adr/008-canonical-surface-for-ai-authors.md), and `golden.py` compiles every engine case with static types, declaring the globals and capabilities the case supplies by their values' types, as a statically typed host would: a case must compile and do what its golden records. A case whose purpose is to fail with static types carries `static_error`, the checker's first error as `{"code", "at"}`, which is checked as an independent expectation; its golden records the compile error.

The `parse` corpus records only whether each source parses: its token mutations deliberately produce malformed or partially valid programs, so a case records `compiled` when its source parses and otherwise the syntax error `Engine::compile` reports, whatever it would report about types. Static rejections belong in the semantic corpora, where their first diagnostic is recorded explicitly.

## History

The `guide` command adds eight CLI records for its Markdown output, help and
argument errors. Only the 23 existing records containing root help change, to
include its command entry; all other observations and counters are preserved.

The corpora were validated against Go v0.70.0 until the Rust implementation became the reference, and moved to the static language when static types became the only mode (2026-09-26). The migration rewrote their sources, turned the cases that tested removed features into static rejections and recorded each non-mechanical decision, one per case, in `migration-decisions.jsonl`; that file and the migration tooling are in the repository's history. Until the ADR-004 escape hatch and the runtime support for removed spellings were deleted, a static rejection's golden kept the outcome it had in the ADR-004 language; those goldens now record the compile error, and 611 more cases whose removed spellings the checker had missed became static rejections. Accounting counters were not re-recorded with either change; they were brought up to date afterwards, as the counter log records.


## Soundness audit after legacy deletion

The soundness changes were rebased onto the legacy deletion at `bab6498`. Its
fixtures and goldens were kept, then the intentional source changes and static
expectations were reapplied. Its broader removal rules handle item 8; a typing
fallback covers scoped removed calls on literal values that would otherwise
fail silently. Ambiguous call shapes have no automatic fix.

Relative to that baseline, 28 more language cases become static rejections:
compound class-constant writes and removed or invalid scoped member calls.
`error_handling_109_binding_implicit_it` returns to the language corpus because a
rescue binding has its own error-typed scope. `iteration_to_hash_duplicates`
uses a string key in its checked pair, preserving the duplicate-key result.
There are 176 corrected static expectations among existing rejection fixtures;
their goldens have 193 changed observations, principally earlier type errors,
accurate spans (including interpolations and instance parameters), and the eight
`operator_visibility_*` cast failures that now raise `TypeError`.

The five replay cases `call2512`, `call2515`, `call2518`, `call2521` and
`call2524` are static rejections, each expecting `V0101` at 4:19: their
`fetch_values` splat supplies symbols where string keys are required. Their old
step-quota outcomes no longer conceal the compile failure. Positive checker and
runtime tests cover a string splat. The replay corpus has 64 changed static
expectations and 85 changed observations, including the restored rescue cases
`call15776` and `compile1153`, invalid module annotations, checked block results,
unsupported conversions and selectors, tuple mutation, and module-resolution
reasons.

Eleven replay sources are rewritten while preserving their runtime purpose:
`call41858` declares its returned `to_h` pair as `[string, int]`; `call41862`
uses `.fetch(0)` after `flat_map` so the retained hash is non-nullable.
`call41884`–`call41887` and `call54673`–`call54677` use `.new` instead of `.new()`
inside interpolation. Correct interpolation spans now let the surface rules
recognize these constructors; the rewrites keep their string-conversion tests.

The conformance corpus has 86 changed observations for invalid `require` calls,
alias conflicts, declared data called as a function, and module-resolution
reasons. One CLI observation adds the invalid string-selector diagnostic.
All 216 LSP sessions retain their reply indexes; 615 shared replies change:
613 syntax diagnostics retain `V0001`, and two completion documents describe
`flat_map` accepting scalar or array block results. Compatibility and parse
observations are unchanged. Only affected cases were recorded; accounting
counters were kept.

## Checker differential fixes

The [differential tests](../../docs/checker-diff.md) found programs the checker accepted although the runtime, with the checks it leaves out, could give a value of another type. Their fixes reject such programs, and some corpus programs with them. A program whose purpose does not depend on the construct now rejected was rewritten, keeping its observation; one that tests the construct itself became a static rejection, its golden the compile error. Only the affected cases were recorded.

Rewritten sources, with unchanged observations:

- Records whose keys a program removes or replaces (V0123) are declared as dictionaries, or with the removed fields optional: language `member_hash_delete`, `member_hash_replace`, `rendering_inspect_composites_3`, the eight `mutable_block_hash_{delete_if,keep_if}_*` and six `mutable_block_hash_filter_*` cases; compatibility `mutable_block_hash_filter_changes_noop`; and the replay programs of `call1362`, `call1682`, `call1874`, `call2018`, `call33281`, `call41645`, `call41857`, `call45778`, `call4886`, `call52168`, `call52170` and `call54594`, which 98 cases run.
- `deep_transform_keys` renames keys, so its result is a dictionary: the result types of 30 language `collection_blocks_deep_*` cases, compatibility `collection_blocks_deep_mutation_3_False`, and the replay programs of `call41657` and `call7200`, which 20 cases run.
- A `break` forwarded through a `yield` inside a block of the callee has the callee's result type: `block_forwarded_break_boundary` and `iteration_break_forward_yield` declare `any` results.
- An empty literal's element type no longer accepts every value: `iteration_empty_fetch` and the four `mutable_block_delete_*` cases declare what their `fetch` or `delete` can give, and `compile1306`'s `delete` block gives an int.
- The parts of an array destructured into an element or field may be missing: the ten replay programs `call53723` to `call53737` declare their array as a tuple, and `call40515`'s `bump` returns one.
- A loop that ends a function gives the value its body had last, or `nil` when it never ran: `call54843` and `call55016` admit `nil` in their result.
- An instance has `inspect` only when its class defines it: the classes of `call49100` and `call49148`, whose `break` makes `new` give another value that they inspect, define it.

The typed locals of the memory threshold programs `call1682`, `call1874` and `call2018` build their record with less memory, so 20 of their quota cases now exceed the quota at a later line; `golden.py` reports them among the quota outcomes that follow accounting drift.

New static rejections:

- `lifecycle_chained_dup_bare` moves to the rejections (V0415): the runtime updates the field `dup` of `h.dup.clear`, where the checker typed a copy of `h`.
- `module_surface_39` and `module_binding_12` move to the rejections (V0203): a compound assignment to a module constant needs a setter, as a plain one does.
- Rejections that failed when called now fail to compile: `module_surface_13` and `class_surface_24` (V0203, `inspect` and `to_s` of a module and an instance that do not define them), and `module_setters_19`, `module_setters_27` and `module_setters_35` (V0208, a compound assignment calls the setter, which is not visible there).
- Replay: `call54753` to `call54759`, `compile628`, `compile634` and `compile648` (V0205, `initialize` reads a property, or lets `self` escape to code that may, before assigning it), `compile1029` (V0101, a symbol assigned to an enum parameter stays a symbol), and `compile459` and `compile1356` (V0123).

`control_called_function_own_loop` and `destructure_groups_each_bind_a_level` move from the rejections to the language corpus: a `for` loop over a literal with elements always runs its body, and a nested array literal destructured by a nested pattern is a tuple, so both now compile, and the differential tests confirm their values.

Changed first errors: 30 `class_accessors_*` rejections report the setter whose type differs from its variable's at the declaration, `sum_initial` reports `[].sum(nil)`, and the replay expectations of `call2528`, `call3017`, `call41693`, `call41961`, `call54722`, `call54723`, `call54725`, `compile408`, `compile533` and `compile884` name the earlier error the checker now finds. Seven rejection messages say `array<never>` instead of `array<unknown>` for the result of a call whose block always breaks. Two LSP completion replies, which 197 sessions give, describe `array<T: int>.sum` as returning `int`.

## Required captures and foreign-name advice

The 2026-09-27 language changes add `match_data.fetch` and V0201 advice for
familiar foreign names. Re-recorded `lsp.replies.jsonl.gz`: exactly three shared
completion replies append `match_data.fetch(group: number | string) -> string`
to the documentation for `fetch`. These replies occur 11,125 times across 197
selected sessions. Every other reply field is unchanged. `lsp.jsonl.gz` keeps
all 216 sessions and their reply indexes byte-for-byte; no engine, parser or CLI
observation changed. No counters were re-recorded, so this adds no Counter log
entry. The reply audit is in `.cache/language-1/lsp-audit.json` on the main
checkout's external volume.

## Typed JSON exception class (2026-09-27)

`JSON.parse_as` type mismatches now raise `TypeError`; malformed JSON retains
`RuntimeError`. After rebasing onto `32ae7e77`, re-recorded only these changes:

- `rejections.jsonl.gz`: 510 valid JSON values that fail their requested type
  change only the script exception class from `RuntimeError` to `TypeError`.
- `replay.jsonl.gz`: the same class-only change in 11 typed JSON calls.
- `../language.json`: two rescued JSON mismatch observations return
  `TypeError` in their class field; their messages are unchanged.
- `language.counters.jsonl.gz`: those two rescued values retain the shorter
  class name, reducing peak and retained bytes by three (see the Counter log).
- `lsp.replies.jsonl.gz`: took upstream's version and re-recorded the required
  capture completion change described above. The audit again found exactly
  three fetch replies, with no other reply changes; `lsp.jsonl.gz` is unchanged.

Every error message and location is unchanged. Syntax failures and all other
observations are preserved. Exact case lists and before/after observations are
under `.cache/language-1/followup/` on the main checkout's external volume.

Rebased onto checker integration `f1c777b8`, taking all upstream golden files
first. Re-recorded the same 510 class-only observations in `rejections.jsonl.gz`,
11 in `replay.jsonl.gz`, two reductions in `language.counters.jsonl.gz`, and
three fetch completion replies in `lsp.replies.jsonl.gz` (11,125 occurrences
in 197 sessions). The two `../language.json` class expectations remain the only
fixture changes. Upstream's checker observations, `sum` completion text and
all other counters are preserved; `lsp.jsonl.gz` is unchanged. The fresh audit
is in `.cache/language-1/followup/rebased-f1c777b8/`.

## Checker coverage fixes

The [differential tests](../../docs/checker-diff.md), extended to hosts, nested requires, class variables, operator methods, `retry` and larger programs, found more programs the checker accepted although the runtime refuses them or gives a value of another type, and syntax the parser read another way. Only the affected cases were recorded.

- A spaced colon after a keyword such as `rescue`, `then` or `in` starts a symbol. The syntax error `rescue_label_after_a_call_result_needs_a_fallback` gives way to the language cases `rescue_symbol_fallback_after_a_call` and `rescue_symbol_fallback_after_a_parenthesized_call`; `call53323`'s `missing rescue :sym` is a rescue modifier, so its V0201 names a missing local rather than a function; and the `parse` mutation `for value in :1..limit` parses.
- An index abutting the end of a multi-line expression indexes it: the syntax error `parity_multiline_array_index_in_hash` moves to the language corpus, and the `parse` mutation `inspect_array: }[1, "x", nil]` indexes the hash its stray `}` closes, failing at the next `}` instead.
- Assigning a global the host declares writes the global, in every form, so its value keeps the declared type (V0101, V0102). `call13733` now first fails where it writes `rows`, and the `host_globals/overwrite` fixture writes a value of the global's type, keeping its observation.
- A `break` out of a host method's block becomes its result, which the runtime validates against the signature: the four `host_signatures/bad_break` compatibility cases are static rejections (V0101).
- A class declared in a class or function body is never bound: `class_syntax_body_17`, `class_initial_0` and `class_initial_1` fail to compile (V0001) instead of when run or at the class's first use.
- A parameter list that repeats a name, among a function's, a method's or a block's parameters or the names a block parameter destructures, is a syntax error (V0209). The runtime bound the later parameter, which the checker had typed as the earlier one. `call_duplicate_params`, `call_duplicate_default_params` and `call_duplicate_keyword_params` move from the language corpus to the rejections, losing their counters, and `block_duplicate_params` now fails first at its `|x,x|` (V0209, 25:13) rather than at 21:15 (V0308). The one replay program that repeated a name was renamed first, keeping its observations, as the counter log records.
- A diagnostic names at most 20 items of a list, such as an enum's members or the fields a hash lacks, counting the rest, and spells out at most 16 KiB of a type, ending it with `...`. A shape whose fields are shapes, through aliases, repeated its innermost fields at every level, so a mismatch in a 634-byte source spelled out 170 MB. The messages of the 16 replay compile cases of `TestShapeWriteBudgetNeverAddsDiagnostics`, `compile135`, `compile136` and `compile149` to `compile162`, spelled out a shape of about 6,000 fields in about 71 KB and now end after 16 KiB; nothing else changed.

## Counter log

- Add the `Base64` namespace (VIBE-338). The checker keeps a copy of each
  builtin namespace name while checking required files. Against `63d4b3b9`,
  peak memory rises by six bytes in 20 conformance and four compatibility
  cases. Only those deltas are recorded. All 233,906 engine and parser cases
  keep their stable outcomes, steps, retained bytes and prior counter offsets.
- Store 15–22 byte strings and symbols in one allocation (VIBE-325).
  Against `8533ce55`, 20,500 stable cases use fewer peak bytes and 9,935
  retain fewer bytes. The first vector growth after a compact append raises
  four peaks by 8 or 384 bytes. Applied the 23,193 measured counter deltas
  only (87 conformance, 22,669 language, 437 replay), preserving existing
  offsets. All steps, stable observations and quota outcomes are unchanged.

- Reserve one output slot per input for `map` and `map_with_index` (VIBE-326).
  Against `16bf9c8b`, 4,133 cases retain fewer bytes and none retain more.
  Peaks fall in 4,288 cases and rise by 16 to 64 bytes in 79 because the
  reservation now overlaps the first block call. Applied only the 4,430
  measured deltas (47 conformance, 4,138 language, one compatibility and
  244 replay). Steps, observations and existing counter offsets are unchanged.
- Cache heap string rune counts and skip known ASCII prefixes (VIBE-293).
  Against `4ffe80f0`, 421 cases charge fewer steps; 205 charge one to
  three more to locate the end of a bounded non-ASCII reverse search.
  Applied only the 626 step deltas (34 conformance, 475 language, 117
  replay). No peak or retained byte counters, observations or pre-existing
  offsets were changed.
- Skip object mapping, marking, export checks and snapshot walks when the
  container summary proves the work unnecessary. Against `4746ff56`, 365
  stable cases charge fewer steps and 211 use fewer peak bytes. Neither
  counter increases and retained bytes are unchanged. Applied the 369
  measured deltas only (195 conformance, 136 language, 14 compatibility,
  24 replay), preserving existing offsets and observations. Replay cases
  `call222` and `call225` reach the same 40,000-step limit later in the script.
- Mutate uniquely-owned arrays in place in `Array#fill` and `Array#insert`
  (delegating end-inserts to `push_capacity` and reusing front slack on
  prepend) and add a `head: usize` offset to `Heap<Value>` (`size_of` 64 → 72
  bytes, header reservation 80 → 88 bytes on 64-bit targets) for amortized
  O(1) `Array#shift`. Compared with `92813e09`, updated 88,881 stable counter
  records (`717` conformance, `80,043` language, `68` compatibility, `8,053`
  replay): 342 cases charge fewer steps (`126` conformance, `28` language,
  `28` compatibility, `160` replay), zero cases charge more steps, and the
  remaining 88,539 reflect only the +8-byte array header reservation. Applied
  only these measured deltas, preserving all observations, varying cases, and
  pre-existing offsets; among tight-quota `replay` cases, one former memory
  error now succeeds, three former successes hit the memory limit, and three
  memory errors move to another point.
- Reuse the left buffer in place for compound `+=` on index, member, instance,
  namespace, global, and required-file targets, for `String#concat`, and for
  leading self-interpolation (`s = "#{s}..."`). Paired against `dbd42de4`,
  427 stable cases charge fewer steps (31 compatibility, 134 conformance, 220
  language, 42 replay). Peak bytes drop in six cases and rise by 112 bytes in
  replay case `call14476`, with retained bytes unchanged. Applied only those
  427 measured deltas; `call14478` keeps its original record while tripping the
  65,536-byte memory quota on the same source line (`5:12` instead of `5:22`).
- Reuse compiled search plans, skip impossible ASCII starts and build scan
  and substitution results in one pass when quotas allow. Against `45e15a89`,
  17,104 cases take fewer steps and 3,928 take more. Peak bytes fall in
  6,164 cases and rise in 6,314. Retained bytes fall in 18 and rise in eight.
  Applied the measured deltas to eight conformance, 18,192 language, four
  compatibility and 3,346 replay counters. Stable results agree and 24 replay
  calls now fit their step quotas. Kept all recorded observations.
- Collect regex alternatives before indexing distinct branches and merging
  character classes. Compared with `fc9f0a33`, 302 cases use fewer steps and
  283 use up to 32 more for short lists. A smaller group record lowers peak
  bytes in 10,566 cases. Temporary branch storage raises five peaks by at
  most 48 bytes. Re-recorded 10,351 language, 712 replay and one compatibility
  counter. Stable results, quota outcomes and retained bytes are unchanged.
- Load named timezones once per process outside any call's quotas, as the
  local zone is, and share the parsed data. Compared with `09af899d`, 299
  language and 9 replay cases that name a zone charge about 620 fewer steps
  (one zone load) and peak 32 bytes lower. Applied those deltas only.
  Results, quota outcomes and retained bytes are unchanged.
- Clamp container growth halfway to remaining memory headroom, shrink arrays
  and hashes only below one quarter of capacity, and track `at_max` depth
  counts in `keep_array_range`. Compared with `fc9f0a33`, 78 stable cases
  charge fewer steps (three conformance, two language, 73 replay, with 72
  replay cases also lowering peak bytes) and one replay case (`call40495`)
  takes one extra step and 64 peak bytes while keeping retained bytes
  unchanged. Applied only these 79 measured deltas; stable results, retained
  bytes and quota outcomes are unchanged.
- Repair the index after a single hash deletion and skip redundant scans
  for the deepest remaining value. Four language and 27 replay cases use
  fewer steps than `1dfca42f`. The paired comparison found no changes to
  stable results, memory counters or quota outcomes.
- Share the scan of the match prefix and compute offsets directly within
  an ASCII span. Compared with `1dfca42f`, replay case `call1227` uses
  1,024 fewer steps. Its result, peak and retained bytes are unchanged.
- Reuse uniquely owned nested containers and avoid looking up a present
  hash element twice during address selection. Paired with `59185d86`,
  88 stable cases charge fewer steps. Applied those deltas only. Stable
  results, quota outcomes, peak and retained bytes are unchanged.
- Track spare capacity where arrays grow, including ordinary pushes and
  loops with a non-array final expression. Compared with `1aa89b00`, 880
  stable cases retain fewer bytes. Four also have a higher cleanup peak.
  Applied only these measured deltas. Steps, stable results and quota
  outcomes are unchanged.
- Fuse addition and assignment for locals with proven annotations. Compared
  with `1098941d`, 122 calls charge fewer steps for instructions and copies.
  The revised growth policy lowers peak bytes in 65 cases and raises them
  in eight. Trimming reused arrays on escape lowers retained bytes in seven.
  Applied the 127 stable counter deltas. No results or quota outcomes changed.
- Discard unobserved loop body values and grow unique arrays geometrically.
  Paired against `423c50f7`, 57 calls charge fewer steps for copies and 17
  retain fewer bytes. Peak bytes fall for 31 calls and rise for five because
  the capacity reserved at each append changed. Applied only the 61 measured
  counter deltas, preserving pre-existing offsets. Stable results and quota
  outcomes are unchanged.
- Compact array and hash headers (2026-12-03, `VIBE-216`). With Arc counters,
  the 64-bit array header falls from 104 to 80 bytes and the hash from 120 to
  88 bytes. Each container holds one charge for its header and backing storage.
  Deep key transforms and namespace tables start with four slots to keep their
  initial allocations small as their inline hashes shrink. Across 233,906
  paired engine and parser cases against `9cc23027`, 135,000 calls have lower
  peaks and 84,981 retain fewer bytes. Every call that succeeds in both builds
  keeps its step count. Of the memory-limited replay cases, 219 now succeed and
  75 hit their quota at a different point. Measured deltas update the existing
  counters while preserving the observation files, four pre-existing variable
  replay records, and platform or checkout-path offsets.
  [Paired counter audit](../../benchmarks/results/container-headers/counter-audit.jsonl.gz)
- With `VIBE-218`, a call keeps one imported regex value per evaluated literal
  and reuses its single-search buffers.
  Matches without group captures keep the two span offsets inline. The memory
  quota can reclaim idle search and capture buffers and imported literals.
  Each search takes a buffer of the size it would otherwise allocate at that
  point, leaving unused buffers available for reclamation. In
  233,902 paired engine and parser cases against `74bb1cdf`, the same
  observations and quota outcomes hold across the stable cases. Portable and
  SIMD counters agree for 148,384 stable successful cases. Applied only peak-byte deltas to 6
  conformance, 15,685 language, 4 compatibility and 2,335 replay cases. Peak
  bytes fall in 5,445 cases and rise in 12,585 because cached values and buffers
  can overlap later work. A separate sweep at the original tracked peaks kept
  all 11,518 previously passing probes successful. All five benchmark targets
  complete at their baseline's minimum memory quota. `regex_loop/metered`
  peaks at 5,899 instead of 6,251 bytes, and `regex_record_fields/metered`
  peaks at 43,979 instead of 42,020 bytes.

- Shared address hop and selector stacks (2026-12-02, `VIBE-217`): pending
  write addresses keep their `path` hops and `selectors` on shared stacks in
  `Storage::addresses` instead of per-`Address` `Buffer`s, shrinking `Address`
  from 160 to 80 bytes and reusing the selector and hop buffers across indexed
  writes. Retaining the shared selector buffer (16 B on single-key writes) and
  hop buffer (256 B on nested writes) until call exit adds +16 B or +256 B to
  later peaks in 459 cases, while exact selector growth on member targets
  (-112 B) and sharing hops across nested addresses (-256 B) lower peaks in 44
  cases. A paired same-checkout sweep of 197,937 cases against `22f564d0`
  isolates 503 peak-byte changes with zero step, retained-byte, observation or
  quota-outcome changes (aside from the four clock-dependent replay cases), and
  SIMD and portable accounting match on all 148,384 stable cases. Recorded only
  32 conformance, 178 language, 11 compatibility and 282 replay cases via
  `--cases`; every unselected counter and all observations are preserved.
- Copy-on-write in-place string append and interpolation scratch reuse (2026-12-02):
  uniquely-owned, unshared, budget-owned `Bytes::Owned` operands append in place
  with amortized doubling (clamped to remaining memory headroom) and shrink back
  to exact capacity on call completion and before host callbacks; inline
  concatenations (≤14 bytes) assemble without a temporary heap buffer; top-level
  interpolations reuse a call-scoped scratch buffer capped at 128 bytes when idle
  (copying short over-provisioned heap results into exact buffers) and run
  through `Extended` with direct `text::append` fast paths for scalars; unused
  loops drop dead string `LoopState.last` aliases and isolated own-local `+`
  chains fuse inner `AddStore` operations. Across 233,902 paired engine/parser
  cases against `a50cff9a`, SIMD and portable counters match on all 148,384
  stable successful cases with zero non-quota observation changes, zero step
  increases, zero retained-memory increases, and zero newly failing quota cases
  (seven memory-limited replay calls now succeed). Re-recorded only affected
  counters via `--cases` (36 conformance, 5,354 language, 3 compatibility, 227
  replay): 590 step counts drop, 80 retained counts drop, 5,494 peak counts
  drop, and 86 peak counts rise transiently from amortized 2× slack. All
  observation files are preserved unchanged. `loop_string_build/metered` drops
  from 38,087 to 15,647 steps and 12,567 to 12,196 peak bytes (retained 2,964
  unchanged); `string_concat/metered` from 12,691 to 8,554 steps and 3,718 to
  3,144 peak bytes; `string_build/metered` from 15,100 to 14,600 steps and
  19,968 to 19,658 peak bytes; `99_bottles_of_beer.vibe` from 35,889 to 16,489
  steps and 38,450 to 28,380 peak bytes (retained 11,996 unchanged).
- Root capability and global bindings now live in a flat `Hash` on `Storage`
  instead of allocating an `objects::Heap` environment instance, `CallContext`
  no longer allocates a separate `capability_names` buffer, and pure,
  export-safe `Capability::from_value` grants matching their `Engine::declare_capability`
  template defer import until first access. Across 197,937 paired engine cases
  against `a50cff9a`, 629 stable cases (550 `conformance`, 30 `compatibility`,
  49 `replay`) drop in steps, 527 also drop in tracked peak bytes (by ~1.7–2.1 KiB
  per call that binds capabilities or globals), and none rise in steps, peak or
  retained bytes; all observations and quota outcomes stay unchanged aside from
  the four pre-existing clock- and UUID-dependent replay cases. Only those 629
  counter deltas were applied.
- Distinct-key hash literals (2026-12-02): hash literals whose compile-time
  keys are all distinct and below `INDEX_THRESHOLD` (`16`) now emit
  `Extended::Hash(n, true)` and run through an outlined helper from
  `simple::run`, skipping the `O(K²)` duplicate-key scans while keeping the
  per-entry charge, depth checks and exact buffer/header reservations. Shared
  heap keys also short-circuit byte comparisons on pointer equality while
  preserving `work_bytes` accounting. Across 233,902 paired engine and parser
  cases against `7692ddbc`, 1,738 successful calls take fewer steps (1,735
  recorded counters updated: 199 conformance, 659 language, 5 compatibility and
  872 replay, excluding three clock-dependent varying replays). Zero cases
  increase steps or change peak or retained bytes. Seven step-limited replay
  calls reach their step quota at a different point, and four existing
  clock- and UUID-dependent observations vary. `record_build` falls from 58,043
  to 54,043 steps, `records_retained` from 19,996 to 18,460, `record_update`
  from 43,050 to 43,048, and `glue_orders` from 27,802 to 27,418. Only these
  step deltas were applied to existing records, preserving all observations and
  pre-existing path/platform offsets. See the
  [paired audit](../../benchmarks/results/distinct-hash-literals/counter-audit.json.gz).
- Strings and symbols up to 14 bytes now fit in the Value slot. Across
  233,902 paired engine and parser cases, 113,840 successful calls use a lower
  tracked peak and 58,382 retain fewer bytes. Every call that succeeded in both
  builds keeps its step count. Of the memory-limited replays, 17,680 now
  succeed and 1,653 still reach the limit at a different point. Four existing
  clock- and UUID-dependent observations vary. The
  [paired audit](../../benchmarks/results/inline-strings/counter-audit.json.gz)
  records every counter and quota delta against `20247675`.
- Cheap eager match data (2026-11-06): fixed field keys and empty values are
  immutable process constants, and captures are built without a temporary
  whole-match vector. Dynamic fields, offsets, buffers and hash headers remain
  charged; imports charge the destination normally. A paired same-checkout
  sweep of 197,937 cases isolates 749 reductions in both steps and peak bytes,
  with retained bytes also falling in 29 cases. Recorded only three conformance,
  661 language, two compatibility and 83 replay cases, twice; every unselected
  counter and all observations are preserved. No quota outcome changed; four
  clock-dependent replay results differ between runs. The exact log workload
  falls from 41,165 to 40,349 steps and 79,212 to 77,967 peak bytes, retaining
  the same 55,768 bytes. See the [paired audit](../../benchmarks/results/eager-match-data/counters.jsonl)
  and [measurements](../../benchmarks/eager-match-data.md).
- Text-anchored regex search (2026-11-05): when every non-consuming path
  reaches `BeginText`, search only starts threads at position zero and stops
  when those threads finish. Removed positions no longer charge work; the
  additional prefix proof charges each instruction it visits beyond the
  existing literal-prefix check and accounts for its temporary branch stack.
  Targeted `--cases` recordings change four conformance, 7,259 language, two
  compatibility and 1,761 replay counters: 1,259 step counts fall, 7,766 rise,
  and 397 peak-byte counts rise. Retained bytes and all observations stay
  unchanged. Both `regex_loop` modes fall from 12,057 to 9,241 steps, and both
  `regex_record_fields` modes from 41,915 to 35,167. A paired same-checkout
  audit of 197,917 cases isolates these changes from existing quota drift
  and four clock-dependent replay observations.
- Exact concatenation storage (2026-10-15): `string + string` reserves the
  full result length before copying either side, instead of growing an empty
  buffer through a second reservation that copies the left side again, so a
  concatenation's peak and retained bytes track its result exactly rather
  than doubling through the old capacity rule. Peaks fall where concatenation
  built a call's largest allocation: the `unicode_boundary_*` conformance
  cases drop from about 22,200 to 18,100 peak bytes, and 263 `language` and
  304 `replay` counters move with them, mostly downward, with steps
  unchanged except where a case fell past a quota boundary. Only those
  cases were re-recorded from live measurements; the checkout-dependent
  `required_files`, `policies` and `same_name_call_*` counters stay as
  recorded. Every observation is unchanged.
- Deepest-element tracking (2026-10-15): arrays and hashes now record how many
  elements sit at their nesting maximum, so overwriting a deepest element with
  a shallower value only walks for a new maximum when the last deepest element
  leaves, instead of rescanning every element on each such write, which made a
  loop that clears deep values quadratic in the container size (#1333). The
  recorded count also keeps the new maximum exact when the replacement itself
  is deep. Overwriting 1,200 depth-4 array elements with scalars drops from
  1,492,839 to 54,039 steps and the hash equivalent from 1,529,256 to 90,456.
  Every container gains an eight-byte field, so peak and retained bytes rise
  by eight per live array and hash in about 99,600 language, 16,900 replay,
  900 conformance and 30 compatibility cases, and steps fall where the skipped
  walks were charged. Compiler scratch also shrinks where the field replaces
  a walk's stack usage: 2,361 language and 293 replay cases peak up to 480
  bytes lower with unchanged steps, and 28 conformance file-loading cases
  take 27 fewer steps where the skipped walk was charged to the call. Only
  those cases were re-recorded, from live counters
  measured against the merged deletion change's records; the checkout-dependent
  `required_files`, `policies` and `same_name_call_*` counters stay as
  recorded. The 6,248 replay observations whose quota outcomes follow the
  moved accounting are re-recorded with them, all error-or-success flips
  near their memory boundaries; an audit of the unmodified parent build
  on exactly those cases finds every one of its recorded failures already
  succeeding, so the baseline now matches what the code does on both
  sides of the branch point. No value or stream changes. Two new
  conformance benchmark cases (`array_depth_overwrite`,
  `hash_depth_overwrite`, both metering modes) pin the workloads.
- Batched hash key removal (2026-10-13): `hash.delete_if`, `hash.keep_if` and
  their mutation now resolve the deleted keys once and mark them in a byte
  table that is allocated through the fallible buffer path, reserved against
  the memory quota, marked and discarded in bounded groups with cancellation
  checkpoints, and released with the drained key and position buffers before
  the shrink and index rebuild, then compact, shrink, recompute depth and
  rebuild the bucket index in a single linear pass, instead of shifting the
  entry buffer and rebuilding the whole index after each key, which made a
  bulk deletion quadratic in the hash size. Removing half of a 1,024-entry
  hash drops from 1,742,235 to 38,157 steps; the language corpus's tiny
  3-entry `delete_if` cases gain a few steps for the marks, the bounded
  discard and the tracked buffers that batch them, and eight replay cases
  drift by a few steps in either direction. Re-recorded fifteen `language`
  and eight `replay` counters, plus six new `conformance` benchmark cases
  (`hash_delete_if_half`, `hash_delete_if_all`, `hash_keep_if_thirds`, both
  metering modes). Every observation is unchanged.
- Scoped assignment and cleanup tracking (2026-10-02): the assignment index
  distinguishes captured writes from shadowed block parameters and rescue
  bindings, and cleanup follows writes on live paths. Re-recorded 1–10 extra
  steps in 28 conformance and eight compatibility cases. Eight host-block cases
  also peak 136 or 304 bytes higher for the new flow facts. Paired runs preserve
  all 127,504 successful cases' other stable counters and observations. Only
  these deltas were applied, preserving existing path drift; retained bytes
  are unchanged.
- Callable-name scan accounting (2026-09-29): validation now checks cancellation
  and charges one step per started 64 key bytes before UTF-8 and spelling scans,
  through execution or compilation work as appropriate. This intentionally adds
  1–17 steps to 540 conformance and 40 compatibility cases, including ordinary
  short names. For example, `glue_orders_cap/metered` changes from 31,272 to
  31,279 steps. Peak and retained bytes do not change. The paired 197,906-case
  audit finds no stable observation changes or other counter changes. Only these
  step deltas were applied to existing records, preserving unrelated path and
  quota drift; evidence is under `.cache/name-suffix/name-work/`.

Each re-recording of the counters, and why. Observations stay as recorded, including the `replay` outcomes that follow accounting drift into or out of a quota error. Cases that load required files charge work for the paths of their scratch files, so about 150 `conformance` and `compatibility` cases drift by a few steps and bytes in a checkout at another path; these counters were recorded in a checkout at `/private/tmp/vibescript-typed-vm`.

- Typed JSON mismatches now expose `TypeError` (nine bytes) instead of
  `RuntimeError` (twelve). Re-recorded only `type_diagnostics_context_json`
  (peak 4,548 → 4,545; retained 396 → 393) and
  `type_diagnostics_context_json_scalar` (peak 4,486 → 4,483; retained 376 → 373)
  in `language.counters.jsonl.gz`. Their step counts remain 180 and 164.

- Re-recorded all engine corpora on macOS arm64 at the start of the typed VM work, so that later changes show only their own drift. The static-language migration had rewritten the sources without re-recording their counters. 322 `replay` cases keep their recorded quota outcomes.
- Removed the runtime checks the checker proves: parameters of calls from script code, results of functions other than instance methods, typed locals, `yield` arguments and block results, when the type has no named part and every hash key type admits strings. Steps drop by the checks' work in about 106,000 language, 13,000 replay and 1,000 conformance cases, and peak bytes drop by a few words where a call no longer builds its argument binding. 53 more `replay` cases change quota outcome with the lower counts.
- Kept block arguments on the operand stack instead of in a per-frame list, which made each frame 32 bytes smaller. Peak bytes drop in every case that runs code; steps are unchanged.
- Bound builtin members to receivers whose static base type is known ([`src/members/direct.rs`](../../src/members/direct.rs)): such a call no longer builds an argument list or prepares a non-hash receiver. Steps drop by one or two instructions per call in about 1,050 cases, and peak bytes drop where the argument list was the largest allocation.
- Shared string and symbol literals within a call ([`Op::Shared`](../../src/bytecode.rs)): each distinct literal is imported once per call and every record key or string built from it shares that copy. Peak bytes drop sharply where literals repeat, such as records built in a loop, and rise by 16 bytes per distinct literal the call evaluates, plus any literal kept until the call returns; steps are unchanged.
- Method calls on instances and namespaces pass their arguments from the operand stack to a callee that binds them directly, instead of copying them into a list. Steps drop by the list's copy in about 280 cases.
- Reserved four frames on a call's first frame rather than eight. Peak bytes drop by 1,248 in almost every case, and rise in about 80 whose frames outgrow four while the old and new capacities are both charged.
- Started every buffer of elements over 128 bytes at four rather than eight: pending argument lists, loop and iteration states, addresses and handlers. Peak bytes drop in about 84,000 cases by a median of 1,440 and rise in none; steps are unchanged.
- Checked a host entry call's arguments without building an argument binding, for a function whose parameters are required positional ones. Steps drop by the binding's and prologue's work in almost every case. With the lower peak bytes of the changes above, 4,993 `replay` cases under Go's tight memory quotas now finish, or fail at another point, and keep their recorded outcomes.
- Copied an instance or class variable's name into a key only when the variable is new, not on every write. Steps drop by the copy's work in about 400 cases.
- Called script functions with a block and plain arguments from the operand stack (`Op::CallBlock`), without an argument list or its instructions. Steps drop by those instructions in about 190 cases.
- Rebased JSON SIMD onto `6bad12f`, retaining upstream counters and observations. Existing JSON key sharing and string-decoding optimizations reduce peak bytes in eight mixed-depth JSON cases and both `json_transform` modes; only those ten conformance counters were re-recorded on macOS arm64. Steps and retained bytes are unchanged. Paired upstream/rebased runs from the same checkout exclude path-dependent drift; all other counters and every observation remain byte-for-byte upstream. See the [counter audit](../../benchmarks/results/json-simd-rebase/counter-changes.json). This pass adds no accounting changes and leaves `records::Fields` for the next task.
- Skipped the scan for host methods and exported functions wherever the checker proves the value plain: indexes, member and function calls, arguments, block parameters, `for` elements, iteration and returns, when their static type holds no `any`, capability or module. Only calls with a capability or required module scan at all, so steps drop in about 500 `conformance` and `compatibility` cases; the `language` and `replay` corpora bind none.
- Shared the keys of the records a host passes in: one import copies each distinct short key of its small hashes once, and the other records reuse it. Peak and retained bytes drop in the few cases whose inputs hold several records; steps are unchanged.
- Skipped the runtime check of an instance variable write whose type the checker proves, deciding at compile time from the class's declarations, as the runtime would find them, instead of scanning the class's methods on every write. Steps drop in about 570 cases that write instance variables.
- Called an instance method directly when the checker proves the receiver is an instance of one class the program declares (`Op::MethodOf`), instead of looking the method up by name. Steps drop by the lookup's comparisons in about 670 cases that call methods.
- Moved each frame's loops, pending argument lists and parameter binding into stacks shared by the call, which made each frame 104 bytes smaller and removed their allocations per frame. Peak bytes drop by 416 in most cases and rise by up to 704 in 46 whose pending argument lists nest more than four deep across frames; steps are unchanged. 1,709 more `replay` cases change quota outcome with the lower peak bytes.
- Kept each frame's stack indexes, function and enclosing frames in 32 bits, which made each frame 72 bytes smaller. Peak bytes drop by 288 or more in every case that runs code; steps are unchanged. 649 more `replay` cases change quota outcome with the lower peak bytes.
- Skipped the result check of instance methods of classes the checker proves assign every property before a method can read it ([`src/typing/construction.rs`](../../src/typing/construction.rs)). Steps drop by the check's work in about 1,500 cases that call methods; peak bytes and observations are unchanged.
- Boxed active iteration drivers instead of reserving four copies of the largest state, and compacted the common driver's range and aggregation fields. The first collection iteration reserves 608 rather than 2,176 bytes; `array_each` peaks at 18,440 rather than 20,008 bytes, and `nested_blocks` at 4,536 rather than 5,624. Steps and retained bytes are unchanged.
- Compiled declared instance variables, accessors and instance parameters to fixed field slots. Slot links preserve first-write order and absent fields through import and traversal; internal environments keep named fields. `method_calls` falls from 19,068 to 15,059 steps and from 5,023 to 4,690 peak bytes.
- Fused literal string indexing of plain hashes, borrowing the compiled key instead of importing and pushing it. `record_fields` falls from 21,149 to 20,381 steps; `glue_orders` falls from 29,338 to 27,802 steps. Together with iteration storage, glue peak bytes fall from 232,416 to 229,848 (with a capability: 237,242 to 234,674); retained bytes stay 4,192. Paired runs of the baseline and new harness from this checkout found no counter increases. Re-recorded only affected counters: 125 conformance, 9,761 language, 22 compatibility and 9,334 replay cases, including newly completed calls; selected clock-dependent cases retain their prior counters. All observations remain unchanged, including the recorded outcomes of 1,664 replay cases that move under their step or memory quotas.
- Reused compact array and numeric iteration drivers in a two-slot arena, charged for its full 320-byte allocation on 64-bit targets until its last active driver finishes or unwinds. Deeper drivers retain separate compact boxes. The first common iteration previously reserved 608 bytes; `array_each` peaks at 18,152 instead of 18,440 bytes, `nested_blocks` at 3,768 instead of 4,536, and `glue_orders` at 229,720 instead of 229,848. Direct binding of plain block arguments also removes temporary operands. Comparison/branch and block-prologue fusion retain each original instruction's charge and checkpoint position: steps and retained bytes are unchanged. Paired runs from the same checkout found no counter increases; the clock-dependent cases keep their prior counters. Re-recorded only affected counters: 83 conformance, 3,775 language, 6 compatibility and 767 replay cases, including eight newly completed calls. Every existing observation remains unchanged, including the recorded outcomes of replay calls affected by lower memory use. Added 30 independently checked loop benchmark observations.
- Rebased JSON record sharing onto `3161370a`, taking upstream's counter files first. Exact record capacities, bounded inline field tables and repeated scalar-string sharing in large indexed documents reduce peak bytes by 78,304 in both modes of `glue_orders` and `glue_orders_cap`; record capacity also reduces replay `call536` and `call538` by 192 bytes. Only these six counters were re-recorded. Every step count, retained byte count and stable observation is unchanged in paired runs from the same checkout. Small documents use ordinary hashes and direct accounting, and field-table metadata adds no tracked heap allocation. See the [counter audit](../../benchmarks/json-records.md#counter-audit-and-verification).
- Extended exact JSON record capacities to documents from 2 KiB while keeping accounting reservations at 8 KiB. Both modes of `json_transform` and `json_transform_cap` now peak 8,192 bytes lower because their four-field rows reserve four pairs instead of eight. Only these four additional conformance counters were re-recorded. Paired runs retain every step count, retained-byte count and stable observation; the bounded field tables add no tracked heap allocation.
- Rebased JSON records and accounting onto `a23d4ece`, retaining upstream counter files before re-recording the same ten intentional peak reductions: 78,304 bytes in both modes of `glue_orders` and `glue_orders_cap`, 8,192 bytes in both modes of `json_transform` and `json_transform_cap`, and 192 bytes in replay `call536` and `call538`. Exact record capacities and shared strings account for these savings. Wide field tables now use bounded stack storage and add no tracked heap allocation; discarded records release their unused cached names. Paired runs from the same checkout preserve all steps, retained bytes and 233,817 stable engine/parser observations, excluding four existing clock-dependent cases. See the [counter audit](../../benchmarks/json-records.md#counter-audit-and-verification). The subsequent rebases onto `7d309479` and `2d42a247` add benchmark tooling, footprint examples, reports and one integration test; upstream library runtime source and counter files are identical, so these ten audited reductions remain unchanged.
- Rebased JSON records onto perf-batch `f363ac01`, preserving the VM round 4 counter files and Counter log before recording only the same ten JSON peak reductions. `glue_orders` now peaks at 151,416 rather than 229,720 bytes, and its capability variant at 156,242 rather than 234,546; both modes retain the 78,304-byte saving. Both transform modes save 8,192 bytes and replay `call536`/`call538` save 192. Steps, retained bytes and all 233,847 stable paired observations are unchanged. The fresh audit and prior evidence live outside Git under `.cache/mgomes/json-records/`; see the [JSON summary](../../benchmarks/json-records.md#counter-audit-and-verification).
- Compiled regex literals once with their script and imported independently charged views of their immutable code. Pattern errors remain deferred until evaluation. Compilation inside an invocation stays at the first evaluation under that call's limits; cached code retains no invocation budget, and quota or interruption failures are not cached. Steps drop only by removed compilation work, and temporary compilation peaks disappear; retained bytes are unchanged. Paired runs from the same checkout found no counter increases. Re-recorded six conformance, 722 language, three compatibility and 199 replay counters, preserving every observation and the recorded replay quota outcomes. `regex_record_fields` falls from 69,947 to 41,915 steps and from 60,214 to 59,898 peak bytes, retaining 2,144 bytes.
- Consumed the previous array result at an unused loop-tail append, retaining other aliases and the exact-capacity growth the old copy allocated. Removed element-copy work lowers `loop_array_build` from 76,297 to 20,686 steps; eliminating the copied header lowers peak bytes from 23,664 to 23,568, while retained bytes remain 10,752. Re-recorded only its two conformance modes and replay `call52200`; all observations are unchanged.
- Rebased VM round 5 onto JSON integration `a4cc97a1`, taking upstream counter files first and re-recording only the same 933 regex/array cases (eight conformance, 722 language, three compatibility and 200 replay). A fresh paired audit of 164,767 engine cases found the same reductions and no increases or newly completed calls. All observation files and the ten upstream JSON peak reductions remain unchanged; four clock-dependent calls and 25 quota-dependent error outcomes keep their recorded observations.
- Rewrote the corpus sources above for the checker differential fixes and recorded only their counters. Steps drop where a parameter's type is simpler to check when the host calls: `call1362` from 224 to 199, `call41650` from 51 to 46, `call45778` and `call45780` from 67 to 65, and `call4886` from 88 to 86. Peak bytes rise by 7 in `call49100` and 23 in `call49148`, whose class now defines `inspect`. Checker work charged to cold `require`s is unchanged in every case. The two cases that moved to the language corpus have new counters, and the three that moved out, and the replay cases that no longer compile, lost theirs. Rebased onto VM round 5 `32ae7e77`, taking upstream's counter files and re-recording only these cases.
- Recorded counters for the checker coverage fixes above: the new language cases `rescue_symbol_fallback_after_a_call`, `rescue_symbol_fallback_after_a_parenthesized_call` and `parity_multiline_array_index_in_hash` have counters; `host_globals/overwrite`, which now builds the record it writes, takes 63 and 68 steps and 3,626 peak bytes instead of 45, 50 and 2,933; and the `bad_break` compatibility cases, now static rejections, have none. No other counter changed, and the checker work charged to cold `require`s is unchanged.
- Recorded `call2881` at 56 steps instead of 54. `daed5d23` and `59b8c6e3` began charging the initialization of field slots a class skips when it assigns a later one, one step per skipped slot, just after VM round 3 recorded this case at 54 (`06f0d664`). Its `initialize` assigns `@bag` before `@stash` and `@slot` before `view`, skipping two slots, so it has run at 56 on every build since; peak and retained bytes are unchanged.
- Recorded `required_files/function_member_mutators` at 2,970 steps instead of 2,976 in its four modes. The required file's checker work is charged to the call, and the checker now narrows a declared union by indexing its alternatives, comparing each value with the few alternatives it can fit rather than with every one, so it decides six fewer type pairs; peak and retained bytes are unchanged.
- Re-recorded only the peak bytes of the 126 `conformance` and 28 `compatibility` cases that load required files. Compiling a required file inside a call now charges the checker's peak, by its account of every table it keeps and of the surface pass after it, to the call's memory, so their peaks rise by 3,197 to 18,596 bytes (median 6,305). Steps, retained bytes, every observation and the `replay` quota outcomes are unchanged. The eight `same_name_call_*` modes keep their recorded steps and retained bytes, which already drifted at `f1aa9a91`.
- Re-recorded only the peak bytes of the 28 `conformance` and `compatibility` cases whose required files or hosts declare enums. Each enum now finds its members through sorted positions rather than maps of copied names, and the files that import it share it, so the checker's peak, which the call is charged, falls by 794 to 802 bytes. Steps, retained bytes and every observation are unchanged.
- Re-recorded only the peak bytes of the 154 `conformance` and `compatibility` cases that load required files. The checker's account, whose peak the call is charged, now also counts the required file's source and syntax until it is imported, the headroom of a growing hash table, and the scratch its walks and checks hold, so their peaks rise by 322 to 4,521 bytes (median 424). Steps, retained bytes, every observation and the `replay` quota outcomes are unchanged.
- Re-recorded `required_files/class` in its four modes at 1,596 steps instead of 1,595 and 34,955 peak bytes instead of 35,103. Finding what each method reads now charges a step for each variable a method reads as well as for each call, here the one its `value` getter reads, and counts what each cycle of methods reads once rather than a copy for every method, which lowers the checker's peak that the call is charged. Retained bytes and every observation are unchanged.
- Renamed the 256 block parameters of the replay program of `call41275` to `call41313`, which destructured them all as `a` to test that destructuring is charged, to `a0` to `a255`, since a repeated parameter name is an error. Its 16 cases that return take 130,416 steps and 877,208 peak bytes instead of 130,161 and 443,928, as each parameter now keeps its own array; retained bytes, every observation and the six quota outcomes are unchanged.
- Re-recorded `required_files/class` in its four modes at 35,019 peak bytes instead of 34,955. The checker's account now counts the rosters and the nodes of the sets of unassigned variables that construction checks keep, and the growth of their tables, here the table of each method's uses of `self`. Steps, retained bytes and every observation are unchanged.
- Re-recorded the steps of the twelve `required_files/relative`, `required_files/relative_parent` and `required_files/nested` conformance modes, 117 more each, and of the four `policies/host_signatures/qualified_type/capability` compatibility modes, 96 more each. The checker now charges its parse of each file a `require` names, which the call pays for when the check runs inside it, and bounds the parse by the steps left. Peak and retained bytes, every observation and the `replay` quota outcomes are unchanged.
- Re-recorded only the peak bytes of the 154 `conformance` and `compatibility` cases that load required files, which rise by 504 to 4,592 bytes (median 1,400). Compiling a file now reserves the tokens the parser lists for the checker before building them, for as long as they last. Steps, retained bytes, every observation and the `replay` quota outcomes are unchanged.
- Re-recorded 146 of the `conformance` and `compatibility` cases that load required files, leaving the eight `same_name_call_*` modes, whose counters drift with the checkout's path, as recorded. Their steps rise by 2 to 47 (`required_files/function_member_mutators` 2,970 to 3,017): the walk that lists what each of a required file's functions, and each `begin`, loop and block, assigns now charges a step for each statement and expression it visits, and each function of a file charges a step for each of the file's top-level locals it declares, one to four more in six cases. Peak bytes rise by 5 in the 24 modes of `host_signatures/module_enum`, `enum_shadow` and `qualified_type`, whose symbol names the surface pass's estimate now counts, and by 8 in the 16 modes of `failed_initializer_retry`, `file_assignment`, `initializer_order` and `qualified_type`, where the checker's account is now measured as its declarations grow; they fall by 598 in `function_member_mutators`, whose memory, measured on one poll in 64, is now sampled at other moments since the checker also polls before each function and as its declarations grow. Retained bytes, every observation and the `replay` quota outcomes are unchanged.
- Re-recorded the same 146 cases again, leaving the `same_name_call_*` modes as recorded. The checker's other walks over syntax now charge a step for each statement, expression and target they visit, so steps rise by 4 to 62 (`required_files/function_member_mutators` 3,017 to 3,079): the walks that find the files a program requires and whether each function yields, 2 to 31 each in all 146; the walk for what a namespace body mentions, 4 in `initializer_order`; declaring a namespace and checking it for directive collisions, 1 each in 28; and finding where a node ends, 4 to 7 in 12 modes, whose peak bytes also rise by 84 for the table that remembers each statement's end. The surface pass's estimate now counts identifiers' bytes, so peak bytes rise by 60 to 508 in all 146 (`required_files/direct` 11,810 to 11,870). Retained bytes, every observation and the `replay` quota outcomes are unchanged.
- Re-recorded the same 146 cases again, leaving the `same_name_call_*` modes as recorded; only steps move, by 6 to 256. Finding a file a required file requires is now charged to the check that requires it, as the file's parse is, by 178 to 238 steps in the 16 modes of `required_files/relative`, `relative_parent`, `nested` and `policies/host_signatures/qualified_type/capability` (`required_files/relative` 1,657 to 1,901). Each body a walk over the declarations visits, and each function checked, is now a step, empty or not, 6 to 18 more in all 146 (`required_files/direct` 634 to 640); and finding each function's typed block once is a step for each, one more in the four `required_files/block` modes. Peak and retained bytes, every observation and the `replay` quota outcomes are unchanged.
- Rebased the checker coverage fixes onto the name-suffix change (`8a1bcab6`), taking its counter files and observations, and then re-recorded only the cases this branch had recorded differently from its old base (`95767fd8`): 2 `parse` and 4 `rejections` observations; the 3 `rejections` added and 2 removed with their cases, and the 3 `language` counters moved to `rejections` and the 3 added; the 4 `compatibility` counters of `policies/host_signatures/bad_break/capability`, removed; 18 `replay` observations and 17 `replay` counters; and the counters of 104 `conformance` and 28 `compatibility` modes, each of which moves from the name-suffix change's recording exactly as this branch had moved it from the old base. The 12 modes of `required_files/nested`, `relative` and `relative_parent` move one step more than the two changes' moves added together (`required_files/nested` 1,414 to 1,752, where this branch moved it from 1,410 to 1,747), a step only their combination takes. The four `required_files/class` modes also take one step more, 1,650, for the search for cycles among the methods' calls, which now charges a step for each method and call it visits. The eight `same_name_call_*` modes, whose counters drift with the checkout's path, the `replay` quota outcomes, and the counters left unrecorded or recorded for cases that now fail (24 and 4 in `language`, 3 and 1 in `replay`), stay as the name-suffix change recorded them.
- Re-recorded only the steps of the 32 `conformance` and 24 `compatibility` modes whose required files or hosts declare a class or an enum, 13 more for each such name (26 in the four `policies/host_signatures/qualified_type/capability` modes, which declare two): the parser now charges the names it records before parsing, and their tables, to the parse's work, which a check's parse of a required file meters (`required_files/class` 1,650 to 1,663). Enforcing the budget at every charge, and the other fixes of this round, move no counter. Peak and retained bytes, every observation and the `replay` quota outcomes are unchanged, and the eight `same_name_call_*` modes stay as recorded.
- Re-recorded only the steps of the 146 `conformance` and `compatibility` modes that load required files, leaving the `same_name_call_*` modes as recorded. The three passes that list a parse's tokens and measure their interpolations now charge a step for every 64 tokens they read, which a check's parse of a required file meters: 3 more for each file of up to 64 tokens (`required_files/direct` 641 to 644), 6 in the four `required_files/function_member_mutators` modes, whose file is longer, and 9 in the 16 modes of `required_files/nested`, `relative`, `relative_parent` and `policies/host_signatures/qualified_type/capability`, which load more files (`required_files/nested` 1,752 to 1,761). Peak and retained bytes, every observation and the `replay` quota outcomes are unchanged.
- Re-recorded only the peak bytes of the 16 modes whose required files require others in turn: the 12 of `required_files/relative`, `relative_parent` and `nested`, and the four of `policies/host_signatures/qualified_type/capability`. A check now holds the paths it requires, and their requests, while it loads the files they name, so the peak of the file that requires another rises by what they hold, 234 to 242 bytes (`required_files/nested` 23,276 to 23,510). Steps, retained bytes, every observation and the `replay` quota outcomes are unchanged, and the eight `same_name_call_*` modes stay as recorded.
- Re-recorded only the peak bytes of the 118 `conformance` and 28 `compatibility` modes whose checks run within the run's account: those that load required files or check host declarations. The checker's tables now count their growth before it happens ([`src/typing/counted.rs`](../../src/typing/counted.rs)), so a check's peak includes each table's old and new storage at the moment it grows, and the copies of names it counts before keeping them, where it measured them only at its next poll. Peaks rise by 81 to 1,618 bytes in 134 modes (`required_files/direct` 11,870 to 12,258, `required_files/class` 37,507 to 38,956), and fall by one to four bytes in the 12 modes of `capabilities/file`, `required_files/initializer_order` and `required_files/function_member_mutators`. Steps, retained bytes, every observation and the `replay` quota outcomes are unchanged, and the eight `same_name_call_*` modes stay as recorded.
- Re-recorded only the peak bytes of the 38 `conformance` and 14 `compatibility` modes whose checks run within the run's account and keep names in their tables. A counted table now counts what an element owns, such as a copy of a name, with its slot as it takes the element, and the checker writes its diagnostics' text and copies of names through the meter, so the peak includes each at the moment it is made. Peaks rise by 16 to 256 bytes (`required_files/function_member_mutators` 57,688 to 57,944, `host_blocks/file` 36,574 to 36,622). Steps, retained bytes, every observation and the `replay` quota outcomes are unchanged, and the eight `same_name_call_*` modes stay as recorded.
- Re-recorded the peak bytes of the 118 `conformance` and 28 `compatibility` modes whose checks run within the run's account, and the steps of the four `required_files/file_assignment` modes. A required file's check now counts the exports it writes, its type table and copies of its public declarations, while its surface pass runs beside them, with the fresh type table the check keeps then, so its peak rises by what it holds at that moment beyond its earlier peak: 626 to 2,647 bytes (`required_files/direct` 12,258 to 14,128, `host_blocks/file` 36,622 to 37,248). A required file's assignment of a host global's name now binds the file's own variable rather than writing the global, which checks `required_files/file_assignment` in one more step (893 to 894). Retained bytes, every observation and the `replay` quota outcomes are unchanged, and the eight `same_name_call_*` modes stay as recorded.
- Re-recorded the counters of the 155 `conformance`, 28 `compatibility`, 760 `language` and 106 `replay` cases that the budget review's fixes move, in a checkout at the same path. Required files and host declarations are checked with more of their work charged, scans of declarations, annotations, names and copied text a step for each part or 64 bytes, and with their findings and exports held only where they live rather than for the whole check, so steps rise by 28 to 265 in 118 of the `conformance` modes and by 86 to 202 in the 28 `compatibility` modes (`required_files/class` 1,666 to 1,845), and peaks fall by 1 to 4,007 bytes in all of them (`required_files/direct` 14,128 to 13,829). The checker's account no longer adds a margin for its largest growing table, which every table admits as it grows, and an enum member's symbol and other texts are made at the length they take, so 760 `language` and 106 `replay` peaks fall by 2 to 15 bytes, and 13 and 31 of their retained bytes by 3 to 10. Every observation is unchanged; the eight `same_name_call_*` modes, whose counters drift with the checkout's path, the 8,297 `replay` quota outcomes that follow the accounting, and the counters left unrecorded (24 in `language`, 3 in `replay`) stay as recorded.

## Language decisions, 2026-09-27

ADR-008's four addenda intentionally change only the affected observations:

- `tests/language.json`: twelve NaN comparison expectations now contain integer orders. Six `command_adjacent_*` programs gain explicit semicolons, preserving their results. `duration_negative_precedence_5769` uses a float base for its reciprocal. Four negative integer power cases move to `tests/language-errors.json`; seven NaN selection and seventeen NaN clamp cases move the other way, with float selection rendered as strings so JSON can represent the result.
- `rejections.jsonl.gz`: seven negative integer powers now raise `ArgumentError`; nineteen malformed programs report the adjacent-expression diagnostic at the gap. Removed the twenty-four cases that now succeed. `tests/syntax-errors.json` retains the old Go diagnostic and records the new V0001 message.
- `conformance.jsonl`: the eight executable `same_name_call_skips_file_scope` / `same_name_call_reaches_root_bindings` modes now resolve the file's function. The two dynamic-require `same_name_call_*forms*` cases remain static rejections. Added eight independently checked core power/sort fixtures, with exact binary reciprocals. The resilient-parse showcase now demonstrates `nan_sorts_first` instead of an incomparable nil result.
- `replay/programs.jsonl.gz`: sixteen string-iteration programs gain separators without changing results; `call13090` and `call42533` use float bases for reciprocals. `replay/cases.jsonl.gz` updates `call55153` to expect V0001 at its missing separator. `replay.jsonl.gz` re-records only `call33477` (negative integer power), `call37319` (NaN order), `call52619`–`call52621` (NaN extrema/sort), and `call55153`.
- `parse.jsonl.gz`: 457 mutations now reject adjacent expressions at their gap. Updating the resilient-parse source replaces its 112 source-derived mutation ids. `cli.jsonl.gz` re-records that program's run, formatting and affected whole-tree formatting digest (four cases). `lsp.jsonl.gz` and `lsp.replies.jsonl.gz` update only its session after the source rewrite. Its `tests/site/cases.json` expectation and `sources.json` digest are updated together.

Counter log addendum: the rewritten resilient-parse showcase uses `< 0` to test its NaN order, removing one comparison step (378 to 377); its shorter result key reduces peak bytes from 3883 to 3879 and retained bytes from 1329 to 1325. All other existing counter records are retained. The eight new core benchmark modes receive new counters; no existing accounting increase is accepted. Changed error paths and newly successful NaN/module cases are intentional semantic observations, not an accounting optimization. All other observation records remain unchanged.

Rebased onto checker integration `f1c777b8`, taking upstream observations and counters before re-recording only the cases above. The checker corpus rewrites are preserved by case id; none overlaps these source edits.

Rebased onto language-1 integration `187e0455`, retaining its typed JSON
exception classes, fetch completion replies and counter reductions. Started
from upstream's `rejections.jsonl.gz`, `replay.jsonl.gz`, `lsp.jsonl.gz` and
`lsp.replies.jsonl.gz`; removed the same twenty-four successful cases from
rejections, then re-recorded only the twenty-six rejection cases, six replay
cases and one resilient-parse LSP session listed above. All other records and
upstream counters are preserved. The fresh audit and verification logs are in
`.cache/language-2/rebase-language-1/`.


## Parser recovery, 2026-09-28

Host compilation now reports independent syntax errors after the first one.
The original `error` object, including its message and position, is retained
exactly. `additional_syntax_errors` records only the later diagnostics, with
codes, UTF-8 byte spans, positions and fixes. This is intentional new golden
data: 1,774 parse mutations, 33 rejections and two replay compiles gain it.
The broken-document LSP session gains additional published syntax diagnostics;
its first diagnostic and all other sessions remain unchanged. No source is
accepted that was rejected before, and syntax failures never reach the type
checker. Recovering a malformed region does not publish a partial AST.

Recovery stops at 100 diagnostics, syntax-depth failure or a source-proportional
work bound. Host compilation with options also honors its caller's quotas,
cancellation and deadline. Runtime compilation of cold required files remains
fail-fast to preserve its accounting and rescue behavior.

The mutation sweep compares against a preserved baseline harness, checks the
entire first error, bounds output and treats panics and timeouts as failures.
See `scripts/parse-sweep.py` and the parser recovery benchmark report.

Counter log addendum: no counters were re-recorded for parser recovery. Paired
runs of all 233,865 engine/parser cases preserve every first outcome, step count,
peak byte count and retained byte count. Existing quota drift is identical in
the baseline and candidate; it is not caused by recovery. Raw audits are under
`.cache/parse-recovery/` on the external volume.

## Method name suffixes, 2026-09-28

Eighth PR #1319 review: a name after `::` is spelled as one after `.` is, so
a repeated or inner suffix there, as in `Status::Draft??`, reports V0003 again,
as at the pre-review head. Against that head the parse sweep's first errors
now change in 40 cases, 8 fewer; its suffix cases apply 1,403 fixes, 6 more,
all passing their checks. The rules' parser now reads a grouped receiver or
callee, such as `(JSON).parse_as("[]", [string, array<int>])`, as the
compiler's does, and the sweep wraps three call receivers of each program in
parentheses, and three more twice, 1,068 more cases, 42,440 in all: with debug
assertions none trips the check that the rules' parser reads every source the
compiler accepts, and their first errors are unchanged. A grouped callee now
reads as the call it is too, so the 18 `*_wrapped` introspection rejections,
`(C.is_a?)(7)`, re-record the message for a call with arguments, and replay
`call42614`, `(Time.utc(2024, 1, 1).to_s)()`, now reports V0412 as `.to_s()`
does, losing its counters. No other golden observation or counter changes.

Seventh PR #1319 review: every V0003 fix now waits until the fixes of its
spelling reach every place a name token spells it, and lowercase alias types
and dotted namespace reads such as `M.X?` are renamed with their bindings.
The 41,372-case parse sweep applies the same 1,397 fixes, each passing its
checks: none of its cases leaves a place of a renamed spelling unreached
without also spelling the new name, which withheld the fix already. First
errors change as before, 48 against the pre-review head. No golden
observation or counter changes.

Sixth PR #1319 review: fixes of one spelling may leave the same name, since
renaming a spelling everywhere keeps apart what it kept apart, so
`enums_names_21` returns to its golden from the fourth review: the enum
`State?` and the function's local `State?` both get fixes to `State`. The
parse sweep's declaration mutations also suffix type alias names, 30 more
cases, 41,372 in all. Of them 1,397 carry a fix, and every fix passes the
destination and result checks; the 98 that restore a program that runs give
back its source exactly. First errors change as before, 48 against the
pre-review head. No counter changes.

Fifth PR #1319 review: a V0003 fix is withheld when a name it leaves is one the
file already spells, or one an earlier fix leaves. The parse sweep also checks
that no applied fix leaves a name the mutated source spells, and runs each
unmutated program: where one runs and a fix only removes whole suffix runs, the
fixed program must give its result. Of 41,342 cases, 1,395 fixes apply (2,171
at the previous head), all pass, and the 92 restoring fixes on programs that run
each give back the unmutated source exactly. First errors change as before, 48
against the pre-review head. `enums_names_21` alone changes: its enum `State?`
and the function's local `State?` both become `State`, so only the first,
the enum's, keeps its fix. No counter changes.

Fourth PR #1319 review: class, module and enum names are bindings for V0003's
rename, and `scripts/parse-sweep.py` suffixes each such name with each run,
once at its declarations alone and once at every use, 350 more cases. All
175 declaration cases and 150 of the use cases carry a fix that renames the
name whole; the other 25 have none, since a type spells the name `Name!?` or
`Name??`, read as nullable, where the rename could not tell which name is
meant. The added cases change no first error against the pre-review head.
Two goldens change fixes only. In `enums_names_21` the lenient parse no longer
stops at the enum's suffixed name, so the fix for the function's local `State?`
also renames its read in `State?::Draft`, which the checker resolves to the
local. In the parse mutation `determine_if_a_string_is_squeezable.vibe:insert
end:a27996d37c94`, the recovered binding `string?` lies past the syntax error
where the lenient parse stops, so it loses its fix. No counter changes.

Third PR #1319 review: `scripts/parse-sweep.py` also appends each run of `?`
and `!` (`?`, `!`, `??`, `?!`, `!?`) to three sampled names of every program,
3,765 more cases, and applies every machine-applicable V0003 fix it meets, 1,843
of them. Each fixed source must drop that V0003 and add no syntax error where
the fix edits. Against the pre-review head, the added cases change 18 first
errors, all scoped reads of an enum member such as `Status::Draft?`, which the
parser now leaves to the checker (V0203 or V0416). No golden observation or
counter changes.

Second PR #1319 review: a `?` or `!` followed by more of the name, as in
`id!false` or `can?x`, is no suffix, so V0003 reports it as
"`?` and `!` may only end a method name" without a fix. This re-records 30
parse mutations and the rejections `command_identifier_embedded_bang` and
`command_identifier_embedded_question`, whose first error keeps its code and
position. Scoped names such as `State::Ready?` are left to the checker, which
keeps V0416 for suffixed scoped calls, so `enums_symbols_30` through
`enums_symbols_35` lose the additional V0003 recorded for those reads. Nothing
else changes, and no counters were re-recorded: the pre-review head shows the
same `call2881` and required-file counter drift. Against that head, the
37,227-case parse sweep changes only these 30 first errors, with no change in
acceptance and no crash, hang, duplicate diagnostic or invalid span; its raw
inputs and outcomes are under `.cache/review-1319/fix/parse-sweep/`.

A `!` immediately before `~` no longer ends a name, as a `!` before a single
`=` does not: `a!~/a/` is `a !~ /a/`. The syntax rejection
`regex_value_syntax_19` therefore compiles and moves to `tests/language.json`,
returning nil since its function declares no result; its rejection golden is
removed and its language counters are recorded.

PR #1319 review follow-up: the parse mutation
`tests/site/upstream/capabilities/context_access.vibe:insert =:8347c9e3190d`
inserts `=` into `def coach? -> bool`. It now reports V0003 at 8:10 instead
of publishing the uncallable setter `coach?=`. This is the only additional
first-error or acceptance change in the 37,227-case parse sweep against the
pre-review head. Host publication and symbolic alias regressions are covered
by `tests/name_suffix.rs`. No counters were re-recorded for these review fixes;
the existing `call2881` and required-file drift also occurs at the pre-review
head and is unchanged.

ADR-008 now reserves `?` and `!` for method names. V0003 rejects suffixes on
bindings, nominal declarations and enum members, with a machine-applicable
removal (or an underscore when removal would leave a keyword). Host globals
follow the same rule. Hash and keyword labels retain their string keys;
suffixed shorthand labels call methods. Optional type and block markers keep
their meaning. Adjacent `!=` always compares, including after variable sigils.

Rewrote 140 successful language sources and six rejection sources to remove
suffixed bindings while preserving their observations. Shorthand-key fixtures
use explicit values so their `"name?"` and `"name!"` keys stay unchanged.
Fifteen tests specifically exercising forbidden names move from `language`
to static rejections. Of the old syntax rejections containing adjacent `!=`,
88 now compile and return nil (their functions declare no result), and 37
now reach their independent type errors. Twelve remaining syntax fixtures
record the new first diagnostic. Only 82 selected rejection records (including
the 15 new records) and 44 selected parse observations were recorded.

The 37,227-case mutation sweep changes 44 first errors: 43 report V0003, and
one inserted `=` turns `.sub!(...)` into a `!=` comparison whose comma is
invalid. Every other first error and acceptance is unchanged. The sweep's
unfiltered exit is 1 because it intentionally flags these changes; the audit
finds zero unexpected changes, panics, hangs, duplicate diagnostics or invalid
spans. Raw inputs, outcomes and the audit are under `.cache/name-suffix/`.

Counter log addendum: recorded five intentional reductions from the source
rewrites. Renaming a `string?` local to `string_` removes the type-literal
fallback: `shapes_shadow_60` drops from 42 to 35 steps, `shapes_shadow_63`
from 57 to 52, and `shapes_scopes_native_1` from 57 to 50. Removing variable
suffix bytes reduces `class_initial_25` peak bytes from 5,203 to 5,200 and
`predicate_instance_and_class_variable_names` from 5,688 to 5,686. All their
other counters stay unchanged. Preserved-baseline runs with the original
sources confirm these reductions; no increase was accepted.

Removed the 15 newly rejected language cases' counters and added counters for
the 88 newly accepted comparisons. Paired runs of 127,420 successful cases
using the rewritten sources preserve all stable counters; replay `call10334`
reads the clock and retains its original record. Existing path and quota drift
also occurs in the baseline. See `.cache/name-suffix/counter-rewrite-audit.json`
and `counter-audit.json`.

Counter log addendum: keeping the temporary host registry charged through the
required-file check adds 16 peak bytes in 16 registered host-signature modes.
`module_default` rises from 45,837 to 45,853 and `module_enum` from 29,692 to
29,708; compatibility `class_shadow` rises from 45,839 to 45,855 and
`enum_shadow` from 29,694 to 29,710. Paired runs of 197,907 engine cases keep
every stable outcome, step count and retained-byte count unchanged. Only the
16-byte increases were recorded, preserving the checkout path's existing
two-byte offset. Clock and UUID observations keep their original records;
`call10334` can also retain one more byte when its clock strings have another
fractional digit.

## Runtime string storage, 2026-10-28

Runtime strings now allocate their vector directly in one Arc and reserve a
possible shared-vector owner before publication. On 64-bit targets their
header reservation rises from 96 to 112 bytes, while the smaller shared
representation used by imports and compiler strings drops from 96 to 80 bytes.
Buffer-capacity charges and logical work are unchanged.

Paired runs of all 233,882 engine/parser cases preserve every stable non-quota
observation and every step count among cases successful in both builds.
Recorded 92,956 affected memory counters twice: 914 conformance, 72,050
language, one rejection, 54 compatibility, and 19,937 replay cases. Preserved
all observations, unaffected counters, the four existing varying replay
cases, and 168 pre-existing counter offsets.

Among tight replay quotas, 3,203 former memory failures now succeed, one former
success exceeds its memory limit, and 1,654 memory failures move to another
point. No compile outcomes change. These remain accounting drift against the
preserved observations. The [string storage report](../../benchmarks/string-storage.md)
includes measured allocation savings, timing tradeoffs, and the full audit.

## Direct builtin calls, 2026-12-22

VIBE-323 keeps positional arguments on the value stack for calls the
compiler can bind directly. Removing temporary argument lists lowers peak
memory in 11,411 stable cases. Paired runs of all 233,906 engine and parser
cases preserved every stable result, error and step count.

Recorded only the peak reductions for 11,367 existing counters across
9 conformance, 7,532 language, 1 compatibility and 3,825 replay cases.
The recorded values retain all pre-existing offsets. The 44 replay cases
without recorded counters remain unrecorded. All four varying replay
observations keep their previous records.
