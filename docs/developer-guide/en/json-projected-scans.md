# Projected JSON scans and encoding

On r260, 15 of the 80 queries reached 80% of PostgreSQL 19 speed.
Of these, 14 ran at parity or faster. Another 3 were between 60% and 80%.
The remaining 62 fell below 60%. The threshold applies to each query.
The 2,048-row committed JSON_TABLE aggregate reached 83.5%
after 78.4% on r250, 85.7% on r255, 80.1% on r256 and 92.0% on r259.
The corresponding transaction-local query reached 63.7% on r260.
The 16,384-row scan below used a separate fixture.
Independent IN and writeback diagnostics are reported separately.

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
* da9287633f (r255) lends the document and optional path to the scan
  visitor. A declined projection retries the same row on the ordinary
  decoder. The caller can keep only the resulting SQL values.
* 64991dbeb9 (r256) shares this path with nested first-item calls.
  Distinct inner and outer path columns require the decoded row.

The later changes to pending images, projected fields and scratch
space are described in the writeback experiments below.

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
  --server r260 "$NEW_PID" "$NEW_DSN" \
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

All full runs compare with r230. The number of queries reaching 80%
was 12 on r236, 13 on r238, 14 each on r240, r243 and r246, 15 on
r248, 14 on r250, 15 each on r255, r256 and r259, and 15 on r260.
On r260, the counts of higher medians relative to r230 were
9 for elapsed time and 6 for CPU.

