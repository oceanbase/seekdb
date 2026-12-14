# Implement PostgreSQL catalogs and transactional DDL in the Rust server

This roadmap targets new clusters. It describes planned work against
`seekrust` at `8c788dde9`. The compatibility reference is the
[PostgreSQL 19 revision in the test suite](../../../tests/pg_regress/UPSTREAM_VERSION).
Track the supported statements, fields and error codes explicitly. Passing
the release checks covers that subset.

The first end-to-end milestone is **M6**. A client creates a table inside
a transaction, finds its columns through ordinary SQL on `pg_catalog`,
writes and reads a row, then rolls everything back. A second run commits
and survives a restart. Build this path without caches first. Use it to
check later optimizations.

## Start from the current implementation

| Entry point | Behavior to account for |
| --- | --- |
| [Catalog storage](../../../rust/native-catalog/src/lib.rs) and [edits](../../../rust/native-catalog/src/edit.rs) | Database markers (`SDB1`), encoded tables (`STB3` and `STB4`) and an OID counter share metadata tablet 1. |
| [DDL](../../../rust/sql/src/session/ddl.rs) | `begin_ddl` ends an active transaction. Execution takes the tablet lifecycle lock and runs a separate transaction. |
| [Name resolution](../../../rust/sql/src/rows.rs) and [system views](../../../rust/sql/src/system_view.rs) | Qualifiers can select databases. SQL constructs results for `pg_class` and `pg_namespace`. |
| [Row access](../../../rust/sql/src/row_store.rs) | SQL knows the native catalog's table and index definitions. Existing integer key paths cannot enforce all catalog keys. |
| [Tablet lifecycle](../../../rust/engine/src/tablet_lifecycle.rs) and [layout](../../../rust/engine/src/layout.rs) | The create path derives IDs from transaction identity. Physical layouts use the metadata tablet. A transaction needs to stage several independent creates. |
| [Object locks](../../../rust/transaction/src/txn/object_locks.rs) and [waits](../../../rust/transaction/src/txn/lock_waits.rs) | Reuse transaction ownership, wait queues and cleanup. Check read-only owners and deadlocks across object and row waits before allowing parallel DDL. |

At M0 compare `origin/feature/native-heap-row-keys` (reviewed at
`322db56bf`) with the integration head. Inspect `573986f70` for savepoints,
`1739f04e2` for uncommitted rows, `3e11e2d9e` for partitions and `4286cfce5`
for DDL persistence. Reuse work that passes the checks below. Record the
replacement commit if it already landed. Avoid shipping two DDL paths or
assuming that branch's row layout is the target.

## Assign ownership

| Target | Owns | Boundary |
| --- | --- | --- |
| `catalog-types` from `catalog-metadata` | Typed OIDs, column and relation descriptors, lookup contracts used by binding | No engine, session or catalog I/O. |
| `table-access` from the SQL row store | Row encoding, keys, scans, index probes and atomic row plus index changes | Takes resolved storage descriptors and a transaction. Never calls catalog lookup, binding or SQL. |
| `catalog` from `native-catalog` | System table definitions, bootstrap, typed reads and writes, dependency records, descriptors and caches | Calls `table-access` directly. Owns database scope and maps relation identity to storage. |
| `ddl` alongside `executor` | Validates bound commands under locks, plans dependent changes, stages catalog and tablet operations | Accepts the caller's transaction. Does not parse SQL or commit ordinary DDL. |
| `sql` and `server` | Connection, binding, statement dispatch, transaction boundaries and error reporting | Route DML to execution and DDL to `ddl`. Enforce commands that require a top-level transaction. |
| `transaction` and `engine` | Visibility, locks, ordered commit, recovery, layouts, allocation and tablet lifetime | Know physical IDs and transaction effects. No knowledge of `pg_class` rows or SQL names. |

For example, a `pg_class` row contains `relname`, `relnamespace`,
`relkind` and `relfilenode`. To open `users`, resolve its OID, read that
row, fetch `pg_attribute` rows in `attnum` order and obtain index metadata.
Build one immutable descriptor for execution. Its key encoders and storage
handles are derived state. Persist each fact in its owning system table.
A SQL scan of `pg_class` reads the rows directly and never builds a
descriptor for every table in the result.

## Sequence the work

Split each stage into reviewable changes in the order described below.
The Requires column lists prerequisites for accepting a stage. After M1,
storage, row access, definitions and transaction work can proceed in
parallel. Start the M8 concurrency work on `CREATE TABLE` after M6.
Add the remaining races as the corresponding M7 commands land. Keep the
new path isolated to fresh test clusters until M10.

