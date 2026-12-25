# PostgreSQL 19 Regression & Isolation Test Suite

This directory vendors the upstream PostgreSQL 19 (`REL_19_STABLE`) regression, isolation, and contrib SQL test suites along with schedules and runner scripts for validating PostgreSQL protocol and SQL compatibility.

## Directory layout

- `core/`: Curated SQL and a single set of expected outputs generated on PostgreSQL 19. Run with `--schedule core`. Use explicit ordering where row order matters and check data changes independently of physical plans.
- `ci/` holds independent copies of passing cases from `core/`, their primary expected outputs, COPY data and a dedicated `parallel_schedule`.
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

### Run the seekrust CI suite

Use a fresh instance for each run. The runner reads SQL, expected output and
COPY data from `ci/` and checks that every SQL file ran exactly once.

CI starts `pgtest` and the PG19 setup and regression run in parallel. They
share a release binary and use separate run directories. Each server binds
its own port and publishes it in `run/instance.lock`. CI reports both
results and fails if either suite fails.

```bash
./tests/pg_regress/run.sh --schedule ci \
  --seekdb target/release/seekdb --run-dir "$(mktemp -d)" \
  --pg-bin-dir build/pg19-client/bin --user root
```

To add a passing case, keep the original files and schedule in `core/` intact.

1. Copy `core/sql/<case>.sql` and `core/expected/<case>.out` to the matching
   directories in `ci/`. Preserve the bytes, including psql padding. Leave
   alternate expected outputs in `core/`.
2. Copy any required data into `ci/data/`. Include any prerequisite cases.
3. Add each name once to `ci/parallel_schedule`. Keep `test_setup` on the
   first line by itself. Tests on the same line run in parallel, and each
   line finishes before the next one starts. Preserve the ordering in
   `core/parallel_schedule` when adding groups.
4. Run the full CI suite above. Fix any differences before adding the case.

CI shares the PostgreSQL client archive through `DEP_CACHE_DIR` alongside
the Go toolchain. The runner uses shared NFS when available and falls back
to a job-local cache. On a cache miss or a failed integrity check, CI builds
the commit pinned in `UPSTREAM_VERSION`. If the Ubuntu amd64 runner lacks
Bison, Flex or M4, the setup script verifies and unpacks their packages into
the job directory without installing system packages. Each job runs its own
local copy of the client.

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