| Query | r230 ms | r260 ms | PG ms | Speed | Elapsed change | CPU change | r260 P95 ms | r260 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `selection-wildcard` | 1.054 | 1.061 | 2.219 | 209.2% | +0.7% | -10.5% | 2.651 | 0.884–1.443 |
| `selection-stored` | 2.336 | 2.285 | 2.749 | 120.3% | -2.2% | -5.1% | 3.272 | 2.027–2.412 |
| `selection-dense` | 2.103 | 1.976 | 3.784 | 191.5% | -6.0% | -9.1% | 2.763 | 1.836–2.097 |
| `selection-rare` | 1.765 | 1.585 | 2.047 | 129.1% | -10.2% | -10.8% | 2.477 | 1.452–1.868 |
| `selection-empty` | 1.512 | 1.378 | 1.899 | 137.8% | -8.9% | -5.5% | 2.695 | 1.184–1.953 |
| `subtree-field` | 2.430 | 1.461 | 0.688 | 47.1% | -39.9% | -44.6% | 2.528 | 1.138–1.649 |
| `subtree-stored` | 3.673 | 1.882 | 0.882 | 46.9% | -48.8% | -53.1% | 2.938 | 1.435–2.075 |
| `subtree-wildcard` | 2.802 | 1.786 | 0.807 | 45.2% | -36.2% | -42.1% | 3.597 | 1.368–2.141 |
| `subtree-filter` | 3.347 | 2.074 | 0.989 | 47.7% | -38.0% | -42.2% | 2.928 | 1.506–2.245 |
| `subtree-nested` | 4.010 | 1.925 | 1.119 | 58.1% | -52.0% | -55.5% | 5.096 | 1.349–2.338 |
| `construction-integer` | 2.014 | 2.025 | 0.556 | 27.5% | +0.6% | +2.5% | 3.359 | 1.743–2.786 |
| `construction-object` | 7.590 | 6.890 | 2.049 | 29.7% | -9.2% | -9.1% | 9.805 | 6.011–9.331 |
| `construction-duplicate` | 11.658 | 10.600 | 5.116 | 48.3% | -9.1% | -8.5% | 18.723 | 8.693–16.383 |
| `construction-array` | 8.098 | 7.664 | 2.527 | 33.0% | -5.3% | -7.8% | 14.757 | 6.599–12.817 |
| `ordering-cmp` | 2.993 | 3.008 | 1.492 | 49.6% | +0.5% | -1.7% | 5.404 | 2.133–4.285 |
| `ordering-equal` | 2.932 | 3.073 | 1.357 | 44.2% | +4.8% | +3.7% | 7.932 | 2.236–5.182 |
| `ordering-less` | 2.854 | 2.986 | 1.436 | 48.1% | +4.6% | +2.6% | 4.634 | 2.415–3.614 |
| `ordering-sort` | 4.339 | 4.208 | 4.496 | 106.8% | -3.0% | -5.4% | 5.510 | 3.278–5.194 |
| `ordering-group` | 3.709 | 3.419 | 1.799 | 52.6% | -7.8% | -7.4% | 5.136 | 2.993–4.595 |
| `committed-small_id` | 0.611 | 0.609 | 0.308 | 50.6% | -0.3% | +2.0% | 1.845 | 0.529–0.787 |
| `committed-small_member` | 0.772 | 0.738 | 0.306 | 41.5% | -4.4% | -6.9% | 1.864 | 0.662–1.081 |
| `committed-small_stored` | 0.684 | 0.681 | 0.297 | 43.6% | -0.4% | -1.6% | 1.086 | 0.563–0.729 |
| `committed-small_constant` | 0.711 | 0.677 | 0.318 | 47.0% | -4.7% | -5.8% | 1.050 | 0.600–0.758 |
| `committed-small_table` | 0.685 | 0.646 | 0.330 | 51.0% | -5.6% | -6.3% | 0.895 | 0.569–0.686 |
| `committed-large_id` | 0.516 | 0.535 | 0.241 | 45.0% | +3.7% | +0.6% | 0.771 | 0.468–0.583 |
| `committed-large_member` | 2.478 | 1.602 | 2.102 | 131.2% | -35.4% | -40.0% | 2.134 | 1.533–1.784 |
| `committed-large_stored` | 2.598 | 1.607 | 2.208 | 137.3% | -38.1% | -42.0% | 2.279 | 1.411–1.840 |
| `committed-large_constant` | 2.674 | 1.674 | 2.214 | 132.3% | -37.4% | -40.7% | 2.277 | 1.409–1.830 |
| `committed-large_table` | 1.751 | 1.415 | 2.614 | 184.7% | -19.2% | -24.8% | 1.910 | 1.211–1.544 |
| `committed-unused_id` | 0.526 | 0.509 | 0.250 | 49.1% | -3.2% | -1.0% | 0.806 | 0.463–0.569 |
| `committed-unused_member` | 0.683 | 0.692 | 0.281 | 40.7% | +1.3% | -1.2% | 1.094 | 0.630–0.771 |
| `committed-unused_stored` | 0.689 | 0.661 | 0.284 | 43.0% | -4.1% | -5.1% | 1.016 | 0.555–0.719 |
| `committed-unused_constant` | 0.657 | 0.661 | 0.269 | 40.7% | +0.7% | -3.7% | 1.247 | 0.567–0.765 |
| `committed-unused_table` | 0.692 | 0.622 | 0.334 | 53.7% | -10.1% | -9.8% | 0.862 | 0.551–0.716 |
| `committed-many_id` | 2.209 | 2.094 | 0.446 | 21.3% | -5.2% | -3.7% | 3.134 | 1.952–2.371 |
| `committed-many_member` | 4.139 | 2.705 | 0.867 | 32.0% | -34.6% | -39.1% | 4.076 | 2.327–3.268 |
| `committed-many_stored` | 5.699 | 3.277 | 1.387 | 42.3% | -42.5% | -44.4% | 4.807 | 3.002–4.113 |
| `committed-many_constant` | 5.944 | 3.076 | 1.440 | 46.8% | -48.3% | -51.8% | 5.443 | 2.699–3.710 |
| `committed-many_table` | 9.643 | 2.892 | 2.414 | 83.5% | -70.0% | -71.5% | 6.349 | 2.415–3.809 |
| `storage-small_id` | 1.713 | 1.503 | 0.372 | 24.7% | -12.2% | -7.2% | 3.209 | 1.193–1.802 |
| `storage-small_member` | 2.103 | 1.646 | 0.371 | 22.5% | -21.7% | -17.3% | 2.766 | 1.396–2.471 |
| `storage-small_stored` | 2.068 | 1.722 | 0.413 | 24.0% | -16.7% | -16.0% | 3.320 | 1.529–2.194 |
| `storage-small_constant` | 2.260 | 1.854 | 0.392 | 21.1% | -17.9% | -15.0% | 7.536 | 1.457–2.539 |
| `storage-small_table` | 2.029 | 1.677 | 0.474 | 28.3% | -17.4% | -16.1% | 4.390 | 1.466–2.598 |
| `storage-large_id` | 1.535 | 1.358 | 0.307 | 22.6% | -11.5% | -8.5% | 2.991 | 1.069–2.075 |
| `storage-large_member` | 2.428 | 1.951 | 2.286 | 117.2% | -19.6% | -18.1% | 3.208 | 1.606–2.315 |
| `storage-large_stored` | 2.467 | 2.285 | 2.363 | 103.4% | -7.4% | -18.4% | 8.824 | 1.543–4.835 |
| `storage-large_constant` | 2.273 | 1.975 | 2.298 | 116.4% | -13.1% | -22.5% | 7.969 | 1.572–3.077 |
| `storage-large_table` | 2.698 | 1.971 | 3.065 | 155.5% | -27.0% | -27.0% | 6.232 | 1.656–2.986 |
| `storage-unused_id` | 1.942 | 1.730 | 0.363 | 21.0% | -11.0% | -16.4% | 6.767 | 1.195–2.274 |
| `storage-unused_member` | 2.167 | 1.902 | 0.386 | 20.3% | -12.2% | -16.5% | 4.566 | 1.574–3.002 |
| `storage-unused_stored` | 2.533 | 1.924 | 0.425 | 22.1% | -24.0% | -22.8% | 9.390 | 1.301–2.665 |
| `storage-unused_constant` | 2.168 | 1.912 | 0.390 | 20.4% | -11.8% | -17.3% | 3.522 | 1.397–2.466 |
| `storage-unused_table` | 2.249 | 1.607 | 0.445 | 27.7% | -28.5% | -17.5% | 4.452 | 1.462–2.211 |
| `storage-many_id` | 4.070 | 3.979 | 0.724 | 18.2% | -2.2% | -6.3% | 8.276 | 3.498–4.505 |
| `storage-many_member` | 7.524 | 4.748 | 1.155 | 24.3% | -36.9% | -43.8% | 8.388 | 4.093–5.438 |
| `storage-many_stored` | 8.780 | 4.848 | 1.827 | 37.7% | -44.8% | -50.1% | 8.589 | 4.063–5.444 |
| `storage-many_constant` | 8.379 | 4.475 | 1.543 | 34.5% | -46.6% | -50.7% | 6.030 | 3.722–5.235 |
| `storage-many_table` | 13.900 | 4.514 | 2.875 | 63.7% | -67.5% | -74.1% | 13.701 | 3.646–6.381 |
| `sparse-0_member` | 3.736 | 2.121 | 0.904 | 42.6% | -43.2% | -46.3% | 2.894 | 1.820–2.525 |
| `sparse-0_stored` | 4.825 | 2.665 | 1.312 | 49.2% | -44.8% | -46.8% | 4.258 | 2.428–3.821 |
| `sparse-64_member` | 4.649 | 2.797 | 1.210 | 43.3% | -39.8% | -41.1% | 5.841 | 2.272–4.669 |
| `sparse-64_stored` | 5.802 | 3.287 | 1.718 | 52.3% | -43.4% | -44.0% | 4.794 | 2.633–4.046 |
| `sparse-256_member` | 5.465 | 3.357 | 2.068 | 61.6% | -38.6% | -38.1% | 4.991 | 3.030–4.140 |
| `sparse-256_stored` | 6.655 | 3.816 | 2.880 | 75.5% | -42.7% | -43.8% | 5.510 | 3.494–4.055 |
| `sparse_tx-0_member` | 4.652 | 2.819 | 0.975 | 34.6% | -39.4% | -41.3% | 5.738 | 2.153–5.132 |
| `sparse_tx-0_stored` | 6.022 | 3.525 | 1.564 | 44.4% | -41.5% | -42.7% | 9.790 | 2.911–6.139 |
| `sparse_tx-64_member` | 6.536 | 4.631 | 1.289 | 27.8% | -29.2% | -27.1% | 7.298 | 3.757–5.838 |
| `sparse_tx-64_stored` | 7.879 | 5.136 | 1.998 | 38.9% | -34.8% | -36.4% | 11.281 | 4.110–9.046 |
| `sparse_tx-256_member` | 10.032 | 8.983 | 2.254 | 25.1% | -10.5% | -14.1% | 12.543 | 7.308–11.732 |
| `sparse_tx-256_stored` | 11.880 | 9.720 | 3.005 | 30.9% | -18.2% | -15.9% | 12.663 | 7.192–11.160 |
| `sparse_insert-0` | 18.050 | 17.509 | 7.216 | 41.2% | -3.0% | -6.3% | 32.221 | 16.143–20.897 |
| `sparse_insert-64` | 24.782 | 24.273 | 9.108 | 37.5% | -2.1% | -2.4% | 46.138 | 22.515–26.145 |
| `sparse_insert-256` | 42.458 | 45.503 | 13.880 | 30.5% | +7.2% | +1.4% | 63.170 | 37.606–51.703 |
| `sparse_dml-0_member` | 4.063 | 3.363 | 1.023 | 30.4% | -17.2% | -16.0% | 6.523 | 1.785–5.679 |
| `sparse_dml-0_stored` | 5.196 | 3.675 | 1.454 | 39.6% | -29.3% | -27.3% | 5.506 | 2.525–4.602 |
| `sparse_dml-64_member` | 4.842 | 3.426 | 1.216 | 35.5% | -29.2% | -25.2% | 5.073 | 2.458–4.801 |
| `sparse_dml-64_stored` | 6.121 | 4.136 | 1.776 | 42.9% | -32.4% | -31.9% | 5.173 | 3.239–4.643 |
| `sparse_dml-256_member` | 5.764 | 3.826 | 2.101 | 54.9% | -33.6% | -32.7% | 7.608 | 3.317–6.296 |
| `sparse_dml-256_stored` | 7.725 | 4.609 | 2.625 | 56.9% | -40.3% | -41.2% | 7.478 | 3.867–6.260 |

