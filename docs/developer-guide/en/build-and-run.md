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

Press Ctrl+C to stop the server. Restart with the same `--base-dir`.

## PostgreSQL 19 logical backups

Use the PostgreSQL 19 `pg_dump` and `pg_restore` clients for logical backups.
The [round-trip test](../../../tests/pgtest/logical_backup.sh) exercises a
custom archive with data, sequences, types, constraints, views and policies.
The destination needs the roles referenced by the archive. In a fresh
database, `pg_database_owner` owns the `public` schema. Other roles receive
`USAGE` through `PUBLIC` and need a separate `CREATE` grant to create objects.

- For `pg_restore --create`, use UTF-8 and the builtin `C` locale. For other
  providers or locales, check the application's collation requirements
  before restoring into a pre-created database.
- Use the default tablespace and the `heap` access method name. Custom
  tablespaces and other access methods are unsupported.
- Omit PostgreSQL optimizer statistics from the restore and run `ANALYZE`
  on the destination. The page, visibility and freeze fields in `pg_class`
  (`relpages`, `relallvisible`, `relallfrozen`, `relfrozenxid`, `relminmxid`)
  are zero placeholders. They cannot measure storage use or vacuum progress.
- The server supports `xmloption = content` and `synchronize_seqscans = off`.
  It rejects document mode and synchronized scans.
