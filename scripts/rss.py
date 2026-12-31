#!/usr/bin/env python3
"""Measure one child process's peak RSS without a platform-specific time binary."""
from __future__ import annotations

import resource
import subprocess
import sys


def maxrss_to_bytes(ru_maxrss: int, platform: str | None = None) -> int:
    """Convert getrusage(RUSAGE_CHILDREN).ru_maxrss to bytes for the given platform."""
    if platform is None:
        platform = sys.platform
    return ru_maxrss if platform == "darwin" else ru_maxrss * 1024


def format_report(peak_bytes: int) -> str:
    """Format the stderr line that scripts/compare.py parses."""
    return f"{peak_bytes} maximum resident set size bytes"


def main(argv: list[str] | None = None, *, stderr=None) -> int:
    if argv is None:
        argv = sys.argv[1:]
    if stderr is None:
        stderr = sys.stderr
    result = subprocess.run(argv)
    peak = maxrss_to_bytes(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss)
    print(format_report(peak), file=stderr)
    return result.returncode


if __name__ == "__main__":
    sys.exit(main())