## Cost of scanning the same rows

For 2,048 committed rows on r260, the member query would need a
median of 1.084 ms or less to reach 80% (0.867 / 0.8, using rounded
inputs). The stored path and constant path budgets were 1.733 and
1.800 ms. Summing just the integer ID in the same fixture took
2.094 ms. In the inserting transaction, the ID control took 3.979 ms
against respective budgets of 1.444, 2.284 and 1.929 ms. In all four
full runs from r255 through r260, both ID controls exceeded the
corresponding three budgets. The controls use different projections,
so their timings are indicative, not a formal lower bound.

The shared scan, transaction and aggregate costs need attention even
when the expression can read borrowed bytes. This work leaves the
shared plan cache and expression compiler unchanged. Of the nine
increases in elapsed time relative to r230, the largest was 7.2%
for sparse_insert-256 (+1.4% CPU). The scan improvement does not
establish an improvement in write throughput.

## Borrowed document and path columns

Use `--workloads scan subtree committed --rounds 6` with r250, a
candidate and PG. The slicer251 prototype missed the generation
trailer appended to the column list. The slicer253 version excludes
it when binding document slots and still validates the full input.
The slicer254 version extends that projection to root JSON_TABLE.
The slicer255 version also accepts a path column. Its four 16,384-row
JSON scans took 8.4% to 11.1% less time, but 18 of the 30 elapsed
medians rose. The archive retains all five experiments.

