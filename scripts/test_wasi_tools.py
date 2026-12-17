"""Verify that toolchain and WASI tool pins stay aligned across local scripts, CI and README."""

from __future__ import annotations

from pathlib import Path
import re
import unittest

import wasi_tools

VERSION = r"\d+\.\d+\.\d+"
_RUSTUP_TOOLCHAIN_RE = re.compile(
    r"^RUSTUP_TOOLCHAIN:\s*['\"]?([^'\"\s#]+)['\"]?\s*(?:#.*)?$"
)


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


def ci_rust_toolchain(text: str, source: str = "ci.yml") -> str:
    """Extract the top-level env.RUSTUP_TOOLCHAIN pin from a workflow file."""
    in_top_env = False
    env_key_indent: int | None = None
    matches: list[str] = []
    for line in text.splitlines():
        stripped = line.lstrip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(line) - len(stripped)
        if indent == 0:
            in_top_env = bool(re.match(r"^env:\s*(?:#.*)?$", line))
            env_key_indent = None
            continue
        if in_top_env:
            if env_key_indent is None:
                env_key_indent = indent
            if indent == env_key_indent:
                match = _RUSTUP_TOOLCHAIN_RE.match(stripped)
                if match:
                    matches.append(match.group(1))
    if len(matches) != 1:
        raise AssertionError(
            f"expected exactly one top-level env.RUSTUP_TOOLCHAIN in {source}, found {matches!r}"
        )
    return matches[0]


