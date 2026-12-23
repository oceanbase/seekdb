# PostgreSQL 19 Regression & Isolation Test Suite

This directory vendors the upstream PostgreSQL 19 (`REL_19_STABLE`) regression, isolation, and contrib SQL test suites along with schedules and runner scripts for validating PostgreSQL protocol and SQL compatibility.

## Directory layout

- `upstream/COPYRIGHT`: Verbatim PostgreSQL License copyright notice exported from the upstream PostgreSQL root directory.
- `upstream/regress/`: Upstream PostgreSQL `src/test/regress` test cases (`sql/`, `expected/`, `data/`, `parallel_schedule`, `resultmap`).
- `upstream/isolation/`: Upstream PostgreSQL `src/test/isolation` concurrency specs (`specs/`, `expected/`, `isolation_schedule`).
- `upstream/contrib/`: Upstream PostgreSQL `contrib/*/sql`, `expected`, and `data` files across 54 modules.
- `schedules/`:
  - `gate.schedule`: Fast smoke subset (6 cases).
  - `basic_track.schedule`: Core SQL and data-type subset (40 cases).
  - `full_regress.schedule`: Full upstream `parallel_schedule`.
  - `unsupported.yaml`: Known cases requiring PostgreSQL `LANGUAGE C` / `regress.so` extensions, used for XPASS reporting.
- `run.py` / `run.sh`: Runner supporting both external endpoints (`--database`) and self-started `seekdb` instances (`--seekdb --run-dir`), producing `summary.json`, `pg_regress.log`, and `regression.diffs`.
- `build_pg19_client.sh`: Builds a minimal PostgreSQL 19 client toolchain (`psql`, `pg_regress`, `pg_isolation_regress`, `isolationtester`, `libpq`) from a local PostgreSQL git checkout.
- `sync_from_pg.py`: Re-syncs `upstream/`, `schedules/full_regress.schedule`, and `UPSTREAM_VERSION` from a local PostgreSQL git checkout.
- `UPSTREAM_VERSION`: Records the exact upstream PostgreSQL commit SHA, license, and file counts.

## Prepare PostgreSQL 19 client binaries

`run.py` locates `psql`, `pg_regress`, `pg_isolation_regress`, and `isolationtester` in the following order:

1. `--pg-bin-dir <dir>`
2. `PG_BIN_DIR` environment variable
3. `PATH` (when both the runner binary and `psql` live in the same directory)
4. Default local build output at `build/pg19-client/bin`

To build the minimal client toolchain locally from a PostgreSQL 19 git checkout:

```bash
./tests/pg_regress/build_pg19_client.sh --pg-repo /path/to/postgres
```

## Run tests

### Against an existing PostgreSQL / seekdb endpoint

Run the smoke gate schedule:

```bash
./tests/pg_regress/run.sh --database 127.0.0.1:5432 --schedule gate --recreate-db
```

Run the basic track or full regression schedule:

```bash
./tests/pg_regress/run.sh --database 127.0.0.1:5432 --schedule basic --recreate-db
./tests/pg_regress/run.sh --database 127.0.0.1:5432 --schedule full --recreate-db
```

Run the isolation suite (defaults to `upstream/isolation/isolation_schedule`):

```bash
./tests/pg_regress/run.sh --database 127.0.0.1:5432 --suite isolation --recreate-db
```

Pass `--pg-bin-dir /path/to/pg19/bin` if client binaries are outside `PATH` and `build/pg19-client/bin`.

### Against a self-started seekdb binary

```bash
./tests/pg_regress/run.sh \
  --seekdb target/release/seekdb \
  --run-dir "$(mktemp -d "$PWD/build/pg_regress.XXXXXX")" \
  --schedule gate \
  --dbname test
```

### Standalone psql commands

Run the single local case with the PostgreSQL 19 client on a fresh instance.
The expected output uses the default database `test` and role `root`.

```bash
./tests/pg_regress/run.sh --schedule psql \
  --seekdb target/release/seekdb --run-dir "$(mktemp -d)" \
  --pg-bin-dir build/pg19-client/bin
```

The case compares catalog listings, function and view definitions, CSV data,
expanded output, query buffers, bindings and pipeline results. It rolls back
its fixtures before reconnecting. Input and expected output live under
`local/`. The schedule runs only when explicitly selected.

## Outputs and exit codes

