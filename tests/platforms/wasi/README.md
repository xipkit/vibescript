# WASI filesystem witness

The main test suite runs on `wasm32-wasip1` and `wasm32-wasip2` with the repository mapped into the guest at its own path. This consumer crate covers what that layout cannot: configured roots beneath virtual preopen ancestors, links, escaping paths, exact filename spelling, overlapping preopens, renamed directories, permissions, source limits, cache refresh, call isolation and execution limits. It builds the core library without the native Tokio runner.

After [installing the targets and fetching dependencies](../../../docs/platforms.md#wasi), run the checks from the repository root. Add `--smoke` to any command for just the debug binaries.

```sh
scripts/check-wasi                         # Preview 1 on Wasmtime
scripts/check-wasi --node                  # Preview 1 on Wasmtime and Node
scripts/check-wasi --target wasm32-wasip2  # Preview 2 on Wasmtime
```

The smoke checks run `vibes fmt -w` and `vibes fix` on a directory with a nested Unicode filename. The host keeps the file open and verifies that each command rewrites it in place with the expected bytes. Preview 1 needs explicit write rights below a preopen. Preview 2 uses descriptor-relative opens through Rustix.

The script builds fixtures for each host, maps them at `/sandbox` and `/nested/sandbox`, and checks that module-loading counters agree between hosts. It uses normal stack limits. `node.mjs` runs Preview 1 modules under Node with the same `--dir HOST::GUEST` mappings as Wasmtime.

The verified host configurations are Node 26 and Wasmtime 48. Wasmtime rejects reading absolute symlink targets, including targets within the configured root. Its witness checks that rejection; Node also exercises supported absolute links. The rename test checks descriptor retention on Wasmtime and explicitly records Node's different path-based behavior. Node is used for functional comparison, not a confinement guarantee. Neither host restriction is bypassed; see [platform support](../../../docs/platforms.md).

The `vibescript-wasi-compare` binary runs host registrations, capabilities, required modules and the example corpus for broader comparisons. WASI's local timezone is UTC unless the host sets `TZ`, so timezone-dependent expectations must come from native Go and Rust runs in the same zone.
