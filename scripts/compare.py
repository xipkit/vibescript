#!/usr/bin/env python3
"""Build, validate, and measure runtime or parser workloads in portable and SIMD builds.

Validation checks every build against the golden corpora and the fixture
expectations. Each build is recorded beside its binaries: the revision, the
compiler and build settings, and every binary's hash. --save-baseline preserves
a validated build with its record, and --baseline adds such a build of an
earlier revision to validation and timing, for before-and-after comparisons,
after checking that the same compiler and build settings made both builds.
Validation then reports each fixture whose accounting differs from the baseline
build of its flavor.
Paired timing reports the largest per-case median changes in each direction
for each flavor.
--cases times only the suite's cases whose names match, and the summary records
the run as partial. Each timing round shares one launch environment padding
across builds, recorded in the raw samples and as round_padding_bytes in the
summary. Timing summaries flag medians and rounds that may have been disturbed
by load.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path
from fixtures import parse_benchmark_cases, benchmark_cases, conformance_cases, site_benchmark_cases, text_benchmark_cases
from json_fixtures import benchmark_cases as json_benchmark_cases
from module_fixtures import materialize
import golden

ROOT=Path(__file__).resolve().parent.parent
BINS=ROOT/"benchmarks/bin"
CARGO=ROOT/"scripts/cargo"
VARIANTS=["rust-portable","rust-simd"]
# The golden corpora each Rust build is validated against.
GOLDEN_CORPORA="conformance,language,rejections,compatibility"
# The counters a validation record charges for its call: logical steps and tracked memory.
ACCOUNTING=["steps","tracked_peak_bytes","tracked_retained_bytes"]
# Each binary build() makes: its name in BINS, the example it builds and the features it enables.
BUILDS=[("rust-portable","compare",[]),("rust-simd","compare",["simd"]),("rust-portable-alloc","compare",["allocation-stats"]),("rust-simd-alloc","compare",["simd","allocation-stats"]),("golden-portable","golden",[]),("golden-simd","golden",["simd"])]
# Each flavor's preserved baseline build and the current build it is paired with; a baseline
# directory names its builds as the current ones are named.
BASELINE_PAIRS={flavor:(f"rust-before-{flavor}",f"rust-{flavor}") for flavor in ["portable","simd"]}
# The binaries a baseline preserves: each flavor's timing and allocation builds.
PRESERVED=[f"{current}{suffix}" for _,current in BASELINE_PAIRS.values() for suffix in ["","-alloc"]]
# The record beside a directory of binaries that says what built them, and its fields; see build_identity.
BUILD_RECORD="build.json"
RECORD_FIELDS={"revision":str,"uncommitted_changes":str,"rustc":str,"build_settings":dict,"binary_sha256":dict}
FULL_REVISION=re.compile("[0-9a-f]{40}")
# The environment variables through which Cargo takes compiler flags and profile settings from outside
# the repository.
BUILD_SETTINGS=re.compile(r"RUSTFLAGS|CARGO_ENCODED_RUSTFLAGS|CARGO_BUILD_RUSTFLAGS|CARGO_TARGET_\w+_RUSTFLAGS|CARGO_PROFILE_\w+")
# Like golden.py's counter drift, an accounting report prints only its first few fixtures.
SHOWN_CHANGES=10
SHOWN_TIMING_CHANGES=5
# Spread even short runs across a 4 KiB range while advancing the alignment by 16 bytes.
PADDING_STRIDE = 512 + 16
PADDING_SPAN = 4096
# The case generators that --suite chooses between.
SUITES={"core":benchmark_cases,"site":site_benchmark_cases,"json":json_benchmark_cases,"text":text_benchmark_cases,"parse":parse_benchmark_cases}


def run(cmd,**kwargs):
    return subprocess.run([str(x) for x in cmd],check=True,text=True,**kwargs)


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def build_identity() -> dict:
    """Describes the build that build() makes here: the checked-out revision and any uncommitted changes
    to tracked files, the `rustc -vV` of the compiler Cargo runs, and the build settings in the environment."""
    def output(cmd):
        return run(cmd,cwd=ROOT,capture_output=True).stdout
    # Cargo runs the compiler RUSTC names, then the one CARGO_BUILD_RUSTC (build.rustc) names, then rustc.
    rustc = next((os.environ[name] for name in ["RUSTC","CARGO_BUILD_RUSTC"] if name in os.environ), "rustc")
    return {
        "revision": output(["git","rev-parse","HEAD"]).strip(),
        "uncommitted_changes": output(["git","status","--porcelain","--untracked-files=no"]),
        "rustc": output([rustc,"-vV"]),
        "build_settings": {name: value for name, value in sorted(os.environ.items()) if BUILD_SETTINGS.fullmatch(name)},
    }


def build(out: Path, identity: dict) -> dict:
    """Builds every binary into BINS and records the build beside them; returns the record."""
    BINS.mkdir(parents=True,exist_ok=True)
    # An interrupted build must not leave an earlier record beside the binaries it replaced.
    (BINS/BUILD_RECORD).unlink(missing_ok=True)
    with (out/"build.log").open("w") as log:
        for name,example,features in BUILDS:
            cmd=[CARGO,"build","--offline","--release","--locked","--example",example,"--no-default-features"]
            if features: cmd += ["--features",",".join(features)]
            run(cmd,cwd=ROOT,stdout=log,stderr=log)
            shutil.copy2(ROOT/"target/release/examples"/example,BINS/name)
    record = {**identity, "binary_sha256": {name: sha256(BINS/name) for name, _, _ in BUILDS}}
    write_record(BINS, record)
    print("Built portable and SIMD timing, allocation-instrumented and golden binaries",flush=True)
    return record


def write_record(directory: Path, record: dict) -> None:
    (directory/BUILD_RECORD).write_text(json.dumps(record, indent=2, sort_keys=True) + "\n")


def load_build(directory: Path, names: list[str]) -> dict:
    """Reads the build record in a directory of binaries and checks the named binaries against it.

    Raises ValueError when the record is missing or malformed, or when a binary is missing or differs
    from its recorded hash."""
    path = directory/BUILD_RECORD
    try:
        record = json.loads(path.read_text())
    except FileNotFoundError:
        raise ValueError(f"{directory} has no {BUILD_RECORD} recording what built its binaries") from None
    except json.JSONDecodeError as error:
        raise ValueError(f"{path} is not JSON: {error}") from None
    if not (isinstance(record, dict) and record.keys() == RECORD_FIELDS.keys()
            and all(isinstance(record[field], kind) for field, kind in RECORD_FIELDS.items())):
        raise ValueError(f"{path} is not a build record with the fields {', '.join(RECORD_FIELDS)}")
    if not FULL_REVISION.fullmatch(record["revision"]):
        raise ValueError(f"{path} does not give a full commit hash")
    check_binaries(record, {name: directory/name for name in names}, path)
    return record


def check_binaries(record: dict, paths: dict[str, Path], recorded_in: Path) -> None:
    """Checks that each named binary has the hash its build record gives it."""
    for name, path in paths.items():
        if name not in record["binary_sha256"]:
            raise ValueError(f"{recorded_in} records no {name}")
        try:
            actual = sha256(path)
        except FileNotFoundError:
            raise ValueError(f"{path} is missing") from None
        if actual != record["binary_sha256"][name]:
            raise ValueError(f"{path} is not the {name} that {recorded_in} records; it was replaced after that build")


def check_pairing(baseline: dict, current: dict) -> None:
    """Checks that a baseline was built from its committed revision by the current build's compiler and
    with its build settings, so that a comparison measures only the change in source.

    Raises ValueError listing every difference."""
    problems = []
    if baseline["uncommitted_changes"]:
        problems.append("the baseline was built with uncommitted changes, so its revision does not describe it")
    old, new = baseline["rustc"].splitlines(), current["rustc"].splitlines()
    if old != new:
        problems.append("the baseline was built by a different compiler; rustc -vV gave"
                        + "".join(f"\n  baseline: {line}" for line in old if line not in new)
                        + "".join(f"\n  current:  {line}" for line in new if line not in old))
    for name in sorted(baseline["build_settings"].keys() | current["build_settings"].keys()):
        old, new = baseline["build_settings"].get(name), current["build_settings"].get(name)
        if old != new:
            problems.append(f"{name} was {'unset' if old is None else repr(old)} for the baseline "
                            f"and is {'unset' if new is None else repr(new)} for the current build")
    if problems:
        raise ValueError("\n".join(problems))


def save_baseline(directory: Path, record: dict) -> None:
    """Preserves the current build's timing and allocation binaries in a new directory for --baseline,
    with a build record listing only them."""
    directory.mkdir(parents=True)
    for name in PRESERVED:
        shutil.copy2(BINS/name, directory/name)
    saved = {**record, "binary_sha256": {name: record["binary_sha256"][name] for name in PRESERVED}}
    # The copies must be the binaries that were validated, and the record comes last, so that an
    # interrupted or failed save leaves no usable baseline.
    check_binaries(saved, {name: directory/name for name in PRESERVED}, BINS/BUILD_RECORD)
    write_record(directory, saved)
    print(f"Saved the build of {record['revision']} as a baseline in {directory}", flush=True)


def executable(variant,out):
    # A fixed entry path keeps argv and the initial process stack comparable.
    runner=out/"compare-runner"
    runner.unlink(missing_ok=True)
    runner.symlink_to(BINS/variant)
    return runner


def invoke(variant: str, fixtures: Path, n: int, mode: str, path: Path, *,
           padding_bytes: int | None = None) -> list[dict]:
    """Run a benchmark binary and record its launch padding when supplied."""
    runner = executable(variant, path.parent)
    env = None if padding_bytes is None else {
        **os.environ, "VIBESCRIPT_COMPARE_PADDING": "x" * padding_bytes,
    }
    with path.open("w") as output:
        run([runner, fixtures, n, mode], cwd=ROOT, stdout=output, env=env)
    records = [json.loads(line) for line in path.read_text().splitlines()]
    if padding_bytes is not None:
        with path.open("w") as output:
            for record in records:
                record["padding_bytes"] = padding_bytes
                output.write(json.dumps(record) + "\n")
    return records


def equal_json(actual,expected):
    if isinstance(actual,bool) or isinstance(expected,bool):
        return type(actual) is type(expected) and actual==expected
    if isinstance(actual,list) and isinstance(expected,list):
        return len(actual)==len(expected) and all(equal_json(a,b) for a,b in zip(actual,expected))
    if isinstance(actual,dict) and isinstance(expected,dict):
        return actual.keys()==expected.keys() and all(equal_json(actual[k],expected[k]) for k in actual)
    return actual==expected


def validate(out,baseline_revision=None):
    """Checks every build against the fixture expectations and the goldens, and returns the first build's output digests.

    With a baseline revision, also reports where each fixture's accounting differs from the baseline."""
    # A case whose purpose is a static rejection does not run; golden.py checks it.
    cases=[case for case in conformance_cases()+benchmark_cases()+json_benchmark_cases()+text_benchmark_cases()+parse_benchmark_cases() if "static_error" not in case]
    expected=materialize(cases,out)
    path=out/"validation-inputs.json"
    path.write_text(json.dumps(expected,ensure_ascii=False,sort_keys=True)+"\n")
    reference={case["name"]:case["expected"] for case in expected}
    output_reference={case["name"]:case for case in expected}
    digests={};accounts={}
    for variant in VARIANTS:
        records=invoke(variant,path,1,"validate",out/f"validation-{variant}.jsonl")
        assert len(records)==len(reference),(variant,len(records),len(reference))
        for record in records:
            result=json.loads(record["result_json"])
            assert equal_json(result,reference[record["name"]]),(variant,record["name"],repr(result)[:500],repr(reference[record["name"]])[:500])
            case=output_reference[record["name"]]
            for field in ["stdout_hex","stderr_hex"]:
                if case.get(field.removesuffix("_hex")):
                    assert record[field]==case[field],(variant,record["name"],field,record[field][:500],case[field][:500])
        digests[variant]={record["name"]:record["digest"] for record in records}
        accounts[variant]={record["name"]:tuple(record[field] for field in ACCOUNTING) for record in records}
        print(f"{variant}: {len(records)} shared cases match expected results",flush=True)
    for name in [c["name"] for c in benchmark_cases()]:
        assert len({digests[v][name] for v in VARIANTS})==1,(name,"output digest differs")
    # Both Rust implementations must charge identical work and allocation capacity.
    assert accounts["rust-portable"]==accounts["rust-simd"],"Rust accounting differs between portable and SIMD"
    if baseline_revision: report_accounting(out,baseline_revision,accounting_changes(accounts),len(reference))
    for flavor in ["portable","simd"]:
        print(f"golden-{flavor}:",flush=True)
        assert golden.main(["--no-build","--harness",str(BINS/f"golden-{flavor}"),"--corpus",GOLDEN_CORPORA])==0,f"golden-{flavor} differs from the goldens"
    return digests[VARIANTS[0]]


