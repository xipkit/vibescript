"""Build two source exports, with the same harness and no runtime switches."""
import json
from pathlib import Path
import shutil
import subprocess
import sys

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
BASE = "8cc9513bb2db7ead7ce93c2513ac9ec67e5fde1e"
ABLE = "e98f52b690dcaca96890b7b0b31494829b1455b1"


def prepare(work):
    work.mkdir()
    stack = work / "stack"
    stack.mkdir()
    with subprocess.Popen(["git", "archive", BASE], cwd=ROOT, stdout=subprocess.PIPE) as archive:
        subprocess.run(["tar", "-xf", "-"], cwd=stack, stdin=archive.stdout, check=True)
        if archive.wait():
            raise RuntimeError("cannot export stack oracle")
    (work / "quota.json").write_bytes(subprocess.check_output(
        ["git", "show", ABLE + ":prototype/quota.json"], cwd=ROOT))
    old = stack / "benchmarks/typed-register"
    shutil.copy(old / "limits.json", work)
    for name in ["zz_quota.rs", "interrupt.rs"]:
        source = (old / name).read_text()
        source = "".join(line for line in source.splitlines(keepends=True) if "zz_hist" not in line)
        if name == "interrupt.rs":
            source = source.replace("for body in [", 'for body in [\n        "for i in 0...1000000000\\n s += i\\n end",')
        (stack / "examples" / name).write_text(source)
    reg = work / "reg"
    shutil.copytree(stack, reg)
    subprocess.run(["git", "apply", HERE / "direct.patch"], cwd=reg, check=True)

    sys.path.insert(0, str(stack / "scripts"))
    import fixtures
    import xipkit_bench
    xip = [case for case, _ in xipkit_bench.load().values()]
    ordinary = json.loads((stack / "benchmarks/ordinary-programs/cases.json").read_text())
    suites = {
        "xip": xip, "ordinary": ordinary,
        "hot": ordinary[1:7] + [c for c in ordinary if c["name"] == "member-even"],
        "core": [c for c in fixtures.benchmark_cases() if c["accounting"]],
        "site": [c for c in fixtures.site_benchmark_cases() if c["accounting"]],
    }
    suites["all"] = xip + suites["site"] + suites["core"] + ordinary
    for name, cases in suites.items():
        (work / (name + ".json")).write_text(json.dumps(cases) + "\n")


if __name__ == "__main__":
    prepare(Path(sys.argv[1]).resolve())
