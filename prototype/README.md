# Typed register tier prototype (VIBE-316)

Throwaway code. Do not merge it. `src/vm/typed.rs` translates a hot loop's stack
bytecode to register code over unboxed ints and floats, and returns to the VM
for anything else. It is off unless `VIBE_TIER=1`; `VIBE_WHY=1` prints why a
region exited.

    VIBE_TIER=1 target/release/examples/compare benchmarks/ordinary-programs/cases.json 0 timing
    VIBE_TIER=1 target/release/examples/zz_quota prototype/quota.json steps
    VIBE_TIER=1 target/release/examples/zz_quota prototype/quota.json memory

`zz_quota` cuts every program off at every step or memory limit and prints the
outcome. Its output must be the same with and without `VIBE_TIER`.
