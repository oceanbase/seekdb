# Rust SQL module layout

The [PostgreSQL adapter](../../../rust/server/src/postgres.rs) sends text and
prepared statements to `Session::query` in the [SQL session](../../../rust/sql/src/session.rs).
The session owns the transaction, provides a statement snapshot and returns
result batches to the adapter.

The [workspace manifest](../../../Cargo.toml) maps Cargo package names to their
source directories. The optimizer works on logical operators and uses
[physical-expr](../../../rust/physical-expr/Cargo.toml) for temporary constant
evaluation. The plan builder and executor share the executable types in
[physical-plan](../../../rust/physical-plan/Cargo.toml). Only the executor owns
runtime operator state.
For the earlier layout, see the [SQL pipeline history](rust-sql-pipeline.md).

## How a query becomes a physical plan

1. [parser](../../../rust/parser/src/lib.rs) records syntax and source ranges.
   [binding](../../../rust/binding/src/lib.rs) resolves names, types and operands
   into the [query](../../../rust/query/src/lib.rs) model, including `Query`,
   `BoundWrite` and the logical expression type [query::Expr](../../../rust/query/src/expression.rs).
2. The [SQL read path](../../../rust/sql/src/select.rs) checks permissions
   and expands stored definitions and virtual columns.
   [rewrite::normalize](../../../rust/rewrite/src/normalize.rs) canonicalizes
   expressions and conditions recursively, preserving the relation graph.
3. [logical_plan::build](../../../rust/optimizer/src/logical_plan/builder.rs)
   constructs the [LogicalPlan](../../../rust/optimizer/src/logical_plan/mod.rs).
   Its root is a [LogicalOperator](../../../rust/optimizer/src/logical_plan/nodes.rs).
   The plan also tracks authorized tables removed during planning. Each
   binding must be consumed once, even when no scan survives.
4. [optimizer::optimize](../../../rust/optimizer/src/lib.rs) takes ownership
   of this plan and returns the same type. [Logical rules](../../../rust/optimizer/src/logical_optimizer/mod.rs)
   can push a restriction into a derived table before testing whether it
   fixes a DISTINCT key. Removing a join can establish a non-null input for
   COUNT. The planner then reads [statistics](../../../rust/optimizer/src/physical_planner/statistics.rs)
   and compares [paths](../../../rust/optimizer/src/path.rs). For example,
   each candidate join order points to the exact prefix used to cost it.
   The selected order and strategies survive on the tree. Path IDs expire
   when the search finishes.
5. [plan-builder](../../../rust/plan-builder/src/query.rs) consumes the plan.
   [PhysicalPlanBuilder](../../../rust/plan-builder/src/lower/query.rs)
   binds the authorized scans and creates executable operators.
   [PhysicalExprBuilder](../../../rust/plan-builder/src/lower/builder/expression.rs)
   maps columns to slots in the input layout. Both the optimizer and plan
   builder use [expression-builder](../../../rust/expression-builder/src/lib.rs)
   to compile scalar expressions. The optimizer discards temporary programs
   after evaluation. The executable plan keeps the programs used at runtime.
   `build_query` returns a `BuiltQuery` with SQL result metadata. `build_init`
   returns a `PhysicalPlan` without the main statement's rejection gate or
   debug worker. Both calls can fail during binding.

### Scope of the migration

Single-table reads with no nested scopes can proceed directly from
normalization to tree construction. [Block preparation](../../../rust/optimizer/src/logical_optimizer/blocks/mod.rs)
still operates on bound queries when transformations depend on range tables,
outer references, view expansion or CTE definitions. Construction still
includes selected subquery pull-ups. Preserve those scope identities when
moving each remaining transformation onto the tree.

The optimizer chooses join order, bounded join methods, simple base scans,
sampled prepared equality probes and the build side of INTERSECT.
[Lowering](../../../rust/plan-builder/src/lower/mod.rs) still makes some
choices that depend on physical layouts, including specialized scans,
joins and aggregation. [Partitioned writes](../../../rust/sql/src/session/write.rs)
and [CTE membership](../../../rust/sql/src/session/write/commands/membership.rs)
can still adjust a built tree. Keep new cost comparisons in the optimizer
and pass the resulting strategy to the builder.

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
    -p physical-expr -p expression-builder -p physical-plan -p plan-builder -p executor -p sql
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
