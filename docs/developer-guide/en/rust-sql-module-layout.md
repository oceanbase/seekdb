# Rust SQL module layout

The [PostgreSQL adapter](../../../rust/server/src/postgres.rs) sends text and
prepared statements to `Session::query` in the [SQL session](../../../rust/sql/src/session.rs).
The session owns the transaction, provides a statement snapshot and returns
result batches to the adapter.

The [workspace manifest](../../../Cargo.toml) maps Cargo package names to their
source directories. The optimizer, plan builder and executor each depend
directly on [physical-plan](../../../rust/physical-plan/Cargo.toml) and
[physical-expr](../../../rust/physical-expr/Cargo.toml). The optimizer and
plan builder can construct plans without depending on the executor.
For the earlier layout, see the [SQL pipeline history](rust-sql-pipeline.md).

## How a query becomes a physical plan

1. [parser](../../../rust/parser/src/lib.rs) records syntax and source ranges.
   [binding](../../../rust/binding/src/lib.rs) resolves names, types and operands
   into the [query](../../../rust/query/src/lib.rs) model, including `Query`,
   `BoundWrite` and the logical expression type [query::Expr](../../../rust/query/src/expression.rs).
2. [rewrite](../../../rust/rewrite/src/lib.rs) expands stored definitions and
   virtual columns. The [SQL read path](../../../rust/sql/src/select.rs) prepares
   the bound query and supplies the optimizer with authorized catalog and storage
   access.
3. [optimizer](../../../rust/optimizer/src/lib.rs) builds and rewrites a logical
   plan. Its [PhysicalPlanBuilder](../../../rust/optimizer/src/physical_planner/query.rs)
   chooses scans, join methods and physical operators for each query block.
   [PhysicalExprBuilder](../../../rust/optimizer/src/physical_planner/builder/expression.rs)
   turns `query::Expr` into `physical_expr::PhysicalExpr` by binding column
   references to input slots and resolving function calls. The resulting
   [OptimizedPlan](../../../rust/optimizer/src/plan.rs)
   carries the operator tree, output layout, parameter types, targets and column
   origins.
4. [plan-builder](../../../rust/plan-builder/src/query.rs) exposes `build_query`
   and `build_init`. The first packages the tree and layout as a `PhysicalPlan`
   and returns it with SQL result metadata in `BuiltQuery`. The second builds a
   `PhysicalPlan` for an initialization query.

For writes, [sql/src/write.rs](../../../rust/sql/src/write.rs) passes the result
of `optimize_write` to [build_write](../../../rust/plan-builder/src/write.rs).
The resulting `BuiltWrite` contains parameter types and a write operation with
bound assignments and selection criteria. The [plan-builder API](../../../rust/plan-builder/src/lib.rs)
also provides `build_row_expression`, `build_row_assignment`,
`build_session_expression` and `build_row_projection` for callers that supply
their own input rows.

## Plans and execution state

| Crate | Responsibility |
| --- | --- |
| `physical_plan` | [operator.rs](../../../rust/physical-plan/src/operator.rs) defines `PhysicalPlan` and its root `Operator`. [write.rs](../../../rust/physical-plan/src/write.rs) defines `WriteOperation` and assignments. |
| `physical_expr` | [expression.rs](../../../rust/physical-expr/src/expression.rs) defines `PhysicalExpr` and `PhysicalExprKind`. The [evaluator](../../../rust/physical-expr/src/evaluate.rs) handles constants during planning and row values during execution. |
| `executor` | [operator.rs](../../../rust/executor/src/operator.rs) exposes the runtime entry points, storage interfaces, memory budget and batch types. |

For example, a projection can forward an input slot directly or compute a
value for an output column. The [expression layout](../../../rust/physical-expr/src/expression/layout.rs)
records result destinations and function argument positions. At execution time,
[EvalContext](../../../rust/physical-expr/src/context.rs) supplies statement
state and services. The [expression workspace](../../../rust/physical-expr/src/workspace.rs)
holds reusable argument slots and memoized values for the current row.

For a built-in aggregate, [AggregateCall](../../../rust/physical-plan/src/aggregate.rs)
binds input slots and a prepared function. The executor creates an
[accumulator](../../../rust/executor/src/operator/groups/call.rs) for each
call in each group. It reads the bound inputs and delegates the transition
and final calculation to [sql-function](../../../rust/sql-function/src/builtins/aggregate.rs).

[Query execution](../../../rust/executor/src/operator/query.rs) opens a read
against a `StatementReader`. [OperatorState](../../../rust/executor/src/operator/query/state.rs)
tracks progress such as the scan cursor, the current append branch and the
remaining limit. A caller sets the requested row count on a `RowBatch` and
calls [QueryBatches::read_into](../../../rust/executor/src/operator/query/batch.rs).
A short batch can be followed by more rows. An empty batch signals the end
of the stream.

[WriteState](../../../rust/executor/src/operator/write.rs) evaluates write
operations through a `StatementWriter`. The SQL session controls statement
completion and transaction commit.