def job_rust_toolchain(text: str, job: str, source: str = "workflow") -> str:
    """Extract jobs.<job>.env.RUSTUP_TOOLCHAIN from a workflow file."""
    in_jobs = False
    job_indent: int | None = None
    in_job = False
    job_key_indent: int | None = None
    in_job_env = False
    env_key_indent: int | None = None
    job_re = re.compile(rf"^{re.escape(job)}:\s*(?:#.*)?$")
    matches: list[str] = []
    for line in text.splitlines():
        stripped = line.lstrip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(line) - len(stripped)
        if indent == 0:
            in_jobs = bool(re.match(r"^jobs:\s*(?:#.*)?$", line))
            job_indent = None
            in_job = False
            job_key_indent = None
            in_job_env = False
            env_key_indent = None
            continue
        if not in_jobs:
            continue
        if job_indent is None:
            job_indent = indent
        if indent == job_indent:
            in_job = bool(job_re.match(stripped))
            job_key_indent = None
            in_job_env = False
            env_key_indent = None
            continue
        if indent < job_indent or not in_job:
            continue
        if job_key_indent is None:
            job_key_indent = indent
        if indent == job_key_indent:
            in_job_env = bool(re.match(r"^env:\s*(?:#.*)?$", stripped))
            env_key_indent = None
            continue
        if indent < job_key_indent or not in_job_env:
            continue
        if env_key_indent is None:
            env_key_indent = indent
        if indent == env_key_indent:
            match = _RUSTUP_TOOLCHAIN_RE.match(stripped)
            if match:
                matches.append(match.group(1))
    if len(matches) != 1:
        raise AssertionError(
            f"expected exactly one jobs.{job}.env.RUSTUP_TOOLCHAIN in {source}, found {matches!r}"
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


def _markdown_section_intro(text: str, heading: str) -> str:
    """Return the body of a markdown section up to its first subsection or next heading."""
    lines: list[str] = []
    in_section = False
    found = 0
    fence_char: str | None = None
    fence_len = 0
    heading_re = re.compile(rf"^{re.escape(heading)}\s*$")
    for line in text.splitlines():
        stripped = line.lstrip()
        if fence_char is not None:
            if re.match(rf"^{re.escape(fence_char)}{{{fence_len},}}\s*$", stripped):
                fence_char = None
                fence_len = 0
            continue
        fence_match = re.match(r"^(`{3,})(?=[^`]*$)|^(~{3,})", stripped)
        if fence_match:
            fence = fence_match.group(1) or fence_match.group(2)
            fence_char = fence[0]
            fence_len = len(fence)
            continue
        if heading_re.match(line):
            found += 1
            in_section = True
            continue
        if in_section:
            if re.match(r"^#{1,6}\s+", line):
                in_section = False
                continue
            lines.append(line)
    if found != 1:
        raise AssertionError(f"expected exactly one {heading!r} section, found {found}")
    return "\n".join(lines)


def readme_validation_rust_versions(text: str) -> list[str]:
    """Extract stable three-part Rust version mentions from README.md's Validation section."""
    intro = _markdown_section_intro(text, "## Validation")
    return re.findall(
        rf"\bRust(?:[ \t]+|[ \t]*\n[ \t]*)({VERSION}(?:\.\d+)*(?:-[0-9A-Za-z.-]+)?)\b",
        intro,
    )


class WasiToolPinsTests(unittest.TestCase):
    def _ci_rust_toolchain(self) -> str:
        ci_text = (wasi_tools.ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        return ci_rust_toolchain(ci_text)

    def test_rust_toolchain_matches_ci(self) -> None:
        local = toolchain_version(wasi_tools.TOOLCHAIN)
        self.assertEqual(local, self._ci_rust_toolchain())

    def test_fuzz_checker_rust_toolchain_matches_ci(self) -> None:
        fuzz_text = (wasi_tools.ROOT / ".github/workflows/fuzz.yml").read_text(
            encoding="utf-8"
        )
        self.assertEqual(
            job_rust_toolchain(fuzz_text, "checker", "fuzz.yml"),
            self._ci_rust_toolchain(),
        )

    def test_json_placement_rust_toolchain_matches_ci(self) -> None:
        placement_text = (
            wasi_tools.ROOT / ".github/workflows/json-placement.yml"
        ).read_text(encoding="utf-8")
        self.assertEqual(
            ci_rust_toolchain(placement_text, "json-placement.yml"),
            self._ci_rust_toolchain(),
        )

    def test_readme_validation_rust_toolchain_matches_ci(self) -> None:
        expected = self._ci_rust_toolchain()
        readme_text = (wasi_tools.ROOT / "README.md").read_text(encoding="utf-8")
        self.assertEqual(
            readme_validation_rust_versions(readme_text),
            [expected, expected],
        )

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

    def test_job_parser_reads_named_job_only(self) -> None:
        sample = (
            "env:\n"
            "  RUSTUP_TOOLCHAIN: 1.90.0\n"
            "jobs:\n"
            "  coverage:\n"
            "    env:\n"
            "      RUSTUP_TOOLCHAIN: nightly-2026-10-02\n"
            "  msrv:\n"
            "    env:\n"
            "      RUSTUP_TOOLCHAIN: 1.88.0\n"
            "  checker:\n"
            "    name: Fuzz checker\n"
            "    env:\n"
            "      RUSTUP_TOOLCHAIN: 1.98.1\n"
            "    steps:\n"
            "      - name: Override\n"
            "        env:\n"
            "          RUSTUP_TOOLCHAIN: 1.88.0\n"
            "  other:\n"
            "    env:\n"
            "      RUSTUP_TOOLCHAIN: 1.91.0\n"
        )
        self.assertEqual(job_rust_toolchain(sample, "checker", "fuzz.yml"), "1.98.1")
        with self.assertRaises(AssertionError):
            job_rust_toolchain(sample, "missing", "fuzz.yml")
        with self.assertRaises(AssertionError):
            job_rust_toolchain(
                "env:\n  RUSTUP_TOOLCHAIN: 1.98.1\njobs:\n  checker:\n    runs-on: ubuntu-latest\n",
                "checker",
                "fuzz.yml",
            )
        with self.assertRaises(AssertionError):
            job_rust_toolchain(
                "jobs:\n  checker:\n    env:\n      RUSTUP_TOOLCHAIN: 1.98.1\n      RUSTUP_TOOLCHAIN: 1.99.0\n",
                "checker",
                "fuzz.yml",
            )

    def test_readme_validation_parser_ignores_other_sections_and_msrv(self) -> None:
        sample = (
            "## Overview\n"
            "Built with Rust 1.90.0.\n\n"
            "## Validation\n"
            "Requires **Rust 1.88** or later. CI tests **Rust 1.98.1**.\n"
            "```toml\n"
            "# Not a heading; Rust 1.0.0\n"
            "opt-level = 1\n"
            "```\n"
            "Rust\n1.98.1 works at levels 0 and 1.\n\n"
            "### Additional CI checks\n"
            "Runs with **Rust 1.88.0**.\n"
        )
        self.assertEqual(readme_validation_rust_versions(sample), ["1.98.1", "1.98.1"])
        self.assertEqual(
            readme_validation_rust_versions("## Validation\nUses Rust 1.98.1-beta.1.\n"),
            ["1.98.1-beta.1"],
        )
        with self.assertRaises(AssertionError):
            readme_validation_rust_versions("## Other\nRust 1.98.1\n")

    def test_wasmtime_path_rejects_mismatched_segments(self) -> None:
        mismatched = Path(
            ".cache/toolchains/wasmtime-v48.0.2/wasmtime-v48.0.3-aarch64-macos/wasmtime"
        )
        with self.assertRaises(AssertionError):
            wasmtime_version(mismatched)


if __name__ == "__main__":
    unittest.main()
