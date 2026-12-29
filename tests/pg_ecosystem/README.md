# PostgreSQL Ecosystem Compatibility Suite

Validates real-world PostgreSQL client, ORM, driver, and connection-pool stacks against either a native PostgreSQL 19 instance (`--database`) or a self-started SeekDB binary (`--seekdb`).

## Suites

- `psycopg3` (`test_psycopg3.py`): Extended Query (`prepare=True`), binary wire format round-trips, parameter type inference, pipelining, server-side cursors, text/binary `COPY`, savepoints, and error recovery.
- `sqlalchemy` (`test_sqlalchemy.py`): SQLAlchemy 2.x DDL (`create_all` / `drop_all`), full `Inspector` & `autoload_with` catalog introspection (`pg_catalog` / `information_schema`), declarative ORM sessions, relationships, `RETURNING`, savepoints, and `QueuePool` reuse.
- `pgx` (`pgx_compat_test.go`): Go `pgx/v5` default `QueryExecModeCacheStatement`, `QueryExecModeExec`, `pgx.Batch`, `CopyFrom`, concurrent `pgxpool`, binary type scanning, and `ALTER TABLE` statement cache invalidation (reuses `tools/sqltest/go.mod` with no extra Go module).
- `pgjdbc` (`PgJdbcCompatTest.java`): Java 8-compatible `pgjdbc` suite covering `prepareThreshold=1` binary scalar/array/JSONB/UUID/temporal round-trips, `RETURN_GENERATED_KEYS`, batched `INSERT`/`UPDATE`, savepoint rollback & `23505` recovery, `DatabaseMetaData` introspection, `CopyManager` text round-trip, and `setFetchSize(2)` streaming cursor (`Execute(max_rows > 0)`). Compiles with `javac` or `--ecj-jar` / `ECJ_JAR` fallback; skips cleanly when `--pgjdbc-jar` / `PGJDBC_JAR` is not configured.
- `pgbouncer` (`test_pgbouncer.py`): Real PgBouncer `pool_mode = transaction` multiplexing, `SET LOCAL` isolation, unnamed Extended Query reuse, rollback cleanup, and `DISCARD ALL` (runs when `--pgbouncer-url` or `PGBOUNCER_URL` is configured; skips cleanly otherwise).

## Quick Start

Install Python dependencies into an isolated environment:

```bash
python3 -m venv .venv-pg-eco
.venv-pg-eco/bin/pip install -r tests/pg_ecosystem/requirements.txt
```

Run against a native PostgreSQL 19 oracle:

```bash
python3 tests/pg_ecosystem/run_ecosystem.py \
  --database "postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable" \
  --python .venv-pg-eco/bin/python \
  --output-dir build/eco-pg19
```

Run against a self-started SeekDB binary (optionally passing `--pgjdbc-jar`, and `--ecj-jar` when `javac` is absent):

```bash
python3 tests/pg_ecosystem/run_ecosystem.py \
  --seekdb target/release/seekdb \
  --run-dir build/eco-seekdb \
  --python .venv-pg-eco/bin/python \
  --pgjdbc-jar /path/to/postgresql-42.7.8.jar
```

Run unit tests for the runner classification and report builder:

```bash
python3 -m unittest discover -s tests/pg_ecosystem -p 'test_runner_unit.py' -v
```

## Outputs

Each run writes:

- `summary.json`: Per-suite pass/fail/skip counts and categorized failure list.
- `ecosystem_report.md`: Compatibility and friction ledger grouped by failure category (`protocol_extended_query`, `catalog_introspection`, `syntax_or_unsupported`, `pool_state_error`, `behavior_diff`).
