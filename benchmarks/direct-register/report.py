"""Summarize the paired samples. Run without arguments for the archived data."""
import gzip
import json
from pathlib import Path
from statistics import geometric_mean, median
import sys


def collect(work):
    def read(name):
        return json.loads((work / name).read_text())

    groups = {}
    for suite in ("xip", "site", "core"):
        for case in read(suite + ".json"):
            name = case["name"]
            groups[name] = "models" if name.startswith("model/") else suite
    if len(groups) != 599:
        raise ValueError("expected 599 distinct ordinary programs")
    data = {"groups": groups, "counts": read("counts.json")}
    for arch in ("arm", "x86", "wasm"):
        times = read(arch + ".json")
        if len(times) != 625 or not groups.keys() <= times.keys():
            raise ValueError("missing cases")
        samples = {"times": times, "rss": read(arch + ".rss")}
        if arch != "wasm":
            for suite in ("hot", "site"):
                samples[suite] = read(f"{arch}-{suite}.json")
        data[arch] = samples
    profile = {}
    for row, counters in zip((work / "profile.jsonl").read_text().splitlines(),
                             (work / "profile.rows").read_text().splitlines(), strict=True):
        result = json.loads(row)
        rows = json.loads(counters)
        if sum(r[1] for r in rows) != result["steps"]:
            raise ValueError(result["name"])
        profile[result["name"]] = rows
    if profile.keys() != data["arm"]["times"].keys():
        raise ValueError("incomplete profile")
    data["profile"] = profile
    return data


def pair(samples, axis):
    return tuple(median(row[axis] for row in side) for side in samples)


def summarize(samples, names, axis=0):
    pairs = [pair(samples[n], axis) for n in names]
    a, b = (sum(side) / 1e6 for side in zip(*pairs))
    ratios = [x / y for x, y in pairs]
    failures = sum(y > 1.03 * x for x, y in pairs)
    print(f"{a:.3f} -> {b:.3f} ms, total {a/b:.3f}x, "
          f"geomean {geometric_mean(ratios):.3f}x, {failures} over 3% slower")


def report(data):
    groups = data["groups"]
    by_group = {g: [n for n in groups if groups[n] == g] for g in sorted(set(groups.values()))}
    for arch in ("arm", "x86", "wasm"):
        entry = data[arch]
        for group, names in [*by_group.items(), ("all", groups)]:
            print(arch, group, end=" ")
            summarize(entry["times"], names)
        print(arch, "compile", end=" ")
        summarize(entry["times"], groups, 1)
        print("RSS MiB", [round(median(s) / 2**20, 2) for s in entry["rss"].values()])
        if "site" in entry:
            print("site repeat", end=" ")
            summarize(entry["site"], by_group["site"])
            for name, samples in entry["hot"].items():
                a, b = pair(samples, 0)
                print(f"  {name} {a/1000:.2f} -> {b/1000:.2f} us, {a/b:.3f}x")
    for name, samples in data["counts"].items():
        print(name, "ns/call", pair(samples, 0), "instructions/process", pair(samples, 1))
    for group, names in by_group.items():
        rows = [data["profile"][name] for name in names]
        active = sum(any(col[0] for col in r[:3]) for r in rows)
        print(group, active, "using registers")
        for i, label in enumerate(("events", "steps", "ns")):
            print(label, [sum(col[i] for col in cells) for cells in zip(*rows, strict=True)])


if __name__ == "__main__":
    if len(sys.argv) == 2:
        with gzip.open("samples.json.gz", "wt") as out:
            json.dump(collect(Path(sys.argv[1])), out, separators=(",", ":"))
    else:
        with gzip.open(Path(__file__).with_name("samples.json.gz"), "rt") as src:
            report(json.load(src))
