# Build and run seekdb

Install the [host dependencies](toolchain.md) and the PostgreSQL client `psql`.

## Build

```bash
git clone --branch seekrust https://github.com/oceanbase/seekdb.git
cd seekdb
./build.py init
./build.py build --release
```

Both `./build.py build` and `./build.py build seekdb` run the
[workspace boundary checks](../../../rust/README.md#verify-the-boundary)
alongside compilation. A failed check stops any running server build and
prints its diagnostics. Run `./build.py check-arch` to check the boundaries
separately.

### Smaller release server on x86-64 GNU/Linux

For a smaller standalone server, use the pinned Rust toolchain and pass the
target explicitly. This keeps target-specific code generation separate from
host build scripts and procedural macros.

```bash
./build.py build --release --target x86_64-unknown-linux-gnu --config .cargo/server-size.toml
cd target/x86_64-unknown-linux-gnu/release
strip --strip-all -o seekdb.stripped seekdb
stat -c '%s %n' seekdb.stripped
```

Keep the matching `seekdb` for source locations when investigating a crash.
The stripped copy retains native unwind tables. LLVM can place repeated
instructions in a shared function, so a stack trace may include an
`OUTLINED_FUNCTION` frame without a unique source line.

This configuration uses direct addressing for the non-PIE server and limits
inlining across the target build, including code compiled at optimization
level 3. These choices can affect throughput. The SQL, catalog and Cranelift
codegen crates each use one code generation unit, which limits parallelism
within those crates. Recheck the LLVM options when upgrading Rust.

Use this configuration only for the server. Its SSTable writer always uses
Zstd level 1. The configuration omits unused higher-level block encoders and
keeps the full decoder. Build the general-purpose compression library and its
tests with the normal configuration.

## Run

Start with a fresh instance directory. Data defaults to `./instance/store`.
To change it, pass `--data-directory PATH` on the first start.
Check `data_directory` in `pg_settings` for the active value and `pg_file_settings` for the file entry.

```bash
target/release/seekdb --base-dir ./instance
```

The server listens on `0.0.0.0:5432`. Without a password, only loopback
connections are allowed. Set `SEEKDB_ROOT_PASSWORD` before startup for remote access.

In another terminal, check that the query returns `1`.

```bash
psql 'postgresql://root@127.0.0.1:5432/test?sslmode=disable' -w -c 'SELECT 1;'
```

Press Ctrl+C to stop the server. Restart with the same `--base-dir`.
