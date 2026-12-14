"""Check every measured combination and summarize independent process runs."""
import csv
from pathlib import Path
from statistics import median
import sys

path = Path(sys.argv[1])
with path.open() as source:
    rows = list(csv.DictReader(source))
if not rows:
    raise SystemExit("No query measurements")
rounds = set(range(1, int(sys.argv[2]) + 1))
workers = list(map(int, sys.argv[3:]))
print("workers,mode,rss_mib,qps,p50_us,p99_us,callbacks,qps_min,qps_max")
for count in workers:
    for mode in ("vsag", "native", "resident", "shared"):
        group = [row for row in rows
                 if int(row["workers"]) == count and row["mode"] == mode]
        if len(group) != len(rounds) or {int(row["round"]) for row in group} != rounds:
            raise SystemExit(f"Missing or duplicate run for {mode} with {count} workers")
        metrics = ("rss_mib", "qps", "p50_us", "p99_us", "callbacks")
        medians = [median(float(row[key]) for row in group) for key in metrics]
        qps = [float(row["qps"]) for row in group]
        print(count, mode, *medians, min(qps), max(qps), sep=",")
