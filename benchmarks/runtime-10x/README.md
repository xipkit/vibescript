# 10× runtime memory and speed opportunities (VIBE-283)

This audit catalogs verified, order-of-magnitude (**10× to 3,000×**) speed and
memory scaling bottlenecks remaining in the Rust Vibescript runtime on `master`
at `59185d86` (after PR #1534), and distinguishes them from open PR #1535
(`mgomes/runtime-architecture`, which addresses nested `Address` write paths,
regex `MatchData` context sharing, `Hash::remove` single-key index repair and
`at_max`, and `Store`+`Pop` fusion).

Every finding below is backed by runnable reproducers in [cases.json](cases.json)
and maps to an independent, unassigned follow-up card (`VIBE-284` through
`VIBE-296`).

## Summary of findings

| Card | Bottleneck | Measured cliff (`cases.json`, M4 SIMD) | Mechanism |
| --- | --- | --- | --- |
| `VIBE-284` | Missing container summaries | `ivar` read **112×** slower (`10.34` vs `0.092 ms`), `array<Node>` read **76.3 MB**; `array<any>` push with bound cap **101×** slower (`25.87` vs `0.257 ms`); host call on immutable array **71×** slower / **760×** allocs (`18.18 ms`, `98.9 MB`) | `objects::Data::map`, `exports::check`, and `programs::snapshot_values` walk/copy whole containers on every access |
| `VIBE-285` | Copy-on-write refcount killers (`rescue`, `reduce`, `loops::discarded`) | `begin..rescue` **74×** slower (`18.97` vs `0.257 ms`); `reduce` **77×** slower (`19.91 ms`); `if`/nested loop **76–78×** slower (`19.45–20.11 ms`); all **1,009×** alloc bytes (`134.6 MB` vs `133 KB`) | Extra `Arc` ref stays live via global `recover`, `Op::BlockArg` stack slot, or `LoopState::last` |
| `VIBE-286` | Non-local compound `+=`, `String#concat`, self-interpolation | `h["buf"] += "a"`, `@s += "a"`, `s.concat("a")` **1,055×** alloc bytes (`34.15 MB` vs `32.4 KB`); `s = "#{s}a"` **3,126×** (`101.2 MB`) | `Op::AddStore` only covers untyped non-file locals; other targets keep refcount ≥ 2 or bypass `try_append_in_place` |
| `VIBE-287` | `TypeKind::Named` marks user classes `unproven()` | `peek(xs: array<Node>, i)` **151×** slower / **177×** steps (`34.49 ms` / `8.72M` vs `0.229 ms` / `49.2k`) | Re-validates all N elements in `types::visit` on every call/return/write; disables CoW on `@items << node` and fast scalar class calls |
| `VIBE-288` | Fixed-32 object GC threshold + host-boundary `O(2^d)` / `O(M²)` | GC `1024 → 8192` nodes: steps `73k → 3.34M` (**O(N²)**); DAG depth `14 → 16`: `2.65 → 11.38 ms`, `3.68 → 14.69 MB` (**4.0× per +2 depth**); `500 → 1000` instances: **3.86×** steps | `objects::new_scoped` triggers full mark-and-sweep every 32 allocs; `import_value`/`snapshots::Walk` lack DAG memoization and scan instances linearly |
| `VIBE-289` | Quota headroom collapse, shrink thrashing, `Array#pop` depth rescan | 24 MB string + 200 appends: **4.824 GB** vs **48 MB** (**100×**); 4k push+pop+pop: **26.76 ms / 403 MB** (**>2,000×** allocs); nested `pop`: **12.71 ms / 8.56M steps** (47× steps at 4k) | Doubling past budget drops to +1 byte/+1 slot; `len < cap/2` shrinks to exact `len`; `keep_array_range` ignores `at_max` |
| `VIBE-290` | `Array#fill`, `Array#insert` (end), `Array#shift` | `fill` 4k × 1 elem: **84.89 ms / 537.3 MB**; `insert(-1, i)`: **23.84 ms / 134.6 MB** (**93×** slower, **1,009×** allocs); `shift` 4k: **14.89 ms / 8.52M steps** | Full-array copies or O(N) left shifts on uniquely-owned arrays |
| `VIBE-291` | 100% hash-collision cliffs in `sets.rs` (`uniq`, `&`, `-`, `\|`) | `uniq` on `[[i]]` **305×** slower / **2,623×** alloc bytes (`78.05 ms / 1.024 GB / 2.01M allocs` vs `0.256 ms / 390 KB`); `Node.new(i)` **48×** slower (`12.23 ms`) | `hash_value` stops expanding at depth 1, skips hashes > 32 keys, and hashes all `Instance`s to one discriminant |
| `VIBE-292` | Uncached IANA timezones & unbuffered OS `getrandom` | `Time.at(..., in: "America/New_York")` × 1,000: **53×** slower / **11×** allocs (`12.55 ms / 4.40 MB` vs `0.238 ms / 396 KB`, ~3.5 KB unshared TZif per `Time`); unseeded `shuffle` **49×** slower (`5.38` vs `0.109 ms`) | `Zone::parse` re-reads and re-parses TZif per call; `random::read` issues 1 `getrandom` syscall per 8 bytes |
| `VIBE-293` | O(N²) UTF-8 string indexing & offset rescans | `s.index(",", pos)` on ASCII `2k → 4k`: `4.86 → 20.15 ms`, steps `4.20M → 16.64M` (**4.14×** time); `s[i]` on 4k ASCII: **10.86 ms / 8.37M steps** | Heap `Bytes` caches no ASCII/rune length; `s.index` calls `rune_offset` from byte 0 even after proving ASCII |
| `VIBE-294` | Regex scaling (`Search::prepare`, unaccelerated PikeVM + double scan, O(K²) `Alt` compile, literal `gsub`) | `Alt` compile `500 → 1000`: `0.575 → 2.27 ms` (**3.95×**); 100 KB capture `scan`: **11.13 ms**; literal `gsub` 50k hits: **100,015 allocs** | Zeroes `visited` + re-runs DFS per call; no ASCII start-byte bitmap; double full-text scans; per-match KMP `Buffer` allocs |
| `VIBE-295` | Uncharged O(N²) budget-bypass cliffs (`format`/`%`, `JSON.parse_as`) | `format` unclosed `%[` `2k → 4k`: `24.76 → 102.27 ms` (**4.13×**) on only `61.9k` steps (`1,653 ns/step`); `JSON.parse_as` 4k dup keys: **86.56 ms** on `37.5k` steps (`2,306 ns/step`) | `arg_index` scans to EOF with 0 charges; `Records::discard_unused` runs up to 24,576 uncharged iters per duplicate scalar key |
| `VIBE-296` | Stdlib fast paths (`ljust`, `tr`, BigInt `-x` / `a / b`) | `ljust(200k)` **84×** slower / **22×** steps (`0.919` vs `0.011 ms`); 62-char `tr`: **9.52 ms / 6.19M steps**; BigInt `-x`: **14.25 ms / 80.5 MB**; BigInt `a / b`: **39.62 ms / 81.4 MB** | Per-repeat `extend`+`checkpoint`; O(N×M) × 2 linear span scan; full `Vec<u32>` copy on sign flip; full Knuth division for `f64` |

## Overlap with the 300-program Xipkit suite and PR #1535

Several findings directly explain the largest remaining non-model hotspots in the
300-program Xipkit suite ([array-loops/suite.csv](../array-loops/suite.csv)):

- `program/class_stack` (`6.84 ms`, `1,413,337` steps for 820 pushes + 820 pops):
  ~95% of its steps come from `objects::Data::map` scanning `@values: array<int>`
  on every push and pop (`VIBE-284`).
- `program/rewrite_date` (`12.89 ms`, #1 slowest non-model), `program/multiline`
  (`11.96 ms`, #2), and `program/token_union` (`9.54 ms`, #3): all hit the
  unaccelerated PikeVM + double full-text scan in `scan`/`replace_all` (`VIBE-294`).
- `program/utf8_positions` (`7.64 ms`, `2.32M` steps for 180 `text.index` calls):
  hits repeated `ops::runes` + `rune_offset` scans from byte 0 (`VIBE-293`).
- `app/close_books` (`11.06 ms`), `app/fulfillment` (`5.06 ms`), and `app/triage`
  (`6.05 ms`): combine classes (`@ivar`), `rescue` blocks, and `.uniq`.

**Checked against open PR #1535 (`867368fe`):**
- PR #1535 already fixes `at_max` depth rescanning in `Hash::remove`, single-key
  hash index repair (avoiding index reallocation, though ordered element shifting
  and exact-`len` shrink hysteresis remain), nested `Address` path detachment,
  and regex `MatchData` context sharing. None of those are re-claimed above.
- PR #1535 preserves `let can_move = bindings.guard.is_none() && !bindings.recover;`
  in `src/address.rs`, so the `begin ... rescue` CoW disablement (`VIBE-285`)
  still applies on top of PR #1535.

## Detailed findings

### 1. Container summary flags (`VIBE-284`)

At the audit revision, arrays and hashes tracked nesting depth and the number
of deepest children. They lacked a summary of class instances, callables and
mutable state in their descendants. Three runtime checks walked entire
containers on every access.

- **`objects::Data::map`** ([src/objects.rs:520-567](../../src/objects.rs#L520-L567)):
  runs on every ivar read (`get_slot`), address read (`address_slot`), and ivar
  write (`set_slot`). For `@items: array<int>`, every `@items.fetch(i)` walks all
  N elements (`10.34 ms` vs `0.092 ms` local — **112×**). For `@items: array<Node>`,
  `MapFrame::assign` clones the entire N-element array on **every read** (`32.88 ms`,
  `76.28 MB`, `1,055,805` allocations for 1,024 reads).
- **`exports::check`** ([src/exports.rs:82-157](../../src/exports.rs#L82-L157),
  [src/vm.rs:3611-3645](../../src/vm.rs#L3611-L3645)): whenever any capability or
  `require` sets `ctx.has_exports = true`, every `Op::Mutate`/`Index`/`Method`
  whose result is not statically `plain` walks the entire container. Pushing
  4,096 ints into `out: array<any>` jumps from `0.257 ms` (`45k` steps) to
  `25.87 ms` (`8.44M` steps — **101×**) even when the bound capability is never called.
- **Host-call snapshotting** ([src/vm/programs/snapshots.rs:88-177](../../src/vm/programs/snapshots.rs#L88-L177),
  [src/value/import.rs:149-236](../../src/value/import.rs#L149-L236)): every host
  call walks arguments in `materialize`, refuses to share `owned_by(ctx)`
  containers in `import_value(rooted: true)` (deep-copying every immutable array
  and rebuilding every hash table), and walks again in `seal`. Passing a 4,096-int
  array to `host.next(arr)` 500 times takes `18.18 ms` and requests `98.86 MB`
  versus `0.257 ms` / `130 KB` for a scalar (**71×** slower, **760×** bytes).

#### VIBE-284 results

The [summary](../../src/value/summary.rs) uses a byte of array padding and
shares the hash object byte. Both headers remain 72 bytes on Apple M4.
Writers combine child summaries during depth accounting. Removing an element
can leave a conservative summary until the next rebuild. Only immutable
subtrees already charged to the current call can share snapshot storage.

Against `4746ff56`, the step counts below include the script and its setup.
All 62 [runtime cases](cases.json) and [class_stack](../xipkit/program/class_stack.vibe)
produced matching result digests.

| Case | Steps before | Steps after | Requested bytes before | Requested bytes after |
| --- | ---: | ---: | ---: | ---: |
| `ivar-array-int-read-2048` | 4,227,115 | 30,763 | 200,456 | 69,320 |
| `ivar-array-int-push-2048` | 2,120,744 | 22,568 | 201,888 | 70,688 |
| `any-array-push-with-cap-4096` | 8,444,058 | 49,306 | 203,489 | 137,937 |
| `host-call-array-500x4096` | 9,250,349 | 33,349 | 98,897,257 | 261,257 |
| `program/class_stack` | 730,259 | 57,859 | 345,960 | 240,936 |

With only the summary optimization, `ivar-array-node-read-1024` took
2,417,898 steps and requested 76,329,568 bytes. Reading the whole array
promotes each instance to an external GC root. [VIBE-304](#reading-one-element-of-an-instance-array-field-vibe-304)
avoids promoting the siblings on direct element reads.

### 2. Copy-on-write killers (`VIBE-285`, `VIBE-286`)

Even after PR #1534 and PR #1535, four common patterns break `Arc::strong_count == 1`
or bypass `try_append_in_place` and fall back to O(N²) copying:

- **Active `begin ... rescue` / `ensure` anywhere on the call stack**
  ([src/address.rs:548-562](../../src/address.rs#L548-L562),
  [src/vm/simple.rs:857](../../src/vm/simple.rs#L857)): `recover` is
  `!storage.handlers.data.is_empty()` globally, so wrapping `main` in a top-level
  `begin ... rescue` forces every `out << i`, `arr[i] = v`, and `h[k] = v` in
  every callee to copy the full container (`18.97 ms / 134.58 MB` vs `0.257 ms / 133 KB`
  — **74×** slower, **1,009×** bytes).
- **`Op::BlockArg` pinning block arguments on the operand stack**
  ([src/vm.rs:5382-5414](../../src/vm.rs#L5382-L5414),
  [src/vm/simple.rs:303-325](../../src/vm/simple.rs#L303-L325)): `Op::BlockArg`
  clones the accumulator into the block local without clearing the stack slot,
  defeating `accumulator.take()` in `reduce` (`19.91 ms / 134.58 MB` for arrays,
  `34.15 MB` vs `32.4 KB` for strings).
- **`loops::discarded` missing `if`/`case`/`begin` and nested loops**
  ([src/bytecode/loops.rs:6-36](../../src/bytecode/loops.rs#L6-L36)): putting
  `for i in 0...4096; out << i; end` inside `if true ... end` or an outer `for`
  loop leaves `unused = false` and keeps `LoopState::last` alive across
  iterations (`19.45–20.11 ms / 134.58 MB` — **76–78×** slower, **1,009×** bytes).
- **Non-local compound `+=`, `String#concat`, and self-interpolation**
  ([src/bytecode.rs:2849-2974](../../src/bytecode.rs#L2849-L2974),
  [src/bytecode/namespaces.rs:327-348](../../src/bytecode/namespaces.rs#L327-L348),
  [src/text/basic.rs:108-134](../../src/text/basic.rs#L108-L134),
  [src/text.rs:29-34](../../src/text.rs#L29-L34)): `h["buf"] += "a"`, `@s += "a"`,
  and `s = s.concat("a")` allocate `34.15 MB` for 8,192 bytes (**1,055×** vs
  local `s += "a"` at `32.4 KB`); `s = "#{s}a"` allocates `101.23 MB` (**3,126×**).

### 3. Class type checking, GC scaling, and host boundaries (`VIBE-287`, `VIBE-288`)

- **`Type::unproven()` for `TypeKind::Named`**
  ([src/types.rs:185-198](../../src/types.rs#L185-L198)): marks every user `class`
  (and every `array<Class>` / `hash<K, Class>`) as needing runtime validation,
  re-walking all N elements on every call (`34.49 ms / 8.72M steps` vs `0.229 ms / 49.2k`
  for `array<int>` — **151×**), blocking CoW on `@items << node`, and running
  linear `resolve_type` scans ([src/vm.rs:4166-4306](../../src/vm.rs#L4166-L4306))
  on scalar `Class` calls/returns.
- **Fixed GC threshold 32** ([src/objects.rs:368-370](../../src/objects.rs#L368-L370)):
  triggers a full-heap mark-and-sweep every 32 allocations regardless of live
  count (`1024 → 4096 → 8192` live `Node`s jumps steps `73k → 883k → 3.34M`).
- **Host-boundary DAG blowup and `O(M²)` instance dedup**
  ([src/value/import.rs:149-236](../../src/value/import.rs#L149-L236),
  [src/vm/programs/snapshots.rs:21-86](../../src/vm/programs/snapshots.rs#L21-L86),
  [src/objects.rs:835-877](../../src/objects.rs#L835-L877),
  [src/vm/programs.rs:494-505](../../src/vm/programs.rs#L494-L505)): shared
  immutable DAGs expand `O(2^d)` (`depth 14 → 16` jumps `2.65 → 11.38 ms` and
  `3.68 → 14.69 MB`), and distinct instances deduplicate linearly (`500 → 1000`
  jumps steps `472k → 1.82M`).

### 4. Container capacity, mutators, and set hashing (`VIBE-289`, `VIBE-290`, `VIBE-291`)

- **Memory-quota headroom collapse**
  ([src/value.rs:698-702](../../src/value.rs#L698-L702),
  [src/value/bytes.rs:374-379](../../src/value/bytes.rs#L374-L379)): when doubling
  exceeds remaining quota headroom, capacity drops all the way to exact `+1`
  instead of clamping to available headroom. Under the 64 MiB harness limit,
  200 single-byte appends onto a 24 MB string request **4.824 GB** vs **48 MB**
  at 16 MB (**100×**); 50 pushes onto a 1M-int array with 20 MB live request
  **892.4 MB** vs **77.1 MB**.
- **Shrink hysteresis thrashing**
  ([src/value.rs:730-736](../../src/value.rs#L730-L736),
  [src/hash.rs:539-543](../../src/hash.rs#L539-L543)): shrinking to exact `len`
  at `len < cap / 2` causes two full reallocs per iteration on a net-draining
  `push` + `pop` + `pop` loop (`26.76 ms / 403.15 MB` for 4,096 items).
- **`Array#pop` depth rescan** ([src/value.rs:751-754](../../src/value.rs#L751-L754)):
  `keep_array_range` ignores `at_max` and rescans the full remaining array on
  every `pop` whenever `depth > 1` (`12.71 ms / 8.56M steps` vs `1.44 ms / 181k`).
- **`Array#fill`, `Array#insert` (end), `Array#shift`**
  ([src/mutate.rs:40-84, 145-166](../../src/mutate.rs#L40-L84),
  [src/value.rs:741-746](../../src/value.rs#L741-L746)): `fill` allocates an
  un-sized copy (`84.89 ms / 537.3 MB` for 4k 1-elem fills); `insert(-1, i)`
  copies the full array (`23.84 ms / 134.6 MB`, **93×** slower); `shift` shifts
  all remaining elements left (`14.89 ms / 8.52M steps` for 4k items).
- **100% hash collisions in `sets.rs`**
  ([src/sets.rs:20, 138-170](../../src/sets.rs#L138-L170)): `uniq`/`&`/`-`/`|`
  hash all depth-≥2 arrays/hashes, >32-key hashes, and class instances into one
  bucket (`[[i]]` × 2,000 takes `78.05 ms / 1.024 GB / 2.01M allocs` vs `0.256 ms / 390 KB`
  — **305×** slower, **2,623×** bytes; `Node.new(i)` takes `12.23 ms` — **48×**).

### 5. Timezones, entropy, strings, regex, budget bypasses, and stdlib (`VIBE-292`–`VIBE-296`)

- **Uncached IANA timezones & per-8-byte `getrandom`**
  ([src/time/zone.rs:597-655](../../src/time/zone.rs#L597-L655),
  [src/random.rs:91-131](../../src/random.rs#L91-L131)): `Time.at(..., in: "America/New_York")`
  re-reads and re-parses ~3.5 KB of TZif per call (`12.55 ms / 4.40 MB` vs
  `0.238 ms / 396 KB` for 1,000 calls, and retains 35 MB for 10,000 timestamps);
  unseeded `shuffle` is **49×** slower than seeded (`5.38` vs `0.109 ms`).
- **O(N²) UTF-8 char indexing & offset rescans**
  ([src/sequence.rs:113-178](../../src/sequence.rs#L113-L178),
  [src/text/index.rs:100-128](../../src/text/index.rs#L100-L128),
  [src/ops.rs:843-871, 1067-1076](../../src/ops.rs#L843-L871)): `s.index(",", pos)`
  walks byte-by-byte from 0 even after proving ASCII (`4.86 → 20.15 ms` for
  `2k → 4k` hits); `s[i]` on 4,000 ASCII chars takes `10.86 ms / 8.37M steps`.
- **Regex scaling cliffs**
  ([src/regex/search.rs:80-96, 395-452, 643-757](../../src/regex/search.rs#L395-L452),
  [src/regex/parse.rs:215-224, 414-423, 574-588](../../src/regex/parse.rs#L574-L588),
  [src/regex/substitute.rs:178-198](../../src/regex/substitute.rs#L178-L198)):
  O(K²) `Alt` compilation (`0.575 → 2.27 ms` for `500 → 1000` branches), per-call
  `Search::prepare` zeroing/DFS + `reuse_buffer` exact-capacity thrash,
  unaccelerated PikeVM + double full-text scans (`11.13 ms` on 100 KB capture
  `scan`), and literal `gsub` allocating a KMP `Buffer` on every match (`100,015`
  allocs for 50k hits). See the [search follow-up](regex-search.md) for
  paired measurements on shannon and the memory cost of growing results.
- **Uncharged O(N²) budget-bypass cliffs**
  ([src/format/render.rs:199-203](../../src/format/render.rs#L199-L203),
  [src/json/parser.rs:497-508](../../src/json/parser.rs#L497-L508),
  [src/json/records.rs:250-303](../../src/json/records.rs#L250-L303)): unclosed
  `%[` in `format`/`%` scans to EOF with zero step charges (`102.27 ms` on only
  `61.9k` steps); duplicate scalar keys in `JSON.parse_as` trigger 24,576-iter
  uncharged `Records::discard_unused` loops (`86.56 ms` on only `37.5k` steps).
- **Stdlib fast paths**
  ([src/text/transform.rs:188-193](../../src/text/transform.rs#L188-L193),
  [src/text/charset.rs:123-225](../../src/text/charset.rs#L123-L225),
  [src/integer.rs:641-645, 697-764](../../src/integer.rs#L641-L645)): `ljust(200k)`
  is **84×** slower than `" " * 199999` (`0.919` vs `0.011 ms`); 62-char `tr`
  runs O(N×M) × 2 passes (`9.52 ms / 6.19M steps`); BigInt `-x` copies all words
  instead of sharing `Arc` (`14.25 ms / 80.5 MB`); BigInt `a / b` runs full Knuth
  division instead of a 128-bit top-word fast path (`39.62 ms / 81.4 MB`).

### Secondary embedding-only items noted (not ticketed separately)

- **`BoundMethod` retention linear scans & `capabilities::bind` O(C²)**
  ([src/capability.rs:640-691](../../src/capability.rs#L640-L691),
  [src/vm/capabilities.rs:49-96, 218-225](../../src/vm/capabilities.rs#L218-L225)):
  calling a registered `HostMethod` re-imports and linearly scans `ctx.host_roots`
  every call (`O(K·R)`).
- **5 ms polling timer loop on suspended/queued async tasks**
  ([src/vm/asynchronous.rs:714-725, 859-893](../../src/vm/asynchronous.rs#L859-L893),
  [src/asynchronous.rs:107-129](../../src/asynchronous.rs#L107-L129)): wakes
  every suspended async host call 200 times/sec instead of using `tokio::sync::Notify`.

## Measurement and reproduction

Captured on `master` at `59185d86`, Apple M4, macOS 27.2.1 (`26B131`),
`rustc 1.100.0` (LLVM 23.1.5), default SIMD release build with thin LTO and
one codegen unit. Timings are medians of 5 runs of [cases.json](cases.json)
using `examples/compare` (64 MiB memory limit, 50M step limit, accounting
enabled); allocation counts and requested bytes come from a separate
`--features allocation-stats` release build (`iterations = 1`).

```sh
cases=benchmarks/runtime-10x/cases.json
cargo build --locked --release --example compare
target/release/examples/compare "$cases" 0 validate
target/release/examples/compare "$cases" 0 timing
cargo build --locked --release --features allocation-stats --example compare
target/release/examples/compare "$cases" 1 alloc
```

## Reading one element of an instance array field (VIBE-304)

An integer literal or an integer already bound in the current frame can
feed directly into `@items[i]` or a built-in `@items.fetch(i)`. The VM
promotes the selected value and its descendants while the heap is locked.
An index expression that calls script code can replace the field before
selection, so it still needs the original array and all its roots.

The table compares `4746ff56` with `f55264f9` on Apple M4, Rust 1.98.1,
release SIMD. Each call constructs N nodes and reads N elements. Times are
medians of seven paired rounds alternating build order. Allocation counts
come from separate `allocation-stats` builds. The full-array control saves
the field in a local on each iteration. All three forms returned the same
sum and retained zero bytes at every size.

| N | Read | Steps before → after | Allocations before → after | ms before → after |
| ---: | --- | ---: | ---: | ---: |
| 64 | `fetch` | 12,842 → 3,690 | 4,592 → 368 | 0.156 → 0.042 |
| 64 | `[]` | 13,866 → 4,714 | 4,848 → 624 | 0.171 → 0.058 |
| 64 | Full array | 13,100 → 13,100 | 4,593 → 4,593 | 0.153 → 0.154 |
| 256 | `fetch` | 162,082 → 14,882 | 67,382 → 1,334 | 2.014 → 0.150 |
| 256 | `[]` | 166,178 → 18,978 | 68,406 → 2,358 | 2.100 → 0.218 |
| 256 | Full array | 163,108 → 163,108 | 67,383 → 67,383 | 1.991 → 2.010 |
| 1,024 | `fetch` | 2,417,898 → 59,626 | 1,055,804 → 5,180 | 36.241 → 0.601 |
| 1,024 | `[]` | 2,434,282 → 76,010 | 1,059,900 → 9,276 | 34.541 → 0.880 |
| 1,024 | Full array | 2,421,996 → 2,421,996 | 1,055,805 → 1,055,805 | 34.528 → 32.821 |
| 2,048 | `fetch` | 9,554,414 → 119,278 | 4,208,703 → 10,303 | 131.812 → 1.171 |
| 2,048 | `[]` | 9,587,182 → 152,046 | 4,216,895 → 18,495 | 131.466 → 1.794 |
| 2,048 | Full array | 9,562,608 → 9,562,608 | 4,208,704 → 4,208,704 | 130.443 → 127.928 |

To reproduce, start with `ivar-array-node-read-1024` in [cases.json](cases.json)
and replace both range limits with N. For indexing, replace `@items.fetch(i)`
with `@items[i].as(Node)`. For the control, insert `all = @items` inside the
loop and use `all.fetch(i)`. Run the commands above with 32, 8, 2 and 2
timing iterations respectively and a single iteration for allocations.
