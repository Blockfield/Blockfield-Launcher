#!/usr/bin/env python3
"""Run the 3-scenario modpack sync benchmark (100 Mbps/20ms & 10 Mbps/80ms) and print a summary table."""

import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def fmt_mb(num_bytes: int) -> str:
    return f"{num_bytes / 1_000_000:.2f} MB"


def main() -> int:
    proc = subprocess.run(
        [
            "cargo",
            "run",
            "--release",
            "-p",
            "launcher-net",
            "--example",
            "pack_sync_bench",
        ],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        sys.stderr.write(proc.stderr)
        return proc.returncode
    rows = json.loads(proc.stdout)
    print(
        "| Profile | Scenario | Legacy Time | Native Time | Speedup | Legacy Reqs | Native Reqs | Legacy Wire | Native Wire |"
    )
    print("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    for item in rows:
        profile = item["profile"]
        for key, label in (
            ("cold", "Cold install"),
            ("patch", "Patch (client JAR + 2 configs)"),
            ("workshopOnGame", "Workshop over Game (CAS)"),
        ):
            leg = item[key]["legacy"]
            nat = item[key]["native"]
            speedup = (leg["ms"] / max(nat["ms"], 1)) if leg["ms"] else 1.0
            print(
                f"| {profile} | {label} | {leg['ms']} ms | {nat['ms']} ms | {speedup:.1f}x | "
                f"{leg['requests']} | {nat['requests']} | {fmt_mb(leg['wireBytes'])} | {fmt_mb(nat['wireBytes'])} |"
            )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