The slicer256 group below compares the combined changes with r250.
The long stored-path scan took 15.1% less time. The integer control
rose 0.8%. The independent nestedr256 group isolates the last change
against r255 with `--workloads subtree --rounds 6`. The five CPU
medians fell 0.6% to 5.4%. Filter elapsed time rose 0.6%. Changes
this small may reflect host noise.

| Query | r250 ms | r256 ms | PG ms | Speed | Elapsed change | CPU change | r256 P95 ms | r256 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `scan-many_id` | 9.514 | 9.591 | 1.525 | 15.9% | +0.8% | +1.5% | 12.343 | 9.015–10.918 |
| `scan-many_member` | 11.460 | 10.269 | 3.824 | 37.2% | -10.4% | -9.5% | 12.913 | 9.707–11.097 |
| `scan-many_stored` | 16.288 | 13.823 | 7.693 | 55.7% | -15.1% | -16.1% | 16.733 | 13.127–14.938 |
| `scan-many_constant` | 12.195 | 11.530 | 6.960 | 60.4% | -5.5% | -7.6% | 15.737 | 10.515–13.835 |
| `scan-many_table` | 11.756 | 10.780 | 14.409 | 133.7% | -8.3% | -7.7% | 14.909 | 9.943–13.506 |
| `subtree-field` | 1.221 | 1.170 | 0.602 | 51.5% | -4.2% | -6.0% | 2.025 | 0.919–1.339 |
| `subtree-stored` | 1.665 | 1.510 | 0.749 | 49.6% | -9.3% | -9.1% | 3.007 | 1.316–2.508 |
| `subtree-wildcard` | 1.466 | 1.359 | 0.670 | 49.3% | -7.3% | -7.1% | 2.665 | 1.213–2.205 |
| `subtree-filter` | 1.753 | 1.694 | 0.763 | 45.0% | -3.4% | +0.1% | 2.650 | 1.360–1.915 |
| `subtree-nested` | 1.552 | 1.584 | 0.840 | 53.0% | +2.0% | +0.1% | 2.769 | 1.281–2.058 |
| `committed-small_id` | 0.533 | 0.539 | 0.234 | 43.4% | +1.1% | +0.7% | 0.919 | 0.465–0.612 |
| `committed-small_member` | 0.672 | 0.660 | 0.250 | 37.8% | -1.8% | +0.0% | 0.968 | 0.618–0.719 |
| `committed-small_stored` | 0.621 | 0.612 | 0.250 | 40.8% | -1.5% | -1.7% | 0.961 | 0.544–0.702 |
| `committed-small_constant` | 0.630 | 0.624 | 0.236 | 37.8% | -0.9% | -0.8% | 0.892 | 0.537–0.820 |
| `committed-small_table` | 0.626 | 0.624 | 0.304 | 48.7% | -0.4% | +0.1% | 0.820 | 0.578–0.691 |
| `committed-large_id` | 0.542 | 0.536 | 0.226 | 42.2% | -1.2% | -1.1% | 1.225 | 0.498–0.623 |
| `committed-large_member` | 1.600 | 1.591 | 2.118 | 133.1% | -0.6% | -0.8% | 2.134 | 1.338–1.753 |
| `committed-large_stored` | 1.514 | 1.415 | 1.964 | 138.8% | -6.5% | -4.5% | 2.303 | 1.200–1.562 |
| `committed-large_constant` | 1.496 | 1.462 | 2.104 | 143.9% | -2.2% | -1.6% | 2.767 | 1.327–1.812 |
| `committed-large_table` | 1.582 | 1.573 | 2.549 | 162.1% | -0.6% | +2.8% | 2.170 | 1.112–1.813 |
| `committed-unused_id` | 0.494 | 0.481 | 0.211 | 43.8% | -2.5% | +0.5% | 0.792 | 0.465–0.557 |
| `committed-unused_member` | 0.665 | 0.657 | 0.239 | 36.4% | -1.2% | -0.7% | 1.567 | 0.585–1.208 |
| `committed-unused_stored` | 0.606 | 0.628 | 0.222 | 35.4% | +3.6% | +0.8% | 0.885 | 0.527–0.695 |
| `committed-unused_constant` | 0.655 | 0.617 | 0.234 | 37.8% | -5.7% | -5.5% | 0.982 | 0.539–0.688 |
| `committed-unused_table` | 0.589 | 0.566 | 0.256 | 45.3% | -3.9% | -2.7% | 0.893 | 0.476–0.668 |
| `committed-many_id` | 2.058 | 2.035 | 0.364 | 17.9% | -1.1% | +0.2% | 2.967 | 1.935–2.645 |
| `committed-many_member` | 2.699 | 2.589 | 0.829 | 32.0% | -4.1% | -2.8% | 3.786 | 2.276–3.078 |
| `committed-many_stored` | 3.492 | 3.339 | 1.310 | 39.2% | -4.4% | -5.2% | 4.939 | 3.015–3.803 |
| `committed-many_constant` | 2.939 | 2.777 | 1.183 | 42.6% | -5.5% | -3.0% | 4.029 | 2.315–3.279 |
| `committed-many_table` | 3.016 | 2.854 | 2.191 | 76.8% | -5.4% | -5.9% | 4.496 | 2.538–3.242 |

