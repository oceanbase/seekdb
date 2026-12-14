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
cargo build --locked --release -p server
```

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
cargo build --locked --release -p server --bin seekdb --message-format=json-render-diagnostics > seekdb.cargo.jsonl
```

## Set build concurrency

```bash
cargo build --locked --release -p server -j 32
```

## Use remote C++ compilation

Specify your REAPI service address and concurrency:

```bash
./build.py build --remote_executor=grpc://HOST:PORT --jobs=100 //unittest/oblib:test_jemalloc_hook
```

The default strategies in `.bazelrc` prefer remote execution for C++ compilation and use local execution when no remote executor is configured. Set `--remote_executor` without adding `--config=remote`. Generators and linking run locally. The default local strategy order is `worker,sandboxed,local` on Linux and macOS, and `worker,local` on Windows, where Bazel does not support sandboxing. Explicit execution strategies on the command line override these defaults. If the service requires an SSH tunnel, establish the tunnel separately.

With `--config=remote` or a nonempty `--remote_executor` on the command line, `--jobs` only controls total concurrency. Bazel still detects the local CPU budget automatically unless you set it separately with `--local_resources=cpu=N`.

## Build directories

Cargo uses `target/` by default. Use `cargo clean` to remove its artifacts.
The remaining C++ Bazel targets use `build/` by default.

Run `./build.py info output_base` to locate the working directory and `./build.py clean --expunge` to remove it. For a custom directory, use `./build.py info -o build3 output_base` or `./build.py clean -o build3 --expunge`. Exclude build directories when searching source files, for example: `find . -path './build' -prune -o -type f -name '*.cpp' -print`.

## Reuse build caches

The launcher shares downloaded Bazel binaries between checkouts. Its cache root is `~/.cache/bazel` on Linux, `~/Library/Caches/bazel` on macOS, or `%LOCALAPPDATA%/bazel` on Windows. On Linux, `XDG_CACHE_HOME` replaces `~/.cache`. Use `--launcher_cache_dir PATH` after the command to override the launcher cache root.

To share build action results between checkouts, enable the disk cache in your user `~/.bazelrc`:

```bazelrc
build --disk_cache=/absolute/path/to/bazel-actions
```

You can override that path for one invocation with `./build.py build --disk_cache=PATH //unittest/oblib:test_jemalloc_hook`. Bazel manages the repository download cache separately. Set `--repository_cache=PATH` to change its location.

To change dependency download settings, use Bazel's `--registry=URL` or `--downloader_config=PATH` after the command.

## Maintain build declarations

Choose the file by what you need to change:

| File | Responsibility |
| --- | --- |
| `build.py` | Launch the pinned Bazel binary and prepare platform dependencies with `init`. |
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

Build the affected target with `./build.py build //package:target`. Existing module-direction and header-layering checks run as part of the build.

## Run a local instance

The standalone server uses the PostgreSQL wire protocol. Install a PostgreSQL
client and check that `psql --version` works.

### Start and connect

Start the server in a terminal. Use a new data directory for a fresh instance.

```bash
seekdb_bin="$PWD/target/release/seekdb"
mkdir -p ./data
cd ./data
"$seekdb_bin"
```

The working directory is the instance root. The server creates
`etc/seekdb.conf` if missing and writes its PID to `run/instance.lock` after
acquiring the exclusive lock. A normal exit clears the PID. After a crash the
PID can be stale, so leave the lock file in place for the next start.

The default listener is `127.0.0.1:5432`. Use `--pg-port=5433`
to override the port for one run. To change it on subsequent starts, set
`pg_port = 5433` in that file or run `ALTER SYSTEM SET pg_port = 5433;` and
restart the server.

Connect from another terminal. On a loopback address, `root` can connect
without a password by default.

```bash
psql 'host=127.0.0.1 port=5432 user=root dbname=test sslmode=disable' -w
```

```sql
SELECT 1;
```

To require a password, set `SEEKDB_ROOT_PASSWORD` when starting the server and
use `psql -W` to enter it. A non-loopback listener requires this setting.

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

Press Control+C in the server terminal. Restart with the same data directory to use the existing data.
