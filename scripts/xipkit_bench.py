#!/usr/bin/env python3
"""Run xipkit bench on the metered release VM or compare two saved runs."""

import argparse
import hashlib
import json
import math
import os
import platform
import re
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path

import fixtures
import json_fixtures
import xipkit_inputs
from compare import equal_json

ROOT = Path(__file__).resolve().parents[1]
SUITE = ROOT / "benchmarks/xipkit"
# Site fixtures include Time.at formatted in the local zone used by the goldens.
ZONE = "America/Detroit"


def digest(data):
    return hashlib.sha256(data).hexdigest()


def size(source):
    lines = sum(bool(s.strip()) and not s.lstrip().startswith("#") for s in source.splitlines())
    return "small" if lines < 20 else "medium" if lines < 350 else "large"


def catalog():
    cases = {}
    for group, factory in [("core", fixtures.benchmark_cases), ("api", json_fixtures.benchmark_cases)]:
        for case in factory():
            if case["name"].endswith("/metered"):
                cases[group + "/" + case["name"].removesuffix("/metered")] = case
    for case in fixtures.site_benchmark_cases():
        if case["accounting"]:
            cases[case["name"].removesuffix(".vibe/metered")] = case
    for path in (ROOT / "corpus/glue").glob("*/*_test.vibe"):
        name = path.parent.name
        cases["glue/" + name] = dict(
            source=path.read_text(), function="test_" + name, args=[], expected=None,
            allow_require=True, module_paths=[str(path.parent)],
        )
    answers = json.loads((SUITE / "answers.json").read_text())
    for group in ("program", "app"):
        for path in (SUITE / group).glob("*.vibe"):
            name = group + "/" + path.stem
            case = dict(source=path.read_text(), args=[], expected=answers[name])
            if group == "app":
                case["args"] = [xipkit_inputs.payload(path.stem)]
                case["expected"] = json.dumps(answers[name], separators=(",", ":"))
            if path.stem.startswith("host_"):
                case["capability_probe"] = True
                case["globals"] = {"settings": {"limit": 4500, "wait": 10}, "failures": 0}
            if path.stem.startswith("callback_"):
                case["block_probe"] = True
            cases[name] = case
    return cases


def material(case):
    """Include all required modules, independent of the checkout location."""
    inputs = {k: v for k, v in case.items() if k not in ("module_paths", "iterations")}
    for directory in case.get("module_paths", []):
        inputs["modules"] = {p.name: p.read_text() for p in sorted(Path(directory).glob("*.vibe"))}
    return inputs


def load():
    available = catalog()
    selected = {}
    sources = {}
    header, *rows = (SUITE / "manifest.tsv").read_text().splitlines()
    if header != "id\tsize\ttags":
        raise ValueError("bad manifest header")
    for row in rows:
        name, category, tags = row.split("\t")
        if name not in available:
            raise ValueError(f"unknown program: {name}")
        case = available[name]
        inputs = material(case)
        source = "\n".join(inputs["modules"].values()) if "modules" in inputs else case["source"]
        if not re.fullmatch(r"[a-z0-9_-]+(,[a-z0-9_-]+)*", tags):
            raise ValueError(f"invalid tags: {name}")
        if name in selected or size(source) != category:
            raise ValueError(f"duplicate or misclassified program: {name}")
        if source in sources:
            raise ValueError(f"duplicate source: {name} and {sources[source]}")
        sources[source] = name
        fingerprint = digest(json.dumps(inputs, sort_keys=True).encode())
        metadata = dict(size=category, tags=tags.split(","), sha256=fingerprint)
        selected[name] = (dict(case, name=name), metadata)
    return selected


def build(validate):
    profile = "gate" if validate else "release"
    output = subprocess.check_output(
        ["cargo", "build", "--profile", profile, "--locked", "--example", "compare",
         "--message-format=json-render-diagnostics"], cwd=ROOT, text=True)
    for line in output.splitlines():
        event = json.loads(line)
        if event.get("executable") and event["target"]["name"] == "compare":
            return Path(event["executable"])
    raise ValueError("cargo did not report a compare executable")


def invoke(binary, path, cases, mode, padding=0):
    payload = [{k: v for k, v in c.items() if k != "expected"} for c in cases]
    path.write_text(json.dumps(payload, sort_keys=True, ensure_ascii=False))
    proc = subprocess.run([binary, path, "0", mode], stdout=subprocess.PIPE, text=True,
                          env=dict(os.environ, TZ=ZONE, XIPKIT_PADDING="x" * padding))
    rows = [json.loads(line) for line in proc.stdout.splitlines()]
    for i, case in enumerate(cases):
        name = case["name"]
        if i >= len(rows) or rows[i]["name"] != name:
            raise ValueError(f"{mode} failed at {name}")
    proc.check_returncode()
    if len(rows) != len(cases):
        raise ValueError(f"unexpected {mode} results")
    return rows


def check(case, row):
    if not equal_json(json.loads(row["result_json"]), case["expected"]):
        raise ValueError(f"{case['name']}: expected {str(case['expected'])[:200]}, "
                         f"got {row['result_json'][:200]}")


def summarize(samples):
    center = statistics.median(samples)
    mad = statistics.median(abs(t - center) for t in samples)
    return dict(median_ns=center, mad_pct=round(100 * mad / center, 3),
                median_over_min=round(center / min(samples), 3))