| Query | r255 ms | r256 ms | PG ms | Speed | Elapsed change | CPU change | r256 P95 ms | r256 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `subtree-field` | 1.122 | 1.068 | 0.590 | 55.2% | -4.8% | -5.4% | 2.033 | 0.959–1.633 |
| `subtree-stored` | 1.420 | 1.376 | 0.706 | 51.3% | -3.1% | -0.6% | 2.242 | 1.192–1.875 |
| `subtree-wildcard` | 1.314 | 1.294 | 0.619 | 47.8% | -1.6% | -3.3% | 2.055 | 1.171–1.864 |
| `subtree-filter` | 1.640 | 1.649 | 0.804 | 48.7% | +0.6% | -2.9% | 3.212 | 1.431–2.056 |
| `subtree-nested` | 1.503 | 1.446 | 0.913 | 63.2% | -3.8% | -3.5% | 5.061 | 1.283–1.876 |

The single-thread r255 sampling runs used 1,400 sums of
`jsonb_path_query_first(doc,path)::int` over 2,048 rows. With committed
data, samples included SSTable projection and decompression. With
transaction-local inserts, samples included version selection and
column validation on resident row images. Both samples reached the
borrowed path. No result from sampling contributes to the timings.

## Intermittent wide-row slowdown

Three r256 runs in allr256 took 24.5 to 30.9 ms of median SQL thread
CPU for sparse_dml-256_member. The other three took 3.2 to 3.5 ms.
One r230 run also reached 29.2 ms. The full matrix keeps these runs,
including the 131.5% and 93.0% elapsed increases for the two wide reads.
Running only `--workloads sparse_dml --rounds 6` on fresh databases
gave the dmlr256 and lastr256 comparisons below. Their results do
not replace the full run.

To sample the slow state, replay the full workloads in the listed order.
After three consecutive 256-column member reads with a median above
16 ms of thread CPU, keep the same transaction and repeat that sum 120
times. Check every sum against 2,098,176. Sample the client thread with
`perf record -e cpu-clock:u -F 499 --call-graph dwarf,16384 -t "$TID" -- sleep 2`.
In two captures (774 and 945 samples) Zstd sequence decompression alone
accounted for 35.4% and 30.2% of samples. These are separate diagnostic
runs and contribute no timings to the matrix.

