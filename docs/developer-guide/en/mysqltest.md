# Run legacy MySQL regression tests

The cases in `tests/mysqltest` use the historical MySQL test runner and
server. For the current Rust server, follow the
[PostgreSQL regression test guide](../../../tools/sqltest/README.md).

Set `mysql_sqltest` and `mysql_seekdb` to the paths of the MySQL runner and
server binaries from the corresponding historical build.

## Select and run cases

Run these commands from the seekdb repository root. List discovered cases with `--list-cases`.

```bash
"$mysql_sqltest" --test-root tests/mysqltest --list-cases
```

Run one case by its qualified name.

```bash
"$mysql_sqltest" --seekdb "$mysql_seekdb" \
  --test-root tests/mysqltest --run-dir "$(mktemp -d "$PWD/build/sqltest.XXXXXX")" \
  expr.expr_ceil
```

Use a selector such as `expr/` to run a suite. Omit the selector to run all enabled cases. Add `-j 10` for 10 workers. Cases under `tests/mysqltest/disabled/` are outside automatic discovery. To reproduce one, temporarily move the test and its expected result into the corresponding directories under `cases/`, run it by name, and move the pair back.

## Update expected results

Put a suite's tests under `cases/<suite>/t/` and expected results under `cases/<suite>/r/`. Put cases outside a suite under `cases/t/` and `cases/r/`.

For a new case, create an empty `.result` with the same basename as the `.test` file. Run the case. When the actual output differs, `sqltest` writes the full output to a `.reject` file under `tests/mysqltest/rejects/`. Review it, copy it over the expected `.result`, and rerun the case to confirm the result.
