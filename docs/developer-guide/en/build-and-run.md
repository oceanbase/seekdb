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

For an interactive session with completion, connect with pgcli.

```bash
pgcli 'postgresql://root@127.0.0.1:5432/test?sslmode=disable'
```

The server defaults to a fixed `+08:00` offset. By default, pgcli sets the
session to the client's local time zone during login. Run `SHOW TIME ZONE`
to check the effective setting. Named zones such as `Asia/Shanghai` and
`America/New_York` use the IANA rules bundled with the server through Jiff.
Updating the bundled rules requires a new build with updated time zone data.

Press Ctrl+C to stop the server. Restart with the same `--base-dir`.
