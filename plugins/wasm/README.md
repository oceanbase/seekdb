# Extension framework and Wasm math example

Run from the repository root with the pinned Rust toolchain, rustup,
Python 3 and psql. Use a fresh data directory for this branch.

```sh
./plugins/wasm/math/demo.sh
./plugins/wasm/math/demo.sh --interactive
```

The demo builds the server and guest separately, deploys a temporary package,
and starts a password-protected test server. It checks discovery, direct UDF
registration, catalog bindings, table queries, restart, dependency protection,
rollback and reinstallation. Interactive mode leaves math installed while
psql is open. On success the temporary data is removed when psql exits.
Failures preserve the data and logs at the printed path.

## Manual deployment

```sh
rustup target add wasm32-wasip2
cargo build --locked -p server --features wasm
cargo build --locked --manifest-path plugins/wasm/Cargo.toml --release \
  --target wasm32-wasip2 --target-dir plugins/wasm/target
export SEEKDB_PLUGIN_DIR="$(mktemp -d)"
mkdir "$SEEKDB_PLUGIN_DIR/math"
cp plugins/wasm/math/math.control plugins/wasm/math/math--1.0.sql "$SEEKDB_PLUGIN_DIR/math/"
cp plugins/wasm/target/wasm32-wasip2/release/math_component.wasm "$SEEKDB_PLUGIN_DIR/math/math.wasm"
```

Start the server with this absolute environment variable set. Only trusted
administrators should be able to modify the package tree. Keep it available
across restarts. An unset or relative path disables package discovery.
New directories are discovered without restarting the server.

```sql
SELECT name, default_version FROM pg_available_extensions();
CREATE EXTENSION math;
SELECT wasm_add(1,2), wasm_sub(4,9), wasm_in_range(7,1,7);
SELECT e.extname, e.extversion, p.oid, p.proname, p.probin, p.prosrc
FROM pg_extension e
JOIN pg_depend d ON d.refclassid = 3079 AND d.refobjid = e.oid
JOIN pg_proc p ON d.classid = 1255 AND d.objid = p.oid
WHERE d.deptype = 'e' AND e.extname = 'math';
DROP EXTENSION math;
```

The files stay on disk after DROP. A standalone binding can use the same
component without extension membership.

```sql
CREATE FUNCTION difference(float8, float8) RETURNS float8
AS '$libdir/math', 'sub' LANGUAGE WASM IMMUTABLE STRICT;
SELECT difference(2,7);
DROP FUNCTION difference(float8, float8);
```

## Review guide

1. The parser recognizes CREATE EXTENSION [IF NOT EXISTS], DROP EXTENSION
   [IF EXISTS] [RESTRICT | CASCADE] and two-string LANGUAGE WASM declarations.
   The server reads `<name>/<name>.control` and `<name>/<name>--<version>.sql`.
   Supported keys are default_version, comment, module_pathname and relocatable.
   Package names use ASCII letters, digits and underscores. Here `$libdir/x`
   resolves to `<plugin root>/x/x.wasm`.
2. The SQL layer scopes the extension OID and MODULE_PATHNAME to the
   installation. The existing DDL savepoint covers the whole script.
   Only unqualified CREATE FUNCTION declarations for SQL or Wasm are accepted.
   Installation and direct Wasm registration require a superuser.
3. The catalog allocates procedure OIDs and records membership in pg_depend.
   The existing deletion planner locks affected procedures and handles external
   dependencies. RESTRICT is the default. CASCADE can delete dependent objects.
4. The SQL binder and code generator lower a Wasm call to a session call by
   procedure OID. The catalog stores the path in probin, the WIT export in
   prosrc and the expected binary digest in the encoded procedure body.
5. The server caches up to 16 compiled Wasmtime components by content.
   A statement lazily creates a private store per called procedure and reuses it
   across rows. A running store owns its executable code even after cache
   eviction. Each new binding verifies the file digest. Changed files fail
   closed. Restore the original file or explicitly redeploy the extension.

## Scope

The optional `wasm` feature supports STRICT scalar functions with float8
arguments and a float8 or boolean result. Each named WIT export is called
once per non-null row. Declare IMMUTABLE only for deterministic, stateless
functions. Unknown imports trap. No WASI capabilities are provided. Limits
include 8 MiB per binary, 16 MiB linear memory and one million fuel units
per call. These are per-instance limits, not a server-wide resource budget.
A trap aborts the statement. SQL script privileges are separate from the
Wasm sandbox.

There is no upgrade script selection, ALTER EXTENSION UPDATE, arbitrary
installation DDL, native library loading, or automatic migration of existing
indexes or stored values. Discovery currently uses the set-returning function
`pg_available_extensions()`. The math guest has its own Cargo workspace and
no server-side function IDs or dependencies on GIS.
