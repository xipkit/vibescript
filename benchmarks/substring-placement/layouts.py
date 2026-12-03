#!/usr/bin/env python3
"""Move ops::find in a fixed-size ELF section or audit existing front pads."""

from __future__ import annotations

import argparse
from collections import Counter
import csv
import json
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "downcase-placement"))
from relink import link

PADS = range(0, 1024, 16)
HOT_OFFSET = 0x7A1
HOT_SIZE = 0x7D9 - HOT_OFFSET


def symbols(binary: Path) -> tuple[str, int, int, Counter[str]]:
    """Read find's symbol and the multiset of all other defined symbols."""
    listing = subprocess.check_output(["nm", "-S", "--defined-only", str(binary)], text=True)
    lines = listing.splitlines()
    (entry,) = [line for line in lines if line.split()[-1].endswith("3ops4find")]
    address, size, _, symbol = entry.split()
    lines.remove(entry)
    return symbol, int(address, 16), int(size, 16), Counter(lines)


def hot_bytes(binary: Path, address: int) -> bytes:
    """Read the hot block using the containing ELF load segment's file offset."""
    headers = subprocess.check_output(["readelf", "-lW", str(binary)], text=True)
    for line in headers.splitlines():
        fields = line.split()
        if fields and fields[0] == "LOAD":
            offset, start, _, size = (int(field, 16) for field in fields[1:5])
            if start <= address and address + HOT_SIZE <= start + size:
                with binary.open("rb") as source:
                    source.seek(offset + address - start)
                    return source.read(HOT_SIZE)
    raise ValueError(f"{binary}: hot block is outside the file-backed load segments")


def isolate(capture: list[str], work: Path, symbol: str, pad: int) -> None:
    """Link find alone before .text and keep the section's total size fixed."""
    work.mkdir(parents=True, exist_ok=True)
    script = work / "layout.ld"
    script.write_text(
        "SECTIONS { .find_text : {\n"
        f"    . += {pad};\n"
        f"    *(.text.{symbol})\n"
        f"    . += {PADS[-1] - pad};\n"
        "} } INSERT BEFORE .text;\n"
    )
    try:
        link(capture, work / "compare", [f"-Wl,-T,{script}"])
    except subprocess.CalledProcessError as error:
        sys.exit(error.stderr)


def main() -> None:
    """Verify each pad's measured address and the bytes of the sampled block."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="stock portable compare binary")
    parser.add_argument("layouts", type=Path, help="directory holding pad-NNNNN/compare")
    parser.add_argument("--isolate", type=Path, metavar="LINK_JSON", help="build isolated layouts")
    settings = parser.parse_args()
    capture = json.loads(settings.isolate.read_text()) if settings.isolate else None
    symbol, address, size, _ = symbols(settings.reference)
    expected_hot = hot_bytes(settings.reference, address + HOT_OFFSET)
    first_address = address
    other_symbols = None
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["pad", "find_address", "find_size", "hot_offset", "hot_bytes"])
    for pad in PADS:
        work = settings.layouts.resolve() / f"pad-{pad:05}"
        if capture is not None:
            isolate(capture, work, symbol, pad)
        binary = work / "compare"
        _, placed_address, placed_size, placed_symbols = symbols(binary)
        if capture is not None:
            if pad == 0:
                first_address, other_symbols = placed_address, placed_symbols
            elif placed_symbols != other_symbols:
                sys.exit(f"{binary}: another defined ELF symbol moved")
        if placed_address != first_address + pad or placed_size != size:
            sys.exit(f"{binary}: unexpected find address or size")
        hot = hot_bytes(binary, placed_address + HOT_OFFSET)
        if hot != expected_hot:
            sys.exit(f"{binary}: hot block bytes changed")
        writer.writerow([pad, hex(placed_address), size, (placed_address + HOT_OFFSET) % 64, hot.hex()])


if __name__ == "__main__":
    main()
