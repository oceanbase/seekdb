# JSON scans across resident and published pages

On r265, 15 of 80 queries reached 80% of PostgreSQL 19 speed. All
15 reached parity, three more reached 60%, and 62 fell below 60%.
Relative to r260, 66 elapsed and 63 SQL thread CPU medians fell.
The committed 2,048-row JSON_TABLE aggregate reached 109.8%.
The same table's stored-path sum reached 47.4%. Its integer-only
control took 2.083 ms, already over the 1.780 ms target for the whole
stored-path query. The target applies to each query independently.

[Measurements, drivers and experimental patches](json-scan-pages.json)
cover 45,468 timed executions, including the experiments discarded below.
The preceding [projection measurements](json-projected-scans.md) give
the history of the workloads. Each comparison has its own baseline.
The machine is shared and the run medians vary considerably.

## Changes and controls

* The first experiment (r261) used 16 KiB instead of 4 KiB for every
  layout with physical columns. Sampling the 2,048-row sum showed block
  selection, entropy decoding and decompression among the hot functions.
  All five committed 2,048-row elapsed medians fell. Post-writeback
  point reads with 64 and 256 extra columns rose 14.4% and 17.6%.
* b399dbfda7 uses the larger target during publication and history
  merges for up to eight columns. This is a conservative heuristic.
  The point checks cover 0, 64 and 256 spare columns. They do not
  establish a universal crossover or bound the byte width of a column.
  Wider layouts and key/value runs retain the original target.
* The 16,384-row control still spent time on resident version selection
  and projection. r262 inlined two helpers and preallocated nonempty
  pages up to 128 rows. In 37 comparisons against r261, 24 elapsed and
  29 CPU medians fell. r263 limited the reservation by available slots
  and tried separate layout validation for a narrow projection. The
  latter duplicated checks with mixed results and was discarded.
  d1218449de keeps the reservation cap and the original validation.
  Empty ranges allocate nothing. All scratch space belongs to the scan.
* 3497287abd verifies rejected malformed fields even when they are
  omitted from the projection. A mutation in an isolated source copy
  that checked values only on selected fields failed this test.
  Restoring validation passed all six projected layout tests.

## Reproduction

Build each revision on Linux with the pinned Rust toolchain and
`cargo build --locked --offline --release -p server --bin seekdb`.
Use the SHA in the archive and apply the corresponding patch for
each experimental build. Put the executables in an absolute directory
`$S` named r260, r261, r262, r263 and r265. Use the optimized PostgreSQL
19 build at 154617c64f with its bin directory in `$PG`, a disposable
initialized UTF-8 data directory under `$L/db` and an empty output
directory `$J`. Export these four variables. Run from the repository
root. The drivers start local servers with independent working
directories and loopback ports. PostgreSQL uses 12 MB shared buffers.
The drivers run DDL and commit writes. Use disposable instances only.

```sh
python3 - <<'END'
from pathlib import Path
import json, os
archive = json.loads(Path('docs/developer-guide/en/json-scan-pages.json').read_text())
for name, source in archive['drivers'].items():
    (Path(os.environ['J']) / name).write_text(source)
END
taskset -c 8-13 python3 "$J/bench220" r261 r260 larger scan committed subtree sparse ordering
for driver in pointread postflush persist
do
    taskset -c 8-13 python3 "$J/$driver" r260 r261 pg
done
taskset -c 8-13 python3 "$J/bench220" r262 r261 active scan storage sparse_tx sparse_dml
taskset -c 8-13 python3 "$J/bench220" r263 r262 active scan storage sparse_tx sparse_dml
taskset -c 8-13 python3 "$J/postflush" r260 r265 pg
taskset -c 8-13 python3 "$J/bench220" r265 r260 long scan
taskset -c 8-13 python3 "$J/bench220" r265 r260 all selection subtree construction ordering committed storage sparse sparse_tx sparse_insert sparse_dml
```

SQL threads use CPU 7. Other validation jobs ran on CPUs 0–5.
Each driver rotates the endpoints through all six permutations,
checks the results and keeps 72 measured observations per endpoint
per query (36 for the commit test). Speed is PG median elapsed divided
by candidate median elapsed. Changes compare candidate to baseline.
P95 uses the nearest rank. The range shows the smallest and largest
candidate medians across rotations. All 33 observations with zero
reported CPU time remain in the archive.

## Point reads and writes

