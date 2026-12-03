#!/usr/bin/env python3
"""Summarize timing spread, repeated alignment effects and same-binary noise."""

from __future__ import annotations

from collections import defaultdict
import gzip
import json
from pathlib import Path
from statistics import mean, median, quantiles
import sys

BUILDS = ("before", "regex")
ROUNDS = range(2)


def spread(values: list[float]) -> float:
    """Return the 95th/5th percentile ratio minus one, in percent."""
    low, *_, high = quantiles(values, n=20, method="inclusive")
    return change(high, low)


def change(value: float, reference: float) -> float:
    """Return the percentage change from the reference."""
    return (value / reference - 1) * 100


def compare(case: str, run: dict) -> dict:
    """Summarize two builds and the two aliases of one binary for one fixture."""
    samples = defaultdict(list)
    for row in run["timings"]:
        if row["case"] == case:
            samples[row["label"], row["layout"], row["round"]].append(row["ns"])
    pads = [row["pad"] for row in run["addresses"]["before"]]
    keys = [(pad, round_) for pad in pads for round_ in ROUNDS]
    labels = (*BUILDS, "control-a", "control-b")
    expected = {(label, *key) for label in labels for key in keys}
    if set(samples) != expected or any(len(values) != 2 for values in samples.values()):
        raise ValueError(f"{case}: incomplete sweep")

    times = {key: median(values) for key, values in samples.items()}
    controls = {key: mean([times["control-a", *key], times["control-b", *key]]) for key in keys}
    control_ratios = {key: times["control-b", *key] / times["control-a", *key] for key in keys}
    noise = spread([median([control_ratios[pad, r] for r in ROUNDS]) for pad in pads])
    result = {"control_spread": noise, "builds": {}}
    control_phase_spread = []
    for label in BUILDS:
        offsets = {row["pad"]: row["hot_offset"] for row in run["addresses"][label]}
        ratios = {key: times[label, *key] / controls[key] for key in keys}
        phases = defaultdict(list)
        control_phases = defaultdict(list)
        for (pad, round_), ratio in ratios.items():
            phase = (round_, offsets[pad])
            phases[phase].append(ratio)
            control_phases[phase].append(control_ratios[pad, round_])
        for round_ in ROUNDS:
            medians = [median(values) for (r, _), values in control_phases.items() if r == round_]
            control_phase_spread.append(change(max(medians), min(medians)))
        phase_rounds = {key: median(values) for key, values in phases.items()}
        phase_medians = {
            offset: median([phase_rounds[round_, offset] for round_ in ROUNDS])
            for offset in sorted(set(offsets.values()))
        }
        fast, slow = min(phase_medians, key=phase_medians.get), max(phase_medians, key=phase_medians.get)
        result["builds"][label] = {
            "placement_spread": spread([median([ratios[pad, r] for r in ROUNDS]) for pad in pads]),
            "phase_medians": phase_medians,
            "fast": fast,
            "slow": slow,
            "phase_changes": [change(phase_rounds[r, slow], phase_rounds[r, fast]) for r in ROUNDS],
        }

    phase_noise = max(control_phase_spread)
    result["control_phase_spread"] = phase_noise
    for build in result["builds"].values():
        build["repeatable"] = all(delta > phase_noise for delta in build["phase_changes"])
    result["repeatable"] = all(build["repeatable"] for build in result["builds"].values())
    return result


def main() -> None:
    """Read the archived sweep and print the spread and phase comparison for each fixture."""
    with gzip.open(Path(sys.argv[1]), "rt") as source:
        evidence = json.load(source)
    stock = defaultdict(list)
    for row in evidence["stock"]:
        stock[row["case"], row["label"]].append(row["ns"])
    result = {}
    for case in evidence["fixtures"]:
        result[case] = {
            "stock_ns": {label: median(stock[case, label]) for label in BUILDS},
            **{kind: compare(case, evidence[kind]) for kind in ("front", "isolated")},
        }
        if case in evidence["confirmation"]["fixtures"]:
            result[case]["confirmation"] = compare(case, evidence["confirmation"])
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
