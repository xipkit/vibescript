"""Compare release builds of examples/compare at paired, shuffled launch positions."""
import argparse
import gzip
import hashlib
import itertools
import json
import platform
import random
import statistics
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "scripts"))
import fixtures
import json_fixtures

POINT = "array_import_point_records/unlimited"
PACKET = "json_api_stringify_256k/metered"
FIELDS = ("digest", "output_bytes", "steps", "tracked_peak_bytes", "tracked_retained_bytes")


def containers(value):
    if isinstance(value, dict):
        return 1 + sum(map(containers, value.values()))
    if isinstance(value, list):
        return 1 + sum(map(containers, value))
    return 0


def arms(experiment):
    # Each tuple selects a binary suffix and its runtime probe switches.
    if experiment == "layout":
        return {
            "old": ("old-probe", {"BUMP": "00"}),
            "compact": ("compact-probe", {"BUMP": "00"}),
            "bump": ("compact-probe", {"BUMP": "11"}),
            "old-pad": ("old-probe", {"BUMP": "00", "PAD": "1"}),
            "compact-pad": ("compact-probe", {"BUMP": "00", "PAD": "1"}),
        }
    if experiment == "trace":
        return {arm: (arm + "-probe", {"FINISH": "1"})
                for arm in ("old", "compact", "base", "head")}
    suffix = "-probe" if experiment == "phase" else ""
    return {arm: (("base" if arm == "repeat" else arm) + suffix, {})
            for arm in ("base", "repeat", "head")}


def main(args):
    rng = random.Random(args.seed)
    root = args.root.resolve()
    output = root / args.run
    output.mkdir()
    runner = output / "compare"
    point = next(c for c in fixtures.benchmark_cases() if c["name"] == POINT)
    packet = next(c for c in json_fixtures.benchmark_cases() if c["name"] == PACKET)
    if args.experiment == "trace":
        # Calling JSON.stringify imports the builtin namespace too. Keep the typed
        # argument, and require exactly one finish per container in its tree.
        packet = dict(packet, name="nested_packet_import/metered", expected="",
                      source=packet["source"].replace("JSON.stringify(input)", '""'))
    cases = [dict(point, iterations=96), dict(packet, iterations=12)]
    cases_file = output / "cases.json"
    cases_file.write_text(json.dumps(cases))
    frames = {c["name"]: containers(c["args"][0]) for c in cases}
    goldens = dict((k, v) for k, *v in map(json.loads, gzip.open(
        REPO / "tests/golden/conformance.counters.jsonl.gz", "rt")))
    scans = ["portable"] if args.experiment in ("trace", "layout") else ["portable", "simd"]
    variants = arms(args.experiment)
    if args.historical:
        if args.experiment != "stock":
            raise ValueError("--historical requires stock binaries")
        variants.update({arm: (arm, {}) for arm in ("old", "compact")})
    results, hashes, counters = [], {}, {}
    for index, position in enumerate(rng.sample(range(256), args.positions)):
        jobs = list(itertools.product(scans, variants))
        rng.shuffle(jobs)
        for scanner, arm in jobs:
            suffix, switches = variants[arm]
            binary = root / "bin" / f"{args.compiler}-{scanner}-{suffix}"
            if binary.name not in hashes:
                hashes[binary.name] = hashlib.sha256(binary.read_bytes()).hexdigest()
            runner.unlink(missing_ok=True)
            runner.symlink_to(binary)
            env = {"P": "x" * (16 * position), **switches}
            if args.experiment == "layout":
                env["DYLD_INSERT_LIBRARIES"] = str(root / "bump.dylib")
            for action in (["validate", "timing"] if index == 0 else ["timing"]):
                rows = subprocess.check_output([runner, cases_file, "0", action], env=env)
                for case, row in zip(cases, map(json.loads, rows.splitlines()), strict=True):
                    name = case["name"]
                    assert row["name"] == name
                    state = [row[k] for k in FIELDS]
                    assert state == counters.setdefault(suffix, {}).setdefault(name, state)
                    if suffix.startswith(("base", "head")) and name == POINT:
                        assert state[2:] == goldens[POINT]
                    if action == "validate":
                        assert json.loads(row["result_json"]) == case["expected"]
                        continue
                    sample = dict(position=position, scanner=scanner, arm=arm, name=name,
                                  ns=row["ns_per_call"])
                    if suffix.endswith("-probe"):
                        count = case["iterations"]
                        assert row["phase_calls"] == [count, count * frames[name] if "FINISH" in env else 0]
                        sample["import"], sample["finish"] = row["phase_ns"]
                    results.append(sample)
    if len(set(hashes.values())) != len(hashes):
        raise ValueError("two different compiler configurations produced identical executables")
    for name in frames:
        states = [records[name] for records in counters.values()]
        assert all(state[:3] == states[0][:3] and state[4] == states[0][4] for state in states)
        current = [records[name] for suffix, records in counters.items() if suffix.startswith(("base", "head"))]
        assert all(state == current[0] for state in current)
    result = dict(host=platform.machine(), kernel=platform.release(), compiler=args.compiler,
                  experiment=args.experiment, seed=args.seed, positions=args.positions,
                  sha256=hashes, counters=counters, container_counts=frames, samples=results)
    with gzip.open(output / "results.json.gz", "wt") as out:
        json.dump(result, out, separators=(",", ":"))
        out.write("\n")
    for scanner, name in itertools.product(scans, frames):
        for arm in variants:
            rows = [s for s in results if (s["scanner"], s["name"], s["arm"]) == (scanner, name, arm)]
            print(scanner, name, arm, *(round(statistics.median(r[k] for r in rows) / 1000, 2)
                  for k in ("ns", "import", "finish") if k in rows[0]))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("run", help="new output directory under ROOT")
    parser.add_argument("compiler", choices=("198", "199"))
    parser.add_argument("experiment", choices=("stock", "phase", "trace", "layout"))
    parser.add_argument("--positions", type=int, choices=range(1, 257), metavar="1..256", default=32)
    parser.add_argument("--historical", action="store_true", help="include old and compact stock builds")
    parser.add_argument("--seed", type=int, default=255)
    main(parser.parse_args())