def accounting_changes(accounts):
    """Pairs each fixture's validation records from the baseline and current builds of each flavor.

    Returns the pairs whose accounting differs, in fixture order."""
    changes=[]
    for name in accounts["rust-portable"]:
        for flavor,(before,current) in BASELINE_PAIRS.items():
            old,new=accounts[before][name],accounts[current][name]
            if old!=new: changes.append({"name":name,"flavor":flavor,"before":dict(zip(ACCOUNTING,old)),"after":dict(zip(ACCOUNTING,new))})
    return changes


def report_accounting(out,revision,changes,records):
    """Saves every accounting change against the baseline and prints how many records of each flavor changed, which way each counter moved, and the first changed fixtures."""
    with (out/"accounting-changes.jsonl").open("w") as saved:
        for change in changes: saved.write(json.dumps(change)+"\n")
    print(f"Accounting against baseline {revision}, every change saved to accounting-changes.jsonl:",flush=True)
    for flavor,(before,current) in BASELINE_PAIRS.items():
        changed=[change for change in changes if change["flavor"]==flavor]
        moves="".join(f"; {field} {sum(c['after'][field]>c['before'][field] for c in changed)} higher, {sum(c['after'][field]<c['before'][field] for c in changed)} lower" for field in ACCOUNTING)
        print(f"{current}: {len(changed)} of {records} validation records differ from {before}{moves if changed else ''}",flush=True)
    fixtures={}
    for change in changes:
        detail=", ".join(f"{field} {change['before'][field]} -> {change['after'][field]}" for field in ACCOUNTING if change["before"][field]!=change["after"][field])
        fixtures.setdefault(change["name"],[]).append((change["flavor"],detail))
    for name,flavors in list(fixtures.items())[:SHOWN_CHANGES]:
        if len({detail for _,detail in flavors})==1:
            print(f"  {name} ({', '.join(flavor for flavor,_ in flavors)}): {flavors[0][1]}",flush=True)
        else:
            print(f"  {name} "+"; ".join(f"({flavor}): {detail}" for flavor,detail in flavors),flush=True)
    if len(fixtures)>SHOWN_CHANGES: print(f"  and {len(fixtures)-SHOWN_CHANGES} more fixtures",flush=True)


