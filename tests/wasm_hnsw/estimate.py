"""Compare two extrapolation assumptions for fixed efSearch and clustered FP32 data."""
import math
from pathlib import Path
import statistics
import sys

root = Path(sys.argv[1])
sizes = [10000, 25000, 50000, 100000]
target = 1_000_000
for name in ("vsag", "rust", "wasm"):
    means = []
    for n in sizes:
        samples = (root / str(n) / (name + ".log")).read_text().splitlines()
        assert len(samples) == 1280
        means.append(statistics.mean(int(line.split()[0]) for line in samples) / 1e6)
    x = list(map(math.log, sizes))
    linear = statistics.linear_regression(x, means)
    power = statistics.linear_regression(x, list(map(math.log, means)))
    print(name, "estimated ms/query",
          "log fit", round(linear.intercept + linear.slope * math.log(target), 3),
          "power fit", round(math.exp(power.intercept + power.slope * math.log(target)), 3))
build = (root / str(sizes[-1]) / "build.txt").read_text().splitlines()
seconds = float(next(line for line in build if line.startswith("build ")).split()[2])
scaled = seconds * target / sizes[-1]
print("VSAG estimated build minutes", "linear", round(scaled / 60, 1),
      "N log N", round(scaled * math.log(target) / math.log(sizes[-1]) / 60, 1))