| Query | r230 ms | r256 ms | PG ms | Speed | Elapsed change | CPU change | r256 P95 ms | r256 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `sparse_dml-0_member` | 3.557 | 1.963 | 0.855 | 43.5% | -44.8% | -47.6% | 3.035 | 1.810–2.459 |
| `sparse_dml-0_stored` | 4.636 | 2.571 | 1.313 | 51.1% | -44.5% | -47.1% | 3.431 | 2.327–3.056 |
| `sparse_dml-64_member` | 3.943 | 2.339 | 1.130 | 48.3% | -40.7% | -44.3% | 3.319 | 1.986–2.897 |
| `sparse_dml-64_stored` | 5.562 | 2.990 | 1.674 | 56.0% | -46.2% | -47.5% | 4.350 | 2.773–3.516 |
| `sparse_dml-256_member` | 4.999 | 3.384 | 2.073 | 61.3% | -32.3% | -33.7% | 4.418 | 3.042–4.080 |
| `sparse_dml-256_stored` | 6.231 | 3.651 | 2.515 | 68.9% | -41.4% | -43.2% | 4.935 | 3.417–4.196 |

| Query | r255 ms | r256 ms | PG ms | Speed | Elapsed change | CPU change | r256 P95 ms | r256 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `sparse_dml-0_member` | 2.046 | 2.000 | 0.901 | 45.0% | -2.2% | -0.9% | 3.193 | 1.548–2.852 |
| `sparse_dml-0_stored` | 2.706 | 2.749 | 1.375 | 50.0% | +1.6% | -2.0% | 3.908 | 2.202–3.795 |
| `sparse_dml-64_member` | 2.183 | 2.096 | 1.048 | 50.0% | -4.0% | -2.6% | 3.272 | 1.841–3.239 |
| `sparse_dml-64_stored` | 3.351 | 3.220 | 1.788 | 55.5% | -3.9% | -6.6% | 5.144 | 2.239–3.871 |
| `sparse_dml-256_member` | 4.130 | 3.720 | 2.764 | 74.3% | -9.9% | -9.9% | 6.390 | 2.925–4.904 |
| `sparse_dml-256_stored` | 3.784 | 3.763 | 2.538 | 67.4% | -0.5% | -1.4% | 5.257 | 3.203–4.820 |

## Pending rows written to disk

A separate diagnostic build captured the stack while the wide query
was slow. It sampled every 128th decompression after the client enabled
a file marker. The mixed-version scan was reading SSTable microblocks
through VersionRows. Three examples expanded roughly 600 bytes into
2,350 bytes each. The 4 KiB target allowed a single such image per
block. Retaining the whole image lets the owning transaction see a
schema change before its layout is published.

* 675d2f494d (r258) uses a 32 KiB target for the separate pending
  run at publication and history rewrite. The ordinary writer keeps
  its 4 KiB target. This can increase temporary per-reader workspace
  and the data decompressed for a single key. It adds no resident cache.
* f7352c7b7f (r259) extracts projected fields before releasing a
  pinned cell. Only overflow values still need a separate image for
  projection. Deleted rows keep the full payload.

Use the pendingDriver and pointsDriver entries from the raw archive.
Save each as a Python file. From the repository root, set S to the
directory with the labeled binaries, J to an output directory, PG to
the PostgreSQL bin directory and L to a scratch directory containing
an initialized, stopped PG19 cluster named db. These scripts use local
trust authentication and disposable databases. Run pendingDriver
with `taskset -c 8-13 python3 pending.py r256 r258 pg`, then with
`r258 r259 pg`. Run pointsDriver with `r256 r259 pg`.
The driver sets the SeekDB maintenance interval to 200 ms and waits
1.25 s after loading data before warmup. Schema creation commits first.
All reads take place in the inserting transaction. This gives background
writeback time to run. Only the separate engine test explicitly forces
a flush. Each table reports 72 measurements per query and engine.

The 256-column member and path medians fell 75.0% and 74.0% with
grouped images. The point miss rose 3.3% in elapsed time and 0.3% in
CPU time. The additional projection change reduced the wide path CPU
median by 9.3%. No pending scan in either comparison reached 80%.

