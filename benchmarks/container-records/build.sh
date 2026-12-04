#!/usr/bin/env bash
# Build stock and clocked examples for the selected compiler in a fresh scratch tree.
set -euo pipefail
if [[ $# != 2 ]]; then
    echo "usage: build.sh SCRATCH {198|199}" >&2
    exit 2
fi
case "$2" in
    198) version=1.98.1 ;;
    199) version=1.99.1 ;;
    *) echo "expected compiler 198 or 199" >&2; exit 2 ;;
esac
if [[ "$("${RUSTC:-rustc}" --version | cut -d ' ' -f 2)" != "$version" ]]; then
    echo "select rustc $version and its cargo before building" >&2
    exit 1
fi
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
mkdir -p "$1"
root=$(cd "$1" && pwd)
build="$root/build-$2"
mkdir "$build"
mkdir -p "$root/bin" "$build/tmp"
export TMPDIR="$build/tmp"

if [[ $(uname -s) == Darwin ]]; then
    clang -O2 -Wall -Wextra -dynamiclib "$here/bump.c" -o "$build/bump.dylib"
    cp "$build/bump.dylib" "$root/bump.dylib"
fi

for arm in base head; do
    ref=9cc23027
    if [[ $arm == head ]]; then ref=6966adea; fi
    mkdir "$build/$arm"
    git -C "$repo" archive "$ref" | tar -x -C "$build/$arm"
    cd "$build/$arm"
    export CARGO_TARGET_DIR="$build/target-$arm"
    for kind in stock phase; do
        prefix=$2
        if [[ $kind == phase ]]; then
            patch -p1 < "$here/phase.patch"
            prefix="$2-phase"
        fi
        for mode in portable simd; do
            features=""
            if [[ $mode == simd ]]; then features=simd; fi
            cargo build --locked --release --example compare --no-default-features \
                --features "$features"
            cp "$CARGO_TARGET_DIR/release/examples/compare" "$root/bin/$prefix-$mode-$arm"
        done
    done
done