def timing_reliability(summary):
    """Assess each binary against its own fastest samples; rounds are one-based."""
    cases=summary["cases"]
    rounds=summary["rounds"]
    reliability={}
    for variant in next(iter(cases.values())):
        slow=[0]*rounds
        pulled_up=0
        for case in cases.values():
            timing=case[variant]
            best=min(timing["samples_ns"])
            pulled_up += timing["median_ns"]>1.2*best
            for index,sample in enumerate(timing["samples_ns"]):
                slow[index] += sample>1.4*best
        disturbed=[index+1 for index,count in enumerate(slow) if count>len(cases)/2]
        reliability[variant]={"disturbed_rounds":disturbed,"pulled_up_medians":pulled_up,"case_count":len(cases),"reliable":len(disturbed)<rounds/2 and pulled_up<=len(cases)*0.05}
    return reliability


def case_pattern(text):
    """Compiles a --cases pattern, reporting a malformed one as a usage error."""
    try:
        return re.compile(text)
    except re.error as error:
        raise argparse.ArgumentTypeError(f"{text!r} is not a regular expression: {error}") from None


def select(suite,patterns):
    """Returns the suite's cases whose names match any of the patterns, or all of them when there are none, and a record of the choice.

    A pattern matches anywhere in a name. Each must match at least one case."""
    cases=SUITES[suite]()
    unmatched=[pattern.pattern for pattern in patterns if not any(pattern.search(case["name"]) for case in cases)]
    if unmatched:
        raise ValueError(f"no {suite} case name matches {', '.join(map(repr,unmatched))}")
    chosen=[case for case in cases if not patterns or any(pattern.search(case["name"]) for pattern in patterns)]
    return chosen,{"suite":suite,"patterns":[pattern.pattern for pattern in patterns],"case_count":len(chosen),"suite_case_count":len(cases),"partial":len(chosen)<len(cases)}