| Stage | Requires | Deliverable | Exit check |
| --- | --- | --- | --- |
| M0 | None | Behavior inventory and compatibility matrix | Every affected case has an existing expectation, a target and a way to compare them. |
| M1 | M0 | Crate boundaries and shared row access | The current server passes the baseline with the same behavior. |
| M2 | M1 | Scoped IDs and transactional tablet operations | Several creates and a rewrite in one transaction recover without ID collisions. |
| M3 | M1 | Keys, indexes and physical column layouts | Concurrent inserts enforce composite uniqueness, including rollback of the first writer. |
| M4 | M1 | System table declarations and built-in rows | Static descriptors and encoded rows agree for every declared table and index. |
| T1 | M1 | Transaction ownership, visibility and lock primitives | Read-only owners, promotion, savepoint rollback and mixed deadlocks pass. |
| M5 | M2, M3, M4 | Bootstrap and uncached catalog access | Empty startup and restart give identical catalogs and valid physical references. |
| M6 | M5, T1 | Transactional `CREATE TABLE` and SQL reads | The first end-to-end scenario passes, including a crash before and after commit. |
| M7 | M6 | DDL coverage and database lifecycle | The supported DDL matrix passes on the new path with caching disabled. |
| M8 | M6, M7 | Concurrent DDL and DML | Independent commands overlap. Conflicts wait, retry or fail without partial effects. |
| M9 | M7, M8 | Caches, invalidation and prepared plans | Cold, warm and uncached runs agree under concurrent changes and restart. |
| M10 | M9 | Switch startup and remove obsolete paths | One catalog implementation remains and all release checks pass. |

### M0 and M1. Pin behavior and separate the layers

Start with four small PRs. Keep each one independently testable.

1. Record the base SHA, server build, PG reference revision and outcomes for
   the suites below. Inventory callers of catalog lookup, raw metadata writes,
   `lock_tablet_lifecycle` and generated system views. Mark each behavior
   as preserved, deliberately changed or deferred. Add missing baseline tests.
2. Extract descriptors and the read interface. Convert binding and other
   consumers to those types.
3. Move row operations behind resolved descriptors. Keep a temporary
   adapter for the old catalog.
4. Move DDL orchestration out of the session. Preserve the current
   transaction wrapper on the old path until cutover.

Update workspace members, layer declarations, [architecture checks](../../../rust/server/architecture.rs)
and callers in each change. Check that `table-access` cannot reach
`catalog` or `sql` and that `ddl` and `executor` are independent.

### M2. Separate logical identity from tablet identity

Use a database handle to resolve names, lock keys and storage IDs. Bind it
once at login. Only the cluster directory, catalog scope, lock and cache key
construction, and storage resolver need the database ID. Pass a resolved
`TabletId` to the engine.

| Identity | Rule |
| --- | --- |
| `DatabaseId` | Cluster-wide `pg_database.oid`. Reserve scope 0 for shared storage. |
| Relation OID | Logical identity within a scope. Rename, truncate and rewrite preserve it. Drop and recreate assign a fresh OID. |
| `LocalTabletId` | Store the local number in `pg_class.relfilenode` for ordinary stored relations. Replace it on truncate or rewrite. |
| `TabletId` | Pack `(u64::from(database_id) << 32) + u64::from(local_tablet_id)`. Keep the result opaque outside the resolver and storage. |

Reserve local zero. Views and partitioned parents use `relfilenode = 0`
and have no data tablet. Resolve any mapped bootstrap relation by fixed
declaration and kind. Never open tablet zero. Keep global tablet 1 for
engine metadata. Reserve 1 through 16383 for fixed IDs within each scope.
Assign bootstrap table and index IDs explicitly.

Allocate user IDs from 16384 using a durable high-water mark per scope.
Use distinct Rust types even if OIDs and local tablet numbers draw from
one sequence. Reserve ranges durably before use, allow gaps on rollback
or crash and report exhaustion at the allocator without wrapping. Test
the last valid allocation, a partial final range and restart. Avoid a
counter row locked for the duration of every DDL transaction.

Stage create, layout, replacement and retirement against explicit IDs.
Retain old storage while a valid reader or recovery needs it. Check abort,
savepoints, crash replay and eventual reclamation. No extra mapping table
or hidden global tablet ID is needed. Database-local numbers leave room
for a future database copy. The current [fork code](../../../rust/engine/src/tablet/fork.rs)
and [SSTable keys](../../../rust/storage/src/sstable/key.rs) still require
separate work for shared physical data.

### M3. Make system tables ordinary indexed tables

