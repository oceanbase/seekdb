# SeekDB SQL regression tests

Run the bundled Linux x86-64 client from the repository root. Each case
initializes its own local SeekDB instance and opens a session named
`default` in database `test` as `root`. The client uses pgx directly.
Running cases requires `--seekdb`. Listing them does not.

```sh
tools/sqltest/bin/linux-amd64/sqltest --list-cases
tools/sqltest/bin/linux-amd64/sqltest -j 24 --seekdb target/release/seekdb
tools/sqltest/bin/linux-amd64/sqltest --seekdb target/release/seekdb basic.select_one index/
```

Pass a qualified case name, a suite ending in `/`, or `--case-list FILE`
with one selector per line. Relative list paths start at `--test-root`
(default `tests/pgtest`). Put flags before selectors. With no selectors the
runner discovers every case.

Cases run one at a time by default. Use `-j N` to run up to N cases in parallel.
Each worker uses a distinct port and starts a fresh instance for each case.
Results print as cases finish. A failure does not stop the remaining cases.

The default one-minute timeout starts when a worker picks up a case and
includes instance startup.
Change it with `--timeout 2m`. Failed runs retain their working directories.
Use `--run-dir DIR` to keep successful runs there too. Each start has a
separate console log. A result mismatch prints the first difference and
saves the actual output in `output.reject`.

## Write a case

Put SQL in `cases/<suite>/t/<name>.test` and expected output in
`cases/<suite>/r/<name>.result`. Use semicolons between statements.
Strings and quoted identifiers follow SeekDB's default quoting rules.
SQL comments can use `-- ` (with a space), `#` or `/* ... */`.
Place each control directive on its own line between statements.

The runner uses the PostgreSQL simple query protocol. Each result set
starts with column names, even for zero rows. Columns are tab-separated
and nulls print as `NULL`. Statements without a result set produce no
output. An unexpected SQL error fails the case.

| Directive | Action |
| --- | --- |
| `--connect c1` | Open a new session named `c1` and select it. |
| `--switch c1` | Select an existing session without changing its transaction. |
| `--disconnect c1` | Close that session. If it was current, switch or connect before issuing SQL. |
| `--send` | Send the next SQL statement without reading its response. |
| `--reap` | Read the current session's pending response and append its output here. |
| `--error 23505` | Require the next statement to fail with exactly this SQLSTATE. A match produces no output. |
| `--kill` | Send SIGKILL and wait for the process to exit. |
| `--shutdown` | Send SIGTERM and require a clean exit. |
| `--start` | Start the stopped instance using the same data directory and a fresh `default` session. |

A session may have one outstanding request. Reap it before reusing or
disconnecting that session, or finishing the case. Combine `--error` and
`--send` in either order to check an error at `--reap`. Sending a query
flushes it to the connection. It does not guarantee that the server has
already acquired a lock.

Stopping the instance terminates the process before closing clients, so an
open transaction can survive until the crash. Both stop commands discard
all sessions and outstanding requests. An unchecked `--error` expectation
still fails the case. Only `--start` is valid while the instance is stopped.

See [concurrent writes](../../tests/pgtest/cases/concurrency/t/row_lock.test)
and [crash recovery](../../tests/pgtest/cases/recovery/t/open_transaction.test).
Keep protocol assertions, timing checks and concurrent client retries in
[the native server suite](../../tests/recovery/native_server.py).
Test missing files and WAL recovery in [engine lifecycle tests](../../rust/engine/tests/lifecycle.rs).
Use [SQL session tests](../../rust/sql/src/session/tests.rs) when a SQL assertion
requires observing the engine's WAL recycling progress.

## Build

Use Go 1.25 or later. To build for the local platform, run

```sh
mkdir -p build
go -C tools/sqltest build -mod=readonly -o "$PWD/build/sqltest" .
```

Rebuild the bundled binary after changing the client. Update the SHA-256
and dependency licenses in `tools/sqltest/THIRD_PARTY_NOTICES`.

```sh
GOOS=linux GOARCH=amd64 CGO_ENABLED=0 go -C tools/sqltest build \
  -mod=readonly -trimpath -buildvcs=false -ldflags='-s -w' -o bin/linux-amd64/sqltest .
sha256sum tools/sqltest/bin/linux-amd64/sqltest
```

Case selection, result comparison and instance management were adapted
from `seekdb_test/tools/sqltest` at
`f3d7e8d2c06cd513e121527a3ba3ea87e022e5aa`.
