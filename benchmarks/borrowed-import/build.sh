#!/usr/bin/env bash
# Build isolated release examples for measure.py with the selected compiler on PATH.
set -euo pipefail

if [[ $# -lt 2 ]]; then
    echo "usage: build.sh SCRATCH {base|head|old|compact}[-probe]..." >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
mkdir -p "$1"
root=$(cd "$1" && pwd)
shift
case "$(rustc --version | cut -d' ' -f2)" in
    1.98.1) compiler=198 ;;
    1.99.1) compiler=199 ;;
    *) echo "expected Rust 1.98.1 or 1.99.1 on PATH" >&2; exit 1 ;;
esac
export TMPDIR="$root/tmp"
mkdir -p "$TMPDIR" "$root/bin"
if [[ $(uname -s) == Darwin ]]; then
    clang -O2 -dynamiclib "$here/../container-records/bump.c" -o "$root/bump.dylib"
fi
for arm in "$@"; do
    case "${arm%-probe}" in
        old) ref=9cc23027 ;;
        compact) ref=6966adea ;;
        base) ref=93395e00 ;;
        head) ref=fa699783 ;;
        *) echo "unknown arm $arm" >&2; exit 2 ;;
    esac
    source_dir="$root/source-$compiler-$arm"
    mkdir "$source_dir"
    git -C "$repo" archive "$ref" | tar -x -C "$source_dir"
    cd "$source_dir"
    if [[ $arm == *-probe ]]; then
        patch -p1 < "$here/probe.patch"
    fi
    export CARGO_TARGET_DIR="$root/target-$compiler-$arm"
    for mode in portable simd; do
        features=""
        if [[ $mode == simd ]]; then features=simd; fi
        cargo build --locked --release --example compare --no-default-features --features "$features"
        cp "$CARGO_TARGET_DIR/release/examples/compare" "$root/bin/$compiler-$mode-$arm"
    done
done
