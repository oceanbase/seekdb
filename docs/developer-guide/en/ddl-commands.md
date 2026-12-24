# DDL command ownership

Follow a DDL statement from its syntax to its catalog edits. A top-level
statement, a SQL routine and a PL trigger use the same object handlers.
When changing an option, start with the object in `rust/ddl`. The following
boundaries determine which other components need to change.

| Responsibility | Owner | Example |
| --- | --- | --- |
| Statement lifetime | [SQL session](../../../rust/sql/src/session/ddl.rs) | Establish the effective role, path, savepoint and transaction boundaries. Retry a stale attempt and deliver its notices. |
| Object semantics and ordering | [DDL commands](../../../rust/ddl/src/command/execute.rs) | Decide when to skip an existing target, create a sequence, bind its default, populate rows or register a commit action. |
| Shared name and expression semantics | [Binding](../../../rust/binding/src/declaration.rs) | Resolve types, signatures, collations and operator classes for DDL, PREPARE, CALL and ON CONFLICT. |
| Metadata invariants | [Catalog edits](../../../rust/catalog/src/edit) | Recheck authority and identity under lock, track dependencies, maintain metadata and plan cascading changes. |
| Physical changes | [Storage contract](../../../rust/catalog-storage/src/lib.rs) | Provide transaction views, savepoints, locks and storage revisions. DDL stages row and metadata changes in the same transaction. |

## Follow a statement

1. [SQL classification](../../../rust/sql/src/statement.rs) asks
   [DDL](../../../rust/ddl/src/command.rs) to prepare an opaque `Command<'sql>`.
   It borrows the parse tree and original source. The session can inspect
   [requirements](../../../rust/ddl/src/command/requirements.rs) such as
   database admission, read-only restrictions and temporary namespace use.
   Operation variants and object-specific editing methods stay inside DDL.
2. The session enters the required role and schema scope. It opens a
   savepoint for the attempt. [Nested SQL](../../../rust/sql/src/session/nested.rs)
   checks which commands the caller allows and enters the same `stage_utility`
   path. A nested statement sees its caller's pending changes.
3. The session constructs [Ddl](../../../rust/ddl/src/lib.rs) with the
   effective role and search path. The [runtime](../../../rust/sql/src/session/ddl/runtime.rs)
   lends [host services](../../../rust/ddl/src/host.rs) for query planning,
   expression evaluation, language handlers and effects of the attempt.
   Object handlers decide which services to request and in which order.
4. The handler stages changes and returns an outcome. When binding loses a
   race with a rename or rewrite, the session rolls back the attempt, clears
   its notices and classifies the original syntax again.

ALTER ROLE and ALTER DATABASE SET or RESET change defaults for future
connections. They enter as session commands so that the issuing session can
check the parameter and capture FROM CURRENT before opening its transaction.
[SessionDefaults](../../../rust/ddl/src/database.rs) interprets the target,
including ROLE ALL, and acquires the settings lock. Catalog applies one
[SettingChange](../../../rust/catalog/src/edit/settings.rs) to the stored
entry. A new connection reads the committed settings.

### Settings and snapshots

A `SECURITY DEFINER` call can change the user that expands `"$user"`.
A subsequent `set_config` can change the path again. The
[language host](../../../rust/sql/src/session/ddl/language.rs) borrows the
transaction and the attempt's settings. Obtain a new
[statement environment](../../../rust/sql/src/session/environment.rs) for
each utility, initializing a required temporary namespace before deriving
the path. Use the same environment for the actor, path, `StatementOptions`
and binding settings.

One statement may need several catalog snapshots. Within a
[statement access](../../../rust/sql/src/session/ddl/access.rs), the resolver,
table lookup and evaluator share a snapshot. Request a new access after a
staged edit that affects binding, such as creating a serial sequence or
changing inheritance. Keep the effective statement settings across accesses.

### Work that crosses transactions

* A concurrent expression index can leave an unready definition after the
  first commit. The session carries an opaque
  [IndexBuild](../../../rust/ddl/src/index/storage.rs) to a fresh transaction.
  A failed scan leaves the definition available for REINDEX.
* [Concurrent detach](../../../rust/ddl/src/partition.rs) captures parent
  and child identities in `PendingDetach`. A retry of the second transaction
  uses those same identities. After an interruption, FINALIZE resolves the
  targets and runs the same completion logic.
* [ON COMMIT](../../../rust/ddl/src/temporary.rs) follows the OID returned
  by successful creation, including CTAS. The session keeps registrations
  with deferred work across savepoints. DDL applies the actions before commit
  and the session installs the surviving set only after commit succeeds.
  Namespace cleanup and [unlogged recovery](../../../rust/ddl/src/table/truncate.rs)
  have dedicated entry points for work outside a user command.

## Where to make changes