Each run writes `summary.json`, `pg_regress.log`, `results/`, and (on diffs) `regression.diffs` under `--output-dir` (or `<run-dir>/pg_<suite>_output`, or `build/pg_regress_runtime/` by default).

- `0`: All executed tests passed with no fatal server error.
- `1`: One or more tests failed (non-fatal diff, syntax error, or unsupported feature).
- `2`: Invalid arguments or missing prerequisites.
- `3`: Fatal server error detected (crash, unexpected disconnect, `XX000` internal error, or failed post-run health check).

## Sync upstream tests

```bash
python3 tests/pg_regress/sync_from_pg.py --pg-repo /path/to/postgres
```

## License & Attribution

- Files under `tests/pg_regress/upstream/` (SQL test scripts, expected outputs, schedules, and test data) originate from PostgreSQL 19.0 (`REL_19_STABLE`) and are licensed under the **PostgreSQL License**. See the verbatim copyright and license notice in [`tests/pg_regress/upstream/COPYRIGHT`](upstream/COPYRIGHT) and [`licenses/postgresql/COPYRIGHT`](../../licenses/postgresql/COPYRIGHT).
- The runner and sync scripts under `tests/pg_regress/` (`run.py`, `run.sh`, `sync_from_pg.py`, `build_pg19_client.sh`) are licensed under the Apache License, Version 2.0 (see repository root [`LICENSE`](../../LICENSE)).

## Focused Core compatibility run

Use PostgreSQL 19 clients and a fresh instance. The schedule runs `test_setup`
and the eleven cases below in Core order. It does not cover the full Core suite.

```bash
work=$(mktemp -d)
export SEEKDB_COPY_ROOT="$PWD/tests/pg_regress/core/data"
export SEEKDB_COPY_OUTPUT_ROOT="$work/out/results"
bash tests/pg_regress/run.sh --schedule core-compat --pg-bin-dir "$PG_BIN_DIR" \
  --seekdb "$SEEKDB_BIN" --run-dir "$work/server" --output-dir "$work/out" \
  --max-connections 3
```

The original TAP, `regression.diffs`, and `summary.json` retain the strict
PostgreSQL verdict. This schedule also writes `seekdb-summary.json` with
separate strict, adapted and failed lists. A successful exit requires a
complete run and a match for every case. Use `--schedule core` for the
unchanged strict suite.

| Case | Additional accepted behavior |
| --- | --- |
| portals | Check the scan with or without the shared index and the two SCROLL plans. Every FETCH, MOVE, error, and positioned write must match. See pgtest `dml.cursor_family`. |
| merge | Check four alternate plans and the sort method. Compare all rows including duplicates for the four unordered reads of sq_target and cj_target. See pgtest `dml.heap_presence`. |
| transactions | Four unordered reads of xacttest preserve every row and duplicate. |
| insert_conflict | JSON object key order and formatting may vary. Array order, values and types must match. Five unordered reads preserve row multiplicity. |
| pg_lsn | The distinct query may use the specified hash aggregation and sort plan. |
| write_parallel | The three grouped writes may use the specified serial plan. Run pgtest `dml.grouped_write_results` to check all three destination tables. |
| update | The correlated update may use the specified subplan. Eight unordered outputs may vary in order. Either of two offending rows can be diagnosed. See pgtest `dml.partition_update_atomic`. |
| psql | Compare full internal definitions for three routines, allow two absent operator comments, and compare all three unordered COPY rows. Signatures, return types, ACLs, other results and errors remain checked. See pgtest `catalog.information_helpers`, `ddl.acl_vectors` and `dml.search_debug`. |
| guc | For the unregistered `output_plugin_libraries` and `seq_page_cost` only, accept the explicit unknown-parameter error in place of PostgreSQL's invalid-value diagnostic. Check all session state, function settings, flags, and other errors exactly. |
| temp | The empty operator transaction may produce the disabled PREPARE error and hint. See pgtest `transaction.disabled_prepare_rollback`. This provides no coverage of enabled two-phase commit. |
| returning | Compare verbose plan targets and all unordered old/new rows. When physical CTIDs are unavailable, require the exact missing-column errors and re-run the affected block without only the CTID projections. Check every remaining column, row and diagnostic against the projected PostgreSQL oracle. The generated SQL and output are saved as `returning-projection.sql` and `returning-projection.out`. |

Review the line ranges and plan snapshots in `seekdb_expected.py` when
updating the PostgreSQL fixtures. Keep the original Core files intact.
