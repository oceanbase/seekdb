# Projected JSON scans and encoding

On r248, 15 of the 80 queries reached 80% of PostgreSQL 19 speed,
including 13 at parity or faster. Three were between 60% and 80%.
The other 62 remain below 60%. The threshold applies to each query.
The 2,048-row committed JSON_TABLE aggregate reached 83.0% here
after 79.5% on r243 and 78.1% on r246. It is close to the threshold.
The 16,384-row scan below used a separate fixture.

[Raw measurements, SQL generators and experimental patches](json-projected-scans.json)
include slower trials and intermediate builds. The original r230 build
is e083a4a767. Changes in order of dependency were

* d7257c7c10 resolves physical field positions and reads packed JSON values.
* ec64134c39 prepares lateral root projections once per scan.
* adc7adc3e4 streams root JSON_TABLE inputs to aggregates.
* 141c837961 and 0509e27578 borrow exact JSON integers for projection
  and reuse prepared constant member chains. A miss defers evaluation
  of the remaining batch so a later error cannot overtake it.
* 087ba107ad and c5793f9eb4 (r240) let the next equal-sized overflow
  row refill an exclusively owned image in the same batch. A retained
  document always keeps its original bytes. There is no process cache.
* 77535e379b (r243) keeps short object keys and sorting workspace inline
  and copies validated integers of up to 20 digits after handling negative
  zero. Other spellings still use full numeric conversion.
* 5a533f6e58 (r244) handles a single in-bounds JSONPath index
  or last on an array. Strict errors and ranges use the full visitor.
* ab0ee49114 (r246) keeps nested first-item results and SQL field
  and subscript chains borrowed while projecting exact integers.
* 9fc2f3ede3 (r248) shares the terminal comparison scan with nested
  first-item filters. Exhaustion yields an empty result. A mixed-type
  item that needs more evaluation returns to the interpreter.

## Reproducing the comparison

On Linux, build each revision with the pinned toolchain using
`cargo build --release --locked --offline -p server --bin seekdb`.
Keep each binary and start it in an empty working directory on a
different loopback port. Use PG19 revision 154617c64f with 12 MB
shared buffers and its psql. Use disposable databases. The driver
creates, commits and drops tables. Use the driver from 3fed87b794
or later, including for the older binaries.

```sh
taskset -c 8-13 python3 tests/pg_regress/json_stream_compare.py \
  --psql "$PG/psql" --sql-cpu 7 --rounds 6 \
  --server r230 "$BASE_PID" "$BASE_DSN" \
  --server r248 "$NEW_PID" "$NEW_DSN" \
  --server pg "$PG_PID" "$PG_DSN" \
  --workloads selection subtree construction ordering committed storage sparse sparse_tx sparse_insert sparse_dml
```

Rotate the server arguments through ABC, BCA, CAB, CBA, BAC and
ACB, restarting servers between runs. Each run warms each query,
checks its result and measures both orders per round. The driver
sets work_mem to 64 kB for the committed scans and sparse read tests.
For each query, pool 72 samples per build. Speed equals PG median
elapsed time divided by new median elapsed time. Both change columns
compare the new build with the baseline in the same experiment.
P95 uses nearest rank. The range shows the six run medians.
Thread CPU samples include clock-resolution zeros. Host load varied
and separate correctness jobs ran on other CPUs. Compare within
each rotation set. Small changes are inconclusive.

## Complete scan matrix

The raw groups allr236, allr238, allr240, allr243, allr246 and allr248
each use r230 as the control. Respectively 12, 13, 14, 14, 14 and 15
queries met the threshold. On r248, 13 medians were slower than
r230 and 5 had higher CPU medians.

