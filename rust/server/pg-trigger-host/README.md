# PostgreSQL 19 C function host

The Rust server can run approved PostgreSQL V1 trigger and scalar entry points. This
feature is disabled by default. SQL still owns trigger order, roles, the
statement snapshot, the event queue and rollback. For each validation or
call, the server starts one local helper and exchanges a bounded binary
message over a private socket. The helper uses PostgreSQL's module loader,
function manager and heap tuple implementation. It starts no database.

## Installation

Use a trusted PostgreSQL 19 source build on 64-bit Linux with GNU ld. Use
the same build for the host and the extensions. The build needs the
server objects in addition to the installed headers. From the repository
root, set `PG_SRC` to the absolute path of that build tree and
`PG_BIN_DIR` to the corresponding installation's binary directory.

```bash
work=$(mktemp -d)
make -C rust/server/pg-trigger-host PG_SRC="$PG_SRC" OUTPUT="$work/pg-trigger-host"
export SEEKDB_PG_TRIGGER_HOST="$work/pg-trigger-host"
```

For persistent deployments, install the helper and libraries in directories
that only the operator can change. Set `SEEKDB_PG_TRIGGER_FUNCTIONS` to a
colon-separated list of `/absolute/path/to/library.so#entry_point` pairs.
The library spelling and symbol must match exactly. A bare library name or
search path cannot authorize another file. Restart the server to change the
list. Every invocation checks the current list, including calls to functions
restored from the catalog.

Only superusers may create or replace a C function. Treat each installed
entry point as trusted code with the server's operating system permissions.
The process boundary contains crashes and supports cancellation. It provides
no sandbox against a malicious extension. External effects cannot roll back.

## Scalar functions

Set `SEEKDB_PG_SCALAR_FUNCTIONS` independently of the trigger list. Separate
entries with colons. Each entry names an absolute library path, the link
symbol, and the exact SQL calling convention. For example,
`/opt/ext.so#distance#strict(23,23)=20` allows two int4 arguments and an
int8 result. Use `nullable` in place of `strict` only for functions that can
accept SQL NULLs. The server checks this contract at creation and again at
execution. Approving a trigger never authorizes it as a scalar function.

Scalar arguments and results support the trigger field types and
`int4[]` (OID 1007). Integer arrays retain dimensions, lower bounds
and NULL elements when crossing the host boundary. An
`anyelement` declaration uses OID 2283 and is resolved at the call site.
Only approve polymorphic functions that handle the actual input types.
The host supplies the linked backend type routines with a read-only view of
type identity, domain bases, array elements and casts reachable from OID
arguments in the current SQL snapshot. This supports `IsBinaryCoercible`.
Direct cache access by extensions, general catalog access, SPI, composite
values and set results remain unsupported.
Loading a symbol verifies its PostgreSQL ABI metadata. The operator remains
responsible for matching the SQL signature to the extension's implementation.

## Run the PostgreSQL regression

Use the PostgreSQL revision recorded in
[UPSTREAM_VERSION](../../../tests/pg_regress/UPSTREAM_VERSION). Include the
corresponding `pg_regress` and `psql` in `PG_BIN_DIR`. Run the following in
the same shell with a release server built from this repository.

```bash
make -C "$PG_SRC/src/test/regress" all
libdir=$(realpath "$PG_SRC/src/test/regress")
export SEEKDB_PG_TRIGGER_FUNCTIONS="$libdir/regress.so#trigger_return_old"
printf 'test: triggers\n' > "$work/only.schedule"
bash tests/pg_regress/run.sh --pg-bin-dir "$PG_BIN_DIR" \
    --seekdb target/release/seekdb --run-dir "$work/run" \
    --schedule "$work/only.schedule" --use-server-timezone --dlpath "$libdir"
cmp tests/pg_regress/upstream/regress/expected/triggers.out \
    "$work/run/pg_regress_output/results/triggers.out"
```

The runner reports a successful `triggers` case as XPASS while it remains
listed among cases requiring a C extension.

## Exercise modified rows, errors and cancellation

Compile the independent test module and set the following environment
before starting an isolated server.

```bash
export PG_TRIGGER_TEST_LIBRARY="$work/trigger_api.so"
cc -O2 -fPIC -shared -I"$("$PG_BIN_DIR/pg_config" --includedir-server)" \
    tests/pgtest/fixtures/trigger_api.c -o "$PG_TRIGGER_TEST_LIBRARY"
export PG_SCALAR_TEST_LIBRARY=$PG_TRIGGER_TEST_LIBRARY
lib=$PG_TRIGGER_TEST_LIBRARY
export SEEKDB_PG_SCALAR_FUNCTIONS="$lib#checked_identity#strict(2283)=2283:$lib#optional_add#nullable(23,23)=23:$lib#implicit_relabel#strict(26,26)=16"
export SEEKDB_PG_TRIGGER_FUNCTIONS="$lib#edit_row:$lib#check_columns:$lib#interrupt_row"
```

Point `DATABASE_URL` at that server as a superuser. In the client shell use
the same fixture paths. To run against a native PostgreSQL
19 test instance, omit `PG_TRIGGER_TEST_ISOLATED`.

```bash
(cd tools/sqltest && PG_TRIGGER_TEST_ISOLATED=1 go test -count=1 \
    -run '^TestNative(Trigger|Scalar)$' ../../tests/pgtest/protocol_test.go)
```

## Supported contract

- Zero-argument `RETURNS trigger LANGUAGE C` functions may specify a
  library and an optional link symbol. The default symbol is the unqualified
  SQL name. The catalog records both `probin` and `prosrc`.
- The helper provides event, timing, trigger arguments, relation name and
  OID, logical visible columns, updated column numbers, heap tuples and
  slots. INSERT supplies NEW in `tg_trigtuple`. UPDATE supplies OLD and NEW.
  DELETE supplies OLD. Statement triggers receive no row.
- Supported fields are boolean, smallint, integer, bigint, oid, real,
  double precision, text, varchar, character and bytea, including NULLs.
  Each request and response is limited to 64 MiB.
- A NULL tuple pointer skips a BEFORE row. A replacement tuple becomes the
  next trigger's input. A function setting the SQL NULL flag violates the
  trigger protocol. The server propagates PostgreSQL error codes and
  primary messages and reaps the helper on failure or cancellation.
- Extensions must work without SPI, catalog lookups, transition tables,
  persistent backend state, physical system columns or a database connection.
  Standard input and output are reserved for the host protocol.

## Fixed-length base type I/O

For trusted, immutable PostgreSQL V1 functions on pass-by-reference datums,
set both entries in the colon-separated `SEEKDB_PG_SCALAR_FUNCTIONS` list.
For example, a 24-byte type can use
`/absolute/path/lib.so#disk_in#type_input(24)` and
`/absolute/path/lib.so#disk_out#type_output(24)`. Use the actual exported
symbols and the exact internal byte length. Only allow trusted local libraries.
These callbacks are disabled by default. The protocol integration test
`TestNativeTypeIO` uses `PG_TYPE_TEST_LIBRARY` pointing to the PostgreSQL
regression library with its widget input and output functions approved.
