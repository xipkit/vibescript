"""Compare script calls, front-padded executables, or isolated record operations."""
import argparse
import gzip
import hashlib
import itertools
import json
import random
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
from fixtures import benchmark_cases

COUNTERS = ["steps", "tracked_peak_bytes", "tracked_retained_bytes"]
METRICS = ["instructions retired", "cycles elapsed"]


def fixtures():
    rows = {r["name"]: r for r in benchmark_cases()}
    update = rows["record_update/metered"]
    return [update, dict(update, name="half", args=[500], expected=125250),
            dict(update, name="empty", args=[0], expected=0),
            dict(rows["record_update/unlimited"], name="unmetered", counters=False)]


def stock(runner, fixture, env, cases, states, golden, validate):
    if validate:
        raw = subprocess.check_output([runner, fixture, "64", "validate"], env=env)
        for case, row in zip(cases, map(json.loads, raw.splitlines()), strict=True):
            if row["name"] != case["name"] or json.loads(row["result_json"]) != case["expected"]:
                raise ValueError(f"wrong result for {case['name']}")
    raw = subprocess.check_output([runner, fixture, "64", "timing"], env=env)
    for case, row in zip(cases, map(json.loads, raw.splitlines()), strict=True):
        name = case["name"]
        state = [row[k] for k in ["digest", "output_bytes", *COUNTERS]]
        if name != row["name"] or state != states.setdefault(name, state):
            raise ValueError(f"result or counters changed for {name}")
        if name in golden and state[2:] != golden[name]:
            raise ValueError(f"golden counter mismatch for {name}")
        yield [name, row["ns_per_call"]]


def hardware(runner, fixture, env, expected):
    counts = []
    for n in (128, 512):
        proc = subprocess.run(["/usr/bin/time", "-l", runner, fixture, str(n), "timing"],
                              env=env, text=True, capture_output=True, check=True)
        obs = json.loads(proc.stdout)
        if [obs[k] for k in COUNTERS] != expected:
            raise ValueError("hardware run counter mismatch")
        counts.append([int(re.search(r"(\d+)\s+" + metric, proc.stderr)[1]) for metric in METRICS])
    return counts


def probe(runner, env, states):
    for op in ("read", "assign", "replace"):
        ns, steps = map(int, subprocess.check_output([runner, op, "200000"], env=env).split())
        if steps != states.setdefault(op, steps):
            raise ValueError(f"{op} probe steps changed: {steps}")
        yield [op, ns / 200000]


def run(args):
    work = args.work.resolve()
    dest = work / args.run
    dest.mkdir()
    runner = dest / "compare"
    cases = fixtures() if args.kind == "stock" else fixtures()[:1]
    fixture = dest / "cases.json"
    fixture.write_text(json.dumps(cases))
    arms = ["old", "compact", "base", "head"] if args.kind == "probe" else ["base", "repeat", "head"]
    with gzip.open(ROOT / "tests/golden/conformance.counters.jsonl.gz") as f:
        golden = {name: counts for name, *counts in map(json.loads, f)}
    rng = random.Random(256)
    positions = rng.sample(range(256), args.positions)
    pads = [i % 16 + 1 for i in range(args.positions)]
    rng.shuffle(pads)
    rows, states, hashes = [], {}, {}
    for i, pos in enumerate(positions):
        tasks = list(itertools.product(("portable", "simd"), arms))
        rng.shuffle(tasks)
        for mode, arm in tasks:
            source = "base" if arm == "repeat" else arm
            name = f"{args.compiler}-{mode}-{source}"
            binary = work / "bin" / name
            if args.kind == "pad":
                binary = work / f"placement-{mode}-{source}" / f"front-{pads[i]:02}" / name
            elif args.kind == "probe":
                binary = work / "bin" / f"probe-{mode}-{source}"
            label = str(binary.relative_to(work))
            if label not in hashes:
                hashes[label] = hashlib.sha256(binary.read_bytes()).hexdigest()
            runner.unlink(missing_ok=True)
            runner.symlink_to(binary)
            env = {"P": "x" * (16 * pos)}
            if args.kind == "probe":
                samples = probe(runner, env, states)
            elif args.kind == "hardware":
                samples = [hardware(runner, fixture, env, golden[cases[0]["name"]])]
            else:
                samples = stock(runner, fixture, env, cases, states, golden, i == 0)
            rows.extend([pos, mode, arm, *sample] for sample in samples)
    result = dict(kind=args.kind, compiler=args.compiler, positions=positions, seed=256,
                  sha256=hashes, counters=states, samples=rows)
    if args.kind == "pad":
        result["placement_by_position"] = dict(zip(positions, pads))
    (dest / "samples.json").write_text(json.dumps(result) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("work", type=Path)
    parser.add_argument("run", help="new output directory name under work")
    parser.add_argument("kind", choices=["stock", "pad", "probe", "hardware"])
    parser.add_argument("compiler", choices=["198", "199"])
    parser.add_argument("--positions", type=int, default=64, choices=range(1, 257), metavar="1..256")
    args = parser.parse_args()
    if args.kind in ("pad", "probe") and args.compiler != "199":
        parser.error("the placement and probe experiments use Rust 1.99.1")
    if args.kind == "pad" and args.positions % 16:
        parser.error("the placement sweep needs complete sets of 16 positions")
    run(args)
