"""Vary the script body on saved stock binaries, keeping the nested argument fixed."""
import argparse
import hashlib
import itertools
import json
import random
import subprocess
from pathlib import Path


def measure_controls(root, binaries):
    """Time the original call and its zero- and four-write controls."""
    original, = json.loads((root / "witness.json").read_text())
    body = original["source"]
    writer = "JSON.stringify(input)"
    if body.count(writer) != 1:
        raise ValueError("expected a single stringify in the witness")
    sources = {
        "one": body,
        "zero": body.replace(writer, '""'),
        "four": body.replace(writer, "\n".join([writer] * 4)),
        "untyped": 'def run(input: any) -> string\n""\nend',
    }
    for name, source in sources.items():
        case = dict(original, source=source, name=name)
        (root / f"control-{name}.json").write_text(json.dumps([case], sort_keys=True))

    runner = root / "control-runner"
    fixture = root / "controls-input"
    rng = random.Random(3252)
    rows = []
    stats = {}
    hashes = {}
    for p in rng.sample(range(256), 64):
        jobs = list(itertools.product(("portable", "simd"), ("base", "repeat", "head"), sources))
        rng.shuffle(jobs)
        for mode, arm, case in jobs:
            revision = "base" if arm == "repeat" else arm
            binary = binaries / f"{revision}-{mode}"
            if binary.name not in hashes:
                hashes[binary.name] = hashlib.sha256(binary.read_bytes()).hexdigest()
            runner.unlink(missing_ok=True)
            runner.symlink_to(binary)
            fixture.unlink(missing_ok=True)
            fixture.symlink_to(root / f"control-{case}.json")
            raw = subprocess.check_output([runner, fixture, "0", "timing"], env={"P": "x" * (16 * p)})
            record = json.loads(raw)
            observed = {k: record[k] for k in ("digest", "steps", "output_bytes", "tracked_peak_bytes",
                                                 "tracked_retained_bytes")}
            if observed != stats.setdefault(f"{revision}-{case}", observed):
                raise ValueError(f"counter or output mismatch in {binary} on {case}")
            rows.append([p, mode, arm, case, record["ns_per_call"]])
    for case in sources:
        for key in ("digest", "steps", "output_bytes", "tracked_retained_bytes"):
            if stats[f"base-{case}"][key] != stats[f"head-{case}"][key]:
                raise ValueError(f"control changed across revisions: {case} {key}")
    for revision in ("base", "head"):
        for a, b in [("one", "four"), ("zero", "untyped")]:
            if stats[f"{revision}-{a}"]["digest"] != stats[f"{revision}-{b}"]["digest"]:
                raise ValueError(f"unexpected {revision} result for {a} and {b}")
    result = dict(samples=rows, cases=sources, stats=stats, sha256=hashes,
                  columns=["env", "scanner", "arm", "body", "ns_per_call"],
                  seed=3252, iterations=original["iterations"])
    (root / "controls.json").write_text(json.dumps(result) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("binaries", type=Path, help="directory with base/head-portable/simd binaries")
    args = parser.parse_args()
    measure_controls(args.root.resolve(), args.binaries.resolve())
