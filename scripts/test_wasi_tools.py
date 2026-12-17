"""Verify that toolchain, MSRV, fuzz and WASI tool pins stay aligned across Cargo manifests, local scripts, CI and docs."""

from __future__ import annotations

from pathlib import Path
import re
import tomllib
import unittest

import wasi_tools

VERSION = r"\d+\.\d+\.\d+"
CARGO_MANIFESTS = (
    "Cargo.toml",
    "cli/Cargo.toml",
    "tools/Cargo.toml",
    "tests/checker-footprint/Cargo.toml",
    "tests/platforms/wasi/Cargo.toml",
)
_RUSTUP_TOOLCHAIN_RE = re.compile(
    r"^RUSTUP_TOOLCHAIN:\s*['\"]?([^'\"\s#]+)['\"]?\s*(?:#.*)?$"
)
_FUZZING_DOC_TOOLCHAIN_RE = re.compile(
    r"""(?:\brustup[ \t]+toolchain[ \t]+install[ \t]+|\bRUSTUP_TOOLCHAIN=)['"]?(?!-)([^\s'"`;)&|]+)['"]?"""
    r"""|\b(nightly-\d{4}-\d{2}-\d{2}(?:-[0-9A-Za-z_]+)*)\b"""
)
_FUZZING_DOC_CARGO_FUZZ_RE = re.compile(
    r"""(?<![/\w-])cargo-fuzz(?![/\w-])(?:\\\n|[^\n;&|])*?--version(?:=|[ \t]+)['"]?([^\s'"`;)&|]+)['"]?"""
    r"""|\bcargo[ \t]+install\b(?:\\\n|[^\n;&|])*?--version(?:=|[ \t]+)['"]?([^\s'"`;)&|]+)['"]?(?:\\\n|[^\n;&|])*?(?<![/\w-])cargo-fuzz(?![/\w-])"""
    r"""|(?<![/\w-])cargo-fuzz@['"]?([^\s'"`;)&|]+)['"]?"""
    r"""|\bCARGO_FUZZ_VERSION=['"]?([^\s'"`;)&|]+)['"]?"""
    r"""|(?<![/\w-])cargo-fuzz`?(?:[ \t]+|[ \t]*\n[ \t]*)(?:version(?:[ \t]+|[ \t]*\n[ \t]*))?v?(\d+(?:\.\d+)+(?:-[0-9A-Za-z.-]+)?)\b"""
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


def _parse_yaml_scalar(raw: str, label: str) -> str:
    value = raw.strip()
    if not value:
        raise AssertionError(f"empty {label}")
    if value[0] == "'":
        match = re.match(r"^'((?:[^']|'')*)'\s*(?:#.*)?$", value)
        if not match:
            raise AssertionError(f"malformed single-quoted {label}: {raw!r}")
        unquoted = match.group(1).replace("''", "'")
        if not unquoted:
            raise AssertionError(f"empty {label}")
        return unquoted
    if value[0] == '"':
        match = re.match(r'^"((?:[^"\\]|\\.)*)"\s*(?:#.*)?$', value)
        if not match:
            raise AssertionError(f"malformed double-quoted {label}: {raw!r}")
        unquoted = match.group(1)
        if not unquoted:
            raise AssertionError(f"empty {label}")
        return unquoted
    uncommented = re.sub(r"(?:^|\s+)#.*$", "", value).strip()
    if not uncommented:
        raise AssertionError(f"empty {label}")
    return uncommented


def job_env(text: str, job: str, key: str, source: str = "workflow") -> str:
    """Extract jobs.<job>.env.<key> from a workflow file."""
    in_jobs = False
    job_indent: int | None = None
    in_job = False
    job_key_indent: int | None = None
    in_job_env = False
    env_key_indent: int | None = None
    job_re = re.compile(rf"^{re.escape(job)}:\s*(?:#.*)?$")
    key_re = re.compile(rf"^{re.escape(key)}:(?:\s+(.*))?$")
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
            match = key_re.match(stripped)
            if match:
                matches.append(
                    _parse_yaml_scalar(
                        match.group(1) or "",
                        f"jobs.{job}.env.{key} in {source}",
                    )
                )
    if len(matches) != 1:
        raise AssertionError(
            f"expected exactly one jobs.{job}.env.{key} in {source}, found {matches!r}"
        )
    return matches[0]


def job_rust_toolchain(text: str, job: str, source: str = "workflow") -> str:
    """Extract jobs.<job>.env.RUSTUP_TOOLCHAIN from a workflow file."""
    return job_env(text, job, "RUSTUP_TOOLCHAIN", source)


def job_name(text: str, job: str, source: str = "workflow") -> str:
    """Extract jobs.<job>.name from a workflow file."""
    in_jobs = False
    job_indent: int | None = None
    in_job = False
    job_key_indent: int | None = None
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
            continue
        if not in_jobs:
            continue
        if job_indent is None:
            job_indent = indent
        if indent == job_indent:
            in_job = bool(job_re.match(stripped))
            job_key_indent = None
            continue
        if indent < job_indent or not in_job:
            continue
        if job_key_indent is None:
            job_key_indent = indent
        if indent == job_key_indent:
            match = re.match(r"^name:(?:\s+(.*))?$", stripped)
            if match:
                matches.append(
                    _parse_yaml_scalar(match.group(1) or "", f"jobs.{job}.name in {source}")
                )
    if len(matches) != 1:
        raise AssertionError(
            f"expected exactly one jobs.{job}.name in {source}, found {matches!r}"
        )
    return matches[0]


def job_name_rust_version(name: str, job: str = "msrv", source: str = "ci.yml") -> str:
    """Extract the Rust version from a workflow job's display name."""
    return _single(
        r"\bRust\s+(\d+(?:\.\d+)+(?:-[0-9A-Za-z.-]+)?)\b",
        name,
        f"Rust version in jobs.{job}.name ({source})",
    )


def cargo_rust_version(text: str, source: str = "Cargo.toml") -> str:
    """Extract [package].rust-version from a Cargo manifest."""
    data = tomllib.loads(text)
    package = data.get("package")
    if not isinstance(package, dict):
        raise AssertionError(f"missing [package] table in {source}")
    version = package.get("rust-version")
    if not isinstance(version, str) or not re.fullmatch(r"\d+\.\d+(?:\.\d+)?", version):
        raise AssertionError(
            f"expected string [package].rust-version in {source}, found {version!r}"
        )
    return version


def rust_major_minor(version: str, label: str = "Rust version") -> str:
    """Return the major.minor prefix of a three-part Rust version."""
    match = re.fullmatch(r"(\d+\.\d+)\.\d+", version)
    if not match:
        raise AssertionError(f"expected three-part {label}, found {version!r}")
    return match.group(1)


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


def _markdown_section_intro(text: str, heading: str, stop_level: int = 6) -> str:
    """Return the body of a markdown section up to the next heading at or above stop_level."""
    lines: list[str] = []
    in_section = False
    found = 0
    fence_char: str | None = None
    fence_len = 0
    heading_re = re.compile(rf"^{re.escape(heading)}\s*$")
    stop_re = re.compile(rf"^#{{1,{stop_level}}}\s+")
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
            if stop_re.match(line):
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


def _markdown_rust_versions(body: str) -> list[str]:
    return re.findall(
        r"\bRust(?:[ \t]+|[ \t]*\n[ \t]*)(\d+(?:\.\d+)+(?:-[0-9A-Za-z.-]+)?)\b",
        body,
    )


def readme_validation_msrv_versions(text: str) -> list[str]:
    """Extract two-part MSRV Rust mentions from README.md's Validation intro."""
    intro = _markdown_section_intro(text, "## Validation")
    return [
        version
        for version in _markdown_rust_versions(intro)
        if version.split("-", 1)[0].count(".") == 1
    ]


def readme_additional_ci_rust_versions(text: str) -> list[str]:
    """Extract Rust version mentions from Validation's Additional CI checks subsection."""
    validation = _markdown_section_intro(text, "## Validation", stop_level=2)
    subsection = _markdown_section_intro(validation, "### Additional CI checks")
    return _markdown_rust_versions(subsection)


def fuzzing_doc_nightly_toolchains(
    text: str, source: str = "docs/fuzzing.md"
) -> list[str]:
    """Extract every nightly toolchain pin named in docs/fuzzing.md."""
    matches = [
        next(group for group in match.groups() if group is not None)
        for match in _FUZZING_DOC_TOOLCHAIN_RE.finditer(text)
    ]
    if not matches:
        raise AssertionError(f"expected at least one nightly toolchain pin in {source}")
    return matches


def fuzzing_doc_cargo_fuzz_versions(
    text: str, source: str = "docs/fuzzing.md"
) -> list[str]:
    """Extract every cargo-fuzz version pin named in docs/fuzzing.md."""
    matches = [
        next(group for group in match.groups() if group is not None)
        for match in _FUZZING_DOC_CARGO_FUZZ_RE.finditer(text)
    ]
    if not matches:
        raise AssertionError(f"expected at least one cargo-fuzz version pin in {source}")
    return matches


class WasiToolPinsTests(unittest.TestCase):
    def _ci_text(self) -> str:
        return (wasi_tools.ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")

    def _ci_rust_toolchain(self) -> str:
        return ci_rust_toolchain(self._ci_text())

    def _root_rust_version(self) -> str:
        manifest = (wasi_tools.ROOT / "Cargo.toml").read_text(encoding="utf-8")
        return cargo_rust_version(manifest, "Cargo.toml")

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

    def test_fuzzing_doc_pins_match_fuzz_workflow(self) -> None:
        fuzz_text = (wasi_tools.ROOT / ".github/workflows/fuzz.yml").read_text(
            encoding="utf-8"
        )
        doc_text = (wasi_tools.ROOT / "docs/fuzzing.md").read_text(encoding="utf-8")
        expected_toolchain = job_rust_toolchain(fuzz_text, "coverage", "fuzz.yml")
        expected_cargo_fuzz = job_env(
            fuzz_text, "coverage", "CARGO_FUZZ_VERSION", "fuzz.yml"
        )
        self.assertEqual(
            fuzzing_doc_nightly_toolchains(doc_text),
            [expected_toolchain, expected_toolchain],
        )
        self.assertEqual(
            fuzzing_doc_cargo_fuzz_versions(doc_text),
            [expected_cargo_fuzz],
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

    def test_cargo_manifests_agree_on_rust_version(self) -> None:
        root_text = (wasi_tools.ROOT / "Cargo.toml").read_text(encoding="utf-8")
        expected = cargo_rust_version(root_text, "Cargo.toml")
        root_data = tomllib.loads(root_text)
        workspace_members = {
            f"{member}/Cargo.toml" for member in root_data["workspace"]["members"]
        }
        self.assertTrue(
            workspace_members.issubset(CARGO_MANIFESTS),
            f"workspace members missing from CARGO_MANIFESTS: {sorted(workspace_members - set(CARGO_MANIFESTS))}",
        )
        for manifest in CARGO_MANIFESTS[1:]:
            with self.subTest(manifest=manifest):
                text = (wasi_tools.ROOT / manifest).read_text(encoding="utf-8")
                self.assertEqual(cargo_rust_version(text, manifest), expected)

    def test_ci_msrv_job_matches_cargo_rust_version(self) -> None:
        ci_text = self._ci_text()
        manifest_msrv = self._root_rust_version()
        msrv_toolchain = job_rust_toolchain(ci_text, "msrv", "ci.yml")
        self.assertEqual(
            rust_major_minor(msrv_toolchain, "jobs.msrv.env.RUSTUP_TOOLCHAIN in ci.yml"),
            manifest_msrv,
        )
        msrv_name = job_name(ci_text, "msrv", "ci.yml")
        self.assertEqual(
            job_name_rust_version(msrv_name, "msrv", "ci.yml"),
            msrv_toolchain,
        )

    def test_readme_msrv_matches_manifests_and_ci(self) -> None:
        manifest_msrv = self._root_rust_version()
        msrv_toolchain = job_rust_toolchain(self._ci_text(), "msrv", "ci.yml")
        readme_text = (wasi_tools.ROOT / "README.md").read_text(encoding="utf-8")
        self.assertEqual(
            readme_validation_msrv_versions(readme_text),
            [manifest_msrv, manifest_msrv],
        )
        self.assertEqual(
            readme_additional_ci_rust_versions(readme_text),
            [msrv_toolchain],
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

    def test_cargo_rust_version_parser(self) -> None:
        self.assertEqual(
            cargo_rust_version('[package]\nname = "a"\nrust-version = "1.88"\n'),
            "1.88",
        )
        self.assertEqual(
            cargo_rust_version('[package]\nname = "a"\nrust-version = "1.88.0"\n'),
            "1.88.0",
        )
        for bad in (
            '[workspace]\nmembers = ["cli"]\n',
            '[package]\nname = "a"\n',
            '[package]\nrust-version = { workspace = true }\n',
            "[package]\nrust-version = 1.88\n",
            '[package]\nrust-version = "1.88-beta.1"\n',
        ):
            with self.subTest(bad=bad):
                with self.assertRaises(AssertionError):
                    cargo_rust_version(bad)

    def test_rust_major_minor_parser(self) -> None:
        self.assertEqual(rust_major_minor("1.88.0"), "1.88")
        self.assertEqual(rust_major_minor("1.880.0"), "1.880")
        for bad in ("1.88", "1.88.0-beta.1", "nightly-2026-10-02"):
            with self.subTest(bad=bad):
                with self.assertRaises(AssertionError):
                    rust_major_minor(bad)

    def test_job_name_parser_reads_named_job_only(self) -> None:
        sample = (
            "name: CI\n"
            "jobs:\n"
            "  lint:\n"
            "    name: Lint\n"
            "  msrv:\n"
            "    name: MSRV (Rust 1.88.0) # pin\n"
            "    steps:\n"
            "      - name: Check with Rust 1.99.0\n"
            "  other:\n"
            "    name: Other (Rust 1.90.0)\n"
        )
        self.assertEqual(job_name(sample, "msrv", "ci.yml"), "MSRV (Rust 1.88.0)")
        self.assertEqual(
            job_name_rust_version(job_name(sample, "msrv", "ci.yml")),
            "1.88.0",
        )
        self.assertEqual(
            job_name("jobs:\n  msrv:\n    name: 'MSRV #1 (Rust 1.88.0)' # c\n", "msrv"),
            "MSRV #1 (Rust 1.88.0)",
        )
        self.assertEqual(
            job_name('jobs:\n  msrv:\n    name: "MSRV #1 (Rust 1.88.0)" # c\n', "msrv"),
            "MSRV #1 (Rust 1.88.0)",
        )
        with self.assertRaises(AssertionError):
            job_name(sample, "missing", "ci.yml")
        with self.assertRaises(AssertionError):
            job_name("jobs:\n  msrv:\n    runs-on: ubuntu-latest\n", "msrv")
        with self.assertRaises(AssertionError):
            job_name("jobs:\n  msrv:\n    name: A\n    name: B\n", "msrv")
        with self.assertRaises(AssertionError):
            job_name("jobs:\n  msrv:\n    name: # empty\n", "msrv")
        with self.assertRaises(AssertionError):
            job_name_rust_version("MSRV")
        with self.assertRaises(AssertionError):
            job_name_rust_version("MSRV (Rust 1.88.0 / Rust 1.89.0)")

    def test_readme_msrv_parsers(self) -> None:
        sample = (
            "## Overview\n"
            "Requires Rust 1.80.\n\n"
            "### Additional CI checks\n"
            "Runs with Rust 1.80.0.\n\n"
            "## Validation\n"
            "Requires **Rust 1.88** or later. CI tests **Rust 1.98.1**.\n"
            "```toml\n"
            "# Not a heading; Rust 1.70\n"
            "opt-level = 1\n"
            "```\n"
            "WASI debug builds on Rust\n1.88 need opt-level 1.\n\n"
            "### Additional CI checks\n"
            "```sh\n"
            "# Rust 1.70.0\n"
            "```\n"
            "Runs with **Rust 1.88.0**.\n"
        )
        self.assertEqual(readme_validation_msrv_versions(sample), ["1.88", "1.88"])
        self.assertEqual(readme_additional_ci_rust_versions(sample), ["1.88.0"])
        self.assertEqual(
            readme_validation_msrv_versions("## Validation\nUses Rust 1.88-beta.1.\n"),
            ["1.88-beta.1"],
        )
        self.assertEqual(
            readme_additional_ci_rust_versions(
                "## Validation\n\n### Additional CI checks\nUses Rust 1.88.\n"
            ),
            ["1.88"],
        )
        with self.assertRaises(AssertionError):
            readme_validation_msrv_versions("## Other\nRust 1.88\n")
        with self.assertRaises(AssertionError):
            readme_additional_ci_rust_versions(
                "## Other\n### Additional CI checks\nRust 1.88.0\n\n## Validation\nRust 1.88\n"
            )

    def test_job_env_parser_reads_named_job_and_key_only(self) -> None:
        sample = (
            "env:\n"
            "  CARGO_FUZZ_VERSION: 0.12.0\n"
            "jobs:\n"
            "  coverage:\n"
            "    env:\n"
            "      RUSTUP_TOOLCHAIN: 'nightly-2026-10-02' # pin\n"
            '      CARGO_FUZZ_VERSION: "0.13.2" # pin\n'
            "    steps:\n"
            "      - name: Override\n"
            "        env:\n"
            "          CARGO_FUZZ_VERSION: 0.11.0\n"
            "  checker:\n"
            "    env:\n"
            "      CARGO_FUZZ_VERSION: 0.10.0\n"
        )
        self.assertEqual(
            job_env(sample, "coverage", "RUSTUP_TOOLCHAIN", "fuzz.yml"),
            "nightly-2026-10-02",
        )
        self.assertEqual(
            job_env(sample, "coverage", "CARGO_FUZZ_VERSION", "fuzz.yml"),
            "0.13.2",
        )
        with self.assertRaises(AssertionError):
            job_env(sample, "coverage", "MISSING_KEY", "fuzz.yml")
        with self.assertRaises(AssertionError):
            job_env(
                "jobs:\n  coverage:\n    env:\n      CARGO_FUZZ_VERSION: # empty\n",
                "coverage",
                "CARGO_FUZZ_VERSION",
                "fuzz.yml",
            )
        with self.assertRaises(AssertionError):
            job_env(
                "jobs:\n  coverage:\n    env:\n      CARGO_FUZZ_VERSION: '0.13.2\"\n",
                "coverage",
                "CARGO_FUZZ_VERSION",
                "fuzz.yml",
            )
        with self.assertRaises(AssertionError):
            job_env(
                "jobs:\n  coverage:\n    env:\n      CARGO_FUZZ_VERSION: 0.13.2\n      CARGO_FUZZ_VERSION: 0.13.3\n",
                "coverage",
                "CARGO_FUZZ_VERSION",
                "fuzz.yml",
            )

    def test_fuzzing_doc_parsers(self) -> None:
        sample = (
            "# Fuzzing\n"
            "Nightly coverage corpora run with nightly Rust.\n"
            "The fuzz toolchain and `cargo-fuzz` version are pinned:\n"
            "```sh\n"
            "rustup toolchain install nightly-2026-10-02 --profile minimal --component clippy\n"
            './scripts/cargo install cargo-fuzz --version 0.13.2 --locked --root "$PWD/.cache/cargo-fuzz"\n'
            'export PATH="$PWD/.cache/cargo-fuzz/bin:$PATH"\n'
            "export RUSTUP_TOOLCHAIN=nightly-2026-10-02\n"
            './scripts/cargo install other-tool --version 1.0.0 --root "$PWD/.cache/cargo-fuzz"\n'
            "```\n"
        )
        self.assertEqual(
            fuzzing_doc_nightly_toolchains(sample),
            ["nightly-2026-10-02", "nightly-2026-10-02"],
        )
        self.assertEqual(fuzzing_doc_cargo_fuzz_versions(sample), ["0.13.2"])

        extra_toolchains = (
            "rustup toolchain install nightly\n"
            "rustup toolchain install --profile minimal nightly-2026-09-01\n"
            'RUSTUP_TOOLCHAIN="nightly-2026-10-02" cargo +nightly-2026-08-01 fuzz run parser\n'
            "Uses `nightly-2026-07-01`.\n"
        )
        self.assertEqual(
            fuzzing_doc_nightly_toolchains(extra_toolchains),
            [
                "nightly",
                "nightly-2026-09-01",
                "nightly-2026-10-02",
                "nightly-2026-08-01",
                "nightly-2026-07-01",
            ],
        )

        extra_cargo_fuzz = (
            "cargo install --locked --version=0.13.1 cargo-fuzz\n"
            "cargo install cargo-fuzz@0.13.0 --locked\n"
            "export CARGO_FUZZ_VERSION='0.12.9'\n"
            "Install `cargo-fuzz` 0.12.8 or cargo-fuzz version v0.12.7.\n"
            "cargo install foo --version 1.0.0 && cargo install cargo-fuzz --version 0.12.6\n"
        )
        self.assertEqual(
            fuzzing_doc_cargo_fuzz_versions(extra_cargo_fuzz),
            ["0.13.1", "0.13.0", "0.12.9", "0.12.8", "0.12.7", "0.12.6"],
        )

        with self.assertRaises(AssertionError):
            fuzzing_doc_nightly_toolchains("# Fuzzing\nUses nightly Rust.\n")
        with self.assertRaises(AssertionError):
            fuzzing_doc_cargo_fuzz_versions(
                "# Fuzzing\n"
                "The `cargo-fuzz` version is pinned.\n"
                './scripts/cargo install cargo-fuzz --locked --root "$PWD/.cache/cargo-fuzz"\n'
            )


if __name__ == "__main__":
    unittest.main()
