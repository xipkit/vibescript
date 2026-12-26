#!/bin/sh
# From a prepared export directory, one target at a time.
set -eu
lab=$(cd "$(dirname "$0")" && pwd)
export TZ=America/Detroit
unset CARGO_TARGET_DIR
label=${1:?expected arm, x86 or wasm}
case "$label" in
    arm|x86) path=target/release/examples; suffix=; set -- --example interrupt ;;
    wasm) path=target/wasm32-wasip1/release/examples; suffix=.wasm; set -- --target wasm32-wasip1 ;;
    *) exit 2 ;;
esac
run() {
    if test "$label" = wasm; then
        wasmtime --dir=. -C "cache-config=${WASMTIME_CACHE_CONFIG:?}" "$@"
    else
        "$@"
    fi
}
for tree in stack reg; do
    (cd "$tree" && cargo build --locked --release --example compare --example zz_quota "$@")
done
for axis in steps recursion memory; do
    for tree in stack reg; do
        run "$tree/$path/zz_quota$suffix" "$axis" quota.json limits.json > "$label.$axis.$tree"
    done
    cmp "$label.$axis.stack" "$label.$axis.reg"
done
for tree in stack reg; do
    if test "$label" != wasm; then "$tree/$path/interrupt"; fi
    run "$tree/$path/compare$suffix" all.json 0 validate > "$label.$tree.jsonl"
done
cmp "$label.stack.jsonl" "$label.reg.jsonl"
a=stack/$path/compare$suffix
b=reg/$path/compare$suffix
wc -c "$a" "$b"
python3 "$lab/rss.py" "$a" "$b" > "$label.rss"
measure=stack/benchmarks/typed-register/measure.py
python3 "$measure" "$a" "$b" xip site core ordinary --pad --rounds 6 --ms 5 --out "$label.json"
if test "$label" != wasm; then
    python3 "$measure" "$a" "$b" hot --pad --rounds 20 --ms 20 --out "$label-hot.json"
    python3 "$measure" "$a" "$b" site --pad --rounds 12 --ms 10 --out "$label-site.json"
fi