1. Support typed composite keys, name comparison, ordered prefix scans,
   null handling and unique probes that wait for an uncommitted owner and
   recheck after resolution. Update all indexes in the same transaction.
2. Use a declared primary key as the clustered row key for supported key
   types. Allocate a stable hidden row ID when the table lacks a primary
   key. Distinguish SQL columns, PostgreSQL system attributes and internal
   fields. Keep internal fields out of `SELECT *` and `pg_attribute`.
3. Give each stored table and each independently stored index a tablet.
   A secondary index carries the base row locator. A primary index that
   uses the clustered data has its own logical identity and one physical
   owner. Verify index scans, key updates, truncate and drop without
   duplicate writes or double retirement. Reject unsupported key types
   explicitly.
4. Decode old rows across layout changes using stable attribute numbers.
   Test missing values after `ADD COLUMN`, dropped slots and rollback of
   a rewrite. Keep engine layout records separate from SQL metadata.

### M4. Declare the catalog once

Use Rust `macro_rules!` and `const fn` for stable IDs, column order,
types, index definitions, lookup keys and invalidation metadata. Generate
typed row accessors, bootstrap descriptors and seed data from those
definitions. Use PostgreSQL identifiers for catalog fields and idiomatic
Rust names for runtime objects. Validate duplicate IDs, column numbers,
key types, referenced OIDs and descriptor round trips.

| Scope | Initial records and access paths |
| --- | --- |
| Cluster | `pg_database` by OID and unique name, `pg_authid`, `pg_auth_members` and `pg_shdepend` for the supported roles and ownership edges. Protect credential fields from ordinary users. |
| Database | `pg_namespace` by OID and name, `pg_class` by OID and unique `(relname, relnamespace)`, `pg_attribute` by unique `(attrelid, attnum)` and `(attrelid, attname)`. |
| Types and expressions | `pg_type` by OID and unique `(typname, typnamespace)`, `pg_proc` and `pg_operator` by OID and signature. Seed supported built-ins from the same declarations as Rust dispatch. Include the composite type created with each table. |
| Indexes and dependencies | `pg_index` by `indexrelid` and `indrelid`, `pg_constraint`, `pg_attrdef` and `pg_depend` with lookups from owning and referenced objects as appropriate. |
| Partition support | Add `pg_inherits` and `pg_partitioned_table` with parent and child lookups when enabling partition DDL. One tablet per stored leaf. |

Declare every catalog index as a relation. Verify index entries against
table scans, including the indexes on the catalog itself. Limit function,
operator and scalar type registration to built-ins for this release.

### T1. Give each statement a transaction owner

1. Attach a lightweight owner to autocommit reads and reuse the transaction
   owner inside a block. Track locks, snapshot and command boundaries.
   Promote on write without losing locks or the snapshot required by the
   isolation level. Avoid allocating a durable write transaction for a
   plain read.
2. Implement the eight PostgreSQL relation lock modes and their conflict
   matrix. Key relation locks by scope and logical OID. Test queue order,
   upgrades, cancellation, timeout, read-only owners and deadlocks that
   span object and row locks. Retain locks to transaction end. On rollback
   to a savepoint release acquisitions after it and restore earlier modes.
   Keep uncontended reads off a single global write lock. If using local
   lock slots, test the transfer to the shared queue when a conflict arrives.
3. Separate explicit SQL reads of system tables, which use the user's
   MVCC snapshot, from internal lookups, which need current committed
   metadata plus eligible local changes. Advance visibility between
   commands, including internal DDL steps that depend on earlier writes.
   Pin each opened descriptor for its use. Test both paths at Read
   Committed and Repeatable Read.
4. Provide transaction hooks for statement end, subtransaction rollback,
   commit visibility and abort. Make publication order testable before
   lock release and waiter wakeup. Preserve existing recovery handling
   for an uncertain commit outcome.

### M5. Bootstrap without recursively executing SQL

1. Extend [engine startup](../../../rust/engine/src/startup.rs) and
   [server startup](../../../rust/server/src/main.rs). Check the storage
   format before replay. Open engine metadata, replay WAL and inspect the
   durable initialization record. Distinguish empty, initializing, ready, unknown
   and damaged stores. Reject an incompatible or incomplete nonempty
   store unless a recorded initialization step can be safely resumed.
2. Use static descriptors to create shared tables and their indexes,
   then create a real initial `test` database and its local catalogs.
   Seed namespaces, roles, built-ins, self-descriptions, indexes and
   dependencies through `table-access`. Use a scoped bootstrap writer
   with fixed identities. Publish readiness only after all checks pass.
