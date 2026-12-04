#!/usr/bin/env python3
"""Paired execution benchmark comparing accounting=true vs accounting=false.

Measures both compiled-once library calls (via `examples/compare`) and
whole-process CLI runs (`vibes run` vs `vibes run --no-accounting`) under
unlimited step and memory quotas. Both modes are verified to produce identical
results while `--no-accounting` reports zero execution counters.
"""

import argparse
import hashlib
import json
import math
import platform
import statistics
import subprocess
import time
from pathlib import Path

from compare import equal_json
from fixtures import benchmark_cases

REPRESENTATIVE = [
    "numeric_loop/unlimited",
    "array_map_select/unlimited",
    "record_build/unlimited",
    "glue_orders/unlimited",
    "json_transform/unlimited",
    "json_object_512/unlimited",
    "json_object_2048/unlimited",
]


def aoc_day2_fixture():
    """Deterministic 1,057-instruction AoC Day 2 Part Two submarine workload."""
    ops = ("forward", "down", "up")
    lines = []
    aim = 0
    horiz = 0
    depth = 0
    for i in range(1057):
        op = ops[(i * 7 + 3) % 3]
        x = (i * 5 + 1) % 9 + 1
        lines.append(f"{op} {x}")
        if op == "forward":
            horiz += x
            depth += aim * x
        elif op == "down":
            aim += x
        else:
            aim -= x
    expected = horiz * depth
    payload = "\n".join(lines)
    source = (
        "def run(input: string) -> int\n"
        "  aim = 0\n"
        "  horiz = 0\n"
        "  depth = 0\n"
        '  input.split("\\n").each { |line|\n'
        '    parts = line.split(" ")\n'
        "    cmd = parts.fetch(0)\n"
        "    x = parts.fetch(1).to_i\n"
        '    if cmd == "forward"\n'
        "      horiz += x\n"
        "      depth += aim * x\n"
        '    elsif cmd == "down"\n'
        "      aim += x\n"
        "    else\n"
        "      aim -= x\n"
        "    end\n"
        "  }\n"
        "  horiz * depth\n"
        "end\n"
    )
    cli_source = source + f"\nrun({json.dumps(payload)})\n"
    case = {
        "name": "aoc_day2_1057/unlimited",
        "source": source,
        "function": "run",
        "args": [payload],
        "expected": expected,
        "accounting": False,
    }
    return case, cli_source, f"{expected}\n"


def record_cli_fixture():
    """Allocation-heavy CLI script for paired `vibes run` timing."""
    rows = [
        {"price": 100 + i * 7, "qty": i % 5 + 1, "active": i % 7 != 0}
        for i in range(128)
    ]
    expected = 200 * sum(r["price"] * r["qty"] for r in rows if r["active"])
    source = (
        "def run -> int\n"
        "  rows = (0...128).map { |i| { price: 100 + i * 7, qty: i % 5 + 1, active: i % 7 != 0 } }\n"
        "  total = 0\n"
        "  200.times {\n"
        '    rows.each { |row|\n'
        '      next if !row["active"]\n'
        '      total += row["price"] * row["qty"]\n'
        "    }\n"
        "  }\n"
        "  total\n"
        "end\n"
        "\nrun\n"
    )
    return source, f"{expected}\n"


def build_compare_cases(aoc_case):
    by_name = {case["name"]: case for case in benchmark_cases()}
    base_cases = [aoc_case] + [by_name[name] for name in REPRESENTATIVE]
    stock_cases = []
    no_acc_cases = []
    for case in base_cases:
        label = case["name"].removesuffix("/unlimited")
        stock = dict(case, name=label, accounting=False, counters=True)
        no_acc = dict(case, name=label, accounting=False, counters=False)
        stock_cases.append(stock)
        no_acc_cases.append(no_acc)
    return stock_cases, no_acc_cases


def run_compare(binary, inputs_path, iterations, mode):
    result = subprocess.run(
        [str(binary), str(inputs_path), str(iterations), mode],
        check=True,
        text=True,
        stdout=subprocess.PIPE,
    )
    return {r["name"]: r for r in map(json.loads, result.stdout.splitlines())}


def measure_cli(vibes_bin, script_path, expected_stdout, no_accounting):
    cmd = [str(vibes_bin), "run"]
    if no_accounting:
        cmd.append("--no-accounting")
    cmd.append(str(script_path))
    start = time.perf_counter_ns()
    result = subprocess.run(cmd, capture_output=True, check=True, timeout=60)
    elapsed = time.perf_counter_ns() - start
    if result.stdout != expected_stdout.encode() or result.stderr:
        raise RuntimeError(
            f"{cmd}: expected stdout={expected_stdout!r}, "
            f"got stdout={result.stdout!r}, stderr={result.stderr!r}"
        )
    return elapsed


