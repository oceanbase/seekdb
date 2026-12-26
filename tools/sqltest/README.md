# SeekDB SQL regression tests

Use Go 1.25 or later. From the repository root, run the client from source.
Go builds the runner once per invocation and caches build artifacts.
Each worker starts a local SeekDB instance. Each case opens a fresh pgx session
named `default` in database `test` as `root`. Running cases requires
`--seekdb`. Listing them does not.

```sh
go -C tools/sqltest run . --test-root ../../tests/pgtest --list-cases
go -C tools/sqltest run . --test-root ../../tests/pgtest -j 24 --seekdb "$PWD/target/release/seekdb"
go -C tools/sqltest run . --test-root ../../tests/pgtest --seekdb "$PWD/target/release/seekdb" basic.select_one index/
```

`go -C tools/sqltest` changes the working directory before running the client.
Relative paths such as `../../tests/pgtest` resolve from that directory.

Pass a qualified case name, a suite ending in `/`, or `--case-list FILE`
with one selector per line. Relative list paths start at `--test-root`
(default `tests/pgtest`). Put flags before selectors. With no selectors the
runner discovers every case.

Cases run one at a time by default. Use `-j N` to run up to N cases in parallel.
Each worker reuses its instance across successful cases. On every start the
server binds port 0 and publishes its PID and assigned port on separate lines
in `run/instance.lock`. The runner checks the PID and connects to that port.
`SHOW port` returns the configured value `0`. Use `$port` for the actual
port, which can change after each `--start`.
Close transactions and drop objects created by your case. Use `--init-files`
for SQL files to run on every new instance. Use `--query 'SELECT 1'` for a
single query outside the case runner.

Worker startup gets up to three attempts. Ordinary failures, including
timeouts and mismatches, get one retry on a fresh instance. Script errors,
skips and cancellation do not trigger a retry. The default limit is ten
minutes per case attempt, excluding worker startup. Set it with
`--case-timeout 2m` or `--timeout 2m`.

Use `--run-dir DIR` to choose the parent of the temporary run directory.
Successful runs clean it up. A mismatch saves actual output to
`<test-root>/rejects/<suite>/<name>.reject`. The terminal shows a progress
table. Redirected output includes worker and attempt numbers on stderr.
The summary counts startup errors, retries and recoveries separately.

The optional `<test-root>/sqltest.yaml` accepts `user`, `password`,
`init-files`, `suite-session-sql`, `ignore-trailing-space`,
`score-result-decimals` and `suite-score-result-decimals`. Paths in
`init-files` are relative to the test root. Explicit command line flags
override the corresponding settings.

## Write a case

Put SQL in `cases/<suite>/t/<name>.test` and expected output in
`cases/<suite>/r/<name>.result`. Use semicolons between statements.
Strings and quoted identifiers follow SeekDB's default quoting rules.
SQL comments can use `-- ` (with a space), `#` or `/* ... */`.
Place each control directive on its own line between statements.

The runner uses the PostgreSQL simple query protocol. By default it logs
SQL text with its delimiter. Use `--disable_query_log` for results alone. Each result set
starts with column names, even for zero rows. Columns are tab-separated
and nulls print as `NULL`. Statements without a result set add no rows. An unexpected SQL error fails the case.

| Directive | Action |
| --- | --- |
| `--connect c1` | Open a new session named `c1` and select it. |
| `--switch c1` or `--connection c1` | Select an existing session without changing its transaction. |
| `--disconnect c1` | Close that session. If it was current, switch or connect before issuing SQL. |
| `--send` | Send the next SQL statement without reading its response. |
| `--reap` | Read the current session's pending response and append its output here. |
| `--error 23505` | Require the next statement to fail with exactly this SQLSTATE. A match produces no output. |
| `--enable_command_tag ONCE` | Print the PostgreSQL command tag for the next statement. Omit `ONCE` to keep printing until `--disable_command_tag`. |
| `--expect_start_error --name=value diagnostic` | Require a separate server process to reject a command-line option and report the given text. Use `name=value` for an entry in `etc/seekdb.conf` or a bare word for a subcommand. |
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

The [script case](../../tests/pgtest/cases/runner/t/script.test) combines
`--let`, `query_get_value`, `if`, `while`, `--eval`, file commands, `--source`,
sorting and replacements. Session variables include `$current_connection`,
`$port` and `$sqlstate`. Legacy connection variable aliases refer to the
same worker. For SQL errors use PostgreSQL SQLSTATE codes. Metadata comes
from RowDescription, notices from the server and transaction state changes
from ReadyForQuery. Connections are limited to the worker's TCP endpoint.

Startup error checks use a disposable directory and leave the worker running.
See [removed settings](../../tests/pgtest/cases/settings/t/removed.test) for
both forms. Use [ALTER SYSTEM](../../tests/pgtest/cases/settings/t/alter_system.test)
as an example of verifying settings across sessions and restarts.

See [concurrent writes](../../tests/pgtest/cases/concurrency/t/row_lock.test)
and [crash recovery](../../tests/pgtest/cases/recovery/t/open_transaction.test).
Keep protocol assertions, timing checks and concurrent client retries in
[the native server suite](../../tests/recovery/native_server.py).
Check missing files and WAL recycling through the
[engine lifecycle suite](../../rust/engine/tests/lifecycle.rs).
Use [checkpoint recovery](../../rust/transaction/tests/checkpoint_recovery.rs)
to verify how historical images are imported against a durable WAL position.

## Origins

The scheduler, interpreter and comparison logic come from
`seekdb_test/tools/sqltest` at `327ed00f1d`, adapted for PostgreSQL and
SeekDB's local instance lifecycle.
