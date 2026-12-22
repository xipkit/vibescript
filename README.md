<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/logo-light.svg">
    <img src="docs/logo-dark.svg" alt="Vibescript" height="60">
  </picture>
</p>

# Vibescript

Vibecoding will have a profound impact on personal computing. However,
vibecoding still requires expertise. Generated code needs to be maintained, or
it will rot and become vulnerable to attack. The future will consist of
malleable software, where users vibecode their customizations on top of a base
package.

Vibescript helps power this future with a small, statically typed scripting
language for customizations on top of an existing app. The host decides which
capabilities scripts can access and how much work they can do.

Vibescript’s Ruby-inspired syntax is easy to read. Its type checker catches
mistakes before execution and offers fixes in its diagnostics, so people and AI
can write custom behavior while the host app stays in control.

## The language

Here’s a Vibescript function that totals a list of line items. Types are part of
the function signature, and blocks make collection work straightforward.

```vibe
def total(items: array<{ price: int, qty: int }>) -> int
  items.sum { |item| item["price"] * item["qty"] }
end

total([{ price: 250, qty: 2 }, { price: 100, qty: 1 }]) # 600
```

The [language guide](docs/language.md) walks through the whole language with
examples. Run `vibes guide` to print the bundled guide and `vibes prelude` to see
the built-in functions and their signatures.

## Try it

From a checkout, run the example or open the REPL.

```sh
./scripts/cargo run --release -p vibes -- examples/total.vibe --function total --arg '[10,20,30]'
./scripts/cargo run --release -p vibes -- repl
```

The [CLI guide](docs/cli.md) covers the commands for running, checking,
formatting and testing scripts, plus editor setup.

## Use it in a Rust app

Compile a script and call a function from your app.

```rust
use vibescript::{CallOptions, Engine, Value};

let mut engine = Engine::new();
let script = engine.compile("def run(n: int) -> int\n  n + 1\nend")?;
let result = script.call("run", &[Value::int(41)], CallOptions::default())?;

assert_eq!(result.value.as_int(), Some(42));
```

You can expose typed host functions and capabilities, then set the limits for
each run. The [embedding docs](docs/capabilities.md) show how host code and
scripts fit together.

Give an AI author `vibescript::guide()` for the language reference and
`engine.prelude(&options)` for the built-in and configured host signatures.

## A few more places to look

- [Tested workflow examples](corpus/glue/README.md)
- [AI authoring study](docs/authoring-evaluation.md)
- [Editor and language server setup](docs/lsp.md)
- [WASI and platform support](docs/platforms.md)
- [Runtime and VM design](docs/vm.md)

The CLI, REPL, formatter, test runner and language server are all part of the
project. The [CLI guide](docs/cli.md) has the details.

## Validation

Vibescript requires **Rust 1.88** or later. [CI](.github/workflows/ci.yml)
checks compilation and runs WASI smoke tests on the minimum version. It runs
the full test suites on **Rust 1.98.1** for pull requests and pushes to `master`.

For **WASI debug builds on Rust 1.88**, embedders must add the following to
their workspace's root `Cargo.toml`. Cargo ignores profiles in dependency
manifests. At optimization level 0, the VM uses more WebAssembly locals
than Wasmtime and Node accept.

```toml
[profile.dev.package.vibescript]
opt-level = 1
```

This also optimizes native debug builds of `vibescript`. Debug assertions
and overflow checks stay enabled. Rust 1.98.1 works at levels 0 and 1.

### Local gate

Run [`./scripts/check`](scripts/check) for the lint, test and golden checks.
CI runs the lint job on Linux and the other two on both Linux x86_64 and
macOS arm64.

- The lint job checks formatting and runs Clippy and `cargo adamantium check`.
- The test job runs debug, `gate` and doc tests.
- The golden job checks the full [golden corpora](tests/golden/README.md) with
  SIMD and portable builds. Stable accounting counters must match between builds
  on each host. The goldens allow counter drift between platforms.
  This job also validates [xipkit bench](benchmarks/xipkit/README.md) answers
  with `python3 scripts/xipkit_bench.py --validate` and runs unit tests for the
  `compare`, `golden`, `footprint` and `xipkit_bench` Python scripts.

### Additional CI checks

These jobs run separately from `./scripts/check`.

- On Linux, CI runs `cargo check --locked --workspace` with **Rust 1.88.0**,
  once with all features and once with default features disabled. The same job
  checks the WASI witness with its own lock file and smoke-tests the debug
  CLI and both witness binaries. Wasmtime runs both WASI targets and Node
  runs the Preview 1 modules.
- On **Windows**, CI tests filesystem module loading and file identity in
  `vibes fmt` and `vibes fix`, then installs the CLI and runs `vibes.exe --version`.
- The Linux **WASI** jobs run Clippy and exercise the test suite, CLI and
  filesystem witness under Wasmtime 48.0.2 for both `wasm32-wasip1` modules
  and `wasm32-wasip2` components. See [WASI builds and checks](docs/platforms.md#wasi)
  for the commands. The [playground](docs/playground.md) stays on Preview 1
  and runs under both Wasmtime and Node.

CI caches the checkout-local Cargo and build directories and fetches locked
dependencies before offline checks.

[Fuzzing](docs/fuzzing.md) runs parser/compiler coverage targets in SIMD and
portable builds and compares generated checker programs with the runtime.
Pull requests run short checks; nightly campaigns retain corpora and upload
failing inputs for reproduction.
