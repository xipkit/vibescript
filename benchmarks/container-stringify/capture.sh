#!/usr/bin/env bash
# Capture both stock and phase-timed linker inputs from the two historical trees.
set -euo pipefail
experiment=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$experiment" rev-parse --show-toplevel)
mkdir -p "${1:?pass a fresh build directory}"
root=$(cd "$1" && pwd)
export TMPDIR="$root/tmp"
mkdir -p "$TMPDIR" "$root/stock" "$root/probe"
for arm in base head; do
    revision=9cc23027
    if [[ $arm == head ]]; then revision=6966adea; fi
    source_dir="$root/source-$arm"
    mkdir "$source_dir"
    git -C "$repo" archive "$revision" | tar -x -C "$source_dir"
    cd "$source_dir"
    export CARGO_TARGET_DIR="$root/target-$arm"
    for kind in stock probe; do
        capture=links
        if [[ $kind == probe ]]; then
            git apply --no-index "$experiment/phase.patch"
            capture=links-probe
        fi
        for mode in portable simd; do
            flags=(--no-default-features)
            if [[ $mode == simd ]]; then flags+=(--features simd); fi
            export VIBE_LINK_CAPTURE="$root/$capture/$mode/$arm"
            cargo rustc --release --locked --offline --example compare "${flags[@]}" -- \
                -C linker="$source_dir/benchmarks/mixed-text-placement/capture_link.py"
            cp "$CARGO_TARGET_DIR/release/examples/compare" "$root/$kind/$arm-$mode"
        done
    done
done
