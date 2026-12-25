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

### Optional compact executable on x86-64 Linux

Keep the original release ELF for debugging. GNU strip creates a separate
native executable with the unwind tables intact. For a smaller file on disk,
[UPX](https://github.com/upx/upx/releases/tag/v5.3.1) can compress that copy.
The server then decompresses at startup. Neither tool is required to build it.

```bash
strip --strip-all -o target/release/seekdb.stripped target/release/seekdb
upx -1 -o target/release/seekdb.compact target/release/seekdb.stripped
upx -t target/release/seekdb.compact
stat -c '%s %n' target/release/seekdb.stripped target/release/seekdb.compact
```

GDB can report incomplete stacks when given the packed file alone. From
`target/release`, use `gdb seekdb -p PID` for a running process or
`gdb seekdb CORE` for a core dump, with the original `seekdb` from the same
build. If only the packed file is available, run
`upx -d -o seekdb.recovered seekdb.compact` to restore the stripped ELF,
including its unwind tables.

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
