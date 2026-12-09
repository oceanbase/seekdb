# Rust SQL module layout

The native SQL entry lives in [the `sql-engine` crate](../../../rust/sql/sql-engine). A caller supplies catalog lookup, privilege checking and a transaction adapter. The SQL entry manages parsing, binding, planning, and statement execution. Workers keep ownership of their sessions while a statement runs.

The directories immediately under `rust/` group related crates. Each Rust product crate lives one level below its group, and its directory name matches its Cargo package name. For example, `rust/sql` groups the SQL crates and `rust/sql/sql-engine` contains the SQL entry crate.

In `rust/sql` and `sql-session`, a module named `foo` starts in `foo.rs`. Its child modules live in `foo/`. Keep the crate entry point in `lib.rs`.

## SQL dependencies

The following dependencies are direct dependencies within the SQL pipeline. Shared crates such as `row-data`, `sql-types`, and `catalog-metadata` are declared separately in each manifest.

- `parser` owns the AST and the source ranges. It has no dependency on another SQL crate.
- `bound-statement` owns the typed query and write descriptions. `BoundQuery` and `BoundWrite` contain resolved identifiers and operands. The model uses resolved facts and source ranges for diagnostics.
- `binding` depends on `parser` and `bound-statement`. It resolves names, types, expressions, and statement-specific syntax.
- `scalar` owns the scalar program, its evaluator, and `EvalContext`. Codegen builds programs. The executor and PL runtime supply the statement clock and time zone when they evaluate a program.
- `physical-plan` depends on `scalar`. It owns physical plan descriptions. A read root connects scans, row operators, blocking operators, and joins through child plans.
- `rewrite` normalizes predicates in bound query blocks. It depends on `bound-statement`.
- `logical-plan` defines relational operators over bound expressions and relation IDs.
- `optimizer` builds the initial logical tree from the rewritten query. Its dependencies are logical types and SQL types.
- `codegen` lowers that tree to a `PhysicalPlan` containing the operator root and output layout. It selects access paths and join implementations, assigns physical slots and identifies shared expressions within projections.
- `executor` depends on `physical-plan` and `scalar`. It creates cursors, buffers, and partition workers on a statement snapshot. Consumers pull typed batches with a result layout. Adjacent row operators borrow storage input and produce owned values when a batch crosses the executor boundary.
- `pl-runtime` depends on `parser` and `scalar`. SQL binding and PL share declaration rules in `sql-types`.
- `sql-engine` composes parsing, binding, planning, and execution. It owns compiled query and write plans and translates errors before they reach the caller.

Each crate manifest declares its direct dependencies. The [workspace manifest](../../../Cargo.toml) defines local dependency paths under `[workspace.dependencies]`. Look there to find a package's source directory by name. Build and test with the same direct dependencies in Cargo and Bazel.

## Service dependencies

`mysql-service` depends on `nio` for listening, stream transport, and readiness. MySQL packet decoding, authentication, worker coordination, and packet encoding belong to `mysql-service`.

`mysql-service` depends on `sql-session` for authenticated connections. Each SQL worker keeps its sessions. The reactor delivers requests and sends responses. The worker applies backpressure to the live statement as it encodes and streams a result.

`sql-session` calls the `sql-engine` entry and supplies catalog, transaction, and storage adapters. The read adapters supply the snapshot capabilities selected in the plan. Ordinary and prepared statements share compilation and execution. The session owns the prepared registry and active transaction. A plan depends on its compile settings, database, effective role set, and catalog publication. Execution supplies the request clock, runtime settings, and live deadline. A Rust caller uses `CompiledQuery::execute` to pull typed batches while the statement lives. MySQL owns result metadata conversion, text and binary encoding, and packet delivery.

C++ schema code uses the binding bridge for stored expressions and generated-column dependencies. Native DDL publishes catalog changes through `table-access` and uses the storage adapter for tablet creation. The `legacy_ddl_declarations` Bazel target allows mixed C++ source files to compile while those files still contain retired DDL code. It generates a header and provides no link library. See the [SQL pipeline history and schema validation TODO](rust-sql-pipeline.md).

## Where to make a change

- Add grammar and syntax details in `parser`. Return written facts through the existing AST accessors.
- Resolve business rules in the binding code or the command that owns them. Put declaration validation shared with PL in `sql-types`.
- Normalize bound predicates in `rewrite`. Construct relational operators in `optimizer`. Select access paths and compile physical operators in `codegen`.
- Change row processing in `executor` and scalar evaluation in `scalar`. Keep filtering and projection incremental.
- Change MySQL framing or formatting in `mysql-service`. Change readiness and byte transport in `nio`.
- Keep session variables, transaction handles, and prepared statement registration in `sql-session`.

Introduce a crate dependency when the caller needs the dependency's public interface. Use `pub(crate)` for implementation shared inside a crate. Import plan types from their defining crate. Place a test that exercises several stages at the entry that composes them.

## Split parallel changes at a crate interface

Keep independent work in separate worktrees. Assign parser changes to syntax, binder changes to resolved expressions, codegen changes to access paths, and executor changes to row processing. Give each change the smallest test that exercises its public interface.

When an interface changes, update its consumers together before starting work that depends on the new interface. Coordinate manifest changes and refresh the shared lockfiles after integration. Keep protocol replay and other cross-stage tests at the entry that runs the complete path.

## Verify a change

Use Cargo to build the smallest crate that owns the changed interface. Use the standalone Bazel build to check production integration.

```sh
cargo metadata --offline --locked --no-deps --format-version 1
cargo test --offline --locked -p binding -p rewrite -p optimizer -p logical-plan -p codegen -p executor -p sql-engine --lib
./build.py build seekdb //bazel:rust_dependency_check
```

For an entry or transport refactor, compare the MySQL response before and after the change. Include statements with errors, prepared reads, transactions, streamed results, and disconnect cancellation when the change reaches those paths. Keep the measured protocol cases with the build revision.