| Query | r230 ms | r248 ms | PG ms | Speed | Elapsed change | CPU change | r248 P95 ms | r248 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `selection-wildcard` | 1.169 | 1.091 | 2.626 | 240.6% | -6.6% | -6.8% | 3.688 | 0.859–1.443 |
| `selection-stored` | 2.604 | 2.591 | 3.156 | 121.8% | -0.5% | -2.6% | 4.710 | 1.820–3.541 |
| `selection-dense` | 2.313 | 2.120 | 3.874 | 182.8% | -8.3% | -6.0% | 8.769 | 1.601–4.421 |
| `selection-rare` | 1.949 | 1.854 | 2.275 | 122.7% | -4.9% | -4.1% | 4.978 | 1.478–2.304 |
| `selection-empty` | 1.509 | 1.514 | 1.942 | 128.2% | +0.4% | -2.8% | 3.793 | 1.163–1.967 |
| `subtree-field` | 2.368 | 1.359 | 0.692 | 50.9% | -42.6% | -46.0% | 3.010 | 1.081–2.003 |
| `subtree-stored` | 3.459 | 1.786 | 0.867 | 48.5% | -48.4% | -52.8% | 2.965 | 1.490–2.226 |
| `subtree-wildcard` | 2.456 | 1.571 | 0.703 | 44.8% | -36.0% | -40.3% | 3.341 | 1.228–1.921 |
| `subtree-filter` | 2.757 | 1.826 | 0.827 | 45.3% | -33.8% | -35.0% | 2.877 | 1.683–2.425 |
| `subtree-nested` | 3.315 | 1.816 | 0.997 | 54.9% | -45.2% | -52.0% | 4.702 | 1.515–2.865 |
| `construction-integer` | 1.689 | 1.707 | 0.471 | 27.6% | +1.1% | -0.7% | 3.177 | 1.539–2.704 |
| `construction-object` | 6.488 | 6.269 | 1.802 | 28.8% | -3.4% | -4.7% | 9.749 | 5.483–8.854 |
| `construction-duplicate` | 10.198 | 10.191 | 4.411 | 43.3% | -0.1% | -1.3% | 15.725 | 8.614–14.345 |
| `construction-array` | 7.838 | 7.591 | 2.325 | 30.6% | -3.2% | -4.8% | 15.245 | 6.565–9.064 |
| `ordering-cmp` | 3.202 | 2.877 | 1.412 | 49.1% | -10.2% | -7.1% | 7.198 | 2.168–3.452 |
| `ordering-equal` | 3.401 | 3.375 | 1.538 | 45.6% | -0.8% | -8.3% | 9.208 | 2.152–5.250 |
| `ordering-less` | 3.511 | 3.252 | 1.606 | 49.4% | -7.4% | -8.3% | 13.027 | 2.136–9.665 |
| `ordering-sort` | 5.043 | 4.873 | 5.221 | 107.2% | -3.4% | -5.6% | 11.654 | 3.669–6.567 |
| `ordering-group` | 4.619 | 4.504 | 2.303 | 51.1% | -2.5% | -6.2% | 14.648 | 3.050–5.666 |
| `committed-small_id` | 0.764 | 0.816 | 0.432 | 52.9% | +6.7% | +4.0% | 11.511 | 0.616–2.239 |
| `committed-small_member` | 1.033 | 1.039 | 0.437 | 42.1% | +0.6% | -4.0% | 6.096 | 0.801–1.355 |
| `committed-small_stored` | 0.911 | 0.906 | 0.385 | 42.5% | -0.5% | -2.9% | 7.482 | 0.715–2.404 |
| `committed-small_constant` | 0.871 | 0.859 | 0.405 | 47.2% | -1.4% | -1.7% | 2.477 | 0.762–0.941 |
| `committed-small_table` | 0.844 | 0.772 | 0.406 | 52.6% | -8.6% | -6.2% | 1.889 | 0.615–1.051 |
| `committed-large_id` | 0.649 | 0.654 | 0.331 | 50.6% | +0.9% | +4.2% | 2.535 | 0.571–0.802 |
| `committed-large_member` | 3.540 | 2.141 | 2.711 | 126.6% | -39.5% | -42.0% | 5.935 | 1.948–2.610 |
| `committed-large_stored` | 3.458 | 2.091 | 2.781 | 133.0% | -39.5% | -39.2% | 3.452 | 1.852–2.315 |
| `committed-large_constant` | 3.307 | 1.931 | 2.586 | 134.0% | -41.6% | -43.8% | 2.563 | 1.699–2.042 |
| `committed-large_table` | 2.232 | 1.729 | 2.901 | 167.8% | -22.5% | -24.2% | 4.382 | 1.388–2.413 |
| `committed-unused_id` | 0.660 | 0.673 | 0.318 | 47.3% | +2.0% | +1.5% | 1.264 | 0.507–0.956 |
| `committed-unused_member` | 0.879 | 0.863 | 0.370 | 42.9% | -1.8% | +2.1% | 2.988 | 0.709–2.025 |
| `committed-unused_stored` | 0.884 | 0.834 | 0.344 | 41.3% | -5.7% | -5.1% | 4.919 | 0.708–2.380 |
| `committed-unused_constant` | 0.798 | 0.823 | 0.335 | 40.7% | +3.2% | -0.7% | 6.058 | 0.679–3.150 |
| `committed-unused_table` | 0.823 | 0.750 | 0.398 | 53.1% | -8.9% | -10.0% | 4.428 | 0.585–2.310 |
| `committed-many_id` | 3.254 | 3.340 | 0.718 | 21.5% | +2.6% | -5.2% | 7.743 | 2.509–4.987 |
| `committed-many_member` | 5.465 | 3.478 | 1.065 | 30.6% | -36.4% | -39.1% | 7.761 | 2.800–5.510 |
| `committed-many_stored` | 8.258 | 4.722 | 1.943 | 41.1% | -42.8% | -40.6% | 11.489 | 3.640–7.024 |
| `committed-many_constant` | 8.024 | 4.015 | 1.915 | 47.7% | -50.0% | -49.5% | 12.989 | 2.890–7.892 |
| `committed-many_table` | 13.562 | 4.110 | 3.410 | 83.0% | -69.7% | -71.6% | 13.924 | 3.816–6.933 |
| `storage-small_id` | 3.418 | 2.706 | 0.580 | 21.4% | -20.8% | -9.7% | 27.706 | 1.728–6.508 |
| `storage-small_member` | 3.488 | 3.213 | 0.559 | 17.4% | -7.9% | -17.0% | 27.727 | 2.149–6.309 |
| `storage-small_stored` | 2.945 | 2.970 | 0.617 | 20.8% | +0.8% | -4.7% | 39.144 | 2.046–8.271 |
| `storage-small_constant` | 3.064 | 2.985 | 0.656 | 22.0% | -2.6% | -11.5% | 40.984 | 2.156–15.002 |
| `storage-small_table` | 2.567 | 2.385 | 0.676 | 28.4% | -7.1% | -7.2% | 20.898 | 1.735–5.717 |
| `storage-large_id` | 2.195 | 2.056 | 0.474 | 23.1% | -6.3% | -3.9% | 34.414 | 1.425–2.923 |
| `storage-large_member` | 3.448 | 2.901 | 2.726 | 94.0% | -15.9% | -13.3% | 13.520 | 2.114–4.585 |
| `storage-large_stored` | 2.910 | 2.767 | 2.780 | 100.5% | -4.9% | -11.6% | 10.084 | 1.927–5.496 |
| `storage-large_constant` | 2.719 | 2.454 | 2.639 | 107.6% | -9.8% | -6.4% | 9.296 | 1.953–5.371 |
| `storage-large_table` | 2.618 | 2.436 | 3.261 | 133.9% | -6.9% | -8.7% | 25.326 | 1.901–12.292 |
| `storage-unused_id` | 2.086 | 2.206 | 0.443 | 20.1% | +5.7% | -2.2% | 10.468 | 1.257–3.066 |
| `storage-unused_member` | 2.787 | 2.421 | 0.582 | 24.0% | -13.1% | -10.1% | 22.529 | 1.911–11.542 |
| `storage-unused_stored` | 2.479 | 2.469 | 0.567 | 23.0% | -0.4% | -10.6% | 21.617 | 1.947–5.664 |
| `storage-unused_constant` | 2.856 | 2.426 | 0.577 | 23.8% | -15.0% | -11.6% | 10.431 | 1.643–3.304 |
| `storage-unused_table` | 2.685 | 2.589 | 0.661 | 25.5% | -3.6% | -12.2% | 18.401 | 2.040–12.149 |
| `storage-many_id` | 4.341 | 4.300 | 0.745 | 17.3% | -0.9% | -4.3% | 14.309 | 3.331–6.281 |
| `storage-many_member` | 9.690 | 6.347 | 1.341 | 21.1% | -34.5% | -40.9% | 23.320 | 4.800–7.715 |
| `storage-many_stored` | 12.449 | 8.905 | 2.177 | 24.4% | -28.5% | -42.1% | 33.941 | 7.478–13.792 |
| `storage-many_constant` | 10.654 | 6.213 | 1.957 | 31.5% | -41.7% | -46.7% | 19.108 | 4.974–16.333 |
| `storage-many_table` | 14.120 | 4.979 | 3.312 | 66.5% | -64.7% | -71.4% | 10.273 | 4.428–5.957 |
| `sparse-0_member` | 4.790 | 2.809 | 1.107 | 39.4% | -41.4% | -43.7% | 3.799 | 2.399–3.284 |
| `sparse-0_stored` | 6.021 | 3.398 | 1.766 | 52.0% | -43.6% | -42.9% | 5.369 | 2.314–4.345 |
| `sparse-64_member` | 4.843 | 3.056 | 1.339 | 43.8% | -36.9% | -40.3% | 4.390 | 2.510–3.543 |
| `sparse-64_stored` | 6.352 | 3.987 | 1.979 | 49.6% | -37.2% | -41.7% | 6.748 | 3.208–4.825 |
| `sparse-256_member` | 6.542 | 4.307 | 2.587 | 60.1% | -34.2% | -36.6% | 10.602 | 3.605–5.785 |
| `sparse-256_stored` | 7.390 | 4.741 | 3.140 | 66.2% | -35.8% | -36.0% | 10.255 | 4.340–8.390 |
| `sparse_tx-0_member` | 5.991 | 3.867 | 1.211 | 31.3% | -35.5% | -40.4% | 7.612 | 3.158–4.633 |
| `sparse_tx-0_stored` | 7.605 | 4.706 | 1.865 | 39.6% | -38.1% | -41.4% | 7.733 | 4.000–5.816 |
| `sparse_tx-64_member` | 6.884 | 5.058 | 1.424 | 28.1% | -26.5% | -28.3% | 7.046 | 4.229–6.050 |
| `sparse_tx-64_stored` | 8.258 | 5.567 | 1.942 | 34.9% | -32.6% | -32.4% | 7.715 | 4.566–6.708 |
| `sparse_tx-256_member` | 12.134 | 9.487 | 2.612 | 27.5% | -21.8% | -24.3% | 15.865 | 7.500–11.724 |
| `sparse_tx-256_stored` | 13.476 | 10.595 | 3.425 | 32.3% | -21.4% | -22.5% | 16.435 | 8.870–12.699 |
| `sparse_insert-0` | 21.731 | 21.780 | 8.875 | 40.7% | +0.2% | -0.0% | 40.749 | 16.448–27.143 |
| `sparse_insert-64` | 25.202 | 26.676 | 10.134 | 38.0% | +5.8% | +2.8% | 53.045 | 22.688–31.940 |
| `sparse_insert-256` | 53.080 | 54.678 | 15.724 | 28.8% | +3.0% | -4.2% | 98.293 | 43.926–70.309 |
| `sparse_dml-0_member` | 4.958 | 3.375 | 1.138 | 33.7% | -31.9% | -33.9% | 7.599 | 2.319–4.559 |
| `sparse_dml-0_stored` | 6.539 | 4.399 | 1.765 | 40.1% | -32.7% | -36.0% | 7.594 | 2.902–5.059 |
| `sparse_dml-64_member` | 8.543 | 4.636 | 1.499 | 32.3% | -45.7% | -45.1% | 12.751 | 2.663–10.333 |
| `sparse_dml-64_stored` | 9.865 | 5.255 | 2.450 | 46.6% | -46.7% | -42.7% | 15.461 | 3.418–11.813 |
| `sparse_dml-256_member` | 7.597 | 5.159 | 2.719 | 52.7% | -32.1% | -33.1% | 35.105 | 3.504–30.014 |
| `sparse_dml-256_stored` | 7.713 | 5.825 | 3.113 | 53.4% | -24.5% | -26.7% | 31.315 | 4.509–30.407 |