3. Reopen with the ordinary reader. Resolve a database by its shared
   entry before opening local catalogs. Verify that stored definitions
   match bootstrap descriptors and every physical reference has a valid
   layout and owner. Check repeated restarts, crashes at each step,
   missing roots and an unknown format version.
4. Expose a scoped reader and a single catalog writer for insert, update
   and delete. Retain the old and new row keys for later invalidation.
   Deny arbitrary user DML on protected catalogs. Keep bootstrap and
   runtime reads independent of the SQL parser and executor.

### M6. Ship a testable transaction from SQL to storage

Bind each connection to one database. Resolve `schema.table` and the
search path within it. Open `pg_catalog` tables through their declared
descriptors. Route their scans, joins and filters through normal execution.
Remove the synthetic branches for those tables from the new path. Keep
unrelated system views working.

Use the caller's transaction for `CREATE TABLE`. Check namespace existence
and privileges under lock. Allocate identities, stage layouts and tablets,
and insert relation, attribute, type, primary index, constraint and
dependency rows. A statement error unwinds every staged effect and puts
an explicit block into the appropriate failed state.

Run the following on a fresh database. A second session should find no
matching catalog rows before commit.

```sql
BEGIN;
CREATE TABLE public.users (id bigint PRIMARY KEY, v bigint);
INSERT INTO public.users VALUES (1, 42);
SELECT * FROM public.users;
SELECT c.oid, c.relfilenode, a.attnum, a.attname
FROM pg_catalog.pg_class AS c
JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
JOIN pg_catalog.pg_attribute AS a ON a.attrelid = c.oid
WHERE n.nspname = 'public' AND c.relname = 'users'
	AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY a.attnum;
ROLLBACK;
```

Expect `(1, 42)` and two columns in order. Repeat the catalog query after
rollback and expect zero rows. Repeat with `COMMIT`, restart, and compare
the OID, filenode, data and index lookup. Inject failures between each
catalog write and tablet operation. A crash before the durable commit must
leave no visible object. After durable commit recovery must restore the
whole object, even if the client missed the reply.

### M7. Complete the supported DDL matrix

Deliver these changes separately. For each operation test success, failure,
savepoint rollback, full rollback and recovery where applicable.

| Change | Acceptance criterion |
| --- | --- |
| Schema and table creation, rename, drop | Resolve namespaces and ownership, track dependencies, enforce `RESTRICT` and traverse supported `CASCADE` edges once. Rename preserves OID. Reusing a name after drop yields a new OID. |
| Column and default changes | Maintain `attnum`, dropped columns, defaults, constraints, composite types and layout versions. Existing and newly written rows decode correctly. |
| `TRUNCATE` and rewrites | Replace base and affected index storage atomically. Check old snapshots against PG behavior, rollback to original storage and reclaim retired tablets safely. |
| Index and constraint changes | For ordinary `CREATE INDEX`, block conflicting writes during backfill. Publish a complete index or none. Exercise duplicate keys, nulls, failed builds and drops of owned indexes. |
| Database creation and drop | Enforce top-level command restrictions, serialize login against drop, protect active databases, and use a recoverable create/drop state so no client opens a partial database. Test two databases with equal local OIDs and names. |
| Partition metadata, if enabled | Represent a storage-free parent, leaf storage and index relationships. Test routing, attach, detach and parent drop. Otherwise reject unsupported syntax explicitly. |

Replace `USE` and cross-database qualification in the PG path with separate
connections. Keep `test` as an actual database for existing clients. Check
old extensions such as `CREATE DATABASE IF NOT EXISTS` against the M0
matrix and record the chosen compatibility behavior.

### M8. Let independent DDL run concurrently

1. Resolve the name, acquire the required lock, then recheck identity and
   dependencies. Retry lookup after a rename or replacement. Order locks
   consistently for multi-object operations and detect remaining cycles.
   Test `AccessShare` for reads, `RowExclusive` for writes, `Share` for
   ordinary index creation and `AccessExclusive` for drop and truncate.
2. Remove transaction-wide DDL serialization. Keep critical sections for
   physical state transitions and checkpoint coordination short. Use a
   barrier to prove two independent DDL statements reach execution before
   either commits.
3. Race two creators of `public.users`. Let unique catalog indexes arbitrate
   the name without a separate name lock. If the first commits, exactly
   one definition survives. If it aborts, the waiting creator can succeed.
   Compare sequential duplicates,
   concurrent duplicates and `IF NOT EXISTS` separately with PG. Preserve
   the appropriate error and SQLSTATE for each case. Inspect the losing
   transaction for orphaned types, indexes, tablets and dependencies.
