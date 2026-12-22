"""Export the exact VIBE-316 revisions into a new scratch directory."""
import json
from pathlib import Path
import shutil
import subprocess
import sys

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
STACK = "de3e259eb92a7fba9fb31686ec20998e6da80660"
ABLE = "e98f52b690dcaca96890b7b0b31494829b1455b1"
CASES = "7d804fbe0e1c84f21197b6b0a239c789ded24642"


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT)


def prepare(work):
    for commit in (STACK, ABLE, CASES):
        git("cat-file", "-e", commit + "^{commit}")
    work.mkdir()
    for name, commit in [("stack", STACK), ("exp", ABLE)]:
        target = work / name
        target.mkdir()
        with subprocess.Popen(["git", "archive", commit], cwd=ROOT, stdout=subprocess.PIPE) as archive:
            subprocess.run(["tar", "-xf", "-"], cwd=target, stdin=archive.stdout, check=True)
            if archive.wait():
                raise RuntimeError(f"cannot export {commit}")
    exp = work / "exp"
    subprocess.run(["git", "apply", str(HERE / "hooks.patch")], cwd=exp, check=True)
    shutil.copy(HERE / "inline.rs", exp / "src/vm")
    for name in ["zz_quota.rs", "interrupt.rs", "limits.json"]:
        shutil.copy(HERE / name, exp / "examples")
    shutil.copy(HERE / "measure.py", work)
    sys.path.insert(0, str(work / "stack/scripts"))
    import fixtures
    import xipkit_bench
    ordinary = json.loads(git("show", CASES + ":benchmarks/ordinary-programs/cases.json"))
    xip = [case for case, _ in xipkit_bench.load().values()]
    focus = ordinary[:7] + [c for c in xip if c["name"] in ("model/atlas", "model/mixer", "model/retail")]
    suites = {
        "xip": xip, "ordinary": ordinary, "focus": focus,
        "hot": ordinary[1:7] + [c for c in ordinary if c["name"] == "member-even"],
        "core": [c for c in fixtures.benchmark_cases() if c["accounting"]],
        "site": [c for c in fixtures.site_benchmark_cases() if c["accounting"]],
    }
    for name, cases in suites.items():
        (work / (name + ".json")).write_text(json.dumps(cases) + "\n")


if __name__ == "__main__":
    prepare(Path(sys.argv[1]).resolve())
