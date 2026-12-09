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

The Cargo build writes `target/release/seekdb`. To build the same server through Bazel, prepare the Bazel dependencies and select the root target.

```bash
./build.py init
./build.py build //:seekdb
```

The Bazel build writes `build/bin/rust/service/server/seekdb`. Put Bazel options after the command. When you change Rust dependencies, commit the updated `Cargo.lock`.

## Rust build declarations

The Cargo workspace manifest, lockfile, and toolchain pin live at the repository root. Each crate has a BUILD.bazel using standard rules_rust rules. Community dependencies, aliases, and editions come from crate_universe through all_crate_deps, aliases, and crate_edition; local dependencies, source inputs, and enabled features are explicit in BUILD files. Local dependency edges must also be declared in Cargo.toml for Cargo users.

Use rust/service/server/BUILD.bazel and Cargo.toml as the entry points for the standalone server. Declare new server dependencies in both build files. The CXX header definitions in rust/modules.bzl belong to the retired C++ callers.

Edit `rust/runtime/variables/variables.yaml` to define an instance or session variable. Cargo and Bazel run `rust/runtime/variables/build.rs` before compiling the variable registry.

Native targets use the pinned stable Rust SDK. Wasm uses its pinned nightly and the patched standard library prepared by `init --wasm`. Cargo target dependencies select the community dependencies for each platform. Ordinary builds track manifest and lockfile changes without another init.

## Set build concurrency

Bazel defaults to the available host CPU count. When you explicitly set local build concurrency, `build.py` sets both the job limit and the local CPU scheduling budget:

```bash
./build.py build -j32 seekdb
```

`-j32`, `-j 32`, and `--jobs=32` are equivalent. Only explicit numeric command-line values are synchronized; omitting the option preserves Bazel's automatic defaults. An explicit `--local_resources=cpu=N` overrides this budget. Memory settings are unaffected.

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

Use `./build.py build -o build3 seekdb` to write the Cargo binary to `build3/release/seekdb`. Use `./build.py build -o build3 //:seekdb` to write the Bazel binary to `build3/bin/rust/service/server/seekdb`. Relative paths start at the project root.

Run `./build.py info output_base` to locate the working directory and `./build.py clean --expunge` to remove it. For a custom directory, use `./build.py info -o build3 output_base` or `./build.py clean -o build3 --expunge`. Exclude build directories when searching source files, for example: `find . -path './build' -prune -o -type f -name '*.cpp' -print`.

## Reuse build caches

The launcher shares downloaded Bazel binaries between checkouts. Its cache root is `~/.cache/bazel` on Linux, `~/Library/Caches/bazel` on macOS, or `%LOCALAPPDATA%/bazel` on Windows. On Linux, `XDG_CACHE_HOME` replaces `~/.cache`. Use `--launcher_cache_dir PATH` after the command to override the launcher cache root.

To share build action results between checkouts, enable the disk cache in your user `~/.bazelrc`:

```bazelrc
build --disk_cache=/absolute/path/to/bazel-actions
```

You can override that path for one invocation with `./build.py build --disk_cache=PATH //:seekdb`. Each checkout can build incrementally using its own output directory. Bazel manages the repository download cache separately. Set `--repository_cache=PATH` to change its location.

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

### Install the MySQL client

Install the client package on your development machine. Check that `mysql --version` works on your path.

- On Ubuntu, install the client with `sudo apt install mysql-client`. See the [Ubuntu package details](https://packages.ubuntu.com/noble/mysql-client).
- On macOS, run `brew install mysql-client@8.4`, then run `export PATH="$(brew --prefix mysql-client@8.4)/bin:$PATH"`. See the [Homebrew formula](https://formulae.brew.sh/formula/mysql-client@8.4).
- On RPM-based Linux, configure the MySQL Yum repository for your distribution. Then install the `mysql-community-client` package. See the [MySQL Yum repository guide](https://dev.mysql.com/doc/refman/8.4/en/linux-installation-yum-repo.html).

### Start and connect

Start the server in a terminal. Use a new data directory for a fresh instance.

```bash
seekdb_bin="$PWD/target/release/seekdb"
mkdir -p ./data
cd ./data
"$seekdb_bin" init --listen-address=127.0.0.1 --mysql-port=2881
SEEKDB_ROOT_PASSWORD='change-this-password' "$seekdb_bin"
```

Initialization saves the instance settings in `etc/seekdb.conf`. To restart, run the server from the same instance directory. A start option such as `--mysql-port=2882` overrides the file for that run only. To save a new port, run `SET GLOBAL mysql_port = 2882`, then restart without a port override.

Connect from another terminal with the password you supplied to the server.

```bash
mysql --protocol=TCP -h127.0.0.1 -P2881 -uroot -p
```

## Stop the local instance

Press Control+C in the server terminal. Restart with the same data directory to use the existing data.
