# JSONB constructor and scan measurements

The six rotations on 2ca30ba9d5 (r270) put **16 of 80 queries at or
above 80% of PostgreSQL 19 speed**. Fifteen reached parity. Seven were
between 60% and 80%, and 57 fell below 60%. Compared with 22dcadb017
(r260), elapsed medians fell for 58 queries and rose for 22. SQL thread
CPU medians fell for 68. A separate constructor comparison put object
selection at 79.4%. It reached 74.8% in the full run, so it remains
below target in both comparisons.

[Raw measurements and drivers](json-scalar-projections.json) contain
76,032 elapsed and CPU pairs. They include all 62 zero CPU readings.
The earlier [page experiments](json-scan-pages.md) describe r260–r265,
the six rotations, CPU affinity and the server setup. Each comparison
has its own contemporaneous PostgreSQL measurements. The results are
from a shared machine. The candidate median range is across rotations.
Speed divides the PG elapsed median by the candidate elapsed median.
P95 uses nearest rank. Elapsed and CPU changes use the baseline
in the same rotation set. Runs with unfavorable changes are included.

## Changes and observed limits

* 987ceb0758 (r266) groups attribute invalidations by table within
  each attribute index. The full keys still determine cache placement
  and identity. Private writes to a wide table invalidate fewer
  unrelated cache slots. Snapshot generation checks and capacity
  are unchanged. Against r265, all six private-schema queries used
  less elapsed time and SQL CPU. With 256 spare columns, elapsed
  fell 13.4% for the member and 13.5% for the stored path.
* A separate r266 full run against r260 showed a 21.6% increase
  for the 256-column DML member query. Its CPU median rose 24.5%.
  This needs monitoring. Its elapsed median fell 1.8% in the r266
  comparison with r265, 2.6% in the isolated r268 rerun against r260
  and 14.8% in the final full comparison against r260.
* 44f955d5d0 (r268) constructs a single container from borrowed SQL
  scalar arguments. It validates every input, retains the last
  occurrence of a duplicate key and writes the ordered fields into
  the final buffer. r267 used scratch for all string values. r268
  reserves scratch only for escaping. Nested textual input continues
  to use the streaming parser.
* 2ca30ba9d5 (r270) selects an integer from simple SQL scalar
  constructors using the existing JSON projection. Column references
  and constants are safe to inspect. The entire key list must still
  be checked. Function arguments, other conversions and unsuccessful
  integer casts take the ordinary evaluation path. The duplicate-key
  workload contains unary negation, which can overflow and must
  execute even when a later value replaces that key. r269 missed
  untyped NULL constants. r270 also recognizes these constants.
* Neither plan caching nor general expression compilation changed.
  The 2,048-row committed member sum took 2.659 ms. PG took 0.931 ms,
  giving a budget of 1.164 ms. Just summing the integer ID in the
  same table took 2.109 ms. For the stored path the budget was
  1.851 ms. Eliminating the JSON portion alone cannot bridge these
  differences if the scan and aggregate keep their current cost.

## Allocations

The isolated Release probe validates byte-for-byte equality before
each pair of measurements. It alternates old and new order over ten
rounds and counts allocations and reallocations. The timing includes
the counter overhead. Each driver uses the checked-out builder for
the candidate and obtains its baseline from git.

| Typed input | r266 calls | r267 calls | r268 calls |
|---|---:|---:|---:|
| one | 4 | 1 | 1 |
| duplicate | 7 | 2 | 1 |
| array | 7 | 2 | 1 |
| wide-array | 25 | 9 | 9 |
| wide | 32 | 11 | 11 |

## Reproduction

