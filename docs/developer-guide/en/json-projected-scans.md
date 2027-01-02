# Projected JSON scans and encoding

On r250, 14 of the 80 queries reached 80% of PostgreSQL 19 speed.
All 14 ran at parity or faster. Two were between 60% and 80%.
The other 64 remain below 60%. The threshold applies to each query.
The 2,048-row committed JSON_TABLE aggregate reached 78.4% here,
after 79.5% on r243, 78.1% on r246 and 83.0% on r248. It has not
consistently met the threshold. The 16,384-row scan below used a
separate fixture.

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
* ede3260f59 (r250) resolves the permanent system namespace from its
  bootstrap identity. Schema access checks still run.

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
  --server r250 "$NEW_PID" "$NEW_DSN" \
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

The raw groups allr236, allr238, allr240, allr243, allr246, allr248
and allr250 each use r230 as the control. Respectively 12, 13, 14, 14,
14, 15 and 14 queries met the threshold. On r250, 8 medians were
slower than r230 and 5 had higher CPU medians.

| Query | r230 ms | r250 ms | PG ms | Speed | Elapsed change | CPU change | r250 P95 ms | r250 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `selection-wildcard` | 1.140 | 1.091 | 2.319 | 212.6% | -4.3% | -1.4% | 2.110 | 0.970–1.409 |
| `selection-stored` | 2.521 | 2.445 | 3.117 | 127.4% | -3.0% | -3.5% | 4.043 | 2.075–3.432 |
| `selection-dense` | 2.282 | 2.042 | 4.171 | 204.2% | -10.5% | -10.8% | 3.990 | 1.644–2.639 |
| `selection-rare` | 1.809 | 1.673 | 2.180 | 130.3% | -7.5% | -12.5% | 5.097 | 1.313–2.187 |
| `selection-empty` | 1.409 | 1.393 | 2.122 | 152.4% | -1.1% | -6.0% | 2.151 | 1.116–2.059 |
| `subtree-field` | 2.526 | 1.555 | 0.721 | 46.3% | -38.4% | -44.0% | 2.129 | 1.254–1.844 |
| `subtree-stored` | 3.477 | 1.841 | 0.919 | 49.9% | -47.1% | -51.2% | 2.820 | 1.399–2.237 |
| `subtree-wildcard` | 2.449 | 1.651 | 0.748 | 45.3% | -32.6% | -37.2% | 2.941 | 1.295–1.950 |
| `subtree-filter` | 2.573 | 1.820 | 0.852 | 46.8% | -29.3% | -35.4% | 2.700 | 1.508–2.157 |
| `subtree-nested` | 3.982 | 1.803 | 1.029 | 57.1% | -54.7% | -56.6% | 3.042 | 1.413–2.278 |
| `construction-integer` | 1.911 | 1.792 | 0.503 | 28.1% | -6.3% | -4.2% | 3.910 | 1.423–2.285 |
| `construction-object` | 7.093 | 6.672 | 1.924 | 28.8% | -5.9% | -7.1% | 10.415 | 5.816–8.764 |
| `construction-duplicate` | 10.788 | 10.579 | 4.412 | 41.7% | -1.9% | +1.0% | 16.373 | 9.493–14.850 |
| `construction-array` | 7.263 | 6.708 | 2.051 | 30.6% | -7.6% | -7.4% | 12.791 | 6.295–11.424 |
| `ordering-cmp` | 2.642 | 2.361 | 1.224 | 51.8% | -10.6% | -10.7% | 3.743 | 1.862–3.237 |
| `ordering-equal` | 2.446 | 2.369 | 1.143 | 48.3% | -3.2% | -4.4% | 3.118 | 2.003–2.766 |
| `ordering-less` | 2.651 | 2.422 | 1.171 | 48.3% | -8.6% | -4.2% | 3.275 | 2.205–2.553 |
| `ordering-sort` | 3.677 | 3.532 | 3.709 | 105.0% | -4.0% | -5.1% | 4.711 | 3.055–4.403 |
| `ordering-group` | 3.425 | 3.464 | 1.830 | 52.8% | +1.1% | -1.2% | 4.727 | 3.008–4.014 |
| `committed-small_id` | 0.605 | 0.615 | 0.296 | 48.1% | +1.8% | -4.1% | 1.216 | 0.438–0.725 |
| `committed-small_member` | 0.784 | 0.755 | 0.322 | 42.6% | -3.7% | -3.6% | 1.491 | 0.698–0.840 |
| `committed-small_stored` | 0.743 | 0.703 | 0.318 | 45.2% | -5.5% | -7.3% | 1.025 | 0.567–0.813 |
| `committed-small_constant` | 0.695 | 0.664 | 0.311 | 46.8% | -4.5% | -4.5% | 1.100 | 0.574–0.887 |
| `committed-small_table` | 0.720 | 0.675 | 0.367 | 54.3% | -6.2% | -9.2% | 1.478 | 0.564–0.803 |
| `committed-large_id` | 0.518 | 0.523 | 0.253 | 48.3% | +1.0% | +0.1% | 0.714 | 0.465–0.588 |
| `committed-large_member` | 2.799 | 1.724 | 2.204 | 127.9% | -38.4% | -45.9% | 2.511 | 1.401–1.996 |
| `committed-large_stored` | 2.517 | 1.627 | 2.297 | 141.2% | -35.3% | -41.0% | 3.284 | 1.394–1.854 |
| `committed-large_constant` | 2.867 | 1.818 | 2.382 | 131.0% | -36.6% | -39.2% | 4.147 | 1.466–2.340 |
| `committed-large_table` | 2.196 | 1.775 | 2.787 | 157.0% | -19.2% | -24.3% | 3.896 | 1.503–2.142 |
| `committed-unused_id` | 0.611 | 0.597 | 0.280 | 46.9% | -2.3% | -2.3% | 0.938 | 0.452–0.764 |
| `committed-unused_member` | 0.819 | 0.832 | 0.327 | 39.3% | +1.5% | -2.9% | 5.575 | 0.710–1.021 |
| `committed-unused_stored` | 0.785 | 0.726 | 0.318 | 43.8% | -7.5% | -6.8% | 1.085 | 0.629–0.826 |
| `committed-unused_constant` | 0.787 | 0.744 | 0.316 | 42.5% | -5.6% | -10.2% | 3.794 | 0.587–1.103 |
| `committed-unused_table` | 0.758 | 0.726 | 0.371 | 51.1% | -4.2% | -5.9% | 1.300 | 0.591–0.905 |
| `committed-many_id` | 2.628 | 2.667 | 0.578 | 21.7% | +1.5% | -0.9% | 3.831 | 2.159–3.517 |
| `committed-many_member` | 5.151 | 3.240 | 1.064 | 32.8% | -37.1% | -39.3% | 4.470 | 2.737–3.748 |
| `committed-many_stored` | 6.061 | 3.769 | 1.566 | 41.6% | -37.8% | -40.2% | 5.032 | 3.340–4.498 |
| `committed-many_constant` | 5.775 | 3.148 | 1.367 | 43.4% | -45.5% | -48.9% | 6.724 | 2.623–4.723 |
| `committed-many_table` | 10.236 | 3.413 | 2.677 | 78.4% | -66.7% | -68.5% | 5.929 | 2.970–4.573 |
| `storage-small_id` | 1.929 | 1.514 | 0.396 | 26.1% | -21.5% | -13.7% | 6.301 | 1.385–3.220 |
| `storage-small_member` | 2.895 | 2.146 | 0.498 | 23.2% | -25.9% | -17.9% | 14.436 | 1.865–5.922 |
| `storage-small_stored` | 2.422 | 2.062 | 0.520 | 25.2% | -14.9% | -19.2% | 6.508 | 1.593–2.679 |
| `storage-small_constant` | 2.412 | 2.264 | 0.473 | 20.9% | -6.1% | -15.6% | 4.340 | 1.738–2.707 |
| `storage-small_table` | 2.368 | 1.924 | 0.548 | 28.5% | -18.7% | -20.1% | 12.379 | 1.643–4.135 |
| `storage-large_id` | 2.250 | 1.769 | 0.485 | 27.4% | -21.4% | -18.8% | 4.122 | 1.431–2.391 |
| `storage-large_member` | 2.725 | 2.339 | 2.526 | 108.0% | -14.2% | -21.3% | 6.324 | 1.841–4.268 |
| `storage-large_stored` | 2.578 | 2.254 | 2.556 | 113.4% | -12.6% | -14.5% | 6.850 | 1.759–3.426 |
| `storage-large_constant` | 2.695 | 2.131 | 2.506 | 117.6% | -20.9% | -18.6% | 4.140 | 1.703–2.723 |
| `storage-large_table` | 2.337 | 2.338 | 3.078 | 131.6% | +0.0% | -16.7% | 5.569 | 1.591–3.046 |
| `storage-unused_id` | 1.867 | 1.631 | 0.386 | 23.7% | -12.6% | -11.0% | 4.709 | 1.370–1.957 |
| `storage-unused_member` | 2.385 | 1.972 | 0.415 | 21.0% | -17.3% | -18.0% | 4.198 | 1.576–2.696 |
| `storage-unused_stored` | 2.542 | 2.018 | 0.435 | 21.6% | -20.6% | -20.4% | 6.749 | 1.378–3.451 |
| `storage-unused_constant` | 2.270 | 1.987 | 0.417 | 21.0% | -12.5% | -18.5% | 4.361 | 1.475–2.405 |
| `storage-unused_table` | 2.186 | 1.792 | 0.524 | 29.3% | -18.0% | -18.3% | 4.567 | 1.329–2.482 |
| `storage-many_id` | 4.609 | 4.386 | 0.744 | 17.0% | -4.8% | -3.7% | 13.171 | 3.664–6.922 |
| `storage-many_member` | 8.400 | 4.782 | 1.183 | 24.7% | -43.1% | -41.6% | 12.383 | 4.126–6.021 |
| `storage-many_stored` | 9.183 | 5.721 | 1.838 | 32.1% | -37.7% | -43.4% | 10.436 | 4.773–7.896 |
| `storage-many_constant` | 9.316 | 4.836 | 1.801 | 37.2% | -48.1% | -52.1% | 23.551 | 4.493–19.745 |
| `storage-many_table` | 14.173 | 4.939 | 3.157 | 63.9% | -65.1% | -72.6% | 14.420 | 4.018–6.075 |
| `sparse-0_member` | 4.218 | 2.585 | 0.997 | 38.6% | -38.7% | -40.9% | 4.586 | 1.976–2.861 |
| `sparse-0_stored` | 5.902 | 3.019 | 1.507 | 49.9% | -48.9% | -50.3% | 4.520 | 2.630–3.449 |
| `sparse-64_member` | 4.917 | 3.120 | 1.267 | 40.6% | -36.5% | -38.9% | 4.049 | 2.692–3.672 |
| `sparse-64_stored` | 5.841 | 3.811 | 1.900 | 49.9% | -34.8% | -38.1% | 4.976 | 3.149–4.246 |
| `sparse-256_member` | 5.540 | 3.812 | 2.117 | 55.5% | -31.2% | -34.3% | 6.247 | 3.172–4.717 |
| `sparse-256_stored` | 7.352 | 4.748 | 2.775 | 58.5% | -35.4% | -37.1% | 6.991 | 4.288–5.470 |
| `sparse_tx-0_member` | 5.405 | 3.368 | 1.088 | 32.3% | -37.7% | -38.4% | 5.118 | 2.689–3.963 |
| `sparse_tx-0_stored` | 6.633 | 3.540 | 1.592 | 45.0% | -46.6% | -47.1% | 5.138 | 3.068–4.150 |
| `sparse_tx-64_member` | 6.710 | 4.858 | 1.338 | 27.5% | -27.6% | -30.7% | 8.108 | 4.114–5.726 |
| `sparse_tx-64_stored` | 8.350 | 5.825 | 2.034 | 34.9% | -30.2% | -31.3% | 7.600 | 4.819–6.718 |
| `sparse_tx-256_member` | 10.811 | 8.785 | 2.243 | 25.5% | -18.7% | -20.3% | 12.556 | 7.208–11.254 |
| `sparse_tx-256_stored` | 11.323 | 9.995 | 2.754 | 27.6% | -11.7% | -13.6% | 14.920 | 7.887–11.761 |
| `sparse_insert-0` | 17.726 | 18.100 | 7.435 | 41.1% | +2.1% | +2.4% | 35.370 | 15.884–23.277 |
| `sparse_insert-64` | 26.262 | 24.908 | 9.652 | 38.8% | -5.2% | -2.1% | 49.391 | 21.883–28.364 |
| `sparse_insert-256` | 45.756 | 46.406 | 14.663 | 31.6% | +1.4% | +0.7% | 76.833 | 42.259–53.374 |
| `sparse_dml-0_member` | 5.184 | 4.219 | 1.057 | 25.1% | -18.6% | -21.4% | 7.038 | 2.790–5.820 |
| `sparse_dml-0_stored` | 6.925 | 4.614 | 1.854 | 40.2% | -33.4% | -36.5% | 8.202 | 3.272–6.165 |
| `sparse_dml-64_member` | 6.040 | 5.630 | 1.260 | 22.4% | -6.8% | +0.9% | 8.432 | 3.004–7.397 |
| `sparse_dml-64_stored` | 7.568 | 6.331 | 1.853 | 29.3% | -16.4% | -16.8% | 9.517 | 3.718–8.270 |
| `sparse_dml-256_member` | 5.439 | 3.861 | 2.257 | 58.4% | -29.0% | -31.0% | 29.713 | 3.542–27.297 |
| `sparse_dml-256_stored` | 6.996 | 5.003 | 2.718 | 54.3% | -28.5% | -34.7% | 27.942 | 4.325–26.602 |

