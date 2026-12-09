# Rust SQL module layout

The native SQL entry lives in [the `sql-engine` crate](../../../rust/sql/sql-engine). A caller supplies authorized catalog access and a transaction adapter. The SQL entry manages parsing, binding, planning, and statement execution. Workers keep ownership of their sessions while a statement runs.

The directories immediately under `rust/` group related crates. Each Rust product crate lives one level below its group, and its directory name matches its Cargo package name. For example, `rust/sql` groups the SQL crates and `rust/sql/sql-engine` contains the SQL entry crate.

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
- `sql-engine` composes parsing, binding, planning, and execution. It translates stage errors into statement errors before they reach the caller.

Each crate manifest declares its direct dependencies. The [workspace manifest](../../../Cargo.toml) defines local dependency paths under `[workspace.dependencies]`. Look there to find a package's source directory by name. Build and test with the same direct dependencies in Cargo and Bazel.

## Service dependencies

The standalone `server` crate accepts MySQL connections and owns the session for each connection. It uses `mysql-wire` to encode and decode packets and authenticate clients.

The server session supplies catalog, transaction, and storage access to `sql-engine`. The Rust engine runtime owns the catalog and storage for the instance. See the [SQL pipeline history](rust-sql-pipeline.md) for the earlier C++ integration.

## Where to make a change

- Add grammar and syntax details in `parser`. Return written facts through the existing AST accessors.
- Resolve business rules in the binding code or the command that owns them. Put declaration validation shared with PL in `sql-types`.
- Select a read or write strategy in the optimizer under `planner`. Compile that strategy into a plan in the code generator.
- Change row processing in `executor` and scalar evaluation in `scalar`. Keep filtering and projection incremental.
- Change the standalone MySQL connection in `server` and shared protocol encoding in `mysql-wire`.
- Keep the connection settings and transaction handle in the server session.

Introduce a crate dependency when the caller needs the dependency's public interface. Use `pub(crate)` for implementation shared inside a crate. Import plan types from their defining crate. Place a test that exercises several stages at the entry that composes them.

## Split parallel changes at a crate interface

Keep independent work in separate worktrees. Assign parser changes to syntax, binder changes to resolved expressions, planner changes to access paths, and executor changes to row processing. Give each change the smallest test that exercises its public interface.

When an interface changes, update its consumers together before starting work that depends on the new interface. Coordinate manifest changes and refresh the shared lockfiles after integration. Keep protocol replay and other cross-stage tests at the entry that runs the complete path.

## Verify a change

Use Cargo to build the smallest crate that owns the changed interface. Use the standalone Bazel build to check production integration.

```sh
cargo metadata --offline --locked --no-deps --format-version 1
cargo test --offline --locked -p binding -p planner -p executor -p sql-engine --lib
./build.py build seekdb
```

For an entry or transport refactor, compare the MySQL response before and after the change. Include statements with errors, prepared reads, transactions, streamed results, and disconnect cancellation when the change reaches those paths. Keep the measured protocol cases with the build revision.
