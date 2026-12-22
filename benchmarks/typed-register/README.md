# Typed register experiment (VIBE-317)

See [ADR 010](../../docs/adr/010-register-vm.md) for results and the decision.
This is benchmark code for trusted fixtures only. Cargo never builds it in
the product. Translation work and the region cache are outside the script
budget. The underlying [VIBE-316 prototype](https://github.com/xipkit/vibescript/commit/e98f52b690dcaca96890b7b0b31494829b1455b1)
is experimental too.

[Raw samples](samples.json.gz) are keyed by platform and suite, then case.
Each case holds two lists, baseline then tier. Each sample is a pair of
nanoseconds for warm execution and script compilation. The unqualified
native groups contain the 599 metered cases plus 26 ordinary cases.
`hot` repeats seven operations, `focus` includes three models, and
`control` uses the same executable on both sides.

## Reproduce

Use Python 3.10+, Git and Rust. Choose an empty scratch path outside the
checkout. The exports pin master, Able's prototype and the ordinary fixtures
independently. No changes to the current checkout are needed.

```sh
set -eu
git fetch origin e98f52b690dcaca96890b7b0b31494829b1455b1
git fetch origin 7d804fbe0e1c84f21197b6b0a239c789ded24642
lab="$PWD/benchmarks/typed-register"
work="${TMPDIR:?}/register-run"
python3 "$lab/prepare.py" "$work"
cd "$work"
unset CARGO_TARGET_DIR VIBE_TIER VIBE_WHY
for tree in stack exp; do
  (cd "$tree" && cargo build --release --locked --example compare)
done
a=stack/target/release/examples/compare
b=exp/target/release/examples/compare
wc -c "$a" "$b"
python3 measure.py "$a" "$b" xip site core ordinary
python3 measure.py "$a" "$b" hot --pad --rounds 32 --ms 19 --out hot-samples.json
python3 measure.py "$b" "$b" focus --ms 12 --out control.json
VIBE_TIER=1 VIBE_WHY=1 "$b" xip.json 0 validate > validation.jsonl
```

The first executable runs with the tier disabled, the second with it enabled.
The runner checks validation rows, rotates cases, alternates launch order and
checks timed digests. Samples record [call ns, compile ns] for each side.
Use the unfiltered XipKit catalog. The pinned manifest has no `baseline` tag.
`VIBE_WHY` adds counters and logging, so keep it out of timings. For the direct
call histogram, after measuring, apply `git apply "$lab/explain.patch"` in
`exp`, rebuild its gate compare example, then run that example with
`VIBE_WHY=1` alone on `xip.json 0 validate`.

## Differential checks

```sh
for tree in stack exp; do
  (cd "$tree" && cargo build --workspace --profile gate --locked --example golden --bin vibes)
done
(cd exp && cargo build --profile gate --locked --example interrupt --example zz_quota)
g=exp/target/gate/examples
VIBE_TIER=1 VIBE_WHY=1 "$g/interrupt"
for axis in steps memory recursion; do
  "$g/zz_quota" "$axis" exp/prototype/quota.json exp/examples/limits.json > "$axis.off"
  VIBE_TIER=1 "$g/zz_quota" "$axis" exp/prototype/quota.json exp/examples/limits.json > "$axis.on"
  cmp "$axis.off" "$axis.on"
done
(cd exp && VIBE_TIER=1 cargo test --locked --profile gate --lib --test all)
for tree in stack exp; do
  (
    if test "$tree" = exp; then export VIBE_TIER=1; fi
    cd stack
    python3 scripts/golden.py --no-build --harness "../$tree/target/gate/examples/golden" \
      --bin "../$tree/target/gate/vibes" --observations "../$tree.obs"
  )
done
python3 stack/scripts/check-golden-counters stack.obs exp.obs
```

Run both golden passes from the same directory. Absolute module paths affect
steps and bytes. Compare raw observations too, allowing only cases explicitly
marked variable in the goldens. The quota suite supplies the array of integers
0 through 39 to every entry and compares full errors, backtraces and stats.
It sweeps one axis at a time, including zero and the successful endpoint.

## WASI Preview 1

```sh
(cd stack && cargo build --locked --release --target wasm32-wasip1 --example compare)
(cd exp && cargo build --locked --release --target wasm32-wasip1 --example compare --example zz_quota)
w=target/wasm32-wasip1/release/examples
python3 measure.py "stack/$w/compare.wasm" "exp/$w/compare.wasm" focus --ms 12 --out wasi.json
for axis in steps memory recursion; do
  wasmtime --dir=. "exp/$w/zz_quota.wasm" "$axis" exp/prototype/quota.json exp/examples/limits.json > "$axis.off"
  wasmtime --dir=. --env=VIBE_TIER=1 "exp/$w/zz_quota.wasm" "$axis" exp/prototype/quota.json exp/examples/limits.json > "$axis.on"
  cmp "$axis.off" "$axis.on"
done
```

The interrupt probe uses native threads. Wasmtime timings come from inside
the guest, excluding process startup and Wasmtime compilation.
