# Borrowed JSON batches

In the r272 full comparison, **16 of 80 queries reached 80% of
PostgreSQL 19 speed**. Of those, 13 reached parity. Another 6
were between 60% and 80%, and 58 fell below 60%. Against r260,
58 elapsed medians and 55 SQL CPU medians improved. The per-query
performance goal remains open.

[Raw measurements, SQL and allocation probe](json-borrowed-batches.json)
include 39,312 measurements over six endpoint permutations, including
52 zero CPU readings. The timing conventions, compiler and machine
setup follow [the earlier scan experiments](json-scan-pages.md).
Each comparison uses its own baseline. The [preceding report](json-scalar-projections.md)
describes the r270 projection controls and the remaining SQL scan costs.

## Why delay allocation

The cursor used to allocate one SQL scalar for every slot in the
layout, even when all 128 rows in a batch supplied borrowed fields.
It restored the signed primary key into that buffer even when the
consumer only needed a JSONB field. 9ea2029601 checks the key width
and range with the same code used for ordinary reads. The first
row that needs regular decoding creates the buffer. The rest of the
batch can reuse it.

The initial r271 experiment delayed allocation for all scans. It
raised object construction elapsed by 7.9% and CPU by 7.2% against
r270. r272 keeps ordinary allocations outside the loop and inlines
the shared key check. On the 41-query comparison, 36 elapsed and
36 SQL CPU medians fell. Object construction elapsed fell 1.9%.
The 16,384-row JSON_TABLE elapsed median fell 10.1%.

## Allocation results

The isolated Release probe checks 128 projected integer documents
in each case. It uses a reader with one eight-byte key allocation
per row. Thus 1,024 bytes are attributable to the probe reader itself.
The fallback run declines the borrowed image of row 65, then checks
the same decoded document and its primary key. These are requested
bytes during a batch, not RSS measurements.

| Spare columns | All borrowed r270 | All borrowed r272 | One fallback r270 | One fallback r272 |
|---|---:|---:|---:|---:|
| 0 | 1072 | 1024 | 1168 | 1168 |
| 64 | 2608 | 1024 | 2704 | 2704 |
| 256 | 7216 | 1024 | 7312 | 7312 |

## Reproduction

