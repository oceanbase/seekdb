# Standalone Rust server mysqltest cases

Use a sqltest build from the seekdb_test source that supports `--standalone`
and `--ps-protocol`. Set `SEEKDB_ROOT_PASSWORD` to a nonempty test password
and run from the SeekDB repository root.

```sh
sqltest --standalone --ps-protocol --seekdb /path/to/seekdb \
  --run-dir "$(mktemp -d)" --test-root tests/mysqltest --user root --init-files= rust.binary_prepared_statement
```

The prepared case compares the same results in both modes. Run the command
again without `--ps-protocol` to exercise the text path. The packet-level
tests in `tests/recovery/native_server.py` also cover bound parameters and
statement handle reuse.
