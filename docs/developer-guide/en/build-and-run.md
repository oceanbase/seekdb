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
./build.py build seekdb
```

Bazel invokes Cargo with the pinned Rust SDK and publishes the binary at
`build/bin/rust/service/server/seekdb`. Run `./build.py init` to prepare the
toolchain and platform dependencies. Use `--offline` after the Cargo registry
cache has been populated. The launcher streams Cargo's progress and diagnostics
over a local loopback connection while the build runs.

## Rust build declarations

The server's Rust dependencies are declared in `rust/service/server/Cargo.toml`.
Commit the updated `Cargo.lock` when dependencies change. Cargo tracks the
server's source files, build scripts and cached compilation artifacts. The
Bazel target publishes the executable and can also publish Cargo's artifact
messages with `--output_groups=+cargo_messages`.

Edit `rust/runtime/variables/variables.yaml` to define an instance or session variable. Cargo and Bazel run `rust/runtime/variables/build.rs` before compiling the variable registry.

Native targets use the pinned stable Rust SDK. Wasm uses its pinned nightly and the patched standard library prepared by `init --wasm`. Cargo target dependencies select the community dependencies for each platform. Ordinary builds track manifest and lockfile changes without another init.

## Set build concurrency

Set the concurrency limit for a local server build:

```bash
./build.py build -j32 seekdb
```

`-j32`, `-j 32`, and `--jobs=32` are equivalent. The launcher forwards an explicit limit to both Bazel and Cargo for the server. With local execution it also sets Bazel's CPU scheduling budget. An explicit `--local_resources=cpu=N` overrides that budget.

To pass a job option to another tool, use an equals sign, such as `--test_arg=-j32`. Program arguments after `run --` are forwarded unchanged.

## Use remote C++ compilation

Specify your REAPI service address and concurrency:

```bash
./build.py build --remote_executor=grpc://HOST:PORT --jobs=100 //unittest/oblib:test_jemalloc_hook
```

The default strategies in `.bazelrc` prefer remote execution for C++ compilation and use local execution when no remote executor is configured. Set `--remote_executor` without adding `--config=remote`. Rust compilation, generators, and linking run locally. The default local strategy order is `worker,sandboxed,local` on Linux and macOS, and `worker,local` on Windows, where Bazel does not support sandboxing. Explicit execution strategies on the command line override these defaults. If the service requires an SSH tunnel, establish the tunnel separately.

With `--config=remote` or a nonempty `--remote_executor` on the command line, `--jobs` only controls total concurrency. Bazel still detects the local CPU budget automatically unless you set it separately with `--local_resources=cpu=N`.

## Build directories

Bazel uses `build/` as its working directory. Its `build/bin` link exposes `rust/service/server/seekdb`.

Use `./build.py build -o build3 seekdb` to write the server binary to `build3/bin/rust/service/server/seekdb`. Relative paths start at the project root.

Run `./build.py info output_base` to locate the working directory and `./build.py clean --expunge` to remove it. For a custom directory, use `./build.py info -o build3 output_base` or `./build.py clean -o build3 --expunge`. Exclude build directories when searching source files, for example: `find . -path './build' -prune -o -type f -name '*.cpp' -print`.

## Reuse build caches

The launcher shares downloaded Bazel binaries between checkouts. Its cache root is `~/.cache/bazel` on Linux, `~/Library/Caches/bazel` on macOS, or `%LOCALAPPDATA%/bazel` on Windows. On Linux, `XDG_CACHE_HOME` replaces `~/.cache`. Use `--launcher_cache_dir PATH` after the command to override the launcher cache root.

To share build action results between checkouts, enable the disk cache in your user `~/.bazelrc`:

```bazelrc
build --disk_cache=/absolute/path/to/bazel-actions
```

You can override that path for one invocation with `./build.py build --disk_cache=PATH //bazel:rust_dependency_check`. Cargo keeps incremental server artifacts in the build output directory for each checkout. Bazel manages the repository download cache separately. Set `--repository_cache=PATH` to change its location.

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
seekdb_bin="$PWD/build/bin/rust/service/server/seekdb"
mkdir -p ./data
cd ./data
"$seekdb_bin" init --listen-address=127.0.0.1 --pg-port=5432
"$seekdb_bin"
```

Initialization saves the instance settings in `etc/seekdb.conf`. A startup
option such as `--pg-port=5433` overrides the file for that run. Set
`pg_port` in the instance configuration to change the port on subsequent starts.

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

## Stop the local instance

Press Control+C in the server terminal. Restart with the same data directory to use the existing data.