## Subtree projections

Use `--workloads subtree --rounds 6`. The nestedr244, nestedr245
and nestedr246 groups compare against r243. The nestedr247 and
nestedr248 groups compare against r246. The four non-filtered
cases are controls in the last comparison. The first projection
prototype (r245) handled only the two-argument inner call. Default
argument expansion made recognizing the four-argument form important.
The filter prototype (r247) exposed a JSON node in the SQL interface.
The final version uses SQL row accessors.

| Query | r243 ms | r246 ms | PG ms | Speed | Elapsed change | CPU change | r246 P95 ms | r246 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `subtree-field` | 3.149 | 1.574 | 0.835 | 53.0% | -50.0% | -52.5% | 2.345 | 1.402–1.988 |
| `subtree-stored` | 4.312 | 2.011 | 1.000 | 49.8% | -53.4% | -56.4% | 3.075 | 1.485–2.748 |
| `subtree-wildcard` | 3.292 | 2.009 | 0.955 | 47.6% | -39.0% | -43.4% | 2.676 | 1.853–2.473 |
| `subtree-filter` | 3.825 | 3.928 | 1.131 | 28.8% | +2.7% | +3.0% | 9.213 | 2.772–4.265 |
| `subtree-nested` | 4.584 | 2.074 | 1.228 | 59.2% | -54.7% | -58.6% | 2.733 | 1.472–2.233 |

