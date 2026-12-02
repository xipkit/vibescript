# Performance improvement roadmap (VIBE-211)

This roadmap charts concrete, evidence-backed performance improvement lanes for
Vibescript across two prioritized dimensions:

1. **Lower memory (priority):** process-wide static heap, per-script retained
   heap, runtime live/peak memory, and per-call allocation churn.
2. **Faster runtime performance:** CPU hotspots in typed JSON validation, VM
   function-call transitions, record construction/lookup, regex loops, and
   indexed writes.

Every lane maps to an independent, unassigned follow-up card (`VIBE-212`
through `VIBE-223`) sized for one PR.

## Baseline measurements

All diagnostic measurements below were captured on `master` at
`7cd945f05731e946a197c6c4b2a410f3e5a716a6` (`aarch64-apple-darwin`, macOS
27.2.1, `rustc 1.100.0`, LLVM 23.1.5, release profile with thin LTO and
`codegen-units = 1`). These are local arm64 diagnostic baselines used to rank
work; every implementation card requires paired arm64 and x86_64 measurements
per [benchmarks/README.md](README.md).

### Service footprint (`examples/footprint.rs`)

Single-run allocator snapshot (`--features allocation-stats --check`) and
three-round uninstrumented timing/RSS medians on the 100 largest self-contained
site programs (159,089 source bytes) plus 1,000 calls with four registered
capabilities:

| Stage | Uninstrumented RSS | Live heap | Peak live heap | Cumulative allocs | Requested bytes | Uninstrumented time |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `process_start` | 1,982,464 B | 612 B | 612 B | 3 | 612 B | — |
| `engine_new` | 2,015,232 B | 892 B | 892 B | 7 | 892 B | 2.3 µs |
| `registered` | 3,047,424 B | 16,264 B | 16,360 B | 245 | 25,328 B | — |
| `compiled_1` | 6,995,968 B | 512,846 B | 975,198 B | 10,772 | 2,190,608 B | 896.1 µs |
| `compiled_10` | 8,011,776 B | 695,713 B | 975,198 B | 28,643 | 6,337,737 B | 2,673.8 µs |
| `compiled_100` | 11,255,808 B | 2,483,978 B | 2,809,008 B | 210,197 | 48,667,512 B | 21,943.8 µs |
| `calls_1000` | 12,500,992 B | 2,487,674 B | 2,809,008 B | 1,323,510 | 118,251,190 B | 80,799.2 µs |
| `scripts_dropped` | 12,500,992 B | 500,547 B | 2,809,008 B | 1,323,510 | 118,251,190 B | — |

Key footprint observations:

- **Permanent process-wide static heap (`scripts_dropped` minus `registered`):**
  **484,283 B** stays live permanently after all scripts are dropped. Direct
  inspection shows `signatures::table()` (`src/signatures.rs`) holds
  **393,239 B** (from a 25,639 B `builtins.vibe` file — 15.3× expansion; doc
  comments are 15,960 B = 4.1%), `signatures::renames()` holds **19,921 B**
  (117 entries from a 6,658 B `renames.txt`), and `typing::sigs::index()` holds
  the remaining **~71 KB**.
- **Per-script retained heap (`compiled_100` minus `compiled_1`):**
  **1,971,132 B** across 99 scripts (**~19.9 KB/script**, **12.5×** raw source
  size). Measured across all 100 site programs (613 functions, 20,203
  instructions):
  - `Function::code` (`Vec<Op>`): 323,248 B used vs 453,952 B capacity (**28.8% = 130,704 B** doubling slack).
  - `Program::functions` (`Vec<Function>`): 220,680 B used (`size_of::<Function>() == 360 B`), plus `Vec` capacity slack (~245+ KB).
  - `Program::types` (`Vec<types::Type>`): 1,053 entries (**57.9% exact duplicates** within each script; >220 KB across the 93-script deep-heap sample).
  - `Program::members` (`Vec<String>`): **177,691+ B** (4,515 entries, 6,232 capacity = 149,568 B of `Vec<String>` headers + 28,123 B raw string bytes — **never deduplicated**).
  - `Program::constants` strings: >115 KB of `Arc<Shared>` + `Arc<Vec<u8>>` + buffer overhead in the 93-script sample (**83.2%** of compiled string constants are `<= 14 B`).
  - `Program::source.text`: **159,089 B** (only ~8% of retained script heap).
  - `Function::locations` (`Vec<u32>`): 80,812 B used vs 113,488 B capacity (28.8% = 32,676 B slack).
  - Remaining fields (93-script sample): `Function::params` (71 KB), `local_names` (37 KB), `names`/`declaration_names` (31 KB), `outline` (26 KB).
