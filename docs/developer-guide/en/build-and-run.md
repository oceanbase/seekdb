# Get the code, build, and run seekdb

## Prerequisites

Install the supported compiler and dependencies described in [Install the toolchain](toolchain.md). A full source build requires substantial disk space and memory.

## Clone the repository

```bash
git clone https://github.com/oceanbase/seekdb.git
cd seekdb
```

## Build the production binary

Build the standalone Rust server on Linux or macOS with the pinned Rust toolchain.

```bash
./build.py init
./build.py build --release
```

`./build.py build` runs `cargo build --locked -p server --bin seekdb` and
forwards additional Cargo options. It records the Git commit, branch, UTC
build time, build mode and target. Set `SOURCE_DATE_EPOCH` to supply a fixed
Unix timestamp. The build mode follows the workspace profile defaults and
`CARGO_PROFILE_<NAME>_OPT_LEVEL` and `CARGO_PROFILE_<NAME>_DEBUG` overrides.
The target comes from `--target`, then `CARGO_BUILD_TARGET`, then the Rust host.
The default product version comes from the repository's `VERSION` file.
When packaging a release with a custom version, set `PACKAGE_VERSION`
for the build and pass the same value to the packager's `--version` option.

Direct `cargo build --locked --release -p server` also works. The binary uses
the source version and reports `unknown` for build metadata omitted by the
build environment.

Cargo writes the executable to `target/release/seekdb`. Set `CARGO_TARGET_DIR`
or use `--target-dir` to select a different output directory. After populating
the registry cache, add `--offline` for a local build.

Run `target/release/seekdb --version` (or `-V`) for the product version,
source revision, branch, UTC build time, build profile and target.
Use `--help` (or `-h`) to list supported options and their defaults.
Both commands write to standard error and exit without opening an instance.

## Rust build declarations

Declare server dependencies in `rust/server/Cargo.toml` and update
`Cargo.lock` when dependencies change. Building the server runs the
[workspace architecture checks](../../../rust/server/architecture.rs).
Use `cargo check --locked --bin seekdb` to run them without linking the server.
The [settings registry](../../../rust/variables/src/variables.rs) is declared
in Rust. The compiler checks name order, uniqueness and integer defaults.

To collect the artifact list and dependencies for `package/package.py binary`,
pass the resulting file to `--cargo-output`.

```bash
./build.py build --release --message-format=json-render-diagnostics > seekdb.cargo.jsonl
```

## Set build concurrency

```bash
./build.py build --release -j 32
```

Use `cargo clean` to remove build artifacts from the Cargo target directory.

## Maintain legacy C++ build declarations

Choose the file by what you need to change:

| File | Responsibility |
| --- | --- |
| `.bazelrc` | Default Bazel options and named platform configurations. |
| `MODULE.bazel` | Bazel module dependencies and repository/toolchain registration. |
| `bazel/defs.bzl` | Shared C++ and linking rule entry points for `BUILD.bazel` files. |
| `bazel/compile_config.bzl` | Common compiler options and Sanity instrumentation settings. |
| `bazel/build_settings.bzl`, `bazel/BUILD.bazel` | Custom setting types and shared flag declarations. |
| A package's `BUILD.bazel` | Targets, headers, explicit dependencies, and visibility. |

For C++ libraries, load `cc_library`, `unity_cc_library`, or `grouped_unity_cc_library` from `//bazel:defs.bzl`. `cc_library` compiles each source separately. `unity_cc_library` combines an ordered `unity_members` list into one translation unit. `grouped_unity_cc_library` creates one translation unit per named group in `unity_groups`.

- Add a normal source to its owning target's `srcs`. For an existing Unity group, add its repository-relative path to that group's `srcs` in the package's `*_source_inventory.bzl`; preserve the member order. Targets declared with `unity_members` list package-relative paths directly in `BUILD.bazel`.
- To keep a file out of a multi-file Unity group, add it to the standalone source list consumed by its target. These lists contain paths. Keep C and C++ lists separate; the rule call selects the language. A new list must be connected to a target in `BUILD.bazel`.
- Put public headers in `hdrs` or the module's public header list. Put private headers in `srcs` or the module's internal header target; modules that use a header `glob()` pick up matching new files automatically. The Unity helpers call these attributes `public_hdrs` and `private_hdrs`.
- Add dependencies used by public headers to `deps`. Put dependencies used only by implementation files in `implementation_deps`. Set `visibility` to the intended consumers. Dependencies are maintained explicitly; there is no include scanner that generates them.

## Run a local instance

The standalone server uses the PostgreSQL wire protocol. Install a PostgreSQL
client and check that `psql --version` works.

### Start and connect

Start the server in a terminal. Use a new data directory for a fresh instance.

```bash
target/release/seekdb --base-dir ./data
```

Use `--base-dir` to select the instance root on each start. The server creates
the directory if needed and uses it as its working directory. If omitted, the
instance root is the current working directory. The server creates
`etc/seekdb.conf` if missing and writes its PID to `run/instance.lock` after
acquiring the exclusive lock. A normal exit clears the PID. After a crash the
PID can be stale, so leave the lock file in place for the next start.

Timestamps in `log/seekdb.log` use the server process's local time zone
and include six digits of fractional seconds, as in `2026-12-14 21:00:14.735959`.

The server listens on all IPv4 interfaces (`0.0.0.0:5432`) by default.
Use `--ipv6` or set `ipv6 = true` in `etc/seekdb.conf` to listen on IPv6
only (`[::]:5432`). Use `--port=5433` to override the port for one run.
To change it on subsequent starts, set
`port = 5433` in `etc/seekdb.conf` or run `ALTER SYSTEM SET port = 5433;` and
restart the server.

With `SEEKDB_ROOT_PASSWORD` unset or empty, the server drops connections
from non-loopback addresses before authentication. Connect locally as `root`
using `127.0.0.1` for IPv4 or `::1` for IPv6.

```bash
psql 'host=127.0.0.1 port=5432 user=root dbname=test sslmode=disable' -w
```

```sql
SELECT 1;
```

To accept remote connections, set a nonempty `SEEKDB_ROOT_PASSWORD` when
starting the server. All clients, including local ones, must then authenticate.
Use `psql -W` to enter the password.

### Choose a data directory

For a new instance, set `data_dir = "/path/to/data"` in `etc/seekdb.conf` or
start the server with `--data-dir /path/to/data`. On successful startup the
server saves an initial command-line data directory in the configuration file.
The default is `store`. Relative paths resolve from the instance root.
Configuration, logs and the PID stay under the instance root.

The server assigns permanent directory numbers within `data_dir`. Store `1`
holds the metadata KV store and its `meta/` files. Store `2` holds the default
row store. Each has its own `sstables` file and `wal/` directory. Keep both
stores together. Use a fresh instance root and data directory for this layout.
There is no automatic conversion of older `tablet/` and `wal/` directories.

The setting is read-only in SQL. To check the selected path and its source, run

```sql
SELECT current_value, file_value, source, pending_restart
FROM information_schema.instance_settings
WHERE name = 'data_dir';
```

## Stop the local instance

Press Control+C in the server terminal. Restart with the same instance root to reuse the saved data directory.
