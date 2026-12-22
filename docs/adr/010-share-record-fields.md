# ADR-010: Share field names only on stable records

## Status

Proposed · 2026-12-22 · VIBE-324

## Decision

We will keep the current VM layout until we can measure ordered access
without a contiguous slice of pairs. For repeated records, we propose one
shared, ordered list of names and a single allocation per row of values.
Value updates keep the names. The first change to the keys or their order
builds the resulting ordinary map once. That map stays a map.

## Context

[Records](../vm.md#records) already share the backing bytes of many names.
Each hash still carries a 16-byte key slot beside each 16-byte value. On
64-bit Linux, the header and reference counts cost another 88 bytes. A
distinct literal reserves exactly its width. An untyped JSON object usually
starts with room for eight pairs, even for two fields. At 16 entries the VM
also builds an index.

[The prototype](../../benchmarks/shared-records/README.md) measured the
following retained charges, including the outer array and all descriptions.

| VIBE-316 input | Pairs | Shared fields | Reduction |
| --- | ---: | ---: | ---: |
| 10,000 four-field literals | 2,422,232 B | 1,542,352 B | 36% |
| 10,000 eight-field literals | 3,702,232 B | 2,182,416 B | 41% |
| 49,731-byte JSON document | 424,570 B | 252,442 B | 41% |

JSON fell from 8.54 to 5.08 times its input. All 400 product names together
cost 54,690 bytes. Even removing their entire heap cost leaves 197,752 bytes
(3.98 times the input). Compact strings alone cannot close the gap to the
2–3 times estimate on this document. The 400 two-element tag arrays account
for 86,400 bytes.

The isolated builder took 54% less time for four fields and 65% less for
eight. Parsing and dropping the JSON took 1.4% longer in paired trials.
Building pairs and converting at the closing brace still pays for duplicate
scans and temporary allocation. The smallest API document took 9.6% longer.
The evidence supports sharing for memory savings. Faster parsing remains
unproven.

## Representation and admission

The prototype uses safe Rust and one sized `Arc` per row. It keeps the
16-byte slot and includes space for depth, the deepest-child count, summary,
charge and iterative destruction. The row costs `64 + 16n` bytes for `n`
fields. A description costs `56 + 16n` bytes once. A solitary literal thus
costs 32 bytes more than a pair hash. With two live rows the saving is
`16n − 8` bytes before site bookkeeping.

* **Literals.** A call can keep a lazy slot per repeated, statically distinct
  literal site below 16 fields, like the VM's shared strings. The program
  bounds the number of sites. Avoid single-use sites. Charge any slot table
  as well as the names.
* **JSON.** Use the final sequence of decoded keys, in insertion order.
  Duplicate keys replace the value at the original position. A sorted type
  signature, a hash of the names or an address cannot establish identity.
  The probe remembers one candidate per width from 1 through 15. Only
  inline keys qualify. The first occurrence stays in pairs. Until a match,
  a new sequence replaces the candidate of that width. The first match
  fixes the description for the rest of the parse. Other orders and long
  names stay in pairs. At most 15 descriptions can be admitted even if every
  attacker-chosen shape occurs twice.
* **Maps.** Empty and incrementally built maps, indexed hashes, protected
  records and objects with special lookup rules keep their current paths.
  There is no promotion during mutation. A transition table for every
  prefix of a growing map would add work and retain attacker-controlled keys.

## Consequences

* **Mutation.** Preserve the original lookup order, byte comparisons and
  logical step charges. A shared row copies only its values on write. A new
  key appends, a removed key leaves the survivors in order, and a missing
  deletion does nothing. Prepare the final capacity, index, depth and summary
  before publishing. A batch removal or merge needs one conversion. On
  allocation failure, interruption or a failed guard, every alias must still
  observe its old value. Conversion temporarily needs both representations.
  In the four-field insertion probe, peak usage grew from 472 to 592 bytes.
  Of 300 traced programs, only `feed_rekey` structurally edited a candidate.
  There is little evidence here to justify repeated layout transitions.
* **Accounting.** Reserve the real header and capacity before allocation.
  Count each shared allocation once until its last owner drops. The parser
  releases its cache on success and failure. Never share a descriptor across
  ledgers. Follow [import ownership](../../src/value/import.rs) for foreign
  values, including rooted snapshots used in [publication](../../src/vm/publication.rs).
  Rebuild names in the receiving call. A host may keep the source alive.
  Memory limits can admit more rows when storage shrinks, and can fail
  earlier at a conversion peak.
* **Integration.** [Value::as_hash](../../src/value.rs) exposes a contiguous
  slice of pairs. Split storage cannot supply that borrow. First introduce
  ordered entry, key and value accessors with the current storage. Migrate
  callers including the writer, iteration, imports, equality, detached
  updates and nonrecursive destruction. Rebuilding a hidden pair slice on
  reads would undo the saving and could allocate after quota exhaustion.
* **Adoption.** Before changing the VM, measure that API on the full suite
  and isolate field iteration and serialization. Compare direct construction
  with the probe's conversion at object close. Check both scanner modes,
  typed parsing, deep destruction, cross-call lifetimes and the golden
  quota boundaries. Audit changed memory counters individually. Keep the
  indexed map's size and numeric workloads under their existing gates.

The [sandbox constraints](006-slim-language-for-predictable-sandboxing.md)
and [structural type rules](007-static-types.md) still apply. Column storage
would need a separate answer for scripts that keep and independently update
one row after dropping its parent array.
