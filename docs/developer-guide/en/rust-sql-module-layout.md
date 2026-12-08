# Rust SQL module layout

The native SQL entry lives in [the `sql` crate](../../../rust/sql). A caller supplies authorized catalog access and a transaction adapter. The SQL entry manages parsing, binding, planning, and statement execution. Workers keep ownership of their sessions while a statement runs.

## SQL dependencies

The following dependencies are direct dependencies within the SQL pipeline. Shared crates such as `row-data`, `sql-types`, and `catalog-metadata` are declared separately in each manifest.

- `parser` owns the AST and the source ranges. It has no dependency on another SQL crate.
- `bound-statement` owns the typed query and write descriptions. `BoundQuery` and `BoundWrite` contain resolved identifiers and operands. The model uses resolved facts and source ranges for diagnostics.
- `binding` depends on `parser` and `bound-statement`. It resolves names, types, expressions, and statement-specific syntax.
- `scalar` owns the scalar program and its evaluator. The planner builds programs, and the executor and PL runtime evaluate them.
- `physical-plan` depends on `scalar`. It defines the operations and programs that the executor receives.
- `planner` depends on `bound-statement`, `physical-plan`, and `scalar`. Its optimizer selects an access strategy. Its code generator turns that strategy into a physical plan. `OptimizedQuery` is private to the planner.
- `executor` depends on `physical-plan` and `scalar`. It opens readers against the statement snapshot and produces result batches.
- `pl-runtime` depends on `parser` and `scalar`. SQL binding and PL share declaration rules in `sql-types`.
- `sql` composes parsing, binding, planning, and execution. It translates stage errors into statement errors before they reach the caller.

The [SQL manifests](../../../rust/sql/Cargo.toml) declare these edges. Build and test with the same direct dependencies in Cargo and Bazel.

## Service dependencies

`mysql-service` depends on `nio` for listening, stream transport, and readiness. MySQL packet decoding, authentication, worker coordination, and packet encoding belong to `mysql-service`.

`mysql-service` depends on `sql-session` for authenticated connections. Each SQL worker keeps its sessions. The reactor delivers requests and sends responses. The worker applies backpressure to the live statement as it encodes and streams a result.

`sql-session` calls the `sql` entry and supplies catalog, transaction, and storage adapters. The reader and writer implementations use the executor and physical plan contracts. Result encoding uses the incremental `row-data::RowEncoder` interface. A typed caller can use `SelectPlan::execute` directly.

Some catalog, storage, and legacy schema paths still use `sql-command` through CXX. Trace each caller before moving its rules or removing its bridge. The native MySQL dispatcher has its own SQL entry. See the [SQL pipeline history and schema validation TODO](rust-sql-pipeline.md).

## Where to make a change

- Add grammar and syntax details in `parser`. Return written facts through the existing AST accessors.
- Resolve business rules in the binding code or the command that owns them. Put declaration validation shared with PL in `sql-types`.
- Select a read or write strategy in the optimizer under `planner`. Compile that strategy into a plan in the code generator.
- Change row processing in `executor` and scalar evaluation in `scalar`. Keep filtering and projection incremental.
- Change MySQL framing or formatting in `mysql-service`. Change readiness and byte transport in `nio`.
- Keep session variables, transaction handles, and prepared statement registration in `sql-session`.

Introduce a crate dependency when the caller needs the dependency's public interface. Use `pub(crate)` for implementation shared inside a crate. Import plan types from their defining crate. Place a test that exercises several stages at the entry that composes them.

## Split parallel changes at a crate interface

Keep independent work in separate worktrees. Assign parser changes to syntax, binder changes to resolved expressions, planner changes to access paths, and executor changes to row processing. Give each change the smallest test that exercises its public interface.

When an interface changes, update its consumers together before starting work that depends on the new interface. Coordinate manifest changes and refresh the shared lockfiles after integration. Keep protocol replay and other cross-stage tests at the entry that runs the complete path.

## Verify a change

Use Cargo to build the smallest crate that owns the changed interface. Use the standalone Bazel build to check production integration.

```sh
cargo metadata --offline --locked --no-deps --format-version 1
cargo test --offline --locked -p binding -p planner -p executor -p sql --lib
./build.py build seekdb
```

For an entry or transport refactor, compare the MySQL response before and after the change. Include statements with errors, prepared reads, transactions, streamed results, and disconnect cancellation when the change reaches those paths. Keep the measured protocol cases with the build revision.
