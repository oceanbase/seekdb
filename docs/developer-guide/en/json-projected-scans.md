# Projected JSON scans and encoding

The full 80-query comparison on r243 reached 80% of PostgreSQL 19
on 14 queries, including 11 at parity or faster. Five more were
between 60% and 80%. The other 61, including integer scan controls,
remain below 60%. The target applies separately to each query.
In particular the 2,048-row committed JSON_TABLE aggregate reached
79.5%. The longer r240 run below used different fixtures.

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
  --server r243 "$NEW_PID" "$NEW_DSN" \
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

The raw groups allr236, allr238, allr240 and allr243 each use r230 as
the control. Respectively 12, 13, 14 and 14 queries met the threshold.
In the final set 8 queries had higher median elapsed time and 3 used
more median SQL thread CPU than r230.

| Query | r230 ms | r243 ms | PG ms | Speed | Elapsed change | CPU change | r243 P95 ms | r243 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `selection-wildcard` | 1.716 | 1.459 | 3.267 | 223.9% | -15.0% | -21.3% | 6.544 | 0.879–2.662 |
| `selection-stored` | 3.197 | 2.834 | 4.052 | 143.0% | -11.3% | -10.1% | 6.191 | 2.377–3.578 |
| `selection-dense` | 2.516 | 2.440 | 5.008 | 205.2% | -3.0% | -5.1% | 4.937 | 1.970–2.888 |
| `selection-rare` | 2.014 | 1.915 | 2.754 | 143.8% | -4.9% | -9.0% | 4.109 | 1.619–2.559 |
| `selection-empty` | 1.627 | 1.604 | 2.486 | 155.0% | -1.4% | -5.2% | 2.661 | 1.232–1.992 |
| `subtree-field` | 3.405 | 3.164 | 0.929 | 29.3% | -7.1% | -7.8% | 5.100 | 2.221–3.842 |
| `subtree-stored` | 4.602 | 4.203 | 1.140 | 27.1% | -8.7% | -6.3% | 12.387 | 3.065–5.236 |
| `subtree-wildcard` | 3.417 | 3.181 | 0.995 | 31.3% | -6.9% | -6.2% | 12.771 | 2.349–4.419 |
| `subtree-filter` | 4.048 | 3.745 | 1.247 | 33.3% | -7.5% | -5.1% | 15.445 | 2.671–4.919 |
| `subtree-nested` | 4.778 | 4.458 | 1.334 | 29.9% | -6.7% | -6.9% | 7.638 | 3.507–5.704 |
| `construction-integer` | 2.268 | 2.207 | 0.567 | 25.7% | -2.7% | -6.2% | 3.796 | 1.486–2.857 |
| `construction-object` | 9.286 | 8.312 | 2.580 | 31.0% | -10.5% | -10.2% | 12.457 | 5.459–9.471 |
| `construction-duplicate` | 14.380 | 13.381 | 6.720 | 50.2% | -6.9% | -6.8% | 18.548 | 9.111–14.565 |
| `construction-array` | 10.686 | 10.167 | 3.122 | 30.7% | -4.9% | -7.7% | 18.725 | 7.745–12.407 |
| `ordering-cmp` | 3.747 | 3.415 | 1.771 | 51.8% | -8.9% | -5.2% | 12.895 | 2.622–5.084 |
| `ordering-equal` | 3.546 | 3.366 | 1.661 | 49.4% | -5.1% | -8.9% | 12.914 | 2.260–4.255 |
| `ordering-less` | 3.371 | 3.141 | 1.556 | 49.6% | -6.8% | -7.7% | 5.921 | 2.357–4.362 |
| `ordering-sort` | 4.738 | 4.610 | 5.313 | 115.3% | -2.7% | -4.8% | 5.760 | 3.126–5.484 |
| `ordering-group` | 4.741 | 4.435 | 2.443 | 55.1% | -6.5% | -3.9% | 8.381 | 3.469–5.534 |
| `committed-small_id` | 0.858 | 0.798 | 0.345 | 43.2% | -7.1% | -6.5% | 6.126 | 0.506–2.030 |
| `committed-small_member` | 0.997 | 0.958 | 0.378 | 39.4% | -3.8% | -0.6% | 3.470 | 0.671–2.115 |
| `committed-small_stored` | 0.864 | 0.841 | 0.374 | 44.5% | -2.8% | +0.4% | 2.193 | 0.619–1.612 |
| `committed-small_constant` | 0.889 | 0.848 | 0.369 | 43.5% | -4.6% | -1.1% | 3.137 | 0.761–1.390 |
| `committed-small_table` | 0.849 | 0.774 | 0.412 | 53.3% | -8.9% | -6.5% | 1.605 | 0.608–0.892 |
| `committed-large_id` | 0.591 | 0.641 | 0.303 | 47.3% | +8.4% | +6.5% | 1.491 | 0.525–0.933 |
| `committed-large_member` | 3.252 | 2.082 | 2.657 | 127.7% | -36.0% | -39.8% | 3.668 | 1.674–2.787 |
| `committed-large_stored` | 3.457 | 2.214 | 2.752 | 124.3% | -36.0% | -42.7% | 4.115 | 1.468–2.780 |
| `committed-large_constant` | 3.463 | 2.135 | 2.782 | 130.3% | -38.3% | -38.5% | 4.018 | 1.610–2.415 |
| `committed-large_table` | 2.313 | 1.962 | 3.252 | 165.8% | -15.2% | -16.2% | 3.295 | 1.470–2.286 |
| `committed-unused_id` | 0.653 | 0.631 | 0.323 | 51.1% | -3.3% | +1.4% | 1.251 | 0.565–0.772 |
| `committed-unused_member` | 0.907 | 0.866 | 0.339 | 39.2% | -4.6% | -3.4% | 1.814 | 0.774–1.257 |
| `committed-unused_stored` | 0.810 | 0.788 | 0.333 | 42.3% | -2.7% | -1.0% | 1.322 | 0.615–0.919 |
| `committed-unused_constant` | 0.774 | 0.762 | 0.327 | 42.9% | -1.6% | -4.0% | 1.105 | 0.659–0.905 |
| `committed-unused_table` | 0.813 | 0.790 | 0.391 | 49.5% | -2.8% | -4.5% | 1.476 | 0.666–0.969 |
| `committed-many_id` | 3.281 | 3.182 | 0.663 | 20.8% | -3.0% | -3.0% | 4.178 | 2.079–3.733 |
| `committed-many_member` | 6.718 | 3.826 | 1.225 | 32.0% | -43.0% | -43.4% | 5.591 | 2.644–5.003 |
| `committed-many_stored` | 8.937 | 5.424 | 2.092 | 38.6% | -39.3% | -41.8% | 11.233 | 3.283–7.599 |
| `committed-many_constant` | 8.435 | 4.517 | 2.066 | 45.7% | -46.4% | -50.5% | 13.107 | 2.607–6.019 |
| `committed-many_table` | 14.053 | 4.400 | 3.496 | 79.5% | -68.7% | -70.3% | 7.318 | 2.642–5.620 |
| `storage-small_id` | 2.724 | 2.972 | 0.625 | 21.0% | +9.1% | -0.6% | 15.085 | 1.854–5.237 |
| `storage-small_member` | 3.585 | 3.662 | 0.553 | 15.1% | +2.1% | -4.0% | 14.629 | 2.420–7.994 |
| `storage-small_stored` | 3.346 | 3.056 | 0.614 | 20.1% | -8.7% | -7.0% | 13.926 | 2.319–8.767 |
| `storage-small_constant` | 3.744 | 2.975 | 0.636 | 21.4% | -20.5% | -16.6% | 10.738 | 2.017–3.917 |
| `storage-small_table` | 3.335 | 3.416 | 0.803 | 23.5% | +2.4% | -8.5% | 45.143 | 1.939–9.124 |
| `storage-large_id` | 2.507 | 2.620 | 0.612 | 23.4% | +4.5% | -13.3% | 17.968 | 1.842–10.380 |
| `storage-large_member` | 3.908 | 3.134 | 2.896 | 92.4% | -19.8% | -25.0% | 19.487 | 2.157–8.374 |
| `storage-large_stored` | 3.643 | 3.236 | 2.993 | 92.5% | -11.2% | -18.6% | 19.596 | 2.267–6.965 |
| `storage-large_constant` | 3.588 | 3.166 | 3.020 | 95.4% | -11.8% | -10.8% | 14.016 | 2.420–7.728 |
| `storage-large_table` | 3.342 | 3.156 | 3.538 | 112.1% | -5.6% | -22.8% | 20.728 | 2.121–6.648 |
| `storage-unused_id` | 2.627 | 2.509 | 0.519 | 20.7% | -4.5% | -15.1% | 23.722 | 1.401–9.205 |
| `storage-unused_member` | 4.320 | 4.416 | 0.676 | 15.3% | +2.2% | -19.2% | 29.522 | 1.868–12.043 |
| `storage-unused_stored` | 4.273 | 4.692 | 0.999 | 21.3% | +9.8% | -19.5% | 43.289 | 2.835–13.304 |
| `storage-unused_constant` | 4.314 | 3.623 | 0.796 | 22.0% | -16.0% | -17.4% | 14.803 | 2.025–8.781 |
| `storage-unused_table` | 3.140 | 2.788 | 0.674 | 24.2% | -11.2% | -18.8% | 26.539 | 1.729–7.910 |
| `storage-many_id` | 5.425 | 5.341 | 0.882 | 16.5% | -1.5% | -6.5% | 34.598 | 3.917–11.726 |
| `storage-many_member` | 9.551 | 6.273 | 1.422 | 22.7% | -34.3% | -43.3% | 38.315 | 4.463–14.381 |
| `storage-many_stored` | 11.986 | 6.798 | 2.154 | 31.7% | -43.3% | -45.5% | 75.266 | 5.240–22.611 |
| `storage-many_constant` | 16.463 | 8.910 | 2.460 | 27.6% | -45.9% | -52.5% | 69.815 | 5.001–26.550 |
| `storage-many_table` | 20.158 | 8.004 | 3.895 | 48.7% | -60.3% | -72.0% | 31.915 | 5.040–12.216 |
| `sparse-0_member` | 6.044 | 3.274 | 1.246 | 38.1% | -45.8% | -52.1% | 12.667 | 1.877–6.946 |
| `sparse-0_stored` | 7.720 | 4.290 | 2.035 | 47.4% | -44.4% | -52.5% | 15.084 | 2.518–5.459 |
| `sparse-64_member` | 6.707 | 3.622 | 1.701 | 47.0% | -46.0% | -48.6% | 10.344 | 2.271–5.228 |
| `sparse-64_stored` | 8.075 | 4.263 | 2.500 | 58.6% | -47.2% | -48.3% | 10.478 | 2.982–5.395 |
| `sparse-256_member` | 7.833 | 4.385 | 3.139 | 71.6% | -44.0% | -43.7% | 15.049 | 3.438–12.605 |
| `sparse-256_stored` | 9.101 | 5.161 | 3.816 | 73.9% | -43.3% | -43.7% | 7.426 | 4.215–6.407 |
| `sparse_tx-0_member` | 6.808 | 3.745 | 1.252 | 33.4% | -45.0% | -46.3% | 5.348 | 2.494–4.843 |
| `sparse_tx-0_stored` | 8.141 | 4.268 | 1.997 | 46.8% | -47.6% | -49.8% | 10.635 | 2.989–5.978 |
| `sparse_tx-64_member` | 9.943 | 5.769 | 1.808 | 31.3% | -42.0% | -40.4% | 12.628 | 3.567–8.858 |
| `sparse_tx-64_stored` | 11.239 | 6.296 | 2.639 | 41.9% | -44.0% | -43.3% | 12.661 | 4.415–8.302 |
| `sparse_tx-256_member` | 14.035 | 10.217 | 3.058 | 29.9% | -27.2% | -28.0% | 19.580 | 7.243–11.489 |
| `sparse_tx-256_stored` | 15.129 | 10.906 | 3.878 | 35.6% | -27.9% | -29.7% | 19.965 | 7.727–16.442 |
| `sparse_insert-0` | 23.766 | 22.720 | 10.580 | 46.6% | -4.4% | -2.3% | 46.075 | 15.350–32.063 |
| `sparse_insert-64` | 32.252 | 31.718 | 12.204 | 38.5% | -1.7% | -2.1% | 50.605 | 24.002–39.319 |
| `sparse_insert-256` | 58.075 | 65.483 | 18.858 | 28.8% | +12.8% | -1.1% | 129.535 | 39.831–85.936 |
| `sparse_dml-0_member` | 9.293 | 5.024 | 1.380 | 27.5% | -45.9% | -65.2% | 15.812 | 2.145–9.968 |
| `sparse_dml-0_stored` | 10.480 | 4.772 | 2.280 | 47.8% | -54.5% | -62.6% | 11.576 | 2.675–10.279 |
| `sparse_dml-64_member` | 10.756 | 3.951 | 1.838 | 46.5% | -63.3% | -66.6% | 18.220 | 2.433–14.875 |
| `sparse_dml-64_stored` | 11.992 | 5.050 | 2.433 | 48.2% | -57.9% | -64.3% | 20.378 | 2.996–11.282 |
| `sparse_dml-256_member` | 7.469 | 4.340 | 2.990 | 68.9% | -41.9% | -42.8% | 12.879 | 3.311–6.275 |
| `sparse_dml-256_stored` | 9.860 | 5.889 | 4.118 | 69.9% | -40.3% | -42.2% | 14.827 | 3.936–8.132 |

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

The r240 and r243 Release CI schedules passed 115 tests including the nine JSON
suites. A previous r236 run lost its server after 35 tests with
UnregisteredTablet(70377334112257) in a storage maintenance worker.
The remaining connections failed. A fresh r236 run and the r238 and
r240 runs passed. Repeating database creation and removal on r230
and replaying database.sql on r230 and r238 did not reproduce it.
The cause remains open.

On r243, 18 Rust JSON tests and JSON Clippy passed. Removing negative
zero normalization failed the numeric expansion test. Comparison with
PG19 included 240 cast result and SQLSTATE lines, 59 root outputs,
two all-null batch results, 735 path cases, 346 constructor cases,
600 predicate checks and 5,214 generated statements with seeds 190731,
194820 and 190212. The 170, 106, 21 and 586 case pgtest selections passed.
The local Linux downstream selection still has the existing
pg024_transactions_trigger_statement_snapshot failure (30 of 31 passed).
Keep the JSON assertions unchanged. External seekdb_test CI is pending.