| Query | r246 ms | r248 ms | PG ms | Speed | Elapsed change | CPU change | r248 P95 ms | r248 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `subtree-field` | 1.217 | 1.257 | 0.585 | 46.5% | +3.3% | +3.4% | 1.914 | 1.017–1.794 |
| `subtree-stored` | 1.603 | 1.605 | 0.836 | 52.1% | +0.1% | +1.5% | 2.312 | 1.376–1.869 |
| `subtree-wildcard` | 1.430 | 1.381 | 0.644 | 46.6% | -3.4% | -1.7% | 2.285 | 1.204–2.006 |
| `subtree-filter` | 2.790 | 1.680 | 0.793 | 47.2% | -39.8% | -41.4% | 2.535 | 1.396–2.147 |
| `subtree-nested` | 1.365 | 1.367 | 0.812 | 59.4% | +0.1% | -2.3% | 2.000 | 1.178–1.695 |

## Independent scan controls

The raw archive includes controlDriver. Save the Python source and
call its run function with a list of three (label, PID, DSN) tuples
and the psql path from the repository root. Use the same rotations
and Linux CPU assignments. The driver compares a single integer column
with selected columns of a table containing JSONB and JSONPath. Both
have 2,048 committed rows. The prepared statements use existing SQL
facilities. No changes were made to the plan cache. These controls
are separate from the 80-query matrix. On this host, even summing a
plain integer column takes longer than the entire PG member query.

