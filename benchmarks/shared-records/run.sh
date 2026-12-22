#!/usr/bin/env bash
# Compile the probe beside the private parser in a disposable source tree.
set -euo pipefail
if [[ $# != 2 ]]; then
    echo "usage: run.sh FRESH_DIRECTORY ORDINARY_PROGRAMS_CASES_JSON" >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
mkdir "$1"
work=$(cd "$1" && pwd)
export TMPDIR="$work" CARGO_TARGET_DIR="$work/target"
git -C "$repo" archive de3e259eb92a7fba9fb31686ec20998e6da80660 | tar -x -C "$work"
PYTHONDONTWRITEBYTECODE=1 PYTHONPATH="$work/scripts" python3 - "$2" "$work" <<'PY'
import json
from pathlib import Path
import sys
import json_fixtures
import xipkit_inputs

cases, root = Path(sys.argv[1]), Path(sys.argv[2])
inputs = {case["name"]: case["args"][0] for case in json.loads(cases.read_text())
          if case["name"] == "retain-json"}
inputs["feed"] = xipkit_inputs.document()
for case in json_fixtures.benchmark_cases():
    if case["name"].startswith("json_api_parse_") and case["accounting"]:
        inputs[case["name"].split("/")[0]] = case["args"][0]
inputs["unique"] = json.dumps([{f"k{i}": i, "x": 1} for i in range(2000)], separators=(",", ":"))
for name, raw in inputs.items():
    (root / f"{name}.json").write_text(raw, encoding="utf-8")
PY
cd "$work"
mkdir -p src/json/parser
cp -R "$here/probe" src/json/parser/shared_records
printf '\n#[cfg(test)]\nmod shared_records;\n' >> src/json/parser.rs
cargo test --release --locked --lib shared_records:: -- --nocapture --test-threads=1
