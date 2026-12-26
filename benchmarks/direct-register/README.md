# Direct register experiment (VIBE-334)

[ADR 010](../../docs/adr/010-register-vm.md) records the decision and results.
Run `python3 benchmarks/direct-register/report.py` to summarize the
[archived samples](samples.json.gz) without building anything.

## Scope

`prepare.py` exports the same revision twice and applies [direct.patch](direct.patch)
only to the second copy. Neither Cargo nor the shipped runtime sees these
patches. No runtime engine selection, translation, JIT, inlining or region cache.

* The checked expression and statement emitters allocate consecutive temporary
  registers. Locals and parameters form a second bank. `Read` and `Literal`
  extend the live prefix at their assigned destination. `Math` consumes two
  adjacent registers in place. `Accumulate` also updates a resolved local.
  `Pair` reads two proven numeric parameters directly. It keeps two continuation
  words for precise source positions and charges each logical read, growing
  the metered buffer at the original boundaries even when no copy is needed.
* A positional script call names a callee, arity and first argument register.
  The callee's frame records that register as the return destination. Entry
  moves the last-use arguments into its own metered local window when the
  parameter layout and entry point are proven. The caller's lower temporaries
  survive recursion. Block arguments precede a block's temporary window.
  The nested-call test checks both destinations, the parameter operation,
  and rejection one byte below the observed compile budget peak.
* The cursor is one optional u32 per active or recycled instruction buffer,
  bounded by syntactic nesting (depth limit 1,024). Suspended compiler tasks
  reserve their actual frame sizes. The patch adds no instruction slots or
  side tables. Instructions stay 16 bytes, and the runtime adds no frame fields
  or new allocations outside the existing charged buffers. Use the metered
  compile API for untrusted inputs. As on the baseline, `compare` times
  `Engine::compile` on trusted sources and meters execution.
* This is partial lowering in one instruction stream. File scopes, prologues,
  dynamic operand layouts, generic operators, collection and host operations,
  handlers and suspension use existing operations. A variable footprint
  invalidates the cursor until the enclosing expression or statement ends.
  Calls there derive the window from arity. Non-proven calls keep the binder,
  and shadowed names still resolve dynamically. There is no separate engine
  to resume. No benchmark program was excluded for lack of support. The
  profiler identifies the cases that only reached shared operations.

## Reproduce

Use Python 3.10+, Git, Rust and a new scratch directory outside any Git
checkout. Each host needs the pinned base and Able's quota fixtures. Run the
targets separately because the runner rewrites `batch.json`.

```sh
set -eu
git fetch origin e98f52b690dcaca96890b7b0b31494829b1455b1
lab="$PWD/benchmarks/direct-register"
work="${TMPDIR:?}/direct"
python3 "$lab/prepare.py" "$work"
cd "$work"
unset CARGO_TARGET_DIR
sh "$lab/run.sh" arm
python3 "$lab/counts.py" > counts.json
# On Linux x86_64, in its own prepared directory
# taskset -c 3 sh "$lab/run.sh" x86
# On the Mac with wasm32-wasip1, Wasmtime and WASMTIME_CACHE_CONFIG set
# sh "$lab/run.sh" wasm
```

Each target compares the full `zz_quota` output including errors, frames
and counters at each cutoff. Native targets also interrupt a billion-turn
loop, call loop and captured block after 100 ms. Both binaries must validate
all 625 programs identically before timing. The pinned VIBE-317 runner
rechecks validation and every timed digest. Its old tier environment variable
has no consumer in either export.

## Additional checks on arm64

```sh
(cd reg && cargo test --locked --profile gate --lib --test all)
for tree in stack reg; do
  (cd "$tree" && cargo build --locked --workspace --profile gate --example golden --bin vibes)
  (cd stack && python3 scripts/golden.py --no-build \
    --harness "../$tree/target/gate/examples/golden" --bin "../$tree/target/gate/vibes" \
    --observations "../$tree.obs")
done
python3 stack/scripts/check-golden-counters stack.obs reg.obs
python3 - <<'PY'
import gzip, json
with gzip.open("stack/tests/golden/replay.jsonl.gz") as f:
    varies = {r["id"] for r in map(json.loads, f) if "varies" in r}
for a, b in zip(open("stack.obs"), open("reg.obs"), strict=True):
    if a != b:
        x, y = json.loads(a), json.loads(b)
        assert x["corpus"] == y["corpus"] == "replay"
        assert x["id"] == y["id"] and x["id"] in varies
        x.pop("value")
        y.pop("value")
        assert x == y
PY
```

Use the same fixture directory for both runs so module paths agree.
No historical recordings need updating.

## Dispatch profile

Apply [profile.patch](profile.patch) after timing, in a fresh register export
or after the last test. The probe is only for single-threaded validation.

```sh
(cd reg && git apply "$lab/profile.patch" && cargo build --locked --profile gate --example compare)
TZ=America/Detroit reg/target/gate/examples/compare all.json 0 validate > profile.jsonl 2> profile.rows
cmp arm.reg.jsonl profile.jsonl
```

The profile records events, logical steps and elapsed nanoseconds until the
next marker. Columns are register reads/literals, register arithmetic,
statically placed calls, other calls and returns, shared loads/stores and
stack operations, collection operations, member and dynamic dispatch,
host entry, and other work. Setup and finalization are included. Work inside
a helper stays with its dispatch until the next marker. The clock and
counter reads exaggerate short operations. Use this for coverage and rough
attribution only. Each row's step sum must match the uninstrumented result.

Collect the target JSON samples and RSS files together with `counts.json`,
`profile.rows` and `profile.jsonl` in the prepared directory. Running
`python3 "$lab/report.py" "$work"` writes a fresh `samples.json.gz` in the
current directory. Timing pairs are stack then register, each sample holding
call and compile nanoseconds. The macOS count samples hold call nanoseconds
and whole-process retired instructions. RSS is in bytes.
