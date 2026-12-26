# The typed VM

Static types are always on (ADR-007), so the compiler knows the type of every value, and the VM uses that knowledge: it skips runtime checks the checker has proven, binds builtin members and script methods to receivers whose type is known, runs blocks without allocating, and shares the keys of records. Behavior is unchanged in every case: the golden corpora record the same observations before and after. Step counts drop only where the VM no longer executes an instruction or a check, and each such change re-recorded the counters (see [the counter log](../tests/golden/README.md#counter-log)).

This page describes the design. The implementation is in `src/bytecode.rs`, `src/vm.rs`, `src/vm/simple.rs`, `src/members/direct.rs`, `src/records.rs` and `src/value/import.rs`, with the checker's side in `src/typing.rs` (`Facts`) and `src/typing/construction.rs`.

## Proven checks

A typed boundary between two well-typed parts of a program is proven when it compiles (ADR-007), so the VM does not check it again:

- the arguments of a call from script code to a script function, method, block or required file's function;
- the result of a function or class method;
- the value stored in a typed local, a `yield` argument and a block's result.

A function whose parameters are all required and positional has a *proven start*: the instruction after its prologue's parameter checks. A call from script code binds its arguments straight into the parameter slots and starts there, without building an argument list; this is most of what made calls three times faster.

The runtime keeps a check where it does more than the checker proves (`Type::unproven`):

- **Host entry.** Arguments to `Script::call`, declared globals and capabilities, `JSON.parse_as`, `as` casts and capability results are dynamic data. The entry call checks every argument against its parameter's type. When the function has a proven start, it binds the host's arguments directly and checks each as its prologue's `Bind` instruction would, reporting a mismatch at the same place; otherwise it runs the prologue.
- **Named types.** A type that names a class or enum resolves at runtime, and an enum parameter turns a symbol literal into its member, so the check is a conversion.
- **Hash key types.** The checker admits a hash type whose key type no string satisfies, such as `hash<int, any>`, which only the runtime rejects.
- **Instance method results, in some classes.** A property that is not assigned yet reads as `nil` whatever its declared type. The checker proves a class safe when `initialize` assigns every property without a default before any method can read it: no call on `self` while a property is unassigned reaches a method that reads it, directly or through the methods it calls on `self`, and `self` is not passed on until they are all assigned (`src/typing/construction.rs`). It reports a class with `initialize` that does any of these (V0205), so every such class that compiles is proven. It does not report a class with no `initialize` whose properties a setter assigns; its instance methods and accessors keep the result check, which turns the `nil` into a type error where it surfaces.

An instance variable write is proven too when the class declares the variable's type, as the runtime would find it, and the type names no class or enum (`Program::prove_instance_variables`); the runtime then neither looks the type up by scanning the class's methods nor checks the value. Property setters keep their parameter check.

## Capabilities

A glue service binds capabilities on every call, and a value that holds a host method or an exported function must not escape as data. With a capability or required module bound, the VM scanned every index, member and function call result, argument, block parameter, `for` element, iterated element and return value for them, walking the whole value each time: reading a record of a JSON document scanned the record, iterating an array scanned each element, and returning a document scanned it again.

Only a value whose static type involves `any`, a capability or a required module can hold one. The checker records per expression and per block whether the type is *plain* (`Facts::plain`), and the compiler marks the instructions whose value is (`Function::plain_values`, `Function::plain_inputs`), so the VM skips their scan. The scan stays at host entry, on capability results and wherever the type could hold a callable.

Binding a capability also creates the call's root bindings, which can stand for a local no slot binds. The simple loop used to decline every instruction once any existed; it now declines only a local whose resolved slot is unbound while bindings or host globals exist, the one case they can affect.

## Direct builtin calls

A member call dispatched by name at runtime: calls to members that can iterate, such as `fetch` and `include?`, built an argument list and passed through the iteration, capability, export and keyword checks, and every call then probed about twenty member tables, twice, before reaching the builtin.

The checker records the static base type of each member call's receiver when it has exactly one: `hash` (dictionaries and shapes), `array` (arrays and tuples), `string`, `int` or `float`. When that base serves the member called, with no block, splat or keywords, the compiler emits `Op::Direct` instead of the general call sequence. `members::direct::serves` lists the members: `length`, `empty?`, `fetch`, `key?`, `value?`, `keys`, `values`, `first`, `last`, `sum`, `join`, `include?`, `start_with?`, `end_with?`, `bytesize`, `abs`, `even?` and `odd?`.

`Op::Direct` checks the receiver's runtime kind first. A big integer, a host object, whose fields take precedence over hash members, or a rescued error or match data takes the dynamic path exactly as before. A unit test compares every direct member with dynamic dispatch on well-typed arguments, including the steps and bytes each charges.

Receivers typed `any` or a union keep the dynamic path.

Array updates, `push`, `pop`, `shift`, `prepend`, `insert` and `<<`, go straight to the update (`members::direct::update`) instead of probing every member table by name, and the simple loop runs them, with index stores, for arrays and hashes whose root needs no type guard.

A call of a script method whose receiver the checker proves is always an instance of one class the program declares compiles to `Op::MethodOf` ahead of the dynamic call. It checks that the receiver is an instance of that class, as every method call does, and calls the method without looking it up by name; any other receiver falls through to the dynamic call, which also enforces visibility.

## Calls and blocks

Calls pass their arguments without temporary lists wherever the callee binds them directly: a call to a script function (`Op::Call`), a call with a block and plain arguments (`Op::CallBlock`), and a method call on an instance or namespace all enter from the operand stack. Only a callee with defaults, keywords or a rest parameter, or a call with a splat or keywords, builds an argument list.

A block's arguments stay on the operand stack, below its own values, instead of in a list the block's frame owned; `BlockArg` reads them there. The simple loop runs block prologues (`Shadow`, `BlockArg`) and follows captured locals out to the frame that binds them, charging each frame it passes as the general path does. Frames are 32 bytes smaller as a result.

Class variable and internal environment writes copy the variable's name into a field key only when the variable is new.

### Who drives a block

For a builtin such as `[1, 2].map { |n| n + 1 }`, the VM drives the iteration. A `FrameCode::PooledIteration` frame uses a slot in the two-entry pool for common array and numeric iterators. A `FrameCode::Iteration` frame uses the iteration stack for deeper calls and for drivers such as hash and text iteration. On each yield the VM enters the block above the iterator frame. When the block returns, the driver consumes its value and decides whether to yield again. Nested iterators can therefore suspend and resume entirely within the VM.

For a [host capability](capabilities.md), the callback decides when and how often to invoke its block through `HostCall::call_block` or `AsyncHostCall::call_block`. Each invocation saves the frame and handler depths in a `BlockBoundary` before importing arguments. The synchronous driver runs back to that frame depth. The async runner carries the boundary across suspensions, including when a synchronous callback lends it a block. Both keep the imported arguments charged until `Run::finish_block` releases them, snapshots the result or prepares the error, and restores the caller's state.

`next` gives the callback a value and leaves it free to call the block again. A `break` ends the receiving call, and a nonlocal `return` exits the defining function. The VM keeps either transfer pending even if the callback ignores the control-flow error. Both drivers use the invocation's existing limits, cancellation token and deadline.

## Instance field slots

Each class has a compiled slot layout (`Program::field_layouts`) covering typed instance variables, properties, getters, setters and instance parameters. `InstanceField`, `InstanceStore`, `InstanceAddress` and `BindField` carry slot numbers. Reads, writes and addressed collection updates use those slots directly; named types and setters retain their existing boundary checks.

An instance stores values in a metered slot buffer that grows through its highest assigned slot; gaps are initialized in bounded, charged chunks. Its slots also link the fields in first-write order: declaration order does not determine export or traversal order. An unassigned slot is distinct from an assigned `nil`, reads as `nil`, and stays absent from dynamic field enumeration. Replacing a value leaves its position unchanged. Imports, snapshots, equality, printing and inspection retain their previous behavior, and GC follows the same ordered field values. Internal environment objects continue to use ordinary named fields. The class layout stays with compiled code, alongside its existing field types.

## Records

A shape's runtime value, a record, is an ordinary hash. It keeps insertion order, and converts to `hash<string, V>`, crosses host boundaries, serializes to JSON, compares, iterates and prints as any hash does, with the same accounting. Records are compact because their keys share storage:

- Every string and symbol literal of a program takes a slot, one per distinct text (`Program::shared`). A call imports a slot on its first use and shares that value afterwards (`Op::Shared`), charging the step an import charges each time. Every record a literal builds, and every key a literal indexes it with, holds the same strings. The table costs 16 bytes per distinct literal a call evaluates.
- A record `{ id: i, name: "row", active: b }` built in a loop took about 630 bytes, most of them copies of its keys; it now takes about 225. Records hold no per-record hash table below 16 fields, as before.

Field positions are not fixed at compile time. Shape types are structural and order-free, so the checker interns their fields sorted by name, while a record's insertion order is observable and depends on how it was built: a literal's order, a JSON document's, or a host's. A lookup with a literal key compares the record's keys in order, and with shared keys the comparisons are short.

Literal string reads use `IndexLiteral`: a plain hash borrows the key's compiled bytes, avoiding the shared-literal import, temporary operand and separate instruction. Lookup still respects the actual record's order, using inline fixed-width slot comparisons for short keys and a pointer-equality fast path in `bytes_equal` for shared heap keys while preserving `work_bytes` accounting. Instances, tagged hashes and host objects keep general indexing, and results whose types can contain callables keep the export check.

Hash literals whose compile-time keys are all distinct and below the 16-entry index threshold emit `Extended::Hash(n, true)` and run via an outlined helper from `simple::run`, collecting entries directly into an exact-capacity buffer without duplicate-key scans while keeping per-entry charges and depth checks. Duplicate-key and wider literals keep `Hash::insert`.

Records a host passes in share their keys as well. An import keeps the keys it copies from small hashes, under 16 entries, in a table of 64 slots by a hash of their bytes, and the records after the first reuse them; a JSON-shaped argument of 256 records of four fields held 1,024 key copies, half of the call's tracked memory. Dictionaries do not use the table, since their keys do not repeat.

`records::Fields` is the hook for building records outside the VM. For documents of at least 2 KiB, `JSON.parse_as(raw, shape)` imports names lazily at their first occurrence and shares them across records, including nested shapes and `array<shape>`. Sixteen inline tables of eight names bound sharing metadata without allocating tracked storage; additional names use the ordinary key cache. Required closed shapes reserve their declared field count at the first insertion; optional fields and open-shape extras keep ordinary hash growth. Smaller documents skip schema tables and use ordinary hash growth. The type selects storage and shared names, never field positions: source order, duplicate replacement, equality, iteration, printing and JSON serialization use the ordinary hash implementation.

## Fixed memory

A call's fixed memory was mostly the VM's control stacks, since a buffer's first growth reserves eight elements: 2,496 bytes of frames, 1,664 of pending argument lists and 4,352 for a first iteration. A buffer of elements over 128 bytes now starts at four, which covers almost every call.

A frame was 312 bytes and carried three buffers of its own: its loops, its pending calls' arguments and its parameter binding. They are now stacks shared by the call (`Storage::loops`, `Storage::arguments`, `Storage::parameters`), and a frame records where its part starts; its indexes and enclosing frames are 32 bits. A frame is 136 bytes, so a call's four reserved frames take 544 bytes, and a trivial call peaks at 968 bytes instead of about 1,700.

A compiled script keeps its instructions between calls. An instruction is 16 bytes instead of 40: sources are at most 8 MiB, so every slot, jump target and table index fits in 32 bits, an operator is a byte naming its spelling, a receiver rule packs into its member's name index, and the rare `raise` class and destructuring selections sit in tables on the program. A script such as the `glue_orders` benchmark keeps about 11 KB after compiling instead of 14 KB. The first compilation in a process also builds the builtin signature tables, about 470 KB that every later compilation shares.

A trivial call's memory is now mostly its four frames. Iteration previously reserved four 544-byte states, or 2,176 bytes, regardless of which driver was active. Round 3 boxed individual drivers, with a 480-byte common driver and eight 16-byte handles. Common array and numeric methods now use a compact driver without the hash, window and grouping buffers. The first two nesting levels share one charged, two-slot arena; deeper levels use individual boxes. The pool is one optional pointer, so calls without iteration need no arena buffer. Its box, including both slots and its reservation, is 320 bytes on 64-bit targets. Finishing an inner iteration drops its values and output buffers immediately, leaving its arena slot available to the next iteration. Finishing or unwinding the last arena driver releases the arena itself. Text, sorting, hash and regex drivers reserve their own boxed state, and `loop` needs only its inline waiting flag.

The common driver keeps endpoints and strides in 64 bits, but computes range lengths and stepping arithmetic in 128 bits, preserving the full integer range. Pattern matching and aggregation share one value slot because no method uses both.

## Regex literals

A regex literal keeps compiled immutable code with its script. Ordinary host
compilation builds the literal once and records pattern errors without raising
them; evaluation reports the same error at the literal's source location.
Every evaluation imports a separately charged view of the source, expanded
pattern, code header and full instruction/class/name capacities. The code is
shared through `Arc`, and no cached value retains a call's memory budget.
Compilation inside an invocation, such as a cold required file, defers this work
until the literal is first evaluated under that invocation's limits. It then
caches an uncharged view. Quota, deadline and cancellation failures are never
cached, and a cache hit still checks interruption before importing its storage.

Dynamic string patterns keep their existing compilation path. They would need a
separate bounded cache with operation-specific errors and capacity charges;
literal caching introduces no global pattern cache.

## Match context and character offsets

A match stays a protected seven-field object. Its `pre_match` and
`post_match` strings can refer to the input allocation directly. The
existing string handle has six spare bytes for two absolute 24-bit byte
offsets. A view of a view still points directly to the original buffer.
The all-zero bounds mean the full allocation. Values stay 16 bytes.

Sharing requires a window of at least 4 KiB and an input capacity at most
twice its length plus 14 bytes (a short delimiter). Smaller windows and
unrepresentable ranges use the normal copy path. A call pays for the
backing allocation while any view is live. Returning just one side can
therefore retain more than a detached copy. Passing that view to another
execution copies only its visible bytes. Appending to a view also copies.

Each match counts the characters in a long prefix before the match once. Counting
the rest of the span through the end of the match also proves whether one
byte equals one character throughout that span. If so, every capture offset
is a subtraction and addition. Other inputs use the existing rune counter
for each offset from the shared boundary. Captures and the whole-match
string keep their existing copy rules.

## Deleting an ordered hash entry

The ordered buffer keeps its public order. Each bounded rotation shifts a
run of entries left and moves the deleted entry toward the end. The VM
still charges a step for each entry moved.

When the existing index is private and already the right size, a single
pass renumbers the surviving positions and finds the empty bucket. Only
the following collision cluster needs key hashes. An entry moves into
the gap when that bucket lies on the path from its home to its current
slot, including when the path wraps around the end of the table. The first
empty bucket ends the repair. A shared or resized table takes the normal
rebuild path. The ordered entries and buckets still require linear work.

## Nested writes

A pending write keeps each parent and its selected key until the arguments
finish evaluating. For `groups[key] << item`, both the hash entry and the
receiver point at the array. Keeping both live through the update forces a
copy on every append.

When the receiver contains more than one unit of copy work (64 bytes), the
VM can release the redundant references from the root down. It stops at the
first shared parent. A pending write to the same root, a type guard or a
recovery handler keeps the original path intact. Smaller receivers keep the
exact-sized copy to avoid retaining spare slots.

Each detached slot temporarily holds nil. The owning parent stays private
and keeps its original depth. As the VM puts the path back together from
the leaf up, it uses the child's previous depth to update the parent's
maximum depth and the count of children at that maximum.

## In-place compound addition and string concatenation

Compound `+=` extends the existing in-place path beyond untyped non-file
locals to index/member addresses (`AddressAdd`), instance and namespace
bindings (`InstanceAdd`, `NamespaceAdd`), host globals (`GlobalAdd`), and
required-file or host root bindings. Each target borrows the destination slot
after evaluating the right-hand side and leaves the previous value intact if
addition, runtime type validation, or depth enforcement fails. `String#concat`
reuses a uniquely owned receiver buffer directly (and `ConcatStore` moves a
local, global, or file-local receiver into the slot before appending), while
leading self-interpolation (`s = "#{s}..."`) appends onto the existing buffer
via `TextPrefix` and `TextStore` when aliasing and guards allow it.

## Array loop tails

For a loop whose result is discarded or whose expression returns its
iterable, the VM drops each body result immediately. Keeping the previous
result in the loop state made an array appear shared on the next iteration.
A loop ending in `out.push(i)` copied all previous elements on every push.
A loop that returns the last body value still keeps it. Saved snapshots,
recovery state and other live references still force copy-on-write.

Unique arrays grow geometrically. For a final `out << item` in a discarded
`for` loop, growth stops at the required length plus one slot per remaining
iteration. If doubling exceeds the remaining memory budget, growth steps
halfway from the required length to the available headroom (falling back to
exact capacity once headroom reaches the required length), avoiding +1-slot
reallocation collapse without consuming the entire remaining quota. If a later
larger append does not fit alongside existing speculative slack, the buffer
reclaims its own slack to exact length before reserving. Uniquely
owned arrays and hashes shrink only once their length drops below one quarter
of capacity, avoiding grow/shrink thrashing on alternating pushes and pops;
arrays that drop below half capacity without shrinking also enable the
completion cleanup walk. Skips and early exits can leave spare slots.
Whenever an append reserves spare slots, it enables the same cleanup walk
as for strings. The walk trims uniquely owned arrays when the temporary
reservation fits, including arrays nested in a returned value.

Uniquely owned array mutators also avoid full copies and O(N) left shifts:
`Array#fill` mutates in place over only `start..end` and updates `depth` and
`at_max` incrementally; `Array#insert` delegates end-inserts to the geometric
push path, reuses front slack when prepending, and shifts in place when spare
capacity is available; and `Heap<Value>` carries a `head: usize` offset (72
bytes on 64-bit targets, 88-byte header reservation) so `Array#shift` drops
removed elements immediately and advances `head` in O(1), compacting in place
only when appends exhaust tail capacity or during completion cleanup.

## Copy-on-write string appends

String concatenation (`+` and `AddStore`) reuses its left operand's buffer in
place when it is a uniquely-owned, unshared runtime string charged to the
current call (`Arc::get_mut` succeeds, `shared` is uninitialized, and the
call owns its charge). In-place string append uses amortized doubling
(`new_len.max(old_cap * 2)`) so repeated `s += ...` loops avoid O(N²)
reallocation volume while one-shot concatenations continue to allocate exact
capacity. Whenever doubling would exceed the call's remaining memory headroom,
growth steps halfway from `new_len` to the available headroom (falling back to
exact `new_len` at the quota edge), avoiding +1-byte reallocation collapse
while still failing at the same memory boundary as exact growth. If a later
larger append does not fit alongside existing speculative slack, the buffer
reclaims its own slack before reserving.

Calls that grow a string past exact capacity record a flag on `CallContext` and
shrink uniquely-owned over-provisioned strings back to exact capacity on call
completion (and before escaping into host callbacks or object cleanup). Returned
strings therefore keep exact retained capacity rather than retaining growth
history, while calls that never grow a string pay no completion walk. If a call
completes near its memory limit so the temporary shrink reservation does not
fit, shrinking is skipped without failing the call, leaving that string's
retained capacity at its grown size.

## Typed arithmetic

A typed local can use `AddStore` when its type is proven. For example,
`out += [n]` and `out = out + [n]` can extend the current array in place
if nothing else needs the previous value. When the type still needs a runtime
check or conversion, the VM checks the sum before publishing it to the local.

The checker records when both operands have the same numeric type. Binary operations and fused addition stores carry that proof and skip the dynamic operator-overload probe. Unions and unchecked expressions retain the probe. The arithmetic implementation stays shared: compact integers and floats run inline, while big integers, overflow promotion and other operands use the general operator. Storage tags still matter because an `int` can use either compact or big storage. Scalar three-way comparisons retain their comparison charge and use the existing float total order, including NaN and signed zero.

The simple loop consumes a boolean comparison directly in a following conditional branch or loop test, including the duplicate/branch/pop sequence used by short-circuit expressions. That sequence needs no temporary stack growth: the comparison already removed two operands. Each original instruction still charges separately, preserving its location, quota boundary and checkpoint cadence. Plain block arguments also bind straight to their shadowed slots when the prologue has no intervening check or destructuring. `Op` remains 16 bytes.

## Dispatch layout

Addressed updates use one `Extended` opcode and a separate payload table. A small outlined dispatcher selects a separate non-inlined helper for each update. Their large temporaries stay outside the selector and the hot loop. Decoding these payloads for the general interpreter also stays out of line, so another outlined operation does not add a hot dispatch tag or expand either interpreter's opcode match. The frequent local-address setup stays inline: outlining it added a call on every array update and regressed push loops. Rare local-value reads and abandoned loop-builder cleanup also run outside that frame. Scalar constants retain their import charge while copying directly. The dispatcher uses safe Rust on every architecture.

When importing an array, the value layer charges each run of plain scalars before copying it into reserved space. A single unsafe block performs the bulk copy after checking that the values have no owning payloads and the destination has room.

Machine-code placement can still affect timing. [Round 6](../benchmarks/vm-round-6.md) measures native code size and stack reservation on both architectures, and adds and removes an unused outlined opcode as an M4 layout control. Future changes still need paired measurements; source-level separation alone is not a performance guarantee.

## Accounting

Steps and tracked bytes stay exact and deterministic, and the portable and SIMD builds report the same counters. Limits, cancellation and latched exhaustion behave as before. Counters change only in these ways:

- Removed checks no longer charge their work, and removed instructions (argument lists, prologue checks, receiver preparation of non-hash receivers) and copies (field names) no longer charge their steps.
- Frames are smaller, control stacks start at four elements and calls build fewer argument lists, so peak bytes drop.
- Records a host passes in share their keys, so peak and retained bytes drop where an argument holds several.
- Shared literals lower peak and retained bytes wherever a literal is evaluated more than once, and add 16 bytes per distinct literal.
- Active iteration drivers replace capacity reserved for inactive drivers; nested collection iteration also uses less memory.
- Declared instance fields skip name searches and per-instance key copies. Slot links preserve first-write order and distinguish absent fields from assigned nil.
- Literal record reads remove the key-push instruction and its import work, with no change to lookup order or dynamic-boundary checks.
- Distinct-key hash literals below 16 entries remove duplicate-key scans while retaining per-entry charges, depth checks and exact buffer/header reservations.
- In-place compound `+=` (index/member, ivar/cvar, global, and file targets), `String#concat`, and leading self-interpolation drop redundant buffer copies and temporary-value steps while retaining growth/capacity charges.

The golden README's counter log records each re-recording.
