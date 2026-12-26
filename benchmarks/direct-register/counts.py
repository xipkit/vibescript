"""Repeat the site regression and call kernels under macOS time(1)."""
import json
import os
from pathlib import Path
import re
import subprocess

cases = {c["name"]: c for c in json.loads(Path("all.json").read_text())}
probes = {
    "site/rosettacode/popular/abundant_odd_numbers.vibe/metered": 20000,
    "call-in-loop": 250,
    "call-fib-20": 125,
}
samples = {}
for name, iterations in probes.items():
    Path("one.json").write_text(json.dumps([cases[name]]))
    pair = [[], []]
    expected = None
    for round_number in range(6):
        for i in (round_number % 2, 1 - round_number % 2):
            tree = ["stack", "reg"][i]
            cmd = ["/usr/bin/time", "-l", f"{tree}/target/release/examples/compare",
                   "one.json", str(iterations), "timing"]
            run = subprocess.run(cmd, env=dict(os.environ, TZ="America/Detroit"),
                                 capture_output=True, text=True, check=True)
            row = json.loads(run.stdout)
            if expected is not None and row["digest"] != expected:
                raise ValueError(name)
            expected = row["digest"]
            count = int(re.search(r"(\d+)\s+instructions retired", run.stderr)[1])
            pair[i].append([row["ns_per_call"], count])
    samples[name] = pair
print(json.dumps(samples))