def coverage(selection):
    """Describes how much of its suite a selection times."""
    return f"{selection['case_count']} of {selection['suite_case_count']} {selection['suite']} cases"


def report_timing_changes(summary: dict, baseline_revision: str) -> None:
    """Print the largest paired median changes by relative size within each flavor."""
    selection = summary["selection"]
    partial = " (partial run)" if selection["partial"] else ""
    print(f"Median timing changes from baseline {baseline_revision} to current", flush=True)
    print(f"Timing coverage: {coverage(selection)}{partial}. All timings in summary.json.", flush=True)

    reliability = summary["timing_reliability"]
    for flavor, (before, current) in BASELINE_PAIRS.items():
        baseline_status = "ok" if reliability[before]["reliable"] else "UNRELIABLE"
        current_status = "ok" if reliability[current]["reliable"] else "UNRELIABLE"
        print(f"{flavor} timing reliability (baseline: {baseline_status}, current: {current_status})", flush=True)

        slowdowns, speedups = [], []
        zero_baselines = 0
        for name, timings in summary["cases"].items():
            old_ns = timings[before]["median_ns"]
            new_ns = timings[current]["median_ns"]
            if old_ns == 0:
                zero_baselines += 1
                continue
            if old_ns != new_ns:
                percent = 100 * (new_ns - old_ns) / old_ns
                changes = slowdowns if percent > 0 else speedups
                changes.append((percent, name, old_ns, new_ns))
        if zero_baselines:
            print(f"  Cases with zero baseline median: {zero_baselines} (relative change unavailable)", flush=True)

        for label, changes in [("slowdowns", slowdowns), ("speedups", speedups)]:
            if not changes:
                print(f"  No {label}", flush=True)
                continue
            shown = sorted(changes, key=lambda change: (-abs(change[0]), change[1]))[:SHOWN_TIMING_CHANGES]
            print(f"  Largest {label} ({len(shown)} of {len(changes)})", flush=True)
            for percent, name, old_ns, new_ns in shown:
                print(f"    {name}: {percent:+.2f}% ({old_ns:,.2f} -> {new_ns:,.2f} ns)", flush=True)