Export the same absolute paths as in the [page tests](json-scan-pages.md#reproduction).
Use PG19 at 154617c64f, fresh working directories, the Release binaries
from the revisions in the archive and the listed patch for r271.
Use disposable databases. Run the allocation probe from the r272
checkout. It builds the two versions of the row crates under a
temporary workspace. Its additional sql-types dependency belongs to
the probe.

```sh
python3 - <<'END'
import json, os
from pathlib import Path
a = json.loads(Path('docs/developer-guide/en/json-borrowed-batches.json').read_text())
j = Path(os.environ['J'])
(j / 'probekey').write_text(a['allocator']['script'])
(j / 'bench220').write_text(a['drivers']['bench220'])
(j / 'lazy.sql').write_text(a['sql'])
END
bash "$J/probekey"
for v in 271 272
do
    taskset -c 8-13 python3 "$J/bench220" r$v r270 lazy committed scan sparse sparse_dml construction
done
taskset -c 8-13 python3 "$J/bench220" r272 r260 all selection subtree construction ordering committed storage sparse sparse_tx sparse_insert sparse_dml
taskset -c 8-13 python3 "$J/bench220" r272 r270 recheck storage
```

For the additional 4,099-row comparison, run the extracted SQL with
`psql -XqAt -v VERBOSITY=sqlstate -f "$J/lazy.sql"` against both
servers and compare combined output. Nine lines matched PG19 on
r270, r271 and r272, including 22P02 and 2203A, rollback to savepoint
and a missing column with a default.

## Targeted comparison

| Query | r270 ms | r272 ms | PG ms | Speed | Elapsed change | CPU change | r272 P95 ms | r272 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `committed-small_id` | 0.712 | 0.742 | 0.338 | 45.6% | +4.3% | +2.2% | 6.145 | 0.535–1.085 |
| `committed-small_member` | 0.834 | 0.794 | 0.337 | 42.4% | -4.8% | -4.3% | 1.451 | 0.536–0.999 |
| `committed-small_stored` | 0.772 | 0.753 | 0.326 | 43.3% | -2.5% | -4.0% | 1.423 | 0.586–0.962 |
| `committed-small_constant` | 0.727 | 0.726 | 0.306 | 42.1% | -0.1% | -1.4% | 1.655 | 0.575–0.786 |
| `committed-small_table` | 0.696 | 0.675 | 0.340 | 50.3% | -2.9% | +0.3% | 1.194 | 0.538–0.718 |
| `committed-large_id` | 0.571 | 0.551 | 0.278 | 50.4% | -3.4% | +0.5% | 1.368 | 0.486–0.639 |
| `committed-large_member` | 1.777 | 1.603 | 2.299 | 143.4% | -9.8% | -10.4% | 2.306 | 1.348–1.936 |
| `committed-large_stored` | 1.786 | 1.625 | 2.471 | 152.0% | -9.0% | -8.3% | 2.666 | 1.307–2.000 |
| `committed-large_constant` | 1.716 | 1.520 | 2.184 | 143.7% | -11.5% | -10.2% | 2.253 | 1.267–1.814 |
| `committed-large_table` | 1.718 | 1.586 | 2.787 | 175.7% | -7.7% | -9.0% | 2.749 | 1.320–1.999 |
| `committed-unused_id` | 0.537 | 0.544 | 0.253 | 46.6% | +1.2% | -2.8% | 0.804 | 0.506–0.577 |
| `committed-unused_member` | 0.712 | 0.724 | 0.273 | 37.8% | +1.7% | +0.5% | 1.093 | 0.590–0.877 |
| `committed-unused_stored` | 0.691 | 0.676 | 0.304 | 45.0% | -2.3% | +0.8% | 1.074 | 0.557–0.937 |
| `committed-unused_constant` | 0.703 | 0.657 | 0.286 | 43.5% | -6.5% | -3.6% | 0.969 | 0.569–0.806 |
| `committed-unused_table` | 0.664 | 0.673 | 0.345 | 51.2% | +1.3% | -2.0% | 0.941 | 0.553–0.741 |
| `committed-many_id` | 2.062 | 1.915 | 0.459 | 24.0% | -7.1% | -6.1% | 3.136 | 1.787–2.981 |
| `committed-many_member` | 2.518 | 2.396 | 0.897 | 37.5% | -4.8% | -8.3% | 3.450 | 2.077–3.282 |
| `committed-many_stored` | 3.538 | 3.299 | 1.611 | 48.8% | -6.7% | -8.7% | 4.403 | 2.719–3.979 |
| `committed-many_constant` | 3.027 | 2.742 | 1.538 | 56.1% | -9.4% | -8.9% | 3.957 | 2.267–3.747 |
| `committed-many_table` | 2.521 | 2.365 | 2.374 | 100.4% | -6.2% | -5.6% | 3.799 | 2.097–3.578 |
| `scan-many_id` | 9.605 | 9.300 | 1.543 | 16.6% | -3.2% | -2.6% | 13.035 | 8.565–11.163 |
| `scan-many_member` | 11.263 | 10.713 | 4.094 | 38.2% | -4.9% | -4.8% | 13.669 | 9.759–11.502 |
| `scan-many_stored` | 14.617 | 13.877 | 8.109 | 58.4% | -5.1% | -5.5% | 19.129 | 12.629–15.045 |
| `scan-many_constant` | 11.856 | 11.209 | 7.276 | 64.9% | -5.5% | -6.2% | 14.938 | 10.030–14.147 |
| `scan-many_table` | 12.096 | 10.875 | 15.891 | 146.1% | -10.1% | -8.4% | 19.524 | 9.923–13.268 |
| `sparse-0_member` | 2.109 | 1.936 | 0.853 | 44.1% | -8.2% | -8.8% | 2.924 | 1.737–2.162 |
| `sparse-0_stored` | 2.734 | 2.644 | 1.377 | 52.1% | -3.3% | -3.4% | 4.201 | 2.309–3.320 |
| `sparse-64_member` | 2.679 | 2.485 | 1.203 | 48.4% | -7.2% | -10.1% | 5.614 | 1.993–3.671 |
| `sparse-64_stored` | 3.057 | 2.879 | 1.687 | 58.6% | -5.8% | -9.3% | 3.647 | 2.708–3.009 |
| `sparse-256_member` | 3.690 | 3.180 | 2.126 | 66.9% | -13.8% | -14.3% | 4.166 | 3.034–3.796 |
| `sparse-256_stored` | 3.852 | 3.624 | 2.506 | 69.2% | -5.9% | -8.1% | 4.905 | 3.104–4.156 |
| `sparse_dml-0_member` | 3.927 | 3.579 | 0.926 | 25.9% | -8.9% | -6.8% | 6.335 | 1.843–4.290 |
| `sparse_dml-0_stored` | 4.531 | 4.092 | 1.403 | 34.3% | -9.7% | -10.1% | 5.868 | 3.646–5.298 |
| `sparse_dml-64_member` | 4.362 | 3.886 | 1.149 | 29.6% | -10.9% | -10.1% | 5.795 | 3.473–4.566 |
| `sparse_dml-64_stored` | 5.193 | 4.845 | 1.769 | 36.5% | -6.7% | -2.9% | 6.446 | 4.115–5.736 |
| `sparse_dml-256_member` | 5.479 | 4.871 | 2.289 | 47.0% | -11.1% | -13.1% | 8.721 | 4.420–7.850 |
| `sparse_dml-256_stored` | 6.730 | 6.471 | 3.375 | 52.1% | -3.8% | -7.4% | 8.811 | 5.113–7.130 |
| `construction-integer` | 1.750 | 1.764 | 0.453 | 25.7% | +0.8% | -2.7% | 4.809 | 1.353–3.929 |
| `construction-object` | 2.418 | 2.372 | 1.712 | 72.2% | -1.9% | -2.7% | 6.915 | 2.127–4.310 |
| `construction-duplicate` | 9.458 | 9.354 | 4.976 | 53.2% | -1.1% | -4.6% | 18.554 | 7.644–12.893 |
| `construction-array` | 2.539 | 2.502 | 2.028 | 81.0% | -1.4% | -1.5% | 3.703 | 1.876–3.602 |

## Complete matrix

| Query | r260 ms | r272 ms | PG ms | Speed | Elapsed change | CPU change | r272 P95 ms | r272 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `selection-wildcard` | 1.389 | 1.421 | 2.885 | 203.1% | +2.2% | +2.8% | 5.537 | 0.843–2.847 |
| `selection-stored` | 2.654 | 2.620 | 3.186 | 121.6% | -1.3% | -3.2% | 4.940 | 1.931–4.202 |
| `selection-dense` | 2.377 | 2.366 | 4.473 | 189.0% | -0.5% | +3.4% | 7.069 | 1.582–3.155 |
| `selection-rare` | 1.806 | 1.765 | 2.078 | 117.8% | -2.3% | -0.7% | 2.922 | 1.334–2.248 |
| `selection-empty` | 1.650 | 1.488 | 2.453 | 164.9% | -9.8% | -4.3% | 3.215 | 1.141–2.360 |
| `subtree-field` | 1.637 | 1.536 | 0.801 | 52.2% | -6.2% | -0.7% | 7.482 | 1.191–3.195 |
| `subtree-stored` | 2.054 | 1.941 | 0.862 | 44.4% | -5.5% | -5.4% | 5.438 | 1.431–3.211 |
| `subtree-wildcard` | 1.973 | 1.874 | 0.894 | 47.7% | -5.0% | -4.2% | 4.684 | 1.296–2.309 |
| `subtree-filter` | 2.432 | 2.311 | 1.050 | 45.4% | -5.0% | -4.2% | 7.290 | 1.592–4.086 |
| `subtree-nested` | 2.025 | 2.076 | 1.086 | 52.3% | +2.5% | -5.2% | 4.243 | 1.638–2.668 |
| `construction-integer` | 2.078 | 2.000 | 0.615 | 30.7% | -3.7% | -10.9% | 3.351 | 1.587–2.519 |
| `construction-object` | 6.413 | 2.850 | 2.006 | 70.4% | -55.6% | -61.8% | 4.582 | 2.478–3.346 |
| `construction-duplicate` | 12.766 | 10.841 | 6.239 | 57.5% | -15.1% | -12.2% | 18.885 | 8.228–12.727 |
| `construction-array` | 9.185 | 3.165 | 2.880 | 91.0% | -65.5% | -63.6% | 14.122 | 2.309–4.374 |
| `ordering-cmp` | 3.094 | 3.025 | 1.375 | 45.5% | -2.3% | +2.0% | 5.485 | 2.234–3.734 |
| `ordering-equal` | 3.409 | 3.022 | 1.588 | 52.5% | -11.3% | -8.5% | 5.407 | 2.368–3.760 |
| `ordering-less` | 3.354 | 3.008 | 1.441 | 47.9% | -10.3% | -9.9% | 4.615 | 2.678–3.536 |
| `ordering-sort` | 3.791 | 3.937 | 4.098 | 104.1% | +3.8% | +6.7% | 5.906 | 3.404–4.768 |
| `ordering-group` | 3.728 | 3.819 | 1.994 | 52.2% | +2.5% | -1.0% | 5.378 | 3.228–4.603 |
| `committed-small_id` | 0.717 | 0.726 | 0.379 | 52.2% | +1.2% | -0.4% | 5.544 | 0.530–0.918 |
| `committed-small_member` | 0.926 | 0.886 | 0.422 | 47.6% | -4.3% | +0.7% | 4.769 | 0.680–1.380 |
| `committed-small_stored` | 0.796 | 0.861 | 0.385 | 44.7% | +8.2% | +1.3% | 5.581 | 0.592–1.402 |
| `committed-small_constant` | 0.775 | 0.749 | 0.348 | 46.4% | -3.4% | +4.4% | 1.812 | 0.672–1.407 |
| `committed-small_table` | 0.783 | 0.721 | 0.417 | 57.8% | -7.8% | +3.7% | 2.093 | 0.658–1.135 |
| `committed-large_id` | 0.579 | 0.591 | 0.296 | 50.0% | +2.1% | +0.0% | 2.666 | 0.524–0.742 |
| `committed-large_member` | 1.757 | 1.758 | 2.414 | 137.3% | +0.1% | +3.1% | 2.897 | 1.302–2.330 |
| `committed-large_stored` | 1.712 | 1.688 | 2.220 | 131.5% | -1.4% | -1.6% | 4.125 | 1.372–2.518 |
| `committed-large_constant` | 1.860 | 1.663 | 2.253 | 135.5% | -10.6% | -8.1% | 12.806 | 1.348–4.463 |
| `committed-large_table` | 1.883 | 1.725 | 2.971 | 172.2% | -8.4% | -11.7% | 2.615 | 1.432–1.979 |
| `committed-unused_id` | 0.625 | 0.626 | 0.284 | 45.4% | +0.2% | +7.4% | 1.523 | 0.538–0.825 |
| `committed-unused_member` | 0.824 | 0.827 | 0.375 | 45.4% | +0.4% | -0.4% | 2.221 | 0.727–0.998 |
| `committed-unused_stored` | 0.704 | 0.710 | 0.308 | 43.4% | +0.9% | -0.2% | 1.745 | 0.680–1.148 |
| `committed-unused_constant` | 0.739 | 0.768 | 0.353 | 46.0% | +3.8% | +1.4% | 2.048 | 0.692–0.905 |
| `committed-unused_table` | 0.692 | 0.719 | 0.370 | 51.5% | +3.8% | +5.0% | 3.726 | 0.627–1.643 |
| `committed-many_id` | 2.640 | 2.496 | 0.565 | 22.7% | -5.5% | -4.9% | 6.960 | 2.250–3.480 |
| `committed-many_member` | 2.857 | 2.461 | 0.919 | 37.3% | -13.8% | -12.7% | 4.622 | 2.192–4.239 |
| `committed-many_stored` | 3.710 | 3.279 | 1.547 | 47.2% | -11.6% | -10.4% | 5.406 | 2.643–4.782 |
| `committed-many_constant` | 3.127 | 2.762 | 1.421 | 51.5% | -11.7% | -11.0% | 5.031 | 2.586–3.238 |
| `committed-many_table` | 3.150 | 2.770 | 2.571 | 92.8% | -12.1% | -15.1% | 3.985 | 2.048–3.572 |
| `storage-small_id` | 1.820 | 1.932 | 0.417 | 21.6% | +6.1% | +5.9% | 5.097 | 1.472–2.703 |
| `storage-small_member` | 2.501 | 2.794 | 0.518 | 18.5% | +11.7% | -3.7% | 9.093 | 1.522–6.111 |
| `storage-small_stored` | 2.646 | 2.411 | 0.504 | 20.9% | -8.9% | -0.8% | 9.191 | 1.310–4.664 |
| `storage-small_constant` | 2.623 | 2.414 | 0.550 | 22.8% | -7.9% | -2.8% | 17.907 | 1.343–5.356 |
| `storage-small_table` | 2.177 | 2.327 | 0.591 | 25.4% | +6.9% | +10.0% | 14.284 | 1.555–7.606 |
| `storage-large_id` | 2.067 | 2.024 | 0.428 | 21.1% | -2.1% | +4.5% | 11.276 | 1.213–6.399 |
| `storage-large_member` | 2.607 | 2.920 | 2.623 | 89.9% | +12.0% | +9.1% | 7.118 | 2.190–4.196 |
| `storage-large_stored` | 2.341 | 2.222 | 2.617 | 117.8% | -5.1% | +4.5% | 7.000 | 1.577–3.222 |
| `storage-large_constant` | 2.608 | 2.632 | 2.764 | 105.0% | +1.0% | +2.5% | 8.585 | 1.901–4.189 |
| `storage-large_table` | 2.217 | 2.479 | 3.351 | 135.2% | +11.8% | +9.8% | 23.326 | 1.393–15.148 |
| `storage-unused_id` | 1.703 | 1.790 | 0.408 | 22.8% | +5.1% | +10.2% | 8.006 | 1.239–2.613 |
| `storage-unused_member` | 2.161 | 2.212 | 0.422 | 19.1% | +2.3% | +4.6% | 13.185 | 1.493–3.676 |
| `storage-unused_stored` | 2.114 | 1.919 | 0.501 | 26.1% | -9.2% | +3.3% | 3.929 | 1.698–2.278 |
| `storage-unused_constant` | 2.356 | 2.206 | 0.491 | 22.3% | -6.4% | +1.5% | 8.104 | 1.478–2.628 |
| `storage-unused_table` | 2.215 | 2.080 | 0.543 | 26.1% | -6.1% | +10.2% | 7.677 | 1.545–4.035 |
| `storage-many_id` | 5.465 | 4.911 | 0.871 | 17.7% | -10.1% | -5.2% | 87.683 | 3.845–13.685 |
| `storage-many_member` | 6.003 | 4.961 | 1.316 | 26.5% | -17.4% | -12.4% | 30.918 | 3.698–9.357 |
| `storage-many_stored` | 6.024 | 5.542 | 1.894 | 34.2% | -8.0% | -3.3% | 14.102 | 5.120–6.871 |
| `storage-many_constant` | 5.393 | 4.947 | 1.797 | 36.3% | -8.3% | -7.0% | 17.355 | 3.930–8.015 |
| `storage-many_table` | 4.759 | 4.973 | 3.146 | 63.3% | +4.5% | -5.5% | 16.475 | 3.854–6.620 |
| `sparse-0_member` | 2.670 | 2.500 | 1.040 | 41.6% | -6.4% | -5.6% | 4.735 | 2.110–3.455 |
| `sparse-0_stored` | 3.717 | 3.399 | 1.649 | 48.5% | -8.6% | -8.0% | 6.037 | 2.570–4.228 |
| `sparse-64_member` | 3.572 | 3.041 | 1.490 | 49.0% | -14.9% | -11.8% | 6.668 | 2.197–4.109 |
| `sparse-64_stored` | 4.368 | 3.709 | 2.271 | 61.2% | -15.1% | -10.7% | 5.775 | 2.900–5.086 |
| `sparse-256_member` | 4.070 | 3.612 | 2.583 | 71.5% | -11.3% | -9.1% | 5.986 | 2.977–4.727 |
| `sparse-256_stored` | 4.710 | 4.267 | 3.122 | 73.2% | -9.4% | -5.7% | 7.718 | 3.552–5.864 |
| `sparse_tx-0_member` | 3.250 | 2.895 | 1.073 | 37.1% | -10.9% | -6.3% | 10.452 | 2.182–3.852 |
| `sparse_tx-0_stored` | 3.918 | 3.460 | 1.593 | 46.0% | -11.7% | -12.3% | 9.420 | 2.716–5.275 |
| `sparse_tx-64_member` | 4.484 | 3.932 | 1.370 | 34.8% | -12.3% | -12.2% | 5.579 | 3.386–5.251 |
| `sparse_tx-64_stored` | 4.853 | 4.401 | 1.829 | 41.6% | -9.3% | -6.6% | 6.033 | 3.896–5.577 |
| `sparse_tx-256_member` | 8.247 | 7.742 | 2.181 | 28.2% | -6.1% | -4.8% | 11.179 | 6.825–9.981 |
| `sparse_tx-256_stored` | 8.753 | 7.967 | 2.847 | 35.7% | -9.0% | -5.8% | 10.159 | 7.309–10.044 |
| `sparse_insert-0` | 18.768 | 18.031 | 7.998 | 44.4% | -3.9% | -3.5% | 35.401 | 16.348–20.637 |
| `sparse_insert-64` | 28.891 | 25.936 | 9.942 | 38.3% | -10.2% | -8.2% | 57.355 | 21.498–37.441 |
| `sparse_insert-256` | 45.188 | 44.504 | 14.717 | 33.1% | -1.5% | -6.9% | 76.793 | 39.168–51.775 |
| `sparse_dml-0_member` | 3.727 | 3.385 | 1.066 | 31.5% | -9.2% | -14.3% | 5.771 | 1.946–4.641 |
| `sparse_dml-0_stored` | 4.167 | 3.837 | 1.451 | 37.8% | -7.9% | -9.5% | 6.052 | 2.539–4.734 |
| `sparse_dml-64_member` | 4.007 | 3.562 | 1.229 | 34.5% | -11.1% | -14.1% | 5.266 | 1.999–4.537 |
| `sparse_dml-64_stored` | 4.668 | 4.136 | 1.808 | 43.7% | -11.4% | -14.7% | 5.883 | 2.595–5.247 |
| `sparse_dml-256_member` | 5.352 | 3.858 | 2.204 | 57.1% | -27.9% | -30.7% | 7.435 | 3.387–5.916 |
| `sparse_dml-256_stored` | 5.829 | 4.203 | 2.737 | 65.1% | -27.9% | -26.9% | 8.746 | 3.628–8.604 |

## Regression checks

In the full matrix against r260 the large transaction-local member
sum and JSON_TABLE aggregate took 12.0% and 11.8% longer. Both still
exceeded 80% of PG speed. A second experiment isolated the storage
workloads and used r270 as the baseline to check the buffer change.
The member elapsed increase persisted at 13.3% while CPU fell 2.4%.
The JSON_TABLE elapsed median fell 12.1% in this comparison. The
member slowdown remains open. These measurements cannot separate
host scheduling effects from changes in the database.

| Query | r270 ms | r272 ms | PG ms | Speed | Elapsed change | CPU change | r272 P95 ms | r272 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `storage-small_id` | 1.373 | 1.442 | 0.316 | 21.9% | +5.0% | +7.8% | 8.082 | 0.944–3.145 |
| `storage-small_member` | 1.827 | 1.995 | 0.402 | 20.2% | +9.2% | -3.5% | 6.158 | 1.462–4.120 |
| `storage-small_stored` | 1.624 | 1.750 | 0.348 | 19.9% | +7.7% | +1.3% | 3.749 | 1.335–2.256 |
| `storage-small_constant` | 1.695 | 1.795 | 0.403 | 22.4% | +5.9% | +1.6% | 4.603 | 1.443–2.938 |
| `storage-small_table` | 1.779 | 1.641 | 0.441 | 26.9% | -7.7% | -5.5% | 7.568 | 1.303–2.852 |
| `storage-large_id` | 1.673 | 1.645 | 0.324 | 19.7% | -1.7% | -4.2% | 7.293 | 1.259–3.099 |
| `storage-large_member` | 2.358 | 2.670 | 2.530 | 94.8% | +13.3% | -2.4% | 8.427 | 1.711–4.053 |
| `storage-large_stored` | 2.433 | 2.230 | 2.531 | 113.5% | -8.4% | -3.9% | 8.333 | 1.605–3.466 |
| `storage-large_constant` | 2.262 | 2.066 | 2.602 | 126.0% | -8.7% | -9.4% | 10.082 | 1.287–7.002 |
| `storage-large_table` | 2.292 | 2.015 | 2.932 | 145.5% | -12.1% | -9.6% | 11.287 | 1.390–3.363 |
| `storage-unused_id` | 1.591 | 1.703 | 0.329 | 19.3% | +7.0% | +7.2% | 5.390 | 0.946–2.295 |
| `storage-unused_member` | 1.876 | 2.031 | 0.338 | 16.6% | +8.3% | +3.7% | 5.340 | 1.503–2.962 |
| `storage-unused_stored` | 1.859 | 1.645 | 0.317 | 19.3% | -11.5% | -4.3% | 3.444 | 1.184–2.007 |
| `storage-unused_constant` | 1.676 | 1.877 | 0.352 | 18.8% | +12.0% | +6.4% | 3.168 | 1.358–2.785 |
| `storage-unused_table` | 1.395 | 1.570 | 0.368 | 23.5% | +12.6% | +4.7% | 5.013 | 1.255–2.516 |
| `storage-many_id` | 3.066 | 3.400 | 0.557 | 16.4% | +10.9% | +1.1% | 5.916 | 2.932–5.313 |
| `storage-many_member` | 3.965 | 3.784 | 1.025 | 27.1% | -4.6% | -0.9% | 8.909 | 3.169–6.449 |
| `storage-many_stored` | 4.549 | 4.358 | 1.612 | 37.0% | -4.2% | -3.9% | 7.775 | 3.488–5.549 |
| `storage-many_constant` | 3.994 | 3.696 | 1.393 | 37.7% | -7.5% | -2.4% | 6.332 | 3.315–5.249 |
| `storage-many_table` | 3.584 | 3.745 | 2.513 | 67.1% | +4.5% | +3.3% | 7.634 | 3.124–5.656 |

## Verification

On 9ea2029601 the Release CI run passed 115/115 in 205.663 seconds,
including all nine core JSON suites. The Rust selections passed 148
row, storage, transaction and engine tests plus 39 JSON and expression
tests. The pgtest selections passed 171, 106, 21 and 588 cases and
the recovery selection passed 39 cases. The 52 public API checks
passed. Clippy completed with warnings. Removing the compact key range
check in a private copy made the projected read of key 32768 succeed
incorrectly. The new test failed and passed again after restoration.

All 5,214 seeded differential statements and ten additional output
groups matched. The two constructor comparisons in the preceding
report also matched the PG19 reference. The local downstream results
matched the 30/31 baseline with the same trigger snapshot failure.
External seekdb_test CI remains pending. The earlier intermittent
r236 UnregisteredTablet incident remains open.
