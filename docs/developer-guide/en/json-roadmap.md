# JSON and JSONPath compatibility

Applications using the PostgreSQL 19 protocol should be able to store, modify,
index and query documents with the same observable results as PostgreSQL 19.
Compare types, values, cardinality, specified order, NULL semantics, SQLSTATE
and transaction effects with equivalent parameters, encoding and time zone.
The references are the [PostgreSQL JSON types](https://www.postgresql.org/docs/19/datatype-json.html),
[functions and operators](https://www.postgresql.org/docs/19/functions-json.html)
and the [pinned regression suite](../../../tests/pg_regress/UPSTREAM_VERSION).

## Delivery and acceptance

| Stage | User-visible capability | Evidence |
| --- | --- | --- |
| P0 | JSON preserves input text and duplicate keys. JSONB canonicalizes objects, keeps the last duplicate and preserves numeric precision. Text and bound inputs round-trip through casts, storage and restart. | Check Unicode, escapes, numeric limits, duplicate keys and SQL NULL versus JSON null. |
| P1 | The jsonpath type, all five jsonb_path functions and their five time-zone-aware variants, @? and @@ share one definition of path expressions. Both GIN operator classes return the same rows as a sequential scan. | Run jsonpath, jsonpath_encoding and jsonb_jsonpath, plus targeted SQL, index and resource tests. |
| P2 | Read, update, insert, delete, concatenate, compare, construct, aggregate and expand documents. Convert records and support subscripting, containment, existence, B-tree, hash and GIN lookups. | Run json, json_encoding and jsonb. Compare scans after updates, deletes and rollback. |
| P3 | SQL/JSON constructors, aggregates, predicates, JSON_EXISTS, JSON_VALUE and JSON_QUERY support variables, output types and empty/error policies. | Run sqljson and sqljson_queryfuncs. |
| P4 | JSON_TABLE exposes typed columns and nested row patterns using the same path and conversion rules. | Run sqljson_jsontable and check lateral references and nesting. |
| P5 | GIN, B-tree, hash, partial and expression indexes, statistics and plan selection. | Compare indexed and sequential results under MVCC and check actual plans and rechecks. |
| P6 | Storage through query execution, resource control and recovery. | Measure Release workloads against PostgreSQL 19 and exercise cancellation, concurrency and restart. |

## Active goal and completion criteria

Deliver a native JSON subsystem covering every stage above on new clusters.
Use PostgreSQL 19 as the reference for observable behavior. Internal encodings
can evolve independently. A passing feature test or a faster query is a
milestone. Close the goal only when all of the following have evidence.

Prioritize the path from physical scans to JSONB fields, stored JSONPath
programs, JSON_TABLE batches and aggregates. Measure copies, decompression,
validation and materialization at each boundary. Use existing plan and
expression infrastructure. Avoid new resident caches.

- [ ] Check text and binary protocol input, bound values, storage, restart,
  large documents and type metadata. Cover records, arrays, domains, numeric
  precision, Unicode and all supported encodings. Exercise casts, updates,
  subscripts, comparison, sorting, hashing and aggregation.
- [ ] Run the [nine adapted core suites](#core-json-regressions) and retain
  the [upstream originals](../../../tests/pg_regress/schedules/json.schedule)
  for comparison. Preserve JSON assertions when adapting unrelated prerequisites
  or plan presentation. Include related index, type and protocol tests. Reproduce and
  resolve semantic and diagnostic differences including error positions,
  details and hints. Document any inherently incomparable output separately
  and retain the actual test verdict. Save a minimal reproducer, root cause
  and resolution for each difference. Keep original expectations intact.
- [ ] Verify SQL/JSON construction, serialization, predicates and aggregates
  with null handling, unique keys and output encoding. Check PASSING,
  RETURNING, wrappers, quotes and lazy ON EMPTY and ON ERROR policies for
  scalar expressions and table columns.
- [ ] Check JSON_TABLE ordinality, nested parent and sibling rows, lateral
  joins, views, CTEs, prepared statements, rescan, early stop and EXPLAIN.
  Stream ordinary row expansion and bound any necessary buffering.
- [ ] Differentially test valid and invalid generated documents, paths,
  options and nested tables. Preserve failing seeds and reduce failures.
  Compare indexed and sequential results across insert, update, delete,
  rollback, concurrent transactions, index rebuild and crash recovery.
- [ ] Verify B-tree, hash, expression and partial indexes and both JSONB GIN
  classes. Check selectivity estimates, statistics, access costs, combined
  bitmaps and prepared probes. Never discard possible matches. Recheck
  lossy hits and verify plans, row counts and residual filters. Check both
  generic and custom plans, including EXPLAIN ANALYZE, against actual
  execution. Include MVCC snapshots, commit, rollback and recovery.
- [ ] Compare release builds with PostgreSQL 19 on the same hardware, data
  and settings. Vary size, depth, array length, selectivity and concurrency.
  Measure compilation separately from repeated execution. Include document
  input, writes, storage, field access, updates, filters, SQL/JSON and
  JSON_TABLE. Measure index build, maintenance and queries on at least a
  million rows. Record throughput, p95 and p99 latency, peak memory,
  allocations, index size and write amplification. Target roughly 80% of
  PostgreSQL 19 performance or better on each core workload. Compare
  throughput directly. For fixed work, divide PostgreSQL elapsed time
  by SeekDB elapsed time. A relative speed of 80% corresponds to 1.25
  times PostgreSQL's elapsed time. Repeat borderline measurements and
  examine tail latency separately. Profile substantial shortfalls and
  retest after changes. Keep optimizing where practical. Exceeding
  PostgreSQL performance is optional. Publish the data generator, SQL,
  build flags and measurements.
- [ ] Enforce statement memory limits, cancellation and timeouts during
  traversal, row expansion and index scans. Exercise malformed and extreme
  inputs, error recovery and suspended execution. Check bounded allocations
  and stack use, resource release and absence of panics.
- [ ] Keep a single native Rust document parser and a PEG path compiler
  producing relocatable binary programs. Share path evaluation across SQL
  entry points and use the same program for index analysis. Verify reuse of
  constants and stored images, direct field access and early exits. Remove
  obsolete implementations, dependencies and unnecessary conversions.
- [ ] Run project integration and downstream regressions, build and
  architecture checks, Clippy and focused mutation tests. Record tested
  revisions, commands, remaining gaps and reproducible results. Commit and
  push independently verified changes in dependency order.

### Assessing user-visible differences

Keep the raw upstream verdict and classify differences by their effect on
applications. An EXPLAIN diff alone does not establish a compatibility bug.
SeekDB can choose its own plan shape, node names, costs and rendering.
EXPLAIN must identify the operations it executes, including aliases, access
paths, filters and rechecks. Verify ANALYZE counters against actual execution
and check structured output by parsing it. For example, a Function Scan for
`JSON_TABLE(...) AS jt` must distinguish the operation `json_table` from
the alias `jt`, even if PostgreSQL uses a Table Function Scan.

Check query results independently of plan presentation. Preserve specified
order, including JSONPath sequence order. Compare unordered SQL rows with
their multiplicities. For deparsed view definitions, verify that recreating
the view preserves types and behavior before classifying a change as cosmetic.

### Core JSON regressions

The [core schedule](../../../tests/pg_regress/core/parallel_schedule) runs
all nine JSON suites together. The [CI list](../../../tests/pg_regress/ci.list)
includes the entire group. Set `PG_BIN` to the directory containing
PostgreSQL 19's `pg_regress` and `psql`. Run CI with a fresh data directory.

```sh
python3 tests/pg_regress/run.py --pg-bin-dir "$PG_BIN" \
  --seekdb "$PWD/target/release/seekdb" --run-dir "$(mktemp -d)" \
  --schedule ci --user root --maintenance-db test --output-dir "$PWD/target/json-ci"
```

At `d367cc9344`, all nine core cases passed against SeekDB and PostgreSQL
[`154617c64f`](../../../tests/pg_regress/UPSTREAM_VERSION) with UTF-8 and
the C locale. The local Release CI run passed all 115 cases, including
the nine JSON cases. Generate expected output on that PostgreSQL build. Across the
nine primary outputs, all 826 error messages and 112 hints occur in the
same order as in the upstream cases.

The unchanged upstream schedule passed nine of nine on the pinned
PostgreSQL build and five of nine on SeekDB. The four cases below have
distinct checks in core.

| Suite | What core verifies |
| --- | --- |
| jsonb | Order updated rows by ID to check the value of every modified subscript. |
| sqljson | Declare the shell type explicitly. Verify string-category inputs before and after an implicit text cast. Specify aggregate ordering and execute deparsed views. Use a sequence to observe when a volatile expression runs. |
| sqljson_queryfuncs | Execute the catalog definitions of checks and defaults. Verify both 100,000-byte values survive PASSING under the two storage settings. PostgreSQL TOAST chunk identifiers are outside this check. |
| sqljson_jsontable | Execute the deparsed queries, order lateral results and verify the column types. Nested FOR ORDINALITY columns are integer. WITH ORDINALITY on a set-returning function produces bigint. |

The [differential test](../../../tests/pg_regress/json_differential.py)
checks the JSON_TABLE plan and execution counts separately. Keep upstream
files unchanged so differences in rendering and unsupported prerequisites
remain visible.

### Reproduce the compatibility baseline

Run from the repository root with a built server and PostgreSQL 19 client
tools. Set `PG_BIN` to a directory containing `psql` and `pg_regress`.
Use a fresh run directory and preserve the diff for each revision.

```sh
export SEEKDB_COPY_ROOT="$(realpath tests/pg_regress/upstream/regress/data)"
python3 tests/pg_regress/run.py --pg-bin-dir "$PG_BIN" \
  --seekdb "$PWD/target/debug/seekdb" --run-dir "$(mktemp -d)" \
  --schedule tests/pg_regress/schedules/json.schedule \
  --user root --maintenance-db test --output-dir "$PWD/target/json-pg19"
```

At `09124946a3` five of nine suites passed. Compared with `a93ae263b7`,
the number of unified diff hunks changed as follows. A hunk may include
several statements and the count depends on the surrounding context.

| Suite | Before | After | Remaining examples |
| --- | ---: | ---: | --- |
| jsonb | 1 | 1 | Two rows returned in a different order without ORDER BY |
| sqljson | 27 | 22 | Base type creation, aggregate input order, view definitions and EXPLAIN |
| sqljson_queryfuncs | 10 | 3 | Constraint definitions, pg_column_toast_chunk_id and type categories |
| sqljson_jsontable | 14 | 10 | JSON_TABLE view definitions and plans |

### Differential testing

Use a PostgreSQL 19 client and two isolated test databases. The
[differential runner](../../../tests/pg_regress/json_differential.py)
sends the same generated SQL to both servers in a transaction. It
compares CSV rows, SQLSTATEs and verbose diagnostics including error
positions. It excludes the server source file and line reported under
`LOCATION`. It checks expected success, failure and transaction state on
the reference before accepting a match. It also runs a filtered JSON_TABLE
query on each server and checks the function name, alias and execution
counts in EXPLAIN ANALYZE against the query and its results. The raw plans
are saved in `reference-plan.log` and `candidate-plan.log`.

```sh
python3 tests/pg_regress/json_differential.py --psql "$PG_BIN/psql" \
  --reference "service=pg19" --candidate "service=candidate" \
  --seed 190731 --cases 128 --output-dir target/json-190731
```

Use libpq service definitions or connection strings with credentials
supplied separately. Each run needs a new output directory. It contains
`queries.sql`, both raw logs and `results.diff`. To replay case 2, keep
the seed and pass `--start 2 --cases 1`. Each case has an independent
random stream and exercises a prepared path, variable binding, table
expansion, filtered window aggregation, default evaluation and savepoint
recovery. Each case also filters a mixed array with a repeated subscript
and checks ordinality, JSONB projection and smallint conversion. Seeds
190731 and 194820 each matched on 128 cases at server revision
`1e19c79450` with the runner from `6c5a562b66`.

The runner at `2e050f6109` also splits generated rows between sibling
paths, projects a nested ID and checks ordinalities, null extension and
defaults. Both seeds matched PostgreSQL 19 on 1,542 statements each at
`8f01e7e64a`. The nine upstream suites produced byte-identical output
to `86932cd0c2`. Five passed. The later core run covers `CATEGORY` and
long values as described above. Both differential seeds matched again
on `df8c7a8c24` against PostgreSQL `154617c64f`.

### Streaming and full scans

JSON_TABLE and the two jsonb_path_query functions can pause between
matches on root-based member, wildcard and filter chains. In lax mode
the cursor also accepts array subscripts and ranges whose bounds are
integer literals that fit in int32 or `last`. It preserves comma-list order
and repeated matches. Each active branch tracks the current index, its
exclusive end and a position in the program for any remaining ranges.
A single subscript needs no saved branch.

JSON_TABLE keeps the packed owner and a checked position for nested
matches from the input. Columns and child paths start at that position.
Computed values and matches from another document can own separate
storage. Independent SQL results detach from the input so that a small
row can outlive a large parent. Nested outer rows emit a null-extended
row only after all their child branches have finished without matches.

Keep the complete visitor for paths that need generated objects, methods,
dynamic subscript expressions or recursive descent. Strict paths that can
invalidate earlier rows and filters with unresolved variables also need
full evaluation. Preserve the distinction between
JSON_TABLE's EMPTY ON ERROR and a silent
jsonb_path_query returning earlier matches. Explicit column error policies,
defaults and domains can require checking rows beyond a LIMIT.

Use [the stream benchmark](../../../tests/pg_regress/json_stream_bench.py)
with the same PostgreSQL 19 client, CPU placement and isolated databases.
Build with `./build.py build seekdb --release`. Run both commands again in
reverse order to check for drift.

```sh
python3 tests/pg_regress/json_stream_bench.py --psql "$PG_BIN/psql" \
  --database "service=pg19" --items 100000 --samples 7
python3 tests/pg_regress/json_stream_bench.py --psql "$PG_BIN/psql" \
  --database "service=candidate" --items 100000 --samples 7
```

Each invocation creates a table inside a transaction, stores a single
ordered JSONB array and a JSONPath column, then sets work_mem to 64 kB.
It checks every result, excludes setup and one warmup round, reports client
elapsed times in milliseconds, and rolls back. Compare LIMIT 1 and count(*)
separately. The former measures startup and early termination. The latter
includes row construction, lateral join processing and aggregation. This
workload does not measure index maintenance or concurrent clients.

#### Release measurements for 100,000 items

The [raw client timings in milliseconds](json-stream-samples.csv) cover
two invocations per build. Each cell below is the median of 14 measured
queries. Both server and client ran on logical CPU 3 of a shared Linux
x86-64 host with an Intel Xeon Platinum 8369B, using TCP loopback and one
connection. PostgreSQL 19.0 used `-O2` and SeekDB used the Rust release
profile. The initial build used the implementation in `aecbafee45` before
removing a redundant slice `as_ref()` call. The final build used the
product sources committed in `e67e3443b6`. The CSV records execution order.

| Query | PG 19.0 | Initial | e67e3443b6 |
| --- | ---: | ---: | ---: |
| JSON_TABLE first row | 118.88 | 5.34 | 5.73 |
| JSON_TABLE first filtered row | 133.57 | 5.11 | 5.44 |
| jsonb_path_query first row in SELECT | 13.59 | 0.96 | 1.01 |
| jsonb_path_query first row in LATERAL | 41.48 | 5.20 | 5.03 |
| JSON_TABLE count of all matches | 141.20 | 242.90 | 209.64 |
| jsonb_path_query count in LATERAL | 49.56 | 115.63 | 99.58 |

The first filtered match is the fourth array element. The two full scans
visit all 100,000 elements and return 99,997 matches. Profiling identified
repeated execution setup in the scan. Deferring root item conversion and
borrowing literal operands reduced full-scan time by about 14% in this
workload. Full scans still took 1.48 and 2.01 times the PostgreSQL elapsed
time. Performance acceptance remains open. These results do not establish
latency for a late first match or a different document distribution.

#### Array ranges and nested documents

Run the same commands with `--workload ranges`. The array has 100,000
ordered integers. Both queries use `$[last, 0 to last, 1, 1]`, so LIMIT 1
returns 100,000 and both full scans count 100,003 rows. The nested query
sums two integer columns over 256 parent objects, each with a 16 KiB
padding string and one child. Its expected sum is 65,792. The timings
include reading the stored document. Physical compression and storage
costs can differ between servers.

The [raw samples](json-range-samples.csv) use the same single-client
setup and CPU as above. Each number is the median of 14 measurements in
milliseconds. The first run followed the column order below.
The second reversed it.
The baseline was 6ca97e0987. The intermediate build bdcdfcdc4f added
borrowed context items and range cursors. The final build 1de307da80
reused terminal ranges and allowed small scalar results to fit inline.

| Query | PG 19.0 | 6ca97e0987 | bdcdfcdc4f | 1de307da80 |
| --- | ---: | ---: | ---: | ---: |
| JSON_TABLE first row | 118.45 | 51.32 | 5.20 | 5.31 |
| jsonb_path_query first row | 33.51 | 25.71 | 5.40 | 4.97 |
| JSON_TABLE full count | 124.79 | 204.52 | 183.97 | 159.19 |
| jsonb_path_query full count | 43.03 | 65.28 | 87.77 | 67.42 |
| Nested JSON_TABLE sum | 2.31 | 8.32 | 7.42 | 4.46 |

The intermediate cursor improved first-row latency but made the full
jsonb_path_query count slower. In a separate CPU profile of 14 full
counts, `Execution::open` accounted for 5.57% of user-mode samples.
Adjacent terminal matches now skip that setup while checking cancellation
and the current memory budget on every pull. In the final build the full
count still took about 3.3% longer than the baseline. Both full counts and
the nested sum remain slower than PostgreSQL on this workload.

#### Combining set-returning functions

`FunctionScan` opens one cursor per member of `ROWS FROM`. Every pull
advances each active member once. An exhausted member contributes SQL
NULLs for its columns until the longest member ends. `WITH ORDINALITY`
counts emitted rows starting at one for each scan, including a new lateral
probe. A portal fetch continues the same count. A JSON null still occupies
one JSONB value. See the [set and cursor cases](../../../tests/pgtest/cases/dml/t/jsonpath_stream.test).

The join can take ownership of newly generated rows. Members with
independent arguments that must be replayed across probes still use the
statement's cache. Streaming JSON_TABLE columns retain outer bindings
for late expression evaluation. A JSONPath query has already evaluated
its arguments when the cursor opens.

Run the benchmark above with `--workload members`. It reuses the range
path over 100,000 items. One query adds ordinality and the other pairs
the same path with `generate_series(1,2)`. Both have 100,003 output rows.
The second query checks the row count, the sum of the ordinals and the
number of non-null series values. The [samples](json-function-samples.csv)
also cover the original range and filter workloads.

The runs below used the PostgreSQL 19.0 client and one server at a
time, both pinned to logical CPU 3 on a shared host. Each cell shows
median elapsed time in milliseconds over 14 samples. Each workload ran
once in column order and once in reverse order, with seven samples and
one warmup per invocation. The baseline was 549fa3e4c5. By e14bc29d10,
function scans shared the cursor interface and JSONPath could append
values directly to the output row. The filter runs omit this build.

In 6a9ef38e75, reserving memory for a retained JSONB document no longer
formats the document. The first reservation walks the node headers and
object keys to count the exact text bytes. Subsequent reservations reuse
the count. A text consumer can still populate the cache without changing
the charge.

| Query | PG 19.0 | 549fa3e4c5 | e14bc29d10 | 6a9ef38e75 |
| --- | ---: | ---: | ---: | ---: |
| Ordinality, first row | 44.19 | 23.64 | 5.91 | 4.12 |
| ROWS FROM, first row | 38.60 | 23.66 | 6.00 | 3.85 |
| Ordinality, full aggregate | 49.93 | 84.60 | 79.67 | 75.13 |
| ROWS FROM, full aggregate | 52.59 | 92.75 | 89.26 | 78.69 |
| Plain range, full count | 42.96 | 64.14 | 69.47 | 63.53 |
| JSON_TABLE range, full count | 125.47 | 155.35 | 165.42 | 156.63 |
| Nested JSON_TABLE sum | 2.43 | 6.23 | 5.19 | 8.58 |
| Filtered path, full count | 49.18 | 105.51 | — | 107.45 |
| Filtered JSON_TABLE, full count | 136.60 | 194.57 | — | 220.09 |

Both first-row timings fell by more than 80% relative to 549fa3e4c5.
The two full aggregates improved by 11% and 15%, but still took about
1.5 times as long as PostgreSQL. The filtered JSON_TABLE count regressed
by 13% in this run. The filtered path count took 2.18 times as long as
PostgreSQL. These scans still construct and pass individual rows through
the join. In separate CPU profiles of 14 full counts each, `Scan::next`
accounted for 7.1% of user-mode samples for filtered JSON_TABLE and
13.6% for the filtered path.

The nested sum was sensitive to the surrounding workload. Its two
seven-sample medians on 6a9ef38e75 were 9.98 and 5.82 ms. To measure it
without interleaving the array scans, repeat the same order with
`--workload nested --samples 101`. The 202 samples per build gave the
following results in milliseconds. The 95th percentile uses nearest rank.

| Nested sum alone | PG 19.0 | 549fa3e4c5 | e14bc29d10 | 6a9ef38e75 |
| --- | ---: | ---: | ---: | ---: |
| Median | 1.64 | 3.55 | 3.66 | 2.83 |
| P95 | 2.23 | 4.45 | 5.08 | 8.09 |

The isolated median improved while the tail and the interleaved median
got worse. This run does not establish a consistent speedup for nested
documents. In a separate user-mode CPU profile of 180 nested sums,
`memmove` still accounted for 31% of samples after deferring text output.

#### Scalar filters and column projection

A branch with a final `@ OP literal` filter stores the comparison
operator and a span into the packed path. It can compare adjacent
same-type scalars with the same ordering used by the general visitor.
Mixed operands and containers return to the visitor at the first
unconsumed index. This preserves null comparisons and lax array
unwrapping. The scan checks cancellation between pulls and at least
every 64 consecutive rejections. A match can still suspend the scan.

For a packed scalar selected by `$`, SQL/JSON can borrow the scalar
spelling for the duration of the conversion. It charges the path and
result bytes before applying any error policy. Integer input uses a
borrowed text view and the regular cast and diagnostics. Explicit
variables requiring validation and non-scalar contexts still use the
visitor. See the [Rust boundary tests](../../../rust/sql-function/tests/jsonpath.rs)
and [SQL cases](../../../tests/pgtest/cases/dml/t/sql_json_table_stream.test).

Repeat the stream benchmark with `--workload selectivity` on 100,000
ascending integers. It checks a count for the path function and both
count and sum for JSON_TABLE. The early and late predicates select
the first or last 1,000 integers. The half predicate selects the first
50,000, and the empty predicate rejects every item.

The [samples](json-filter-samples.csv) include two experiments. Both
ran PostgreSQL 19.0, the starting build 0a92dcb56d and the candidate
on logical CPU 3 of a shared host, then repeated in reverse order.
The starting server was built from 6a9ef38e75. Only documentation and
the benchmark script changed between that commit and 0a92dcb56d.
Each run used one warmup and seven timed iterations per query for
`filters`, `selectivity` and `ranges`, or 101 for `nested`. Times below
are medians in milliseconds. Compare builds within each experiment.

In 95c0e83783 only a resumed branch used the direct comparison. The
early and late path counts took 14.40 and 27.63 ms respectively. This
made the cost of finding the first match visible. The next build also
uses the comparison on initial entry and when switching ranges.

| Query | PG 19.0 | 0a92dcb56d | 1e19c79450 |
| --- | ---: | ---: | ---: |
| Filtered path, full count | 52.53 | 105.60 | 75.51 |
| Filtered JSON_TABLE, full count | 141.24 | 203.29 | 168.87 |
| Path, first 1% | 11.46 | 26.67 | 14.85 |
| Path, last 1% | 11.73 | 26.52 | 13.87 |
| Path, first 50% | 37.30 | 67.58 | 53.49 |
| Path, no matches | 11.55 | 24.65 | 13.92 |
| JSON_TABLE, first 1% | 11.81 | 27.14 | 15.59 |
| JSON_TABLE, last 1% | 13.00 | 27.72 | 18.39 |
| JSON_TABLE, first 50% | 73.21 | 115.29 | 107.56 |
| JSON_TABLE, no matches | 10.40 | 25.63 | 13.11 |
| Path range, full count | 40.27 | 65.96 | 64.36 |
| JSON_TABLE range, full count | 123.60 | 156.32 | 151.95 |
| Nested sum with range scans | 2.48 | 5.95 | 6.18 |
| Isolated nested sum | 2.04 | 3.53 | 2.96 |
| Isolated nested sum, P95 | 19.03 | 15.36 | 4.69 |

At 1e19c79450, the filtered path and JSON_TABLE counts took 28.5% and
16.9% less time than at 0a92dcb56d. They still took 1.44 and 1.20 times
as long as PostgreSQL. Changing the position of the first match no
longer doubled the path count time. The two filtered first-row queries
also changed slightly. JSON_TABLE rose from 3.66 to 3.88 ms and the
lateral path rose from 3.47 to 3.48 ms.

The nested timings varied considerably. For example, the two isolated
PostgreSQL medians were 12.14 and 1.64 ms. The `nested-repeat` experiment
repeated the isolated workload in the same order. Its medians were
1.57, 2.82 and 2.68 ms in the table's column order. The corresponding
nearest-rank P95 values were 2.23, 4.00 and 4.52 ms. The repeat and the
interleaved run leave the tail latency of wide documents unresolved.

#### Lateral function tuple assembly

Build 3bdb601b5a lets the function scan append columns directly to the
joined tuple and filters that batch in place. JSON_TABLE publishes leaf
columns as soon as they are available. A parent keeps its context for
its remaining nested paths. The join still evaluates ON before deciding
whether to emit a null-extended row.

The [raw timings](json-join-samples.csv) use the same single-client
psql setup and work_mem as above. Run the workloads in the table with
100,000 items on logical CPU 3, once in column order and once in reverse
order. The server for 2eda5e8eb2 was built at 1e19c79450. Only tests,
benchmarks and documentation changed between those revisions.
After one warmup per query per run, take seven samples for each query
in `filters`, `members` and `ranges`, and 101 in `nested`. Values are
pooled medians in milliseconds unless marked P95 (nearest rank).

| Workload and query | PG 19.0 | 2eda5e8eb2 | 3bdb601b5a |
| --- | ---: | ---: | ---: |
| filters, path count | 54.73 | 81.53 | 62.09 |
| filters, JSON_TABLE count | 149.40 | 176.08 | 149.82 |
| members, path with ordinality | 53.88 | 77.19 | 66.51 |
| members, paired functions | 55.62 | 80.57 | 70.62 |
| ranges, path count | 41.84 | 68.64 | 53.86 |
| ranges, JSON_TABLE count | 123.23 | 160.32 | 144.04 |
| ranges, JSON_TABLE first row | 114.79 | 3.90 | 3.92 |
| ranges, nested sum | 2.41 | 5.06 | 4.22 |
| nested, sum alone | 1.59 | 2.64 | 2.76 |
| nested, sum alone P95 | 2.20 | 3.65 | 3.86 |

The full path and JSON_TABLE filter scans took 23.8% and 14.9% less
time respectively than the starting build. The path count still took
13% longer than PostgreSQL. On this shared host the nested sum improved
in the mixed workload and regressed in isolation, including at P95.

Use `--workload wide --samples 51` to vary document size without changing
the number of rows or projected fields. The default 256 parents have
one child each. The control has empty padding strings and the wide
document has 16 KiB per parent (4 MiB total). Each query checks its
result, respectively 256, the pair (1, 1), and 65,792. The two runs
give 102 samples per cell.

| Median ms | PG 19.0 | 2eda5e8eb2 | 3bdb601b5a |
| --- | ---: | ---: | ---: |
| Empty padding, array length | 0.14 | 0.45 | 0.45 |
| Empty padding, nested first row | 0.31 | 0.58 | 0.58 |
| Empty padding, nested sum | 0.34 | 1.76 | 1.82 |
| Wide, array length | 0.95 | 1.23 | 1.25 |
| Wide, nested first row | 1.54 | 1.42 | 1.44 |
| Wide, nested sum | 1.57 | 2.71 | 2.59 |

The larger input added about 0.80 ms even for array length, which
reads the packed root count without expanding rows. In separate CPU
profiles of 180 wide queries each, `memmove` accounted for 75.4% of
user-mode samples for array length and 33.4% for nested sum. These
samples do not identify which copies could be avoided. The empty
padding control also shows a substantial cost for expanding 256 rows.
Both input copying and nested path evaluation need further work.

#### Sharing stored JSON fields

On an unprojected resident scan, 36c9151e55 shares the visible immutable
row with the decoder. Starting in 703cbd283a, a JSONB or JSONPath field
can retain that row if it occupies more than half of it. A checked range
limits reads to the field. A smaller field, a layout default or a field
in a transient buffer receives its own allocation. This avoids pinning
an unrelated wide column. The budget in c98d7d7f10 includes the retained
row, its reference counts and the potential text cache. Projected images
and merged updates still require materialization.

Use the preceding five workloads and sample counts with PostgreSQL
19.0, 4134986071 and c98d7d7f10 in that order and then in reverse. The
4134986071 executable was built at 3bdb601b5a. The intervening commit
only changed the benchmark and documentation. The [raw measurements](json-storage-samples.csv)
include 3,072 client timings per experiment. Filter on the candidate
revision and workload to separate the experiments. Values are pooled
medians in milliseconds or nearest-rank P95 where indicated.

| Query | PG 19.0 | 4134986071 | c98d7d7f10 |
| --- | ---: | ---: | ---: |
| Empty padding, array length | 0.153 | 0.465 | 0.447 |
| Empty padding, nested sum | 0.345 | 1.836 | 1.790 |
| Wide, array length | 0.988 | 1.266 | 0.436 |
| Wide, nested first row | 1.571 | 1.411 | 0.633 |
| Wide, nested sum | 1.638 | 2.650 | 1.848 |
| Wide, nested sum P95 | 2.159 | 3.649 | 3.728 |
| Isolated nested sum | 1.872 | 2.956 | 1.889 |
| Isolated nested sum P95 | 5.323 | 3.775 | 3.760 |
| Filtered path count | 53.846 | 64.888 | 67.424 |
| Filtered JSON_TABLE count | 143.156 | 149.709 | 167.963 |
| Path range count | 43.958 | 57.837 | 61.611 |
| JSON_TABLE range count | 127.953 | 143.076 | 149.862 |

Adding 4 MiB of unused padding no longer increased median array-length
time in this experiment. In 180 separate wide nested sums, `memmove`
accounted for 6.32% of user-mode CPU samples. For array length it was absent
from the report, which had just 25 samples and a 0.5% cutoff. The nested
sum still takes substantial time on small documents. Tail latency varied
and the full array counts were slower in this run, especially filtered
JSON_TABLE (+12.2%). The measurements do not establish a general speedup.

The second experiment repeated the same procedure after the SQL/JSON
format and nested error policy changes. This run used b9bcb40edb as
the candidate and remeasured both comparison servers.

| Query | PG 19.0 | 4134986071 | b9bcb40edb |
| --- | ---: | ---: | ---: |
| Empty padding, array length | 0.153 | 0.471 | 0.494 |
| Empty padding, nested sum | 0.374 | 1.845 | 1.924 |
| Wide, array length | 0.996 | 1.270 | 0.470 |
| Wide, nested first row | 1.617 | 1.458 | 0.653 |
| Wide, nested sum | 1.697 | 2.824 | 1.913 |
| Wide, nested sum P95 | 2.782 | 5.086 | 3.277 |
| Isolated nested sum | 1.942 | 2.942 | 1.784 |
| Isolated nested sum P95 | 2.487 | 5.017 | 2.520 |
| Filtered path count | 53.986 | 64.761 | 68.909 |
| Filtered JSON_TABLE count | 140.677 | 161.796 | 164.543 |
| Path with ordinality | 57.812 | 69.599 | 71.780 |
| Paired functions | 65.308 | 69.377 | 73.048 |
| Path range count | 42.421 | 55.572 | 70.352 |
| JSON_TABLE range count | 126.988 | 139.012 | 149.104 |

In both experiments the wide first row took about 55% less time.
Full counts regressed. In the second run the filtered JSON_TABLE
count took 1.7% longer and the filtered path count took 6.4% longer.
The largest change was the path range count (+26.6%). Individual
candidate timings for that query varied from 53 to 96 ms.

To check the range count separately, run the same script with
`--workload ranges --query path_range_all --samples 51`. Use PostgreSQL,
b9bcb40edb and 4134986071, then reverse the order. Each run checks
100,003 rows after expanding the overlapping ranges. The 306 additional
client timings are labeled `isolated-range` in the CSV.

| Isolated path count, ms | PG 19.0 | 4134986071 | b9bcb40edb |
| --- | ---: | ---: | ---: |
| Median | 41.789 | 54.115 | 56.481 |
| P95 | 60.236 | 66.224 | 85.437 |

The isolated median increased 4.4% and the tail also worsened. The
mixed workload overstated the change relative to this repeat. Both
builds still trail PostgreSQL on this query. A separate user-mode CPU
profile of 1,000 nested sums with empty padding found work in traversal,
column evaluation, memory copies and computing the retained text size.
Further work should measure these costs independently.

#### Packed member access and nested projection

A chain of successful object lookups can yield one scalar directly from
the current JSONB image. A final `[*]` on an array can yield children in
order with only the container position and an index range. Missing
members, implicit array unwrapping and steps after the wildcard continue
through the path interpreter. The scalar result still counts against the
statement budget. Each pull checks cancellation.

The first build (`a6afb20ef1`) still spent CPU time in the full visitor
on simple column expressions. SQL/JSON supplies an empty object even
when the query omits PASSING. Requiring the variables argument to be
absent excluded these calls. The subsequent build validates the packed
object before projecting. It keeps the variables intact for other paths.
An invalid variables argument still raises SQLSTATE 22023 even with
`silent` set to true.

Use `--workload projection --samples 31` with the benchmark above.
Two queries sum `id + n` for 4,096 output rows. One has 4,096 parents
with one child each. The other has one parent with 4,096 children. The
parent-only query sums `id` in the first document. These shapes also
differ in input size and the number of parent fields evaluated.

[Client timings](json-projection-samples.csv) use one connection and
logical CPU 3 with 64 KiB work_mem. Run PG 19.0, the starting build
(`86932cd0c2`, product code at `b9bcb40edb`) and the candidate in
order, then in reverse. Timings are pooled medians in milliseconds.
Each query has 62 observations per build in `projection`, 102 in `wide`
and the isolated range count, 202 in `nested`, and 14 in each of
`ranges`, `filters` and `members`. Every call checks its result.

| Query | PG 19.0 | 86932cd0c2 | 8f01e7e64a |
| --- | ---: | ---: | ---: |
| 4,096 parents, first row | 4.774 | 1.544 | 1.610 |
| 4,096 parents, nested sum | 5.334 | 18.956 | 14.711 |
| 4,096 parents, parent sum | 3.398 | 8.396 | 6.720 |
| One parent, nested sum | 4.233 | 9.350 | 7.755 |
| 256 parents, no padding, nested sum | 0.342 | 1.725 | 1.620 |
| 256 parents, 4 MiB padding, nested sum | 1.531 | 1.752 | 1.659 |
| 256 parents, isolated wide sum | 1.662 | 1.791 | 1.538 |
| JSON_TABLE range count | 132.914 | 143.000 | 105.629 |
| Path range count in mixed workload | 55.891 | 56.609 | 55.493 |
| Path range count in isolation | 41.873 | 56.076 | 61.839 |
| JSON_TABLE filtered count | 147.573 | 165.549 | 117.017 |
| Path filtered count | 53.630 | 71.574 | 66.022 |
| Path with ordinality | 48.384 | 65.934 | 69.602 |

The median for 4,096 nested opens fell 22.4%. Its nearest-rank P95
fell from 27.707 to 23.611 ms. With one parent the median fell 17.1%
but P95 increased from 12.774 to 13.853 ms. The first row and some
full scans also slowed down. In a separate user-mode CPU profile of
1,000 sums with 256 unpadded parents, the full path visitor and
interpreter initialization each fell below the 0.5% reporting threshold.
The profile now shows direct member lookup and row assembly. Each sum
returned 65,792.

Run the range count alone with
`--workload ranges --query path_range_all --samples 51`. Each execution produces 100,003 rows
before aggregation. It took 10.3% longer in isolation even though the
mixed workload median fell 2.0%. A profile of 14 full counts showed
time in lateral function execution, row assembly, cursor advancement
and text size accounting.

For the repeat, run the candidate, starting build and PostgreSQL, then
reverse the order. Use 101 samples per invocation for both `wide` and
the isolated range query. The CSV labels these runs `wide-repeat` and
`isolated-repeat`. Each cell below gives median / nearest-rank P95 in
milliseconds across 202 measurements.

| Query | PG 19.0 | 86932cd0c2 | 8f01e7e64a |
| --- | ---: | ---: | ---: |
| No padding, first row | 0.306 / 0.610 | 0.603 / 1.032 | 0.563 / 0.893 |
| No padding, nested sum | 0.335 / 0.672 | 1.873 / 3.753 | 1.469 / 2.575 |
| Wide, first row | 1.554 / 2.514 | 0.649 / 0.922 | 0.595 / 0.981 |
| Wide, nested sum | 1.598 / 2.357 | 1.889 / 3.129 | 1.485 / 2.500 |
| Path range count in isolation | 42.189 / 63.908 | 58.027 / 107.737 | 57.002 / 90.232 |

In the repeat, the isolated median fell 1.8%. The two runs disagree
on the direction of the change, and both builds remain slower than
PostgreSQL. The unpadded nested sum improved in both runs and still
took over four times as long as PostgreSQL in the repeat.

In the projection CSV, 21 of 35 workload and query combinations reached
at least 80% of PostgreSQL's speed by median elapsed time. These include
repeat runs, so the count describes this sample set only. The 4,096-parent
nested sum reached 36.3%. In the repeat runs the unpadded 256-parent sum
reached 22.8% and the isolated path range count reached 74.0%. Prioritize
nested expansion and keep investigating range scans. Track throughput,
concurrency and the remaining performance matrix separately.

### Nested JSON_TABLE and terminal JSONPath scans

The Release build at 4df843d02a prepares the column slots and sibling
branches once per scan. Exact integer member lookups and nested array
wildcards can use the packed document directly. Failed matches, coercions,
defaults and domains still use the SQL/JSON evaluator. Every pull checks
for cancellation. A terminal range resumes at its current index without
setting up the interpreter again for each sibling.

A CPU profile of 1,000 unpadded 256-parent sums in the starting build
showed repeated path projection, scan setup and text length accounting.
A profile of 14 range counts also showed lateral row assembly. Follow-up
profiles checked 400 sums over 16 distinct documents before and after
optimizing member lookup. The latter profile still showed row construction,
member projection and ordinary expression evaluation. These changes do
not introduce a second expression compiler.

[Raw client timings](json-nested-scan-samples.csv) use the pinned PG19
build (154617c64f, -O2) and two SeekDB Release builds. Each server and
the same psql client used logical CPU 3, loopback TCP, local storage and
64 KiB work_mem. Use the stream benchmark above. Run the candidate,
baseline and PostgreSQL in order and then in reverse. For each server run
the following workloads with the indicated number of measured samples.
The script checks every result and discards one warmup per query.

| Workload | Arguments |
| --- | --- |
| projection | `--workload projection --samples 31` |
| wide | `--workload wide --samples 101` |
| ranges | `--workload ranges --query path_range_all --samples 51` |
| batch | `--workload batch --samples 31` |
| controls | `--workload controls --samples 31` |
| tiny | `--workload projection --items 4 --samples 51` |

Each cell gives median / nearest-rank P95 in milliseconds across the two
runs. Relative speed divides the PG median by the candidate median.
The baseline executable has the same product sources as f52a5baae3.
The batch and control queries use the updated benchmark for all builds.

| Query | PG19 | f52a5baae3 | 4df843d02a | Relative speed |
| --- | ---: | ---: | ---: | ---: |
| 4,096 parents, one child each | 3.4740 / 5.350 | 13.5060 / 24.197 | 5.7155 / 7.781 | 60.8% |
| 4,096 parents, first row | 3.0325 / 4.857 | 1.4700 / 2.327 | 0.5060 / 0.654 | 599.3% |
| One parent, 4,096 children | 2.6065 / 4.599 | 7.0390 / 11.034 | 4.5395 / 6.368 | 57.4% |
| 4,096 parents, parent column only | 1.9560 / 3.498 | 5.9695 / 11.128 | 2.9105 / 3.861 | 67.2% |
| 256 parents, one child each | 0.4345 / 1.423 | 1.4885 / 2.169 | 0.9240 / 1.454 | 47.0% |
| 256 parents, 4 MiB unselected padding | 1.8080 / 5.212 | 1.5090 / 2.381 | 0.9645 / 1.451 | 187.5% |
| Isolated path range, 100,003 rows | 37.8530 / 51.607 | 56.9775 / 83.916 | 46.2965 / 72.724 | 81.8% |
| 16 documents of 256 parents | 2.7475 / 4.236 | 13.4225 / 15.940 | 5.8835 / 9.908 | 46.7% |
| Four parents, one child each | 0.1375 / 0.380 | 0.6140 / 0.808 | 0.6010 / 0.909 | 22.9% |
| Four parents, array length | 0.0830 / 0.170 | 0.4225 / 0.592 | 0.4105 / 0.575 | 20.2% |
| 4,096 parents, text cast and length | 8.3885 / 18.450 | 4.4020 / 8.161 | 4.5680 / 9.521 | 183.6% |
| 4,096 plain rows, sum | 0.5460 / 0.879 | 5.0685 / 9.491 | 4.7085 / 10.788 | 11.6% |

The 4,096-parent median fell 57.7% and the unpadded 256-parent median
fell 37.9%. Both still miss the 80% relative speed target. The isolated
range reached 81.8% by median. Its P95 still exceeded PostgreSQL's by
21.117 ms. A previous pass with the project regression suite running on
other CPUs also reached 81.1% by median, but the range P95 increased
from 67.845 to 81.518 ms in that pass. Tail improvement is inconclusive.
The table uses the separate run after the regression suite finished.
Earlier trials with the PG data directory on network storage are not
comparable to these local results.

Counting canonical bytes during encoding adds work. The text cast and
array length control took 3.8% longer than the baseline in this run.
It includes input retrieval and conversion. It does not measure write
throughput or the cost of maintaining an index.

The four-parent and array length queries show a substantial per-statement
cost. Sampling also found binding and planning work. The batch query
amortizes that cost across 16 documents, each with 256 parents and a
different ID range. It still misses the target. The ordinary sum also
includes a separate table scan, so its time cannot be subtracted from
JSON_TABLE to estimate the cost of JSON processing.

The new storage layout passed [crash recovery and a clean
restart](../../../tests/pgtest/cases/recovery/t/json_storage.test).
[GIN checks](../../../tests/pgtest/cases/index/t/jsonb_wide.test)
cross the 32-element boundary on update and rollback and probe a
multibyte key with both operator classes. Seeds 190731 and 194820 each
matched the pinned server over 1,542 statements. Both runs also passed
the scan identity and row count checks. The nine core JSON results
matched PG19 byte for byte. The original upstream schedule still passes
five of nine with no output changes from the baseline.

### Borrowed JSON_TABLE rows and object filters

At 20b623637b a row borrows its decoded JSONB node until the next pull.
A child cursor owns its input. Sibling branches retain their parent across
pulls. Closing the only child produces the outer row if the child was
empty. An experiment writing leaf columns directly into the output row
increased median CPU for the 16-document sum from 6.30 to 6.68 ms and was
removed. Neither the plan cache nor expression compilation changed.

A prepared JSON_TABLE column or nested path uses the single-key lookup
for one member and checked byte ranges in the path program for longer
chains. A terminal filter comparing a current object's member with a
literal can advance through siblings using the existing scalar comparator.
It emits the original match. An ambiguous result, missing key, implicit
array expansion or coercion falls back to the evaluator at that sibling.

#### Interleaved Release results

[Raw measurements](json-stream-comparison.json) cover the PG19 reference
154617c64f and three SeekDB Release binaries. The baseline r162 used
7489e40060. The intermediate r170 used 79542a8523 and the final r171 used
20b623637b. Subsequent changes affect only tests and evidence.
Use dedicated databases on local storage, loopback TCP, the same PG19
psql, UTF8, and CPU 3 for servers and client. The checked fixtures use
64 KiB work_mem. No other session may be using any of the SeekDB servers.

```sh
taskset -c 3 python3 tests/pg_regress/json_stream_compare.py --psql "$PG/psql" \
  --server r162 "$OLD_PID" "$OLD_DSN" --server r170 "$MID_PID" "$MID_DSN" \
  --server r171 "$NEW_PID" "$NEW_DSN" --server pg "$POSTMASTER_PID" "$PG_DSN" \
  --rounds 20 --workloads controls chained projection batch
```

Restart all four servers, reverse both lists and repeat. For each query
discard one warmup per server and visit all four servers in forward and
reverse order in each round. Each measurement checks its result. The
table reports median elapsed milliseconds across 80 observations per
build, including psql round trips. Relative speed divides the PG median
by the final median. These are individual single-session tests on a
shared host. Scheduling noise was substantial, especially for short
statements. Results from different runs are not interchangeable.

| Workload | Baseline | Final | PG19 | Relative speed |
| --- | ---: | ---: | ---: | ---: |
| 4096 order IDs through two fields | 5.555 | 3.514 | 2.385 | 67.9% |
| 4096 orders with nested lines and prices | 12.979 | 6.760 | 4.262 | 63.0% |
| JSONPath half matched, count | 4.318 | 3.446 | 2.493 | 72.4% |
| JSON_TABLE half matched, sum | 8.693 | 5.572 | 3.720 | 66.8% |
| JSONPath no matches | 3.987 | 2.896 | 2.138 | 73.8% |
| JSON_TABLE no matches | 4.082 | 2.793 | 1.682 | 60.2% |
| 4096 parents, first row | 0.755 | 0.723 | 3.068 | 424.4% |
| 4096 parents, one child each | 6.339 | 6.255 | 3.656 | 58.5% |
| Parent column only | 3.515 | 3.269 | 2.148 | 65.7% |
| One parent with 4096 children | 6.205 | 5.568 | 3.048 | 54.7% |
| 16 documents of 256 parents | 7.108 | 6.918 | 3.242 | 46.9% |
| Stored array length | 0.496 | 0.500 | 0.255 | 50.9% |
| Text cast and array length | 5.554 | 5.526 | 7.444 | 134.7% |
| Plain sum control | 6.109 | 6.101 | 0.603 | 9.9% |

Nested line extraction reduced median CPU from 12.325 to 6.282 ms
and P95 elapsed from 21.855 to 10.280 ms. PostgreSQL's P95 was 7.491 ms.
The 16-document case remains below the 80% target. The ordinary sum
includes a separate scan and cannot be subtracted from JSON_TABLE.
The results do not establish an improvement for stored array length or
a consistent gain for casting. The latter's elapsed P95 increased from
8.683 to 8.842 ms.

#### Allocations and index maintenance

The numeric writer now shifts the decimal point across two borrowed
digit slices. For an isolated call to jsonb::encode on an array of 100000
copies of 1234, a System allocator counter recorded 100053 allocation or
reallocation calls before and 53 after. Results for -0.00123e+5 were
identical and for 1234.500 they were 100054 and 54. Construct the input
before resetting the counter and read it before converting the result to
text. Separately, 12870 numbers in 258 arrays matched PG19 byte for byte,
including positive and negative shifts, zero and trailing fractional zeroes.

GIN extraction uses the workspace smallvec library. A token holds up
to 16 bytes inline and the traversal stack holds three frames inline.
The witness retains its existing 64-byte bound. All are invocation-local.
Longer tokens and deeper stacks can allocate. No index layout changed.

For the extraction experiment, pre-encode rows 1 through 1000 from
json_gin_bench.py, cycle through those images 1000 times, and invoke
Class::visit with cover enabled. Pass each key's byte slice or hash and
the optional witness through std::hint::black_box. Check ten million
ops or five million path_ops entries. Compare 77145a2dbe and 79542a8523
using optimized builds on CPU 7, four ABBA rounds, with an independent
allocation-counting run. The two classes together used median process
user CPU of 1.552 and 1.242 seconds respectively across the two builds.
The shallow input triggered 13990000 and 3990000 visitor allocation
calls before and zero in both after. This excludes the row codec,
posting storage and the remainder of index construction.

For each class copy the stopped, unindexed million-row fixture before
each build. Use the build, read, write, maintain and concurrent phases
of json_gin_bench.py. Times below are single observations in milliseconds
on CPUs 2–5. The last three columns use 1000-row committed operations
on the final build. See the raw measurements for WAL and the intermediate
build. These samples do not establish a sustained throughput gain.

| Class | Build before inline storage | Final build | Insert | Update | Delete |
| --- | ---: | ---: | ---: | ---: | ---: |
| jsonb_ops | 26472 | 23971 | 24.558 | 38.134 | 23.172 |
| jsonb_path_ops | 14852 | 12350 | 24.690 | 25.607 | 16.054 |

Reported sizes remained 124466694 and 74602295 bytes. Both classes
passed complete ID checks after restart, rollback and snapshot visibility
checks, and four clients with 250 requests each. The same checks ran
before and after the numeric change.

#### Verification

20b623637b passed 25 internal Rust tests, the focused seven cases,
169 integration cases, all nine adapted core suites, 480 SQL comparisons
and both 1542-statement differential seeds 190731 and 194820.
Clippy completed with existing warnings and the architecture check
passed. Two mutations were detected, returning a compared field instead
of its object and retaining the sign of negative zero. Restored sources
passed the Rust tests. The local Linux seekdb_test replay passed 26 of
26 JSON scenarios including pg149–154 and pg155. Its only failure in
31 selected cases was the pre-existing pg024 trigger snapshot case.
All 31 output files matched the earlier baseline. No downstream JSON
assertions need changes. External pipeline and maintainer review remain
pending. This run does not certify the unmodified upstream schedule.

### Bounded JSON batches in lateral joins

For a bare count over one parameterized JSON function, 8b9f1205f6 feeds
the existing counting aggregate directly. The path cursor still visits
each matching item, including duplicates, but does not construct an
outgoing JSONB value. JSON_TABLE produces and validates columns even if
the caller discards them. Explicit error policies and defaults still
complete before publishing a row. A join predicate, outer join, zipped
member, scan ordinality or computed count input disqualifies this shortcut.

For a projected aggregate input, 533d509b48 retains the left tuple once
and stores at most 64 right rows in a contiguous buffer. The existing
projection reads slots from the two slices after the batch completes.
This keeps errors from the producing function ahead of errors from the
projection in the same batch. The join and projection track their own
row counts and elapsed times. The buffer is local to one pull. This
work leaves plan caching and expression compilation unchanged.

The streaming row cursor checks cancellation at entry, every 64 traversal
steps and during wide column lists. Rejected siblings have their own
checks. With a single nested branch, cb006d310f clears the whole child
range for an empty array and evaluates a singleton leaf directly with
ordinality one. Other arrays keep a resumable cursor. In ae6b8325d6
a terminal comparison retains byte ranges for up to two member names.
Longer chains use the original walker. An ambiguous match falls back
at the same array element so a lax expansion cannot lose a match.

#### Reproducing the Release comparison

[Raw CPU and elapsed milliseconds](json-lateral-batches.json) include
six starts per workload on Linux. Use three local servers on the same
CPU with the PG19 reference 154617c64f, the same client and database
settings as the preceding interleaved comparison, and 64 KiB work_mem.
Use one connection per server. Start fresh servers for each command.
Run both groups in all six server orders. For labels A (r171), B (r180)
and P (pg) the sequence was ABP, PBA, BAP, PAB, APB and BPA. Reverse
the workload order on even runs. This balances which server has
consecutive samples at the forward and reverse boundary.

```bash
servers=(--server r171 "$OLD_PID" "$OLD_DSN" --server r180 "$NEW_PID" "$NEW_DSN" --server pg "$POSTMASTER_PID" "$PG_DSN")
taskset -c 3 python3 tests/pg_regress/json_stream_compare.py --psql "$PG/psql" "${servers[@]}" \
  --rounds 20 --workloads controls chained projection batch
taskset -c 3 python3 tests/pg_regress/json_stream_compare.py --psql "$PG/psql" "${servers[@]}" \
  --rounds 8 --workloads filters ranges
```

Each statement has one checked warmup followed by forward and reverse
visits in every round. The first four groups provide 240 samples per
server per query. The remaining two provide 96, using 100000 items for
the scalar arrays. The nested wide control always uses 256 parents.
The additional `pairs` arrays repeat the latter two workloads with just
the two SeekDB versions in both orders and 16 rounds, giving 64 samples
per query. Python times each round trip through an open psql process
with `perf_counter_ns`. The CPU arrays measure changes in per-thread Linux
scheduler run time.

The table shows median round-trip milliseconds. The baseline is
20b623637b and the new measurement is ae6b8325d6. Relative speed is
the PG19 median divided by the new median. The last column is the
change in elapsed time from baseline. The ordinary sum is a non-JSON
control and includes a separate table scan.

| Query | Baseline | New | PG19 | Relative speed | Elapsed change |
| --- | ---: | ---: | ---: | ---: | ---: |
| `controls-cast` | 6.626 | 6.520 | 8.398 | 128.8% | -1.6% |
| `controls-sum` | 6.233 | 6.225 | 0.647 | 10.4% | -0.1% |
| `chained-order_ids` | 3.771 | 2.792 | 2.821 | 101.0% | -26.0% |
| `chained-order_lines` | 7.501 | 5.993 | 4.678 | 78.1% | -20.1% |
| `chained-orders_half` | 3.027 | 1.874 | 2.526 | 134.8% | -38.1% |
| `chained-order_sum_half` | 3.949 | 2.944 | 2.723 | 92.5% | -25.4% |
| `chained-orders_none` | 1.696 | 1.532 | 1.207 | 78.8% | -9.7% |
| `chained-order_sum_none` | 1.828 | 1.624 | 1.236 | 76.1% | -11.2% |
| `projection-small_length` | 0.624 | 0.627 | 0.350 | 55.9% | +0.4% |
| `projection-small_first` | 0.851 | 0.861 | 3.926 | 456.1% | +1.2% |
| `projection-small_sum` | 7.557 | 6.192 | 4.981 | 80.4% | -18.1% |
| `projection-parent_sum` | 3.554 | 2.484 | 2.541 | 102.3% | -30.1% |
| `projection-children_sum` | 6.439 | 5.555 | 3.623 | 65.2% | -13.7% |
| `batch-batch_sum` | 7.393 | 5.666 | 3.612 | 63.8% | -23.4% |
| `filters-table_first` | 1.325 | 1.420 | 157.450 | 11090.6% | +7.2% |
| `filters-table_filter_first` | 1.359 | 1.407 | 177.284 | 12602.4% | +3.5% |
| `filters-path_target_first` | 1.307 | 1.332 | 17.790 | 1336.1% | +1.9% |
| `filters-path_lateral_first` | 1.415 | 1.478 | 59.927 | 4053.6% | +4.5% |
| `filters-table_filter_all` | 82.502 | 31.588 | 178.812 | 566.1% | -61.7% |
| `filters-path_lateral_all` | 86.503 | 20.995 | 62.210 | 296.3% | -75.7% |
| `ranges-table_range_first` | 1.383 | 1.453 | 161.576 | 11122.4% | +5.1% |
| `ranges-path_range_first` | 1.490 | 1.568 | 43.139 | 2751.4% | +5.2% |
| `ranges-table_range_all` | 66.936 | 22.039 | 145.804 | 661.6% | -67.1% |
| `ranges-path_range_all` | 75.096 | 8.633 | 58.072 | 672.7% | -88.5% |
| `ranges-nested_sum` | 2.569 | 2.385 | 2.429 | 101.9% | -7.2% |

Counting a filtered 100000-item array reduced median latency by 61.7%
for JSON_TABLE and 75.7% for jsonb_path_query. A range with repeated
subscripts reduced it by 67.1% and 88.5% respectively. These figures
cover the entire statement with a small work_mem. They do not isolate
the cost of matching a single item.

All six large first-row queries were still faster than PG19. Their
medians increased by 0.025 to 0.095 ms against the earlier SeekDB
build. With just the two SeekDB builds, the differences ranged from
−0.001 to +0.022 ms. The first two three-server orders put the new
build in the middle on every pass. Changing that position reversed the
direction of the difference for some queries. The table includes all
six orders. No consistent first-row improvement is claimed.

Eighteen of 24 JSON statements reached 80% of PG19 throughput by the
median ratio. This is an unweighted count over this fixture set, which
includes seven first-row tests. It does not estimate the share of a
production workload. At the same 4096 nested rows, one child per parent
reached 80.4%, one parent with 4096 children reached 65.2%, and 16
documents with 256 parents each reached 63.8%. Chained line extraction
and the two empty filters reached 76.1% to 78.8%. Stored array length
remained at 55.9%. All six are open performance gaps.

The host was shared. The nearest-rank P95 of the 16-document sum was
24.183 ms on the baseline, 8.910 ms on the new build and 6.042 ms on
PG19. The JSON_TABLE filter count had a P95 of 106.999 ms on the new
build, over three times its median. These samples do not establish a
latency bound.

#### Validation and remaining gaps

The final source c3e746c753 replaces the manual slice byte calculation
with `size_of_val`. The optimized executable's .text section matched
ae6b8325d6 byte for byte. The 26 Rust tests passed. Clippy completed
with existing warnings and the workspace architecture check passed.
The Release builds passed the nine adapted core suites, seven focused
pgtest cases, 169 integration cases and a separate selection of 106
function, lateral, ordinality and aggregate cases. Case selections can
overlap. The original upstream schedule was not rerun in this batch.

Both PG19 differential seeds (190731 and 194820) matched all 3084
statements, including the JSON_TABLE scan identity and execution count
checks. A 480-query matrix matched. Another 133 queries with seed
3102027 matched 249 output rows across eleven documents of 0 to 1025
parents. The fixtures mixed singleton and empty arrays, scalar and array
coercions, invalid integers, nulls, sibling branches and grouped sums.
The committed cases include boundary offsets, rescans, a conversion
failure after 1024 matches, empty keys and multibyte names.

Both a table count and a long rejecting path scan hit SQLSTATE 57014
under a 2 ms timeout. After a failed statement the transaction reported
25P02. Rolling back to a savepoint restored the expected counts of
100000 and 1. A mutation dropping the last match of a short batch failed
the cursor test. Removing empty-branch clearing leaked a previous child
into a null-extended row and failed pgtest. Both changes were reverted
before the final checks.

The local Linux seekdb_test replay passed all 26 JSON cases and 30 of
31 selected cases in total. The existing pg024 trigger snapshot failure
remained. All 31 output files matched the previous baseline and the
JSON assertions still apply. External pipeline and maintainer verification
remain pending. These single-client results do not establish concurrent
throughput, GIN performance or full upstream compatibility.

### Contiguous projected input for scalar aggregates

At 27876287ee the aggregate consumes up to 64 projected rows per pull
from one vector of slots. This applies to an ungrouped, non-hashed
aggregate over a projection of the unqualified JSON join described
above. Queries requiring row-by-row diagnostics keep the ordinary
execution path. Projection still finishes the batch before the first
aggregate transition. The expression workspace writes computed values
relative to the start of each row. The aggregate uses the existing
transition and finalization logic, including for empty input.

At the start of each probe the executor compares every projected slot
with the corresponding function column after the outer tuple. If they
all match, the scan populates the aggregate buffer directly. Otherwise
a separate buffer holds the right-hand input during projection. Both
buffers discard payloads after consumption. A reservation accounts for
any empty capacity retained across pulls. If the statement has
insufficient room, the executor frees the buffer. Nothing survives the
scan. Plan caching and expression compilation are unchanged.

#### Allocation experiment

[Measurements and allocation counters](json-projected-aggregates.json)
compare c3e746c753 (r181) with 27876287ee (r188). Separate instrumented
Release binaries wrapped the server's jemalloc allocator. Per-thread
counters recorded allocation, zeroed allocation and reallocation calls
and the requested size, including the entire new size for reallocations.
The byte totals measure allocation traffic, not peak memory.

Create the projection, chained and batch fixtures once per workload,
commit them, and run each statement from a fresh client connection
5, 15 and 25 times with 64 KiB work_mem. Verify every answer. The
table subtracts the 15-execution connection total from the 25-execution
total and divides by ten to remove connection startup. The shorter
run is included for comparison. The path count is an unaffected control.

| Query | Calls before | Calls after | Reduction | Bytes before | Bytes after |
| --- | ---: | ---: | ---: | ---: | ---: |
| `small_sum` | 5277 | 488 | 90.8% | 729326 | 62438 |
| `parent_sum` | 5082 | 351 | 93.1% | 520354 | 44026 |
| `children_sum` | 5279 | 490 | 90.7% | 730156 | 63268 |
| `order_lines` | 5285 | 496 | 90.6% | 730087 | 63199 |
| `orders_half` | 348 | 348 | 0.0% | 45308 | 45308 |
| `batch_sum` | 5579 | 790 | 85.8% | 766523 | 99635 |

#### Release timings

Use the first comparison command in the preceding section with r181
and r188 as the two SeekDB labels and the same PG19 reference. Run all
six permutations with 20 forward and reverse rounds. Each of the 14
statements has 240 checked measurements per server after warmup.
Instrumentation was disabled during timing. The first three numeric
columns show median round-trip milliseconds. Speed divides the PG19
median by the new median. The last two columns show the change from
the SeekDB baseline in median elapsed time and median server CPU time.

| Query | Before | After | PG19 | Speed | Elapsed change | CPU change |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `controls-cast` | 5.793 | 5.974 | 8.221 | 137.6% | +3.1% | +2.2% |
| `controls-sum` | 8.032 | 7.767 | 0.698 | 9.0% | -3.3% | -5.4% |
| `chained-order_ids` | 3.388 | 3.025 | 3.567 | 117.9% | -10.7% | -11.4% |
| `chained-order_lines` | 6.627 | 6.244 | 5.264 | 84.3% | -5.8% | -7.6% |
| `chained-orders_half` | 2.080 | 1.999 | 2.745 | 137.3% | -3.9% | -1.4% |
| `chained-order_sum_half` | 2.956 | 2.819 | 2.751 | 97.6% | -4.6% | -9.8% |
| `chained-orders_none` | 1.607 | 1.602 | 1.315 | 82.1% | -0.3% | -0.8% |
| `chained-order_sum_none` | 1.855 | 1.933 | 1.356 | 70.1% | +4.2% | +5.1% |
| `projection-small_length` | 0.584 | 0.579 | 0.333 | 57.4% | -0.9% | -0.0% |
| `projection-small_first` | 0.975 | 0.903 | 4.782 | 529.5% | -7.4% | -7.8% |
| `projection-small_sum` | 5.800 | 5.542 | 4.626 | 83.5% | -4.4% | -9.3% |
| `projection-parent_sum` | 2.775 | 2.368 | 3.142 | 132.7% | -14.6% | -21.2% |
| `projection-children_sum` | 6.195 | 5.495 | 4.295 | 78.2% | -11.3% | -11.7% |
| `batch-batch_sum` | 5.639 | 5.361 | 3.730 | 69.6% | -4.9% | -5.2% |

The 4096-child sum reduced median elapsed time by 11.3% and reached
78.2% of PG19. The 16-document sum reduced allocation calls by 85.8%
but elapsed time by only 4.9%. Its P95 rose from 9.517 to 9.979 ms.
A separate 997 Hz user CPU profile of 900 executions sampled table
row generation, memory moves and member lookup at 7.20%, 6.76% and
5.54% respectively. The flat profile cannot attribute all memory moves
to JSON code. The empty JSON_TABLE filter regressed by 4.2% and array
length remains below target. The shared host had substantial scheduling
noise. These trials only cover the four listed workload groups.

#### Validation

PostgreSQL 19 and SeekDB agreed on column reordering, outer values,
repeated fields, an empty input and division by zero on row 65. A
mutation accepting out-of-order forwarding changed the result from
(12, 9) to (9, 12) and failed the new pgtest. After restoring the
source, the rebuilt binary passed all nine adapted core suites, the
seven focused cases and the 480-query comparison. A prepared aggregate
over 100000 items at 64 KiB work_mem matched PG19 before and after
a 2 ms timeout, including SQLSTATE 57014, failed transaction status
25P02 and recovery through a savepoint.

The final code passed 26 Rust tests, the separate 169 and 106 pgtest
selections, both PG19 differential seeds (3084 statements), 133 mixed
queries, scan counts and architecture checks. Clippy completed with
existing warnings. All 31 local Linux seekdb_test outputs matched
baseline, including the existing pg024 trigger snapshot failure.
All 26 JSON cases passed without assertion changes. External pipeline
and maintainer verification remain pending.

### JSON_TABLE array scans and mixed columns

At a722a747a8 a terminal wildcard over an actual JSONB array leaves the
scan with the document owner, array position, remaining range and path
budget. A pull borrows the array once. Each child advances the range
only when needed. Descending into another array, switching siblings
and stopping at a batch limit all preserve the next position. Streaming,
single-row and complete evaluation share the same row visitor. Explicit
error policies still finish evaluation before exposing results where
required. Cancellation covers empty branches as well as returned rows.

An exact path can project an integer, boolean, string or JSON null
directly. Boolean EXISTS returns true even for JSON null. Only a missing
object member in lax mode with an applicable empty policy can take the
empty shortcut. Strict errors, defaults on missing values, domains,
coercions and array unwrapping use the SQL/JSON evaluator. JSONB looks
up members sequentially in objects of up to four keys and by binary
search in larger objects. The scan has no persistent cache.

#### Release comparison

[All CPU and elapsed samples](json-table-array-batches.json) compare
27876287ee, a722a747a8 and PG19 154617c64f on a shared Linux host.
Use the earlier json_stream_compare.py command with
`--workloads controls chained projection batch typed --rounds 20`.
Bind all three servers and their clients to the same logical CPU
with taskset. Run all six permutations of the server order, reversing
workload order on even runs. Each query has 240 checked samples per
server after warmup, with 64 KiB work_mem and a single client per server.
The typed fixture contains 4096 events, each with an integer ID, text
label and boolean flag. Every third event includes an extra field set
to JSON null. The other events omit that field.

Medians and P95 are round-trip milliseconds. Speed is PG19 median
divided by the new median. The two change columns compare elapsed and
server CPU medians with the old SeekDB build. Other jobs ran on this
machine, including validation on other CPUs. Compare within this table.

| Query | Before | After | PG19 | Speed | Elapsed change | CPU change | P95 before | P95 after |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `controls-cast` | 7.346 | 7.032 | 8.806 | 125.2% | -4.3% | +0.8% | 15.505 | 15.659 |
| `controls-sum` | 6.982 | 6.756 | 0.682 | 10.1% | -3.2% | -1.3% | 17.146 | 15.642 |
| `chained-order_ids` | 3.203 | 2.771 | 3.893 | 140.5% | -13.5% | -14.7% | 10.955 | 8.138 |
| `chained-order_lines` | 8.336 | 7.641 | 7.048 | 92.2% | -8.3% | -9.0% | 14.350 | 13.294 |
| `chained-orders_half` | 2.627 | 2.446 | 3.482 | 142.4% | -6.9% | -7.8% | 3.923 | 4.320 |
| `chained-order_sum_half` | 3.380 | 3.246 | 3.472 | 107.0% | -4.0% | -3.7% | 6.410 | 6.103 |
| `chained-orders_none` | 1.901 | 1.778 | 1.722 | 96.8% | -6.4% | -5.4% | 3.891 | 3.703 |
| `chained-order_sum_none` | 2.100 | 2.042 | 1.581 | 77.4% | -2.8% | -2.8% | 4.361 | 4.200 |
| `projection-small_length` | 0.629 | 0.621 | 0.379 | 61.1% | -1.4% | -1.8% | 1.276 | 1.121 |
| `projection-small_first` | 1.006 | 0.919 | 4.480 | 487.3% | -8.6% | -12.4% | 2.492 | 1.658 |
| `projection-small_sum` | 6.893 | 6.309 | 5.759 | 91.3% | -8.5% | -8.7% | 9.502 | 7.824 |
| `projection-parent_sum` | 2.721 | 2.326 | 3.360 | 144.5% | -14.5% | -14.7% | 3.492 | 2.894 |
| `projection-children_sum` | 6.090 | 5.809 | 4.612 | 79.4% | -4.6% | -5.5% | 8.012 | 7.225 |
| `batch-batch_sum` | 5.451 | 4.979 | 3.914 | 78.6% | -8.7% | -9.2% | 8.750 | 9.372 |
| `typed-attributes` | 14.757 | 7.378 | 4.837 | 65.6% | -50.0% | -51.5% | 77.329 | 43.646 |
| `typed-optional` | 11.614 | 4.595 | 3.574 | 77.8% | -60.4% | -60.6% | 17.164 | 6.888 |

The mixed-column median fell 50.0% and the optional-field median fell
60.4%. Both still trail the 80% goal. Large child arrays and the
16-document sum reached 79.4% and 78.6% of PG19 respectively. The
multi-document P95 rose 7.1%. The half-match path count and cast
control also had higher P95. The two controls and array length do
not use the new table visitor. The plain SQL sum remains a separate
performance gap. Plan caching and general expression compilation
were outside this change.

#### Validation

The [streaming case](../../../tests/pgtest/cases/dml/t/sql_json_table_stream.test)
covers batch boundaries, null extension, Unicode, escaped strings,
strict EXISTS and an empty default. A further 90 generated SQL
statements (seed 20270102) compared 5286 rows of mixed typed values
and presence flags with PG19. The 100000-item prepared aggregate
matched PG19 across cancellation (57014), failed transaction state
(25P02) and savepoint recovery. Replacing the short object equality
test with a length-only comparison in an isolated copy failed the new
member lookup test.

The Release build passed all nine adapted core suites, the 7, 169 and
106 case pgtest selections, 480 matrix queries, 133 mixed nested queries
and 3084 PG19 differential statements. All 27 Rust tests passed.
Architecture checks passed and Clippy completed with existing warnings.
All 26 local Linux seekdb_test JSON cases passed. The complete 31-case
selection matched previous outputs, including the pg024 trigger
snapshot failure. The JSON assertions still apply unchanged. External
pipeline and maintainer verification remain pending.

### Projected JSON reads from storage

The scan changes in 00c4fa5fbd retain immutable resident versions for
immediate decoding. The layout reader selects columns in place. Raw
iterators and byte callbacks still receive projected images. Patched
versions, deltas and disk rows keep their existing projection paths.
A JSONB or JSONPath field may retain a row only when it occupies more
than half of that row. This bounds retention of unrelated data.
Rendering a packed JSONB scalar for a numeric cast is unnecessary.
At b6264047cb integer spellings that fit in i64 use the checked integer
converter. Other numeric spellings keep the decimal conversion rules.

The JSON row source at 1a4fac45fe propagates the union of its function
arguments, outer result expressions and filter inputs through a direct
table scan. The SQL reader keeps both system slots so the right side
starts at the same position. Joins with a correlated parent, index
rechecks or intervening layout changes retain the existing behavior.
These changes require no new resident cache.

#### Release comparison

[Raw CPU and elapsed samples](json-storage-projection.json) compare
a722a747a8 (r194), 1a4fac45fe (r197) and PG19 154617c64f (pg).
Build SeekDB with `cargo build --release --locked --offline -p server --bin seekdb`.
PostgreSQL used the optimized build without ICU, zlib or readline and
12 MiB shared buffers. The host was shared Linux on an Intel Xeon
Platinum 8369B. Each server used a fresh working directory or an
isolated database, loopback TCP and a single PG19 psql client. Run
each group separately on freshly started servers. Use CPUs 8–13 for
the servers and clients, and CPU 7 for each SQL serving thread. Other
builds and regression jobs ran on the same host.

```sh
taskset -c 8-13 python3 tests/pg_regress/json_stream_compare.py \
  --psql "$PG/psql" --sql-cpu 7 --rounds 20 --workloads "$group" \
  --server r194 "$OLD_PID" "$OLD_DSN" --server r197 "$NEW_PID" "$NEW_DSN" \
  --server pg "$POSTMASTER_PID" "$PG_DSN"
```

Run all six permutations of the server arguments. Each group commits
the fixtures before measurement and drops them after the run. Use
dedicated test databases. The [generator](../../../tests/pg_regress/json_stream_bench.py)
sets the row count and SQL. Each query runs once for warmup, then once
in each direction per round with 64 KiB work_mem. Check every sum. For
each query and server, report the median and nearest-rank P95 over
240 round trips in milliseconds. Speed divides the PG median by the
new median. CPU change compares median SQL thread CPU time.

The `isolated` group creates one table with eight rows, each containing a
JSONB document with 1 MiB of repeated padding. The `committed` group
creates four tables in one transaction. The large table has the same
eight documents. The unused table moves the padding to an unreferenced
column. The small and many tables contain 8 and 2048 unpadded rows.
ID reads provide a scan control. The other queries sum the same
integers via a member lookup, stored path, constant path or JSON_TABLE.

| Query | Before | After | PG19 | Speed | Elapsed change | CPU change | Old P95 | New P95 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `isolated-large_id` | 0.552 | 0.549 | 0.271 | 49.4% | -0.6% | +2.7% | 0.927 | 0.866 |
| `isolated-large_member` | 3.656 | 1.137 | 2.456 | 216.1% | -68.9% | -72.6% | 4.726 | 1.754 |
| `isolated-large_stored` | 3.568 | 1.134 | 2.466 | 217.5% | -68.2% | -72.6% | 7.161 | 2.803 |
| `isolated-large_constant` | 3.796 | 1.239 | 2.528 | 204.1% | -67.4% | -71.4% | 6.017 | 2.226 |
| `isolated-large_table` | 1.008 | 1.031 | 3.032 | 294.0% | +2.3% | +4.4% | 3.045 | 3.588 |
| `committed-small_id` | 0.904 | 0.961 | 0.474 | 49.3% | +6.2% | -0.1% | 13.334 | 11.601 |
| `committed-small_member` | 1.300 | 1.231 | 0.560 | 45.5% | -5.3% | +4.3% | 13.654 | 13.995 |
| `committed-small_stored` | 1.223 | 1.179 | 0.467 | 39.6% | -3.6% | -2.3% | 12.094 | 10.779 |
| `committed-small_constant` | 0.937 | 0.973 | 0.404 | 41.5% | +3.8% | +2.2% | 9.392 | 6.987 |
| `committed-small_table` | 0.893 | 0.908 | 0.464 | 51.1% | +1.6% | -0.2% | 5.293 | 4.525 |
| `committed-large_id` | 0.632 | 0.622 | 0.293 | 47.2% | -1.7% | +2.9% | 7.403 | 5.922 |
| `committed-large_member` | 6.768 | 6.762 | 2.637 | 39.0% | -0.1% | +0.6% | 15.027 | 15.621 |
| `committed-large_stored` | 6.739 | 6.841 | 2.633 | 38.5% | +1.5% | +1.7% | 13.071 | 10.989 |
| `committed-large_constant` | 6.690 | 6.696 | 2.626 | 39.2% | +0.1% | +1.6% | 11.528 | 11.843 |
| `committed-large_table` | 6.538 | 6.512 | 3.047 | 46.8% | -0.4% | +0.5% | 8.072 | 7.924 |
| `committed-unused_id` | 0.593 | 0.607 | 0.284 | 46.8% | +2.4% | +2.8% | 0.880 | 1.007 |
| `committed-unused_member` | 0.873 | 0.868 | 0.329 | 37.9% | -0.5% | -0.1% | 1.662 | 1.599 |
| `committed-unused_stored` | 0.793 | 0.813 | 0.338 | 41.6% | +2.6% | +0.7% | 1.744 | 1.694 |
| `committed-unused_constant` | 0.844 | 0.812 | 0.357 | 44.0% | -3.8% | -3.2% | 1.608 | 1.566 |
| `committed-unused_table` | 6.443 | 1.194 | 0.627 | 52.5% | -81.5% | -85.0% | 11.112 | 3.638 |
| `committed-many_id` | 4.371 | 4.141 | 0.591 | 14.3% | -5.3% | -9.5% | 8.865 | 9.852 |
| `committed-many_member` | 6.616 | 6.429 | 1.007 | 15.7% | -2.8% | -1.2% | 9.780 | 9.435 |
| `committed-many_stored` | 9.766 | 8.065 | 1.545 | 19.2% | -17.4% | -17.9% | 13.787 | 10.986 |
| `committed-many_constant` | 9.803 | 7.917 | 1.541 | 19.5% | -19.2% | -21.9% | 21.071 | 18.189 |
| `committed-many_table` | 12.473 | 10.572 | 2.530 | 23.9% | -15.2% | -17.0% | 22.324 | 17.104 |

The isolated stored-path query fell from 3.568 to 1.134 ms. The same
query on the larger fixture took 6.841 ms versus 2.633 ms in PG19.
A separate CPU profile on 00c4fa5fbd found SSTable block reads in
the larger fixture. Copying accounted for 37.44% of 796 samples,
CRC32C for 17.46% and clearing memory for 10.30%. Table size and
flush timing affect the read path. Neither group forces a storage tier.
Investigate the overflow read buffer and row assembly while preserving
block integrity checks. Keep the two populations separate.

Pruning the unused large field reduced JSON_TABLE time by 81.5%.
Reading the large field itself changed by less than 1% in the mixed
fixture. Small control queries were noisy. The 2048-row stored-path
query improved 17.4% and still reached only 19.2% of PG19. The ID
control reached 14.3%. Investigate per-row scan and conversion costs
separately. The broad 80% goal remains open.

#### Verification

The [storage case](../../../tests/pgtest/cases/dml/t/json_storage_hold.test)
covers preexisting rows after adding a column, writer IDs, a scan over
an overlay page boundary, updates, deletion, savepoint recovery and
lateral inputs. Omitting function dependencies changed a sum from
10870 to NULL. Removing raw projection failed the engine lifecycle
test that alternates callback and iterator reads. Both tests passed
after restoration.

The [cast case](../../../tests/pgtest/cases/dml/t/jsonb_scalar_casts.test)
covers integer limits, ties, nonnumeric values and overflow. A further
1477 PG19 comparisons (seed 20270103) checked results and SQLSTATE
for 211 inputs and seven types. Another 288 queries (seed 20270104)
combined twelve column orders with filters, system columns, PASSING,
stored paths and aggregates. Both comparisons matched.

The same case checks prepared rescans of two partitions after dropping
one column and adding a default path. The aggregate over the second
partition changed from 7830 to 15660 after rollback to a savepoint,
matching PostgreSQL 19. The baseline and final binaries passed.

Release CI passed all 115 core cases. All nine adapted JSON cases also matched the
pinned PG19 outputs. The 7, 169 and 106 case pgtest selections, 480
matrix queries, 3084 differential statements, mixed column checks,
timeout and savepoint tests passed. The storage and transaction
changes passed 126 internal tests. The final build passed 27 JSON and
executor tests. Architecture checks passed. Clippy completed with
existing warnings.

All 26 local Linux seekdb_test JSON cases passed. The 31-case selection
matched the earlier output, including the pg024 trigger snapshot failure.
The JSON assertions apply unchanged because the projection preserves
values and metadata. External pipeline verification remains pending.

### SSTable overflow and first JSONPath matches

At 62d7343748 (r200) the scan can pass the assembled SSTable row to
the SQL decoder with its existing owner. Temporary microblock views
still borrow their input. At 0640477c28 (r201) a live structured
column that spills out of row can use the table's Zstd or Zlib codec.
This applies to all such columns, including JSONB. The reference keeps
the object ordinal in the low word and stores the codec and decoded
length in the high word. A zero high word denotes raw bytes. The
reader validates lengths and expands selected fields into the row.
Unselected fields stay unopened.

Only fields of at least 4096 bytes qualify. A frame must save at
least one eighth of the field and fit within 256 KiB. This bounds
temporary compressed data per field. Larger frames, opaque values
and deletion images retain raw storage. No resident cache was added.

The [storage test](../../../rust/storage/tests/blocks.rs) writes
1 MiB of repeated bytes and 100000 pseudo-random bytes. Logical
SSTable sizes including the index were 1149198 bytes with compression
off, 100673 with Zstd and 110766 with Zlib. Each configuration matched
the input after reopening for both full and projected reads. Disabling
compression in a mutation failed the size assertion. The
[recovery test](../../../tests/pgtest/cases/recovery/t/json_storage.test)
checks 20 MiB of padding across two JSONB columns and ten rows through
normal restart, committed changes, crash rollback and lateral expansion.

#### Storage measurements

[Raw samples](json-storage-overflow.json) include the baseline
1a4fac45fe (r197), r200, r201 and PG19 154617c64f. The Release builds,
machine, loopback connection and PostgreSQL settings match the
preceding storage comparison. Run the
[comparison driver](../../../tests/pg_regress/json_stream_compare.py)
from CPUs 8 through 13 with one psql client per isolated server,
`--sql-cpu 7` and 64 KiB work_mem. The
[fixture SQL generator](../../../tests/pg_regress/json_stream_bench.py)
commits four tables together. Small, large and unused each have eight
rows. Large includes 1 MiB in the selected JSONB field and unused puts
it in a separate column. Many has 2048 unpadded rows. The entropy
group replaces repeated padding with seeded base64 data that exceeds
the frame limit. Both groups use identical unpadded rows.

For A through D in the order listed above, use fresh instances in
orders ABDC, BCAD, CDBA, DACB, CDBA, DACB, ABDC, BCAD with
`--rounds 12 --workloads committed`. Use the first four orders with
`--rounds 8 --workloads entropy`. Each query gets a warmup and a forward
and reverse pass each round. All 20480 timed results were checked.
These measurements exclude setup, writes and compaction.

Elapsed medians and nearest-rank P95 are in ms. Speed is PG elapsed
divided by candidate elapsed. Changes compare r201 with r197 using
median elapsed time and SQL thread CPU time from Linux schedstat.
Wall time includes the psql round trip. The shared host affects tail
latency.

| Query | r197 | r200 | r201 | PG19 | Speed | Elapsed change | CPU change | Old P95 | New P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `committed-small_id` | 0.710 | 0.776 | 0.724 | 0.336 | 46.4% | +2.0% | -5.1% | 4.134 | 3.904 |
| `committed-small_member` | 1.034 | 1.026 | 0.980 | 0.378 | 38.6% | -5.2% | -2.9% | 2.674 | 2.450 |
| `committed-small_stored` | 1.016 | 0.972 | 0.994 | 0.387 | 38.9% | -2.2% | -4.4% | 6.686 | 5.269 |
| `committed-small_constant` | 0.946 | 1.031 | 0.931 | 0.419 | 45.0% | -1.5% | -4.3% | 4.758 | 4.380 |
| `committed-small_table` | 0.974 | 0.926 | 0.914 | 0.461 | 50.4% | -6.2% | -3.6% | 4.890 | 2.341 |
| `committed-large_id` | 0.678 | 0.682 | 0.663 | 0.289 | 43.6% | -2.3% | +0.7% | 2.513 | 2.585 |
| `committed-large_member` | 7.031 | 7.167 | 3.578 | 2.537 | 70.9% | -49.1% | -52.3% | 11.928 | 8.604 |
| `committed-large_stored` | 6.950 | 7.122 | 3.491 | 2.641 | 75.6% | -49.8% | -52.1% | 13.450 | 11.369 |
| `committed-large_constant` | 6.829 | 6.976 | 3.385 | 2.582 | 76.3% | -50.4% | -52.3% | 13.500 | 8.648 |
| `committed-large_table` | 6.678 | 5.974 | 2.516 | 3.178 | 126.3% | -62.3% | -65.8% | 10.540 | 7.548 |
| `committed-unused_id` | 0.633 | 0.606 | 0.623 | 0.274 | 43.9% | -1.6% | +1.0% | 2.315 | 1.817 |
| `committed-unused_member` | 0.917 | 0.888 | 0.879 | 0.322 | 36.6% | -4.2% | -2.1% | 2.810 | 2.121 |
| `committed-unused_stored` | 0.851 | 0.832 | 0.816 | 0.347 | 42.5% | -4.2% | -3.3% | 6.807 | 4.103 |
| `committed-unused_constant` | 0.804 | 0.790 | 0.811 | 0.313 | 38.6% | +0.8% | -0.4% | 2.070 | 1.690 |
| `committed-unused_table` | 0.737 | 0.743 | 0.717 | 0.342 | 47.7% | -2.7% | -3.5% | 1.201 | 1.360 |
| `committed-many_id` | 3.437 | 3.356 | 3.478 | 0.593 | 17.1% | +1.2% | +1.6% | 5.007 | 5.005 |
| `committed-many_member` | 6.588 | 6.388 | 6.321 | 1.008 | 15.9% | -4.1% | -3.8% | 9.666 | 10.121 |
| `committed-many_stored` | 7.958 | 8.298 | 8.544 | 1.581 | 18.5% | +7.4% | +5.5% | 11.953 | 15.285 |
| `committed-many_constant` | 7.689 | 7.852 | 7.852 | 1.499 | 19.1% | +2.1% | +1.4% | 18.740 | 15.917 |
| `committed-many_table` | 10.776 | 10.905 | 10.981 | 2.539 | 23.1% | +1.9% | -0.3% | 29.510 | 32.177 |
| `entropy-small_id` | 1.653 | 1.567 | 1.577 | 0.653 | 41.4% | -4.6% | -10.1% | 12.968 | 16.993 |
| `entropy-small_member` | 1.634 | 1.809 | 1.490 | 0.645 | 43.3% | -8.9% | -15.3% | 16.669 | 11.646 |
| `entropy-small_stored` | 1.452 | 1.408 | 1.248 | 0.603 | 48.3% | -14.0% | -10.1% | 9.278 | 7.041 |
| `entropy-small_constant` | 1.323 | 1.232 | 1.335 | 0.498 | 37.3% | +0.8% | +5.4% | 10.731 | 8.858 |
| `entropy-small_table` | 1.407 | 1.548 | 1.409 | 0.568 | 40.3% | +0.1% | -4.2% | 10.333 | 11.537 |
| `entropy-large_id` | 0.940 | 1.025 | 0.970 | 0.475 | 49.0% | +3.1% | -3.3% | 12.254 | 11.533 |
| `entropy-large_member` | 7.673 | 7.640 | 7.494 | 4.162 | 55.5% | -2.3% | -0.3% | 15.258 | 12.149 |
| `entropy-large_stored` | 7.832 | 7.587 | 8.009 | 4.149 | 51.8% | +2.3% | +0.4% | 17.244 | 20.359 |
| `entropy-large_constant` | 7.359 | 7.560 | 7.405 | 4.029 | 54.4% | +0.6% | -2.5% | 14.338 | 13.986 |
| `entropy-large_table` | 7.022 | 6.431 | 6.417 | 4.565 | 71.1% | -8.6% | -13.4% | 12.345 | 10.676 |
| `entropy-unused_id` | 1.353 | 1.291 | 1.222 | 0.486 | 39.8% | -9.6% | -9.4% | 15.188 | 12.023 |
| `entropy-unused_member` | 1.424 | 1.485 | 1.283 | 0.580 | 45.2% | -9.9% | -4.7% | 8.566 | 5.077 |
| `entropy-unused_stored` | 1.157 | 1.258 | 1.163 | 0.436 | 37.5% | +0.6% | -8.1% | 6.276 | 4.288 |
| `entropy-unused_constant` | 1.429 | 1.293 | 1.411 | 0.492 | 34.9% | -1.3% | -6.7% | 3.729 | 3.166 |
| `entropy-unused_table` | 1.353 | 1.550 | 1.269 | 0.663 | 52.2% | -6.2% | -1.2% | 3.931 | 6.270 |
| `entropy-many_id` | 5.288 | 4.828 | 4.880 | 0.861 | 17.6% | -7.7% | -2.5% | 12.970 | 10.884 |
| `entropy-many_member` | 8.528 | 8.459 | 8.445 | 1.363 | 16.1% | -1.0% | +0.7% | 18.364 | 21.582 |
| `entropy-many_stored` | 10.377 | 9.835 | 9.456 | 1.926 | 20.4% | -8.9% | -1.5% | 19.308 | 21.637 |
| `entropy-many_constant` | 7.665 | 7.984 | 7.804 | 1.553 | 19.9% | +1.8% | +2.4% | 18.831 | 19.749 |
| `entropy-many_table` | 10.918 | 10.832 | 11.403 | 2.711 | 23.8% | +4.4% | +4.8% | 16.627 | 17.774 |

For the selected repeated field, stored path elapsed time fell 49.8%
and JSON_TABLE elapsed time fell 62.3%. Sharing a row alone increased
stored path elapsed time by 2.5% in this run. On high-entropy data the
stored path took 2.3% longer than baseline. It remains below target.

A separate CPU profile ran the large stored path aggregate repeatedly
on CPU 7, sampling the SQL thread with `perf record -e cpu-clock:u -F 997`.
The memmove share fell from 39.45% to 18.15% to 1.37% in samples of
1906, 1570 and 2631 events respectively. At r201 memset accounted for
41.16%. These profiles sampled part of each loop. In 6812 samples of
the 2048-row stored path, memmove accounted for 5.77% and work was
spread across selection, decoding and expression evaluation. Even
the integer-only aggregate was below 20% of PG speed. General plan
caching and expression compilation are separate work.

#### First item and existence

A successful root member chain or a terminal wildcard over a real
array can provide the first item directly. At d48ebabcf7 (r202) these
calls use the SQL/JSON projection after checking the input variables.
A missing key, implicit array expansion or a step after the wildcard
can still require the full visitor. For example, strict mode must see
the missing second key in `strict $[*].n` on `[{"n":1},{}]`.

At b314297f79 (r203) a lax filter comparing the current item or up to
two member accesses to a literal could stop after a match. This made
early hits cheap but left the full per-item visitor cost for misses.
At 68b04b2d81 (r204) first and existence calls use the same terminal
comparison loop as the resumable SQL/JSON scan. A mixed type or array
resumes interpretation at the current child. If that child produces
no match the scan continues at the next sibling. The branch lives on
the stack. Strict filters, variable references, methods, long chains
and more complex predicates retain the existing visitor.

[First-match samples](json-first-match.json) use the same settings and
metrics as the storage tests with `--rounds 8 --workloads first`. For
the final run assign A through D to r201, r203, r204 and PG19. Use the
eight orders from the committed run. Each query has 128 checked
measurements per server, 4096 total. Elapsed and CPU changes compare
r204 with r201. The single transaction holds a 100000-element array
and 2048 separate small documents. Filtered matches item four, late
matches the final item, and absent scans the entire array. Stored and
constant query a two-key path on each of the 2048 rows.

| Query | r201 | r203 | r204 | PG19 | Speed | Elapsed change | CPU change | Old P95 | New P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `first-length` | 0.844 | 0.783 | 0.767 | 1.360 | 177.3% | -9.1% | -7.3% | 1.894 | 1.660 |
| `first-wildcard` | 7.357 | 1.399 | 1.238 | 3.062 | 247.4% | -83.2% | -85.1% | 13.403 | 1.709 |
| `first-exists` | 7.327 | 1.423 | 1.303 | 3.230 | 247.8% | -82.2% | -85.0% | 11.981 | 2.084 |
| `first-filtered` | 23.264 | 1.448 | 1.296 | 13.087 | 1009.6% | -94.4% | -95.6% | 36.774 | 2.448 |
| `first-late` | 22.317 | 22.529 | 10.611 | 12.260 | 115.5% | -52.5% | -52.6% | 33.935 | 16.332 |
| `first-absent` | 20.610 | 21.704 | 10.024 | 11.320 | 112.9% | -51.4% | -51.9% | 31.469 | 20.148 |
| `first-stored` | 6.883 | 6.148 | 6.115 | 1.588 | 26.0% | -11.1% | -12.7% | 10.007 | 11.231 |
| `first-constant` | 6.906 | 6.179 | 6.142 | 1.546 | 25.2% | -11.1% | -10.3% | 11.434 | 10.370 |

The last-item hit and the miss now take about half their original
time in this workload. The early hit only needs four comparisons.
The two multirow queries improved 11.1% but remain at about a quarter
of PG speed. These transaction-local scans and the committed storage
workload use different paths and fixtures. Neither measures concurrency
or write throughput.

The sample file also includes the two earlier three-server trials.
For r201, candidate and PG19 use ABC, BCA, CAB, CBA, BAC, ACB.
The r202 run used 16 rounds with the six original queries at 9b45aebe4e.
The r203 run used eight rounds with all eight queries at 09112870d9.
The earlier r203 late hit was 9.0% slower than r201. Repeating both
builds alongside r204 gave a 1.0% difference.

#### Verification

The [stream case](../../../tests/pgtest/cases/dml/t/jsonpath_stream.test)
pins first and existence results, JSON null versus an empty sequence,
timezone variants, mixed siblings, nested arrays and failures after a
match. Removing the terminal wildcard guard lost a variable error.
Skipping nested arrays on fallback also failed the case. Restoring the
guards passed. With seed 20270105, 1024 mixed arrays exercised all six
comparison operators with zero to three object keys before the array
and on the filter operand. Both first-item and existence variants
matched PG19 on all 2048 statements.

The final Release build passed the nine adapted JSON cases, the
115-case CI schedule, pgtest selections of 7, 169 and 106 cases, the
480-query matrix, 3084 differential statements, 1477 numeric casts,
288 slot checks and the cancellation and rollback checks. Storage
and engine tests passed 139 cases. JSON and executor tests passed 27.
Architecture checks passed. Clippy completed with existing warnings.

The 26 local Linux seekdb_test JSON cases still apply because these
changes preserve results, diagnostics and metadata. All 26 passed.
The broader selection matched the baseline with 30 of 31 passing.
The remaining pg024 trigger statement snapshot failure and external
pipeline verification are pending.

### Borrowed SSTable columns

In 56ef6d3d30 the SQL decoder takes a slice of selected field IDs and
values from a pinned SSTable batch. Up to eight in-block fields use
stack descriptors. The batch owns the payloads for the duration of
the callback. The row layout checks the generation, column IDs, nulls
and physical types and supplies missing values using the same logic as
for framed images. Wider selections and overflow fields use the owned
row image. Raw reads, version selection and overlay visibility retain
their existing contracts.

In e74b66709d a borrowed JSONB or JSONPath field that needs a copy can
keep up to 38 bytes inside the scalar allocation on a 64-bit system.
The cached text length uses one machine word. The fixed charge including
the Arc header stayed at 96 bytes in a Linux x86-64 Release probe of
`ScalarValue::retained_payload_bytes`. For fields copied from outside a
shared owner's byte range, the 22-byte program for `$.n` went from
123 to 101 charged bytes. The 34-byte encoding of `{"n":2048,"pad":""}`
went from 152 to 118. A 60-byte encoding with a 26-character pad
stayed at 204. These are statement memory charges. They exclude
allocator rounding and do not measure process RSS. No resident cache,
plan cache or expression compiler was added.

#### Release comparison

[Raw measurements](json-borrowed-columns.json) use the same shared
Linux host, Release builds, client and SQL thread placement as the
preceding SSTable comparison. Assign A through D to ebb224504e
(r204final), 56ef6d3d30 (r205), e74b66709d (r206) and PostgreSQL 19
154617c64f (pg). Use fresh servers in orders ABDC, BCAD, CDBA, DACB,
CDBA, DACB, ABDC and BCAD with the
[comparison driver](../../../tests/pg_regress/json_stream_compare.py)
and `--sql-cpu 7 --rounds 8 --workloads committed storage`.
Each run measures the committed tables first, drops them and recreates
the same data inside a transaction for the storage group. Each query
runs once for warmup and then in both directions each round. All 20480
timed answers were checked. This includes 128 samples per query per
server. Setup and cleanup are outside the timer.

The table reports median elapsed ms including the client round trip.
Speed is PG time divided by r206 time. Changes compare r206 against
r204final for median elapsed time and SQL thread CPU time. P95 uses
nearest rank. Other jobs ran on the host during the experiment.

| Query | r204final | r205 | r206 | PG19 | Speed | Elapsed change | CPU change | Old P95 | New P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `committed-small_id` | 0.630 | 0.671 | 0.628 | 0.318 | 50.7% | -0.4% | -2.3% | 1.545 | 1.947 |
| `committed-small_member` | 0.857 | 0.792 | 0.748 | 0.321 | 42.9% | -12.7% | -4.0% | 1.437 | 1.272 |
| `committed-small_stored` | 0.684 | 0.736 | 0.704 | 0.306 | 43.5% | +2.9% | +0.2% | 1.213 | 1.132 |
| `committed-small_constant` | 0.747 | 0.773 | 0.719 | 0.324 | 45.0% | -3.6% | -0.3% | 1.536 | 1.483 |
| `committed-small_table` | 0.808 | 0.800 | 0.784 | 0.380 | 48.4% | -3.0% | -3.3% | 1.939 | 1.822 |
| `committed-large_id` | 0.590 | 0.626 | 0.582 | 0.290 | 49.9% | -1.4% | -2.7% | 1.509 | 2.848 |
| `committed-large_member` | 3.214 | 3.296 | 3.098 | 2.337 | 75.4% | -3.6% | -5.2% | 5.162 | 5.194 |
| `committed-large_stored` | 3.117 | 3.164 | 3.024 | 2.284 | 75.6% | -3.0% | -3.5% | 5.778 | 5.646 |
| `committed-large_constant` | 3.192 | 3.195 | 3.199 | 2.339 | 73.1% | +0.2% | -0.8% | 4.664 | 3.912 |
| `committed-large_table` | 2.386 | 2.344 | 2.327 | 2.987 | 128.3% | -2.5% | -2.9% | 3.957 | 6.092 |
| `committed-unused_id` | 0.676 | 0.694 | 0.698 | 0.317 | 45.4% | +3.2% | -1.8% | 2.192 | 2.397 |
| `committed-unused_member` | 0.983 | 0.986 | 0.950 | 0.370 | 38.9% | -3.4% | -7.4% | 2.177 | 2.030 |
| `committed-unused_stored` | 0.835 | 0.847 | 0.841 | 0.372 | 44.2% | +0.8% | -0.7% | 5.034 | 4.068 |
| `committed-unused_constant` | 0.857 | 0.867 | 0.851 | 0.340 | 40.0% | -0.7% | -0.3% | 2.448 | 1.741 |
| `committed-unused_table` | 0.846 | 0.860 | 0.812 | 0.374 | 46.0% | -4.0% | -1.4% | 1.817 | 1.806 |
| `committed-many_id` | 3.576 | 3.259 | 3.186 | 0.620 | 19.5% | -10.9% | -9.6% | 5.523 | 4.664 |
| `committed-many_member` | 6.633 | 6.168 | 5.710 | 1.048 | 18.4% | -13.9% | -10.8% | 9.327 | 8.525 |
| `committed-many_stored` | 7.509 | 7.324 | 6.996 | 1.568 | 22.4% | -6.8% | -6.8% | 10.684 | 10.013 |
| `committed-many_constant` | 6.777 | 6.575 | 6.273 | 1.398 | 22.3% | -7.4% | -7.5% | 9.296 | 8.753 |
| `committed-many_table` | 10.436 | 9.912 | 9.459 | 2.420 | 25.6% | -9.4% | -9.2% | 13.433 | 12.460 |
| `storage-small_id` | 3.109 | 3.360 | 3.141 | 0.566 | 18.0% | +1.0% | -1.4% | 5.246 | 7.246 |
| `storage-small_member` | 5.232 | 5.160 | 5.060 | 0.643 | 12.7% | -3.3% | -1.5% | 12.615 | 11.928 |
| `storage-small_stored` | 4.480 | 4.376 | 4.171 | 0.620 | 14.9% | -6.9% | -3.9% | 11.964 | 9.871 |
| `storage-small_constant` | 4.693 | 4.755 | 4.278 | 0.683 | 16.0% | -8.8% | -6.8% | 14.741 | 12.374 |
| `storage-small_table` | 4.043 | 4.080 | 3.766 | 0.758 | 20.1% | -6.9% | -4.4% | 15.230 | 12.164 |
| `storage-large_id` | 3.674 | 3.735 | 3.565 | 0.641 | 18.0% | -3.0% | -3.7% | 10.658 | 13.477 |
| `storage-large_member` | 6.238 | 6.085 | 5.976 | 2.826 | 47.3% | -4.2% | -4.2% | 12.768 | 18.657 |
| `storage-large_stored` | 4.496 | 4.740 | 4.467 | 2.675 | 59.9% | -0.6% | -5.1% | 13.698 | 11.054 |
| `storage-large_constant` | 4.842 | 4.634 | 4.500 | 2.759 | 61.3% | -7.1% | -2.8% | 13.502 | 9.389 |
| `storage-large_table` | 3.832 | 4.117 | 3.774 | 3.426 | 90.8% | -1.5% | -0.6% | 7.738 | 8.819 |
| `storage-unused_id` | 3.317 | 3.752 | 3.498 | 0.588 | 16.8% | +5.5% | -2.5% | 10.670 | 10.001 |
| `storage-unused_member` | 5.566 | 5.868 | 5.622 | 0.666 | 11.8% | +1.0% | -1.5% | 12.655 | 12.134 |
| `storage-unused_stored` | 4.580 | 4.617 | 4.389 | 0.680 | 15.5% | -4.2% | -4.7% | 12.410 | 12.311 |
| `storage-unused_constant` | 4.416 | 4.793 | 4.553 | 0.721 | 15.8% | +3.1% | +1.6% | 9.595 | 11.956 |
| `storage-unused_table` | 3.707 | 3.722 | 3.604 | 0.709 | 19.7% | -2.8% | +1.2% | 10.486 | 8.949 |
| `storage-many_id` | 5.998 | 6.082 | 6.159 | 0.826 | 13.4% | +2.7% | -1.3% | 9.723 | 12.811 |
| `storage-many_member` | 10.742 | 11.299 | 11.381 | 1.262 | 11.1% | +5.9% | +0.4% | 19.580 | 22.021 |
| `storage-many_stored` | 12.423 | 12.517 | 11.694 | 1.849 | 15.8% | -5.9% | -4.5% | 42.437 | 33.824 |
| `storage-many_constant` | 11.953 | 12.740 | 11.980 | 1.982 | 16.5% | +0.2% | +0.4% | 34.480 | 33.811 |
| `storage-many_table` | 15.219 | 15.322 | 15.395 | 3.127 | 20.3% | +1.2% | -2.3% | 50.725 | 42.923 |

All five committed 2048-row queries improved. Reading a member saved
13.9% elapsed time and using a stored path saved 6.8%. These workloads
still reach only 18.4% to 25.6% of PG throughput. The transaction-local
member query took 5.9% longer with a 0.4% increase in median SQL CPU.
Its P95 rose from 19.580 to 22.021 ms. The transaction-local stored
path saved 5.9% elapsed time. These results leave substantial work in
the scan and execution layers.

Separate `perf record -e cpu-clock:u -F 997` runs sampled the SQL thread
on CPU 7. The committed fixture ran 1400 repetitions per query with
four-second sampling windows. For the integer control, member and stored
path, the memmove shares changed from 4.28%, 4.21% and 6.88% to
2.25%, 3.38% and 5.66%. The profiles covered only part of each loop.
For transaction-local data, 800 repetitions with five-second windows
yielded 1361 member and 1364 stored-path samples. The latter still
showed framed field reads and expression evaluation. No single symbol
explains the elapsed gap. Measuring the cost of producing a full SQL
row for a narrow projection remains a priority.

#### Verification

The [storage test](../../../rust/storage/tests/blocks.rs) alternates
raw and decoded pulls through refills in both directions, checking
versions, nulls, empty strings and writer IDs. The
[value test](../../../rust/values/tests/json_storage.rs) overwrites
source bytes and checks binary and textual output and stable charges.
Removing the writer and forcing small copies into a separate vector
each failed the corresponding test.

The [SQL case](../../../tests/pgtest/cases/dml/t/json_storage_hold.test)
covers 4097 rows, a dropped column, two generations of defaults,
a cursor, updates, a delete and savepoint rollback. The results
matched PG19. Another 72 queries varied the projection across the
eight-field boundary on 2101 rows before changes, after changes and
after rollback. All three builds matched PG19.

Release CI passed 115 cases including the nine adapted JSON suites.
The 139 storage and engine tests, 27 JSON and executor tests, three
value tests, pgtest selections of 7, 169 and 106 cases, the 480-query
matrix, 3084 generated statements, 2048 filter checks, 1477 numeric
checks and 288 slot queries passed. Architecture checks passed and
Clippy completed with existing warnings.

All 26 local Linux seekdb_test JSON cases passed without changes to
their value and metadata assertions. The 31-case selection matched
the baseline including the existing pg024 trigger snapshot failure.
The external pipeline remains pending.

### Selected columns through scalar aggregation

The new pgtest assertions in 373e00918e cover empty input, SQL NULLs,
a dropped column, two generations of defaults, an update spanning the
64-row boundary, a deletion and savepoint recovery on 129 rows.
Both the starting Release build and PostgreSQL 19 agreed on all four
result sets.

In 9c3831feb9 a scalar aggregate above a non-prefix projection of
a serial table scan consumes up to 64 rows per batch. The decoder
reuses one full-width row per batch on direct leaves. It moves just
the requested values into contiguous input slots. The executor reads
the batch before evaluating its expressions to preserve diagnostic
order. Projection uses the existing expression workspace and feeds
the same aggregate consumer as JSON_TABLE. The cursor still checks
for interruption on each pull. Policies, mapped partitions, system
attributes and instrumented partition scans retain ordinary row
access. Retained batch capacity goes through the statement budget.

In 03f42d2f92 the 128-row transaction overlay page and its resume key
share immutable keys with MVCC. A caller requesting owned keys
receives a copy when a row qualifies. In ab39ce9288 sparse projections
seek to selected IDs in the physical layout and to live SQL slots.
Complete row images still validate unselected fields. The five inline
annotations in 7846bb832d let the compiler combine field decoding and
validation across crates. No plan cache, expression compiler or
resident data cache was added.

#### Release measurements

[Raw samples](json-scan-batches.json) include client elapsed time and
SQL thread CPU time in milliseconds. The [comparison driver](../../../tests/pg_regress/json_stream_compare.py)
pins the SQL thread to CPU 7. Clients use CPUs 8 through 13.
Use fresh local servers on the same shared Linux host with the Release
settings of the preceding experiment. Other jobs, including regressions,
ran concurrently. Compare builds within a rotation. The timing
differences between separate runs also reflect host load.

For the two final groups, A through D identify a2da75ebfb (r206),
ab39ce9288 (r209), 7846bb832d (r210) and PostgreSQL 19 154617c64f.
Commit 39fdda25cb added the comparison workload only. It has no
server build inputs.

- `runs` uses `--sql-cpu 7 --rounds 8 --workloads committed storage`.
  The server orders were ABDC, BCAD, CDBA, DACB, CDBA, DACB, ABDC
  and BCAD. The driver checked 20480 timed results, 128 per query
  and server. The storage group reads its own uncommitted inserts.
- `sparse` uses `--sql-cpu 7 --rounds 6 --workloads sparse` in orders
  ABCD, BCDA, CDAB and DABC. It checks 1152 timed results, 48 per
  query and server. Each committed table has 2048 rows, an integer
  primary key and 0, 64 or 256 unselected nullable integer columns
  preceding the JSONB document and JSONPath.
- Earlier comparisons are retained separately. `projected` compares
  r206, r207 and PG in all six orders. `overlay` compares r206, r207,
  r208 and PG. `sparseLookup` compares r206, r208, r209 and PG.
  These use the same commands as `runs`. `widthBaseline`, `widthTrial`
  and `lookupWidths` use the sparse SQL with three or four cyclic
  rotations. Each run preserves the actual server order and each
  metric array preserves observation order.

The table shows median elapsed milliseconds including the round trip.
Speed divides PG elapsed time by r210 elapsed time. Changes compare
r210 to r206. P95 uses nearest rank. One warmup per query, setup
and cleanup are outside the samples.

| Query | r206 | r209 | r210 | PG19 | Speed | Elapsed change | CPU change | Old P95 | New P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `committed-small_id` | 0.719 | 0.761 | 0.701 | 0.349 | 49.7% | -2.6% | -5.3% | 2.158 | 3.607 |
| `committed-small_member` | 0.982 | 0.907 | 0.873 | 0.373 | 42.7% | -11.1% | -6.5% | 1.744 | 1.629 |
| `committed-small_stored` | 0.817 | 0.815 | 0.777 | 0.345 | 44.4% | -4.9% | -7.6% | 1.525 | 1.439 |
| `committed-small_constant` | 0.890 | 0.890 | 0.900 | 0.384 | 42.7% | +1.1% | -2.1% | 2.963 | 3.189 |
| `committed-small_table` | 0.859 | 0.937 | 0.869 | 0.436 | 50.2% | +1.1% | -2.5% | 2.725 | 1.562 |
| `committed-large_id` | 0.622 | 0.652 | 0.639 | 0.308 | 48.2% | +2.8% | -3.4% | 1.531 | 1.496 |
| `committed-large_member` | 3.382 | 3.369 | 3.179 | 2.352 | 74.0% | -6.0% | -6.8% | 4.891 | 5.027 |
| `committed-large_stored` | 3.414 | 3.357 | 3.256 | 2.413 | 74.1% | -4.6% | -6.1% | 6.266 | 4.674 |
| `committed-large_constant` | 3.335 | 3.177 | 3.096 | 2.322 | 75.0% | -7.2% | -6.0% | 4.615 | 4.076 |
| `committed-large_table` | 2.419 | 2.299 | 2.209 | 2.890 | 130.8% | -8.7% | -9.4% | 3.395 | 3.662 |
| `committed-unused_id` | 0.602 | 0.603 | 0.569 | 0.283 | 49.7% | -5.4% | -6.0% | 1.088 | 0.937 |
| `committed-unused_member` | 0.896 | 0.868 | 0.849 | 0.344 | 40.5% | -5.3% | -7.0% | 1.671 | 1.351 |
| `committed-unused_stored` | 0.849 | 0.778 | 0.784 | 0.330 | 42.1% | -7.6% | -4.2% | 1.510 | 1.315 |
| `committed-unused_constant` | 0.912 | 0.867 | 0.852 | 0.347 | 40.7% | -6.5% | -3.7% | 1.693 | 1.383 |
| `committed-unused_table` | 0.871 | 0.807 | 0.867 | 0.415 | 47.8% | -0.4% | -4.8% | 1.541 | 1.383 |
| `committed-many_id` | 3.150 | 2.826 | 2.673 | 0.592 | 22.1% | -15.1% | -18.4% | 4.462 | 3.605 |
| `committed-many_member` | 5.512 | 5.204 | 5.012 | 1.009 | 20.1% | -9.1% | -9.9% | 7.825 | 7.024 |
| `committed-many_stored` | 6.767 | 6.051 | 6.126 | 1.519 | 24.8% | -9.5% | -8.3% | 8.727 | 7.796 |
| `committed-many_constant` | 6.647 | 6.278 | 6.186 | 1.523 | 24.6% | -6.9% | -8.4% | 11.440 | 11.490 |
| `committed-many_table` | 9.737 | 9.775 | 9.676 | 2.469 | 25.5% | -0.6% | -0.2% | 13.563 | 13.579 |
| `storage-small_id` | 3.487 | 3.782 | 3.373 | 0.616 | 18.2% | -3.3% | -8.0% | 11.262 | 9.885 |
| `storage-small_member` | 5.879 | 5.613 | 5.256 | 0.663 | 12.6% | -10.6% | -4.8% | 13.675 | 12.050 |
| `storage-small_stored` | 4.844 | 4.937 | 4.590 | 0.677 | 14.8% | -5.2% | -9.7% | 11.215 | 16.286 |
| `storage-small_constant` | 5.064 | 4.726 | 4.521 | 0.703 | 15.5% | -10.7% | -6.3% | 14.778 | 12.926 |
| `storage-small_table` | 4.041 | 3.937 | 3.764 | 0.692 | 18.4% | -6.9% | -6.6% | 12.067 | 7.578 |
| `storage-large_id` | 3.248 | 3.350 | 3.365 | 0.574 | 17.1% | +3.6% | -5.7% | 12.892 | 11.195 |
| `storage-large_member` | 5.721 | 5.938 | 5.583 | 2.656 | 47.6% | -2.4% | -5.2% | 11.776 | 13.049 |
| `storage-large_stored` | 4.836 | 4.472 | 4.543 | 2.758 | 60.7% | -6.1% | -7.4% | 8.676 | 8.702 |
| `storage-large_constant` | 4.696 | 4.633 | 4.634 | 2.641 | 57.0% | -1.3% | -7.3% | 9.507 | 10.019 |
| `storage-large_table` | 3.827 | 3.969 | 3.689 | 3.118 | 84.5% | -3.6% | -4.9% | 6.681 | 8.200 |
| `storage-unused_id` | 3.043 | 3.305 | 2.974 | 0.536 | 18.0% | -2.3% | -7.3% | 19.687 | 14.314 |
| `storage-unused_member` | 5.491 | 5.326 | 5.323 | 0.674 | 12.7% | -3.1% | -5.2% | 20.612 | 13.917 |
| `storage-unused_stored` | 4.410 | 4.991 | 4.500 | 0.652 | 14.5% | +2.0% | -2.8% | 14.044 | 14.207 |
| `storage-unused_constant` | 4.452 | 4.431 | 4.170 | 0.667 | 16.0% | -6.3% | -4.5% | 8.452 | 10.844 |
| `storage-unused_table` | 3.998 | 3.950 | 3.855 | 0.748 | 19.4% | -3.6% | -4.0% | 12.946 | 13.743 |
| `storage-many_id` | 6.319 | 5.734 | 5.353 | 0.838 | 15.7% | -15.3% | -18.7% | 17.952 | 16.271 |
| `storage-many_member` | 11.602 | 11.667 | 10.926 | 1.329 | 12.2% | -5.8% | -7.9% | 24.957 | 22.487 |
| `storage-many_stored` | 12.107 | 11.580 | 10.897 | 1.925 | 17.7% | -10.0% | -9.2% | 28.486 | 24.957 |
| `storage-many_constant` | 11.192 | 10.489 | 10.341 | 1.880 | 18.2% | -7.6% | -7.7% | 18.451 | 21.027 |
| `storage-many_table` | 14.608 | 14.592 | 14.445 | 3.049 | 21.1% | -1.1% | -0.3% | 20.783 | 20.904 |
| `sparse-0_member` | 6.051 | 6.269 | 5.350 | 1.314 | 24.6% | -11.6% | -11.1% | 12.097 | 10.170 |
| `sparse-0_stored` | 7.112 | 7.379 | 6.482 | 1.722 | 26.6% | -8.9% | -9.8% | 11.004 | 10.700 |
| `sparse-64_member` | 8.737 | 6.990 | 6.709 | 1.564 | 23.3% | -23.2% | -27.5% | 12.482 | 14.095 |
| `sparse-64_stored` | 9.508 | 7.849 | 6.924 | 1.924 | 27.8% | -27.2% | -26.1% | 12.392 | 13.834 |
| `sparse-256_member` | 16.550 | 11.825 | 9.832 | 2.250 | 22.9% | -40.6% | -42.0% | 26.162 | 14.356 |
| `sparse-256_stored` | 18.079 | 13.556 | 10.905 | 2.738 | 25.1% | -39.7% | -41.6% | 30.082 | 18.086 |

On the 256-column projection, median elapsed time fell 40.6% for
member access and 39.7% for a stored path. SQL thread CPU time also
fell. These cases still take roughly four times as long as PostgreSQL.
A committed fixture can have rows in memory. Committing does not
force an SSTable flush.

For a separate profile, pin the server to CPU 15, use only the
256-column sparse fixture and repeat the stored-path sum 500 times.
Check each sum against 2098176. Sample the SQL thread with
`perf record -e cpu-clock:u -F 997` for five seconds starting 0.7 s
into the loop. Of 4861 samples on r209, field decoding, selection
membership, column lifetime and type checks accounted for 16.83%,
13.21%, 5.66% and 3.79% respectively. On r210 the inlined loop and
its caller accounted for 31.45% and 15.50% of 4541 samples. The
profile still shows a linear walk over resident row headers. These
sample shares describe where execution took place. The interleaved
measurements above determine the speed change.

On 2048 narrow rows, member, stored-path and constant-path median
elapsed times fell 9.1%, 9.5% and 6.9% on committed data. The
corresponding changes for uncommitted inserts were reductions of
5.8%, 10.0% and 7.6%. The lateral JSON_TABLE median changed by
about 1% or less. The 1 MiB committed document queries reached
74% to 75% of PG for those three projections. The uncommitted
2048-row member query reached only 12.2%. The 80% target remains
open.

Five of the 40 original scenarios had higher elapsed medians,
by 1.1% to 3.6%. All five had lower SQL thread CPU medians.
P95 also rose on some projections, including both 64-column
queries and the uncommitted constant path. The shared host
measurements do not establish a tail latency improvement.

#### Validation

- The new Rust layout test checks both projected input formats,
  repeated IDs, nonphysical request order, historical column
  lifetimes, writer identity and malformed column sequences.
  Omitting a row at the batch boundary, resuming at the penultimate
  key and visiting a repeated column ID each failed the corresponding
  test. All passed after restoring the code.
- A differential check with seed 190208 covered 432 queries across
  integer and composite keys, before changes, after updates and
  deletes and after rollback. Row counts were 0, 1, 63, 64, 65,
  127, 128, 129, 255, 256, 257 and 1025. All matched PG19. The
  4097-row history case, 72 projection boundary queries and 288
  slot queries also matched.
- EXPLAIN ANALYZE reported 129 input rows and 127 after two
  deletes. A malformed integer produced 22P02 and the next command
  produced 25P02. The sum was 8256 after rollback to the savepoint
  and 8385 after transaction rollback, matching PG19. Six additional
  results matched on a partitioned table with DISTINCT, FILTER,
  ordered JSONB aggregation, prepared paths and a transaction delete.
- Release CI passed all 115 cases. The nine JSON suites, pgtest selections of 7, 169,
  106 and 54 cases, 480 matrix queries, 3084 generated statements,
  2048 filter checks and 1477 numeric checks passed. The targeted
  Rust runs passed 140 storage and engine tests and 27 JSON and
  executor tests. Architecture checks passed. Clippy completed with
  existing warnings.
- All 26 local Linux seekdb_test JSON cases passed. Their snapshot,
  value and metadata assertions still apply. The 31-case selection
  matched the baseline including the existing pg024 trigger snapshot
  failure. The external pipeline remains pending.

### Sparse field access in resident rows

The preceding 256-column profile showed a linear walk through
unselected field headers. Changes 68f68b8b2e and c5ad1ff8a8 let
a reader jump to a group of at most 16 fields by physical column ID.
The same format applies to wide row images across data types.

- Complete and projected images with more than 16 encoded fields
  can carry a directory. Each entry measures the distance from a
  group boundary to the end of the field stream. Groups start at
  the right so the generation and optional writer stay together.
  A reader checks CRC32C over the count, field stream length and
  offsets before seeking. This checksum does not cover field
  contents. Sequential decoding also checks the actual boundaries.
- The new marker is -2. The plain marker is -1 for short rows
  and for rows where the directory would exceed the size limit.
  Including metadata, a directory takes four bytes times the field
  count rounded up to groups of 16. The sparse fixtures add 0, 20
  and 68 bytes per encoded image. A resident image retains these
  bytes. No separate cache or plan compilation step is involved.
  Columnar SSTable storage keeps its existing layout and rebuilds
  the offsets when producing a row image.
- Writers walk the field headers to build offsets after lengths
  are final. Merges, replacements and MVCC size accounting include
  the resulting directory. When a projection needs no more fields
  than there are offsets, it seeks the remaining IDs. A missing
  column can come from an older version. An explicit SQL NULL
  already fills the request.

#### Release comparison

[All 19296 timed observations](json-row-directory.json) include
client elapsed and SQL thread CPU times in milliseconds. Use
[the comparison driver](../../../tests/pg_regress/json_stream_compare.py)
on the shared Linux host with the same Release setup as the preceding
experiment. Build SeekDB with
`cargo build --release --offline --locked -p server --bin seekdb`.
Clients used CPUs 8 to 13, with `--sql-cpu 7`, PostgreSQL shared
buffers of 12 MB and 64 kB work memory for the read fixtures.
Regression jobs ran concurrently. Each group started fresh local
servers in orders ABC, BCA, CAB, CBA, BAC and ACB. A is 7846bb832d
(r210), B is c5ad1ff8a8 (r213) in the final comparison, and C is
PostgreSQL 19 154617c64f. One warmup and fixture preparation are
excluded. Each round visits servers in both directions.

- `sparse` uses `--rounds 6 --workloads sparse sparse_tx sparse_insert`.
  Each server produced 72 samples per query. Read the sum over 2048
  rows with 0, 64 or 256 unselected NULL integer columns in front of
  the JSONB and JSONPath fields. The first group reads committed
  data without forcing a flush. The second reads pending inserts in
  the same transaction. The last times INSERT alone and checks
  both the row count and the stored-path sum before rollback.
- `runs` uses `--rounds 8 --workloads committed storage` for 96
  samples per query per server. These 40 controls have too few
  fields to use a directory. The storage group reads pending inserts.
- Earlier trials use the same server permutations. `prototype` uses
  an uncommitted build without a checksum for B and only the six
  committed sparse reads. `checkedTrial` uses 68f68b8b2e (r212)
  and all 15 sparse cases. Only checked code was committed.

Speed is PG median elapsed time divided by the r213 median.
Changes compare r213 against r210 within the group. P95 uses
nearest rank. Linux schedstat returned a zero CPU delta for 16
samples. All observations are included.

| Query | r210 | r213 | PG19 | Speed | Elapsed change | CPU change | Old P95 | New P95 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `sparse-0_member` | 4.277 | 4.059 | 0.917 | 22.6% | -5.1% | -3.8% | 10.166 | 15.044 |
| `sparse-0_stored` | 5.658 | 5.117 | 1.445 | 28.2% | -9.6% | -9.5% | 11.799 | 12.010 |
| `sparse-64_member` | 5.656 | 4.885 | 1.255 | 25.7% | -13.6% | -13.8% | 9.299 | 7.704 |
| `sparse-64_stored` | 6.518 | 5.779 | 1.780 | 30.8% | -11.3% | -13.0% | 10.243 | 8.613 |
| `sparse-256_member` | 10.282 | 6.024 | 2.278 | 37.8% | -41.4% | -42.6% | 15.971 | 10.290 |
| `sparse-256_stored` | 12.020 | 7.748 | 2.995 | 38.7% | -35.5% | -35.5% | 16.582 | 11.284 |
| `sparse_tx-0_member` | 6.867 | 6.543 | 1.050 | 16.0% | -4.7% | -3.2% | 10.892 | 11.859 |
| `sparse_tx-0_stored` | 7.213 | 6.966 | 1.605 | 23.0% | -3.4% | -5.2% | 11.031 | 10.263 |
| `sparse_tx-64_member` | 11.271 | 8.990 | 1.462 | 16.3% | -20.2% | -18.4% | 15.821 | 15.708 |
| `sparse_tx-64_stored` | 11.276 | 9.892 | 1.874 | 18.9% | -12.3% | -11.7% | 16.270 | 16.409 |
| `sparse_tx-256_member` | 20.256 | 15.801 | 2.320 | 14.7% | -22.0% | -24.4% | 31.347 | 24.373 |
| `sparse_tx-256_stored` | 20.760 | 15.312 | 2.776 | 18.1% | -26.2% | -26.0% | 31.987 | 20.859 |
| `sparse_insert-0` | 25.120 | 25.017 | 7.482 | 29.9% | -0.4% | -1.0% | 41.844 | 44.855 |
| `sparse_insert-64` | 36.166 | 36.464 | 9.129 | 25.0% | +0.8% | -0.7% | 63.147 | 65.482 |
| `sparse_insert-256` | 80.214 | 78.359 | 14.438 | 18.4% | -2.3% | -2.0% | 159.464 | 153.069 |
| `committed-small_id` | 0.527 | 0.541 | 0.230 | 42.5% | +2.7% | -1.4% | 0.952 | 0.972 |
| `committed-small_member` | 0.766 | 0.783 | 0.281 | 35.9% | +2.2% | -2.4% | 1.116 | 1.144 |
| `committed-small_stored` | 0.705 | 0.687 | 0.279 | 40.6% | -2.6% | -0.7% | 1.104 | 1.054 |
| `committed-small_constant` | 0.719 | 0.720 | 0.297 | 41.3% | +0.2% | -3.9% | 1.389 | 1.206 |
| `committed-small_table` | 0.726 | 0.718 | 0.335 | 46.7% | -1.0% | -2.3% | 0.958 | 1.033 |
| `committed-large_id` | 0.566 | 0.522 | 0.242 | 46.4% | -7.7% | -3.2% | 0.759 | 0.966 |
| `committed-large_member` | 2.898 | 2.689 | 2.224 | 82.7% | -7.2% | -8.9% | 4.005 | 3.634 |
| `committed-large_stored` | 2.984 | 2.729 | 2.353 | 86.2% | -8.5% | -8.6% | 3.815 | 4.125 |
| `committed-large_constant` | 3.230 | 2.826 | 2.370 | 83.9% | -12.5% | -10.8% | 5.080 | 3.705 |
| `committed-large_table` | 2.087 | 1.906 | 2.886 | 151.5% | -8.7% | -11.4% | 2.923 | 3.591 |
| `committed-unused_id` | 0.555 | 0.545 | 0.269 | 49.2% | -1.8% | -3.5% | 1.184 | 0.884 |
| `committed-unused_member` | 0.756 | 0.752 | 0.302 | 40.2% | -0.6% | -2.1% | 1.089 | 1.042 |
| `committed-unused_stored` | 0.763 | 0.740 | 0.317 | 42.8% | -3.0% | -4.7% | 1.808 | 1.163 |
| `committed-unused_constant` | 0.709 | 0.707 | 0.312 | 44.2% | -0.3% | -0.7% | 2.362 | 1.181 |
| `committed-unused_table` | 0.764 | 0.742 | 0.380 | 51.1% | -2.8% | -3.0% | 1.084 | 1.031 |
| `committed-many_id` | 2.555 | 2.565 | 0.501 | 19.5% | +0.4% | -0.4% | 4.175 | 3.754 |
| `committed-many_member` | 5.265 | 5.068 | 0.976 | 19.3% | -3.7% | -6.9% | 8.192 | 7.714 |
| `committed-many_stored` | 6.973 | 6.435 | 1.561 | 24.3% | -7.7% | -9.7% | 9.978 | 9.124 |
| `committed-many_constant` | 6.606 | 5.918 | 1.505 | 25.4% | -10.4% | -11.5% | 8.889 | 8.446 |
| `committed-many_table` | 10.497 | 9.871 | 2.508 | 25.4% | -6.0% | -5.5% | 14.901 | 14.194 |
| `storage-small_id` | 2.688 | 2.866 | 0.477 | 16.6% | +6.6% | +3.3% | 10.671 | 8.144 |
| `storage-small_member` | 5.241 | 5.558 | 0.628 | 11.3% | +6.1% | -1.7% | 10.525 | 16.173 |
| `storage-small_stored` | 4.064 | 4.017 | 0.580 | 14.4% | -1.2% | -2.7% | 9.986 | 21.585 |
| `storage-small_constant` | 3.880 | 4.150 | 0.672 | 16.2% | +7.0% | -2.1% | 13.344 | 19.660 |
| `storage-small_table` | 3.733 | 3.719 | 0.696 | 18.7% | -0.4% | -9.2% | 10.471 | 16.507 |
| `storage-large_id` | 3.448 | 3.895 | 0.584 | 15.0% | +13.0% | -5.2% | 10.293 | 16.468 |
| `storage-large_member` | 5.488 | 5.763 | 2.585 | 44.9% | +5.0% | -5.0% | 12.435 | 14.633 |
| `storage-large_stored` | 3.908 | 4.007 | 2.551 | 63.7% | +2.5% | -9.0% | 7.717 | 12.255 |
| `storage-large_constant` | 4.277 | 4.052 | 2.749 | 67.8% | -5.3% | -12.6% | 8.830 | 9.444 |
| `storage-large_table` | 3.479 | 3.508 | 3.333 | 95.0% | +0.9% | -8.8% | 7.249 | 9.093 |
| `storage-unused_id` | 2.734 | 2.527 | 0.435 | 17.2% | -7.6% | -4.9% | 8.150 | 9.340 |
| `storage-unused_member` | 4.937 | 4.905 | 0.566 | 11.5% | -0.6% | -1.5% | 11.493 | 9.563 |
| `storage-unused_stored` | 3.890 | 3.573 | 0.551 | 15.4% | -8.2% | -6.3% | 8.135 | 6.802 |
| `storage-unused_constant` | 3.826 | 3.958 | 0.579 | 14.6% | +3.4% | -5.8% | 7.923 | 7.661 |
| `storage-unused_table` | 3.503 | 3.133 | 0.607 | 19.4% | -10.6% | -6.7% | 9.461 | 7.790 |
| `storage-many_id` | 4.666 | 4.631 | 0.691 | 14.9% | -0.7% | -7.3% | 11.083 | 12.611 |
| `storage-many_member` | 9.840 | 10.477 | 1.156 | 11.0% | +6.5% | +1.8% | 16.433 | 15.194 |
| `storage-many_stored` | 9.835 | 10.170 | 1.892 | 18.6% | +3.4% | -3.3% | 13.864 | 17.887 |
| `storage-many_constant` | 9.387 | 9.457 | 1.606 | 17.0% | +0.8% | -3.5% | 17.452 | 12.838 |
| `storage-many_table` | 13.825 | 12.684 | 2.624 | 20.7% | -8.3% | -6.8% | 20.215 | 18.005 |

At 256 unselected columns the median fell 41.4% for member access
and 35.5% for the stored path. Pending-insert reads fell 22.0%
and 26.2% respectively. These four cases still reach only 14.7%
to 38.7% of PG. The 256-column insert took 6.9% longer in the
first checked trial and 2.3% less time in the final rotation.
The 64-column insert took 0.8% longer in the final rotation.
The trials do not establish a write speedup.

Of the 40 controls, 15 had higher elapsed medians and 18 had
higher P95. The largest median increase was 13.0% for reading
only the ID on pending inserts with a 1 MiB document. CPU time
there fell 5.2%. The committed 1 MiB member, stored path and
constant path reached 82.7%, 86.2% and 83.9% of PG. None of those
changes isolates a directory effect on short rows.

Repeating the preceding CPU 15 profile with r213 yielded 2846
samples on committed data. Memory copies, MVCC projection and
directory seeks accounted for 4.99%, 4.57% and 4.18% in their
respective symbols. Running the same 500 checked sums within the
inserting transaction yielded 3610 samples with corresponding shares
of 4.57%, 4.46% and 4.29%. The remaining transaction latency needs
further measurement beyond field lookup.

#### Validation

- The storage and engine selections passed 144 tests. Coverage
  includes two versions with gaps and NULLs, variable field sizes,
  reconstruction into an exact buffer, damaged directory bytes
  and a 16777215-byte image shrinking and growing across the limit.
  Disabling the checksum and losing the neighbour after a missing
  field each caused the intended test to fail. Restoring the code
  passed all five projection tests.
- Run [the differential driver](../../../tests/pg_regress/json_differential.py)
  against two disposable test databases with
  `--seed 190212 --cases 128 --wide-rows`. All 2130 statements
  matched PG19, including 336 aggregate and 56 ordered wide reads.
  They cover 14 widths, dropped columns, changed defaults, variable
  length updates, deletes, rollback to a savepoint and commit.
  Seeds 190731 and 194820 without that option matched 3084 more
  statements. The 432 size checks, 72 boundary queries, 288 slot
  queries, 480 matrix queries, 2048 filter checks, 1477 numeric
  checks and the 4097-row history fixture also matched.
- The expanded recovery.json_storage case checks 257 wide rows
  across a forced shutdown with an uncommitted change and a
  subsequent clean restart. Release CI passed all 115 cases.
  The nine JSON suites passed, as did
  pgtest selections of 7, 169, 106 and 54 cases, 27 JSON and
  executor tests, and the architecture check. Clippy passed for
  storage-row. Broader Clippy runs still emit existing warnings.
- Local Linux seekdb_test passed all 26 JSON cases. The assertions
  on values, snapshots and metadata remain applicable. The broader
  selection matched the baseline files byte for byte, including
  the existing pg024_transactions_trigger_statement_snapshot
  failure (30 of 31 passed). The external pipeline is pending.

### JSONB comparison, grouping and catalog reads

A scan in a transaction that created its table spent time reopening
type declarations. For an eight-row stored-path sum, a diagnostic
read trace showed 18 reads each of two pg_type blocks. The transaction
now checks its existing catalog invalidations under the publication
guard. An unaffected slot is reusable only within the snapshot's
version fence. A retired owner, a changed slot or a newer generation
still disqualifies it. Private DDL continues to disable whole-plan
reuse. This adds no persistent cache.

JSONB comparisons now walk borrowed binary nodes with an explicit
stack. Equal encoded subtrees of up to 4096 bytes can skip descent.
Different encodings still need semantic comparison because numeric
scale is visible in output and ignored for equality. Under C collation
the SQL comparator returns the first differing string byte difference
or a signed unit for a proper prefix. A normalized sign alone would
give the wrong value for `jsonb_cmp('"a"', '"A"')`, which returns 32.

For unordered scans with hashable keys the planner can select the
existing hash aggregate for JSONB. A typed key records container
counts, length-delimited keys and scalar data. It normalizes numeric
scale, distinguishes SQL NULL from JSON null and keeps the original
value for output. A hash collision still requires equality of the
entire key. Scratch capacity counts toward the reservation.
The measured grouping plan scanned 1024 rows and emitted 128 groups.
The earlier sorted version spent 38.61% of sampled CPU in memcmp.
Across 5000 checked hash queries a five-second CPU sample instead
found 10.16% in memmove and 5.82% in the key walk itself. These
profiles diagnose separate builds and are outside the timings below.

#### Release measurements

[Raw measurements and SQL](json-comparison.json) contain 65808
observations, including intermediate builds. Use
[the driver](../../../tests/pg_regress/json_stream_compare.py)
at 0f962c6967 on disposable databases. Build with
`cargo build --release --offline --locked -p server --bin seekdb`.
The shared Linux host also ran regression and build jobs. Each
comparison used six fresh server starts per engine, local TCP,
`--sql-cpu 7`, 12 MB PostgreSQL shared buffers and 64 kB work
memory for the read fixtures. A is the baseline, B the tested build
and C PostgreSQL 19 154617c64f. Orders were ABC, BCA, CAB, CBA,
BAC and ACB. Each round runs forward and backward after one checked
warmup per query. Setup and warmup are excluded.

- `order` uses `--rounds 4 --workloads ordering` with A at 570966583b
  (r215), B at r216, r217 or r218. The two documents share a nested
  array and differ in the representation of a number. Half compare
  equal. The sort reads the first 128 rows in document and ID order.
- `rows` uses `--rounds 8 --workloads committed storage` with A at
  c5ad1ff8a8 (r213), B at r215 through r218. The four shapes are
  eight short rows, eight with 1 MiB selected padding, eight with
  1 MiB unselected padding and 2048 short rows.
- `sparse` uses the same builds and `--rounds 6 --workloads sparse
  sparse_tx sparse_insert sparse_dml`. Omit the last workload for
  r215 and r216. Each fixture has 2048 rows and 0, 64 or 256 unused
  columns. The reads see committed rows, private DDL plus rows, or
  private rows on a previously committed schema. The insert workload
  times the write only and checks its result before rollback.
- `dmlr218` repeats only `--rounds 6 --workloads sparse_dml`
  with fresh servers to check sensitivity to the preceding workloads.

The main comparison uses B at 0f962c6967 (r218). Elapsed and SQL
thread CPU changes are relative to A. Negative changes mean lower
cost. Speed is median PG elapsed divided by median B elapsed.
P95 uses nearest rank. Each query has 48, 96 or 72 observations per
engine for ordering, row or sparse workloads respectively. All
100 zero increments from Linux schedstat are retained across builds.

| Query | A ms | B ms | PG ms | Speed | Elapsed change | CPU change | A P95 ms | B P95 ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `ordering-cmp` | 7.001 | 3.093 | 1.566 | 50.6% | -55.8% | -58.5% | 14.837 | 5.984 |
| `ordering-equal` | 7.526 | 3.237 | 1.661 | 51.3% | -57.0% | -59.6% | 18.324 | 13.629 |
| `ordering-less` | 8.110 | 3.514 | 1.794 | 51.1% | -56.7% | -61.5% | 21.806 | 11.935 |
| `ordering-sort` | 12.977 | 4.714 | 5.527 | 117.2% | -63.7% | -66.2% | 31.188 | 16.763 |
| `ordering-group` | 30.891 | 4.871 | 2.641 | 54.2% | -84.2% | -83.6% | 47.375 | 15.706 |
| `sparse-0_member` | 7.623 | 6.799 | 1.624 | 23.9% | -10.8% | -7.5% | 24.228 | 15.489 |
| `sparse-0_stored` | 9.077 | 8.924 | 2.413 | 27.0% | -1.7% | -1.1% | 21.437 | 20.079 |
| `sparse-64_member` | 8.558 | 7.706 | 2.206 | 28.6% | -9.9% | -3.4% | 17.337 | 19.027 |
| `sparse-64_stored` | 9.940 | 9.217 | 3.542 | 38.4% | -7.3% | -0.5% | 25.594 | 27.333 |
| `sparse-256_member` | 9.337 | 9.187 | 3.522 | 38.3% | -1.6% | -3.1% | 21.401 | 24.071 |
| `sparse-256_stored` | 10.208 | 10.261 | 4.572 | 44.6% | +0.5% | +1.6% | 19.177 | 24.632 |
| `sparse_tx-0_member` | 9.659 | 7.767 | 1.572 | 20.2% | -19.6% | -19.4% | 26.315 | 20.650 |
| `sparse_tx-0_stored` | 10.432 | 9.316 | 3.002 | 32.2% | -10.7% | -11.1% | 24.512 | 20.342 |
| `sparse_tx-64_member` | 13.791 | 9.171 | 2.009 | 21.9% | -33.5% | -31.5% | 27.109 | 21.651 |
| `sparse_tx-64_stored` | 14.017 | 11.059 | 2.919 | 26.4% | -21.1% | -25.4% | 28.308 | 25.795 |
| `sparse_tx-256_member` | 22.212 | 10.736 | 3.603 | 33.6% | -51.7% | -52.0% | 42.736 | 22.895 |
| `sparse_tx-256_stored` | 22.292 | 12.304 | 4.476 | 36.4% | -44.8% | -45.5% | 36.880 | 22.606 |
| `sparse_insert-0` | 35.802 | 35.412 | 11.188 | 31.6% | -1.1% | -1.8% | 64.490 | 57.385 |
| `sparse_insert-64` | 60.320 | 57.613 | 13.426 | 23.3% | -4.5% | -5.4% | 117.906 | 145.379 |
| `sparse_insert-256` | 125.701 | 128.166 | 21.453 | 16.7% | +2.0% | -5.5% | 283.959 | 287.552 |
| `sparse_dml-0_member` | 9.991 | 7.926 | 1.592 | 20.1% | -20.7% | -10.6% | 15.911 | 19.365 |
| `sparse_dml-0_stored` | 10.876 | 9.349 | 2.446 | 26.2% | -14.0% | -19.0% | 21.627 | 31.733 |
| `sparse_dml-64_member` | 12.258 | 8.532 | 2.097 | 24.6% | -30.4% | -31.1% | 26.963 | 23.962 |
| `sparse_dml-64_stored` | 13.284 | 9.654 | 3.004 | 31.1% | -27.3% | -30.9% | 36.569 | 35.131 |
| `sparse_dml-256_member` | 10.350 | 11.570 | 3.868 | 33.4% | +11.8% | -2.7% | 78.135 | 70.275 |
| `sparse_dml-256_stored` | 11.826 | 14.907 | 4.325 | 29.0% | +26.1% | +1.4% | 61.573 | 54.544 |
| `committed-small_id` | 1.048 | 0.866 | 0.421 | 48.6% | -17.4% | -7.0% | 9.197 | 11.988 |
| `committed-small_member` | 1.338 | 1.092 | 0.503 | 46.1% | -18.3% | -5.9% | 13.940 | 9.423 |
| `committed-small_stored` | 0.975 | 1.042 | 0.447 | 42.9% | +6.9% | -1.8% | 13.066 | 13.448 |
| `committed-small_constant` | 1.062 | 1.066 | 0.467 | 43.8% | +0.5% | +1.9% | 12.228 | 12.405 |
| `committed-small_table` | 0.901 | 0.882 | 0.453 | 51.4% | -2.1% | +1.3% | 9.556 | 10.694 |
| `committed-large_id` | 0.674 | 0.645 | 0.320 | 49.6% | -4.3% | +1.7% | 4.706 | 4.304 |
| `committed-large_member` | 3.489 | 3.265 | 2.665 | 81.6% | -6.4% | -5.5% | 10.665 | 9.993 |
| `committed-large_stored` | 3.364 | 3.252 | 2.892 | 88.9% | -3.3% | -0.7% | 11.146 | 7.911 |
| `committed-large_constant` | 3.597 | 3.516 | 2.962 | 84.2% | -2.2% | +0.2% | 15.182 | 11.446 |
| `committed-large_table` | 2.696 | 2.670 | 3.596 | 134.7% | -1.0% | -0.6% | 9.222 | 10.711 |
| `committed-unused_id` | 0.648 | 0.721 | 0.337 | 46.8% | +11.2% | +4.0% | 10.953 | 6.847 |
| `committed-unused_member` | 0.959 | 0.966 | 0.414 | 42.8% | +0.8% | +1.7% | 12.073 | 8.303 |
| `committed-unused_stored` | 1.167 | 0.980 | 0.478 | 48.8% | -16.0% | -1.0% | 10.182 | 8.505 |
| `committed-unused_constant` | 1.146 | 1.168 | 0.605 | 51.8% | +1.9% | +3.6% | 10.795 | 10.758 |
| `committed-unused_table` | 1.224 | 1.179 | 0.668 | 56.6% | -3.7% | -4.7% | 10.781 | 10.855 |
| `committed-many_id` | 3.739 | 3.600 | 0.842 | 23.4% | -3.7% | -0.1% | 13.293 | 11.212 |
| `committed-many_member` | 7.775 | 7.558 | 1.417 | 18.7% | -2.8% | -4.3% | 20.988 | 17.440 |
| `committed-many_stored` | 7.887 | 7.697 | 1.876 | 24.4% | -2.4% | -1.4% | 16.111 | 18.052 |
| `committed-many_constant` | 7.975 | 8.228 | 1.970 | 23.9% | +3.2% | +0.9% | 18.615 | 18.127 |
| `committed-many_table` | 14.182 | 14.331 | 3.716 | 25.9% | +1.1% | +0.2% | 34.567 | 23.846 |
| `storage-small_id` | 4.705 | 2.602 | 0.667 | 25.6% | -44.7% | -45.1% | 38.385 | 24.450 |
| `storage-small_member` | 7.481 | 3.912 | 0.754 | 19.3% | -47.7% | -54.0% | 28.727 | 18.559 |
| `storage-small_stored` | 5.987 | 3.722 | 0.780 | 21.0% | -37.8% | -41.9% | 19.155 | 16.575 |
| `storage-small_constant` | 5.317 | 3.606 | 0.688 | 19.1% | -32.2% | -42.6% | 35.795 | 18.004 |
| `storage-small_table` | 4.154 | 3.167 | 0.773 | 24.4% | -23.8% | -35.6% | 19.644 | 15.371 |
| `storage-large_id` | 4.394 | 3.075 | 0.642 | 20.9% | -30.0% | -38.8% | 23.375 | 22.995 |
| `storage-large_member` | 8.967 | 4.801 | 3.289 | 68.5% | -46.5% | -52.9% | 72.062 | 32.488 |
| `storage-large_stored` | 7.861 | 4.530 | 3.127 | 69.0% | -42.4% | -48.3% | 25.611 | 34.759 |
| `storage-large_constant` | 6.658 | 3.860 | 3.103 | 80.4% | -42.0% | -52.1% | 29.117 | 16.834 |
| `storage-large_table` | 4.963 | 3.095 | 3.604 | 116.5% | -37.6% | -40.7% | 19.444 | 8.081 |
| `storage-unused_id` | 4.861 | 2.962 | 0.706 | 23.8% | -39.1% | -41.5% | 17.266 | 17.842 |
| `storage-unused_member` | 7.451 | 4.143 | 0.764 | 18.4% | -44.4% | -52.4% | 35.495 | 30.283 |
| `storage-unused_stored` | 5.608 | 2.836 | 0.688 | 24.3% | -49.4% | -46.3% | 25.830 | 12.818 |
| `storage-unused_constant` | 5.831 | 3.439 | 0.715 | 20.8% | -41.0% | -42.8% | 21.269 | 13.268 |
| `storage-unused_table` | 4.905 | 3.135 | 0.846 | 27.0% | -36.1% | -40.1% | 19.796 | 13.872 |
| `storage-many_id` | 7.953 | 6.153 | 1.077 | 17.5% | -22.6% | -20.8% | 22.881 | 20.688 |
| `storage-many_member` | 16.620 | 11.671 | 1.579 | 13.5% | -29.8% | -26.7% | 56.695 | 56.425 |
| `storage-many_stored` | 18.125 | 15.794 | 2.350 | 14.9% | -12.9% | -15.5% | 67.089 | 90.658 |
| `storage-many_constant` | 17.279 | 13.647 | 2.240 | 16.4% | -21.0% | -16.4% | 58.826 | 50.135 |
| `storage-many_table` | 22.608 | 22.704 | 3.962 | 17.5% | +0.4% | -7.4% | 104.416 | 82.338 |

Seven of these 66 measurements reach 80% of PG speed, two fall
between 60% and 80%, and 57 are below 60%. This selection emphasizes
slow scans and includes non-JSON controls. It cannot estimate coverage
of the entire JSON subsystem. The sort exceeds the target. Grouping
cuts median elapsed by 84.2% but reaches only 54.2% of PG.
Twelve medians increase. The two largest increases are on the
256-column fixture with pending DML. In the separate run below,
the stored-path median falls by 2.8% while CPU rises 1.7%.
The mixed-run 26.1% increase did not reproduce in isolation.
Neither run demonstrates a reliable improvement for that query.

#### Pending DML measured separately

| Query | A ms | B ms | PG ms | Speed | Elapsed change | CPU change | A P95 ms | B P95 ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `sparse_dml-0_member` | 7.887 | 7.546 | 2.016 | 26.7% | -4.3% | -2.2% | 21.759 | 21.861 |
| `sparse_dml-0_stored` | 11.266 | 10.023 | 4.948 | 49.4% | -11.0% | +1.3% | 21.935 | 22.717 |
| `sparse_dml-64_member` | 9.996 | 8.729 | 2.558 | 29.3% | -12.7% | -0.6% | 23.514 | 20.204 |
| `sparse_dml-64_stored` | 9.399 | 9.664 | 3.207 | 33.2% | +2.8% | +0.9% | 19.369 | 20.570 |
| `sparse_dml-256_member` | 9.520 | 8.989 | 3.643 | 40.5% | -5.6% | -1.7% | 19.476 | 20.222 |
| `sparse_dml-256_stored` | 10.673 | 10.373 | 4.390 | 42.3% | -2.8% | +1.7% | 20.412 | 21.778 |

#### Sorted set output and final timing check

Counts alone missed a visible difference. With hash aggregation
disabled, EXCEPT ALL consumed the first left row and returned the
next two encodings of the same number. PG19 repeats the first left
image. Commit 5f3e1c8902 (r219) keeps that row as the current group
key even when the right side cancels the first copy. This keeps
one row across pulls. The pgtest
[jsonb_grouping](../../../tests/pgtest/cases/dml/t/jsonb_grouping.test)
failed twice before the fix. Both hash settings now match the
reference for the displayed decimal scales. Replay `scaleSql` and
`batchSql` in the raw file to check the representative, including
4096 left rows, 1500 right rows and a read at offset 2048.

The same six ordering permutations were repeated on r219 against
r215. The other timings above are from r218. The final change only
affects sorted set operations, which none of the timed queries uses.

| Query | A ms | B ms | PG ms | Speed | Elapsed change | CPU change | A P95 ms | B P95 ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `ordering-cmp` | 7.365 | 3.471 | 1.516 | 43.7% | -52.9% | -54.0% | 17.877 | 7.559 |
| `ordering-equal` | 7.493 | 3.202 | 1.411 | 44.1% | -57.3% | -53.1% | 11.364 | 5.241 |
| `ordering-less` | 7.253 | 3.575 | 1.408 | 39.4% | -50.7% | -56.5% | 12.694 | 8.500 |
| `ordering-sort` | 9.777 | 4.040 | 4.168 | 103.2% | -58.7% | -60.8% | 16.170 | 7.559 |
| `ordering-group` | 20.653 | 3.585 | 1.947 | 54.3% | -82.6% | -83.8% | 31.206 | 6.394 |

#### Verification

- Replay `orderingSql`, `groupingSql` and `mixedSql` from the raw
  file with `psql -XqAt -v ON_ERROR_STOP=1` on fresh test databases.
  The 3472 output rows for seed 190216 match PG19. The 16384-row
  mixed fixture checks 8112 JSONB groups, 8114 composite groups,
  DISTINCT, EXCEPT ALL, INTERSECT ALL and UNION with hash aggregation
  both enabled and disabled. Both runs match PG19.
- All nine core suites match the pinned reference on r218 and r219.
  Release CI passed 115 of 115. The differential driver matched
  5214 statements across seeds 190731, 194820 and 190212, the last
  with `--wide-rows`, each with 128 cases. The filter and existence
  matrices match on 2048 checks and the numeric fixture on 1477.
- pgtest selections passed 170 JSON and related cases, 106 function
  and lateral cases, 54 policy cases, 207 grouping and set cases,
  and 263 catalog and concurrency cases. The selections overlap.
  Parallel runs sometimes retried catalog.self_description.
  Replaying the same 23 cases from one worker triggered the retry
  on both r213 and r219. Running catalog.pg_type_typdelim immediately
  before catalog.self_description sufficed. The former left a table
  visible in the latter's pg_class query after the restart. Dropping
  the fixture's table and types at the end fixed both single-worker
  reproductions on both builds. All 263 cases passed without retries
  on r219. The expected outputs are unchanged.
  recovery.json_storage passed forced shutdown and clean restart.
- Rust tests passed 145 storage, transaction and engine cases and
  29 JSON, SQL function and execution cases. The key test checks
  625 pairs. Removing scale normalization, skipping a different
  subtree and allowing invalidated catalog slots each failed a
  targeted test. Clippy completed with existing warnings.
  The offline architecture check passed for the workspace and 52
  public APIs using an isolated build directory.
- Local Linux seekdb_test passed 26 JSON cases. The broader run
  matched the existing baseline byte for byte, including the
  pg024_transactions_trigger_statement_snapshot failure (30 of 31).
  Existing assertions on JSON, row visibility and metadata still
  apply. The external downstream pipeline remains pending.

### JSONB construction and JSONPath result reuse

The comparison starts at 5f3e1c8902 (r219). The following revisions
change the work performed per source row or per matched item.

| Build | Revision | Change |
|---|---|---|
| r220 | eaca7baa8c | Encode NULL after checking both column and write constraints. |
| r222 | 46152344cd | Reuse the assignment workspace and row for an ordinary INSERT SELECT source batch. |
| r224 | 34c368da58 | Write SQL scalars into the native JSONB builder. |
| r225 | 88d2b4c99e | Return binary containers for the first item and inline short text projections. |
| r226 | ca499128ed | Share a root wildcard result or gather matching elements from the binary directory. |
| r227 | be9426b456 | Compare normalized decimal, string and boolean scalars directly. |
| r228 | eba2f9a523 | Decode the literal once per scan and compare normalized unsigned integers by length and digits. |

The plain insert path reserves row locators for the actual batch.
It still evaluates defaults and checks each assignment. Triggers,
conflicts, partition routing, temporary tables and RETURNING retain
their existing execution paths. The constructor uses the parser's
key ordering, duplicate removal and scalar encoding. Unsupported
argument types still use the session's conversion rules.

A wildcard over a stored root array can return the immutable input.
For a terminal comparison with a literal, the executor records matching
ordinals. The JSONB encoder reads the original ranges in result order
and emits a directory with the correct canonical display size. The
executor checks its budget for ordinals and output. When an element
needs implicit expansion, or the binary projection would exceed the
available space, the ordinary interpreter can still evaluate the
expression. No speculative result has been sent to the client.
Neither a persistent cache nor a new expression compiler is involved.

#### Release comparison protocol

[Raw timings and test generators](json-throughput.json) record all
33480 measured requests. Use [the comparison driver](../../../tests/pg_regress/json_stream_compare.py)
at d4e0f92cc9 with disposable databases on the same host. The builds
use `cargo build --release --offline --locked -p server --bin seekdb`
and PostgreSQL 19 154617c64f with compiler optimization enabled.
The control is the original build in each row below, the candidate
is the second build and PostgreSQL is the third server.

| Raw key | Control | Candidate | Arguments following `--workloads` |
|---|---|---|---|
| nullr220 | r219 | r220 | sparse_insert sparse sparse_tx sparse_dml |
| insr222 | r220 | r222 | sparse_insert |
| objr224 | r222 | r224 | construction sparse_insert |
| treer225 | r224 | r225 | subtree construction committed |
| selr226 | r225 | r226 | selection |
| predr227 | r226 | r227 | selection |
| scanr228 | r227 | r228 | selection |
| allr228 | r219 | r228 | selection subtree construction ordering committed storage sparse sparse_tx sparse_insert sparse_dml |

Use one `--server LABEL PID DSN` per engine, local TCP, PostgreSQL
shared buffers of 12 MB, `--sql-cpu 7 --rounds 6` and client CPU
affinity 8–13. SQL read fixtures use 64 kB work memory. Run the
servers in orders ABC, BCA, CAB, CBA, BAC and ACB with a fresh
start for each order. Each query has one checked warmup per server
and a forward and reverse pass per round. The driver checks the
aggregate on every iteration. Insert measurements exclude setup,
verification and rollback. The host is shared. In particular the
intermediate measurements overlapped compiler and regression jobs.
Compare each candidate with its simultaneous controls.

The selection queries consume 32 documents containing 256 objects
each. The subtree queries read 512 nested documents with 1 KiB of
padding. Construction uses 2048 stored input rows and includes an
integer sum control. The remaining 66 scenarios repeat the ordering,
storage and sparse table cases above. The results below are from
allr228 alone, with 72 timed observations per query and engine.
Each percentage in the speed column divides the PostgreSQL median
by the candidate median. The changes compare median elapsed time
and SQL thread CPU against the control. P95 uses nearest rank.
The range gives the lowest and highest candidate median across
the six rotations.

The comparison used Linux on a shared Xeon Platinum 8369B with 16
logical CPUs available to the process. The driver records elapsed
time in the client and CPU from the serving thread's schedstat.

| Query | r219 ms | r228 ms | PG ms | Speed | Elapsed change | CPU change | r228 P95 ms | r228 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `selection-wildcard` | 4.802 | 1.427 | 2.349 | 164.6% | -70.3% | -74.1% | 2.822 | 0.863–1.771 |
| `selection-stored` | 10.116 | 3.659 | 2.640 | 72.1% | -63.8% | -65.1% | 5.208 | 2.947–4.444 |
| `selection-dense` | 11.214 | 4.138 | 3.228 | 78.0% | -63.1% | -64.5% | 5.917 | 3.860–4.427 |
| `selection-rare` | 8.534 | 3.175 | 2.050 | 64.6% | -62.8% | -65.2% | 4.243 | 2.379–4.070 |
| `selection-empty` | 7.638 | 2.538 | 1.790 | 70.5% | -66.8% | -67.0% | 3.634 | 2.211–3.099 |
| `subtree-field` | 2.531 | 2.464 | 0.696 | 28.2% | -2.7% | -2.4% | 3.954 | 2.205–3.004 |
| `subtree-stored` | 4.988 | 3.952 | 0.999 | 25.3% | -20.8% | -24.0% | 5.104 | 3.731–4.202 |
| `subtree-wildcard` | 4.253 | 3.056 | 0.921 | 30.1% | -28.1% | -31.0% | 5.013 | 2.888–3.372 |
| `subtree-filter` | 4.627 | 3.102 | 0.908 | 29.3% | -33.0% | -32.8% | 4.541 | 2.827–3.367 |
| `subtree-nested` | 4.855 | 3.576 | 0.994 | 27.8% | -26.3% | -27.3% | 5.233 | 3.017–3.758 |
| `construction-integer` | 1.633 | 1.602 | 0.435 | 27.2% | -1.9% | +2.9% | 2.293 | 1.448–2.005 |
| `construction-object` | 11.072 | 6.285 | 1.809 | 28.8% | -43.2% | -42.5% | 9.052 | 6.045–6.895 |
| `construction-duplicate` | 22.209 | 9.884 | 4.234 | 42.8% | -55.5% | -56.2% | 14.680 | 9.313–10.566 |
| `construction-array` | 14.015 | 6.975 | 1.968 | 28.2% | -50.2% | -51.1% | 10.264 | 6.677–7.387 |
| `ordering-cmp` | 2.128 | 2.191 | 1.102 | 50.3% | +3.0% | -1.5% | 3.666 | 1.964–2.511 |
| `ordering-equal` | 2.255 | 2.228 | 1.040 | 46.7% | -1.2% | +0.3% | 2.822 | 1.968–2.404 |
| `ordering-less` | 2.153 | 2.168 | 0.987 | 45.6% | +0.7% | -0.4% | 3.872 | 2.021–2.868 |
| `ordering-sort` | 3.099 | 3.207 | 3.493 | 108.9% | +3.5% | +3.3% | 6.147 | 2.966–5.570 |
| `ordering-group` | 3.105 | 3.120 | 1.651 | 52.9% | +0.5% | -3.6% | 10.242 | 2.673–5.424 |
| `committed-small_id` | 0.738 | 0.623 | 0.322 | 51.7% | -15.6% | +1.5% | 3.058 | 0.473–1.162 |
| `committed-small_member` | 0.750 | 0.749 | 0.279 | 37.3% | -0.2% | +0.4% | 1.712 | 0.605–0.879 |
| `committed-small_stored` | 0.726 | 0.680 | 0.301 | 44.2% | -6.3% | -0.7% | 1.212 | 0.599–0.798 |
| `committed-small_constant` | 0.676 | 0.728 | 0.274 | 37.7% | +7.5% | +1.1% | 1.889 | 0.642–1.050 |
| `committed-small_table` | 0.722 | 0.686 | 0.319 | 46.5% | -5.0% | -2.1% | 1.068 | 0.638–0.745 |
| `committed-large_id` | 0.514 | 0.496 | 0.238 | 47.9% | -3.4% | -2.9% | 0.829 | 0.457–0.572 |
| `committed-large_member` | 2.816 | 2.700 | 2.182 | 80.8% | -4.1% | -7.3% | 5.571 | 2.424–3.548 |
| `committed-large_stored` | 2.918 | 2.894 | 2.344 | 81.0% | -0.8% | +1.3% | 8.805 | 2.334–6.380 |
| `committed-large_constant` | 3.130 | 3.215 | 2.403 | 74.7% | +2.7% | -4.6% | 8.891 | 2.639–5.005 |
| `committed-large_table` | 2.279 | 2.093 | 3.100 | 148.1% | -8.2% | -4.8% | 6.389 | 1.611–3.257 |
| `committed-unused_id` | 0.571 | 0.558 | 0.289 | 51.8% | -2.3% | -3.0% | 1.307 | 0.426–0.854 |
| `committed-unused_member` | 0.737 | 0.789 | 0.282 | 35.8% | +7.1% | +3.9% | 1.718 | 0.580–1.042 |
| `committed-unused_stored` | 0.762 | 0.779 | 0.315 | 40.5% | +2.3% | -3.9% | 2.401 | 0.622–1.745 |
| `committed-unused_constant` | 0.735 | 0.744 | 0.300 | 40.4% | +1.1% | +7.8% | 9.501 | 0.619–2.727 |
| `committed-unused_table` | 0.723 | 0.752 | 0.345 | 45.9% | +4.0% | -2.4% | 1.943 | 0.602–1.093 |
| `committed-many_id` | 2.847 | 2.931 | 0.545 | 18.6% | +2.9% | -3.7% | 4.230 | 2.152–3.344 |
| `committed-many_member` | 5.740 | 5.652 | 1.071 | 18.9% | -1.5% | -1.3% | 9.186 | 4.436–6.739 |
| `committed-many_stored` | 6.760 | 6.310 | 1.588 | 25.2% | -6.7% | -4.0% | 9.236 | 5.380–7.805 |
| `committed-many_constant` | 6.540 | 5.775 | 1.572 | 27.2% | -11.7% | -9.1% | 8.575 | 5.239–7.713 |
| `committed-many_table` | 11.612 | 12.050 | 2.813 | 23.3% | +3.8% | +6.2% | 17.326 | 8.907–14.086 |
| `storage-small_id` | 1.785 | 1.655 | 0.377 | 22.8% | -7.3% | +4.7% | 4.623 | 1.304–2.180 |
| `storage-small_member` | 2.204 | 2.250 | 0.404 | 17.9% | +2.1% | -1.4% | 4.087 | 1.951–2.900 |
| `storage-small_stored` | 2.125 | 2.191 | 0.372 | 17.0% | +3.1% | -1.9% | 3.558 | 1.704–3.029 |
| `storage-small_constant` | 2.011 | 2.222 | 0.369 | 16.6% | +10.5% | +0.0% | 4.639 | 1.727–2.591 |
| `storage-small_table` | 1.965 | 1.903 | 0.452 | 23.7% | -3.1% | +1.8% | 4.272 | 1.781–2.212 |
| `storage-large_id` | 1.660 | 1.623 | 0.317 | 19.6% | -2.2% | +0.6% | 3.176 | 1.322–2.601 |
| `storage-large_member` | 2.248 | 2.210 | 2.180 | 98.6% | -1.7% | +0.5% | 4.009 | 1.898–2.789 |
| `storage-large_stored` | 2.119 | 2.091 | 2.253 | 107.7% | -1.3% | -0.3% | 3.667 | 1.813–3.122 |
| `storage-large_constant` | 2.298 | 2.330 | 2.352 | 101.0% | +1.4% | +7.7% | 4.042 | 1.959–3.425 |
| `storage-large_table` | 2.159 | 2.263 | 2.995 | 132.3% | +4.9% | +8.6% | 4.160 | 2.098–2.342 |
| `storage-unused_id` | 1.452 | 1.594 | 0.312 | 19.6% | +9.8% | +4.7% | 3.552 | 1.250–2.338 |
| `storage-unused_member` | 1.969 | 2.027 | 0.372 | 18.3% | +2.9% | -0.7% | 3.671 | 1.180–2.328 |
| `storage-unused_stored` | 1.850 | 1.891 | 0.351 | 18.5% | +2.2% | -0.2% | 3.213 | 1.597–2.267 |
| `storage-unused_constant` | 1.906 | 1.968 | 0.346 | 17.6% | +3.3% | -0.9% | 3.225 | 1.573–2.318 |
| `storage-unused_table` | 1.744 | 1.699 | 0.398 | 23.4% | -2.5% | -1.4% | 3.493 | 1.521–2.384 |
| `storage-many_id` | 3.504 | 3.567 | 0.608 | 17.1% | +1.8% | +1.1% | 9.099 | 2.765–6.256 |
| `storage-many_member` | 6.362 | 6.842 | 0.986 | 14.4% | +7.5% | +5.1% | 12.857 | 5.353–9.760 |
| `storage-many_stored` | 8.171 | 7.713 | 1.587 | 20.6% | -5.6% | -3.4% | 14.319 | 6.549–11.295 |
| `storage-many_constant` | 8.721 | 8.600 | 1.624 | 18.9% | -1.4% | -7.6% | 18.016 | 6.917–14.568 |
| `storage-many_table` | 12.416 | 12.676 | 2.771 | 21.9% | +2.1% | +0.5% | 27.261 | 11.688–21.971 |
| `sparse-0_member` | 3.904 | 3.875 | 0.861 | 22.2% | -0.8% | -2.9% | 7.977 | 3.215–6.759 |
| `sparse-0_stored` | 5.167 | 5.395 | 1.378 | 25.5% | +4.4% | +0.3% | 9.382 | 4.641–7.459 |
| `sparse-64_member` | 4.733 | 4.666 | 1.200 | 25.7% | -1.4% | -0.2% | 10.903 | 4.076–7.279 |
| `sparse-64_stored` | 5.679 | 5.666 | 1.686 | 29.8% | -0.2% | -1.6% | 7.660 | 4.926–6.179 |
| `sparse-256_member` | 5.008 | 4.973 | 1.906 | 38.3% | -0.7% | -1.5% | 7.125 | 4.373–5.465 |
| `sparse-256_stored` | 6.495 | 6.139 | 2.464 | 40.1% | -5.5% | -3.4% | 9.229 | 5.835–6.991 |
| `sparse_tx-0_member` | 5.238 | 4.879 | 0.992 | 20.3% | -6.8% | -4.4% | 6.720 | 3.995–5.991 |
| `sparse_tx-0_stored` | 5.886 | 5.646 | 1.455 | 25.8% | -4.1% | -4.8% | 7.741 | 4.896–6.806 |
| `sparse_tx-64_member` | 6.868 | 6.460 | 1.181 | 18.3% | -5.9% | -5.7% | 10.198 | 5.231–7.975 |
| `sparse_tx-64_stored` | 7.540 | 6.984 | 1.675 | 24.0% | -7.4% | -7.6% | 10.896 | 6.234–8.925 |
| `sparse_tx-256_member` | 12.004 | 9.447 | 2.021 | 21.4% | -21.3% | -23.0% | 15.294 | 8.507–13.735 |
| `sparse_tx-256_stored` | 12.878 | 10.634 | 2.496 | 23.5% | -17.4% | -19.5% | 13.806 | 9.640–12.968 |
| `sparse_insert-0` | 21.186 | 15.869 | 6.381 | 40.2% | -25.1% | -25.1% | 28.824 | 15.040–18.020 |
| `sparse_insert-64` | 31.550 | 21.997 | 8.011 | 36.4% | -30.3% | -29.1% | 43.081 | 21.053–24.570 |
| `sparse_insert-256` | 58.646 | 41.827 | 13.232 | 31.6% | -28.7% | -35.1% | 58.052 | 37.853–45.619 |
| `sparse_dml-0_member` | 5.330 | 4.984 | 0.884 | 17.7% | -6.5% | -6.0% | 8.933 | 3.387–6.533 |
| `sparse_dml-0_stored` | 6.053 | 5.801 | 1.371 | 23.6% | -4.2% | -2.9% | 8.106 | 4.624–6.677 |
| `sparse_dml-64_member` | 6.367 | 5.808 | 1.187 | 20.4% | -8.8% | -8.6% | 13.165 | 3.869–10.481 |
| `sparse_dml-64_stored` | 8.231 | 7.136 | 1.746 | 24.5% | -13.3% | -9.5% | 12.344 | 5.072–12.097 |
| `sparse_dml-256_member` | 5.791 | 5.586 | 2.034 | 36.4% | -3.5% | -4.7% | 30.602 | 4.856–29.868 |
| `sparse_dml-256_stored` | 7.753 | 7.201 | 2.738 | 38.0% | -7.1% | -5.5% | 32.912 | 6.004–31.485 |

The candidate reached 80% in 9 of 80 cases, including 6 at or
above parity. There were 66 below 60% and none below 10%. Latency
fell in 55 cases and rose in 25. SQL thread CPU rose in 22. These
counts include the controls. All 62 zero schedstat deltas in the
published runs are retained. The final six rotations ran after the
release builds and regression jobs. The end of an architecture
check overlapped the start on separate CPUs.

The largest gains include stored path filtering (10.116 to 3.659 ms),
duplicate key construction (22.209 to 9.884 ms) and inserting 2048
documents with 256 unused columns (58.646 to 41.827 ms). The
integer-only committed scan took 2.931 ms against PostgreSQL's
0.545 ms, or 18.6%. The same scan with pending DDL took 3.567 ms
against 0.608 ms. Those gaps remain in the user-visible totals.

#### Separating JSON execution from scan cost

Outside the timing runs, three r228 profiles repeated the
committed-many queries 1400 times each. Every sum was 2098176.
Linux perf sampled the serving thread on CPU 15 with
`-e cpu-clock:u -F 499 --call-graph dwarf,32768` for three seconds.
The percentages are self samples, so the JSON function entries
exclude time in callees.

| Query | Observed samples |
|---|---|
| Integer control | SSTable ReadSelection::collect 10.20%, next_for_decode 6.21%, Huffman table decoding 4.25% |
| Member | memmove 5.15%, ReadSelection::collect 5.08%, eval_kind 4.11%, json_field 2.37% |
| Stored path | memmove 4.99%, ReadSelection::collect 4.16%, EvalValue::into_owned 3.46%, eval_kind 3.39%, JSONPath execute 3.12% |

The integer query omits the JSON input and all path operations.
It still needs relation resolution, a visible row scan and an
aggregate. Comparing it with the JSON queries helps distinguish
work common to both paths. Subtracting the two timings would also
remove different column reads and conversions, so it would not
measure the cost of the JSON interpreter in isolation.

#### Verification

- The two generator scripts in the raw file produce 346 constructor
  statements and 735 array statements. All outputs matched the
  pinned PostgreSQL instance on the final release build. The
  projection cases in dml.jsonpath_stream use PostgreSQL results,
  including repeated values with different scales, late implicit
  array expansion, empty sequences and JSON null.
- All nine core JSON suites passed on r228. Seeds 190731, 194820
  and 190212 matched 1542, 1542 and 2130 statements respectively.
  Each run also checked the JSON_TABLE scan and execution counts.
  The 170 JSON, 106 related executor and 21 constraint cases passed,
  as did the restart, large value, cursor and type checks.
- The 586-case transaction, concurrency, catalog and DML selection
  and 115-case CI schedule passed on both r225 and r227.
  The last product change affects the inner JSONPath loop and the
  normalized integer comparison. The nine suites, path, scalar,
  differential and storage checks were repeated on r228.
- Rust tests passed 145 storage and engine cases and 32 JSON and
  execution cases. The scalar test checks 576 input pairs against
  the binary ordering and checks the error categories for malformed
  and oversized inputs. Swapping the boolean tags in the constructor
  failed the new encoding test. Restoring them passed.
- Clippy completed with warnings. The broad run covered executor,
  JSON, SQL function, values, row format, storage row and SQL. The
  two crates changed by r228 were checked again. The offline
  architecture run checked the workspace and 52 public APIs.
- Local Linux seekdb_test results on r228 matched the baseline
  byte for byte. The JSON cases passed. The expanded set passed
  30 of 31 with the same pg024_transactions_trigger_statement_snapshot
  failure. Existing JSON, metadata and visibility assertions still
  apply. External downstream CI remains pending.

### JSONPath filter and array comparison

Two further changes address the residual filter costs. A separate
CPU sample on r228 found 24.88% self time in memcmp and 11.64% in
field projection for the rare match. The dense case spent 10.79%
in the display length walk and 6.94% in its callback. Both profiles
used the preceding perf settings with 1700 checked queries apiece.

Revision 72fae3b1e9 (r229) resolves a single field name before the
sibling loop. A nonnegative integer literal is checked once and
compared with validated digits by length and then lexicographically.
This preserves full precision. Other numbers still use decimal ordering.
Revision e083a4a767 (r230) uses a wide array's stored display length
when a strictly increasing selection keeps a majority of the children.
Only omitted children and separators need to be deducted. Duplicates
and reverse order stay on the ordinary length calculation.

[Raw measurements](json-selection.json) contain 28080 additional
timed observations. The driver, settings and six rotations are the
same as in the previous comparison. The two selection-only runs use
`--workloads selection`. In intr229 the rare case fell from 2.624 to
1.694 ms. In densr230 the dense case fell from 2.689 to 1.801 ms.
That second comparison also had small increases for the stored path
(2.097 to 2.137 ms) and rare match (1.403 to 1.422 ms). The
selection-only runs overlapped checks on the shared host.

The table uses the full allr230 rerun with the original r219 build,
r230 and PG19. It includes every scenario even when neither change
affects the query. These measurements ran after our builds and
regression checks. The two complete matrices are separate experiments.

| Query | r219 ms | r230 ms | PG ms | Speed | Elapsed change | CPU change | r230 P95 ms | r230 median range (ms) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `selection-wildcard` | 6.009 | 1.527 | 2.646 | 173.3% | -74.6% | -76.9% | 2.195 | 1.040–1.948 |
| `selection-stored` | 10.979 | 2.845 | 2.917 | 102.6% | -74.1% | -76.1% | 4.184 | 2.143–3.720 |
| `selection-dense` | 14.164 | 2.493 | 4.266 | 171.1% | -82.4% | -84.2% | 3.724 | 2.283–3.006 |
| `selection-rare` | 9.092 | 2.251 | 2.234 | 99.2% | -75.2% | -78.3% | 3.969 | 1.674–2.498 |
| `selection-empty` | 9.152 | 1.960 | 2.314 | 118.1% | -78.6% | -79.7% | 4.115 | 1.589–2.398 |
| `subtree-field` | 2.922 | 2.658 | 0.784 | 29.5% | -9.0% | -4.7% | 4.517 | 1.891–3.710 |
| `subtree-stored` | 5.569 | 3.749 | 0.947 | 25.3% | -32.7% | -31.0% | 5.907 | 2.797–5.367 |
| `subtree-wildcard` | 4.887 | 3.380 | 0.926 | 27.4% | -30.8% | -32.8% | 4.779 | 2.387–4.120 |
| `subtree-filter` | 6.645 | 3.876 | 1.165 | 30.1% | -41.7% | -44.0% | 8.404 | 2.586–5.266 |
| `subtree-nested` | 7.061 | 4.861 | 1.232 | 25.3% | -31.2% | -29.7% | 10.427 | 2.982–5.996 |
| `construction-integer` | 2.499 | 2.395 | 0.608 | 25.4% | -4.2% | -2.9% | 7.533 | 1.522–3.765 |
| `construction-object` | 14.825 | 8.889 | 2.466 | 27.7% | -40.0% | -39.8% | 11.051 | 6.078–10.087 |
| `construction-duplicate` | 28.260 | 12.943 | 6.021 | 46.5% | -54.2% | -54.4% | 16.387 | 9.176–14.882 |
| `construction-array` | 21.064 | 10.287 | 2.918 | 28.4% | -51.2% | -49.5% | 13.252 | 7.033–11.168 |
| `ordering-cmp` | 3.570 | 3.364 | 1.503 | 44.7% | -5.8% | -7.3% | 5.490 | 2.266–4.270 |
| `ordering-equal` | 3.661 | 3.551 | 1.591 | 44.8% | -3.0% | -1.5% | 5.070 | 1.989–4.431 |
| `ordering-less` | 3.508 | 3.526 | 1.547 | 43.9% | +0.5% | +7.7% | 7.397 | 2.590–4.365 |
| `ordering-sort` | 4.869 | 4.915 | 4.861 | 98.9% | +0.9% | +9.2% | 6.420 | 3.405–5.493 |
| `ordering-group` | 4.491 | 4.533 | 2.379 | 52.5% | +0.9% | +0.8% | 6.745 | 3.481–5.050 |
| `committed-small_id` | 0.765 | 0.719 | 0.350 | 48.8% | -6.1% | -4.4% | 2.460 | 0.515–1.052 |
| `committed-small_member` | 0.865 | 0.835 | 0.341 | 40.9% | -3.5% | -2.0% | 2.110 | 0.680–1.382 |
| `committed-small_stored` | 0.765 | 0.729 | 0.302 | 41.4% | -4.7% | -2.1% | 1.050 | 0.641–0.880 |
| `committed-small_constant` | 0.819 | 0.780 | 0.310 | 39.7% | -4.8% | -0.1% | 1.172 | 0.664–0.899 |
| `committed-small_table` | 0.788 | 0.807 | 0.398 | 49.3% | +2.5% | +2.7% | 2.981 | 0.617–1.968 |
| `committed-large_id` | 0.590 | 0.553 | 0.252 | 45.6% | -6.4% | -3.4% | 0.926 | 0.474–0.677 |
| `committed-large_member` | 3.148 | 3.294 | 2.557 | 77.6% | +4.6% | +3.8% | 12.551 | 2.227–5.305 |
| `committed-large_stored` | 3.205 | 3.202 | 2.620 | 81.8% | -0.1% | -3.1% | 7.292 | 2.542–5.905 |
| `committed-large_constant` | 3.390 | 3.129 | 2.761 | 88.3% | -7.7% | -5.1% | 5.190 | 2.877–4.675 |
| `committed-large_table` | 2.481 | 2.280 | 3.238 | 142.0% | -8.1% | -3.8% | 9.300 | 1.657–6.157 |
| `committed-unused_id` | 0.636 | 0.590 | 0.272 | 46.1% | -7.2% | -4.6% | 1.438 | 0.473–0.887 |
| `committed-unused_member` | 0.832 | 0.813 | 0.308 | 37.9% | -2.3% | -2.1% | 1.755 | 0.627–1.231 |
| `committed-unused_stored` | 0.800 | 0.777 | 0.305 | 39.3% | -3.0% | -4.0% | 2.096 | 0.635–1.797 |
| `committed-unused_constant` | 0.844 | 0.834 | 0.357 | 42.8% | -1.2% | -5.4% | 1.548 | 0.657–1.025 |
| `committed-unused_table` | 0.725 | 0.733 | 0.341 | 46.5% | +1.1% | +0.8% | 1.198 | 0.566–0.848 |
| `committed-many_id` | 2.829 | 2.891 | 0.540 | 18.7% | +2.2% | -3.1% | 4.989 | 2.135–3.837 |
| `committed-many_member` | 6.080 | 5.411 | 1.076 | 19.9% | -11.0% | -8.0% | 11.503 | 4.248–8.832 |
| `committed-many_stored` | 6.406 | 6.784 | 1.559 | 23.0% | +5.9% | +3.3% | 9.828 | 5.591–9.226 |
| `committed-many_constant` | 7.451 | 7.120 | 1.758 | 24.7% | -4.5% | +0.1% | 11.596 | 5.023–8.813 |
| `committed-many_table` | 13.276 | 13.493 | 3.356 | 24.9% | +1.6% | -0.7% | 16.748 | 9.411–14.351 |
| `storage-small_id` | 2.335 | 3.053 | 0.565 | 18.5% | +30.7% | +10.1% | 12.268 | 1.595–4.298 |
| `storage-small_member` | 3.138 | 3.414 | 0.615 | 18.0% | +8.8% | -0.7% | 10.256 | 2.305–5.073 |
| `storage-small_stored` | 2.882 | 2.977 | 0.594 | 20.0% | +3.3% | -2.7% | 9.499 | 1.460–4.985 |
| `storage-small_constant` | 2.883 | 2.913 | 0.617 | 21.2% | +1.0% | -0.6% | 8.860 | 1.355–3.759 |
| `storage-small_table` | 2.733 | 2.775 | 0.651 | 23.5% | +1.5% | -9.5% | 27.313 | 1.500–10.866 |
| `storage-large_id` | 2.669 | 2.711 | 0.547 | 20.2% | +1.6% | -8.0% | 31.663 | 1.506–23.049 |
| `storage-large_member` | 3.502 | 3.340 | 2.839 | 85.0% | -4.6% | -5.5% | 20.415 | 1.746–10.876 |
| `storage-large_stored` | 4.085 | 3.404 | 2.983 | 87.6% | -16.7% | -2.6% | 18.401 | 1.938–10.192 |
| `storage-large_constant` | 3.360 | 3.257 | 2.803 | 86.1% | -3.1% | -4.2% | 17.936 | 1.626–8.512 |
| `storage-large_table` | 2.929 | 2.799 | 3.305 | 118.1% | -4.5% | -8.0% | 15.237 | 1.772–5.141 |
| `storage-unused_id` | 2.542 | 2.726 | 0.601 | 22.0% | +7.2% | -7.7% | 11.069 | 1.680–4.164 |
| `storage-unused_member` | 3.151 | 3.284 | 0.682 | 20.8% | +4.2% | -6.9% | 16.967 | 1.669–5.931 |
| `storage-unused_stored` | 2.954 | 3.117 | 0.555 | 17.8% | +5.5% | -2.2% | 12.970 | 1.934–4.629 |
| `storage-unused_constant` | 3.238 | 2.812 | 0.674 | 24.0% | -13.2% | -8.6% | 23.662 | 2.331–5.352 |
| `storage-unused_table` | 2.828 | 2.751 | 0.657 | 23.9% | -2.7% | +0.6% | 5.602 | 1.780–3.559 |
| `storage-many_id` | 4.346 | 4.251 | 0.776 | 18.3% | -2.2% | -0.7% | 33.095 | 2.966–7.952 |
| `storage-many_member` | 9.171 | 8.922 | 1.298 | 14.5% | -2.7% | -0.6% | 17.276 | 6.346–10.297 |
| `storage-many_stored` | 11.506 | 10.826 | 2.215 | 20.5% | -5.9% | -4.1% | 50.717 | 7.408–34.194 |
| `storage-many_constant` | 9.466 | 9.893 | 1.896 | 19.2% | +4.5% | +2.5% | 17.536 | 7.584–14.077 |
| `storage-many_table` | 15.722 | 15.737 | 3.458 | 22.0% | +0.1% | -0.4% | 31.785 | 13.569–23.066 |
| `sparse-0_member` | 6.406 | 5.959 | 1.209 | 20.3% | -7.0% | -6.5% | 14.753 | 3.847–14.094 |
| `sparse-0_stored` | 7.876 | 7.902 | 1.979 | 25.0% | +0.3% | -2.1% | 15.844 | 4.996–12.602 |
| `sparse-64_member` | 7.016 | 6.612 | 1.609 | 24.3% | -5.8% | -5.2% | 7.903 | 4.365–7.374 |
| `sparse-64_stored` | 8.199 | 8.374 | 2.442 | 29.2% | +2.1% | +1.1% | 14.094 | 5.393–9.062 |
| `sparse-256_member` | 6.679 | 6.645 | 2.952 | 44.4% | -0.5% | -2.5% | 13.580 | 5.450–11.955 |
| `sparse-256_stored` | 8.230 | 8.230 | 3.526 | 42.8% | -0.0% | -1.8% | 23.128 | 6.489–19.012 |
| `sparse_tx-0_member` | 5.968 | 5.801 | 1.163 | 20.0% | -2.8% | -0.3% | 10.265 | 4.724–8.746 |
| `sparse_tx-0_stored` | 8.455 | 8.287 | 1.989 | 24.0% | -2.0% | -6.7% | 16.604 | 6.330–9.459 |
| `sparse_tx-64_member` | 9.930 | 9.108 | 1.725 | 18.9% | -8.3% | -3.5% | 13.309 | 7.622–10.290 |
| `sparse_tx-64_stored` | 10.042 | 9.914 | 2.263 | 22.8% | -1.3% | -0.9% | 16.569 | 8.386–12.222 |
| `sparse_tx-256_member` | 14.029 | 14.115 | 3.148 | 22.3% | +0.6% | +0.3% | 31.649 | 12.692–29.648 |
| `sparse_tx-256_stored` | 14.395 | 15.404 | 3.697 | 24.0% | +7.0% | +4.6% | 29.743 | 12.144–26.360 |
| `sparse_insert-0` | 33.360 | 24.080 | 10.577 | 43.9% | -27.8% | -24.9% | 43.051 | 17.459–28.310 |
| `sparse_insert-64` | 44.917 | 31.261 | 10.618 | 34.0% | -30.4% | -36.4% | 55.674 | 22.145–33.339 |
| `sparse_insert-256` | 83.267 | 55.657 | 18.176 | 32.7% | -33.2% | -38.1% | 97.099 | 48.510–67.315 |
| `sparse_dml-0_member` | 9.510 | 8.550 | 1.345 | 15.7% | -10.1% | -10.0% | 14.968 | 6.246–11.354 |
| `sparse_dml-0_stored` | 7.813 | 8.375 | 1.769 | 21.1% | +7.2% | +0.5% | 21.346 | 4.746–13.774 |
| `sparse_dml-64_member` | 9.193 | 9.597 | 1.426 | 14.9% | +4.4% | +4.3% | 15.061 | 4.580–14.309 |
| `sparse_dml-64_stored` | 9.451 | 11.148 | 2.088 | 18.7% | +18.0% | +20.0% | 16.212 | 6.159–15.749 |
| `sparse_dml-256_member` | 6.205 | 7.754 | 2.228 | 28.7% | +25.0% | +23.5% | 28.708 | 5.022–27.319 |
| `sparse_dml-256_stored` | 8.753 | 9.574 | 3.042 | 31.8% | +9.4% | +6.4% | 34.383 | 6.730–29.892 |

Across all 80 workloads 13 reached the 80% target and 6 reached
parity or better. 66 were below 60%. The five selection queries
ranged from 99.2% to 173.3%. Their results do not establish
performance for arbitrary predicates or document sizes. Relative
to r219, 29 cases had a higher elapsed median and 19 had a
higher CPU median. The largest relative elapsed increase was
30.7% for `storage-small_id`. The raw data including the isolated run retain all 24
zero CPU increments.

The 2048-row integer-only sum reached 18.7% on committed data and
18.3% with a private schema. Neither statement invokes the JSON
evaluator. Closing the end-to-end gap requires work on shared
execution and storage paths as well as JSON. These controls and
all below-target measurements remain part of the acceptance set.

A separate `--workloads storage committed` run (isolatedr230)
repeated the 40 scan cases. It overlapped the architecture check
and other builds on a busy host. For storage-small_id the control
and candidate elapsed medians were 4.713 and 4.203 ms. CPU rose
3.2%. The elapsed regression from the full run did not repeat, but
the candidate's six rotation medians ranged from 2.259 to 13.171 ms.
For storage-small_member elapsed time rose 31.9% and CPU rose 3.8%.
This spread leaves the short-query regressions unresolved. The
isolated run does not replace any observations in the main table.

The 33 Rust JSON and execution tests passed, including exact budget
checks across dense selections with omitted leading, intermediate
and trailing siblings. A mutation that retained an omitted separator
failed the new test. After restoration all 15 JSONB tests passed.
The nine core suites, 5214 generated statements, the 346 and 735
statement sets above, restart and cursor checks, and the 170, 106
and 21 case pgtest selections passed on r230. Seed 190230 added
600 queries exercising array, first-item and existence functions
together on integers wider than 64 bits, scales, negative zero,
mixed types and quoted keys. Results matched PG19. The raw file
includes this generator. Clippy completed with warnings. Offline
architecture checks passed for the workspace and all 52 public
APIs on r230. The Linux
downstream results matched the earlier baseline including the
existing pg024 failure. The external pipeline remains pending.

[Projected scans and encoding](json-projected-scans.md) covers the
later 16,384-row controls, the full scan matrix, JSONB encoding and
the remaining performance gaps through r260.
[Resident and published pages](json-scan-pages.md) covers the subsequent
block size, point read and scan page comparisons.
[Scalar projections](json-scalar-projections.md) records the catalog,
JSONB constructor and integer projection changes through r270.
Sixteen of 80 queries reached the 80% threshold in that full run.
[Borrowed batches](json-borrowed-batches.md) records the allocation
probe and the r272 repeat, which also reached the threshold in 16 queries.

### SQL/JSON response handling

The [format tests](../../../tests/pgtest/cases/dml/t/sql_json_format.test)
exercise formatted PASSING variables, string output types and the
table-level error policy for nested row paths. A local pg_regress run
against 31 unchanged seekdb_test cases at 985c9b6e66 passed 31 on
PostgreSQL 19.0, 27 on 4134986071 and 30 on b9bcb40edb. Both SeekDB
runs used the same dedicated database setup. The initial failures in
pg150, pg151 and pg152 were resolved. In pg024, the trigger function
still fails to parse at declaration time (42601) and the subsequent
trigger creation cannot find it (42883). Remote CI remains pending.

The [response cases](../../../tests/pgtest/cases/dml/t/sql_json_behavior.test)
exercise cardinality errors, domain constraints, arrays and typed defaults
in scalar calls and JSON_TABLE. They also distinguish PREPARE from EXECUTE
and check recovery after INSERT fails inside a savepoint. Compare the
SQLSTATEs and returned rows with PostgreSQL 19. Use the unchanged upstream
suites to check the corresponding messages, details and hints.

The [window cases](../../../tests/pgtest/cases/dml/t/json_window_filter.test)
check that excluded rows never evaluate their keys or values. The
[temporal cases](../../../tests/pgtest/cases/dml/t/json_temporal_result.test)
cover session time zones, daylight saving time and DateStyle. The
[table cases](../../../tests/pgtest/cases/dml/t/json_table_sublinks.test)
exercise correlated subqueries and three-valued predicates in PASSING.

### Default values and snapshot visibility

The [column history case](../../../tests/pgtest/cases/dml/t/json_storage_defaults.test)
adds JSONB and JSONPath columns to a populated table. Existing rows use
the original default, even after SET or DROP DEFAULT. Encode the catalog
text as a physical field when building the layout. Sending that text
directly to the binary decoder used to raise 22000.
The [cursor](../../../tests/pgtest/cases/dml/t/json_storage_hold.test),
[concurrent reader](../../../tests/pgtest/cases/concurrency/t/json_snapshot.test)
and [restart](../../../tests/pgtest/cases/recovery/t/json_storage.test)
cases cover rollback, snapshot visibility and an interrupted update.

## Million-row JSONB GIN measurements

[The benchmark](../../../tests/pg_regress/json_gin_bench.py) uses a primary key
and a JSONB document containing the same ID, a four-way status, a tag array
and a nested number. Numeric values repeat across fields, so key and value
postings alone cannot prove a match. The benchmark compares every returned
ID including duplicates with the generated sequence. It checks plans for
both the ID query and the aggregate and checks every count.

Use a dedicated, empty database for each server and operator class.
Load and build persist the benchmark objects. The write phase rolls back.
The maintain phase commits changes to the 1,000 rows above the fixture
ID range and removes them. Repeat in a fresh database with
`--opclass jsonb_ops` for the second class.

```bash
bench=(python3 tests/pg_regress/json_gin_bench.py --psql "$PG_BIN/psql" --database "$DSN")
"${bench[@]}" load
"${bench[@]}" scan
"${bench[@]}" build --opclass jsonb_path_ops
"${bench[@]}" read
"${bench[@]}" concurrent --clients 4 --requests 250
for trial in 1 2 3 4 5; do "${bench[@]}" write; done
"${bench[@]}" maintain
```

[Plans and samples](json-gin-samples.json) cover one million rows on
local storage with the pinned PostgreSQL 19 server and client, 128 MiB
work_mem and logical CPUs 2–5. PostgreSQL parallel maintenance, parallel
gather and autovacuum were off. SeekDB used Release builds. The server
with product changes through bf97c233fa built the indexes. The query
measurements include fec9857d04, which changes only posting intersection
and its tests. Each class was the only JSONB index on its table.
Builds and write batches are single observations. The host was shared
and some build and profiling work overlapped. Use these numbers to
locate bottlenecks. A controlled repeat is still needed for acceptance.

| Operator class | Server | Build (s) | Reported index bytes | Insert (ms) | Update (ms) | Delete (ms) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| jsonb_path_ops | PG19 | 5.894 | 57,647,104 | 3.765 | 7.266 | 0.725 |
| jsonb_path_ops | SeekDB | 73.261 | 52,332,526 | 11.380 | 44.742 | 9.148 |
| jsonb_ops | PG19 | 11.193 | 73,023,488 | 8.641 | 12.307 | 1.024 |
| jsonb_ops | SeekDB | 208.041 | 86,364,614 | 14.813 | 55.580 | 14.057 |

Each DML statement affects 1,000 rows inside one transaction. These are
statement latencies. They exclude commit and later maintenance. Index
size comes from `pg_relation_size`. Storage accounting differs between
servers. Device write amplification and WAL volume remain unmeasured.

Count latency below is the median of five psql samples in milliseconds,
after fetching all matching IDs and warming up the count once. Index
scans were requested with `enable_seqscan=off` and verified in EXPLAIN.
The high-match case measures forced index execution. It does not tell
us which plan the optimizer prefers by default.

| Predicate | Hits | PG19 path_ops | SeekDB path_ops | PG19 ops | SeekDB ops |
| --- | ---: | ---: | ---: | ---: | ---: |
| ID 8 or 17 | 2 | 0.153 | 1.899 | 57.373 | 738.917 |
| Nested number and status | 1,000 | 3.456 | 54.387 | 35.442 | 662.509 |
| Nested number filter | 1,000 | 2.288 | 43.643 | 30.268 | 498.971 |
| Status 3 | 250,000 | 218.339 | 5,549.562 | 196.314 | 8,473.809 |
| Absent ID | 0 | 0.080 | 0.877 | 0.159 | 2.876 |

The initial path_ops build exceeded 300 seconds before cancellation was
requested. Profiling found repeated decompression during exact-version
lookups. The point reader now uses the existing row-prefix Bloom filter
while preserving the exact version bound. The [recovery test](../../../tests/pgtest/cases/recovery/t/jsonb_gin_backfill.test)
exercises GIN builds across multiple runs, updates, deletes and restart.

The path_ops nested conjunction fell from 399.654 to 54.387 ms. The
first two direct terms advance in batches of 64. For larger candidate
sets the scan allows four additional posting reads per candidate before
leaving a broad term for heap recheck. These are initial tuning choices.
A partial posting list must never eliminate a candidate. The
[late-match test](../../../tests/pgtest/cases/index/t/jsonb_gin_tail.test)
places all valid IDs beyond the early part of the longer list.

### Avoiding repeated reads during GIN builds and heap rechecks

A fresh builder reads each primary key once. Non-unique entries encode
the locator and the inverted index removes duplicate terms per document.
Unique builds check earlier runs before appending. Commit `6d216d3db8`
uses these guarantees to publish a fresh run without checking every key
against every preceding run again. Replay still validates existing
values at the exact baseline version. In a separate 150,000-row test, we
killed the server during an ordinary GIN build. Recovery preserved the
rows, a sequential scan passed, the same index name could be reused and
all five indexed predicates passed after another restart.

Commit `22f6133d8a` borrows posting bytes while filling the bitmap. For
dense signed locators, a bounded scan merges visible keys with the bitmap
and only decodes matching SQL rows. The scan checks cancellation in gaps.
The initial threshold requires at least 64 hits across multiple bitmap
words and at most eight integer positions per hit on average. Sparse
and variable-length keys retain point scans. The [dense locator test](../../../tests/pgtest/cases/index/t/jsonb_gin_dense.test)
covers negative IDs, gaps, changes, rollback and both bigint extremes.

We repeated the million-row benchmark with `22f6133d8a` on a fresh table
per class, checking each ID and plan again. The settings and units follow
the previous run. Builds are single observations in seconds and queries
are five-sample medians in milliseconds. Validation jobs ran on separate
CPU sets on the same host. Other resource contention was possible.

| Class | Build (s) | ID 8 or 17 | Nested and status | Nested filter | Status 3 | Missing |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| jsonb_path_ops | 33.501 | 2.709 | 74.900 | 63.950 | 2,664.642 | 0.969 |
| jsonb_ops | 49.064 | 4,390.638 | 2,244.031 | 2,209.632 | 4,432.381 | 2.632 |

To compare the read paths, we restarted two copies of the same
path_ops database after write tests and ran the read phase successively
on CPUs 12–15 with three measured samples per query. The 250,000-hit
median went from 25,187.754 ms on `6d216d3db8` to 2,568.612 ms on
`22f6133d8a` (9.81× speedup). Background maintenance ran independently,
and a three-second profile overlapped the earlier version. A follow-up
profile on the new version showed CPU time in SSTable row selection,
cell projection and version merging.

The sparse ops ID query rose from 738.917 ms in the previous fresh run
to 4,390.638 ms. To check sensitivity to the storage state, we repeated
the test on copies of the same ops database after writes, on CPUs 12–15.
One measured count after warmup took 4,010.627 ms on `6d216d3db8`
and 5,515.201 ms on `22f6133d8a`. The 250,000-hit count took
65,350.848 and 4,155.747 ms respectively. These single observations cannot
separate storage maintenance, machine load and code effects.

On another pair of copies, we ran the ID query in reverse version order.
After one EXPLAIN ANALYZE warmup, five counts gave medians of
4,298.290 ms on `6d216d3db8` and 5,540.916 ms on `22f6133d8a`.
Both plans show 20,000 candidates and 19,998 rows removed at recheck.
The values 8 and 17 occur in other fields as well as in the ID.
Each candidate still opens a point scan. A separate four-second profile
on CPUs 8–11 attributed 18.4% of samples to `ZSTD_createDCtx`.

The first path_ops insert took 106.200 ms. Five
more rollback batches after restart on CPUs 8–11 took 9.434–14.724 ms
for the insert. The [samples](json-gin-samples.json) include all these
observations. Both classes remain well below the target of 80% of PG19
throughput. These measurements do not establish tail latency or a
controlled comparison with PG19.

### Skipping unrelated blocks on sparse heap reads

The heap cursor scans versions of a single logical key. Commit
`fe4431ea30` checks the existing row-prefix Bloom filter when the upper
bound is the exclusive end of that key and the directory finds just
one candidate child. Multiple children still go through the full range
reader. The [lifecycle tests](../../../rust/engine/tests/lifecycle.rs)
exercise snapshots and reverse scans across child boundaries and check
the read count on 512 absent binary keys after recovery. Disabling the
filter raised that count to 709 pages, exceeding the test limit of 128.

On a fresh copy of the same restarted ops database, the five ID counts
after EXPLAIN ANALYZE had a median of 1,658.303 ms.
The plan still showed 20,000 candidates and 19,998 rows removed.
Reported shared reads fell from 172,279 to 45,203. For comparison with
the full read phase, the single-query experiment warmed up with EXPLAIN
ANALYZE and omitted the separate ID fetch.

The full benchmark on a newly loaded million-row ops table took
46.854 s to build the index. The table below gives count medians
in milliseconds with the sample count in parentheses. The first two
rows use new copies of the respective post-write databases on CPUs
12–15. The last row used CPUs 2–5. All ten restarted predicates and
five fresh predicates passed ID and plan verification. Both classes
also passed rollback and concurrent snapshot checks.

| Data (samples) | ID 8 or 17 | Nested and status | Nested filter | Status 3 | Missing |
| --- | ---: | ---: | ---: | ---: | ---: |
| path_ops copy (3) | 1.840 | 112.045 | 139.537 | 2,348.427 | 1.060 |
| ops copy (5) | 1,923.796 | 1,525.485 | 1,451.232 | 5,344.218 | 2.194 |
| ops fresh (5) | 857.188 | 805.692 | 613.911 | 4,344.253 | 3.749 |

The fresh and restarted results are separate workloads. On the fresh
ops table the ID median is still 16% above the earlier 738.917 ms.
The single 1,000-row insert, update and delete took 29.366, 84.430 and
32.626 ms respectively, all slower than in the earlier run. Repeat those
measurements under controlled load before attributing the difference to
a particular change. The sparse ops query still pays for many false positives. The changes do not
remove the need for heap rechecks or meet the PG19 performance target.

### Field-qualified postings and compressed builds

On new clusters, `jsonb_ops` stores a 16-bit fingerprint of the nearest
object member with each number, boolean and null. Array steps preserve
that member. An unknown member after a wildcard or recursive descent uses
an inclusive range over every fingerprint for the scalar. Explicit fields
restore the narrower lookup. Strings retain the key and array-element
behavior needed for existence operators. All candidates still go through
heap recheck. This changes the internal key layout. Rebuild any test
`jsonb_ops` index populated by an earlier build before using it here.

The [member case](../../../tests/pgtest/cases/index/t/jsonb_gin_members.test)
exercises both endpoints, a collision, nested arrays, duplicates and
rollback. On the million-row table, the two-ID predicate now visits two
candidates, down from 20,000. The reference plan removes 19,998 rows at
recheck. These are observations for this particular distribution.

Nonunique backfills sort each bounded batch immediately before publication.
Unique indexes still check staged and published keys. The writer borrows
the sorted records and compresses flat cells directly. The log stores a
Zstd frame when the batch saves at least one eighth. Recovery bounds the
declared size and checks the actual decoded length. The changed block
policy trades space for build time. Compare index bytes as well as latency.

The [release samples](json-gin-stage2.json) use product revision
`5f60400722` and the pinned optimized PG19 reference. Each operator class
has an independent million-row table. The timed builds and reads ran
sequentially on CPUs 2–5 with the driver on CPUs 0–1. The two SeekDB loads
and sequential checks used separate CPU sets before moving the server
threads to the measured CPUs. They are correctness checks only. Both
servers used 128 MiB work_mem. PostgreSQL used 128 MiB shared buffers with
parallel gather, parallel maintenance and autovacuum disabled. The host
was shared. Each build and committed operation was measured once.

| Class | Server | Build s | Index MB | Build WAL MB | Two IDs | Nested | Filter | Common | Miss |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| jsonb_ops | PG19 | 13.033 | 73.023 | 40.791 | 37.368 | 48.562 | 33.599 | 222.085 | 0.112 |
| jsonb_ops | SeekDB | 20.152 | 118.174 | 15.980 | 4.722 | 114.926 | 84.322 | 2,895.066 | 2.457 |
| jsonb_path_ops | PG19 | 6.143 | 57.647 | 35.832 | 0.097 | 2.629 | 1.364 | 162.273 | 0.327 |
| jsonb_path_ops | SeekDB | 10.937 | 64.098 | 13.034 | 2.701 | 51.068 | 41.333 | 2,812.702 | 1.356 |

| Class | Server | Requests/s | P95 ms | P99 ms | Insert ms | Update ms | Delete ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| jsonb_ops | PG19 | 2,972.532 | 0.631 | 1.053 | 10.133 | 13.926 | 2.506 |
| jsonb_ops | SeekDB | 893.208 | 7.846 | 10.079 | 29.574 | 35.396 | 22.758 |
| jsonb_path_ops | PG19 | 17,178.224 | 0.414 | 0.728 | 11.675 | 15.415 | 1.462 |
| jsonb_path_ops | SeekDB | 1,175.124 | 4.748 | 6.228 | 23.826 | 26.945 | 17.008 |

Read latencies are medians of five warm counts in milliseconds with a
forced bitmap plan. Index and WAL sizes use decimal MB. Both the ID fetch and the aggregate must show the
index. Every ID including duplicates must match the sequence checked
before the build. The common predicate returns 250,000 rows. It still
requires fetching and rechecking the documents. The miss includes SQL
planning and a client round trip.

The four persistent clients issue 250 single-ID SQL requests each after
warmup. Throughput and latency include the local client and pipe overhead.
The committed maintenance run inserts 1,000 rows, changes their batch
marker and deletes them. A new session checks both markers and every ID
through GIN after each commit. The log measurements are server-wide LSN
deltas on the isolated fixture and include the table, primary index and
any concurrent maintenance. They cannot isolate the GIN portion alone.
The five rolled-back write trials are recorded separately.

Against an earlier uncompressed build on this branch, logged bytes fell
from 263.36 MB and 132.33 MB for ops and path_ops respectively. A separate
REINDEX run on the post-write copies at `c30435c920` took 26.023 s and
12.286 s respectively. Both classes passed subsequent ID comparisons,
committed edits, repeatable-read visibility across concurrent writes and
another restart. The [recovery case](../../../tests/pgtest/cases/recovery/t/jsonb_gin_backfill.test)
checks that a statement timeout reports 57014 and permits rollback to a
savepoint and another build. A separate 150,000-row run interrupted the
server mid-build, verified the original table, rebuilt, restarted and
checked all five indexed predicates.

A CPU profile of 350 sparse counts on a restarted ops copy attributed
13.51% of samples to ZSTD_createDCtx. The reader now keeps one idle
decoder per thread and discards failed decoders. On four independent
copies of the same stopped database, the two-ID count medians in run
order were 7.314 ms before, 3.643 ms after, 3.163 ms after and 6.612 ms
before. Each pass used one warmup and 200 timed counts on CPUs 12–15.
Four-client rates varied from 352 to 530 queries/s before and 525 to
535 after, so this test does not establish a stable throughput gain.

Build speed reached 64.7% of PG19 for ops and 56.2% for path_ops,
using the reference time divided by the measured product time. The
approximate 80% speed target remains open. A two-ID improvement
does not resolve the gap for nested queries, common matches, negative
probes, maintenance or concurrent reads.

### Sorted runs and bitmap startup

[Paired samples and PG19 controls](json-gin-probes.json) use the same
million documents and CPU settings. At ecb00c0b43 each sorted backfill
run can store a Bloom filter up to 64 KiB for distinct nine-byte logical
key prefixes. A snapshot skips the run only when both range bounds
prove a single prefix and the filter excludes it. Missing filters, short
prefixes and wider ranges use the ordinary cursor. A positive still goes
through visibility checks and heap rechecks.

On fresh builds, ops and path_ops took 24.242 s and 12.465 s, up from
20.152 s and 10.937 s in the preceding run on the shared host. Reported
index sizes grew 2.17% and 4.04% to 120,744,207 and 66,686,011 bytes.
The build times are independent runs. The following read comparison
isolates pruning on copies of the same stopped database after writes.

```sql
SET work_mem = '128MB';
SET enable_seqscan = off;
SELECT count(*) FROM gin_docs WHERE doc @@ '$.id == 8 || $.id == 17';
SELECT count(*) FROM gin_docs WHERE doc @> '{"id":-1}';
SELECT id FROM gin_docs WHERE doc @@ '$.status == 3' LIMIT 1;
```

For each class, run the first two queries with EXPLAIN ANALYZE, then
alternate the counts for one warmup pair and 100 measured pairs using
psql timing. Check every result for 2 and 0 respectively. Use four
copies in disabled, enabled, enabled, disabled order. Disable only the
snapshot prefix test in disk_rows.rs by returning true for every table.
Each cell below gives the two medians. Reads come from the initial plan.

| Class and query | Disabled ms | Enabled ms | Shared reads before / after |
| --- | ---: | ---: | ---: |
| ops two IDs | 14.048 / 12.803 | 0.839 / 0.806 | 779 / 31 |
| ops absent | 9.380 / 8.888 | 0.636 / 0.610 | 385 / 5 |
| path_ops two IDs | 3.400 / 3.500 | 0.970 / 0.756 | 374 / 28 |
| path_ops absent | 2.122 / 1.931 | 0.726 / 0.553 | 45 / 4 |

A separate instrumented run opened two streams per matching term and
one for the absent term out of 77 ops or 38 path_ops streams. At
6932503eee the merge can also reuse a buffered batch whose last key
strictly precedes all competing heads. A tie or refill forces another
comparison. On four ops copies in the same trial order, LIMIT 1 over
250,000 bitmap candidates took 581.919 / 584.449 ms before and
195.534 / 206.625 ms after, with one warmup and seven timed executions
per copy. The exploratory full counts in `dense_scans` used an interim
merge build and showed no consistent gain.

For the PG19 control, rebuild ix with REINDEX, check the five ID lists
and counts, run concurrent and maintain, exercise snapshot visibility,
then restart both servers. The full count below uses three warm samples
just after REINDEX. The other columns use the post-restart procedure
above with 1,000 checked single-ID requests from four persistent clients
between the count pairs and LIMIT. Each pair is **SeekDB / PG19**.

| Class | Two IDs ms | Absent ms | Queries/s | LIMIT 1 ms | 250k count ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| ops | 0.725 / 46.923 | 0.536 / 0.943 | 4445 / 2505 | 212.201 / 38.734 | 2800.616 / 179.279 |
| path_ops | 0.633 / 0.295 | 0.454 / 0.210 | 5234 / 6374 | 197.323 / 31.611 | 2559.527 / 225.306 |

The ops two-ID result depends on repeated numbers in unrelated fields.
PG19 rechecked 20,000 candidates and removed 19,998. SeekDB produced
two candidates. Throughput varied considerably. The preliminary control
omitted post-rebuild writes on PG19 and is recorded separately. On the
matched runs, the path_ops nested and filtered counts took 61.378 and
72.197 ms versus 4.069 and 2.266 ms. Fully consuming common terms still
costs 11–16 times as much as PG19. Further work should measure posting
decoding, heap access and document rechecks separately.

### Dense bitmap heap reads

[Read samples](json-gin-heap.json) compare 265e0e7e2f with e113aee41a.
The mixed snapshot merge in 31449032b1 picks the latest visible version
and statement directly. It keeps the winning tombstone for the memory
merge. History reads still retain multiple versions.

The dense GIN reader shares one mask of up to 256 words with all disk
streams. Each bit selects a compact signed locator. The scan drops all
versions of other keys before decoding the payload. It still reads block
keys, checks the exact locator returned by the snapshot and rechecks the
SQL predicate. The statement reserves 2 KiB for the mask and releases
each window before opening the next. This adds no persistent metadata.
Sparse and variable-width keys continue to use point probes.

Use the one-million-row fixtures from the preceding REINDEX and write
sequence, one stopped copy per trial. Repeat the read phase with
`--samples 3`, then the status LIMIT and concurrent checks above. Run
both classes on each build in this order, with the same CPU affinity
and work_mem as above. Use the baseline, PG19, two product trials,
the baseline again and PG19 again. Each read phase checks the exact
ID lists, counts and plans. The table pools six timed counts per cell
and reports medians in milliseconds.

| Class and hits | Before | After | PG19 |
| --- | ---: | ---: | ---: |
| ops status, 250k | 3281.512 | 2152.557 | 234.428 |
| path_ops status, 250k | 3002.947 | 2362.921 | 269.702 |
| ops nested, 1k | 108.200 | 115.329 | 63.730 |
| path_ops nested, 1k | 66.148 | 66.061 | 3.370 |
| ops filter, 1k | 71.827 | 87.347 | 46.918 |
| path_ops filter, 1k | 52.735 | 86.799 | 2.209 |

The dense counts fell 34% and 21%. Both still take roughly nine times
the PG19 latency. Sparse filters were slower in this run. Shared-host
variation was substantial, including during builds and tests on other
CPU sets. The first path_ops baseline trial took 9.744 ms for two IDs
and the second took 0.655 ms.

For a separate CPU check, use one persistent psql connection to each
restarted copy and read the first field of the server client's Linux
`/proc/PID/task/TID/schedstat` before sending each query and after
receiving the result. Discard one warmup and take the median of three
executions. Thread CPU time for the dense count fell from 2582.694 to
1405.875 ms for ops and from 2415.613 to 1682.561 ms for path_ops.
The sparse filter changed from 64.166 to 61.611 ms and from 42.398 to
35.452 ms respectively. The elapsed-time regression did not repeat in
this check. The small samples leave sparse performance unsettled.

On the ops count, 349 Hz user CPU samples attributed to MixedRows
fell from 2.19% to 0.79%. After the change, ZSTD, FSE and HUF symbols
accounted for 11.85% and the cell projection function for 5.48%.
These are exclusive symbol shares. Unwinding was incomplete. The next
measurements should distinguish decoding keys in compressed blocks
from projecting fields for the rows that survive.

### Compressed blocks and repeated single-key reads

[Raw measurements](json-gin-blocks.json) compare 374620b19a with
85f903eaef on the same post-REINDEX data. Both changes affect the
shared SSTable reader. Neither changes the file format.

- 550c4f0bf6 keeps validated string prefix and difference descriptors
  until the microblock is dropped. Blocks without those encodings skip
  the allocation. In a release projection check, opening each block
  and projecting all three columns for about one million rows took
  485.847 → 384.305 ms of thread CPU for 23-row blocks and
  561.135 → 471.581 ms for 96-row blocks. Each median covers eight
  samples. This isolates projection from SQL, I/O and ZSTD.
- 85f903eaef lets a single-key version scan reuse verified expanded
  bytes when one directory child covers the range. Each reader still
  applies its own snapshot, bounds and projection. Ranges spanning
  children retain coalesced reads. The existing 4 MiB per-file cache
  can fill sooner or displace point entries. Its budget is unchanged.

After restart, repeat each 1,000-hit count eight times with
`EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF)`, filter first,
then nested. Exclude planning and the first execution of each query.
Median engine page reads for filter and nested fell from 2,946 to
2,483 and 4,641 to 4,107 on ops, and from 1,957 to 1,563 and 2,280
to 1,862 on path_ops. These counters do not measure device I/O.

Repeat the serial schedule above for both classes. To reduce time drift,
also run one dedicated Linux instance per build on CPUs 6–7 with one
client each. Start each on a separate copy, verify the ID lists with
the read phase, and use the following command for each class.

```sh
taskset -c 0,1 python3 -B tests/pg_regress/json_gin_compare.py \
  --psql "$PG_BIN/psql" --database "$OLD_DSN" "$NEW_DSN" \
  --pid "$OLD_PID" "$NEW_PID" --rounds 3
```

Each of two runs checked the plans and counts, discarded one warmup,
then alternated old, new, new, old three times per predicate. Each cell
shows before → after medians of six samples in milliseconds. CPU covers
the SQL client thread via Linux schedstat. Elapsed time includes the
psql round trip. The first run overlapped other work on separate CPUs.
The second used restarted instances as host load eased.

| Class and hits | CPU 1 | Elapsed 1 | CPU 2 | Elapsed 2 |
| --- | ---: | ---: | ---: | ---: |
| ops filter, 1k | 77.54 → 73.21 | 102.56 → 100.80 | 52.32 → 49.03 | 54.00 → 50.53 |
| ops nested, 1k | 117.96 → 112.97 | 166.20 → 213.71 | 79.27 → 74.00 | 81.93 → 76.05 |
| ops status, 250k | 1914.10 → 1826.06 | 3238.80 → 4468.86 | 1216.90 → 1191.73 | 1241.02 → 1217.29 |
| path_ops filter, 1k | 48.20 → 45.23 | 54.20 → 50.37 | 46.18 → 42.87 | 58.48 → 50.56 |
| path_ops nested, 1k | 55.15 → 52.34 | 61.44 → 54.91 | 49.83 → 48.43 | 56.29 → 67.38 |
| path_ops status, 250k | 1749.85 → 1704.21 | 1887.12 → 1877.10 | 1172.33 → 1218.05 | 1204.33 → 1271.19 |

Thread CPU fell on both sparse predicates in both runs. The second
path_ops status count used 3.9% more CPU. Elapsed results are mixed,
including a slower path_ops nested count in the repeat. The serial
schedule also saw large load swings. The initial baseline overlapped
the end of the projection experiment. Pooled status medians rose from
2,157 to 2,974 ms on ops and 2,634 to 3,787 ms on path_ops, versus
270 and 280 ms on PG19. The timings do not establish an overall speedup.
The dense count still misses the performance target.

The raw file also keeps the separate single-session trials, with
`[thread CPU ms, elapsed ms]` pairs for LIMIT, status, nested and filter.
The descriptors-only trial isolates the first change in that series.

### JSONPath rechecks on dense GIN scans

[Stage timings and SQL samples](json-gin-recheck.json) compare 5c1215d6b1
with c7ca3c515a. Field projection in 9f60e90890 shares the SQL/JSON
object lookup with literal comparisons on the root or current item.
Only a successful singleton scalar takes this route. The normal
comparison handles numeric scale, JSON null and unknown. Missing fields,
arrays, generated identities and long paths retain the visitor. Predicate
dispatch in c7ca3c515a passes the decoded operation to the evaluator.
Neither change adds a cache or alters the GIN recheck requirement.

#### Scalar predicate cost

Use one persistent session per release build on CPUs 2–5 and run the
following setup on each. Change the literal to 5 for no match and 3
for a match on the first element. Discard one warmup for each query
and measure five rounds in the old, new, new, old order using the
same Linux thread CPU and psql clocks as above.

```sql
CREATE TEMP TABLE arr(doc jsonb);
INSERT INTO arr SELECT
  ('[' || repeat('{"a":{"x":3}},',49999) || '{"a":{"x":4}}]')::jsonb;
SELECT jsonb_path_exists(doc, '$[*] ? (@.a.x == 4)') FROM arr;
```

Across ten samples per build, median SQL thread CPU fell from 26.602 to
16.920 ms for the last match and from 29.011 to 16.439 ms for no match.
The first match took 0.377 and 0.381 ms respectively. This isolates
traversal of one stored document from fetching a large set of rows.

#### Stage boundaries

Use the same one-million-row fixtures and the status predicate
`doc @@ '$.status == 3'`. Alternate `SELECT id ... LIMIT 1` with
`SELECT count(*) ...` four times per class, each in a fresh session.
The first pair warms the server. Verify ID 3 and 250,000 matches.
The first sample of each series remains in the raw file.

Temporary release probes accumulated elapsed time with Rust Instant
per client thread. The measurements include probe overhead and time
off CPU. The intervals overlap. In particular, the mixed-version merge
requests physical versions, which can trigger block reads and decoding.
The following table gives medians of three warm counts in milliseconds, before → after.

| Interval | ops | path_ops |
| --- | ---: | ---: |
| GIN candidate bitmap | 229.5 → 234.0 | 179.2 → 412.3 |
| Macroblock lookup and load | 34.0 → 35.2 | 28.0 → 51.5 |
| Frame decompression | 220.9 → 239.2 | 192.2 → 382.0 |
| Physical key filtering and cell projection | 331.1 → 347.8 | 270.2 → 632.3 |
| Row materialization | 120.2 → 122.5 | 99.9 → 199.2 |
| Mixed-version merge including inputs | 770.4 → 846.7 | 650.4 → 1,255.7 |
| Predicate recheck | 335.4 → 289.3 | 296.2 → 408.7 |

On the new build a second timer wraps VersionRows::next. Subtract
that interval from MixedRows::advance per run before taking medians.
The remaining merge and visibility work, including iteration and
timer overhead, took 63.2 ms for ops and 81.1 ms for path_ops.
Physical key filtering and projection are larger contributors.

The raw `source` interval covers the child pull through predicate
filtering. `target` wraps the dense locator lookup, including
`advance` and row decoding. `finish` includes conversion to the parent
row and policy checks. `refill` covers child opening, fence checks and
collection, and `open` includes decompression. Storage probes include
both postings and heap reads. LIMIT still consumes the posting list.
The recheck interval covers the entire executor filter batch.

#### End-to-end counts

Run the read benchmark with three count samples on each stopped copy
and five on PG19. Verify both index plans, all IDs and multiplicities.
Then use the two-server comparison command above with five rounds
for ops followed by path_ops. Repeat in reverse class order with
three rounds after the builds finish. The servers use CPUs 6–7 for
the alternating runs. Client CPUs are 0–1. All sessions use 128 MiB
work_mem. Each entry below shows the old → new median in milliseconds.

| Run and class | SQL thread CPU | Elapsed |
| --- | ---: | ---: |
| First ops | 1,450.6 → 1,238.7 | 1,486.4 → 1,275.6 |
| First path_ops | 1,846.5 → 1,720.2 | 2,477.9 → 2,054.3 |
| Repeat ops | 1,147.6 → 1,177.7 | 1,185.6 → 1,217.7 |
| Repeat path_ops | 1,246.1 → 1,165.7 | 1,302.5 → 1,239.8 |

The repeat reduced path_ops thread CPU by 6.4% and increased ops
thread CPU by 2.6%. Sparse results also varied. For example, the
path_ops nested count rose from 41.5 to 58.7 ms in the repeat.
Serial status counts took 2,038 → 2,128 ms for ops and 2,444 → 3,660 ms
for path_ops. PG19 recorded 290 and 257 ms respectively. Host load
changed substantially during the runs, including unrelated builds.
Even the unchanged storage stages shifted markedly in the path_ops
trace. The single-document filter savings have yet to translate into
a consistent end-to-end improvement. Dense GIN performance remains open.

### Filtered storage projections

The million-row status query matches one row in four. Before the
change, every selected row allocated a column descriptor and a field
vector. Reconstructing a compressed string could also copy the value
into a separate allocation before building the row.

[Projection samples](json-gin-projection.json) include a diagnostic
build of `b10825eab3`. For heap candidate scans, sample every eighth
position starting at zero in each microblock. All sampled survivors
projected one field. Median time per sampled row over three warm counts
was 181/179 ns for physical key access and bounds checks and 568/579 ns
for projecting a survivor (ops/path_ops). An empty probe took 41/39 ns.
The first selected row in each batch took 474/494 ns to materialize.
These intervals include instrumentation and use different populations.
Some timers overlap.

`2e78c854ee` keeps one field vector per active scan batch. Rows hold
ranges into it. Reconstructed strings stay in decoder scratch until the
batch is consumed. Offsets remain valid when the buffer grows. The
encoder reserves space for inline fields and fetches overflow values
on demand. Vector capacity can remain allocated until the cursor drops.
This adds no persistent cache and changes no stored bytes.
`e7622bba55` also resolves packed widths and fixed string data spans
during block validation. Variable spans still require a per-row check.

#### Isolating the scan

The release fixture scans 16,384 rows 32 times, selects keys ending
in binary 11, and checks 131,072 keys and any projected row images.
Each cell reports median Linux thread CPU in milliseconds across 24
samples on CPU 1, including result checks. The three builds rotated
through all six permutations, with four samples per mode per process.

| Build | Keys only | One bytes column |
| --- | ---: | ---: |
| Baseline | 194.752 | 264.164 |
| Batch fields | 196.096 | 230.846 |
| Batch fields and validated spans | 182.262 | 215.053 |

This reduced scan CPU by 6.4% and 18.6% respectively. The `repeat.micro`
series used a temporary release test harness. The earlier `ab` and
`keytrial` comparisons are separate. To rerun the same fixture, apply
only the benchmark and Cargo registration from `d6ff1faeb0` to each
revision, then run the command below six times per revision in rotating
order. The standalone benchmark also reports elapsed time. Its smoke
samples contain pairs of CPU and elapsed milliseconds.

```sh
taskset -c 1 cargo bench --locked --offline -p storage --bench filtered-projection
```

#### Million-row GIN counts

Use the stopped copies after maintenance and REINDEX described above.
Run the two-server comparison with three rounds per class, restart,
then reverse class order. Both builds use CPUs 6–7, clients use CPUs
0–1 and work_mem is 128 MiB. The table shows baseline → final medians
in milliseconds for `doc @@ '$.status == 3'` over six warm counts per
build per run. All five predicates also passed ID, multiplicity, count
and bitmap plan checks in the serial read benchmark.

| Run and class | SQL thread CPU | Elapsed |
| --- | ---: | ---: |
| First ops | 1,266.9 → 1,164.6 | 1,310.6 → 1,266.7 |
| First path_ops | 1,144.2 → 1,115.3 | 1,196.9 → 1,188.3 |
| Repeat path_ops | 1,185.4 → 1,076.7 | 1,220.5 → 1,152.4 |
| Repeat ops | 1,173.7 → 1,016.4 | 1,222.1 → 1,049.7 |

Serial count medians on CPUs 2–5 tell a more mixed story. Use three
samples per build, first baseline then final, and five on PG19. For
the repeat, run the final build first, with path_ops before ops.
All times are in milliseconds.

| Class | First | Repeat | PG19 |
| --- | ---: | ---: | ---: |
| ops | 1,450.2 → 1,976.7 | 1,393.4 → 1,351.4 | 297.2 |
| path_ops | 1,360.9 → 1,313.0 | 1,417.2 → 1,194.9 | 290.8 |

The alternating runs reduced SQL thread CPU by 8.1–13.4% for ops and
2.5–9.2% for path_ops. Serial ops elapsed time increased by 36.3% in
the first run and fell by 3.0% in the repeat. Sparse queries varied
too. The ops nested count took 109.4 → 103.1 ms and 78.5 → 79.5 ms
in the alternating runs. The shared host and small samples limit
conclusions about elapsed time. Even the faster serial runs remain
over four times as slow as PG19 for the dense count.

### First hit on ordered JSONB postings

On the million-row fixture, `doc @@ '$.status == 3'` produces 250,000
candidates. The baseline bitmap consumed every candidate before the
first heap lookup, even for `LIMIT 1`. In a separate instrumented build,
the median startup spent 254 ms on postings for ops and 198 ms for
path_ops. The entire limited query took 256 and 200 ms respectively.
Full counts also spent 266/270 ms on predicate rechecks and 224/214 ms
decompressing frames across both index and heap reads. These overlapping
intervals include timer overhead.

For one exact term the index key has a constant prefix followed by the
primary key. On a compact signed primary key, read these ordered locators
into a short initial bitmap of eight 64-bit words. Each subsequent window
spans at most 256 words (2 KiB of bitmap payload). Look ahead by one
posting and keep it for the next window. The heap reader probes sparse
windows individually and scans dense windows with the existing candidate
filter. Each returned row still passes through visibility checks and SQL
predicate rechecking. Ranges, combinations of terms and wide keys retain
the complete bitmap path. No persistent cache is added.

For this fixture, the first window contains 128 hits. EXPLAIN ANALYZE
counts the lookahead as well, so the bitmap index reports 129 candidates
for one returned row. A full count still reports 250,000. The regression
also forces strict-mode rechecking to reject the first 600 candidates
before accepting two later hits, including through Append.

#### Reproduction and measurements

[First-hit samples](json-gin-first.json) include the initial window
reader, the resumable reader and the final capacity change. The baseline
is `1ac737a471`. Run the serial read phase above on separate copies for
each version, verifying plans, multiplicities and complete ID lists for
all five predicates. Add `--first` to the two-server comparison command
above. The comparison uses three rounds on CPUs 6–7, clients on CPUs 0–1,
one discarded warmup and six timed samples per side. Restart and reverse
the class order for the repeat. All timings below are medians in ms.

```sql
SET work_mem = '128MB';
SET enable_seqscan = off;
SELECT id FROM gin_docs WHERE doc @@ '$.status == 3' LIMIT 1;
SELECT count(*) FROM gin_docs WHERE doc @@ '$.status == 3';
SELECT id FROM gin_docs WHERE doc @@ '$.status == 3' UNION ALL SELECT -1 LIMIT 1;
```

The two-server comparison of SeekDB builds gave the following elapsed
times. The final reader is `f20dc3b9f7`.

| Run | LIMIT 1 before → after | Count before → after | Count CPU before → after |
| --- | ---: | ---: | ---: |
| First ops | 298.0 → 11.1 | 1,501 → 1,652 | 1,454 → 1,548 |
| First path_ops | 346.2 → 10.4 | 1,772 → 2,053 | 1,524 → 1,556 |
| Repeat path_ops | 367.8 → 14.7 | 3,291 → 3,165 | 1,651 → 1,633 |
| Repeat ops | 363.1 → 10.9 | 2,197 → 1,910 | 1,556 → 1,534 |

The first row arrived about 25–33 times faster. Neither full counts
nor sparse queries showed consistent gains. In the separate serial
runs ops counts took 1,253 → 2,031 ms and path_ops 1,768 → 1,352 ms.
The shared host load changed substantially. Keep the runs separate.

For Append, run the third query with the same alternating schedule
on CPUs 2–5. The first row took 544.5 → 13.0 ms for ops and
317.3 → 5.1 ms for path_ops. This path pages the index on the same
snapshot. A declared SQL cursor still materializes at the first FETCH.
Both versions returned the same first 71 IDs, but that FETCH took
1.8–2.3 seconds across the four single observations.

#### Alternating PostgreSQL 19 and SeekDB

Use the same Linux CPUs 2–5 for each dedicated server, disable parallel
query on PostgreSQL, and pass the PostgreSQL postmaster PID first.
The script identifies the connected PostgreSQL backend and the single
SeekDB client thread. Both queries must use the bitmap index. The
first-hit trial also checks id 3 on this fixture loaded in key order.
SQL without ORDER BY does not guarantee this order on other tables.

```sh
taskset -c 0,1 python3 -B tests/pg_regress/json_gin_compare.py \
  --psql "$PG_BIN/psql" --database "$PG_DSN" "$NEW_DSN" \
  --pid "$POSTMASTER_PID" "$NEW_PID" --rounds 3 --first --postgres-baseline
```

The following medians come from the final `pg_matrix` run. The data
file also retains the earlier dense-only trial and the serial PG19
reference with one warmup followed by six samples per query.

| Query | PG19 ops | SeekDB ops | PG19 path_ops | SeekDB path_ops |
| --- | ---: | ---: | ---: | ---: |
| First status hit | 100.14 | 13.64 | 27.49 | 3.80 |
| Two IDs | 76.17 | 3.36 | 1.43 | 1.80 |
| Nested containment | 63.45 | 96.14 | 6.90 | 73.45 |
| Nested filter | 40.75 | 78.41 | 3.77 | 58.33 |
| All status hits | 338.38 | 1,876.59 | 253.24 | 1,844.13 |
| Missing ID | 5.92 | 9.94 | 0.38 | 0.87 |

First-hit CPU also fell below PG19 for both classes. Full count CPU was
1,635 vs 278 ms for ops and 1,624 vs 220 ms for path_ops. Dense counts
and the 1,000-hit nested path_ops queries remain substantially below
the throughput target.

### Sparse reads with compact block directories

A single JSONB filter with 1,000 hits spread over one million rows
repeatedly paid to reopen verified macroblock directories. Sampling the
CPU of a dedicated client on the path_ops fixture showed directory
parsing, five-cell fence reads and flat block validation among the
leading costs.

`0de1091921` uses the first and last validated fence keys to find the
common prefix of each sorted directory. The cache stores that prefix
once. Each child stores the suffix range and its verified span. The
bytes between adjacent ranges hold the original Bloom filter. The
last filter ends at the end of the buffer. Bounds outside the shared
prefix sort before or after the entire directory. This removes two
32-bit offsets per child and repeated prefix bytes. Building a directory
temporarily retains the borrowed key and filter slices and span for
each child. The 4 MiB index budget, admission and eviction rules,
filter contents and stored representation are unchanged.

[Directory samples](json-gin-directory.json) compare the Release reader
against `f20dc3b9f7`. On Linux use the same two-server setup above.
Run the filter before containment. For each query run eight alternating
EXPLAIN ANALYZE counts with COSTS, TIMING and SUMMARY off. Check that
the heap scan produced 1,000 rows and extract the first execution buffer
counter. Discard the first run. Then use `json_gin_compare.trial` with
six rounds for that predicate. Restart both servers and repeat with the
class order reversed. Each CPU column shows medians of 12 samples per
version in ms, baseline → compact. Median read counts matched across
both runs. These are engine page counters.

| Class and query | Pages | First CPU | Repeat CPU |
| --- | ---: | ---: | ---: |
| path_ops filter | 1,534 → 707 | 43.5 → 22.1 | 45.7 → 24.1 |
| path_ops containment | 1,756 → 818 | 43.6 → 25.2 | 52.1 → 28.9 |
| ops filter | 2,481 → 2,314 | 69.4 → 65.5 | 61.3 → 63.6 |
| ops containment | 4,107 → 3,739 | 89.0 → 80.6 | 89.9 → 87.2 |

The path_ops queries used 42–49% less CPU. The ops filter used
3.7% more CPU in the repeat. Cold reads can still be expensive.
The first filter run after restart read 2,166 → 2,167 pages on path_ops.

The same `--postgres-baseline --first` command on the compact reader
gave these elapsed medians in ms. Both classes passed complete ID and
multiplicity checks. Host load varied between this run and the earlier
comparison, so use the paired CPU samples above for the directory effect.

| Query | PG19 ops | SeekDB ops | PG19 path_ops | SeekDB path_ops |
| --- | ---: | ---: | ---: | ---: |
| First status hit | 61.79 | 6.15 | 45.18 | 4.47 |
| Nested filter | 40.84 | 68.12 | 2.95 | 21.62 |
| Nested containment | 71.21 | 134.28 | 4.85 | 29.02 |
| All status hits | 217.66 | 1,653.18 | 289.44 | 1,709.68 |

### Three-valued JSONPath matches during rechecks

[Release samples](json-gin-truth.json) compare 2dfb1fa99b with dbfc93413e.
For a predicate, `@@`, `jsonb_path_match` and its timezone variant consume
true, false or unknown directly. Sequence consumers still get a JSON item.
For a value path such as `strict $[*].v`, match inspects every item.
A missing field after a single boolean must raise an error with silent
disabled and preserve the boolean with silent enabled. The change keeps
the GIN recheck, memory budget and cancellation checks in place.

Repeat the million-row `json_gin_compare.py` procedure above with
`--first --rounds 3`. Use separate copies of the stopped fixture, verify
the complete ID lists with the read phase, and check the bitmap plans.
Measure ops then path_ops and restart in reverse order. Each pair in the
sample file lists baseline then candidate, with six observations per
build after warmup. The following medians cover the SQL thread CPU in
milliseconds for `doc @@ '$.status == 3'` with 250,000 matches.

| Class | First run | After restart | CPU reduction |
| --- | ---: | ---: | ---: |
| jsonb_ops | 1,332.91 → 1,277.12 | 1,093.89 → 1,057.93 | 4.2%, 3.3% |
| jsonb_path_ops | 1,173.70 → 1,119.95 | 1,116.08 → 1,076.99 | 4.6%, 3.5% |

To isolate rechecks, temporary probes timed only the filter call after
the child returned each batch. Run four rounds in baseline, candidate,
candidate, baseline order in fresh sessions on CPUs 6–7. Each count
included 3,907 batches. Excluding the first round, median accumulated
elapsed time fell from 282.62 to 231.68 ms on ops and from 294.59 to
242.93 ms on path_ops. Elapsed times include scheduling and probe
overhead. The separate baseline probes record [calls, nanoseconds]
for four counts, with sampling inside the JSONPath evaluator. After
warmup, decompression alone took 229.64 and 207.87 ms respectively.
It is included in the reader open interval.

Sparse containment used 5–8% more CPU on the initial copies. To check
sensitivity to fixture layout, repeat the sparse procedure above on two
other fixtures with identical logical rows. Assign the builds to opposite
copies, then swap them back after restart. The file records both
assignments as `reversed` and `forward` with baseline first in each.
The ops containment query read 3,731 pages on one copy and 4,189 on
the other under either build. The slowdown did not repeat in either
assignment. Sparse performance remains variable.

With `--postgres-baseline --first --rounds 3` on CPUs 2–5, the first
sample group is PostgreSQL 19.0 and the second is dbfc93413e. Median
elapsed times in milliseconds show that full counts still fall well
short of the throughput target.

| Query | PG19 ops | SeekDB ops | PG19 path_ops | SeekDB path_ops |
| --- | ---: | ---: | ---: | ---: |
| First status hit | 60.62 | 4.31 | 24.23 | 2.53 |
| Nested filter | 28.11 | 60.96 | 3.17 | 27.03 |
| Nested containment | 45.79 | 88.92 | 5.56 | 35.94 |
| All status hits | 325.04 | 1,453.07 | 294.45 | 1,993.89 |

### Compressed keys during JSONB heap reads

[Raw samples](json-gin-key-decode.json) compare `c8c793d443` and
`35f1ca4888`. A temporary counter in the original reader saw 999,750
physical keys in candidate-filtered batches for the million-row status
count. The 249,984 projected fields in those batches already used
offsets into decoder scratch. The separate column counters include
fence probes and index reads. More than 999,000 column-zero accesses
per class used string differences.

For a single run of differing bytes without a packed alphabet, the
reader now splits the common bytes once during block validation. Each
row appends the prefix, its own bytes and the suffix. Other layouts
continue to interpret the run descriptors. All paths check the same
markers, payload widths and total decode budget. The reader borrows
the slices from the current block. The change adds no cache and
leaves the stored format and GIN rechecks unchanged.

Use the filtered projection benchmark above on CPU 1. Run baseline,
candidate, candidate, baseline, then the reverse assignment, then
the original order. Each invocation checks 131,072 hits four times
per mode. The median thread CPU over 24 observations per build fell
from 206.68 to 172.52 ms for keys and from 226.82 to 203.05 ms for a
single projected field. This measures one storage scan workload.

For SQL, use the same two-server procedure as the three-valued match
experiment, including complete ID checks, three ABBA rounds, and a
restart in reverse class order. Then repeat the status count alone
on a second pair of fixtures, swapping which server reads which copy
after restart. Each cell gives median thread CPU in ms over six samples
per build, baseline → candidate. Session work_mem was 128 MB.
The file also includes the sparse procedure on the second pair
(`reversed` and `forward`) and a four-client correctness run of
250 indexed lookups per client on the candidate.

| Class | First | Restart | Second pair | Copies exchanged |
| --- | ---: | ---: | ---: | ---: |
| jsonb_ops | 1,410.84 → 1,314.27 | 1,365.61 → 1,109.90 | 1,171.71 → 1,037.86 | 1,075.32 → 1,117.45 |
| jsonb_path_ops | 1,173.27 → 1,198.82 | 1,551.74 → 1,494.28 | 1,038.28 → 993.45 | 1,104.27 → 1,124.45 |

The SQL measurements vary across runs and copies. The isolated scan
improvement does not establish a consistent reduction in query time.
With the PG19 comparison procedure above, elapsed medians in ms were
as follows. The full counts remain below the throughput target.

| Query | PG19 ops | SeekDB ops | PG19 path_ops | SeekDB path_ops |
| --- | ---: | ---: | ---: | ---: |
| First status hit | 61.07 | 5.31 | 34.42 | 4.78 |
| Nested filter | 53.43 | 51.66 | 2.18 | 21.24 |
| Nested containment | 65.86 | 98.82 | 3.70 | 32.02 |
| All status hits | 271.91 | 1,358.55 | 217.98 | 1,408.60 |

A separate Release probe on CPU 14 took the first 48,000 Zstd frames
from the stopped ops fixture in file order. Decode once with the storage
decoder to obtain reference bytes. Reuse a zstd-safe DCtx with a maximum
window log of 27. Compare every decoded byte and length on every pass.
Warm up once per mode, then run six rounds without reset, with reset,
with reset, without reset. The median thread CPU for decoding and
verification was 282.27 ms with a session reset and 280.08 ms without
one. The production decoder retains its reset and failure handling.

### JSONB projection into shared row images

[Measurements](json-gin-row-image.json) compare `d97e9b7701` with
`53bb24b1f9`. For a column projection, the SSTable reader checks the
total size, allocates the shared image and writes directly to each
field's final slice. The same field order, length tags and format
header apply to both encoders. Out-of-line fields keep their object
read checks. No new cache or persistent format is involved.

Run the filtered projection benchmark using the CPU, invocation order
and sample counts from the preceding section. Median thread CPU for
131,072 hits moved from 240.34 to 240.61 ms for keys and from 292.96
to 286.47 ms for one projected field. For separate allocation runs,
wrap the benchmark's system allocator and take counter differences
around the scan loop, before printing. Count each alloc, alloc_zeroed
and realloc once and sum requested sizes, using the new size for
realloc. All four repetitions per build gave identical counts.

| Projection | Calls before | Calls after | Bytes before | Bytes after |
| --- | ---: | ---: | ---: | ---: |
| Keys | 299,520 | 299,520 | 29,449,728 | 29,449,728 |
| One column | 561,792 | 430,720 | 68,854,016 | 50,503,936 |

This saves one allocation and 140 requested bytes per projected row in
this fixture. The counters measure cumulative allocation traffic. Peak
memory and resident memory require separate measurements.

Repeat the million-row procedure above, including the ID comparisons,
restart and copy exchange. Median thread CPU in ms for 250,000 status
hits over six observations per version is shown below. Each bitmap
index scan emitted 129 candidates for the limited query and 250,000
for the full count in the instrumented plans.

| Class | First | Restart | Second pair | Copies exchanged |
| --- | ---: | ---: | ---: | ---: |
| jsonb_ops | 1,334.28 → 1,310.00 | 1,068.56 → 1,021.25 | 1,054.79 → 1,040.00 | 997.48 → 993.35 |
| jsonb_path_ops | 1,035.00 → 993.02 | 1,168.91 → 1,035.75 | 1,016.03 → 948.92 | 1,003.61 → 979.97 |

Using the alternating PG19 comparison with sequential scans disabled
gave the following elapsed medians in ms.

| Query | PG19 ops | SeekDB ops | PG19 path_ops | SeekDB path_ops |
| --- | ---: | ---: | ---: | ---: |
| First status hit | 71.28 | 6.29 | 26.90 | 2.29 |
| Nested filter | 34.09 | 55.76 | 2.53 | 26.84 |
| Nested containment | 42.78 | 71.09 | 4.15 | 24.54 |
| All status hits | 191.15 | 1,030.32 | 202.24 | 1,233.82 |

#### Planner choices and first-row latency

With both scan types enabled, both systems chose bitmap scans for
the five counts. PG19 chose a sequential scan for the first status
hit, while SeekDB used the bitmap. Compare these settings separately.
Use the same servers on CPUs 2–5, 128 MB work_mem, parallelism disabled,
and verify each plan and result before timing. For the count alternate
bitmap and sequential scans in three ABBA rounds, running PG19 then
SeekDB at each step. For the first row, alternate the servers in ten
ABBA rounds under each setting. Discard one warmup per query. All
values below are elapsed medians in ms.

| Query and settings | PG19 ops | SeekDB ops | PG19 path_ops | SeekDB path_ops |
| --- | ---: | ---: | ---: | ---: |
| Count, bitmap | 204.34 | 1,281.64 | 169.87 | 1,119.15 |
| Count, sequential | 423.85 | 2,839.09 | 405.54 | 2,628.42 |
| First, both enabled | 0.280 | 2.654 | 0.213 | 1.715 |
| First, sequential | 0.241 | 0.843 | 0.268 | 0.773 |

In this fixture the first status match is the third row. The advantage
for sequential startup changes with the location of the first match.
Repeat `SELECT id FROM gin_docs WHERE doc @@ '$.id == 999999' LIMIT 1`
with each ID below. Compare both scans enabled (A) with bitmap disabled
(B) in ABBA then BAAB order, PG19 then SeekDB per step. Verify each
returned ID or empty result. SeekDB chose the index for all three.
The table gives SeekDB medians over four runs per setting in ms.

| ID | ops A → B | path_ops A → B |
| --- | ---: | ---: |
| 8 | 0.587 → 0.703 | 0.609 → 0.857 |
| 999999 | 0.998 → 2,931.775 | 1.272 → 2,992.554 |
| −1 (absent) | 1.893 → 3,611.318 | 1.069 → 3,348.463 |

A blanket preference for sequential scans with LIMIT would be costly.
The full counts also remain below the throughput target. To profile
the index path, run the status count eight times after an analyzed
warmup with sequential scans disabled. Sample the SQL thread for six
seconds beginning two seconds after startup using `perf record -e
cpu-clock:u -F 749`. In 4,315 / 4,424 samples (ops / path_ops), symbols
starting with ZSTD_, HUF_ or FSE_ accounted for about 17.02% / 16.88%
of self time. `ReadSelection::collect` accounted for 7.65% / 7.12%.
These are user-space samples and exclude time blocked on I/O.

#### Large out-of-line values

Use a fresh database per version, restart after loading, then compare
output with PG19 using unaligned tuples-only psql output. The ordered
documents, null flags and lengths, ID 87 index lookup and results
during and after a savepoint rollback matched byte for byte
(15,090,849 bytes). The transaction replaced `d.data` with `"short"`
on multiples of seven and deleted multiples of eleven.

```sql
CREATE TABLE ri_docs(id bigint PRIMARY KEY, d jsonb, note text, extra jsonb);
INSERT INTO ri_docs
SELECT i, jsonb_build_object('id',i,'data',repeat('ab',18000+i)),
       CASE WHEN i%2=0 THEN '' ELSE NULL END,
       jsonb_build_object('id',i,'data',repeat('xy',9500+i))
FROM generate_series(1,96) s(i);
CREATE INDEX ri_ix ON ri_docs USING gin (d jsonb_path_ops);
```

For timings enable sequential scans and disable bitmap scans. Verify
a sequential plan and 96 matches for each `SELECT count(*) FROM ri_docs`
with the filters below. Warm up once, run ten ABBA rounds and exchange
the two databases on restart. Median thread CPU in ms varied across
copies, including on the control. The results do not establish a
speedup for large documents.

| Filter | First pair | Copies exchanged |
| --- | ---: | ---: |
| `true` | 0.326 → 0.485 | 0.330 → 0.376 |
| `d @@ '$.id > 0'` | 2.035 → 2.359 | 1.719 → 1.728 |
| `d @@ '$.id > 0' AND extra @@ '$.id > 0'` | 3.153 → 3.454 | 3.457 → 3.174 |

#### Single-locator startup experiment

A separate trial on top of `53bb24b1f9` limited the first ordered
posting window to one distinct key, consuming duplicates and retaining
one lookahead. It then resumed with the regular 256-word window. For
the status predicate this changed the number of index candidates from
129 to 2 with LIMIT 1 and from 129 to 4,097 with LIMIT 2. Compare the
production reader with the trial on CPUs 6–7, then restart with the
copies exchanged. Verify the ordered ID prefix for each limited query
and all 250,000 hits for the count. After warmup use ten ABBA rounds
for each limit and three for the count. Elapsed medians in ms follow.

| Class and copy | LIMIT 1 | LIMIT 2 | Count |
| --- | ---: | ---: | ---: |
| ops | 3.522 → 3.651 | 3.796 → 6.265 | 1,160 → 1,244 |
| ops exchanged | 7.360 → 7.742 | 5.563 → 9.553 | 1,015 → 1,048 |
| path_ops | 2.292 → 2.396 | 2.414 → 4.799 | 1,020 → 1,052 |
| path_ops exchanged | 1.999 → 1.729 | 2.279 → 4.466 | 1,040 → 1,088 |

Only one first-row comparison improved, and all four second-row and
count comparisons regressed. The production reader retains the initial
eight-word window. The trial samples are under `first_locator_experiment`.

### Covered JSONB postings

[Measurements](json-gin-covered.json) compare `2102499064` and
`cf4abeafb8`. In the original million-row status count, four instrumented
runs gave the following mean elapsed times in ms. The posting and heap
timers wrap one signed posting read and one heap cursor advance. Both
are inside the source timer, which also includes other scan work.
Predicate evaluation is timed around the executor's batch filter.
These measurements include timer overhead.

| Class | Postings | Heap | Source total | Filter |
| --- | ---: | ---: | ---: | ---: |
| jsonb_ops | 198 | 827 | 1,433 | 292 |
| jsonb_path_ops | 143 | 616 | 1,064 | 218 |

#### Coverage and visibility

A hash or member fingerprint can only identify a candidate. On a compact
signed primary key the posting now stores up to 64 bytes of evidence in
its MVCC value. The logical key still ends with the primary key. The
evidence contains the complete sequence of object names separated by
zero bytes and the normalized JSON scalar. Arrays and overlong paths
lose coverage. A repeated term keeps one deterministic witness. Any
other value under the same hash is still eligible for recheck.

The planner requires a single complete supported predicate on a plain
column, a single term, and no required output columns beyond the signed
primary key. This includes direct scalar equality under `@@`, a terminal
equality filter under `@?` and singleton object containment when they
lower to one term. Row security, expression indexes, extra filters,
wide locators and projections needing the document keep the original
reader. Both scan types still check visibility and cancellation. A
payload change on a stable key uses the existing index update path.

The executor fuses the adjacent filter and posting reader. Exact hits
return the key directly. An inconclusive posting starts one ordinary
heap window, including its original SQL recheck. Coverage resumes at
the next window boundary. No new resident cache is required.

```sql
SET work_mem = '128MB';
SET enable_seqscan = off;
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF)
SELECT count(*) FROM gin_docs WHERE doc @@ '$.status == 3';
BEGIN;
UPDATE gin_docs SET doc = jsonb_set(doc, '{status}', '[3]') WHERE id = 3;
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF)
SELECT count(*) FROM gin_docs WHERE doc @@ 'strict $.status == 3';
ROLLBACK;
```

Both classes reported 250,000 index entries and zero heap fetches on
the first count. With the first hit changed to an array, both reported
128 heap fetches and one strict rejection. The strict count and ID sum
were 249,999 and 125,000,249,997. Lax mode retained all 250,000 hits.
The intermediate reader in `180a7a3f85` sent the entire remaining list
to the heap and took 1,664 / 1,316 ms for the strict count. The bounded
reader took 230 / 240 ms in single observations on separate copies.

#### Query measurements

Load once with `json_gin_bench.py load` using the million-row procedure
above. Copy the stopped database for each index build. Restart and
verify all IDs with `read`. Use `json_gin_compare.py --rounds 3 --first`
on CPUs 6–7, restart and reverse the class order. The first two timing columns
are pooled elapsed medians in ms over 12 observations per build.
The last two compare PG19 and the new reader separately on CPUs 2–5
using `--postgres-baseline`, three server starts with the middle class
order reversed, and 18 observations per side. Both comparisons disable
sequential scans. The earlier runs overlapped other verification work
on separate CPU sets. The host was shared.

| Class and query | Baseline (6–7) | Candidate (6–7) | PG19 (2–5) | Candidate (2–5) |
| --- | ---: | ---: | ---: | ---: |
| ops status count | 1,262.09 | 267.65 | 262.65 | 318.54 |
| path_ops status count | 1,029.84 | 218.89 | 238.58 | 287.00 |
| ops nested filter | 51.11 | 52.91 | 47.47 | 84.00 |
| path_ops nested filter | 22.58 | 4.27 | 2.08 | 3.23 |
| ops nested containment | 78.82 | 83.33 | 53.62 | 112.96 |
| path_ops nested containment | 27.79 | 25.99 | 3.97 | 27.28 |
| ops first status hit | 4.87 | 5.45 | 48.33 | 6.06 |
| path_ops first status hit | 3.27 | 3.02 | 26.74 | 3.59 |

Status count throughput rose about 4.7 times for both classes. Relative
to PG19 it reached 82.5% and 83.1% by pooled median. Per-start ratios
ranged from 68% to 105% for ops and 63% to 105% for path_ops. Multi-term
containment remains well behind the target.

For a separate comparison, enable both scan types, verify each plan, discard one warmup and
alternate servers for five ABBA rounds per count and ten per first hit.
Both chose bitmaps for counts. PG19 chose sequential reads for LIMIT 1
where the third row already matched. SeekDB used the index.

| Query | PG19 ops | SeekDB ops | PG19 path_ops | SeekDB path_ops |
| --- | ---: | ---: | ---: | ---: |
| Status count (ms) | 209.49 | 225.95 | 190.50 | 255.21 |
| First hit (ms) | 0.235 | 3.648 | 0.383 | 2.411 |

#### Storage and writes

Each build below is a single observation. The first prototype repeated
the primary key in its payload. Reading the existing key suffix reduced
the increase in reported index size to 0.3% / 5.7%. Build WAL grew by
11.7% / 44.3%. The raw file also contains single-batch rollback and
committed write timings and WAL deltas from `write` and `maintain`.
They do not establish a sustained write throughput improvement.

| Class | Build ms | Index bytes | Build WAL bytes |
| --- | ---: | ---: | ---: |
| ops | 20,159 → 19,516 | 120,567,900 → 120,919,925 | 15,980,028 → 17,852,768 |
| path_ops | 15,395 → 11,368 | 66,618,066 → 70,441,371 | 13,033,768 → 18,810,665 |

Use [the member regression](../../../tests/pgtest/cases/index/t/jsonb_gin_members.test)
to exercise collisions, value-only changes, arrays, rollback and the
return to covered reads. The [posting regression](../../../tests/pgtest/cases/index/t/jsonb_postings.test)
checks that LIMIT 1 reads just one proven posting. A separate two-session
test changed a scalar into an array at a stable key and confirmed both
repeatable-read visibility and the new result after commit and restart.

### Intersecting covered JSONB terms

The [compound measurements](json-gin-intersection.json) compare
`b26163fe9c` with `3a5e25ae26`. This extends the single-term implementation
described above. The original posting query remains available to scans
that require heap data. For a covered projection the planner can also
supply a list of necessary scalar terms and the exact object paths and
values they must establish.

For one equality, a matching scalar witness also proves all ancestor
keys. For containment of nonempty objects, every leaf must hold for
the same visible primary key. JSONB assigns each object key a unique
value, so these leaf proofs establish the required hierarchy. Empty
objects, arrays, overlong paths and queries requiring more than eight
leaves keep the ordinary plan. An ambiguous hash or duplicate token
still requires verification. The existing projection, row security,
operator and snapshot checks remain in effect.

The index writer can append short top-level scalar fields to nested
postings. A byte that cannot occur in UTF-8 separates complete witnesses.
The combined payload stays within 64 bytes per posting and the extra
bytes across the entire document stay within 32. Changing a root field
can now rewrite an otherwise stable nested posting under MVCC. There
is no additional resident cache.

The reader starts with a nested term when possible. If its payload
proves the entire predicate, the reader returns the primary key. For
containment, a different scalar on the same complete path rules out
that row. Missing evidence is inconclusive. The reader merges nearby
locators in order and uses snapshot point reads for large gaps.
Payload mismatches that remain ambiguous use the original heap
predicate. The statement owns and charges the bounded cursor array,
key buffers and heap mask. The intersection checks cancellation even
when it never produces a row.

#### Million-row results

Use the preceding million-row procedure with the same release builds
and PG19 reference `154617c64f`. Rebuild each operator class separately.
The nested count and the terminal filter both return 1,000 IDs on this
fixture. The queries have different semantics on other data.

```sql
SELECT count(*) FROM gin_docs WHERE doc @> '{"meta":{"n":7},"status":3}';
SELECT count(*) FROM gin_docs WHERE doc @? '$.meta.n ? (@ == 7)';
SELECT count(*) FROM gin_docs WHERE doc @> '{"meta":{"n":7},"status":2}';
```

Run `json_gin_compare.py --rounds 3 --first` with sequential scans
disabled. For the two SeekDB builds use CPUs 6–7 and two starts with
opposite class order. For PG19 and SeekDB use CPUs 2–5,
`--postgres-baseline` and three starts in ops then path_ops order.
Each pair uses ABBA sampling and verifies the count and plan. The table
reports pooled median elapsed milliseconds for 12 and 18 samples per
side respectively. The host was shared and some runs overlapped
validation on other cores. Compare within each pair of columns.

| Class and query | Before (6–7) | After (6–7) | PG19 (2–5) | After (2–5) |
| --- | ---: | ---: | ---: | ---: |
| ops nested containment | 99.701 | 6.096 | 50.466 | 6.783 |
| path_ops nested containment | 26.215 | 4.313 | 4.474 | 2.959 |
| ops nested filter | 57.889 | 5.711 | 43.301 | 6.061 |
| path_ops nested filter | 3.943 | 3.501 | 2.353 | 3.325 |
| ops status count | 239.745 | 263.088 | 268.071 | 302.935 |
| path_ops status count | 269.929 | 250.859 | 263.488 | 343.650 |

Both compound counts used 1,000 index entries and zero heap fetches.
A prototype with independent point reads (`8e79125d48`) took 43–48 ms
on warm path_ops probes. The third query returns no rows. With shared
fields, distinguishing a contradiction from missing evidence reduced
the number of entries read from 4,999 to 2,000 for both classes. The
raw contradiction arrays contain two passes of the third query followed
in each pass by containment of (meta.n = 7, id = 997007), (meta.n = 7,
id = -1) and (id = 997007, status = 3).

With sequential scans enabled, both engines still chose bitmap plans.
After one warmup, five ABBA rounds gave these elapsed medians in ms.

| Query | PG19 ops | SeekDB ops | PG19 path_ops | SeekDB path_ops |
| --- | ---: | ---: | ---: | ---: |
| Nested containment | 48.995 | 6.155 | 3.961 | 3.667 |
| Nested filter | 47.876 | 6.834 | 2.845 | 3.458 |

The forced path_ops filter and status count reached 70.8% and 76.7%
of PG19 throughput. Two-ID and absent-ID probes reached 70.2% and
66.9%. The ops status count also slowed in the before/after pair.
These remain open performance issues.

#### Write costs and validation

For the build comparison, copy the same stopped unindexed database,
run `json_gin_bench.py build`, restart, and run `read --samples 1`.
Verify every returned ID against the generated sets. Run ops before
then after, followed by path_ops after then before. Each build time
below is a single observation.

| Class | Build ms | Index bytes | Build WAL bytes |
| --- | ---: | ---: | ---: |
| ops | 20,674 → 19,683 | 120,919,925 → 124,466,694 | 17,852,893 → 19,329,000 |
| path_ops | 11,511 → 11,392 | 70,441,371 → 74,602,295 | 18,810,665 → 20,650,621 |

Reported index size grew by 2.9% for ops and 5.9% for path_ops.
WAL during the builds grew by 8.3% and 9.8% respectively.

The standard `maintain` fixture has only root scalars. To measure the
additional writes, repeat its 1,000-row committed insert, update and
delete twice per side in ABBA order. Add
`'nested',jsonb_build_object('x',1)` to each constructed document
and require `"nested":{"x":1}` alongside the batch field in both
verification queries. Changing only the batch field increased update
WAL from 720,117 to 808,117 bytes (+12.2%) in both classes.
The samples do not establish a sustained write throughput improvement.

The member regression exercises savepoints, extreme signed IDs, empty
containers, colliding hints, changes to a root field at a stable nested
key and restart. Two-session checks also swapped two root values while
a repeatable-read transaction held the original snapshot. Both operator
classes returned the old rows in that snapshot and the new rows after
commit and restart. A 120,000-row disjoint case checked cancellation
and recovery to a savepoint. The matching LIMIT 1 read one posting.

The candidate passed the nine core cases, 3,084 generated statements,
459 GIN checks and an additional 24,510 rows compared with PG19.
Local Linux downstream runs passed all 26 JSON cases including pg043,
pg044, pg115, pg118 and pg121. Existing JSON assertions still apply.
The broader run passed 30 of 31 cases with the previously observed
pg024 trigger snapshot failure. External downstream validation remains
pending.

### Batch counting and compressed posting reads

[Raw samples](json-gin-batches.json) cover baseline `9f800d130f`,
counting change `8437822d22` and candidate `7489e40060` including
the flat row change in `2a7289a3d6`. All three read copies of the same
stopped million-row databases. Index contents, evidence limits and
cache policy stayed unchanged.

#### Execution and ownership

A scalar row count can ask the existing batch stream for cardinality
alone. The posting source can now supply it. It accepts either the
original filter or that filter under an empty projection. Computed
projections, grouping sets, filtered counts and partial aggregates keep
their ordinary execution. A count request consumes at most 1,024
matches at a time. Projecting callers supply a destination for proven
keys. The SQL reader stops each run at the first candidate, allowing
the executor to recheck that row before requesting more. Visibility,
cancellation and LIMIT still apply. Scan and filter metrics measure
their own batches.

Flat SSTable scans now search the edge blocks for the requested bounds
using the complete binary key. Narrow rows share one projection of the
key, tag and value. A compressed value can be borrowed from the expanded
envelope owned by the current block cursor until refill. Previously its
address fell outside the original disk read, forcing a separate owned
copy. Uncompressed spans still refer to the pinned read. Short-lived
point callbacks retain the owned fallback. There is no new resident
cache or change to the on-disk format.

#### Allocation experiment

A temporary wrapper around the release server's Rust global allocator
counted allocation, zeroed allocation and reallocation calls and their
requested sizes per thread. For each warmed ops count, run one and
five copies of the query on separate fresh connections with identical
settings. Subtract the one-query totals from the five-query totals,
divide by four and average two pairs. The raw triples contain total
calls, included reallocations and requested bytes. This measures client
thread allocation traffic. It excludes other threads and does not
measure peak memory. Timing runs used uninstrumented binaries.

| Status count, 250,000 hits | Calls per query | Requested bytes |
| --- | ---: | ---: |
| Baseline | 521,813 | 33,790,374 |
| Batch delivery alone | 521,813 | 33,790,374 |
| Count through empty projection | 252,277 | 10,165,022 |
| Including storage changes | 2,277 | 4,167,070 |

A CPU profile of path_ops used `perf record -e cpu-clock:u -F 997`
on the SQL client thread. Run each query repeatedly in one connection
for a four-second sample. Check all 32 common counts, 3,000 filter
counts and 18,000 misses. The baseline showed both aggregate advancement
and block decoding. The final dense scan still spends substantial CPU
collecting rows, advancing the storage cursor and decoding flat cells.

#### Release measurements

Use the million-row procedure above. Check the complete ID sets with
`json_gin_bench.py read`. Run `json_gin_compare.py --rounds 3 --first`
with sequential scans disabled. For each SeekDB pair use CPUs 6–7,
restart and reverse class order. For PG19 and SeekDB use CPUs 2–5,
`--postgres-baseline` and three starts with reversed middle class order.
Median elapsed times below use 12 and 18 observations per side
respectively. The shared host had scheduling variability and concurrent
validation on other cores. Only compare within a pair of columns.

| Class and count | Before (6–7) | After (6–7) | PG19 (2–5) | After (2–5) |
| --- | ---: | ---: | ---: | ---: |
| ops status | 240.839 | 164.567 | 287.957 | 227.924 |
| path_ops status | 264.241 | 176.354 | 266.848 | 216.516 |
| ops nested filter | 3.944 | 3.296 | 53.669 | 5.927 |
| path_ops nested filter | 3.856 | 2.679 | 3.577 | 3.549 |
| ops nested containment | 4.399 | 3.926 | 58.620 | 6.622 |
| path_ops nested containment | 4.600 | 2.845 | 5.813 | 4.266 |

Separate paired comparisons isolate each step. Count-only delivery
reduced median status CPU from 263.76 to 185.90 ms for ops and
241.88 to 172.09 ms for path_ops. In the storage comparison the
respective medians fell from 236.19 to 211.56 ms and from 231.30
to 187.07 ms. The ops miss regressed from 0.741 to 0.876 ms in
the overall before/after run, with nearly unchanged CPU.

With sequential scans enabled both engines chose bitmaps. After one
warmup, five ABBA rounds gave the following elapsed medians in ms.

| Query | PG19 ops | SeekDB ops | PG19 path_ops | SeekDB path_ops |
| --- | ---: | ---: | ---: | ---: |
| Status count | 288.244 | 198.364 | 244.935 | 179.535 |
| Nested filter | 48.674 | 3.840 | 3.399 | 3.429 |
| Nested containment | 41.203 | 3.683 | 7.324 | 5.319 |
| Two IDs | 65.399 | 1.914 | 0.615 | 0.771 |
| Missing ID | 0.911 | 0.807 | 0.455 | 0.663 |

Short path_ops queries still need work. Throughput was 79.7% for two
IDs and 68.7% for a miss. The forced runs gave 65.7% and 83.6%.
A separate 30-round diagnostic alternated ordinary statements and SQL
PREPARE/EXECUTE, verified both plans, and recorded planning and execution
with EXPLAIN ANALYZE, TIMING OFF. For a miss, SeekDB reported 0.325 ms
planning and 0.054 ms execution. For two IDs these values were 0.334
and 0.183 ms. Prepared statements alone saved little. Reported phase
boundaries can differ between engines. Investigate planning and binding
before considering a new posting layout for these queries.

#### Verification

The [dense regression](../../../tests/pgtest/cases/index/t/jsonb_gin_dense.test)
checks strict, lax, filtered and empty counts with lossy hits. Skipping
the recheck changed a strict count from 427 to 1,027 and failed the
test. The [block tests](../../../rust/storage/tests/blocks.rs) cover
both scan directions, inclusive and exclusive endpoints, compression
off, Zstd and Zlib. Reversing either bound or using the wrong backing
buffer failed the tests. Disabling borrowing on both sides preserved
results by restoring the old copy fallback.

The candidate passed 22 Rust tests, seven focused GIN and product cases,
the 41, 7 and 169 case integration groups, nine core cases, 3,084 PG19
differential statements, 459 GIN checks and 24,510 additional compared
rows. The workload also checked repeatable reads, cancellation, recovery,
write maintenance, four concurrent clients and reopen. Clippy completed
with existing warnings and the architecture check passed. Linux local
downstream JSON cases passed 26/26, including pg043, pg044, pg115,
pg118 and pg121. The full selection matched prior outputs with the
existing pg024 trigger snapshot failure (30/31). No downstream assertion
changes are needed. External pipeline verification remains pending.

## JSON input

The [native parser](../../../rust/json/src/postgres/syntax.rs) scans a UTF-8
document with an explicit stack. Each frame records the opening delimiter's
offset and child count. SQL input charges this stack against the session's
stack budget. The lexer reports the byte position and grammar expectation
for diagnostics. Consumers choose whether to decode strings.

- For `json`, validate the spelling of escapes and numbers and keep the
  original document. A lone escaped UTF-16 surrogate is valid at this stage.
- For `jsonb`, decode keys and strings, validate surrogate pairs, reject
  U+0000 and normalize numeric tokens with decimal arithmetic. Every value
  is checked, including an earlier occurrence of a duplicate key.
- On each closing delimiter, the [binary builder](../../../rust/json/src/postgres/jsonb/builder.rs)
  knows the child count. It writes the directory and links it to encoded
  child fragments in output order. One final copy produces the storage
  image. Input construction needs no recursive value tree.
- Text operators can borrow each child's original source span. Comparisons,
  containment and updates have their own traversal limits. The input stack
  budget does not determine those limits.

## Document and path storage

On a new deployment a scalar `json` column stores its original text. A
`jsonb` or `jsonpath` column stores a versioned byte sequence. Both formats
use little-endian 32-bit lengths or offsets. All references are relative to
the containing record. Values can move between rows without pointer fixups.

- A JSONB value starts with version byte 2 and a tagged node. A container
  stores a count and a directory of end offsets into its payload. An array
  has one entry per element. Containers with at least 32 children store
  the canonical text length in a four-byte word between the directory
  and payload. Memory accounting can skip these entire subtrees even
  when a smaller object encloses them. The builder counts only surviving
  members after duplicate removal. The reader rejects version 1 images.
  An object stores decoded keys first, followed
  by their values in the same order. Ordering by UTF-8 byte length and then
  bytes permits binary search. String values keep JSON quoting. Decimal
  values retain their normalized spelling and scale.
- JSONPath storage version 3 has a version byte, flags for lax mode,
  object IDs and regular expressions, and a little-endian 32-bit root block
  length. The reader rejects truncated or extended programs in constant
  time before interpreting the root opcode. The [PEG grammar](../../../rust/json/src/postgres/jsonpath/parser.rs)
  appends operands before their operators using a per-parse
  [builder](../../../rust/json/src/postgres/jsonpath/program/builder.rs).
  Each reduction returns a byte position and a semantic category. A failed
  optional step restores both the output length and flags. Only a complete
  parse can publish the buffer.
- The final byte identifies the root operation. A binary expression records
  the left operand's length after the two operands, followed by the operator
  number and tag. A chain records the base length after the steps. Step and
  subscript lengths allow forward iteration. The [reader](../../../rust/json/src/postgres/jsonpath/program.rs)
  borrows slices of this image for execution, GIN condition extraction,
  regex validation and text output. None of these needs an owned expression
  tree. SQL input validates regular expressions after successful parsing
  to preserve error precedence.
- A successful literal cast can be folded into a shared plan constant.
  Stored paths and documents feed the evaluator directly. A computed value
  supplied as text still needs encoding. The evaluator derives PostgreSQL
  object offsets only when a path uses `.keyvalue()`.
- Text casts and display share a lazy rendering. When a blocking operator
  retains a scalar, it also fixes the size of this cache. A later comparison
  must not change the number of bytes released by a sort or aggregate.
  The PostgreSQL binary protocol for these two types keeps its version byte
  and text payload. The private row layout does not cross that boundary.
  Reload existing data from text before using this layout on a fresh
  cluster. The reader rejects version 1 JSONPath images.

To check reuse, count calls to path parsing, document encoding and text
rendering while doubling the row count for the same filter. Check a literal,
a bound parameter and a stored path separately. Measure text export separately
as it requires rendering the selected values.

## P1 completion criteria

- Exercise members, variables, wildcard and recursive traversal, subscript
  expressions, ranges, filters, three-valued logic, arithmetic, regular
  expressions and item methods. Preserve scale, order and repeated results.
- Verify defaults, named arguments, prepared queries, set-returning functions
  in SELECT and FROM, lax and strict, silent errors, recovery, UTC and a zone
  with daylight saving transitions. Check volatility and index eligibility.
- Check plans and heap rechecks with jsonb_ops and jsonb_path_ops. Fall back
  to a full scan when no necessary condition can be extracted.
- Compare small-document throughput, large-array first hit and miss, deep
  nesting, repeated results and long strings. Record latency and peak memory
  on equivalent workloads. Cancellation and memory errors must propagate
  even in silent mode. Check that a subsequent statement can run.
- Run upstream tests unchanged. Track every difference with a reproducer.
  Resolve differences in observable behavior. Report diagnostic wording
  and presentation differences separately and keep the original test status.
  Check downstream pg044_json_empty_array_comparison and record the tested
  revision, job results or a justified skip.

## First P1 implementation

At `877d016871`, the three unchanged path suites pass against the pinned
PostgreSQL 19 regression files. The [project cases](../../../tests/pgtest/cases/dml/t/jsonpath_functions.test)
exercise the SQL entry points. The [GIN cases](../../../tests/pgtest/cases/index/t/jsonb_postings.test)
also check plans and rechecks. Local checks covered text and binary libpq
parameters and results, restart, cancellation and the 22 queries from
`pg044_json_empty_array_comparison` at `seekdb_test` revision `985c9b6e6`.
The downstream pipeline is still pending.

One difference from PostgreSQL 19.0 depends on the order of operations.
Run lines 386–396 of [jsonb_jsonpath.sql](../../../tests/pg_regress/core/sql/jsonb_jsonpath.sql)
in one session. After filling the date template cache and calling
`to_char`, 19.0 accepts `HH24zMI`. The pinned upstream version and this
implementation reject the unquoted separator with SQLSTATE `22007`.

The following local measurements compare `0055812c02` and `877d016871`.
Both used Linux x86-64, Rust 1.100.0, a development build without debug
symbols and one psql client over loopback. Numbers are median elapsed
milliseconds across seven executions after one warmup, with one JSONB
row selected by primary key. Use a release build for capacity planning.

| Query on a stored document | Baseline ms | First P1 ms |
| --- | ---: | ---: |
| Match a small object with `$.x == 2` | 2.38 | 1.74 |
| First match in an array of 30,000 numbers | 208.95 | 1.84 |
| No match in the same array | 191.24 | 153.09 |
| Follow 30 nested arrays with `[0]` | 2.35 | 4.21 |
| Return the first element five times using one subscript list | 36.67 | 2.83 |
| Wrap a 100,000-character string in an array | 5.17 | 2.74 |

Peak server RSS across these queries was 80,108 KiB and 76,664 KiB,
respectively. Nested traversal still scans children repeatedly. Profile
that case before choosing a different document representation.