| Query | r256 ms | r258 ms | PG ms | Speed | Elapsed change | CPU change | r258 P95 ms | r258 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `0_member` | 4.178 | 3.829 | 0.874 | 22.8% | -8.4% | -9.6% | 5.287 | 3.541–4.199 |
| `0_stored` | 4.341 | 3.996 | 1.310 | 32.8% | -8.0% | -6.4% | 8.270 | 3.824–7.181 |
| `64_member` | 7.097 | 4.549 | 1.144 | 25.1% | -35.9% | -36.6% | 6.381 | 4.212–4.968 |
| `64_stored` | 7.526 | 4.979 | 1.684 | 33.8% | -33.8% | -34.4% | 6.774 | 4.762–6.476 |
| `256_member` | 26.146 | 6.527 | 2.010 | 30.8% | -75.0% | -75.5% | 8.889 | 6.380–6.778 |
| `256_stored` | 26.967 | 7.012 | 2.535 | 36.2% | -74.0% | -74.8% | 8.565 | 6.710–7.423 |
| `point` | 0.658 | 0.626 | 0.271 | 43.3% | -4.9% | -5.8% | 0.949 | 0.598–0.703 |
| `miss` | 0.482 | 0.498 | 0.237 | 47.7% | +3.3% | +0.3% | 0.655 | 0.441–0.554 |

| Query | r258 ms | r259 ms | PG ms | Speed | Elapsed change | CPU change | r259 P95 ms | r259 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `0_member` | 4.172 | 3.932 | 0.968 | 24.6% | -5.8% | -5.4% | 5.835 | 3.635–4.333 |
| `0_stored` | 4.301 | 4.311 | 1.468 | 34.1% | +0.2% | -2.0% | 6.100 | 3.822–4.978 |
| `64_member` | 4.963 | 4.458 | 1.248 | 28.0% | -10.2% | -9.2% | 5.927 | 4.135–4.864 |
| `64_stored` | 5.433 | 5.330 | 1.833 | 34.4% | -1.9% | -3.7% | 7.409 | 4.753–6.726 |
| `256_member` | 7.269 | 7.073 | 2.299 | 32.5% | -2.7% | -2.2% | 8.475 | 6.268–8.184 |
| `256_stored` | 7.466 | 6.966 | 2.591 | 37.2% | -6.7% | -9.3% | 8.728 | 6.418–7.829 |
| `point` | 0.798 | 0.746 | 0.366 | 49.1% | -6.5% | -3.3% | 1.063 | 0.598–0.832 |
| `miss` | 0.544 | 0.530 | 0.297 | 56.0% | -2.5% | -2.8% | 0.701 | 0.420–0.593 |

The following IN queries use 64 distinct keys per statement. Each result
must equal the sum of the requested keys.

| Query | r256 ms | r259 ms | PG ms | Speed | Elapsed change | CPU change | r259 P95 ms | r259 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `0_primary` | 43.364 | 42.081 | 1.113 | 2.6% | -3.0% | -2.2% | 73.139 | 39.171–49.573 |
| `0_member` | 44.467 | 43.705 | 1.126 | 2.6% | -1.7% | -1.3% | 84.135 | 31.411–65.669 |
| `0_stored` | 43.603 | 42.799 | 1.145 | 2.7% | -1.8% | +2.2% | 69.689 | 31.881–51.385 |
| `64_primary` | 48.401 | 44.063 | 1.212 | 2.7% | -9.0% | -9.1% | 89.473 | 34.983–83.983 |
| `64_member` | 49.698 | 45.702 | 1.287 | 2.8% | -8.0% | -8.6% | 63.609 | 37.091–48.263 |
| `64_stored` | 49.817 | 45.483 | 1.262 | 2.8% | -8.7% | -9.9% | 57.895 | 37.962–46.939 |
| `256_primary` | 67.165 | 42.364 | 1.119 | 2.6% | -36.9% | -38.3% | 58.069 | 33.632–50.759 |
| `256_member` | 71.756 | 46.271 | 1.336 | 2.9% | -35.5% | -36.8% | 58.960 | 36.634–52.943 |
| `256_stored` | 66.008 | 42.175 | 1.325 | 3.1% | -36.1% | -40.6% | 66.837 | 34.952–55.861 |

Use primaryDriver with the same arguments as pointsDriver for 64
separate equality predicates sent in one client batch. Each response
is checked in order. All three thread CPU medians fell while elapsed
time for the middle width rose 4.6%.

| Query | r256 ms | r259 ms | PG ms | Speed | Elapsed change | CPU change | r259 P95 ms | r259 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `0_lookups` | 39.737 | 38.279 | 8.198 | 21.4% | -3.7% | -2.5% | 49.475 | 32.275–45.471 |
| `64_lookups` | 38.292 | 40.063 | 9.453 | 23.6% | +4.6% | -1.4% | 60.244 | 34.354–45.743 |
| `256_lookups` | 44.177 | 41.178 | 12.436 | 30.2% | -6.8% | -4.7% | 93.423 | 38.408–55.528 |

