# PostgreSQL expression analysis

A predicate must have a boolean result before a query can be simplified.
For example, `SELECT relname FROM pg_class WHERE relname` resolves the
second `relname` to type `name`. Analysis returns SQLSTATE `42804` at
character 36. The same error must occur with an empty table, a zero limit,
a prepared statement or an outer condition that is always false.

## Ownership

| Decision | Implementation | Contract |
| --- | --- | --- |
| Type of an input | `binding/src/overload.rs` | Distinguish a known declaration, a string awaiting a target, NULL, a parameter slot and a row. Preserve a named type even when its execution representation is shared. |
| Conversion eligibility | `sql-function/src/resolve/coercion.rs` | Use the statement's catalog snapshot. Searching for a conversion has no side effects on parameters and never calls the selected function. |
| Selection and application | `binding/src/overload.rs`, `binding/src/set.rs` | Check every input against the winning type. Keep the cast's minimum context, method and the expression's actual context separate. |
| Boolean inputs | `binding/src/boolean.rs` | Accept boolean values and permitted assignment conversions. Resolve unknown inputs at their use site. Report the immediate construct and the source position. |
| Persisted definitions | `query/src/codec/walk.rs` | Check operands, referenced objects, conversion method and context against the current snapshot on store and load. |
| Execution | `codegen/src/lower/expression.rs` | Pass the destination typmod and an explicit-cast flag to support functions that require them. |

Paths in this table are relative to `rust/`. The relevant PostgreSQL
reference routines are `transformWhereClause`, `coerce_to_boolean`,
`find_coercion_pathway`, `select_common_type`, `transformSetOperationTree`,
`func_select_candidate` and `check_variable_parameters`. The pinned source
revision is in [UPSTREAM_VERSION](../../../tests/pg_regress/UPSTREAM_VERSION).

## Rules that affect observable behavior

- Bind the target list before the WHERE clause in PostgreSQL mode.
  Validate all operands of AND and OR in source order. Split valid AND
  expressions for the planner only after this check.
- A string literal in a boolean position uses PostgreSQL boolean input.
  A value explicitly cast to text already has a known type. A text
  collation on an unknown input alone does not imply a text cast.
- NULL is a valid boolean input. WHERE, JOIN, HAVING, FILTER, trigger
  WHEN and searched CASE select true. A CHECK constraint rejects false
  and accepts unknown. Simple CASE resolves comparisons to its selector.
- CASE considers ELSE first. VALUES considers the whole column.
  UNION, EXCEPT and INTERSECT resolve binary results in parse order even
  when the parser stores a flat list. Two untyped NULLs therefore make
  the left side of a three-way UNION text. Compatible array functions
  select a common element and then coerce both arrays and scalars.
- Immutable boolean and integer input is checked for explicit literals
  and common-type inputs even when execution might skip that branch.
  Arbitrary SQL functions are never run to decide if a type is viable.
  Other input functions retain their own validation and execution paths.
- Prepared parameter inference belongs to the statement. The protocol
  reports the inferred parameter OIDs at Describe. Execution continues
  to use the session's existing catalog invalidation and result checks.
- Persisted expression formats are Q9, E2, D2, A2 and F3 for queries,
  row expressions, domain checks, argument defaults and routine bodies.
  Use a newly initialized cluster. There is no migration for older tags.
  Debug builds also traverse query scopes before and after rewrite.
- For tables with row-level AFTER triggers, immediate referencing-side
  checks enter the same per-row ordering as user events. The catalog
  supplies their names. Deferred constraints retain their transaction
  queue. Tables without competing events keep the batch probe path.

## Verification

Run these checks from the repository root after building the release
server. The integration suites start isolated instances. The native
server suite uses the package workflow's `psycopg[binary]==3.2.10`.

```sh
cargo test --offline --locked -p binding -p sql-function -p sql-types -p query -p rewrite -p optimizer -p codegen
cargo test --offline --locked -p sql --lib stored_query
./build.py check-arch --offline
go -C tools/sqltest run . --test-root ../../tests/pgtest -j 8 --seekdb "$PWD/target/release/seekdb"
python tests/recovery/native_server.py target/release/seekdb
```

The pgtest cases use expected results from PostgreSQL 19. Append
`dml.predicate_inputs dml.common_types` to the pgtest command for a
focused run. The first case checks boolean inputs across SQL contexts,
including error messages, SQLSTATE and affected row counts. The second
also verifies type OIDs and type modifiers. The native suite checks
Parse diagnostics and character positions, inferred parameter types,
UPDATE RETURNING, portal lifetime and per-column formats.

Inspect the retry and skip counts as well as the pass count.
The focused restart cases are
`dml.predicate_analysis`, `ddl.trigger_condition_order` and
`recovery.generated_row_index`. For the upstream suite, retain the
original SQL and expected output and distinguish prerequisite failures
from changes to the target cases.
