# Rust SQL module layout

The [PostgreSQL adapter](../../../rust/server/src/postgres.rs) sends text and
prepared statements to `Session::query` in the [SQL session](../../../rust/sql/src/session.rs).
The session owns the transaction, provides a statement snapshot and returns
result batches to the adapter.

The [workspace manifest](../../../Cargo.toml) maps Cargo package names to their
source directories. The optimizer works on logical operators. It asks the
[ExpressionEvaluator](../../../rust/optimizer/src/evaluation.rs) supplied by SQL
for scalar values during planning. The plan builder and executor share the
executable types in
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
3. [logical_plan::build](../../../rust/optimizer/src/logical_plan/mod.rs)
   consumes the bound query and constructs a `LogicalPlan`. Its initial
   [Scope](../../../rust/optimizer/src/logical_plan/scope.rs) operator owns
   the joins, projections, subqueries and CTE definitions of a query block.
   Each occurrence of a table has its own scan identity, even in a self join.
4. [optimizer::optimize](../../../rust/optimizer/src/lib.rs) rewrites the
   logical plan, selects implementations and attaches the authorized bindings.
   It returns a `LogicalPlan`. Both ordinary reads and retained CTE definitions
   use the same [logical operators](../../../rust/optimizer/src/logical_plan/nodes.rs).
5. [plan-builder](../../../rust/plan-builder/src/query.rs) consumes the plan.
   [PhysicalPlanBuilder](../../../rust/plan-builder/src/lower/query.rs) binds
   the chosen scans, maps columns to input slots and constructs executable
   operators. Its [PhysicalExprBuilder](../../../rust/plan-builder/src/expression/compiler.rs)
   maps logical expressions to executable programs.

### Evaluating constants during optimization

The [SQL layer](../../../rust/sql/src/select.rs) supplies
[ScalarEvaluator](../../../rust/plan-builder/src/expression.rs) through the
statement catalog for queries and directly for writes and function bodies.
The optimizer decides when a logical expression is safe to evaluate. To fold a
constant in a reusable plan, it requires an immutable expression independent
of both input rows and statement parameters.
Only a custom plan may use the current parameter values to specialize a
[VALUES membership test](../../../rust/optimizer/src/logical_optimizer/values_array.rs).

The plan builder compiles each eligible expression with the same routine
resolution as its execution site, evaluates it using
[physical-expr](../../../rust/physical-expr/src/evaluate.rs) and drops the
temporary program. A successful SQL NULL is a scalar value. If compilation
or evaluation fails, the rule leaves the expression in place so execution
can apply the original short-circuit and error semantics.

### Where to add rules and implementation choices

[Scope rules](../../../rust/optimizer/src/logical_optimizer/scopes/mod.rs)
can use outer references, range identities and CTE ownership to prove a
transformation safe. Expansion makes the joins, filters, projections and
subqueries explicit. [Tree rules](../../../rust/optimizer/src/logical_optimizer/mod.rs)
then operate on those nodes. Keep relation removal, predicate movement and
decisions about constant evaluation here so that normalization preserves the
input graph.

[Path search](../../../rust/optimizer/src/physical_planner/search.rs) reads
[statistics](../../../rust/optimizer/src/physical_planner/statistics.rs)
and records alternatives in a temporary [path table](../../../rust/optimizer/src/path.rs).
A path describes one way to produce a logical result. It records costs,
properties and the specific child paths used to compute them. For example,
an ordered index can satisfy a requested ordering, while another scan needs a
sort. Extraction follows the chosen child IDs and writes the corresponding
strategies to the logical tree. The path table and its IDs expire here.

The [binding catalog](../../../rust/plan-builder/src/lower/catalog.rs) supplies
handles, layouts, function metadata and observers. The builder adapts
projections and expression slots to the actual layout. Keep access choices,
join ordering and method settings in the optimizer. Both `build_query` and
`build_init` [validate](../../../rust/plan-builder/src/lower/validate.rs)
required strategies and account for each scan binding once, including
discarded scans. The first returns `BuiltQuery` with result metadata. The
second builds a retained definition without the main statement's gate or
debug worker.

### Writes

[SQL write preparation](../../../rust/sql/src/write.rs) normalizes a
`BoundWrite` and calls `logical_plan::build_write`. A logical `Modify` node
retains assignments and row predicates. The [write planner](../../../rust/optimizer/src/physical_planner/write.rs)
chooses row access before [build_write](../../../rust/plan-builder/src/write.rs)
binds expressions and returns a `BuiltWrite`. Reads feeding a write use
`Purpose::WriteSource`. The optimizer can then extract startup predicates and
plan a partitioned delete. For a materialized CTE and its membership test,
`optimize_membership` plans both inputs before either executable tree is built.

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

Change syntax in `parser`, name resolution in `binding` and expression
normalization in `rewrite`. Put relational rewrites, access path selection
and join planning in `optimizer`. Change expression compilation, result metadata
and write plan construction in `plan-builder`. Use `physical-plan` for operator
and write plan types, `physical-expr` for physical expressions and their
evaluation, and `executor` for operator state and row processing.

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
