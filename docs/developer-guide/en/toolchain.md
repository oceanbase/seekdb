# Install the toolchain

seekdb uses Bazel, Rust, and a repository-managed compiler and dependency set. Install the host tools below, then run `./build.py init` to prepare all of them: the pinned Bazel, the Rust toolchain, and the locked C/C++ dependencies under `deps/prebuilt`.

## Bazel

`./build.py init` downloads the Bazel version pinned in `.bazelversion`, verifies it against the SHA256 in `bazel/binaries.json`, and stores it in the launcher cache shared by all checkouts: `~/.cache/bazel` on Linux, `~/Library/Caches/bazel` on macOS, or `%LOCALAPPDATA%/bazel` on Windows. The download uses the proxy settings from the environment. Pass `--launcher_cache_dir PATH` after `init` to use another directory, and pass the same value to the build commands that should reuse the binary.

On ephemeral machines that mount a shared cache, set `DEP_CACHE_DIR` to that directory. The launcher binary is then stored under `$DEP_CACHE_DIR/bazel`, build commands keep Bazel's fetched external archives under `$DEP_CACHE_DIR/bazel/repos` (`--repository_cache`, including the extracted `contents/` copy), and the locked dependencies stay in `$DEP_CACHE_DIR/pkg`. A matching binary left in the default cache by an older build is reused instead of downloaded again. If NFS locking misbehaves for the extracted copy, pass `--repo_contents_cache=` to disable it while keeping the archive cache on the shared directory.

Once `init` has finished, `build`, `test`, and the other commands only verify the prepared binary and download nothing. Run `init` again after `.bazelversion` changes.

## Rust

`./build.py init` installs rustup if needed, then prepares the toolchain, components, and targets declared in `rust-toolchain.toml`. The repository pins Rust `1.100.0`. Run `init` before the first build and after changing the toolchain file. Downloads and installation logs are shown in the terminal; `build` reports a missing toolchain and asks you to run `init`.

Native init requires only the host Rust standard library and clippy. The Android, iOS device, and iOS simulator init options install their Rust targets on demand. CI installs the Windows GNU target explicitly before its cross-platform check. Host and cross targets use the same pinned toolchain.