| Change | Start here | Invariant |
| --- | --- | --- |
| CREATE TABLE and schema elements | [Tables](../../../rust/ddl/src/table.rs), [schema](../../../rust/ddl/src/schema.rs) | Create indexes before binding deferred cross-table foreign keys, including cycles. |
| Columns and inherited defaults | [Declarations](../../../rust/ddl/src/table/columns.rs), [inheritance](../../../rust/ddl/src/table/inheritance.rs), [parents](../../../rust/catalog/src/edit/ordinary.rs) | A local default can resolve a conflict. Report the first remaining conflict in inherited column order. |
| ALTER TABLE and composite types | [Target checks](../../../rust/ddl/src/table/alter_table.rs), [batch](../../../rust/ddl/src/table/batch.rs), [locked tree](../../../rust/catalog/src/edit/alteration.rs) | Bind against a locked parent-first hierarchy. Each descendant refers to its parent by a stable slot. |
| Indexes and partitions | [Indexes](../../../rust/ddl/src/index.rs), [bounds](../../../rust/ddl/src/partition/bound.rs) | Bind exclusions against the final layout. Evaluate bounds against the locked partition map. |
| Sequences and identities | [Sequences](../../../rust/ddl/src/sequence.rs) | Skipping an existing sequence also skips changes to OWNED BY. |
| Views, rules and CTAS | [Creation](../../../rust/ddl/src/view/as_query.rs), [rules](../../../rust/ddl/src/view/rule.rs), [refresh](../../../rust/ddl/src/view.rs) | Creation and population share a savepoint. Run maintenance predicates and stored queries with the owner's restricted settings. |
| Types and routines | [Type commands](../../../rust/ddl/src/types/command.rs), [routine declarations](../../../rust/ddl/src/routine/definition.rs), [triggers](../../../rust/ddl/src/routine/trigger.rs) | DDL checks parameters and result types once. SQL compiles the body and validates language handlers. |
| Roles, grants and extensions | [Roles](../../../rust/ddl/src/privileges/role.rs), [privileges](../../../rust/ddl/src/privileges.rs), [extensions](../../../rust/ddl/src/extension.rs) | Recheck authority in Catalog. SQL reads the package. DDL controls script eligibility, registration and membership. |
| Table maintenance and drops | [Maintenance](../../../rust/ddl/src/table/maintenance.rs), [drops](../../../rust/ddl/src/drop_relation.rs), [index deletion](../../../rust/catalog/src/edit/index_drop.rs) | Check options against the original target count, resolve names in input order and acquire distinct locks in stable order. |

For an ADD COLUMN default, [binding](../../../rust/binding/src/expressions.rs)
resolves and coerces the expression. [DDL](../../../rust/ddl/src/table/defaults.rs)
chooses how to fill existing rows. A stable or immutable expression can
provide one missing value. A volatile expression needs a transform per row.
A later change to the default for future inserts preserves the historical
value. [Type conversion](../../../rust/ddl/src/table/layout/conversion.rs)
keeps source and replacement layouts separate. SQL lends the evaluator for
the duration of the operation.

For CTAS, the [SQL plan](../../../rust/sql/src/session/ddl/create_as.rs)
owns the source snapshot, parameters and EXPLAIN state. DDL decides when
to check for an existing target. A normal SELECT still requires analysis.
EXECUTE and EXPLAIN can skip earlier. CTAS can consume trigger transition
rows. A materialized view must reject such a reference because its query
will be stored. Ordinary views resolve catalog relations.

## Dependency rules and verification

[Architecture checks](../../../tools/arch/check_arch.rs) place DDL and
Binding under SQL. DDL may expose `BindingContext` and scalar values in its
host contract. Binding owns [overload selection](../../../rust/binding/src/overload/resolve.rs)
and keeps the function runtime private. DDL has no dependency on the SQL
session, function runtime, optimizer, code generator or concrete engine.
Catalog is independent of the parser and SQL diagnostics. These rules apply
to crates. Rust visibility protects object handlers inside DDL. SQL tests
that require storage fixtures enable `ddl/test-support` as a dev dependency.

Run `python3 build.py check-arch --offline`, build the server and run the
Binding, DDL, Catalog and SQL library tests. Exercise the relevant pgtest
cases against the server.

* [Definer](../../../tests/pgtest/cases/ddl/t/utility_definer.test),
  [settings](../../../tests/pgtest/cases/ddl/t/utility_settings.test),
  [binding](../../../tests/pgtest/cases/ddl/t/utility_binding.test) and
  [rollback](../../../tests/pgtest/cases/ddl/t/utility_scope.test) cover
  identity, search paths and nested statement scope.
* [Sequence skip](../../../tests/pgtest/cases/ddl/t/sequence_skip.test),
  [CTAS skip](../../../tests/pgtest/cases/ddl/t/ctas_skip.test),
  [commit actions](../../../tests/pgtest/cases/ddl/t/on_commit_ctas.test)
  and [transition rows](../../../tests/pgtest/cases/ddl/t/transition_persistence.test)
  cover creation timing, rename, skip and persistence.
* [Stored settings](../../../tests/pgtest/cases/ddl/t/setting_targets.test)
  covers validation order, role and database scope, reconnection and rollback.
* [Routine declarations](../../../tests/pgtest/cases/ddl/t/routine_declaration.test)
  and [duplicate keys](../../../tests/pgtest/cases/ddl/t/unique_build_diagnostics.test)
  check notices, error order and diagnostic fields.
* [Index rename](../../../tests/pgtest/cases/concurrency/t/drop_index_rename.test),
  [authority](../../../tests/pgtest/cases/concurrency/t/drop_index_authority.test),
  [concurrent build](../../../tests/pgtest/cases/concurrency/t/create_index_concurrently.test)
  and [detach](../../../tests/pgtest/cases/concurrency/t/detach_partition.test)
  cover lock waits, object identity and transaction boundaries.
