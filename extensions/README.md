# Native scalar extensions

The Linux server loads trusted, administrator-installed Rust `cdylib` packages.

## Quick demo

From the repository root, run the following command with Python 3.8+, Cargo
and the PostgreSQL client (`psql`) installed.

```sh
./extensions/demo.py -i
```

The script builds the server and math library, starts a password-protected
temporary instance on an available port, and runs example queries. Try
`SELECT add(a, b) FROM samples;` at the prompt. Enter `\q` to stop the server
and delete the temporary data. Omit `-i` to exit automatically after the demo.

## Manual installation

Build the example independently from the repository root.

```sh
cargo build --release --locked --manifest-path extensions/Cargo.toml -p math
export SEEKDB_PLUGIN_DIR="$(mktemp -d)"
mkdir "$SEEKDB_PLUGIN_DIR/math"
cp extensions/math/math.control extensions/math/math--1.0.sql \
   extensions/target/release/libmath.so "$SEEKDB_PLUGIN_DIR/math/"
```

Start the server with that environment, then run as a superuser.

```sql
CREATE EXTENSION math;
SELECT add(2, 3), sub(2, 3), in_range(3, 1, 3);
DROP EXTENSION math;
```

To avoid conflicts with existing functions, install into a dedicated schema
and qualify the function names.

```sql
CREATE SCHEMA math;
CREATE EXTENSION math WITH SCHEMA math;
SELECT math.add(2, 3), math.sub(2, 3), math.in_range(3, 1, 3);
DROP EXTENSION math;
DROP SCHEMA math;
```

Use a persistent absolute directory for deployments. Only trusted administrators
may write the package tree or its dependencies. A library runs with the server's
OS privileges, even during initialization. A crash, panic or infinite loop can
bring down or stall the server. Keep dependencies on trusted system paths.
Linux must permit loading sealed memfds through `/proc/self/fd`.

## Declaring a function

The SQL declaration uses PostgreSQL's `LANGUAGE C` syntax and catalog language
(OID 13). The binary must implement this project's versioned plugin ABI.
PostgreSQL `fmgr` libraries cannot be loaded directly.

Once the package files are deployed, a superuser can also register a single
function without installing the extension.

```sql
CREATE FUNCTION sum_pair(float8, float8) RETURNS float8
AS '$libdir/math', 'add' LANGUAGE C IMMUTABLE STRICT;
```

The module name selects a managed package under `SEEKDB_PLUGIN_DIR`. Absolute
library paths are rejected. The second string names an SDK export. If omitted,
the SQL function name selects the export. Extension installation scripts can
use `MODULE_PATHNAME` to reference the control file's module.

## Writing a function

See [math](math/src/lib.rs) and its [installation script](math/math--1.0.sql).
Use `plugin_sdk::export!` to publish a name, arity, output type and kernel.
The SDK emits `plugin_query_v1` and the [C ABI descriptors](abi/src/lib.rs).
V1 supports one to three float8 inputs and a float8 or boolean result.
Declare functions `LANGUAGE C IMMUTABLE STRICT`. Use pure synchronous
kernels that can run concurrently. Never retain borrowed data or start background
work. Write every output on success, encoding booleans as 0 or 1. On error
report the first failing zero-based index in the supplied batch when known.

The executor skips NULL inputs and restores their positions. A single top-level
call with input columns and constants can receive up to 256 rows. Other
expressions use the same entry with one row. Do not depend on batch size.

The server records the module digest and ABI in the catalog. Keep the exact
library with your backup. A changed file fails the next binding. Use a new
package path for new code or drop and reinstall the extension. Dropping a
function does not unload its library. Up to 64 distinct images, including
failed load attempts, are retained per process until restart.
