"""Verify that local WASI tool pins stay aligned with CI and README."""

from __future__ import annotations

from pathlib import Path
import re
import unittest

import wasi_tools

VERSION = r"\d+\.\d+\.\d+"


def _single(pattern: str, text: str, label: str, flags: int = 0) -> str:
    matches = re.findall(pattern, text, flags)
    if len(matches) != 1:
        raise AssertionError(f"expected exactly one {label}, found {matches!r}")
    return matches[0]


def toolchain_version(path: Path) -> str:
    """Extract the Rust version from wasi_tools.TOOLCHAIN."""
    match = re.fullmatch(rf"rust-({VERSION})-wasi", path.parent.name)
    if not match:
        raise AssertionError(f"unexpected TOOLCHAIN path layout: {path}")
    return match.group(1)


def wasmtime_version(path: Path) -> str:
    """Extract and cross-check the Wasmtime version from wasi_tools.WASMTIME."""
    release_match = re.fullmatch(rf"wasmtime-v({VERSION})", path.parents[1].name)
    dist_match = re.fullmatch(
        rf"wasmtime-v({VERSION})-(?:x86_64|aarch64)-(?:linux|macos)",
        path.parent.name,
    )
    if not release_match or not dist_match:
        raise AssertionError(f"unexpected WASMTIME path layout: {path}")
    if release_match.group(1) != dist_match.group(1):
        raise AssertionError(
            f"WASMTIME path mixes versions {release_match.group(1)!r} and {dist_match.group(1)!r}: {path}"
        )
    return release_match.group(1)


def ci_rust_toolchain(text: str) -> str:
    """Extract the top-level env.RUSTUP_TOOLCHAIN pin from ci.yml."""
    in_top_env = False
    matches: list[str] = []
    for line in text.splitlines():
        if re.match(r"^env:\s*(?:#.*)?$", line):
            in_top_env = True
            continue
        if in_top_env:
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            if not line[0].isspace():
                in_top_env = False
                continue
            match = re.match(
                r"^\s+RUSTUP_TOOLCHAIN:\s*['\"]?([^'\"\s#]+)['\"]?\s*(?:#.*)?$",
                line,
            )
            if match:
                matches.append(match.group(1))
    if len(matches) != 1:
        raise AssertionError(
            f"expected exactly one top-level env.RUSTUP_TOOLCHAIN in ci.yml, found {matches!r}"
        )
    return matches[0]


def action_wasmtime_versions(text: str) -> dict[str, str]:
    """Extract every Wasmtime version pin from setup-wasmtime/action.yml."""
    return {
        "step name": _single(
            r"""^\s*-\s+name:\s+['"]?Install Wasmtime\s+([^'"\s#]+)['"]?\s*(?:#.*)?$""",
            text,
            "Install Wasmtime step name in setup-wasmtime/action.yml",
            re.MULTILINE,
        ),
        "distribution": _single(
            r"""^\s*distribution=['"]?wasmtime-v([^\s'"]+)-(?:x86_64|aarch64)-(?:linux|macos)['"]?\s*(?:#.*)?$""",
            text,
            "distribution version in setup-wasmtime/action.yml",
            re.MULTILINE,
        ),
        "download URL": _single(
            r"""https://github\.com/bytecodealliance/wasmtime/releases/download/v([^/\s'"]+)/""",
            text,
            "download URL version in setup-wasmtime/action.yml",
        ),
    }


def readme_wasmtime_versions(text: str) -> list[str]:
    """Extract Wasmtime version mentions from README.md."""
    return re.findall(r"\bWasmtime (\d+(?:\.\d+)+(?:-[0-9A-Za-z.-]+)?)\b", text)


class WasiToolPinsTests(unittest.TestCase):
    def test_rust_toolchain_matches_ci(self) -> None:
        local = toolchain_version(wasi_tools.TOOLCHAIN)
        ci_text = (wasi_tools.ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        self.assertEqual(local, ci_rust_toolchain(ci_text))

    def test_wasmtime_matches_setup_action(self) -> None:
        local = wasmtime_version(wasi_tools.WASMTIME)
        action_text = (
            wasi_tools.ROOT / ".github/actions/setup-wasmtime/action.yml"
        ).read_text(encoding="utf-8")
        for location, version in action_wasmtime_versions(action_text).items():
            with self.subTest(location=location):
                self.assertEqual(local, version)

    def test_wasmtime_matches_readme(self) -> None:
        local = wasmtime_version(wasi_tools.WASMTIME)
        readme_text = (wasi_tools.ROOT / "README.md").read_text(encoding="utf-8")
        self.assertEqual(readme_wasmtime_versions(readme_text), [local])

    def test_ci_parser_ignores_job_level_msrv_override(self) -> None:
        sample = (
            "env:\n"
            "  RUSTUP_TOOLCHAIN: 1.98.1\n"
            "jobs:\n"
            "  msrv:\n"
            "    env:\n"
            "      RUSTUP_TOOLCHAIN: 1.88.0\n"
        )
        self.assertEqual(ci_rust_toolchain(sample), "1.98.1")
        with self.assertRaises(AssertionError):
            ci_rust_toolchain("jobs:\n  msrv:\n    env:\n      RUSTUP_TOOLCHAIN: 1.88.0\n")

    def test_wasmtime_path_rejects_mismatched_segments(self) -> None:
        mismatched = Path(
            ".cache/toolchains/wasmtime-v48.0.2/wasmtime-v48.0.3-aarch64-macos/wasmtime"
        )
        with self.assertRaises(AssertionError):
            wasmtime_version(mismatched)


if __name__ == "__main__":
    unittest.main()
