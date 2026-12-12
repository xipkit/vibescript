"""Compile named streams to fused Vibescript loops, without a DSL interpreter in the timer."""

from pathlib import Path
from textwrap import indent

ROOT = Path(__file__).resolve().parents[1] / "benchmarks/xipkit/models"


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
    code = [f"x = {first}.fetch(i)"]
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
            if len(code) > 1:
                grid = values["id"] + "_input"
                code.extend(["out << x", "end", grid + " = out", "out = []",
                             f"for i in 0...{grid}.length", f"x = {grid}.fetch(i)"])
            values["grid"] = grid
        code.append(loop.format(**values))
    args = ", ".join(f"{s}: array<int>" for s in sources)
    lines = [f"def self.{name}({args}) -> array<int>", "  out: array<int> = []"]
    lines.extend(indent(block, "  ") for block in setup)
    lines.append(f"  for i in 0...{first}.length")
    padding = "    "
    for block in code:
        if block == "end":
            padding = "  "
        lines.append(indent(block, padding))
        if block.startswith("for i in "):
            padding = "    "
    lines.extend(["    out << x", "  end", "  out", "end"])
    return sources, "\n".join(lines)


def shape(name, keys):
    fields = ", ".join(f"{k}: array<int>" for k in keys)
    return f"type {name} = {{ {fields} }}"


def record(keys):
    return "{ " + ", ".join(f"{k}: {k}" for k in keys) + " }"


def stage(section, ops):
    header, *rows = section.strip().splitlines()
    title, *outputs = header.split()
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
    return title, inputs, outputs, "\n".join(lines)


def assemble(stages):
    title, inputs, _, _ = stages[0]
    lines = [shape(title + "Input", inputs)]
    driver = [f"def run(data: {title}Input) -> array<int>", "  report: array<int> = []"]
    prev = None
    for title, keys, outputs, body in stages:
        if prev:
            if set(keys) != set(prev):
                raise ValueError(f"{title}: mismatched streams {set(keys) ^ set(prev)}")
            lines.append(f"type {title}Input = {prev_title}Result")
        lines.append(body)
        arg = prev_title.lower() if prev else "data"
        var = title.lower()
        driver.append(f"  {var} = {title}Pass.new({arg}).process")
        for k in outputs:
            driver.append(f'  report << fingerprint({var}["{k}"])')
        prev, prev_title = outputs, title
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
            name = domain + ("_" + group[0][0].lower() if standalone else "")
            size = {"atlas": 160, "retail": 224, "mixer": 384}[domain]
            modulus = 256 if domain == "atlas" and group[0][0] != "Elevation" else 997
            data = {key: [(i * (19 + n) + i * i * 7 + 37 * n) % modulus for i in range(size)]
                    for n, key in enumerate(group[0][1])}
            yield "model/" + name, assemble(group), data
