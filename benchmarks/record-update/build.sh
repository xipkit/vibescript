#!/usr/bin/env bash
# Build one revision with the Rust toolchain on PATH.
set -euo pipefail
if [[ $# != 4 ]]; then
    echo "usage: build.sh SCRATCH {stock|probe} {base|head|old|compact} REVISION" >&2
    exit 2
fi
case "$(rustc --version | cut -d ' ' -f 2)" in
    1.98.1) compiler=198 ;;
    1.99.1) compiler=199 ;;
    *) echo "select Rust 1.98.1 or 1.99.1 before building" >&2; exit 1 ;;
esac
kind=$2
arm=$3
case "$kind/$arm" in
    stock/base|stock/head|probe/old|probe/compact|probe/base|probe/head) ;;
    *) echo "unsupported build: $kind/$arm" >&2; exit 2 ;;
esac
if [[ $kind == probe && $compiler != 199 ]]; then
    echo "select Rust 1.99.1 for the probe" >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
mkdir -p "$1"
root=$(cd "$1" && pwd)
export TMPDIR="$root/tmp"
mkdir -p "$TMPDIR" "$root/bin"
work="$root/$kind-$compiler-$arm"
mkdir "$work"
git -C "$repo" archive "$4" | tar -x -C "$work"
cd "$work"
export CARGO_TARGET_DIR="$work/target"
example=compare
if [[ $kind == probe ]]; then
    example=record_probe
    cp "$here/probe.rs" src/record_probe.rs
    echo 'pub mod record_probe;' >> src/lib.rs
    cat > examples/record_probe.rs <<'RS'
fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap();
    let loops = args.next().unwrap().parse().unwrap();
    let (ns, steps) = vibescript::record_probe::measure(&mode, loops).unwrap();
    println!("{ns} {steps}");
}
RS
fi
for mode in portable simd; do
    flags=(--example "$example" --release --locked --offline --no-default-features)
    if [[ $mode == simd ]]; then flags+=(--features simd); fi
    name="$compiler-$mode-$arm"
    if [[ $kind == probe ]]; then name="probe-$mode-$arm"; fi
    if [[ $kind == stock && $compiler == 199 && $(uname -s) == Darwin ]]; then
        export VIBE_LINK_CAPTURE="$root/links-$name"
        cargo rustc "${flags[@]}" -- -C linker="$here/../mixed-text-placement/capture_link.py"
        cp "$CARGO_TARGET_DIR/release/examples/$example" "$root/bin/$name"
        python3 "$here/../mixed-text-placement/relink.py" "$VIBE_LINK_CAPTURE/link.json" \
            "$root/bin/$name" "$root/placement-$mode-$arm" --front-only --front-step 64 --count 16
    else
        cargo build "${flags[@]}"
        cp "$CARGO_TARGET_DIR/release/examples/$example" "$root/bin/$name"
    fi
done