Use the same exported directories, pinned toolchain, PG19 revision
154617c64f, 12 MB PG shared buffers and disposable databases as the
[preceding measurements](json-scan-pages.md#reproduction). Use the
revisions and patches in this archive for r266–r270. The SQL thread
runs on CPU 7. Servers start on CPUs 8–13. Other tests and builds ran
on the same host. Run these commands from the repository root.

```sh
python3 - <<'END'
from pathlib import Path
import json, os
data = json.loads(Path('docs/developer-guide/en/json-scalar-projections.json').read_text())
j = Path(os.environ['J'])
for name, source in data['drivers'].items():
    (j / name).write_text(source)
for version, probe in data['allocator'].items():
    (j / ('micro' + version)).write_text(probe['source'])
(j / 'builtgen').write_text(data['scalarCases'])
(j / 'manybuilt.sql').write_text(data['batchSQL'])
END
python3 "$J/builtgen" >"$J/built.sql"
taskset -c 8-13 python3 "$J/bench220" r266 r265 attr sparse_tx storage sparse sparse_dml
for version in 267 268
do
    taskset -c 8-13 python3 "$J/bench220" r$version r266 ctor construction encoding sparse_insert
done
taskset -c 8-13 python3 "$J/bench220" r268 r260 late sparse_dml sparse_tx
taskset -c 8-13 python3 "$J/control268"
for version in 269 270
do
    taskset -c 8-13 python3 "$J/bench220" r$version r268 scalar construction subtree sparse_dml
done
for version in 266 268 270
do
    taskset -c 8-13 python3 "$J/bench220" r$version r260 all selection subtree construction ordering committed storage sparse sparse_tx sparse_insert sparse_dml
done
```

For the allocator probes, run `bash "$J/micro267"` on the r267 source
and `bash "$J/micro268"` on r268. For the extra SQL comparisons run
each file with `psql -XqAt -v VERBOSITY=sqlstate -f` on fresh
instances. Compare combined stdout and stderr, keeping the same SQL
file paths. Both files include deliberate errors.

## Constructor comparison before and after direct encoding

| Query | r266 ms | r268 ms | PG ms | Speed | Elapsed change | CPU change | r268 P95 ms | r268 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `construction-integer` | 2.149 | 1.988 | 0.544 | 27.4% | -7.5% | -6.5% | 6.660 | 1.356–3.118 |
| `construction-object` | 8.559 | 7.731 | 2.447 | 31.6% | -9.7% | -11.0% | 16.582 | 4.981–10.619 |
| `construction-duplicate` | 12.901 | 10.803 | 6.102 | 56.5% | -16.3% | -16.7% | 19.765 | 7.175–13.516 |
| `construction-array` | 9.238 | 7.519 | 2.756 | 36.7% | -18.6% | -23.2% | 15.970 | 5.391–10.036 |
| `encoding-small` | 5.605 | 5.423 | 1.676 | 30.9% | -3.3% | -0.7% | 6.482 | 3.971–6.049 |
| `encoding-duplicate` | 6.538 | 6.232 | 2.809 | 45.1% | -4.7% | -4.0% | 10.626 | 4.082–6.970 |
| `encoding-wide` | 33.549 | 31.648 | 54.115 | 171.0% | -5.7% | -4.2% | 51.026 | 23.021–38.139 |
| `encoding-deep` | 14.903 | 13.284 | 12.206 | 91.9% | -10.9% | -7.5% | 43.781 | 9.805–38.752 |
| `sparse_insert-0` | 23.582 | 22.758 | 10.042 | 44.1% | -3.5% | -4.6% | 54.959 | 16.458–44.249 |
| `sparse_insert-64` | 26.497 | 25.016 | 9.922 | 39.7% | -5.6% | -9.0% | 108.109 | 21.572–33.265 |
| `sparse_insert-256` | 44.648 | 46.997 | 14.392 | 30.6% | +5.3% | -1.8% | 78.575 | 37.655–62.857 |

## Constructor selection and control queries

| Query | r268 ms | r270 ms | PG ms | Speed | Elapsed change | CPU change | r270 P95 ms | r270 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `construction-integer` | 2.123 | 2.296 | 0.542 | 23.6% | +8.1% | -3.1% | 6.415 | 1.569–3.338 |
| `construction-object` | 6.819 | 2.653 | 2.107 | 79.4% | -61.1% | -63.9% | 3.887 | 1.995–3.172 |
| `construction-duplicate` | 9.520 | 8.920 | 5.002 | 56.1% | -6.3% | -3.8% | 14.015 | 7.887–12.906 |
| `construction-array` | 6.448 | 2.501 | 2.129 | 85.1% | -61.2% | -64.0% | 10.562 | 2.190–3.878 |
| `subtree-field` | 1.376 | 1.359 | 0.717 | 52.8% | -1.2% | -3.6% | 2.146 | 1.022–1.950 |
| `subtree-stored` | 1.958 | 1.783 | 0.926 | 51.9% | -8.9% | -5.4% | 4.989 | 1.609–2.751 |
| `subtree-wildcard` | 1.758 | 1.744 | 0.831 | 47.7% | -0.8% | -3.4% | 2.907 | 1.450–2.590 |
| `subtree-filter` | 2.200 | 2.132 | 1.038 | 48.7% | -3.1% | -0.1% | 6.179 | 1.592–3.017 |
| `subtree-nested` | 1.755 | 1.693 | 1.021 | 60.3% | -3.6% | -2.4% | 4.333 | 1.395–2.497 |
| `sparse_dml-0_member` | 2.010 | 1.948 | 0.831 | 42.7% | -3.1% | -3.3% | 2.567 | 1.765–2.144 |
| `sparse_dml-0_stored` | 2.727 | 2.557 | 1.373 | 53.7% | -6.2% | -6.9% | 4.003 | 2.344–2.846 |
| `sparse_dml-64_member` | 2.488 | 2.304 | 1.188 | 51.6% | -7.4% | -8.5% | 3.768 | 1.898–3.548 |
| `sparse_dml-64_stored` | 3.193 | 2.976 | 1.856 | 62.4% | -6.8% | -8.2% | 4.243 | 2.566–3.580 |
| `sparse_dml-256_member` | 3.594 | 3.443 | 2.424 | 70.4% | -4.2% | -1.5% | 4.807 | 2.696–4.285 |
| `sparse_dml-256_stored` | 4.296 | 4.119 | 3.081 | 74.8% | -4.1% | -2.1% | 5.569 | 3.346–4.908 |

## Independent SQL controls

| Query | r260 ms | r268 ms | PG ms | Speed | Elapsed change | CPU change | r268 P95 ms | r268 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `one` | 0.354 | 0.384 | 0.221 | 57.6% | +8.7% | +8.9% | 0.628 | 0.296–0.411 |
| `empty` | 0.474 | 0.483 | 0.243 | 50.4% | +1.7% | +2.7% | 0.682 | 0.455–0.518 |
| `plain` | 2.044 | 1.912 | 0.481 | 25.2% | -6.5% | -5.9% | 2.682 | 1.437–2.186 |
| `plain-prepared` | 1.656 | 1.579 | 0.389 | 24.6% | -4.6% | -3.1% | 2.199 | 1.355–2.059 |
| `mixed` | 1.981 | 1.838 | 0.483 | 26.3% | -7.2% | -6.9% | 2.693 | 1.429–2.166 |
| `mixed-prepared` | 1.580 | 1.519 | 0.370 | 24.4% | -3.8% | -5.4% | 2.847 | 1.323–2.359 |
| `member` | 1.979 | 1.971 | 0.830 | 42.1% | -0.4% | -4.0% | 2.764 | 1.642–2.236 |
| `member-prepared` | 2.239 | 2.125 | 0.855 | 40.3% | -5.1% | -5.0% | 3.188 | 1.665–2.644 |
| `stored` | 3.231 | 3.080 | 1.704 | 55.3% | -4.7% | -3.8% | 4.136 | 2.274–3.505 |
| `stored-prepared` | 2.962 | 2.743 | 1.427 | 52.0% | -7.4% | -8.4% | 4.298 | 2.183–3.957 |

## Full matrix

| Query | r260 ms | r270 ms | PG ms | Speed | Elapsed change | CPU change | r270 P95 ms | r270 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `selection-wildcard` | 1.035 | 0.982 | 2.304 | 234.6% | -5.1% | -6.8% | 1.868 | 0.887–1.339 |
| `selection-stored` | 2.450 | 2.447 | 2.872 | 117.4% | -0.1% | -3.7% | 5.473 | 1.809–3.675 |
| `selection-dense` | 1.997 | 2.009 | 3.238 | 161.1% | +0.6% | -0.7% | 2.836 | 1.696–2.338 |
| `selection-rare` | 1.623 | 1.676 | 1.847 | 110.1% | +3.3% | -0.7% | 3.039 | 1.337–2.090 |
| `selection-empty` | 1.357 | 1.293 | 1.787 | 138.2% | -4.7% | -2.8% | 2.123 | 1.169–1.866 |
| `subtree-field` | 1.136 | 1.137 | 0.534 | 47.0% | +0.1% | -1.0% | 1.885 | 0.972–1.321 |
| `subtree-stored` | 1.386 | 1.337 | 0.672 | 50.2% | -3.6% | -1.8% | 2.021 | 1.272–1.699 |
| `subtree-wildcard` | 1.328 | 1.378 | 0.607 | 44.1% | +3.8% | -0.2% | 1.848 | 1.159–1.716 |
| `subtree-filter` | 1.607 | 1.579 | 0.768 | 48.6% | -1.7% | -3.7% | 2.375 | 1.290–1.965 |
| `subtree-nested` | 1.457 | 1.408 | 0.817 | 58.1% | -3.4% | -0.9% | 2.239 | 1.270–1.962 |
| `construction-integer` | 1.697 | 1.567 | 0.459 | 29.3% | -7.7% | -4.8% | 2.763 | 1.332–2.536 |
| `construction-object` | 5.804 | 2.277 | 1.703 | 74.8% | -60.8% | -63.0% | 3.172 | 2.086–2.867 |
| `construction-duplicate` | 9.627 | 8.203 | 4.197 | 51.2% | -14.8% | -16.2% | 12.521 | 7.555–11.877 |
| `construction-array` | 6.397 | 2.403 | 1.980 | 82.4% | -62.4% | -64.5% | 3.556 | 2.101–2.824 |
| `ordering-cmp` | 2.665 | 2.750 | 1.289 | 46.9% | +3.2% | -0.0% | 3.628 | 2.164–3.276 |
| `ordering-equal` | 2.642 | 2.450 | 1.193 | 48.7% | -7.3% | -7.6% | 4.645 | 2.271–3.522 |
| `ordering-less` | 2.704 | 2.558 | 1.247 | 48.8% | -5.4% | -2.9% | 4.120 | 2.146–3.469 |
| `ordering-sort` | 3.690 | 3.505 | 3.749 | 107.0% | -5.0% | -5.3% | 5.530 | 3.019–4.954 |
| `ordering-group` | 3.508 | 3.686 | 1.922 | 52.1% | +5.1% | +0.4% | 6.463 | 2.994–4.700 |
| `committed-small_id` | 0.668 | 0.579 | 0.291 | 50.3% | -13.3% | -0.4% | 2.062 | 0.503–1.470 |
| `committed-small_member` | 0.831 | 0.818 | 0.320 | 39.1% | -1.6% | +0.9% | 3.982 | 0.621–1.220 |
| `committed-small_stored` | 0.747 | 0.758 | 0.307 | 40.6% | +1.4% | -1.0% | 1.986 | 0.559–1.043 |
| `committed-small_constant` | 0.740 | 0.769 | 0.304 | 39.6% | +4.0% | +2.1% | 3.402 | 0.564–1.585 |
| `committed-small_table` | 0.655 | 0.692 | 0.320 | 46.2% | +5.7% | +1.9% | 1.305 | 0.566–0.834 |
| `committed-large_id` | 0.543 | 0.572 | 0.252 | 44.1% | +5.3% | +2.7% | 1.090 | 0.494–0.759 |
| `committed-large_member` | 1.577 | 1.537 | 2.090 | 136.0% | -2.6% | -1.7% | 2.136 | 1.392–1.769 |
| `committed-large_stored` | 1.625 | 1.591 | 2.199 | 138.2% | -2.1% | -2.2% | 2.328 | 1.353–1.774 |
| `committed-large_constant` | 1.629 | 1.523 | 2.238 | 146.9% | -6.5% | -4.0% | 3.888 | 1.353–2.143 |
| `committed-large_table` | 1.560 | 1.511 | 2.695 | 178.3% | -3.1% | -4.7% | 2.560 | 1.248–2.245 |
| `committed-unused_id` | 0.554 | 0.559 | 0.264 | 47.2% | +0.9% | +0.6% | 0.800 | 0.460–0.612 |
| `committed-unused_member` | 0.764 | 0.789 | 0.295 | 37.4% | +3.3% | -3.7% | 1.308 | 0.661–0.960 |
| `committed-unused_stored` | 0.697 | 0.741 | 0.300 | 40.5% | +6.2% | +3.1% | 3.102 | 0.625–1.301 |
| `committed-unused_constant` | 0.738 | 0.774 | 0.309 | 39.9% | +5.0% | +2.3% | 1.529 | 0.545–0.947 |
| `committed-unused_table` | 0.655 | 0.696 | 0.351 | 50.5% | +6.1% | +1.7% | 0.990 | 0.591–0.824 |
| `committed-many_id` | 2.573 | 2.109 | 0.468 | 22.2% | -18.1% | -19.2% | 3.355 | 1.790–3.044 |
| `committed-many_member` | 2.921 | 2.659 | 0.931 | 35.0% | -9.0% | -9.1% | 3.682 | 2.247–3.521 |
| `committed-many_stored` | 3.544 | 3.200 | 1.481 | 46.3% | -9.7% | -12.0% | 4.439 | 2.727–4.145 |
| `committed-many_constant` | 2.851 | 2.545 | 1.319 | 51.8% | -10.8% | -8.5% | 4.670 | 2.095–3.543 |
| `committed-many_table` | 3.289 | 2.721 | 2.727 | 100.2% | -17.3% | -17.3% | 3.863 | 2.142–3.371 |
| `storage-small_id` | 1.594 | 1.756 | 0.411 | 23.4% | +10.2% | -6.7% | 5.929 | 1.334–3.479 |
| `storage-small_member` | 2.114 | 2.130 | 0.402 | 18.9% | +0.8% | -8.5% | 6.230 | 1.593–4.004 |
| `storage-small_stored` | 1.982 | 1.880 | 0.420 | 22.3% | -5.1% | -8.5% | 6.773 | 1.359–2.807 |
| `storage-small_constant` | 1.740 | 1.879 | 0.453 | 24.1% | +8.0% | -2.4% | 5.485 | 1.440–2.576 |
| `storage-small_table` | 1.955 | 1.702 | 0.517 | 30.4% | -12.9% | -8.2% | 5.639 | 1.393–2.311 |
| `storage-large_id` | 1.492 | 1.478 | 0.328 | 22.2% | -1.0% | +0.2% | 3.566 | 1.237–1.751 |
| `storage-large_member` | 2.330 | 2.161 | 2.352 | 108.8% | -7.3% | -2.5% | 11.021 | 1.761–6.322 |
| `storage-large_stored` | 2.040 | 2.115 | 2.400 | 113.5% | +3.6% | -5.4% | 4.224 | 1.815–3.192 |
| `storage-large_constant` | 2.137 | 2.088 | 2.375 | 113.7% | -2.3% | +4.5% | 4.678 | 1.388–2.412 |
| `storage-large_table` | 2.099 | 1.958 | 3.135 | 160.1% | -6.7% | -5.9% | 5.496 | 1.752–2.213 |
| `storage-unused_id` | 1.438 | 1.513 | 0.354 | 23.4% | +5.3% | +0.2% | 3.306 | 1.264–2.207 |
| `storage-unused_member` | 2.010 | 1.884 | 0.426 | 22.6% | -6.3% | -4.7% | 3.030 | 1.526–2.397 |
| `storage-unused_stored` | 1.603 | 1.686 | 0.382 | 22.6% | +5.2% | -1.4% | 5.745 | 1.349–2.417 |
| `storage-unused_constant` | 1.678 | 1.804 | 0.406 | 22.5% | +7.5% | -6.5% | 3.913 | 1.434–2.320 |
| `storage-unused_table` | 1.671 | 1.670 | 0.424 | 25.4% | -0.0% | -2.9% | 4.904 | 1.433–2.289 |
| `storage-many_id` | 3.792 | 3.277 | 0.625 | 19.1% | -13.6% | -7.8% | 7.285 | 3.011–3.680 |
| `storage-many_member` | 4.141 | 3.924 | 1.069 | 27.3% | -5.2% | -9.8% | 8.282 | 3.341–4.608 |
| `storage-many_stored` | 4.865 | 4.638 | 1.629 | 35.1% | -4.7% | -9.0% | 17.574 | 4.114–8.609 |
| `storage-many_constant` | 4.484 | 4.216 | 1.598 | 37.9% | -6.0% | -5.3% | 35.860 | 3.274–16.303 |
| `storage-many_table` | 4.489 | 4.311 | 3.088 | 71.6% | -3.9% | -11.0% | 12.818 | 3.446–9.833 |
| `sparse-0_member` | 2.083 | 1.937 | 0.818 | 42.2% | -7.0% | -2.8% | 3.942 | 1.663–3.245 |
| `sparse-0_stored` | 2.796 | 2.741 | 1.393 | 50.8% | -2.0% | -3.6% | 4.657 | 2.124–4.073 |
| `sparse-64_member` | 3.148 | 2.851 | 1.307 | 45.9% | -9.4% | -7.4% | 4.088 | 2.175–3.243 |
| `sparse-64_stored` | 3.487 | 3.285 | 2.047 | 62.3% | -5.8% | -5.5% | 5.780 | 2.941–4.633 |
| `sparse-256_member` | 3.866 | 3.684 | 2.418 | 65.6% | -4.7% | -8.1% | 11.477 | 2.614–5.345 |
| `sparse-256_stored` | 4.191 | 3.870 | 2.606 | 67.3% | -7.6% | -8.7% | 5.179 | 3.043–4.338 |
| `sparse_tx-0_member` | 2.710 | 2.449 | 1.003 | 40.9% | -9.6% | -8.2% | 5.268 | 2.137–4.335 |
| `sparse_tx-0_stored` | 3.296 | 3.037 | 1.465 | 48.2% | -7.9% | -8.7% | 4.688 | 2.648–4.610 |
| `sparse_tx-64_member` | 4.214 | 3.701 | 1.196 | 32.3% | -12.2% | -11.6% | 5.801 | 3.227–5.633 |
| `sparse_tx-64_stored` | 4.755 | 4.434 | 1.930 | 43.5% | -6.8% | -5.9% | 6.027 | 3.921–4.805 |
| `sparse_tx-256_member` | 8.478 | 7.874 | 2.434 | 30.9% | -7.1% | -8.8% | 10.382 | 7.066–9.618 |
| `sparse_tx-256_stored` | 8.421 | 7.919 | 2.812 | 35.5% | -6.0% | -8.3% | 10.972 | 6.612–10.463 |
| `sparse_insert-0` | 18.722 | 18.253 | 7.522 | 41.2% | -2.5% | -3.2% | 33.884 | 16.554–24.643 |
| `sparse_insert-64` | 23.941 | 22.577 | 8.845 | 39.2% | -5.7% | -6.1% | 47.720 | 19.721–31.058 |
| `sparse_insert-256` | 51.173 | 45.444 | 14.265 | 31.4% | -11.2% | -9.1% | 82.768 | 35.688–56.565 |
| `sparse_dml-0_member` | 2.640 | 2.172 | 1.010 | 46.5% | -17.8% | -12.4% | 6.544 | 1.730–5.411 |
| `sparse_dml-0_stored` | 3.707 | 3.281 | 1.620 | 49.4% | -11.5% | -12.4% | 6.493 | 2.111–5.453 |
| `sparse_dml-64_member` | 3.657 | 2.953 | 1.406 | 47.6% | -19.3% | -22.9% | 8.309 | 1.879–5.155 |
| `sparse_dml-64_stored` | 4.321 | 3.740 | 1.929 | 51.6% | -13.4% | -15.7% | 11.583 | 2.504–6.945 |
| `sparse_dml-256_member` | 4.312 | 3.676 | 2.552 | 69.4% | -14.8% | -10.9% | 6.847 | 2.893–4.868 |
| `sparse_dml-256_stored` | 4.494 | 4.267 | 3.100 | 72.7% | -5.0% | -1.8% | 11.874 | 3.615–5.227 |

## Verification and outstanding work

The r266, r268 and r270 CI schedules passed 115/115 including all nine
core JSON suites. The final schedule took 220.527 seconds. r266 also
passed the 844 DDL and index cases. The r270 build passed 39 recovery
cases, 39 Rust JSON and expression tests, 147 Rust storage and
transaction tests, 52 public API checks and pgtest selections of 171,
106, 21 and 588 cases. The local validation wrapper previously expected
170 in the first selection. It was updated to require 171 after adding
the constructor case. The full selection ran again. Clippy completed
on each touched crate, with existing warnings in several crates.

The three differential seeds (190731, 194820 and 190212) covered
5,214 statements. Ten additional output groups matched PG19 byte
for byte. The constructor generator produced another 663 matching
output or error lines. The 2,049-row fixture produced 16 matching
lines including prepared and variadic calls, SQLSTATE 22023 for a
NULL key, SQLSTATE 22003 for a shadowed arithmetic overflow and
successful subsequent execution after savepoint rollback.

Separate mutations made the attribute reader use a different
invalidation key, omitted the printed lengths of JSON literals and
stopped looking at later keys after a match. The tests caught a stale
sequence name, an incorrect wide container image and a missing 22023
error respectively. They passed after restoration.

The local downstream outputs matched the baseline, including the
existing pg024_transactions_trigger_statement_snapshot failure.
No downstream assertions changed. Remote seekdb_test CI remains
unverified. The earlier r236 UnregisteredTablet incident remains
unresolved. These results cover the scan matrix and diagnostics.
They do not certify the entire JSON performance or reliability goal.
