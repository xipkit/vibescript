"""Match profiled Mach-O routines across both revisions, with and without clocks."""
import argparse
import json
import re
import struct
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "mixed-text-placement"))
from relink import write_padding


# Rust 1.99.1 symbol suffixes. The generic buffer gained a const parameter.
ROUTINES = """
11CallContext12import_value 11CallContext4open 4Keys6import 4Keys7records
5Bytes6import 4Hash12from_entries 5Value10from_array 5Value9from_hash
5value6import5Frame(?:Kb0_)?E4pushB7_
BufferTNtNtB7_5value5ValueB(?:S_EE|Z_EKb0_E)6ensureB7_
5types5visit 5types11append_hash 4Hash11find_hashed 4Hash4find
4hash12values_depth 4KindNtNt.*5Clone5clone 3ptr9drop_glueNtNt.*5value4KindEBF_
7destroy6unique 7destroy7discard 3ptr9drop_glueNtNt.*4hash4HashEBF_
4json20stringify_with_limit 6writer12write_string 6writer10write_text
4scan10run_prefix 4scan10rune_width 6Output7put_run 6Output4push
6Output6extend 6Output4grow 5Steps6charge 11CallContext13charge_slowly
11CallContext10work_bytes 11CallContext12check_memory 11CallContext11charge_each
Bufferh(?:Kb0_)?E6extendB7_
""".split()


def entries(binary):
    """Keep every text address, including duplicate private symbol names."""
    table = {}
    raw = subprocess.check_output(["nm", "-n", binary], text=True)
    for line in raw.splitlines():
        fields = line.split()
        if len(fields) == 3 and fields[1].lower() == "t":
            table.setdefault(fields[2], []).append(int(fields[0], 16))
    return table


def relax_text(source, target):
    """Allow four-byte placement in a copy of a thin arm64 Mach-O input."""
    data = bytearray(source.read_bytes())
    magic, arch, _, filetype, ncmds = struct.unpack_from("<5I", data)
    if (magic, arch, filetype) != (0xfeedfacf, 0x0100000c, 1):
        raise ValueError(f"expected an arm64 Mach-O object at {source}")
    offset = 32
    for _ in range(ncmds):
        cmd, size = struct.unpack_from("<II", data, offset)
        if cmd == 0x19:  # LC_SEGMENT_64
            count, = struct.unpack_from("<I", data, offset + 64)
            for i in range(count):
                section = offset + 72 + i * 80
                name, segment = struct.unpack_from("<16s16s", data, section)
                if (name.rstrip(b"\0"), segment.rstrip(b"\0")) == (b"__text", b"__TEXT"):
                    struct.pack_into("<I", data, section + 52, 2)
                    target.write_bytes(data)
                    return
        offset += size
    raise ValueError(f"missing text section in {source}")


class Build:
    """A captured link and its ordered hot routines for one configuration."""

    def __init__(self, root, kind, mode, arm):
        self.label = f"{kind}-{mode}-{arm}"
        self.work = root / "placed" / self.label
        link = root / ("links" if kind == "stock" else "links-probe") / mode / arm
        self.args = json.loads((link / "link.json").read_text())
        original = entries(root / kind / f"{arm}-{mode}")
        obj, = link.glob("*.vibescript-*.o")
        # Thin LTO makes private copies in multiple objects. Use the runtime's
        # copy and audit its address between the two surrounding pad symbols.
        runtime = entries(obj)
        objects = self.work / "objects"
        objects.mkdir(parents=True, exist_ok=True)
        for source in (obj, *link.glob("*.compare.*.o")):
            target = objects / source.name
            relax_text(source, target)
            self.args[self.args.index(str(source))] = str(target)
        self.names = []
        self.order = []
        for i, pattern in enumerate(ROUTINES):
            name, = (s for s in original if re.search(pattern + "$", s))
            qualified = name
            if len(original[name]) > 1:
                if name not in runtime:
                    raise ValueError(f"{name} missing in runtime object")
                qualified = f"{obj.name}:{name}"
            self.names.append(name)
            self.order.extend([f"_placement_{i}", qualified])
        self.order.append("_placement_end")

    def relink(self, index, pads):
        """Link one placement and verify that every routine occupies its assigned slot."""
        out = self.work / index
        out.mkdir(parents=True, exist_ok=True)
        write_padding(out, list(zip(self.order[::2], [*pads, 4], strict=True)), self.order)
        cmd = self.args.copy()
        cmd[cmd.index("-o") + 1] = str(out / "compare")
        subprocess.run(["cc", *cmd, str(out / "pad.o"), "-Wl,-order_file," + str(out / "order.txt")],
                       check=True)
        table = entries(out / "compare")
        addresses = []
        for i, name in enumerate(self.names):
            start, = table[self.order[2 * i]]
            end, = table[self.order[2 * i + 2]]
            hits = [pc for pc in table[name] if start < pc < end]
            if len(hits) != 1 or hits[0] != start + pads[i]:
                raise ValueError(f"{self.label} slot {i} {name}: {start:x} + {pads[i]}, {hits}, {end:x}")
            addresses.append(hits[0])
        return addresses


def place(root):
    """Audit the same set of entry addresses across all eight configurations."""
    builds = [Build(root, kind, mode, arm) for kind in ("stock", "probe")
              for mode in ("portable", "simd") for arm in ("base", "head")]
    pilots = [b.relink("pilot", [16] * len(ROUTINES)) for b in builds]
    # Space each slot for the longest implementation in any of the eight builds.
    target = [max(p[0] for p in pilots)]
    for i in range(1, len(ROUTINES)):
        target.append(target[-1] + max(p[i] - p[i - 1] for p in pilots))
    manifest = {"routines": ROUTINES, "builds": {}}
    for b, pilot in zip(builds, pilots):
        pads = [16 + target[0] - pilot[0]]
        for i in range(1, len(target)):
            pads.append(16 + target[i] - target[i - 1] - (pilot[i] - pilot[i - 1]))
        variants = {}
        for i in range(16):
            shift = 8 * i
            pcs = b.relink(f"p{i:02}", [pads[0] + shift, *pads[1:]])
            if pcs != [pc + shift for pc in target]:
                raise ValueError(f"{b.label} placement {i} does not match")
            variants[f"p{i:02}"] = pcs
        manifest["builds"][b.label] = {"symbols": b.names, "addresses": variants}
        print(b.label, "verified", flush=True)
    (root / "addresses.json").write_text(json.dumps(manifest) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    place(parser.parse_args().root.resolve())