## Service and storage boundaries

- [server/src/main.rs](../../../rust/server/src/main.rs) accepts TCP connections
  and starts a worker thread for each admitted connection. The PostgreSQL
  adapter handles authentication, parameters and result encoding.
- [sql/src/rows.rs](../../../rust/sql/src/rows.rs) adapts catalog lookups and
  row storage to the planning and execution interfaces. [row-store](../../../rust/row-store/src/lib.rs)
  handles row encoding, scans and row and index mutations.
- [sql/src/session/ddl.rs](../../../rust/sql/src/session/ddl.rs) dispatches DDL
  commands. The [ddl](../../../rust/ddl/src/lib.rs) crate stages changes inside
  the caller's transaction.
- [catalog](../../../rust/catalog/src/lib.rs) manages database object definitions.
  [engine](../../../rust/engine/src/lib.rs) provides transactions and snapshots.
  The [server instance](../../../rust/server/src/instance.rs) supplies the
  underlying key-value store.

## PL/pgSQL scalar functions in index keys

Index builds and row writes evaluate keys without a live language handler.
For an `IMMUTABLE` scalar PL/pgSQL function, the compiler can bind a sequence
of scalar `PERFORM` statements and a final scalar `RETURN` to argument slots.

```sql
CREATE FUNCTION normalized(x text) RETURNS text IMMUTABLE STRICT
LANGUAGE plpgsql AS $$
BEGIN
  PERFORM length(x);
  RETURN lower(btrim(x));
END $$;
CREATE TABLE contacts(name text);
INSERT INTO contacts VALUES ('  Alex'), ('ALEX');
CREATE INDEX by_name ON contacts (normalized(name));
SELECT name FROM contacts WHERE normalized(name) = 'alex';
```

Both rows match. The standalone evaluator applies `STRICT` before running
the statements. Each `PERFORM` discards its result but still propagates
errors during builds, updates, inserts and rebuilds. Ordinary calls continue
to execute the PL/pgSQL source.

This form requires built-in, non-polymorphic argument and result types,
immutable expressions and no session services. It excludes table reads,
user routine calls, control flow, local variables, exception handlers,
per-function settings and `SECURITY DEFINER`. It does not extend support
to partial index predicates, generated columns, partition keys or checks.
Existing functions stored without the projection can be redefined with
`CREATE OR REPLACE FUNCTION` to bind it.

## MVCC reclamation diagnostics TODO

A read-only diagnostic should answer three questions about reclamation.

- What sets the instance read floor? Show the latest committed SCN, the
  configured history floor, the oldest live snapshot, and the oldest durable
  snapshot holds. Identify every constraint at the effective floor and show the
  holder ID where available.
- Has history compaction reached the target for this tablet? Show the published
  cutoff, the installed history floor, and the last compaction outcome and
  number of row versions removed.
- What happened to the storage space after compaction? Show which superseded
  blocks are still referenced and distinguish reusable space from disk space
  returned to the filesystem.

Use the same cutoff calculations as reclamation. A read-only WAL viewer can
help trace the hold and release records for a snapshot ID. The live floor and
active holds come from the engine's current state.

## Where to make a change

Change syntax in `parser`, name resolution in `binding` and stored definition
expansion in `rewrite`. Put access path selection and join planning in
`optimizer`. Change result metadata and write plan construction in
`plan-builder`. Use `physical-plan` for operator and write plan types,
`physical-expr` for physical expressions and their evaluation, and `executor`
for operator state and row processing.

## Split parallel changes at a crate interface

Keep independent changes in separate worktrees. When a crate interface
changes, update its consumers together and refresh the shared lockfile after
integration. Test cross-stage behavior through the entry point that composes
the stages.

Declare direct dependencies in the consuming crate's manifest. Check the
[workspace boundary guide](../../../rust/README.md) and the
[dependency policy](../../../tools/arch/check_arch.rs) before exposing a
type from another crate.

## Verify a change

Run `./build.py init` to set up the build and analysis tools. From the
repository root, select the packages affected by the change. The following
commands cover the SQL pipeline and check the workspace boundaries.

```sh
cargo metadata --locked --no-deps --format-version 1
cargo test --locked --lib -p parser -p query -p binding -p rewrite -p optimizer \
    -p physical-expr -p physical-plan -p plan-builder -p executor -p sql
./build.py check-arch
```

For an end-to-end check, build the standalone server and run the existing
[SQL regression cases](../../../tools/sqltest/README.md) against it. The
[server integration tests](../../../tests/recovery/native_server.py) also
exercise authentication, prepared statements, transactions and recovery.
These commands use Go 1.25 or later and Cargo's default target directory.

```sh
./build.py build --release
go -C tools/sqltest run . --test-root ../../tests/pgtest \
    --seekdb "$PWD/target/release/seekdb" dml.expression_evaluation dml.empty_join
python3 tests/recovery/native_server.py "$PWD/target/release/seekdb"
```
