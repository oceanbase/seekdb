# Rust workspace

The [workspace manifest](../Cargo.toml) lists the active packages. Each lives
in `rust/<package>/` and owns its public API through `src/lib.rs` or the
server entry in `src/main.rs`. Start an implementation detail as a private
module. Export the types and operations callers need at the crate root.
Use a separate crate when consumers need an independent dependency boundary.

## Where to make a change

| Area | Packages and boundaries |
| --- | --- |
| Service | `server` owns process lifetime, PostgreSQL connections, authentication and wire encoding. `variables` declares settings and manages their live and persisted values. |
| [Logging](logger/src/lib.rs) | Producers use `tracing` events. The server initializes one `logger` worker and controls filtering through the instance settings. |
| [SQL](sql/src/lib.rs) | `sql::Session` owns statement execution, DDL and transaction state. Queries pass through `parser`, `binding`, `rewrite`, `optimizer`, `codegen` and `executor`. Writes go from binding to code generation. `scalar` evaluates expressions and `pl-runtime` runs stored programs. |
| Shared SQL data | `sql-types` defines logical types, `row-data` owns runtime values and rows, and `sql-decimal` provides decimal arithmetic. |
| Catalog | `catalog-metadata` defines descriptions used by binding without opening storage. `native-catalog` owns the encoded definitions, returns typed columns on demand and stages catalog records through `engine`. |
| [Transactions and storage](engine/src/lib.rs) | `engine` coordinates `transaction`, `storage` and `wal`. `kv` provides ordered byte keys and the file backend. The KV contract lives in `engine::kv`. `storage-row` defines physical rows and version identifiers. `checksum` provides CRC32C and CRC64. |
| Local services | `file-io` supplies filesystem operations. `local` uses KV for persistent local records. `path-utils` handles path matching and traversal. |
| Retrieval | `fulltext` owns query syntax, scoring and ranking. `fulltext-analysis` owns tokenization and dictionaries. `vector-kernels` and `spatial-covering` provide specialized operations. |
| Libraries | `compression`, `json`, `math`, `number-parser`, `uuid-generator` and `xml-parser` retain independent dependencies. |

The session and system views share private planning functions in `sql`.
The optimizer defines the logical plan. Code generation chooses access paths
and builds the physical plan defined by the executor. The session supplies
authorized table handles and drives execution.

Workspace membership includes libraries outside the server build. Inspect
the runtime dependencies with `cargo tree --locked -p server -e normal`.
The `legacy/` directory holds inactive packages and C++ adapters for
reference. Cargo excludes it from the workspace.

## Instance settings

The [settings declaration](variables/src/variables.rs) lists the variables
used by the native server. Declare a setting together with the code that
uses it. The `settings!` macro defines the Rust key, SQL name, mode, type
and default in one place. Keep names in ascending lowercase order.

| Mode | Variables |
| --- | --- |
| Dynamic | `syslog_level`, `maintenance_interval_ms`, `maintenance_workers` |
| Restart | `listen_address`, `pg_port`, `max_syslog_file_size`, `max_syslog_file_count` |
| Session default | `autocommit`, `transaction_isolation`, `transaction_read_only`, `ob_query_timeout`, `ob_trx_lock_timeout`, `ob_trx_timeout` |
| Read only | `version`, `version_comment` |

Run `seekdb` directly in the instance directory. The server creates an empty
`etc/seekdb.conf` if missing. Command-line options take precedence over that
file for the current process. Missing entries use built-in defaults.

The server rejects unknown names in SQL, command-line options and
`etc/seekdb.conf`. Remove obsolete entries from the file before startup.

Use `ALTER SYSTEM SET` to update one or more global settings. The server
validates the entire statement before publishing any change. The default
`SCOPE=BOTH` persists the values in `etc/seekdb.conf` and applies dynamic
settings immediately. Startup settings and command-line overrides keep
their current values until a restart without the override.

`SCOPE=MEMORY` changes only the running instance and rejects settings
pinned at startup. `SCOPE=SPFILE` changes only the file. Specify the scope
on each assignment. `RESET` restores the default in the selected scope.

```sql
ALTER SYSTEM SET syslog_level = 'DEBUG' SCOPE=MEMORY;
ALTER SYSTEM SET pg_port = 5433 SCOPE=SPFILE;
SELECT current_value, file_value, source, pending_restart
FROM information_schema.instance_settings WHERE name = 'pg_port';
ALTER SYSTEM RESET syslog_level;
```

`SET GLOBAL` uses the same validation and persistence as `SCOPE=BOTH`.
For variables with session values, new connections inherit the global
default. Existing connections keep their session values.

## Server logging

The server appends to `log/seekdb.log` under the instance directory. The
default level is `INFO`. To trace a module in a running server, use its
Rust module path. The setting persists across restarts.

```sql
ALTER SYSTEM SET syslog_level = 'INFO,engine::tablet=DEBUG,transaction=DEBUG';
ALTER SYSTEM RESET syslog_level;
```

A command-line override stays in effect until restart. File rotation uses
`max_syslog_file_size` (default 256 MiB) and `max_syslog_file_count`
(default 2 including the active file, 0 keeps all archives). Changes to
these two settings take effect at restart.

Use structured fields such as `tablet_id` and `lsn`. Keep SQL text, bound
values and credentials out of events. Logging is best effort. A full queue
drops events at any severity, failed writes are discarded, and an unavailable
log directory at startup leaves logging disabled until restart.

Use `logger::fatal!(?error, "maintenance failed")` only when the entire
process must stop. It emits an `ERROR` event with `fatal=true`, waits for
the logging worker's bounded, best-effort drain and calls `abort()` even
if logging is disabled. System settings determine whether a core dump is
saved. PostgreSQL `FATAL` ends a client session and uses the ordinary
protocol error handler.

## SQL errors

Declare each SQLSTATE once in [`sql_states!`](sql-error/src/lib.rs). It
generates the `SqlState` constants and condition names used in logs. The
compiler checks the code format and rejects duplicates. Build the message,
detail and hint where the failure occurs. Use `with_log_detail` for a
server-only cause that is safe to log.

The [PostgreSQL error handler](server/src/postgres/errors.rs) logs the
final failure after retries. Internal failures, disk exhaustion and unknown
commit outcomes use `ERROR`. Authentication failures, protocol violations,
deadlocks and out-of-memory errors use `WARN`. To see ordinary SQL errors
such as duplicate keys at `DEBUG` until restart, run

```sql
ALTER SYSTEM SET syslog_level = 'INFO,seekdb::postgres=DEBUG' SCOPE=MEMORY;
```

## Verify the boundary

Building or checking `server` runs the [architecture rules](server/architecture.rs)
for the active workspace. To run them from the repository root, use

```sh
cargo check --locked --bin seekdb
```

Register each workspace crate once in [`CRATES`](server/architecture.rs)
using its Rust name with underscores, numeric layer, domain and role.
Domains group related crates without adding directory levels.

RefPact checks direct production and build dependencies. They may point
to the same layer or a lower one. The target's role further limits access.

| Target role | Allowed callers |
| --- | --- |
| `Entry` | Other service entry points |
| `Internal` | Crates in the same domain |
| `Shared` | Any crate, subject to the layer rule |

For example, `sql` can open an `engine` and call `optimizer`. The optimizer
can use `sql-types`, but cannot open an engine. The server uses `sql::Session`
and cannot depend directly on the executor.

Rust visibility controls access to modules and items. Cargo rejects cycles.
Test-only dependencies are exempt from the architecture rules. Checking a
single library such as `cargo check -p transaction` skips the server build
script.