Each point sample runs 64 distinct primary key lookups and checks
all returned values in order. The faster maintenance schedule uses
200 ms with a 1.25 s pause before timing to exercise writeback.
The schedule alone cannot prove the physical location of every row.
The commit test times insertion of 2,048 rows including commit.
It verifies the stored-path sum after each write.

### Default maintenance on the unrestricted prototype

| Query | r260 ms | r261 ms | PG ms | Speed | Elapsed change | CPU change | r261 P95 ms | r261 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `0_lookups` | 28.617 | 28.682 | 6.544 | 22.8% | +0.2% | +1.3% | 37.147 | 25.339–30.816 |
| `64_lookups` | 30.650 | 30.510 | 7.474 | 24.5% | -0.5% | +2.0% | 36.555 | 27.155–32.699 |
| `256_lookups` | 32.355 | 31.489 | 9.635 | 30.6% | -2.7% | -2.7% | 36.760 | 28.422–34.341 |

### Faster maintenance on the unrestricted prototype

| Query | r260 ms | r261 ms | PG ms | Speed | Elapsed change | CPU change | r261 P95 ms | r261 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `0_lookups` | 35.258 | 34.770 | 7.314 | 21.0% | -1.4% | -1.2% | 49.645 | 26.670–39.492 |
| `64_lookups` | 39.440 | 45.138 | 9.139 | 20.2% | +14.4% | +20.7% | 65.828 | 34.875–51.796 |
| `256_lookups` | 42.630 | 50.138 | 12.848 | 25.6% | +17.6% | +16.1% | 69.834 | 43.440–54.248 |

### Insert and commit on the unrestricted prototype

| Query | r260 ms | r261 ms | PG ms | Speed | Elapsed change | CPU change | r261 P95 ms | r261 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `0_commit` | 14.585 | 14.126 | 6.992 | 49.5% | -3.1% | -2.0% | 16.759 | 13.771–15.946 |
| `64_commit` | 20.422 | 20.498 | 9.711 | 47.4% | +0.4% | +3.7% | 40.908 | 18.721–26.937 |
| `256_commit` | 33.811 | 32.616 | 13.688 | 42.0% | -3.5% | -1.9% | 61.744 | 31.353–42.272 |

### Faster maintenance on the retained design

| Query | r260 ms | r265 ms | PG ms | Speed | Elapsed change | CPU change | r265 P95 ms | r265 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `0_lookups` | 38.243 | 38.101 | 8.853 | 23.2% | -0.4% | +0.6% | 74.688 | 31.451–56.242 |
| `64_lookups` | 42.075 | 40.631 | 9.344 | 23.0% | -3.4% | -0.2% | 95.107 | 30.533–61.858 |
| `256_lookups` | 40.234 | 39.503 | 11.092 | 28.1% | -1.8% | -3.1% | 87.575 | 32.655–52.973 |

## Long scans

| Query | r260 ms | r265 ms | PG ms | Speed | Elapsed change | CPU change | r265 P95 ms | r265 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `scan-many_id` | 15.365 | 13.592 | 1.811 | 13.3% | -11.5% | -12.5% | 15.632 | 9.088–14.639 |
| `scan-many_member` | 15.715 | 14.793 | 5.903 | 39.9% | -5.9% | -6.2% | 22.125 | 10.911–15.665 |
| `scan-many_stored` | 19.373 | 18.616 | 11.975 | 64.3% | -3.9% | -10.1% | 22.039 | 12.980–21.291 |
| `scan-many_constant` | 16.554 | 15.670 | 9.553 | 61.0% | -5.3% | -7.9% | 18.810 | 11.062–17.585 |
| `scan-many_table` | 16.745 | 15.507 | 22.937 | 147.9% | -7.4% | -7.6% | 18.198 | 9.990–17.160 |

## All 80 queries