- **Resident mapping composition (`scripts/footprint_maps.py`):** at `calls_1000`,
  process RSS is 12.78 MB / 12.19 MiB (`binary_text_rodata`: 4.69 MB,
  `allocator_used`: 2.95 MB inside 20.97 MB reserved zones, `stacks`: 65.5 KB).
- **Per-call churn (`calls_1000` minus `compiled_100`):** **1,113,313
  allocations** and **69.58 MB** requested across 1,000 calls (~1,113 allocs /
  69.6 KB per call).

### Core struct sizes (64-bit)

| Type | Size (bytes) | Notes |
| --- | ---: | --- |
| `Value` / `value::Kind` | 16 | `Money([u8; 11])` fits inline; 14–15 bytes available for inline small strings |
| `value::Bytes` | 8 | Tagged `NonNull<()>` (`Owned` reserves 112 B tracked; `Shared` reserves 80 B) |
| `value::Heap<Value>` (Array) | 88 (+16 Arc = 104) | Two `Option<Charge>` fields (32 B); `depth`/`at_max` are `usize` (16 B) |
| `hash::Hash` | 104 (+16 Arc = 120) | Two `Option<Charge>` fields (32 B); `depth`/`at_max`/`object`/`tag` take 24 B |
| `address::Address` | 160 | Owns per-instance `selectors: Buffer<Value>` and `path: Buffer<Hop>` |
| `vm::Frame` | 136 | Owns `program: Arc<Program>` (atomic clone/drop on every call) |
| `bytecode::Op` | 16 | Fixed 16-byte budget |
| `bytecode::Function` | 360 | Owns 10+ separate `Vec`/`String`/`Bits` headers; duplicates `name` and `trace_name` |
| `bytecode::Program` / `code::Code` | 704 / 784 | |
| `types::Type` | 64 | Heap `String` name on every scalar entry |
| `signatures::Function` / `Param` / `Type` | 296 / 104 / 48 | Heap AST retained permanently in `OnceLock<Table>` |
| `CallContext` / `CallOptions` | 672 / 128 | |

### Runtime allocation & timing hotspots (`examples/compare.rs`, metered SIMD)