4. Exercise long readers against `ALTER`, `DROP` and `TRUNCATE`, writers
   against index creation, and login against database removal. Check both
   wait and cancellation paths. A relation lock must still protect the
   object after its filenode changes.

### M9. Cache reads after the uncached path passes

1. Add SysCache for keyed catalog tuples and negative lookups. Add
   RelCache for reconstructed, immutable relation descriptors. Scope
   both to the database with a separate shared scope. Share committed
   entries across sessions under one memory budget. Keep uncommitted
   entries private. Never answer an older SQL snapshot from a latest-only
   cache.
2. Derive invalidations in the catalog writer from the declared keys
   and both row images. A rename invalidates both name keys and the OID
   entry. An attribute change invalidates the owning relation descriptor.
   Invalidate local entries at command boundaries.
   Discard affected derived state on savepoint rollback and abort. Track
   relation, index, type and namespace dependencies of prepared plans.
3. Coordinate commit visibility and cache generations. A reader that
   can see the commit must not accept an older entry. A miss racing
   with a commit must recheck its generation before inserting a result.
   Complete publication before waking waiters. Rebuild volatile state
   after recovery.
4. Pause a reader between lookup and cache fill. Race it with create,
   rename, drop, recreate and rollback. Verify negative lookups, pinned
   descriptors, plan rebinds, changed result types and eviction. Repeat
   across two databases with identical OIDs. Compare with M6 and M7
   using fresh sessions and with caches bypassed.

### M10. Switch once and remove the old path

Make the new path the sole default for empty clusters. Remove the old
markers, table codecs, synthetic catalog scans, DDL auto-commit wrapper,
temporary adapters and test-only startup selection. Preserve physical
layout metadata and unrelated system views. Update startup diagnostics,
the workspace guide and DDL development instructions.

Before the switch, a failed gate keeps the default unchanged. After the
switch, stop rollout on a failed integrity check. Preserve affected data
directories for diagnosis. Test a reverted build with a fresh directory.
Never open a new store with an old binary or silently reinitialize it.
There is no dual write or in-place upgrade in this plan.

## Verify each milestone

Run from the repository root with the Rust toolchain, Go, Python recovery
dependencies and [PG 19 clients](../../../tests/pg_regress/README.md)
installed. The commands show the current baseline and the final default.
During development point the same suites at a build configured for the
new path and use a fresh data directory per run.

```sh
cargo check --locked --bin seekdb
cargo build --release --locked --bin seekdb
go -C tools/sqltest run . --test-root ../../tests/pgtest \
	--seekdb "$PWD/target/release/seekdb" \
	catalog.databases ddl.column_changes dml.savepoint index.lifecycle \
	index.unique concurrency.row_lock transaction.modes recovery.open_transaction
python3 tests/recovery/native_server.py target/release/seekdb
./tests/pg_regress/run.sh --seekdb target/release/seekdb \
	--run-dir "$(mktemp -d)" --schedule gate --dbname test
```

- **M0 to M5 and T1.** Add internal Rust tests for allocation boundaries,
  key codecs, lock conflicts and catalog round trips. Verify bootstrap,
  restart and failure recovery through the server. Try focused mutations
  such as skipping a uniqueness recheck or advancing an ID incorrectly.
- **M6 to M8.** Add client-visible cases to [pgtest](../../../tests/pgtest/cases/)
  and [recovery tests](../../../tests/recovery/native_server.py). Preserve
  database isolation assertions in `catalog.databases` when replacing
  `USE`. Schedule conflicting operations asynchronously in
  `ddl.column_changes` so the reader can release its lock. Check login,
  prepared statements, unique index races and concurrent clients.
- **M8 and M9.** Compare selected scenarios from `alter-table-1`,
  `ddl-dependency-locking`, `deadlock-simple` and `lock-nowait` in the
  [isolation suite](../../../tests/pg_regress/upstream/isolation/specs/)
  against PG 19. Record unsupported prerequisites separately. Compare
  SQLSTATE, final rows, visibility and permitted blocking orders.
- **M10.** Run all pgtest cases, recovery, PG smoke and the selected
  isolation scenarios. Require no unexplained regressions from M0.
  For behavior-changing PRs, record affected `seekdb_test` scenarios,
  tested SHA, platform, pipeline and results or a justified skip request.
  Keep unavailable runs pending.

## Keep the first release bounded

Defer template databases, database forks, temporary tables, online catalog
upgrades, user-defined scalar types, functions and operators, SQL syntax
for invisible columns, concurrent index builds and multiple tablets per
leaf. Reserve a catalog format version now. Introduce migrations when a
supported upgrade path is required.