def measure(selected, binary, path, args):
    cases = [case for case, _ in selected.values()]
    results = {}
    for case, row in zip(cases, invoke(binary, path, cases, "validate")):
        check(case, row)
        name = row.pop("name")
        del row["result_json"]
        results[name] = dict(selected[name][1], **row, samples_ns=[], compile_samples_ns=[])
        case["iterations"] = 3
    print(f"Validated {len(results)} programs", file=sys.stderr)
    if args.validate:
        return
    # Pilot and each round use a fresh process. The harness warms each script
    # and checks the final timed output against the first call in that process.
    for r in range(args.rounds + 1):
        if r:
            print(f"Round {r}/{args.rounds}", file=sys.stderr)
        rows = invoke(binary, path, cases, "timing", r * 733 % 8192)
        for case, row in zip(cases, rows):
            name = case["name"]
            result = results[name]
            if row["digest"] != result["digest"]:
                raise ValueError(f"{name}: output changed after validation")
            if r == 0:
                n = max(1, math.ceil(args.target_ms * 1e6 / row["ns_per_call"]))
                case["iterations"] = result["iterations"] = n
            else:
                result["compile_samples_ns"].append(row["compile_ns"])
                result["samples_ns"].append(round(row["ns_per_call"], 2))
        shift = max(1, len(cases) // args.rounds)
        cases = cases[shift:] + cases[:shift]
    for item in results.values():
        item.update(summarize(item["samples_ns"]))
        item["compile_median_ns"] = statistics.median(item["compile_samples_ns"])
    noisy = sum(item["median_over_min"] > 1.2 for item in results.values())
    print(f"{noisy}/{len(results)} medians > 1.2x best sample", file=sys.stderr)
    return results


def compare(before, after):
    old, new = before["programs"], after["programs"]
    if old.keys() != new.keys() or not old:
        raise ValueError("different or empty program selections")
    changes = {}
    for name, item in new.items():
        prev = old[name]
        if item["sha256"] != prev["sha256"] or item["digest"] != prev["digest"]:
            raise ValueError(f"{name}: workload or output changed")
        pct = 100 * (item["median_ns"] / prev["median_ns"] - 1)
        spread = max(prev["mad_pct"], item["mad_pct"])
        changes[name] = dict(time_pct=round(pct, 3), max_mad_pct=spread,
                             within_noise=abs(pct) <= 3 * spread,
                             peak_bytes_delta=item["tracked_peak_bytes"] - prev["tracked_peak_bytes"])
        if "compile_median_ns" in item and prev.get("compile_median_ns"):
            ratio = item["compile_median_ns"] / prev["compile_median_ns"]
            changes[name]["compile_pct"] = round(100 * (ratio - 1), 3)
    return dict(sorted(changes.items(), key=lambda pair: -abs(pair[1]["time_pct"])))


def metadata(binary):
    def read(*cmd):
        return subprocess.check_output(cmd, cwd=ROOT, text=True).strip()
    cpu = platform.processor()
    if sys.platform == "darwin":
        cpu = read("sysctl", "-n", "machdep.cpu.brand_string")
    elif sys.platform == "linux" and Path("/proc/cpuinfo").is_file():
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                cpu = line.partition(":")[2].strip()
                break
    return dict(revision=read("git", "rev-parse", "HEAD"),
                dirty=bool(read("git", "status", "--porcelain")),
                platform=platform.platform(), cpu=cpu, timezone=ZONE,
                rustc=read("rustc", "-vV"), binary_sha256=digest(binary.read_bytes()))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_mutually_exclusive_group()
    actions.add_argument("--validate", action="store_true", help="check answers with the gate profile")
    actions.add_argument("--list", action="store_true")
    actions.add_argument("--compare", nargs=2, type=Path, metavar=("BEFORE", "AFTER"))
    parser.add_argument("--tag")
    parser.add_argument("--size", choices=["small", "medium", "large"])
    parser.add_argument("--match", help="substring of program ID")
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument("--target-ms", type=int, default=10)
    args = parser.parse_args()
    if args.compare:
        if args.tag or args.size or args.match:
            parser.error("use the same filters when recording both runs instead")
        a, b = (json.loads(p.read_text()) for p in args.compare)
        for key in ("platform", "cpu", "rustc", "timezone", "rounds", "target_ms"):
            if a[key] != b[key]:
                print(f"Warning: {key} differs", file=sys.stderr)
        print(json.dumps(compare(a, b), indent=2))
        return
    selected = {name: (case, meta) for name, (case, meta) in load().items()
                if (not args.tag or args.tag in meta["tags"])
                and (not args.size or args.size == meta["size"])
                and (not args.match or args.match in name)}
    if not selected:
        parser.error("no matching programs")
    if args.list:
        print(json.dumps({name: meta for name, (_, meta) in selected.items()}, indent=2))
        return
    if args.rounds < 3 or args.target_ms < 1:
        parser.error("use at least 3 rounds and a positive target")
    binary = build(args.validate)
    info = metadata(binary) if not args.validate else None
    with tempfile.TemporaryDirectory() as tmp:
        results = measure(selected, binary, Path(tmp) / "cases.json", args)
    if results:
        info.update(rounds=args.rounds, target_ms=args.target_ms, programs=results)
        print(json.dumps(info, indent=2))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