## Transaction-local catalog reads

A temporary diagnostic on r248 recorded the cache exclusions for one
stored-path sum after 1,300 warm-up queries in the same DDL transaction.
Four of the eleven exclusions were for the pg_catalog name index key.
The catalog bootstrap and DDL protection rules fix its identity. Only
name-to-OID lookup changed. No extra slots or private entries are held.
Use `--workloads storage sparse_tx sparse_dml --rounds 6` with r248,
r250 and PG. In this comparison 29 of 32 elapsed medians and 31 of 32
SQL thread CPU medians fell. The stored path over 2,048 transaction-local
rows rose 4.2% in elapsed time while CPU fell 6.4%.

| Query | r248 ms | r250 ms | PG ms | Speed | Elapsed change | CPU change | r250 P95 ms | r250 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `storage-small_id` | 1.947 | 1.878 | 0.516 | 27.5% | -3.6% | -5.5% | 12.454 | 1.144–5.585 |
| `storage-small_member` | 2.129 | 2.131 | 0.451 | 21.2% | +0.1% | -12.3% | 6.561 | 1.369–2.834 |
| `storage-small_stored` | 2.354 | 1.899 | 0.461 | 24.3% | -19.3% | -22.1% | 6.789 | 1.548–2.158 |
| `storage-small_constant` | 2.229 | 1.836 | 0.421 | 22.9% | -17.7% | -11.4% | 3.887 | 1.485–2.046 |
| `storage-small_table` | 1.791 | 1.772 | 0.479 | 27.0% | -1.1% | -6.6% | 10.062 | 1.587–2.158 |
| `storage-large_id` | 1.484 | 1.384 | 0.309 | 22.4% | -6.8% | -1.5% | 2.490 | 1.320–1.543 |
| `storage-large_member` | 2.503 | 2.096 | 2.327 | 111.0% | -16.2% | -11.6% | 9.195 | 1.854–4.355 |
| `storage-large_stored` | 2.216 | 2.082 | 2.409 | 115.7% | -6.1% | -4.1% | 5.198 | 1.895–3.832 |
| `storage-large_constant` | 2.328 | 2.063 | 2.357 | 114.2% | -11.4% | -6.1% | 5.514 | 1.940–2.316 |
| `storage-large_table` | 2.257 | 1.996 | 2.965 | 148.6% | -11.6% | -10.7% | 2.867 | 1.753–2.348 |
| `storage-unused_id` | 1.588 | 1.349 | 0.321 | 23.8% | -15.0% | -12.1% | 2.656 | 1.224–1.532 |
| `storage-unused_member` | 2.149 | 1.965 | 0.379 | 19.3% | -8.6% | -6.8% | 3.860 | 1.427–2.237 |
| `storage-unused_stored` | 1.983 | 1.690 | 0.430 | 25.4% | -14.8% | -12.4% | 4.148 | 1.543–2.292 |
| `storage-unused_constant` | 2.063 | 1.852 | 0.405 | 21.9% | -10.2% | -9.1% | 3.151 | 1.663–2.041 |
| `storage-unused_table` | 1.771 | 1.651 | 0.437 | 26.5% | -6.8% | -6.4% | 2.406 | 1.382–1.785 |
| `storage-many_id` | 3.619 | 3.251 | 0.612 | 18.8% | -10.2% | -7.0% | 5.560 | 2.920–4.311 |
| `storage-many_member` | 4.693 | 4.414 | 1.110 | 25.2% | -6.0% | -12.0% | 8.564 | 3.868–7.397 |
| `storage-many_stored` | 5.139 | 5.355 | 1.687 | 31.5% | +4.2% | -6.4% | 9.534 | 4.293–6.073 |
| `storage-many_constant` | 4.920 | 4.666 | 1.599 | 34.3% | -5.2% | -11.0% | 8.877 | 4.034–5.907 |
| `storage-many_table` | 4.591 | 4.223 | 2.853 | 67.6% | -8.0% | -9.2% | 12.549 | 3.557–5.381 |
| `sparse_tx-0_member` | 2.753 | 2.654 | 0.975 | 36.8% | -3.6% | -1.0% | 4.626 | 2.207–3.593 |
| `sparse_tx-0_stored` | 3.280 | 3.446 | 1.385 | 40.2% | +5.1% | +7.2% | 5.622 | 2.914–5.090 |
| `sparse_tx-64_member` | 3.383 | 3.368 | 1.224 | 36.3% | -0.5% | -1.8% | 5.831 | 2.874–4.771 |
| `sparse_tx-64_stored` | 4.621 | 4.051 | 1.717 | 42.4% | -12.3% | -10.9% | 7.636 | 3.490–6.302 |
| `sparse_tx-256_member` | 5.173 | 5.105 | 2.423 | 47.5% | -1.3% | -3.5% | 6.769 | 4.208–6.072 |
| `sparse_tx-256_stored` | 5.706 | 5.259 | 2.811 | 53.4% | -7.8% | -8.4% | 7.679 | 4.964–7.320 |
| `sparse_dml-0_member` | 2.716 | 2.511 | 1.075 | 42.8% | -7.6% | -7.4% | 3.867 | 1.779–3.238 |
| `sparse_dml-0_stored` | 3.431 | 3.115 | 1.467 | 47.1% | -9.2% | -8.3% | 5.996 | 2.419–3.897 |
| `sparse_dml-64_member` | 2.951 | 2.906 | 1.253 | 43.1% | -1.5% | -1.1% | 4.825 | 2.488–3.580 |
| `sparse_dml-64_stored` | 4.095 | 3.623 | 1.816 | 50.1% | -11.5% | -9.6% | 5.088 | 3.138–4.629 |
| `sparse_dml-256_member` | 4.131 | 3.890 | 2.142 | 55.1% | -5.8% | -3.8% | 5.364 | 2.925–4.764 |
| `sparse_dml-256_stored` | 4.841 | 4.757 | 2.769 | 58.2% | -1.7% | -4.4% | 7.455 | 3.701–5.858 |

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

The r240, r243, r244, r246, r248 and r250 Release CI schedules passed 115 tests
including the nine JSON suites. A previous r236 run lost its server
after 35 tests with UnregisteredTablet(70377334112257) in a storage
maintenance worker. The remaining connections failed. A fresh r236
run passed. Repeating database creation and removal on r230 and
replaying database.sql on r230 and r238 did not reproduce the failure.
The cause remains open.

Sixteen schema, cache invalidation and name resolution pgtests passed on r250.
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