| Query | r230 ms | r248 ms | PG ms | Speed | Elapsed change | CPU change | r248 P95 ms | r248 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `one` | 0.397 | 0.399 | 0.251 | 62.9% | +0.5% | +4.8% | 5.015 | 0.321–0.568 |
| `empty` | 0.617 | 0.609 | 0.298 | 49.0% | -1.4% | +0.6% | 11.032 | 0.475–1.680 |
| `plain` | 2.396 | 2.449 | 0.610 | 24.9% | +2.2% | -1.8% | 5.977 | 2.173–2.811 |
| `plain-prepared` | 2.322 | 2.308 | 0.522 | 22.6% | -0.6% | +2.3% | 7.721 | 1.465–3.478 |
| `mixed` | 2.270 | 2.335 | 0.537 | 23.0% | +2.9% | +4.7% | 3.857 | 1.393–2.748 |
| `mixed-prepared` | 2.413 | 2.414 | 0.497 | 20.6% | +0.0% | +2.7% | 3.154 | 2.205–2.634 |
| `member` | 5.219 | 3.151 | 1.117 | 35.5% | -39.6% | -43.5% | 8.707 | 2.681–3.525 |
| `member-prepared` | 6.064 | 3.466 | 1.144 | 33.0% | -42.8% | -43.9% | 9.068 | 2.729–4.089 |
| `stored` | 7.996 | 4.481 | 2.147 | 47.9% | -44.0% | -45.2% | 14.579 | 3.912–11.025 |
| `stored-prepared` | 7.958 | 4.442 | 2.017 | 45.4% | -44.2% | -45.8% | 14.941 | 3.873–8.631 |

## Sustained scans

For longr240 use `--workloads scan --rounds 5` with r230, r240 and PG.
The 16,384-row scan separates the per-row cost from short query setup.
The five-query wideRead trials used three rounds. See the labels in
each trial for the two compared builds. The overflowr239 group used
`isolated` and fieldsr239 used `committed storage`, both with six rounds.

| Query | r230 ms | r240 ms | PG ms | Speed | Elapsed change | CPU change | r240 P95 ms | r240 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `scan-many_id` | 9.472 | 9.801 | 1.452 | 14.8% | +3.5% | +1.9% | 16.789 | 8.739–12.777 |
| `scan-many_member` | 24.866 | 12.128 | 4.408 | 36.3% | -51.2% | -51.4% | 15.755 | 10.785–14.628 |
| `scan-many_stored` | 36.722 | 16.903 | 9.073 | 53.7% | -54.0% | -52.3% | 34.536 | 14.931–20.192 |
| `scan-many_constant` | 32.085 | 12.273 | 7.203 | 58.7% | -61.7% | -61.5% | 35.712 | 11.319–32.684 |
| `scan-many_table` | 63.401 | 11.789 | 14.786 | 125.4% | -81.4% | -81.8% | 22.550 | 11.093–20.969 |

