"""Run each validation in a fresh child. Report maximum resident bytes."""
import json
import os
import subprocess
import sys

def measure(binary):
    cmd = [binary]
    if binary.endswith('.wasm'):
        cmd = ["wasmtime", "--dir=.", "-C", "cache-config=" + os.environ["WASMTIME_CACHE_CONFIG"], binary]
    args = [*cmd, "all.json", "0", "validate"]
    with subprocess.Popen(args, stdout=subprocess.DEVNULL, env=dict(os.environ, TZ="America/Detroit")) as p:
        _, status, usage = os.wait4(p.pid, 0)
        p.returncode = os.waitstatus_to_exitcode(status)
        if p.returncode != 0:
            raise subprocess.CalledProcessError(p.returncode, args)
    return usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)

if __name__ == "__main__":
    samples = {binary: [] for binary in sys.argv[1:]}
    for i in range(3):
        for binary in list(samples)[::1 if i % 2 == 0 else -1]:
            samples[binary].append(measure(binary))
    print(json.dumps(samples))
