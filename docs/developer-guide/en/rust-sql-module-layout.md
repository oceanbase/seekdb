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
| `physical_expr` | [expression.rs](../../../rust/physical-expr/src/expression.rs) defines `PhysicalExpr` and `PhysicalExprKind`. [ColumnEvaluation](../../../rust/physical-expr/src/column.rs) evaluates one position or a set of positions through the same expression tree. |
| `executor` | [operator.rs](../../../rust/executor/src/operator.rs) exposes the runtime entry points, storage interfaces, memory budget and batch types. |

For example, a projection can forward an input slot directly or compute a
value for an output column. The [expression layout](../../../rust/physical-expr/src/expression/layout.rs)
records result destinations and function argument positions. At execution time,
[EvalContext](../../../rust/physical-expr/src/context.rs) supplies statement
state and services. The [expression workspace](../../../rust/physical-expr/src/workspace.rs)
retains reusable slots. Shared temporary values expire by the end of the batch.
[Column batches](../../../rust/column-batch/src/lib.rs) carry the visible row set
and read-only vectors. A forwarded column can share an Arrow array with the
input. A computed result owns its output buffers until publication. The
worker can reuse them once the last reader releases them. The chunk carries
the physical length, columns and selected positions. Each consumer resolves
its logical position through that selection before accessing a column.

Use validity bits for NULL checks and borrow the byte payload for text and
binary operations. [Function arguments](../../../rust/sql-function/src/call.rs)
decode a full SQL value on demand. For a destination that owns its values,
prepare a [row materializer](../../../rust/column-batch/src/view.rs) on the
source batch and request the needed fields. It can reuse a repeated field
within the requested range, including when the first projected alias is
outside that range. The operator that compacts a selection records its copy
size in the plan metrics.

For a built-in aggregate, [AggregateCall](../../../rust/physical-plan/src/aggregate.rs)
binds input slots and a prepared function. The executor creates an
[accumulator](../../../rust/executor/src/operator/groups/call.rs) for each
call in each group. It reads the bound inputs and delegates the transition
and final calculation to [sql-function](../../../rust/sql-function/src/builtins/aggregate.rs).

[Query execution](../../../rust/executor/src/operator/query.rs) opens a read
against a `StatementReader`. [OperatorState](../../../rust/executor/src/operator/query/state.rs)
tracks progress such as the scan cursor, the current append branch and the
remaining limit. A caller passes a positive row limit and a reusable
`DataChunk` to [QueryBatches::next](../../../rust/executor/src/operator/query/batch.rs).
A short batch can be followed by more rows. A return value of `false`
signals the end of the stream.

[Materialized join inputs](../../../rust/executor/src/operator/query/inner.rs)
retain batches and their logical end positions. An equality index stores keys
and row ordinals. A probe resolves the ordinal through the batch selection
before reading a value. The buffer owner accounts for Arrow storage, and
the join accounts for its directory and index. If a speculative table build
runs out of space, the join can reopen the scan. A scrollable cursor or a
materialized join copies a partial batch when it keeps less than one quarter
of the variable-width payload. Batches without variable-width data use the
same threshold on row counts. This lets a small result release the input
buffers that an Arrow slice would otherwise retain. A join tests its
condition on the two source positions before writing matched fields. A
wide match can forward both sides as single-position views. A bounded sort
compares candidate keys before retaining payloads once its heap is active.

[Ordered distinct](../../../rust/executor/src/operator/groups.rs) keeps the
previous key and narrows the visible row set. Streaming `ROW_NUMBER` and
`LAG` replace their result columns and forward the other vectors. Window
frames that need random access can retain a partition. A
[projection](../../../rust/executor/src/operator/query/project.rs) evaluates
ordered targets in a single-position workspace. It releases temporary
columns before advancing to the next selected position. Independent
fixed-width siblings can finish on the full batch when a variable-width
result splits delivery.

[Delivery order](../../../rust/executor/src/operator/order.rs) depends on
observable effects, fallible operations and the consumer. For example, an
index probe must let a projection advance a sequence for the current match
before a later match can fail. Both join implementations use the same rule.
Streaming distinct preserves this ordering. A scan that evaluates row
policies or virtual columns delivers one row at a time so a loop can exit
before evaluating the next row.
The SQL layer requests rows without inspecting the physical operators.

[SQL cursors and bound portals](../../../rust/sql/src/session/cursor.rs)
retain the snapshot, parameters and [execution state](../../../rust/executor/src/operator/query/portal.rs)
between requests. A forward fetch releases batches after delivery while
preserving the row identity required by `CURRENT OF`. Scrollable cursors
keep rows for repositioning. A locking cursor acquires row locks as it
advances, including locks introduced by a view. After acquiring a lock,
the reader checks the key against the cursor snapshot. If another
transaction committed an update or deletion, the cursor fails with
`40001` even at `READ COMMITTED`. Replaying the query could repeat effects
or previously delivered rows.

A limited PostgreSQL `Execute` can suspend and resume a read. For
`RETURNING` and writable CTEs, the command runs to completion once.
Its result moves into the portal with the saved display names. A live
[SQL result](../../../rust/sql/src/session/batches.rs) lends its visible
fields to the receiver for one callback. A suspended response retains the
display names that were visible for each run of rows. Consecutive batches
that reference a single constant share its charge until the last batch
in that run is discarded. Suspended
portals share [session memory accounting](../../../rust/executor/src/operator/memory.rs).
Delivery releases each row's payload. Completion, closing the portal or
ending the transaction releases the remaining storage.

[WASM functions](../../../rust/wasm-runtime/src/core.rs) receive compact
segments of selected rows in a fixed-size wasm32 memory. When planning a
new instance for variable-width inputs, the host sizes the first segment
within the declared row limit and checks the largest individual row.
Output and fuel limits apply across all segments of a call.

The [math example](../../../extensions/math/src/lib.rs) uses
[`column_abi::export!`](../../../extensions/column-abi/src/lib.rs) once per
module. Write an independent Rust function for each SQL operation, with
`f64` arguments and an `f64` or `bool` result. Use `#[name = "in-range"]` when
the export name differs from the Rust name. The macro generates the
`sql-column-abi` section and batch entry points. The host skips NULL inputs
for these `STRICT` functions and restores their positions in the result.

The module imports memory from the host. Its stack must fit in the first
64 KiB reserved by the manifest.
With the `wasm32-unknown-unknown` target installed, run this from the repository
root to build a loadable module.

```sh
cargo rustc --manifest-path extensions/math/Cargo.toml --locked --release \
  --target wasm32-unknown-unknown --target-dir extensions/target -- \
  -Clink-arg=--import-memory -Clink-arg=-z -Clink-arg=stack-size=16384 \
  -Clink-arg=--initial-memory=131072 -Clink-arg=--max-memory=16777216
```

Place `extensions/target/wasm32-unknown-unknown/release/math.wasm` alongside
`extensions/math/math.control` and `extensions/math/math--1.0.sql` in the
`math` directory under `SEEKDB_PLUGIN_DIR`. Run `CREATE EXTENSION math`
to register the functions. The [integration test](../../../tests/recovery/columnar_wasm.py)
builds the package and checks the SQL results in a temporary instance.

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
