"""Pinned local tools for the WASI checks and playground builds."""

from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
_TOOLCHAINS = ROOT / ".cache/toolchains"

# Keep these versions in sync with .github/workflows/ci.yml (RUSTUP_TOOLCHAIN)
# and .github/actions/setup-wasmtime/action.yml.
TOOLCHAIN = _TOOLCHAINS / "rust-1.98.1-wasi/install"
_WASMTIME_RELEASE = "wasmtime-v48.0.2"
WASMTIME = _TOOLCHAINS / _WASMTIME_RELEASE / f"{_WASMTIME_RELEASE}-aarch64-macos/wasmtime"
