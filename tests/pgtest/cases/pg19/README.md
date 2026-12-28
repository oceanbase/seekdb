# PostgreSQL 19 scalar regression cases

These 17 cases come from `tests/pg_regress/upstream/regress/sql` (see
`tests/pg_regress/upstream/COPYRIGHT`). Run them with the pgtest runner
and the `pg19/` filter. Use the unchanged upstream SQL and expected files
with pg_regress when checking exact PostgreSQL behavior.

## How to check the expected results

Start with a fresh PostgreSQL 19 database using UTF-8 and the C locale.
Apply `include/pg19.inc` and the fixtures in each test. Compare query rows,
including duplicates and NULLs, and the SQLSTATE of each expected error.
Keep the original statements and expected files as the reference when a
difference appears. Do not regenerate expected rows from seekdb.

* Each case sets up the prerequisites it needs from test_setup and cleans
  up its objects. Client formatting commands are omitted. Catalog queries
  cover psql descriptions, and INSERT supplies inline COPY data. For a
  statement that fails mid-stream, check the error rather than partial rows.
* In `case`, seekrust evaluates the selected arm at execution. The original
  `i > 100` query returns four zeros here. PostgreSQL 19 reports 22012
  while planning. A separate `i = 1` query checks 22012 on an evaluated arm.
* Unordered comparisons marked `--sorted_result` compare the whole multiset.
  In particular, CASE does not depend on heap order after UPDATE.
* `numeric` runs the to_number checks using the default decimal and grouping
  conventions. `strings` uses the default compression. The SET and RESET
  pairs for lc_numeric and default_toast_compression are omitted.
  `settings.unsupported_options` checks that both settings are rejected.
* `strings` uses the five checks in `tests/pg_regress/core/sql/strings.sql`
  for stored values and compression. PostgreSQL's internal TOAST relation
  and chunk counts are outside these checks.
* `expressions` checks all four EXPLAIN outputs against seekdb's physical
  plans. Keep real Result projections, cast calls, index conditions and IN
  lists. Check SQL values and catalog metadata separately against PG19.

## Additional behavior covered by basic

* `time_and_clocks` keeps the literal input context fixed at PREPARE.
  Text arguments and runtime casts use the execution session. A changed
  direct table target requires a fresh PREPARE (0A000) before writing.
  This includes writes in CTEs. The retry checks both tables and a sequence
  to catch side effects before the last target is validated. Temporal arrays
  cover literal and runtime input, non-default lower bounds, NULL results
  of element casts, and text round trips across DateStyles and time zones.
  Check both occurrences of the repeated hour in New York and the different
  meanings of CST in Chicago and Shanghai. The extended protocol tests in
  `tests/recovery/native_server.py` check binary input errors.
  PostgreSQL can replan automatically after DDL. General dependency
  invalidation is outside this suite.
* Use explicit seconds for fractional time and include a date for regional
  time zones. Ambiguous two-field fractional input and undated regional
  zones are rejected. Fixed offsets remain supported.
* `string_and_like` rejects a dangling escape for non-NULL inputs even if
  matching would stop early. It also covers paired escapes and NULLs.
* `conditional_planning` checks CASE and COALESCE short-circuiting without
  requiring a particular planner traversal order for AND operands. It also
  distinguishes planning a reachable UNION branch over an empty relation
  from skipping an entire subquery in a discarded CASE arm.
