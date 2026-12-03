"""Measure the VIBE-216 record fixtures with paired launch positions."""
import argparse
import gzip
import hashlib
import itertools
import json
import random
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "scripts"))
from fixtures import benchmark_cases

POINTS = "array_import_point_records/unlimited"
UPDATE = "record_update/metered"
REVISIONS = {"base": "9cc23027", "head": "6966adea"}
BUMPS = {"array": "10", "hash": "01", "both": "11"}


def cases(experiment):
    fixtures = {case["name"]: case for case in benchmark_cases()}
    update = fixtures[UPDATE]
    if experiment == "accounting":
        unlimited = fixtures["record_update/unlimited"]
        return [fixtures[POINTS], dict(fixtures[POINTS], name="points/no-counters", counters=False),
                unlimited, dict(unlimited, name="update/no-counters", counters=False)]
    if experiment != "slope":
        return [fixtures[POINTS], update]
    local = (update["source"]
             .replace("acc={ count: 0, total: 0 }", "count=0\ntotal=0")
             .replace('acc["total"]', "total").replace('acc["count"]', "count"))
    return [update, dict(update, name="half", args=[500], expected=125250),
            dict(update, name="empty", args=[0], expected=0),
            dict(update, name="local", source=local)]


def golden(revision):
    packed = subprocess.check_output([
        "git", "show", revision + ":tests/golden/conformance.counters.jsonl.gz"
    ], cwd=REPO)
    return {name: counts for name, *counts in
            map(json.loads, gzip.decompress(packed).splitlines()) if name in (POINTS, UPDATE)}


def measure(args):
    root = args.root.resolve()
    # Each invocation owns a fresh directory so a second run cannot retarget its launcher.
    output = root / args.run
    output.mkdir()
    fixtures = cases(args.experiment)
    path = output / "cases.json"
    path.write_text(json.dumps(fixtures))
    runner = output / "compare"
    arms = ["base", "repeat", "head"]
    if args.experiment == "heap":
        arms.extend(BUMPS)
    checks = {name: golden(rev) for name, rev in REVISIONS.items()}
    stats = {}
    hashes = {}
    samples = []
    rng = random.Random(args.seed)
    positions = rng.sample(range(256), args.positions)
    placements = [i % 16 for i in range(args.positions)]
    if args.placed:
        if args.experiment != "stock" or args.compiler != "199" or args.positions % 16:
            raise ValueError("matched links require Rust 1.99.1 stock and full sets of 16 placements")
        rng.shuffle(placements)
    for index, position in enumerate(positions):
        jobs = list(itertools.product(("portable", "simd"), arms))
        rng.shuffle(jobs)
        for scanner, arm in jobs:
            revision = "base" if arm in ("base", "repeat") else "head"
            kind = "-phase" if args.experiment == "phase" else ""
            binary = root / "bin" / f"{args.compiler}{kind}-{scanner}-{revision}"
            label = binary.name
            if args.placed:
                label = f"stock-{scanner}-{revision}/p{placements[index]:02}/compare"
                binary = args.placed.resolve() / label
            if label not in hashes:
                hashes[label] = hashlib.sha256(binary.read_bytes()).hexdigest()
            runner.unlink(missing_ok=True)
            runner.symlink_to(binary)
            env = {"P": "x" * (16 * position)}
            if args.experiment == "heap":
                env.update(DYLD_INSERT_LIBRARIES=str(root / "bump.dylib"), BUMP=BUMPS.get(arm, "00"))
            for action in (("validate", "timing") if index == 0 else ("timing",)):
                lines = subprocess.check_output([runner, path, "64", action], env=env).splitlines()
                for case, row in zip(fixtures, map(json.loads, lines), strict=True):
                    name = row["name"]
                    if name != case["name"]:
                        raise ValueError(f"unexpected case {name}")
                    if action == "validate" and json.loads(row["result_json"]) != case["expected"]:
                        raise ValueError(f"{binary.name} returned the wrong value for {name}")
                    counters = [row[k] for k in ("steps", "tracked_peak_bytes", "tracked_retained_bytes")]
                    if name in (POINTS, UPDATE) and counters != checks[revision][name]:
                        raise ValueError(f"{binary.name} disagrees with the golden counters for {name}")
                    state = [row["digest"], row["output_bytes"], *counters]
                    recorded = stats.setdefault(revision, {}).setdefault(name, state)
                    if state != recorded:
                        raise ValueError(f"{binary.name} disagrees with previous results for {name}")
                    if action == "timing":
                        sample = dict(position=position, scanner=scanner, arm=arm, name=name,
                                      ns_per_call=row["ns_per_call"])
                        if args.placed:
                            sample["placement"] = placements[index]
                        if args.experiment == "phase":
                            sample["phase_ns"] = row["phase_ns"]
                        samples.append(sample)
    for name, base in stats["base"].items():
        head = stats["head"][name]
        if base[:3] != head[:3] or base[4] != head[4]:
            raise ValueError(f"result, steps or retained bytes changed for {name}")
    result = dict(experiment=args.experiment, compiler=args.compiler, seed=args.seed,
                  positions=args.positions, calls=64, revisions=REVISIONS, sha256=hashes,
                  counters=stats, samples=samples)
    (output / "samples.json").write_text(json.dumps(result) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path, help="scratch directory containing bin/")
    parser.add_argument("run", help="new output directory name under root")
    parser.add_argument("experiment", choices=("stock", "heap", "phase", "slope", "accounting"))
    parser.add_argument("compiler", choices=("198", "199"))
    parser.add_argument("--positions", type=int, choices=range(1, 257), metavar="1..256", default=64)
    parser.add_argument("--seed", type=int, default=251)
    parser.add_argument("--placed", type=Path, help="VIBE-252 matched-link directory")
    measure(parser.parse_args())
