"""Run the metered nested-record API call at paired launch and code positions."""
import argparse
import hashlib
import json
import random
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from json_fixtures import benchmark_cases


def measure(root):
    """Validate the packet, then time the paired revisions and base repeat."""
    name = "json_api_stringify_256k/metered"
    case, = (c for c in benchmark_cases() if c["name"] == name)
    expected = case.pop("expected")
    case["iterations"] = 10
    fixture = root / "witness.json"
    fixture.write_text(json.dumps([case], sort_keys=True))
    runner = root / "runner"
    phases = ["import", "check", "stringify"]
    counters = {}
    hashes = {}

    def launch(kind, mode, arm, placement, p, action):
        revision = "base" if arm == "repeat" else arm
        binary = root / kind / f"{revision}-{mode}"
        if placement is not None:
            binary = root / "placed" / f"{kind}-{mode}-{revision}" / f"p{placement:02}" / "compare"
        runner.unlink(missing_ok=True)
        runner.symlink_to(binary)
        if binary not in hashes:
            hashes[binary] = hashlib.sha256(binary.read_bytes()).hexdigest()
        output = subprocess.check_output([runner, fixture, "0", action], env={"P": "x" * (16 * p)})
        record = json.loads(output)
        observed = {k: record[k] for k in ("digest", "output_bytes", "steps", "tracked_peak_bytes",
                                             "tracked_retained_bytes")}
        if observed != counters.setdefault(revision, observed):
            raise ValueError(f"counter or result mismatch in {binary}")
        return record

    for arm in ("base", "head"):
        result = launch("stock", "portable", arm, None, 0, "validate")
        if json.loads(result["result_json"]) != expected:
            raise ValueError(f"{arm} disagrees with independent serialized output")
    for key in ("digest", "steps", "output_bytes", "tracked_retained_bytes"):
        if counters["base"][key] != counters["head"][key]:
            raise ValueError(f"witness changed across revisions: {key}")

    rng = random.Random(252)
    envs = rng.sample(range(256), 64)
    placements = list(range(16)) * 4
    rng.shuffle(placements)
    rows = []
    for i, (p, placement) in enumerate(zip(envs, placements)):
        jobs = [(kind, mode, arm, loc) for kind in ("stock", "probe")
                for mode in ("portable", "simd") for arm in ("base", "repeat", "head")
                for loc in (None, placement)]
        rng.shuffle(jobs)
        for kind, mode, arm, loc in jobs:
            result = launch(kind, mode, arm, loc, p, "timing")
            ns = {"total": result["ns_per_call"]}
            if kind == "probe":
                ns.update(zip(phases, result["phase_ns"], strict=True))
                ns["other"] = ns["total"] - sum(ns[k] for k in phases)
                if ns["other"] <= 0:
                    raise ValueError("overlapping timers")
            rows.append(dict(round=i, env=p, placement=loc, kind=kind, mode=mode, arm=arm, ns=ns))
        if i % 8 == 7:
            print(f"{i+1} paired environments", flush=True)
    result = dict(case=name, iterations=case["iterations"], seed=252, counters=counters,
                  expected_utf8_bytes=len(expected.encode()), samples=rows,
                  sha256={str(k.relative_to(root)): v for k, v in hashes.items()})
    (root / "samples.json").write_text(json.dumps(result) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    measure(parser.parse_args().root.resolve())
