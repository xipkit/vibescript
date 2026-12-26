"""Compare two release examples in alternating order. Run from a scratch directory."""
from __future__ import annotations

import argparse
import json
import math
import os
import subprocess
from pathlib import Path
from statistics import geometric_mean, median


def invoke(binary, enabled, mode, count):
    env = dict(os.environ, TZ="America/Detroit")
    env.pop("VIBE_WHY", None)
    env.pop("VIBE_TIER", None)
    cmd = [binary]
    if binary.endswith(".wasm"):
        cmd = ["wasmtime", "--dir=."]
        if config := env.get("WASMTIME_CACHE_CONFIG"):
            cmd.extend(["-C", "cache-config=" + config])
        if enabled:
            cmd.append("--env=VIBE_TIER=1")
        cmd.append(binary)
    elif enabled:
        env["VIBE_TIER"] = "1"
    data = subprocess.check_output([*cmd, "batch.json", str(count), mode], env=env)
    return [json.loads(line) for line in data.splitlines()]


def check_timings(cases: list[dict], rows: list[dict], digests: dict[str, str], phase: str) -> None:
    """Check the full batch against the requested order and validated results."""
    for case, row in zip(cases, rows, strict=True):
        name = case["name"]
        if row["name"] != name:
            raise ValueError(f"{phase} expected {name}, got {row['name']}")
        if row["digest"] != digests[name]:
            raise ValueError(f"{phase} output changed for {name}")


def measure(args: argparse.Namespace) -> None:
    """Validate the cases, size each run from the pilot and record paired timings."""
    if args.rounds < 1:
        raise ValueError("rounds must be positive")
    cases = []
    groups = {}
    for suite in args.suites:
        for case in json.loads(Path(suite + ".json").read_text()):
            name = case["name"]
            if name in groups:
                raise ValueError(f"duplicate {name}")
            groups[name] = "models" if name.startswith("model/") else suite
            cases.append(case)
    samples: dict[str, list[list[list[float]]]] = {name: [[], []] for name in groups}
    Path("batch.json").write_text(json.dumps(cases))
    baseline = invoke(args.stack, False, "validate", 0)
    candidate = invoke(args.prototype, True, "validate", 0)
    digests = {}
    for case, a, b in zip(cases, baseline, candidate, strict=True):
        if a != b or a["name"] != case["name"]:
            raise ValueError((case["name"], a, b))
        digests[case["name"]] = a["digest"]
    print(f"{len(cases)} validations match", flush=True)
    pilot = invoke(args.stack, False, "timing", 2)
    check_timings(cases, pilot, digests, "pilot")
    for case, row in zip(cases, pilot, strict=True):
        case["iterations"] = max(1, math.ceil(args.ms * 1e6 / row["ns_per_call"]))
    for r in range(args.rounds):
        Path("batch.json").write_text(json.dumps(cases))
        if args.pad:
            os.environ["XIPKIT_PADDING"] = "x" * (r * 733 % 8192)
        for i in (r % 2, 1 - r % 2):
            rows = invoke([args.stack, args.prototype][i], i, "timing", 0)
            check_timings(cases, rows, digests, "timed")
            for row in rows:
                samples[row["name"]][i].append([row["ns_per_call"], row["compile_ns"]])
        print("round", r + 1, flush=True)
        shift = max(1, len(cases) // args.rounds)
        cases = cases[shift:] + cases[:shift]
    Path(args.out).write_text(json.dumps(samples, indent=2) + "\n")
    if {"models", "xip", "core", "site"} <= set(groups.values()):
        ratios = []
        for name, group in groups.items():
            if group in ("models", "xip", "core", "site"):
                x, y = [median(s[0] for s in side) for side in samples[name]]
                ratios.append(x / y)
        print(f"{len(ratios)} cases, {geometric_mean(ratios):.3f}x geometric mean")
    for group in sorted(set(groups.values())):
        names = [name for name in groups if groups[name] == group]
        for axis, label in enumerate(["call", "compile"]):
            pairs = [[median(s[axis] for s in side) for side in samples[n]] for n in names]
            a, b = [sum(x) / 1e6 for x in zip(*pairs)]
            print(f"{group} ({len(names)}) {label} {a:.3f} -> {b:.3f} ms, "
                  f"{a/b:.3f}x total, {median(x/y for x,y in pairs):.3f}x median")
            if not axis and group in ("ordinary", "models", "focus", "hot"):
                for name, (x, y) in zip(names, pairs):
                    print(f"  {name} {x/1000:.2f} -> {y/1000:.2f} us {x/y:.3f}x")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stack")
    parser.add_argument("prototype")
    parser.add_argument("suites", nargs="+")
    parser.add_argument("--pad", action="store_true")
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--ms", type=int, default=5)
    parser.add_argument("--out", default="samples.json")
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("rounds must be positive")
    measure(args)
