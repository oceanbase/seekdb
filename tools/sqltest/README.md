# PostgreSQL regression tests

Put `psql` on your path before running cases. On Linux x86-64, run the
bundled binary from the repository root.

```sh
tools/sqltest/bin/linux-amd64/sqltest --list-cases
tools/sqltest/bin/linux-amd64/sqltest basic.select_one
```

To build from source, use Go 1.24 or later.

```sh
mkdir -p build
go -C tools/sqltest build -o "$PWD/build/sqltest" .
```

By default the runner connects to `127.0.0.1:5432` as `root` in database
`test` with SSL disabled. Use `--host`, `--port`, `--user`, `--database`
and `--sslmode` to test another PostgreSQL endpoint. For a connection that
requires a password, use a libpq password file.

Pass the standalone Rust binary to start a disposable SeekDB instance per case.

```sh
tools/sqltest/bin/linux-amd64/sqltest --seekdb build/bin/rust/service/server/seekdb basic.select_one
```

Put each case in `cases/<suite>/t/<name>.test` and its expected output in
`cases/<suite>/r/<name>.result`. Write SQL that `psql` can execute. The runner
compares unaligned output with tab-separated columns, column headers and
`NULL` for null values. A SQL error fails the case. A result mismatch shows the
first differing line and saves the actual output as `output.reject` in the
case's artifact directory. The runner keeps artifacts on failure, and also
keeps them on success if you pass `--run-dir`.

Pass a qualified case name or a suite ending in `/` to select cases. With
no selectors, the runner discovers every case in this directory.

The runner in `tools/sqltest` is adapted from the case selection, result
diff and instance lifecycle code in `seekdb_test/tools/sqltest` at
`f3d7e8d2c06cd513e121527a3ba3ea87e022e5aa`.

To rebuild the bundled Linux binary, run the following command from the
repository root and update its checksum in `tools/sqltest/THIRD_PARTY_NOTICES`.

```sh
GOOS=linux GOARCH=amd64 CGO_ENABLED=0 go -C tools/sqltest build \
  -trimpath -buildvcs=false -ldflags='-s -w' -o bin/linux-amd64/sqltest .
```
