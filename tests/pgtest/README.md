# PostgreSQL regression tests

Build the runner from the repository root with Go 1.24 or later. Put `psql`
on your path before running cases.

```sh
go -C tools/pgtest build -o /tmp/pgtest .
/tmp/pgtest --list-cases
/tmp/pgtest basic.select_one
```

By default the runner connects to `127.0.0.1:5432` as `root` in database
`test` with SSL disabled. Use `--host`, `--port`, `--user`, `--database`
and `--sslmode` to test another PostgreSQL endpoint. For a connection that
requires a password, use a libpq password file.

Pass the standalone Rust binary to start a disposable SeekDB instance per case.

```sh
/tmp/pgtest --seekdb build/bin/rust/service/server/seekdb basic.select_one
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

The runner in `tools/pgtest` is adapted from the case selection, result
diff and instance lifecycle code in `seekdb_test/tools/sqltest` at
`f3d7e8d2c06cd513e121527a3ba3ea87e022e5aa`.