The integer control took 9.801 ms compared with 1.452 ms on PG.
On a separate checked 2,048-row r243 profile, sampling the client
thread at 499 Hz for three seconds found 9.84% self time in
ReadSelection::collect for sum(id) and 7.00% for the member sum.
Block decompression and projection were also visible. These costs
persist with no JSON expression. On the eight 1 MiB document test
the r238 and r239 profiles of the stored path sum showed 43.67%
and 22.32% self time in memset. These are diagnostic samples.

## Encoding

Use `--workloads construction encoding --rounds 6` with r240, r243 and PG.
The four constructor controls overlap the complete scan matrix. The
four encoding queries read 1,024 stored text rows each. They cast
the entire array and sum its row-dependent first item.

| Query | r240 ms | r243 ms | PG ms | Speed | Elapsed change | CPU change | r243 P95 ms | r243 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `construction-integer` | 2.291 | 2.310 | 0.535 | 23.2% | +0.8% | +1.7% | 3.534 | 1.497–2.752 |
| `construction-object` | 9.836 | 9.069 | 2.554 | 28.2% | -7.8% | -7.6% | 17.906 | 5.319–14.725 |
| `construction-duplicate` | 14.112 | 13.609 | 6.248 | 45.9% | -3.6% | -3.2% | 16.666 | 8.413–14.373 |
| `construction-array` | 10.138 | 9.897 | 2.738 | 27.7% | -2.4% | +0.7% | 18.587 | 6.421–14.586 |
| `encoding-small` | 6.213 | 5.701 | 1.862 | 32.7% | -8.2% | -6.0% | 13.910 | 3.298–9.482 |
| `encoding-duplicate` | 7.265 | 6.945 | 3.221 | 46.4% | -4.4% | -3.8% | 12.361 | 3.972–8.966 |
| `encoding-wide` | 35.898 | 26.824 | 42.416 | 158.1% | -25.3% | -25.9% | 37.511 | 20.918–36.260 |
| `encoding-deep` | 15.234 | 13.399 | 11.946 | 89.2% | -12.0% | -12.9% | 24.351 | 10.652–20.375 |

The independent allocator probe in the raw file counts allocation
and reallocation calls over ten alternating repetitions after checking
binary equality. Apply each trial patch to its indicated base or use
the committed builder before running the corresponding source. Set L
and J to scratch and output directories. The r240 to r243 counts for
short, duplicate, wide and deep inputs were 10 to 7, 11 to 8, 28 to 27
and 23 to 22. Timings include counter overhead. The r241 trial inlined
additional vectors and increased median deep encoding elapsed time.
The r242 trial was an allocator experiment only.

## Verification

The r240, r243, r244, r246 and r248 Release CI schedules passed 115 tests
including the nine JSON suites. A previous r236 run lost its server
after 35 tests with UnregisteredTablet(70377334112257) in a storage
maintenance worker. The remaining connections failed. A fresh r236
run passed. Repeating database creation and removal on r230 and
replaying database.sql on r230 and r238 did not reproduce the failure.
The cause remains open.

The r248 Rust selections passed 35 tests. Clippy finished with warnings.
The architecture check initially reported an exposed JSON node type
and a build that overlapped an API change. After replacing the exposed
type with row accessors, all 52 public APIs passed on a stable tree.
Deleting negative zero normalization, omitting the result budget and
treating a mixed-type filter as exhausted each failed a focused test.
The 4 KiB function budget test checks memory exhaustion and cancellation.
The SQL work_mem test checks output only. It did not cause exhaustion.

PG19 comparison included 240 cast result and SQLSTATE lines, 59 root
outputs, two all-null batch results, 735 path cases, 346 constructor
cases, 390 nested cast and 240 filter results with savepoint recovery,
600 predicate checks and 5,214 generated statements with seeds 190731,
194820 and 190212. The 170, 106, 21 and 586 case pgtest selections passed.
Local Linux downstream results matched the existing baseline, including
pg024_transactions_trigger_statement_snapshot failing (30 of 31 passed).
Keep the JSON assertions unchanged. External seekdb_test CI is pending.