def verify_flat_stats(vibes_bin, script_path, expected_json):
    stock = subprocess.run(
        [str(vibes_bin), "--steps", "0", "--memory", "0", "--stats", str(script_path)],
        capture_output=True,
        text=True,
        check=True,
    )
    no_acc = subprocess.run(
        [
            str(vibes_bin),
            "--steps",
            "0",
            "--memory",
            "0",
            "--no-accounting",
            "--stats",
            str(script_path),
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    if stock.stdout.strip() != expected_json or no_acc.stdout.strip() != expected_json:
        raise RuntimeError(
            f"flat stdout mismatch: stock={stock.stdout!r}, no_acc={no_acc.stdout!r}, expected={expected_json!r}"
        )
    if no_acc.stderr.strip() != "steps=0 peak_bytes=0 retained_bytes=0":
        raise RuntimeError(f"expected zero stats, got {no_acc.stderr!r}")
    if stock.stderr.strip() == "steps=0 peak_bytes=0 retained_bytes=0":
        raise RuntimeError(f"expected non-zero stock stats, got {stock.stderr!r}")
    return stock.stderr.strip(), no_acc.stderr.strip()


def pct(before, after):
    return (after - before) / before * 100.0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compare-bin", required=True, type=Path)
    parser.add_argument("--vibes-bin", required=True, type=Path)
    parser.add_argument("--rounds", type=int, default=12)
    parser.add_argument("--cli-rounds", type=int, default=24)
    parser.add_argument("--target-ms", type=int, default=75)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    if args.rounds < 2 or args.rounds % 2 != 0:
        parser.error("--rounds must be a positive even integer")
    if args.cli_rounds < 2 or args.cli_rounds % 2 != 0:
        parser.error("--cli-rounds must be a positive even integer")

    compare_bin = args.compare_bin.resolve()
    vibes_bin = args.vibes_bin.resolve()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)

    aoc_case, aoc_cli_source, aoc_cli_stdout = aoc_day2_fixture()
    rec_cli_source, rec_cli_stdout = record_cli_fixture()
    stock_cases, no_acc_cases = build_compare_cases(aoc_case)

    stock_inputs = out / "inputs-stock.json"
    no_acc_inputs = out / "inputs-no-accounting.json"
    stock_inputs.write_text(json.dumps(stock_cases) + "\n")
    no_acc_inputs.write_text(json.dumps(no_acc_cases) + "\n")

    # 1. Validate identical outputs and zero counters for compiled-once cases.
    val_stock = run_compare(compare_bin, stock_inputs, 1, "validate")
    val_no_acc = run_compare(compare_bin, no_acc_inputs, 1, "validate")
    for case in stock_cases:
        name = case["name"]
        s_rec = val_stock[name]
        n_rec = val_no_acc[name]
        if not equal_json(json.loads(s_rec["result_json"]), case["expected"]):
            raise RuntimeError(f"{name}: stock result differs from expected")
        if s_rec["digest"] != n_rec["digest"] or s_rec["result_json"] != n_rec["result_json"]:
            raise RuntimeError(f"{name}: stock and no-accounting results differ")
        if s_rec["steps"] <= 0 or s_rec["tracked_peak_bytes"] <= 0:
            raise RuntimeError(f"{name}: expected positive stock counters, got {s_rec}")
        if (n_rec["steps"], n_rec["tracked_peak_bytes"], n_rec["tracked_retained_bytes"]) != (0, 0, 0):
            raise RuntimeError(f"{name}: expected zero no-accounting counters, got {n_rec}")

    # 2. Calibrate per-case iteration counts with a short pilot.
    pilot_stock = run_compare(compare_bin, stock_inputs, 5, "timing")
    pilot_no_acc = run_compare(compare_bin, no_acc_inputs, 5, "timing")
    target_ns = args.target_ms * 1_000_000
    for s_case, n_case in zip(stock_cases, no_acc_cases):
        name = s_case["name"]
        ns = max(pilot_stock[name]["ns_per_call"], pilot_no_acc[name]["ns_per_call"])
        iters = max(4, min(20_000, math.ceil(target_ns / max(ns, 1.0))))
        s_case["iterations"] = iters
        n_case["iterations"] = iters
    stock_inputs.write_text(json.dumps(stock_cases) + "\n")
    no_acc_inputs.write_text(json.dumps(no_acc_cases) + "\n")

    # 3. Paired alternating rounds (AB, BA, BA, AB, ...) for compiled-once timing.
    compiled_samples = {
        case["name"]: {"stock": [], "no_accounting": []} for case in stock_cases
    }
    for r in range(args.rounds):
        order = ("stock", "no_accounting") if (r % 4 in (0, 3)) else ("no_accounting", "stock")
        for mode in order:
            path = stock_inputs if mode == "stock" else no_acc_inputs
            records = run_compare(compare_bin, path, 0, "timing")
            for case in stock_cases:
                name = case["name"]
                if records[name]["digest"] != val_stock[name]["digest"]:
                    raise RuntimeError(f"{name}/{mode}: timed digest mismatch")
                compiled_samples[name][mode].append(records[name]["ns_per_call"])

    # 4. Paired alternating rounds for whole-process CLI timing.
    cli_workloads = [
        ("aoc_day2_1057", aoc_cli_source, aoc_cli_stdout, aoc_cli_stdout.strip()),
        ("record_totals_cli", rec_cli_source, rec_cli_stdout, rec_cli_stdout.strip()),
    ]
    cli_results = {}
    for name, src, expected_stdout, expected_json in cli_workloads:
        script_path = out / f"{name}.vibe"
        script_path.write_text(src)
        stock_stats_line, no_acc_stats_line = verify_flat_stats(vibes_bin, script_path, expected_json)
        # Warmup both modes once.
        measure_cli(vibes_bin, script_path, expected_stdout, False)
        measure_cli(vibes_bin, script_path, expected_stdout, True)
        samples = {"stock": [], "no_accounting": []}
        for r in range(args.cli_rounds):
            order = ("stock", "no_accounting") if (r % 4 in (0, 3)) else ("no_accounting", "stock")
            for mode in order:
                ns = measure_cli(vibes_bin, script_path, expected_stdout, mode == "no_accounting")
                samples[mode].append(ns)
        s_med = statistics.median(samples["stock"])
        n_med = statistics.median(samples["no_accounting"])
        paired_ratios = [
            pct(s, n) for s, n in zip(samples["stock"], samples["no_accounting"])
        ]
        cli_results[name] = {
            "stock_stats": stock_stats_line,
            "no_accounting_stats": no_acc_stats_line,
            "stock_median_ms": s_med / 1e6,
            "no_accounting_median_ms": n_med / 1e6,
            "median_change_pct": pct(s_med, n_med),
            "paired_median_change_pct": statistics.median(paired_ratios),
            "samples_ns": samples,
        }

    compiled_summary = {}
    for case in stock_cases:
        name = case["name"]
        s_list = compiled_samples[name]["stock"]
        n_list = compiled_samples[name]["no_accounting"]
        s_med = statistics.median(s_list)
        n_med = statistics.median(n_list)
        paired_ratios = [pct(s, n) for s, n in zip(s_list, n_list)]
        compiled_summary[name] = {
            "iterations": case["iterations"],
            "stock_steps": val_stock[name]["steps"],
            "stock_peak_bytes": val_stock[name]["tracked_peak_bytes"],
            "stock_retained_bytes": val_stock[name]["tracked_retained_bytes"],
            "no_accounting_steps": val_no_acc[name]["steps"],
            "no_accounting_peak_bytes": val_no_acc[name]["tracked_peak_bytes"],
            "no_accounting_retained_bytes": val_no_acc[name]["tracked_retained_bytes"],
            "stock_median_us": s_med / 1e3,
            "no_accounting_median_us": n_med / 1e3,
            "median_change_pct": pct(s_med, n_med),
            "paired_median_change_pct": statistics.median(paired_ratios),
            "samples_ns": compiled_samples[name],
        }

    summary = {
        "platform": platform.platform(),
        "machine": platform.machine(),
        "rounds": args.rounds,
        "cli_rounds": args.cli_rounds,
        "target_ms": args.target_ms,
        "binaries": {
            "compare": {
                "path": str(compare_bin),
                "sha256": hashlib.sha256(compare_bin.read_bytes()).hexdigest(),
            },
            "vibes": {
                "path": str(vibes_bin),
                "sha256": hashlib.sha256(vibes_bin.read_bytes()).hexdigest(),
            },
        },
        "compiled_once": compiled_summary,
        "cli": cli_results,
    }
    (out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")

    print("### Compiled-once paired execution (unlimited quotas)")
    print("| Case | Stock steps | Stock peak B | Stock µs | No-accounting µs | Change | Paired median |")
    print("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
    for name, row in compiled_summary.items():
        print(
            f"| {name} | {row['stock_steps']:,} | {row['stock_peak_bytes']:,} | "
            f"{row['stock_median_us']:.2f} | {row['no_accounting_median_us']:.2f} | "
            f"{row['median_change_pct']:+.2f}% | {row['paired_median_change_pct']:+.2f}% |"
        )
    print("\n### Whole-process CLI paired execution (`vibes run` vs `vibes run --no-accounting`)")
    print("| Case | Stock ms | No-accounting ms | Change | Paired median | Flat `--stats` (stock -> no-accounting) |")
    print("| --- | ---: | ---: | ---: | ---: | --- |")
    for name, row in cli_results.items():
        print(
            f"| {name} | {row['stock_median_ms']:.3f} | {row['no_accounting_median_ms']:.3f} | "
            f"{row['median_change_pct']:+.2f}% | {row['paired_median_change_pct']:+.2f}% | "
            f"`{row['stock_stats']}` -> `{row['no_accounting_stats']}` |"
        )


if __name__ == "__main__":
    main()
