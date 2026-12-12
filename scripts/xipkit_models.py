"""Compile named streams to fused Vibescript loops, without a DSL interpreter in the timer."""

from pathlib import Path
from textwrap import indent
from typing import NamedTuple

ROOT = Path(__file__).resolve().parents[1] / "benchmarks/xipkit/models"


class Stage(NamedTuple):
    title: str
    inputs: list[str]
    outputs: list[str]
    body: str


def operators(domain):
    """Load inline Vibescript operators. State above the separator lives across samples."""
    result = {}
    for path in [ROOT / "common.ops", ROOT / f"{domain}.ops"]:
        for section in path.read_text().split("@")[1:]:
            signature, body = section.strip().split("\n", 1)
            name, *parameters = signature.split()
            init, _, loop = body.rpartition("\n---\n")
            result[name] = parameters, init, loop
    return result


def pipeline(name, recipe, ops):
    first, *steps = recipe
    sources = [first]
    setup = []
    grid = first
    passes = []
    code = []
    for number, step in enumerate(steps, 1):
        op, *args = step.split(":")
        parameters, init, loop = ops[op]
        values = {"id": f"{op}{number}"}
        for key, arg in zip(parameters, args, strict=True):
            if arg.isidentifier():
                if arg not in sources:
                    sources.append(arg)
                arg = f"{arg}.fetch(i)"
            values[key] = arg
        if init:
            setup.append(init.format(**values))
        # A spatial operator reads neighbours from a completed raster.
        if "{grid}" in loop:
            if code:
                passes.append((grid, code))
                grid = values["id"] + "_input"
                code = []
            values["grid"] = grid
        code.append(loop.format(**values))
    args = ", ".join(f"{s}: array<int>" for s in sources)
    lines = [f"def self.{name}({args}) -> array<int>", "  out: array<int> = []"]
    lines.extend(indent(block, "  ") for block in setup)
    for source, operations in passes + [(grid, code)]:
        if source != first:
            lines.extend([f"  {source} = out", "  out = []"])
        lines.append(f"  for i in 0...{source}.length")
        lines.append(f"    x = {source}.fetch(i)")
        lines.extend(indent(block, "    ") for block in operations)
        lines.extend(["    out << x", "  end"])
    lines.extend(["  out", "end"])
    return sources, "\n".join(lines)


def shape(name, keys):
    fields = ", ".join(f"{k}: array<int>" for k in keys)
    return f"type {name} = {{ {fields} }}"


def record(keys):
    return "{ " + ", ".join(f"{k}: {k}" for k in keys) + " }"


def stage(section, ops):
    header, *rows = section.strip().splitlines()
    if not header.endswith("]"):
        raise ValueError(f"unterminated stage header: {header}")
    title, *outputs = header[:-1].split()
    inputs, computed, used = [], [], set()
    functions, calls = [], []
    for row in rows:
        if not row.strip() or row.startswith("#"):
            continue
        name, *recipe = row.split()
        sources, function = pipeline(name, recipe, ops)
        used.update(sources)
        for source in sources:
            if source not in computed and source not in inputs:
                inputs.append(source)
        if name in inputs + computed:
            raise ValueError(f"{title}: duplicate or forward reference to {name}")
        computed.append(name)
        functions.append("  # " + " ".join(recipe))
        functions.append(indent(function, "  "))
        calls.append(f"    {name} = {title}.{name}({', '.join(sources)})")
    unused = set(computed) - used - set(outputs)
    if unused or not set(outputs) <= set(computed):
        raise ValueError(f"{title}: check outputs and unused streams {unused}")
    lines = [shape(title + "Result", outputs), f"module {title}", *functions, "end",
             f"class {title}Pass", f"  @data: {title}Input",
             f"  def initialize(@data: {title}Input)", "  end",
             f"  def process -> {title}Result"]
    lines.extend(f'    {k} = @data["{k}"]' for k in inputs)
    lines.extend([*calls, "    " + record(outputs), "  end", "end"])
    return Stage(title, inputs, outputs, "\n".join(lines))


def assemble(stages):
    title, inputs = stages[0].title, stages[0].inputs
    lines = [shape(title + "Input", inputs)]
    driver = [f"def run(data: {title}Input) -> array<int>", "  report: array<int> = []"]
    prev = None
    for current in stages:
        title, keys, outputs, body = current
        if prev is not None:
            if set(keys) != set(prev.outputs):
                raise ValueError(f"{title}: mismatched streams {set(keys) ^ set(prev.outputs)}")
            lines.append(f"type {title}Input = {prev.title}Result")
        lines.append(body)
        arg = prev.title.lower() if prev else "data"
        var = title.lower()
        driver.append(f"  {var} = {title}Pass.new({arg}).process")
        for k in outputs:
            driver.append(f'  report << fingerprint({var}["{k}"])')
        prev = current
    lines.append("""def fingerprint(stream: array<int>) -> int
  assert stream.uniq.length > 1
  code = 1
  for value in stream
    code = (code * 257 + value) % 1000000007
  end
  code
end""")
    driver.extend(["  report", "end"])
    return "\n\n".join(lines + ["\n".join(driver)]) + "\n"


def workloads():
    for domain in ("mixer", "atlas", "retail"):
        ops = operators(domain)
        stages = [stage(section, ops)
                  for section in (ROOT / f"{domain}.flow").read_text().split("[")[1:]]
        for group in [[s] for s in stages] + [stages]:
            standalone = len(group) == 1
            name = domain + ("_" + group[0].title.lower() if standalone else "")
            size = {"atlas": 160, "retail": 224, "mixer": 384}[domain]
            modulus = 256 if domain == "atlas" and group[0].title != "Elevation" else 997
            data = {key: [(i * (19 + n) + i * i * 7 + 37 * n) % modulus for i in range(size)]
                    for n, key in enumerate(group[0].inputs)}
            yield "model/" + name, assemble(group), data