def measure(out, rounds, target_ms, expected, cases, selection, *, baseline_revision: str | None = None) -> None:
    """Measure and save each binary's timings, allocations and RSS, then report paired changes if requested."""
    cases=[{k:v for k,v in case.items() if k!="expected"} for case in cases]
    path=out/"measurement-inputs.json";path.write_text(json.dumps(cases,ensure_ascii=False,sort_keys=True)+"\n")
    pilot={};pilot_digests={}
    for variant in VARIANTS:
        records=invoke(variant,path,20,"timing",out/f"pilot-{variant}.jsonl")
        pilot[variant]={r["name"]:r["ns_per_call"] for r in records}
        pilot_digests[variant]={r["name"]:r["digest"] for r in records}
    if selection["suite"]=="site":
        # Site programs are validated elsewhere; here every build must agree with the first.
        expected=pilot_digests[VARIANTS[0]]
        for variant in VARIANTS:
            for name,digest in pilot_digests[variant].items():
                assert digest==expected[name],(variant,name,"output differs from "+VARIANTS[0])
    for case in cases:
        slowest=max(pilot[v][case["name"]] for v in VARIANTS)
        case["iterations"]=max(20,min(100000,int(target_ms*1_000_000/slowest)))
    path.write_text(json.dumps(cases,ensure_ascii=False,sort_keys=True)+"\n")
    samples={variant:{case["name"]:[] for case in cases} for variant in VARIANTS}
    order=[]
    round_padding_bytes = [index * PADDING_STRIDE % PADDING_SPAN for index in range(rounds)]
    for round_index, padding_bytes in enumerate(round_padding_bytes):
        width=len(VARIANTS)
        base=VARIANTS if (round_index//width)%2==0 else list(reversed(VARIANTS))
        variants=base[round_index%width:]+base[:round_index%width]
        order.append(variants)
        for variant in variants:
            records = invoke(variant, path, 0, "timing", out/f"round-{round_index:02}-{variant}.jsonl",
                             padding_bytes=padding_bytes)
            for record in records:
                assert record["digest"]==expected[record["name"]],(variant,record["name"],"result changed")
                samples[variant][record["name"]].append(record["ns_per_call"])
        print(f"Measured round {round_index+1}/{rounds}",flush=True)
    allocations={};rss={}
    for variant in VARIANTS:
        records=invoke(variant+"-alloc",path,100,"alloc",out/f"allocations-{variant}.jsonl")
        allocations[variant]={r["name"]:{k:r[k] for k in ["alloc_bytes","allocations","steps","tracked_peak_bytes","tracked_retained_bytes"]} for r in records}
        for record in records: assert record["digest"]==expected[record["name"]]
        rss[variant]={}
        for index,case in enumerate(cases):
            rss_input=out/"rss-input.json"
            rss_input.write_text(json.dumps([case],ensure_ascii=False)+"\n")
            rss_file=out/f"rss-{variant}-{index}.txt"
            with rss_file.open("w") as err,(out/f"rss-{variant}-{index}.jsonl").open("w") as output:
                run([sys.executable,ROOT/"scripts/rss.py",executable(variant,out),rss_input,20,"timing"],cwd=ROOT,stdout=output,stderr=err)
            line=next(line for line in rss_file.read_text().splitlines() if "maximum resident set size" in line.lower())
            rss[variant][case["name"]]=int(line.split()[0])
    summary = {
        "selection": selection, "rounds": rounds, "order": order,
        "round_padding_bytes": round_padding_bytes, "peak_rss_bytes": rss, "cases": {},
    }
    for case in cases:
        name=case["name"];summary["cases"][name]={}
        for variant in VARIANTS:
            times=samples[variant][name]
            summary["cases"][name][variant]={"median_ns":statistics.median(times),"min_ns":min(times),"max_ns":max(times),"samples_ns":times,"peak_rss_bytes":rss[variant][name],**allocations[variant][name]}
    summary["timing_reliability"]={variant:{**report,"partial":selection["partial"]} for variant,report in timing_reliability(summary).items()}
    (out/"summary.json").write_text(json.dumps(summary,indent=2)+"\n")
    print(f"Timing, allocations, and process RSS saved to {out}",flush=True)
    partial=f" (partial run: {coverage(selection)})" if selection["partial"] else ""
    for variant,report in summary["timing_reliability"].items():
        print(f"{variant}: disturbed rounds {report['disturbed_rounds']} of {rounds}; medians >1.2x own best: {report['pulled_up_medians']}/{report['case_count']}; {'ok' if report['reliable'] else 'UNRELIABLE'}{partial}",flush=True)
        if not report["reliable"]:
            print(f"WARNING: {variant} timing is UNRELIABLE; machine load may have disturbed the run. Rerun on a quiet machine before drawing performance conclusions.",file=sys.stderr,flush=True)
    if baseline_revision is not None:
        report_timing_changes(summary, baseline_revision)


def cpu_name():
    if sys.platform=="darwin":
        return run(["sysctl","-n","machdep.cpu.brand_string"],capture_output=True).stdout.strip()
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                return line.split(":",1)[1].strip()
    except OSError:
        pass
    return platform.processor()


def main():
    parser=argparse.ArgumentParser();parser.add_argument("--out",type=Path,default=ROOT/"benchmarks/results"/time.strftime("%Y-%m-%d-%H%M%S"));parser.add_argument("--skip-build",action="store_true");parser.add_argument("--validate-only",action="store_true");parser.add_argument("--rounds",type=int,default=8);parser.add_argument("--target-ms",type=float,default=75);parser.add_argument("--suite",choices=list(SUITES),default="core",help="core micro-benchmarks, site programs, API JSON, glue text, or parser workloads")
    parser.add_argument("--cases",type=case_pattern,action="append",default=[],metavar="PATTERN",help="time only the suite's cases whose names match this regular expression anywhere; repeat to add cases. Validation still covers every case")
    parser.add_argument("--baseline",type=Path,metavar="DIR",help="a build of an earlier revision preserved by --save-baseline. Its timing and allocation binaries join validation and timing, which report per-case accounting differences and the largest median timing changes from them. The baseline must have been built by the current build's compiler with its build settings")
    parser.add_argument("--save-baseline",type=Path,metavar="DIR",help="after validation, preserve the current build's timing and allocation binaries and its build record in DIR, a new directory, for --baseline. The build must have no uncommitted changes to tracked files")
    args=parser.parse_args()
    cases=selection=None
    if args.validate_only:
        if args.cases: parser.error("--cases chooses cases to time, and --validate-only times none")
    else:
        try:
            cases,selection=select(args.suite,args.cases)
        except ValueError as error:
            parser.error(f"--cases: {error}")
        if selection["partial"]: print(f"Timing {coverage(selection)} chosen by --cases, a partial run: {', '.join(case['name'] for case in cases)}",flush=True)
    # Without a build, the binaries' own record describes them; otherwise the build will.
    if args.skip_build:
        try:
            current=load_build(BINS,[name for name,_,_ in BUILDS])
        except ValueError as error:
            parser.error(f"--skip-build: {error}; build without --skip-build")
    else:
        current=build_identity()
    baseline=None
    if args.baseline:
        baseline_dir=args.baseline.resolve()
        try:
            baseline=load_build(baseline_dir,PRESERVED)
            check_pairing(baseline,current)
        except ValueError as error:
            parser.error(f"--baseline: {error}")
    if args.save_baseline:
        if current["uncommitted_changes"]:
            parser.error("--save-baseline: the build has uncommitted changes to tracked files, so its revision would not describe the baseline; commit them first:\n"+current["uncommitted_changes"])
        if args.save_baseline.exists():
            parser.error(f"--save-baseline: {args.save_baseline} already exists")
    if baseline:
        BINS.mkdir(parents=True,exist_ok=True)
        for before,name in BASELINE_PAIRS.values():
            for suffix in ["","-alloc"]:
                shutil.copy2(baseline_dir/f"{name}{suffix}",BINS/f"{before}{suffix}")
            VARIANTS.append(before)
    if args.target_ms<=0 or (not args.validate_only and (args.rounds<len(VARIANTS) or args.rounds%len(VARIANTS))):
        parser.error("use a positive target time and a round count that is a positive multiple of the variant count")
    out=args.out.resolve();out.mkdir(parents=True,exist_ok=False)
    if not args.skip_build: current=build(out,current)
    baseline_revision=baseline["revision"] if baseline else None
    metadata={"platform":platform.platform(),"machine":platform.machine(),"cpu":cpu_name(),"build":current,"source_revision":run(["git","rev-parse","HEAD"],cwd=ROOT,capture_output=True).stdout.strip(),"dirty":run(["git","status","--porcelain"],cwd=ROOT,capture_output=True).stdout,"binary_sha256":{name:sha256(BINS/name) for name in VARIANTS},"target_ms":args.target_ms,"command":sys.argv}
    metadata["baseline_build"]=baseline
    metadata["execution_path"]=str(out/"compare-runner")
    if sys.platform.startswith("linux"):
        metadata["personality"]=Path("/proc/self/personality").read_text().strip()
        metadata["cpu_affinity"]=sorted(os.sched_getaffinity(0))
    metadata["allocation_binary_sha256"]={name+"-alloc":sha256(BINS/(name+"-alloc")) for name in VARIANTS}
    (out/"environment.json").write_text(json.dumps(metadata,indent=2)+"\n")
    expected=validate(out,baseline_revision)
    if args.save_baseline: save_baseline(args.save_baseline.resolve(),current)
    if not args.validate_only: measure(out,args.rounds,args.target_ms,expected,cases,selection,baseline_revision=baseline_revision)


if __name__=="__main__": main()