Rustup downloads use [RsProxy](https://rsproxy.cn/) by default. Set `RUSTUP_DIST_SERVER` or `RUSTUP_UPDATE_ROOT` before invoking `build.py` to use another source. `RUSTUP_INIT_URL` can override the rustup installer URL. These defaults apply only to the build process and its children; the script does not edit shell profiles or change the default Rust toolchain.

Existing `CARGO_HOME` and `RUSTUP_HOME` settings are preserved. Without overrides, rustup uses its standard user directories. `build.py` adds the Cargo binary directory to its own `PATH`; to run Cargo directly in another shell, add that directory to your shell's `PATH`.

### Native module tests

Run the XML, compression, SQL network compression, HTTP, and crypto module tests with Bazel:

```bash
python3 build.py test -j32 \
  //rust/xml-parser:xml_parser_test \
  //rust/compression:compression_test \
  //rust/sql-nio:compression_test \
  //rust/http-client:http_client_test \
  //rust/crypto:crypto_test \
  --@rules_rust//rust/settings:extra_rustc_flags=-Cpanic=unwind \
  --test_output=errors
```

The standard Rust test harness requires unwinding. This supported rules_rust setting applies to the test build and its Rust dependencies. Product builds retain `panic=abort` when invoked without the override.

The build script downloads locked Cargo dependencies through the RsProxy sparse registry, overriding the user's crates.io source selection for this step. Downloads reuse the existing Cargo cache (`CARGO_HOME`, or `~/.cargo` by default). On ephemeral machines, point `RUSTUP_HOME` and `CARGO_HOME` at the shared cache directory so the toolchain and the Cargo registry are downloaded once.

## Host detection and supported architectures

On Linux, `build.py init` selects dependencies from `deps.lock.json` by CPU architecture
and glibc version. The x86_64 and aarch64 profiles require glibc 2.17 or later.

On macOS, `build.py init` requires macOS 15 or later on arm64 and selects dependencies from `deps.lock.json`.

Windows 11 x64 uses `python build.py`; `init` selects the Windows dependency manifest.

## Linux host packages

### RHEL-compatible systems

```bash
sudo yum install git wget curl rpm-build rpm2cpio cpio make glibc-devel glibc-headers binutils m4 libtool libaio python3

> Note: do not use the `rpm*` glob; some yum/dnf versions error with `no matches found: rpm*`. Use the explicit `rpm-build` and `rpm2cpio` package names above.
```

### Debian-compatible systems

```bash
sudo apt-get update
sudo apt-get install git wget curl rpm rpm2cpio cpio make build-essential binutils m4 file python3
```

Ubuntu 24.04 and Debian 13 use the time64 libaio package:

```bash
sudo apt-get install libaio1t64
```

### SUSE-compatible systems

```bash
sudo zypper install git wget curl rpm cpio make glibc-devel binutils m4 python3
```

## macOS host packages

```bash
brew install git pkg-config openssl@3 ncurses googletest
brew install zstd lz4 utf8proc thrift re2 brotli
```

See [Homebrew optimization](homebrew.md) if a mirror is required.

The Rust compression module uses the pure Rust `zlib-rs` implementation. Storage compression and SQL network compression share its native Rust interfaces; C++ consumers use CXX adapters to the same module. This compression backend does not compile C sources or require CMake, Make, or Ninja. Default zlib compression uses level 6. Its compressed streams retain the zlib wire format, but compressed bytes and sizes can differ from the C implementation.

The Rust HTTP module wraps the existing target SDK libcurl through the repository's CXX integration. Rust owns client configuration, batch state, errors, and response buffers. A thin C++ adapter uses the SDK headers for libcurl options, callbacks, and resource management. The module has no `curl`, `curl-sys`, `openssl-sys`, vendored OpenSSL, AWS-LC, bindgen, or CMake dependency. The SDK retains ownership of libcurl's TLS backend, CA defaults, and supported content encodings. Existing SDK preparation and jemalloc have their own build requirements.

The Rust crypto module exposes native Rust digest, HMAC, random-byte, cipher, SQL DES, and certificate-metadata interfaces. C++ consumers use CXX adapters to the same Rust implementation. Internal CXX bindings call the existing SDK OpenSSL; OpenSSL types and headers remain private to the SDK adapter. This module adds no OpenSSL crate or OpenSSL source build.

On Windows, the existing SDK libcurl DLL and its zlib DLL dependency remain in the runtime package. Rust storage and SQL compression use `zlib-rs` independently of that SDK dependency.

## Windows host packages

Install Python 3 and Visual Studio 2022 Build Tools with the **Desktop development with C++** workload. The project dependency SDK includes LLVM 18.1.8; no separate LLVM installation is needed.

The bundled jemalloc build also requires a POSIX shell, core utilities (including `chmod`), `awk`, `grep`, `sed`, and GNU Make. A full Git for Windows installation provides the shell and utilities; minimal Git distributions may omit required commands. GNU Make must also be available. MSYS2 can supply these tools with `pacman -S make coreutils gawk grep sed`. Add the required tool directories to the build process's `PATH`, keeping Visual Studio's compiler and linker directories first. These utilities run the build scripts; the library is compiled with clang-cl and the MSVC runtime.

Open **x64 Native Tools Command Prompt for VS 2022** in the repository root, check that the build utilities are available, then initialize the parser tools and dependency SDK:

```bat
where sh
where make
where chmod
where awk
where grep
where sed
where lib
python build.py init
python build.py build seekdb
```

`build.py` selects clang-cl from `deps\prebuilt\native\llvm`. The executable is `build\bin\src\observer\seekdb\seekdb.exe`. The build retains `_ALLOW_COMPILER_AND_STL_VERSION_MISMATCH` to bypass the compiler version check in newer MSVC standard library headers, for both project C++ and Cargo's C++ bridges.

The Windows allocator uses the bundled jemalloc `je_` APIs. Server startup sets decay to 1000/0 ms for new arenas and arena 0 through `je_mallctl`, before logger workers start. Background threads remain disabled because the upstream Windows backend does not support them.

The DLLs required by the executable are emitted in the same directory, including the MSVC runtime. Packaging consumes this build output; it does not search the dependency SDK for server DLLs.

.NET 8 and WiX v4 are optional and are required only for the configurator and MSI packaging path.

## Verify the setup

Return to the repository root and run:

```bash
./build.py init
./build.py version
```

Continue with [Build and run seekdb](build-and-run.md).
