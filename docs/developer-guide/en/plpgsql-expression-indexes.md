# PL/pgSQL functions in expression indexes

An index on a PL/pgSQL function must compute the same key when it scans
existing rows, processes a write or rebuilds the index. The following example
uses a discarded expression to check the input before returning the key.

```sql
CREATE TABLE ledger (n integer);
INSERT INTO ledger VALUES (2), (3);

CREATE FUNCTION checked_key(n integer) RETURNS integer
IMMUTABLE STRICT LANGUAGE plpgsql AS $$
BEGIN
  PERFORM 10 / coalesce(n, 0);
  RETURN n + 10;
END $$;

CREATE INDEX ledger_ix ON ledger (checked_key(n));
SET enable_seqscan = off;
SET enable_bitmapscan = off;
EXPLAIN (COSTS OFF) SELECT n FROM ledger WHERE checked_key(n) = 12;
SELECT n FROM ledger WHERE checked_key(n) = 12;
RESET enable_seqscan;
RESET enable_bitmapscan;
REINDEX INDEX ledger_ix;
```

The plan uses `ledger_ix` and the query returns `2`. A NULL input skips
the entire `STRICT` body. Inserting zero fails with division by zero even
though the function discards the result of `PERFORM`.

## Supported form

The additional index path supports an `IMMUTABLE` scalar function with one
or more `PERFORM` statements followed by one `RETURN`. Each statement must
be a single expression without a table source. The index key must call the
function directly with table columns as arguments.

The index checks the function's current volatility, including changes made
with `ALTER FUNCTION`. Index maintenance evaluates the bound expressions in
order with the current row's argument values. A failed step aborts the
statement, including earlier rows of a multirow write.

Ordinary calls to an eligible immutable block still use the PL/pgSQL
handler. They resolve its statements with a local `search_path` of
`pg_catalog`, even before an index exists. For example, adding a schema
with its own integer `+` operator to the caller's path cannot change the
meaning of `n + 1` inside the block. The caller keeps its own path. If the
block originally bound to a user-defined operator, it is ineligible.

Integer and boolean expressions can use input arguments, integer and boolean
constants, NULL, immutable built-in operators, simple casts, predicates and
`coalesce`. For text normalization, use a text argument with one or more
explicitly qualified calls to `pg_catalog.lower`, `pg_catalog.upper`,
`pg_catalog.btrim` or `pg_catalog.length`. Each call takes one argument.
Qualification keeps a caller's `search_path` from selecting another function
with the same name.

```sql
CREATE TABLE labels (tag text);
INSERT INTO labels VALUES ('  DeF  ');
CREATE FUNCTION tag_key(s text) RETURNS text
IMMUTABLE STRICT LANGUAGE plpgsql AS $$
BEGIN
  PERFORM pg_catalog.length(s);
  RETURN pg_catalog.lower(pg_catalog.btrim(s));
END $$;
CREATE UNIQUE INDEX tag_ix ON labels (tag_key(tag));
SELECT tag FROM labels WHERE tag_key(tag) = 'def';
```

The query finds the original row. Inserting `'DEF'` now violates the unique
index. Index builds, rebuilds and writes check `EXECUTE` for the key function
and the functions used by its steps. This includes creating a child index
to backfill existing rows during `ATTACH PARTITION`. Privileges are checked
before evaluating the steps, even when a strict call would skip a NULL input.

Use unqualified input names or positional arguments such as `$1`. Parameters
that collide with PL/pgSQL variables or positional aliases, and references
qualified by the function name, are ineligible. This path also excludes local
declarations, exception handlers, calls to other user-defined routines,
queries over tables, default arguments, set results, function-specific
settings and `SECURITY DEFINER`. It does not extend partial index predicates,
generated columns or partition keys. Existing support for functions with
only a scalar return is unchanged.

For the new `PERFORM` followed by `RETURN` form, drop dependent indexes
before replacing the function or changing its volatility, strictness or
security mode. Recreate the indexes after the change. This restriction
is stricter than PostgreSQL and prevents old keys from surviving a change
in calculation. The existing return-only path has neither this safeguard
nor the local operator search path. Avoid shadowing its operators and
rebuild its indexes after changing its result calculation.

See the [SQL regression case](../../../tests/pgtest/cases/ddl/t/standalone_routine_restrictions.test)
for write failures, scan comparisons, index rebuilds and restart coverage.
