# Rust SQL module layout

The standalone server routes text queries and prepared executions through
`Session::query`. The session owns the transaction and calls `sql-engine`
to compile statements. The executor runs physical plans against a statement
snapshot. [Server session](../../../rust/service/server/src/session.rs)

The directories immediately under `rust/` group related crates. Each Rust product crate lives one level below its group, and its directory name matches its Cargo package name. For example, `rust/sql` groups the SQL crates and `rust/sql/sql-engine` contains the SQL entry crate.

A module named `foo` starts in `foo.rs`. Its child modules live in `foo/`. Use `lib.rs` for a library root and `main.rs` for a binary root.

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
- `row-store` opens the main storage engine and uses resolved table descriptors to encode and decode rows, scan primary and secondary keys, and stage row and index mutations in the same statement.
- `pl-runtime` depends on `parser` and `scalar`. SQL binding and PL share declaration rules in `sql-types`.
- `sql-engine` composes parsing, binding, planning, and execution. It owns compiled query and write plans and translates errors before they reach the caller.

Each crate manifest declares its direct dependencies. The [workspace manifest](../../../Cargo.toml) defines local dependency paths under `[workspace.dependencies]`. Look there to find a package's source directory by name. The approved direct dependencies are listed in [the dependency policy](../../../rust/dependencies.txt).

## Service dependencies

- `server/src/main.rs` accepts TCP connections and starts one worker thread per
  admitted connection. The worker runs a single-threaded Tokio runtime for
  `pgwire` and executes SQL on the same thread.
- `server/src/postgres.rs` integrates `pgwire` authentication, query dispatch,
  and prepared statements. The adapter converts PostgreSQL parameters to SQL
  values and encodes rows while the session produces them.
- `server/src/session.rs` owns statement dispatch, session variables, and the
  transaction handle. The session supplies catalog and storage access to
  `sql-engine` and pulls typed batches from `CompiledQuery::execute`.
- `server/src/rows.rs` looks up table definitions in the statement snapshot and adapts `row-store` reads and writes to the executor interfaces.
- `server/src/session/ddl.rs` owns DDL execution and its transaction boundary,
  including the lifecycle lock and online index backfill. It stages SQL
  metadata changes and storage effects in the same transaction.
- `native-catalog` owns database, table, and index definitions, relation
  identity and revision checks, and staging catalog records.
- `storage-engine` opens the storage directory, recovers WAL, and coordinates
  tablet creation, retirement, and write fences. It installs storage effects
  before publishing commits and reclaims retired tablets after the selected
  checkpoint and snapshot floor cover the retirement.
- `server/src/storage_maintenance.rs` schedules maintenance and stops its thread
  on shutdown. Storage policy and progress belong to `storage-engine`.

The old `mysql-service` and `sql-session` paths are documented in the
[SQL pipeline history](rust-sql-pipeline.md). Archived C++ BUILD files
reference incompatible bridge targets.

## MVCC reclamation diagnostics TODO

Add a read-only diagnostic that answers these questions:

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

- Add grammar and syntax details in `parser`. Return written facts through the existing AST accessors.
- Resolve business rules in the binding code or the command that owns them. Put declaration validation shared with PL in `sql-types`.
- Normalize bound predicates in `rewrite`. Construct relational operators in `optimizer`. Select access paths and compile physical operators in `codegen`.
- Change row processing in `executor` and scalar evaluation in `scalar`. Keep filtering and projection incremental.
- Change PostgreSQL authentication, prepared statement handling, and result encoding in the `server/src/postgres.rs` module.
- Keep session state and statement execution in `server/src/session.rs`.

Introduce a crate dependency when the caller needs the dependency's public interface. Use `pub(crate)` for implementation shared inside a crate. Import plan types from their defining crate. Place a test that exercises several stages at the entry that composes them.

## Split parallel changes at a crate interface

Keep independent work in separate worktrees. Assign parser changes to syntax, binder changes to resolved expressions, codegen changes to access paths, and executor changes to row processing. Give each change the smallest test that exercises its public interface.

When an interface changes, update its consumers together before starting work that depends on the new interface. Coordinate manifest changes and refresh the shared lockfiles after integration. Keep protocol replay and other cross-stage tests at the entry that runs the complete path.

## Verify a change

Use Cargo to build the smallest crate that owns the changed interface. Build the standalone server with Cargo to check production integration.

```sh
cargo metadata --offline --locked --no-deps --format-version 1
cargo test --offline --locked -p binding -p rewrite -p optimizer -p logical-plan -p codegen -p executor -p sql-engine --lib
python3 rust/check_dependencies.py
cargo build --locked --release -p server
```

For an entry or transport refactor, run the PostgreSQL client tests in
`tests/recovery/native_server.py` against the standalone binary. The tests
cover authentication, error responses, prepared statements, transactions,
streamed results, disconnects, and recovery.
