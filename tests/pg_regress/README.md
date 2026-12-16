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

### Required PostgreSQL cases on seekrust

CI uses prebuilt Linux x86_64 clients from conda-forge compatible with glibc 2.17.
The download manifest pins each package by SHA256. Both tools must report the
`pg_version` in `UPSTREAM_VERSION`. The upstream commit still identifies the test
inputs. To reproduce the CI run with curl, unzip, zstd and GNU tar installed, run

```bash
.github/script/seekdb/pg19-client.sh build/pg19-packages build/pg19-client.tar.gz
mkdir -p build/pg19-client
tar -xzf build/pg19-client.tar.gz -C build/pg19-client
./tests/pg_regress/run.sh --schedule ci --max-connections 8 \
  --seekdb target/release/seekdb --run-dir "$(mktemp -d)" \
  --pg-bin-dir build/pg19-client/bin
```

Add a passing case to `schedules/ci.schedule` in the order and parallel group
used by upstream. Each required case must pass pg_regress and match its expected
file byte for byte. CI starts one fresh database and permits file COPY from the
upstream regression data directory.

Only entries in `schedules/setup.list` may have output differences. Each needs
a `checks/<name>.sql` file whose queries return true for the required fixtures
at the end of the run. Missing results, incomplete input echoes, failed checks,
client failures, disconnections and internal errors still fail CI. To promote
a setup case, remove its name from the list.

For an intentional product difference, add a complete `overrides/expected/<name>.out`
or `overrides/sql/<name>.sql`. The CI schedule resolves each file independently
and writes `overrides.diff` for review. Other schedules use upstream inputs.

The `pg-regress-ci` artifact contains the raw pg_regress results, diffs,
server logs, and `ci.md`. Top-level counts and `pg_regress_exit_code` in
`summary.json` describe the unmodified runner verdict. The `ci` object records
the gate decision and each case's role and status.

## Outputs and exit codes

Each run writes `summary.json`, `pg_regress.log`, `results/`, and (on diffs) `regression.diffs` under `--output-dir` (or `<run-dir>/pg_<suite>_output`, or `build/pg_regress_runtime/` by default).

- `0`: All tests passed, or the CI schedule passed with only permitted setup differences.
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
