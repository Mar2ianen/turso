#!/usr/bin/env python3
"""Run the standalone layout microbenchmark in five fresh processes."""
import json
import subprocess
import sys
import time

binary = sys.argv[1]
for run in range(5):
    process = subprocess.Popen([binary], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    peak_kib = 0
    while process.poll() is None:
        try:
            with open(f"/proc/{process.pid}/status", encoding="ascii") as status:
                for line in status:
                    if line.startswith("VmHWM:"):
                        peak_kib = max(peak_kib, int(line.split()[1]))
                        break
        except FileNotFoundError:
            pass
        time.sleep(0.005)
    stdout, stderr = process.communicate()
    if process.returncode:
        raise SystemExit(f"benchmark run {run} failed: {stderr}")
    for line in stdout.splitlines():
        row = json.loads(line)
        row["run"] = run
        print(json.dumps(row, separators=(",", ":"), sort_keys=True))
    print(json.dumps({"meta": "process_peak_rss", "run": run,
                      "rss_kib": peak_kib}, separators=(",", ":"), sort_keys=True))