| Workload | Time (µs) | ns/step | Steps | Allocs | Alloc bytes | Tracked peak / retained | Primary bottleneck |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `json_api_parse_1m` | 5,792.9 | 10.8 | 538,646 | 77,003 | 7,941,525 | 9,218,403 / 8,167,437 | Short-string & hash header allocs (84.7% strings `<= 14 B`); `Hash::find_hashed` |
| `json_api_shape_1m` | 6,876.3 | 6.2 | 1,102,934 | 77,004 | 6,299,917 | 7,578,351 / 6,525,773 | +1,083 µs (+19%) validation: `RecordProof` misses nested shapes/arrays |
| `json_api_project_1m` | 8,867.3 | 6.2 | 1,436,337 | 85,594 | 8,273,327 | 9,155,473 / 262,256 | `json::typed::visit` is #1 CPU function in `sample` profile |
| `regex_log_lines` | 354.2 | 8.8 | 40,349 | 3,722 | 384,704 | 77,967 / 55,768 | Per-call `Search` + per-thread `captures` allocs; `Op::Regex` re-import |
| `regex_record_fields` | 284.2 | 8.1 | 35,167 | 3,193 | 446,752 | 56,786 / 2,152 | Same: `Op::Regex` re-import + `Search` scratch on every `.match?` |
| `regex_loop` | 94.6 | 10.2 | 9,241 | 1,292 | 208,472 | 17,899 / 0 | ~10 allocs / 1.6 KB per boolean `.match?` call |
| `record_build` | 279.9 | 4.8 | 58,043 | 2,030 | 252,504 | 236,260 / 0 | `Op::Hash` outside `simple::run`; `O(K²)` duplicate-key scans on literals |
| `record_build_cap` | 291.0 | 4.9 | 59,183 | 2,140 | 259,818 | 241,070 / 0 | +110 allocs / +7,314 B per call just to bind one capability |
| `record_update` | 275.1 | 6.4 | 43,050 | 2,015 | 34,456 | 2,506 / 0 | `Address::selectors` heap `Vec` allocated & freed on every `acc[k] += v` |
| `loop_string_build` | 201.5 | 5.3 | 38,087 | 3,347 | 1,520,856 | 35,096 / 2,964 | O(N²) copy on `out += ...` (513× byte amplification) |
| `string_build` | 138.5 | 9.2 | 15,100 | 2,537 | 112,308 | 81,144 / 0 | ~5 allocs per `"item-#{i}"` interpolation; `Op::Text*` outside `simple::run` |
| `function_calls` | 125.1 | 8.6 | 14,530 | 10 | 1,600 | 1,544 / 0 | `Op::Call` exits `simple::run`; `programs::pin` `Arc` churn; arg clones |
| `site/99_bottles_of_beer` | — | — | 35,889 | 2,606 | 1,341,355 | 38,986 / 11,996 | O(N²) string concat (112× amplification) |
| `site/lychrel_numbers` | — | — | 334,270 | 69,681 | 2,604,698 | 3,373 / 886 | Short string (`<= 14 B`) & `Big` churn |

## Improvement lanes

### Dimension 1 — Lower memory (priority)

| Lane | Card | Priority | Primary target | Expected memory / speed impact | Golden counter impact |
| --- | --- | --- | --- | --- | --- |
| M1 | `VIBE-212` | High | `src/signatures/`, `src/typing/sigs.rs` | **-450 to -480 KB (~95%)** permanent static heap, **-450+ KB** first-compile peak, **-9,000+** first-compile allocs, faster cold compile | None |
| M2a | `VIBE-213` | High | `src/bytecode.rs`, `src/types.rs` | **-300 to -350 KB (~15–18%)** retained heap across 100 scripts, **-4,500+** compile allocs (`members` pool + `types` dedup) | None |
| M2b | `VIBE-214` | High | `src/bytecode.rs`, `src/vm/` | **-300 to -400 KB (~15–20%)** retained heap across 100 scripts, **-3,000+** compile allocs (flat buffers + shrink `Function` `360 → ~128–160 B`) | None |
| M3 | `VIBE-215` | High | `src/value.rs`, `src/value/bytes.rs` | **Biggest runtime memory & speed win:** zero heap allocs / zero atomic RC for `<= 14 B` strings & symbols (~83–85% of JSON & constant strings), **~100 KB** constant heap saved across 100 scripts | Paired audit + Counter log |
| M4 | `VIBE-216` | Medium | `src/hash.rs`, `src/value.rs`, `src/budget.rs` | Shrink `Hash` (`120 → 88 B`, -27%) and `Heap<Value>` (`104 → 80 B`, -23%); merge dual `Option<Charge>` (1 fewer atomic RC + release per container) | Paired audit + Counter log |
| M5 | `VIBE-217` | High | `src/address.rs`, `src/vm/simple.rs`, `src/vm.rs` | **Dual win:** -99% allocs on `record_update` (`2,015 → ~15`), smaller `Address`, faster indexed writes | Paired audit (peak drop) |
| M6 | `VIBE-218` | High | `src/bytecode/regex.rs`, `src/regex/search.rs`, `src/vm.rs` | **Dual win:** -60–90% allocs on `regex_loop`, `regex_record_fields`, `regex_log_lines`; faster regex loops | Paired audit (peak drop) |
| M7 | `VIBE-219` | Medium | `src/ops.rs`, `src/value/bytes.rs`, `src/vm.rs`, `src/text.rs` | **Dual win:** eliminate O(N²) allocation churn on `s += ...` (`1.52 MB → ~KB`) and `Op::Text*` interpolation | Audit if counters change |
| M8 | `VIBE-220` | Medium | `src/vm/capabilities.rs`, `src/vm/requires.rs`, `src/capability.rs` | **Dual win:** cut `+110 allocs / +7.3 KB` per-call capability binding overhead for immutable `Capability::from_value` grants | Paired audit (peak drop) |

