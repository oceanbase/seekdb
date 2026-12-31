# PL/pgSQL functions in expression indexes

An expression index can call a PL/pgSQL function that computes a scalar value from its arguments:

```sql
CREATE FUNCTION checked_key(n int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS $$
BEGIN
  IF n < 0 THEN
    RAISE EXCEPTION 'key % is negative', n;
  END IF;
  RETURN n % 10;
END $$;

CREATE INDEX ledger_key ON ledger (checked_key(n));
EXPLAIN SELECT * FROM ledger WHERE checked_key(n) = 7;
```

## Eligible functions

`CREATE INDEX` analyzes the whole function body, including branches that never run, and accepts the function when all of these conditions hold:

| Part | Requirement |
|---|---|
| Index key | One call of the function. The arguments are immutable expressions that do not call another procedural function. |
| Declaration | `IMMUTABLE`. No `SECURITY DEFINER`, `SET` clause, `OUT` parameter, set result, polymorphic type or trigger result. |
| Types | Arguments, result and variables have built-in scalar types. Arrays, records, domains, enums, cursors and variables declared as `table.column%TYPE` are not supported. |
| Statements | Assignment, `IF`, `CASE`, `LOOP`, `WHILE`, integer `FOR`, `EXIT`, `CONTINUE`, `PERFORM` of an expression, `RAISE`, `ASSERT`, `NULL`, `RETURN` and nested blocks. |
| Expressions | Built-in immutable functions and operators only. No tables, subqueries, aggregates or user-defined functions. A conversion that depends on `DateStyle`, `IntervalStyle` or `TimeZone` is not immutable. A date or time constant must not use `now`, `today`, `tomorrow` or `yesterday`. |

SQL statements, `EXECUTE`, cursors, query loops, `FOREACH`, `EXCEPTION` clauses, `GET DIAGNOSTICS` and transaction control are not supported.

A body of one `RETURN` statement, optionally after `ASSERT` or simple `RAISE NOTICE` statements, is stored as an expression. As with a SQL function, seekdb trusts its declaration and does not apply the rules in this table. Such a function also works inside a larger key or a predicate.

An ineligible function fails with SQLSTATE `0A000`, and the detail names the unsupported form. A function that is not immutable, or that uses an expression that is not immutable, fails with `42P17`.

## Remaining restrictions

These forms still reject functions that need the PL/pgSQL interpreter, with SQLSTATE `0A000`:

- a call inside a larger key, such as `(checked_key(n) + 1)`, or inside a SQL function
- a partial index predicate
- an exclusion constraint, a `CHECK` constraint, a generated column or a partition key

## Execution

Index builds and writes run the function in the session and transaction of the statement. During the call, settings have their default values and `search_path` is `pg_catalog, pg_temp`, so the settings of the writing session do not change the key.

`CREATE INDEX`, `REINDEX`, `VACUUM FULL` and `ANALYZE` call the function as the owner of the table. `INSERT`, `UPDATE`, `DELETE` and `COPY` call it as the current user, who needs the `EXECUTE` privilege. A `DELETE` computes the key of the removed row and needs the privilege too.

An error that the function raises cancels the statement. A failed build leaves no index, except for the invalid index of `CREATE INDEX CONCURRENTLY`.

The interpreter runs at least once for each row and index. Prefer a function that is stored as an expression when performance matters, because it does not start the interpreter.

## Changes to an indexed function

| Command | Effect |
|---|---|
| `CREATE OR REPLACE FUNCTION` | Checks the new definition, then rebuilds the indexes that call the function in the same transaction. This locks their tables against reads and writes. An ineligible definition or a duplicate unique key cancels the command. |
| `ALTER FUNCTION ... STRICT` or `CALLED ON NULL INPUT` | Rebuilds the indexes. |
| `ALTER FUNCTION ... STABLE`, `VOLATILE`, `SECURITY DEFINER` or `SET` | Fails while an index uses the function. |
| `ALTER FUNCTION ... RENAME TO`, `COST`, `OWNER TO` | Does not affect the indexes. |
| `DROP FUNCTION` | Fails with `2BP01`. `CASCADE` also drops the indexes. |

PostgreSQL accepts these replacements and attribute changes without a rebuild, and queries can then return wrong results until `REINDEX`.
