# Platform support

## WASI

Wasmtime runs both the Preview 1 module and the Preview 2 component. Node's WASI runner and the [browser playground](playground.md) use Preview 1. Both formats use the `.wasm` extension, so choose the artifact by its target directory.

| Rust target | CLI release artifact | Tested hosts |
| --- | --- | --- |
| `wasm32-wasip1` | `target/wasm32-wasip1/release/vibes.wasm` | Wasmtime 48, Node 26 |
| `wasm32-wasip2` | `target/wasm32-wasip2/release/vibes.wasm` | Wasmtime 48 |

Build both from the repository root and try each CLI with a compatible host.

```sh
rustup target add wasm32-wasip1 wasm32-wasip2
scripts/cargo build --locked --release -p vibes --target wasm32-wasip1 --target wasm32-wasip2
wasmtime run target/wasm32-wasip2/release/vibes.wasm -e '1 + 2'
node tests/platforms/wasi/node.mjs target/wasm32-wasip1/release/vibes.wasm -e '1 + 2'
```

The library and test suite support both targets. Hosts supply clocks, randomness and filesystem access. Preview 2 passes arguments and paths as UTF-8 strings. Preview 1 can preserve arbitrary filename bytes when the host supports them. Embedders building debug binaries with Rust 1.88 need the [Cargo profile setting](../README.md#validation) in their own workspace.

### Module roots

A WASI host exposes selected directories as preopens; `ModuleConfig::paths` refers to their guest paths. For example, a host mapping a directory to `/scripts` can configure `/scripts` or a directory beneath it as a module root. The ancestors of that guest path need not exist as accessible directories.

Configured roots retain open directory handles. With a host that implements descriptor-relative filesystem operations, renaming or replacing the original path does not redirect a configured engine. Relative imports stay within the root selected for the importing file, including when separate preopens have overlapping guest paths. Walking an outer root follows that directory's contents; a nested preopen must be configured separately to select its different backing directory. Script paths and symlinks are walked component by component without implicitly following links, using the same source limits, filename checks, permissions and accounting as native file loading. A configured root is resolved like a canonical native path: links are expanded and `..` applied component by component through the host's preopens before the resulting directory is opened, so a link that names a nested preopen's guest path selects that preopen. All filesystem access uses safe standard library and Rustix operations.

Host filesystem behavior still matters. The rename witness confirms that Wasmtime 48 preserves directory identity. Node 26's WASI layer resolves child operations through stored path names, so replacing a configured directory can redirect later reads. Node provides functional comparison coverage, but is unsuitable for confinement when filesystem paths may change. This agrees with [Node's documented WASI security limitations](https://nodejs.org/api/wasi.html#security). Wasmtime also rejects reading absolute symlink targets; the engine reports that error. Supported relative links remain confined to the configured module root. Both hosts run the [filesystem witness](../tests/platforms/wasi/README.md), with their different behavior explicitly asserted.

Memory counters include the target's path workspace. WASI uses wasi-libc's 4,096-byte `PATH_MAX`, the same workspace as native Linux; macOS uses 1,024 bytes. Module-loading memory peaks therefore differ slightly between targets.

### Long paths

Build `vibes.wasm` and the WASI test binaries with **Rust 1.94 or later** for paths of 512 bytes or more relative to a preopen. On Rust 1.88 through 1.93, `std::fs` can fail to find the preopen even when the path exists. With [Rustix handling module root lookups](https://github.com/xipkit/vibescript/pull/1528), the library supports long paths in `ModuleConfig::paths` on Rust 1.88, the [minimum supported version](../README.md#validation).

For example, with `/app` preopened, count only `lib/helper.vibe` in `/app/lib/helper.vibe`. If the relative path exceeds the host's limit for a single filesystem call, preopen a directory closer to the files.

### The CLI

`vibes.wasm` sees only the directories its host preopens, and every path it receives is a guest path:

```sh
wasmtime run --dir ./app::/app vibes.wasm --module-path /app/lib /app/main.vibe
wasmtime run --dir .::/ vibes.wasm -e 'require("helpers").run'
wasmtime run vibes.wasm -e '1 + 2'
```

Inline source runs without the working-directory root when the host exposes no working directory. See [required modules](cli.md#required-modules).

### Time, threads and panics

WASI local time is UTC unless the host sets `TZ`; named zones use `ZONEINFO` or the bundled IANA database, as described in [timezone sources](timezones.md). Deadlines use the host's monotonic clock.

Both WASI targets are single-threaded. Cancellation is still cooperative: a host callback can cancel the running call, but no other thread can. The optional Tokio runner requires OS threads and does not build for WASI; the core and synchronous host capabilities do not require it.

Both targets abort on panic instead of unwinding. A panicking host callback therefore ends the WebAssembly instance rather than returning to the embedder.

### Stack use

Parsing and code generation run on a heap task stack, and syntax trees are dropped iteratively. Every form at the syntax nesting limit parses, generates code, runs and drops, and every value at the 10,000-container limit is built, compared, rendered, encoded, imported and dropped, within Rust's default 1 MiB linear stack and Wasmtime's default 512 KiB WebAssembly stack in a debug build. Node's default stack also suffices.

The type checker is the exception. It recurses once per level of syntax, which native targets give a thread with a 64 MiB stack, and a debug build's costliest forms exhaust WASI's default stacks from about 220 levels. WASI has no threads, so there the checker refuses syntax more than 128 levels tall: such a source fails to compile with `V0001`, `syntax nesting too deep to type check`, where native targets accept the parser's 1,024. Nested class and module declarations are walked on the heap, and a top-level declaration taller than the limit is refused the same way.

Host callbacks that re-enter the script through `HostCall::call_block` nest on the native stack, as they do natively, because the host's own frames sit between the two calls. `Limits::recursion`, 256 frames by default, bounds that nesting. A debug build fits about 316 nested re-entries in the default stack. An embedder that raises the limit for deeply re-entrant host blocks should link a larger stack, for example with `-C link-arg=-zstack-size=4194304`.

### Features

Both default features and `--no-default-features` compile for WASI. The explicit SIMD scanners currently target ARM64 and x86_64; other targets use the portable scanners. Disabling `simd` selects those same portable scanners on native builds, although LLVM can still vectorize ordinary Rust code. Collection sizes and memory charges use 32-bit `usize` values, so memory peaks are smaller than on 64-bit targets.

### Verification

[`scripts/check-wasi`](../scripts/check-wasi) defaults to `wasm32-wasip1`. Select the component build with `--target wasm32-wasip2`. The script works offline, so first fetch both sets of locked dependencies.

```sh
scripts/cargo fetch --locked
scripts/cargo fetch --locked --manifest-path tests/platforms/wasi/Cargo.toml
scripts/check-wasi --node                  # Preview 1 on Wasmtime and Node
scripts/check-wasi --target wasm32-wasip2  # Preview 2 on Wasmtime
```

The full check runs formatting and Clippy on the standalone witness crate, then Clippy on the workspace in both feature configurations. It runs the test suite, CLI checks and [filesystem witness](../tests/platforms/wasi/README.md) under Wasmtime. On Preview 1, `--node` repeats the runtime checks under Node.

Add `--smoke` for just the three debug binaries. CI uses this mode on Rust 1.88.0 to verify inline evaluation without preopens, nested in-place rewrites, overlapping preopens and a host callback that re-enters the VM. The pinned compiler runs the full checks on both targets.

The script prefers the Rust toolchain and Wasmtime pinned under `.cache/toolchains` when present. Otherwise it uses `rustc` with the selected target and `wasmtime` from `PATH`. Override them with `--toolchain` and `--wasmtime`. The script takes several minutes, so it runs separately from `scripts/check`.

The runner maps the repository into the guest at its own path, so tests find their fixtures, and passes the host's local zone as `TZ`, so zone-dependent expectations match native runs. WASI skips tests that need parallel threads, panic unwinding or the ability to launch `vibes` as a subprocess. Checks that concurrent calls stay isolated run the same calls one after another. Node skips two additional CLI tests. One creates a symlink with a target starting with `../../`, which Node refuses. The other depends on a directory handle retaining its identity after a rename. Wasmtime runs both.

## Other platforms

This support does not provide a browser adapter for `wasm32-unknown-unknown`. Browser clocks, entropy, local-time integration and module provisioning remain separate work. Native macOS is exercised locally; Windows, Android and iOS have cross-compilation evidence but still need execution on those platforms, and native Linux validation remains pending.