| Query | r260 ms | r265 ms | PG ms | Speed | Elapsed change | CPU change | r265 P95 ms | r265 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `selection-wildcard` | 1.102 | 1.123 | 2.302 | 205.0% | +1.9% | -0.9% | 1.652 | 0.853–1.378 |
| `selection-stored` | 2.298 | 2.163 | 2.580 | 119.2% | -5.9% | -6.1% | 3.100 | 1.962–2.741 |
| `selection-dense` | 1.911 | 1.788 | 3.255 | 182.1% | -6.4% | -5.2% | 2.961 | 1.668–2.170 |
| `selection-rare` | 1.599 | 1.576 | 1.826 | 115.9% | -1.5% | +0.8% | 2.226 | 1.348–1.840 |
| `selection-empty` | 1.312 | 1.311 | 1.728 | 131.8% | -0.1% | +0.9% | 1.804 | 1.163–1.398 |
| `subtree-field` | 1.249 | 1.235 | 0.630 | 51.0% | -1.1% | -9.4% | 1.799 | 0.963–1.511 |
| `subtree-stored` | 1.626 | 1.578 | 0.781 | 49.5% | -3.0% | -4.7% | 2.264 | 1.333–2.083 |
| `subtree-wildcard` | 1.496 | 1.376 | 0.680 | 49.4% | -8.0% | -6.1% | 2.607 | 1.201–2.209 |
| `subtree-filter` | 1.621 | 1.606 | 0.780 | 48.6% | -0.9% | -3.2% | 3.420 | 1.511–2.962 |
| `subtree-nested` | 1.646 | 1.626 | 0.937 | 57.6% | -1.2% | -5.9% | 2.383 | 1.391–1.863 |
| `construction-integer` | 1.781 | 1.713 | 0.489 | 28.5% | -3.8% | -7.9% | 2.944 | 1.435–2.026 |
| `construction-object` | 6.341 | 5.965 | 1.844 | 30.9% | -5.9% | -4.7% | 8.378 | 5.630–6.652 |
| `construction-duplicate` | 9.602 | 9.600 | 4.289 | 44.7% | -0.0% | -0.1% | 12.179 | 8.839–10.286 |
| `construction-array` | 6.932 | 6.916 | 1.996 | 28.9% | -0.2% | -2.3% | 9.371 | 6.236–8.345 |
| `ordering-cmp` | 2.563 | 2.552 | 1.239 | 48.5% | -0.4% | +1.3% | 4.335 | 2.156–3.236 |
| `ordering-equal` | 2.814 | 2.568 | 1.290 | 50.2% | -8.7% | -12.2% | 4.399 | 2.031–3.520 |
| `ordering-less` | 2.896 | 2.751 | 1.230 | 44.7% | -5.0% | -9.8% | 3.889 | 2.060–3.523 |
| `ordering-sort` | 3.984 | 3.448 | 4.038 | 117.1% | -13.5% | -8.5% | 7.062 | 2.920–4.561 |
| `ordering-group` | 3.403 | 3.122 | 1.676 | 53.7% | -8.2% | -9.0% | 4.281 | 2.754–3.715 |
| `committed-small_id` | 0.653 | 0.606 | 0.323 | 53.4% | -7.2% | -7.2% | 6.005 | 0.535–1.586 |
| `committed-small_member` | 0.822 | 0.772 | 0.319 | 41.3% | -6.1% | -2.8% | 4.420 | 0.662–1.678 |
| `committed-small_stored` | 0.713 | 0.699 | 0.304 | 43.6% | -2.0% | +1.0% | 1.597 | 0.590–1.099 |
| `committed-small_constant` | 0.681 | 0.683 | 0.314 | 46.0% | +0.4% | -3.0% | 0.985 | 0.595–0.795 |
| `committed-small_table` | 0.678 | 0.640 | 0.349 | 54.5% | -5.5% | -3.9% | 1.172 | 0.603–0.941 |
| `committed-large_id` | 0.576 | 0.544 | 0.275 | 50.6% | -5.4% | +0.2% | 0.850 | 0.478–0.615 |
| `committed-large_member` | 1.608 | 1.618 | 2.156 | 133.2% | +0.6% | -3.4% | 2.286 | 1.420–2.048 |
| `committed-large_stored` | 1.490 | 1.436 | 2.035 | 141.6% | -3.6% | -1.9% | 2.284 | 1.244–2.017 |
| `committed-large_constant` | 1.495 | 1.418 | 2.021 | 142.6% | -5.2% | -3.2% | 1.942 | 1.307–1.778 |
| `committed-large_table` | 1.532 | 1.477 | 2.583 | 174.9% | -3.6% | -1.8% | 2.081 | 1.350–1.613 |
| `committed-unused_id` | 0.572 | 0.558 | 0.257 | 46.0% | -2.4% | -3.3% | 1.597 | 0.483–0.625 |
| `committed-unused_member` | 0.714 | 0.693 | 0.291 | 42.0% | -2.9% | -0.6% | 1.004 | 0.616–0.751 |
| `committed-unused_stored` | 0.721 | 0.692 | 0.321 | 46.3% | -4.0% | -3.4% | 0.928 | 0.618–0.752 |
| `committed-unused_constant` | 0.729 | 0.720 | 0.318 | 44.2% | -1.2% | -4.0% | 1.327 | 0.636–0.933 |
| `committed-unused_table` | 0.664 | 0.649 | 0.348 | 53.6% | -2.2% | -0.7% | 1.726 | 0.536–0.712 |
| `committed-many_id` | 2.333 | 2.091 | 0.467 | 22.4% | -10.4% | -13.1% | 2.898 | 1.762–2.177 |
| `committed-many_member` | 2.886 | 2.515 | 0.921 | 36.6% | -12.8% | -17.4% | 3.815 | 2.154–3.326 |
| `committed-many_stored` | 3.457 | 2.837 | 1.407 | 49.6% | -17.9% | -16.0% | 4.639 | 2.597–4.031 |
| `committed-many_constant` | 3.101 | 2.720 | 1.360 | 50.0% | -12.3% | -13.5% | 5.668 | 2.324–2.977 |
| `committed-many_table` | 2.956 | 2.467 | 2.529 | 102.5% | -16.5% | -15.1% | 3.990 | 2.078–3.662 |
| `storage-small_id` | 1.849 | 1.711 | 0.452 | 26.4% | -7.5% | -3.9% | 9.713 | 1.246–4.184 |
| `storage-small_member` | 2.289 | 2.235 | 0.482 | 21.6% | -2.4% | -5.0% | 5.943 | 1.568–3.920 |
| `storage-small_stored` | 2.216 | 2.160 | 0.462 | 21.4% | -2.5% | +0.0% | 10.067 | 1.631–3.176 |
| `storage-small_constant` | 2.020 | 1.878 | 0.479 | 25.5% | -7.0% | -8.2% | 3.235 | 1.512–2.353 |
| `storage-small_table` | 1.823 | 1.653 | 0.479 | 29.0% | -9.3% | -2.2% | 4.105 | 1.339–2.042 |
| `storage-large_id` | 1.604 | 1.659 | 0.409 | 24.7% | +3.4% | +0.1% | 4.713 | 1.142–2.056 |
| `storage-large_member` | 2.480 | 2.298 | 2.413 | 105.0% | -7.4% | +1.1% | 5.749 | 1.695–3.060 |
| `storage-large_stored` | 2.164 | 2.309 | 2.411 | 104.4% | +6.7% | +1.6% | 4.763 | 1.576–2.978 |
| `storage-large_constant` | 2.143 | 2.234 | 2.409 | 107.8% | +4.3% | +0.3% | 7.349 | 1.851–3.391 |
| `storage-large_table` | 2.248 | 2.163 | 3.042 | 140.6% | -3.8% | -3.5% | 5.211 | 1.626–2.944 |
| `storage-unused_id` | 1.661 | 1.611 | 0.320 | 19.8% | -3.0% | -8.2% | 3.820 | 1.108–1.948 |
| `storage-unused_member` | 2.063 | 1.850 | 0.385 | 20.8% | -10.4% | -7.0% | 4.708 | 1.383–2.279 |
| `storage-unused_stored` | 1.721 | 1.690 | 0.365 | 21.6% | -1.8% | -1.4% | 5.110 | 1.392–2.767 |
| `storage-unused_constant` | 2.011 | 1.872 | 0.408 | 21.8% | -6.9% | -4.3% | 5.224 | 1.451–2.756 |
| `storage-unused_table` | 1.763 | 1.550 | 0.439 | 28.3% | -12.1% | -5.8% | 3.611 | 1.238–1.874 |
| `storage-many_id` | 3.653 | 3.711 | 0.638 | 17.2% | +1.6% | -1.8% | 6.188 | 2.436–4.695 |
| `storage-many_member` | 4.496 | 4.125 | 1.116 | 27.1% | -8.3% | -5.4% | 11.294 | 3.512–5.134 |
| `storage-many_stored` | 5.507 | 5.221 | 1.840 | 35.2% | -5.2% | -4.8% | 9.524 | 4.238–7.193 |
| `storage-many_constant` | 4.749 | 4.467 | 1.662 | 37.2% | -6.0% | -4.9% | 13.122 | 3.732–6.619 |
| `storage-many_table` | 4.444 | 4.451 | 2.887 | 64.9% | +0.2% | -11.1% | 6.928 | 3.876–5.031 |
| `sparse-0_member` | 2.498 | 2.239 | 0.960 | 42.9% | -10.4% | -10.6% | 4.764 | 1.929–2.830 |
| `sparse-0_stored` | 3.307 | 3.199 | 1.641 | 51.3% | -3.3% | -1.0% | 6.030 | 2.742–3.950 |
| `sparse-64_member` | 3.105 | 2.889 | 1.375 | 47.6% | -7.0% | -7.2% | 5.289 | 2.370–3.889 |
| `sparse-64_stored` | 3.502 | 3.380 | 1.974 | 58.4% | -3.5% | -7.9% | 4.987 | 2.870–3.859 |
| `sparse-256_member` | 3.670 | 3.274 | 2.211 | 67.5% | -10.8% | -12.5% | 4.645 | 2.730–4.200 |
| `sparse-256_stored` | 3.877 | 3.629 | 2.611 | 72.0% | -6.4% | -4.6% | 4.764 | 3.156–4.174 |
| `sparse_tx-0_member` | 3.021 | 2.748 | 0.961 | 35.0% | -9.0% | -10.8% | 4.366 | 2.478–3.900 |
| `sparse_tx-0_stored` | 3.483 | 3.316 | 1.500 | 45.2% | -4.8% | -1.5% | 6.646 | 2.896–4.601 |
| `sparse_tx-64_member` | 5.077 | 4.948 | 1.456 | 29.4% | -2.5% | +1.6% | 10.575 | 4.346–7.170 |
| `sparse_tx-64_stored` | 4.860 | 4.697 | 1.796 | 38.2% | -3.4% | -3.6% | 6.721 | 4.015–6.593 |
| `sparse_tx-256_member` | 7.819 | 7.573 | 2.036 | 26.9% | -3.1% | -1.7% | 13.738 | 7.047–10.215 |
| `sparse_tx-256_stored` | 8.250 | 7.928 | 2.744 | 34.6% | -3.9% | -1.0% | 18.209 | 7.027–13.910 |
| `sparse_insert-0` | 18.722 | 17.628 | 7.199 | 40.8% | -5.8% | -6.5% | 41.730 | 16.287–23.070 |
| `sparse_insert-64` | 22.998 | 22.123 | 8.567 | 38.7% | -3.8% | -4.4% | 44.652 | 19.412–26.834 |
| `sparse_insert-256` | 44.533 | 42.482 | 14.268 | 33.6% | -4.6% | -0.6% | 67.390 | 39.850–48.745 |
| `sparse_dml-0_member` | 2.698 | 2.869 | 0.939 | 32.7% | +6.4% | +6.3% | 4.402 | 1.975–3.816 |
| `sparse_dml-0_stored` | 3.080 | 3.621 | 1.426 | 39.4% | +17.6% | +23.5% | 6.376 | 2.492–5.149 |
| `sparse_dml-64_member` | 3.412 | 3.838 | 1.457 | 38.0% | +12.5% | +7.5% | 7.285 | 2.704–5.636 |
| `sparse_dml-64_stored` | 3.990 | 4.402 | 1.924 | 43.7% | +10.3% | +14.4% | 7.146 | 2.792–6.002 |
| `sparse_dml-256_member` | 4.146 | 4.204 | 2.270 | 54.0% | +1.4% | +2.5% | 8.234 | 3.077–6.973 |
| `sparse_dml-256_stored` | 4.439 | 4.831 | 2.832 | 58.6% | +8.8% | +8.4% | 8.729 | 3.389–7.343 |

## Validation

The combined r265 Release build passed 115 core regression cases
including all nine JSON suites, 39 recovery cases, pgtest selections
of 170, 106, 21 and 586 cases, and 5,214 differential statements.
Ten additional SQL output groups matched PostgreSQL byte for byte.
Rust suites passed 147 storage and transaction tests and 38 other
tests. All 52 public API checks passed. Clippy completed with warnings.

Local downstream output matched the prior 30/31 run, including the
known pg024_transactions_trigger_statement_snapshot discrepancy.
Its assertions remain relevant. External seekdb_test verification
is pending. The earlier intermittent r236 UnregisteredTablet error
also remains open.