Combined static + compiled-script memory impact of **M1 + M2a + M2b + M3**:
- Process-wide permanent heap (`scripts_dropped`): **~500 KB → ~20–50 KB** (~90–95% reduction).
- Retained heap per compiled script: **~19.9 KB → ~10–12 KB** (~40–50% reduction), with lower compile latency and zero `shrink_to_fit` overhead.

### Dimension 2 — Faster runtime performance

*(Lanes M3, M5, M6, M7, and M8 above also deliver large runtime speedups.)*

| Lane | Card | Priority | Primary target | Expected runtime impact | Golden counter impact |
| --- | --- | --- | --- | --- | --- |
| R1 | `VIBE-221` | High | `src/json/typed.rs` | Eliminate #1 CPU hotspot (`json::typed::visit`) in `json_api_project_1m`, `json_api_shape_1m`, `json_api_array_1m`, `glue_orders` (~10–15% faster typed JSON) | None |
| R2 | `VIBE-222` | High | `src/vm.rs`, `src/vm/simple.rs`, `src/vm/programs.rs` | Faster `function_calls` (`8.6 ns/step`), `upstream_fibonacci`, `block_yield`, `method_calls`; shrink `Frame` (`136 → 128 B`) | Audit if `Frame` size changes |
| R3 | `VIBE-223` | Medium | `src/hash.rs`, `src/bytecode.rs`, `src/vm/simple.rs` | Skip `O(K²)` duplicate scans on distinct-key record literals (`Op::Hash`) and short-circuit `memcmp` on shared-key `Bytes::ptr_eq` | Paired audit + Counter log |

## Sequencing and guardrails

1. **Zero-counter-change quick wins first (can run in parallel):**
   `VIBE-212` (M1), `VIBE-213` (M2a), `VIBE-214` (M2b), and `VIBE-221` (R1)
   deliver major memory and speed gains without altering any runtime golden
   counters. (`VIBE-214` is cleanest after `VIBE-213` since both edit
   `src/bytecode.rs`, though neither strictly blocks the other.)
2. **High-leverage dual memory/speed lanes:** `VIBE-217` (M5), `VIBE-218` (M6),
   `VIBE-215` (M3), and `VIBE-222` (R2). `VIBE-215` (inline small strings) is
   the highest-leverage single runtime memory change and should settle its
   inline byte-accounting rule upfront before implementation.
3. **Avoid previously rejected patterns:**
   - Do not use post-hoc `shrink_to_fit` on per-function `Vec`s
     ([footprint.md](footprint.md) rejected it for +1.2% compile latency);
     flatten buffers structurally instead (`VIBE-214`).
   - Do not inline large call/update temporaries into `simple::run` or expand
     its opcode match indiscriminately ([vm-round-6.md](vm-round-6.md)); keep
     new handlers outlined (`#[inline(never)]`) and validate M4 + x86_64 code
     layout with paired runs.
   - Do not reintroduce layout-unstable outlining of `json::writer::write_string`
     ([json-records.md](json-records.md)).
   - Do not fold the `surface` parser mirror into `src/syntax` without
     re-measuring hot-path AST size ([ADR-009](../docs/adr/009-hand-written-parsers.md)).
4. **Watch-list (not ticketed yet):** Executable `__TEXT` + unwind metadata
   accounts for 4.69 MB of the 12.78 MB `calls_1000` RSS (~37%). Once heap
   lanes land, auditing code-size bloat in `Run::advance` (92 KB arm64 / 115 KB
   x86_64) and cold diagnostic formatting is a candidate follow-up if RSS
   targets tighten further.