The IN query above did not isolate point lookup performance. The
archive's planSQL and planOutput show a sequential scan and 1,984
filtered rows even for sum(id) on r259. A single equality predicate
uses primary key lookup and a contiguous interval uses a range scan.
The IN measurements stay in the archive as a separate optimizer issue.
They are outside the original 80-query denominator.

In the original matrix on r259, 15 queries reached 80% of PG19 speed,
14 reached parity and 61 were below 60%. Two elapsed medians and
three CPU medians rose relative to r230. The 256-column sparse_dml
member and stored-path reads fell 61.9% and 59.3% respectively.
The archive contains the entire allr259 group.

The r259 build passed 115 Release regressions, 39 recovery cases, 52 API
checks, 146 storage and engine tests, 38 JSON and expression tests and
the same differential and pgtest groups as r256. The engine regression
forces a flush during an open transaction and verifies a reverse range,
visibility to other sessions, rollback to a savepoint and reads after
reopening the database. Local downstream outputs still match the
30/31 baseline. External CI remains pending.

## Projection workspace

In 22dcadb017 (r260), the common document, path and two trailer
slots fit inline. Iterating over references when sizing the output also
avoids cloning an owning iterator. The Release allocation counter in
micro.260 checks identical projected bytes. It counts allocator calls
during a single projection, excluding creation of the source image.
Run its shell source from the r260 checkout with L set to a fresh
scratch directory and the pinned toolchain available.

| Fields | r259 allocations | r260 allocations |
|---|---:|---:|
| 1, 2, 3 or 4 | 3 | 1 |
| 5, 16 or 128 | 3 | 2 |

Use pendingDriver with `r259 r260 pg`. Elapsed medians fell 1.0% to
6.5% in this set. None of the eight reached the target. Compare with
the original matrix above before drawing conclusions about other
load conditions. A reversed field order mutation failed three of five
projected layout tests. The restored version passed all five.

| Query | r259 ms | r260 ms | PG ms | Speed | Elapsed change | CPU change | r260 P95 ms | r260 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `0_member` | 4.047 | 3.786 | 0.948 | 25.0% | -6.5% | -4.8% | 6.294 | 3.336–5.087 |
| `0_stored` | 4.357 | 4.290 | 1.481 | 34.5% | -1.6% | -6.1% | 9.107 | 3.780–6.071 |
| `64_member` | 4.563 | 4.389 | 1.231 | 28.1% | -3.8% | -4.4% | 10.022 | 3.908–6.332 |
| `64_stored` | 5.817 | 5.695 | 1.996 | 35.1% | -2.1% | -1.2% | 9.540 | 4.595–8.029 |
| `256_member` | 7.485 | 7.080 | 2.334 | 33.0% | -5.4% | -6.6% | 18.512 | 6.147–12.306 |
| `256_stored` | 7.681 | 7.464 | 2.856 | 38.3% | -2.8% | -2.6% | 11.360 | 6.682–10.392 |
| `point` | 0.704 | 0.697 | 0.326 | 46.8% | -1.0% | -1.4% | 1.271 | 0.626–0.887 |
| `miss` | 0.575 | 0.562 | 0.295 | 52.6% | -2.3% | -2.8% | 1.209 | 0.473–0.917 |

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

On r260, 115 Release regressions passed, including the nine JSON
suites. The internal selections passed 38 JSON, value and expression
tests plus 146 storage, transaction and engine tests. The 39 recovery
cases, 52 public API checks, four pgtest groups (170, 106, 21 and 586)
and 5,214 seeded PG19 comparisons passed. Clippy finished with warnings.
The local downstream outputs matched the earlier 30/31 baseline.
External downstream CI and the earlier r236 incident remain open.
The archive includes 268,776 measurements across builds and experiments.

The r240, r243, r244, r246, r248, r250, r255 and r256 Release CI schedules
passed 115 tests
including the nine JSON suites. A previous r236 run lost its server
after 35 tests with UnregisteredTablet(70377334112257) in a storage
maintenance worker. The remaining connections failed. A fresh r236
run passed. Repeating database creation and removal on r230 and
replaying database.sql on r230 and r238 did not reproduce the failure.
The cause remains open.

Sixteen schema, cache invalidation and name resolution pgtests passed on r250.
The r255 Rust selections passed 38 expression, JSON and value tests and
145 storage, transaction and engine tests. The 38 tests passed again
on r256. Clippy finished with warnings. The columnSQL and chainSQL
fixtures compare path order, defaults, nulls, shared and distinct paths
and savepoint recovery with PG19. Selecting the last wildcard item
instead of the first returned 7 in place of 5 and failed the focused test.
The restored source passed.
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
