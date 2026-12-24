# DDL command ownership

The goal is one definition and one execution path for each supported DDL
command, including commands run by SQL functions, procedures and triggers.
An object option should normally change the DDL crate and its tests alone.
A new capability of the expression compiler, transaction manager or storage
engine belongs with that service.

## Follow a statement

1. [SQL classification](../../../rust/sql/src/statement.rs) asks
   [DDL](../../../rust/ddl/src/command.rs) to prepare a `Command<'sql, Q>`.
   The command borrows the parse tree. SQL supplies the query source `Q`
   so embedded queries retain their source text and compilation settings.
2. [Session](../../../rust/sql/src/session/ddl.rs) reads the
   [command requirements](../../../rust/ddl/src/command/requirements.rs).
   It owns database admission guards, role and schema scopes, temporary
   namespaces, the statement savepoint, retries and final delivery of notices.
   [Nested SQL](../../../rust/sql/src/session/nested.rs) checks which commands
   the caller allows, then enters the same `stage_utility` path.
3. [Command execution](../../../rust/ddl/src/command/execute.rs) dispatches
   to the object module and produces the command tag. DDL resolves targets
   and orders changes. The SQL [runtime](../../../rust/sql/src/session/ddl/runtime.rs)
   supplies the [host services](../../../rust/ddl/src/host.rs) that require
   a session, including query planning, expression evaluation and language
   handlers.
4. [DDL operations](../../../rust/ddl/src/lib.rs) coordinate catalog and row
   changes through the caller's transaction. [Catalog edits](../../../rust/catalog/src/edit)
   enforce metadata invariants, authorization, dependency closure and
   revalidation under lock. The storage implementation provides snapshots,
   savepoints, locks, revisions and physical changes.
5. On a stale schema, unwind all the attempt's operations, discard notices
   and prepare a fresh command from the original syntax. A concurrent index
   build and a concurrent partition detach require separate transactions.
   The session owns the commit boundaries and DDL owns the individual steps.

## Which settings and which snapshot?

A function can run several utility statements in one transaction. A
`SECURITY DEFINER` call changes the user that expands `"$user"`. A call to
`set_config` can change the search path again before the next statement.
The [language host](../../../rust/sql/src/session/ddl/language.rs) borrows
the transaction and the attempt's settings for the call. Each utility
obtains its own [statement environment](../../../rust/sql/src/session/environment.rs).
Initialize a required temporary namespace before deriving the path.
Derive the DDL actor, path, `StatementOptions` and SQL binding settings
from that environment. A nested statement sees its caller's pending changes.
The outer attempt controls publication and rollback.

The command requirements also determine which names can refer to trigger
rows. Ordinary view definitions resolve catalog relations. CTAS can consume
a transition table. A materialized view uses the same query path as CTAS
and rejects a reference to a transition table because its query must be
stored. The [transition persistence case](../../../tests/pgtest/cases/ddl/t/transition_persistence.test)
checks all three behaviors and reopens the database.

The lifetime of a catalog snapshot is shorter. For example, a new serial
sequence must be visible when binding its default. ALTER may also need a
new snapshot after changing inheritance. Ask for another
[statement access](../../../rust/sql/src/session/ddl/access.rs) at those
boundaries. Within an access, table lookup, the resolver and the expression
evaluator share a snapshot. Keep the same effective statement settings
while refreshing the catalog.

## Where to make changes

| Change | Start here | Invariant |
| --- | --- | --- |
| Column declarations and inherited defaults | [Column binding](../../../rust/ddl/src/table/columns.rs), [inheritance](../../../rust/ddl/src/table/inheritance.rs), [catalog parents](../../../rust/catalog/src/edit/ordinary.rs) | A local default can resolve a conflict. Report the first remaining conflict in inherited column order. |
| CREATE TABLE and schema elements | [Table creation](../../../rust/ddl/src/table.rs), [schema](../../../rust/ddl/src/schema.rs) | Create indexes before binding deferred cross-table foreign keys, including cycles. |
| ALTER TABLE and composite types | [Target checks](../../../rust/ddl/src/table/alter_table.rs), [batch](../../../rust/ddl/src/table/batch.rs), [locked tree](../../../rust/catalog/src/edit/alteration.rs) | Bind against a locked parent-first hierarchy. Each descendant refers to its parent by a stable slot. Keep the conversion source layout separate from the replacement layout. |
| Indexes and partitions | [Indexes](../../../rust/ddl/src/index.rs), [partitions](../../../rust/ddl/src/partition.rs) | Bind exclusions against the final layout. Evaluate bounds against the locked partition map. |
| Views, rules and CTAS | [Query-backed relations](../../../rust/ddl/src/view/as_query.rs), [rules](../../../rust/ddl/src/view/rule.rs) | SQL plans the source before publication. Creation and population share a savepoint. |
| Routines and types | [Routines](../../../rust/ddl/src/routine.rs), [domains](../../../rust/ddl/src/types/domain.rs), [triggers](../../../rust/ddl/src/routine/trigger.rs) | DDL resolves signatures and changes objects. SQL compiles bodies and validates language handlers. |
| Roles, grants, policies and extensions | [Privileges](../../../rust/ddl/src/privileges.rs), [extensions](../../../rust/ddl/src/extension.rs) | Recheck authority in Catalog. SQL supplies effective settings and loads extension packages. |
| Multi-object drops | [Relation drops](../../../rust/ddl/src/drop_relation.rs), [index deletion](../../../rust/catalog/src/edit/index_drop.rs) | Check options against the original target count, resolve in input order and acquire distinct locks in stable order. |

For example, adding an ALTER subcommand starts in
[table syntax](../../../rust/ddl/src/table/alter.rs). The
[target checks](../../../rust/ddl/src/table/alter_table.rs) decide which
changes can share a batch. DDL owns the order of steps, including a
recursive ALTER for a typed table or an exclusion index after a layout
change. SQL lends the column evaluator for the duration of the batch.
An index definition uses [index creation](../../../rust/ddl/src/index.rs)
for standalone and constraint indexes alike. Keep the command handlers
private to DDL. Expose a SQL service only for an operation that requires
the host.

[Binding](../../../rust/binding/src/expressions.rs) resolves and coerces
expressions, including column defaults. [DDL](../../../rust/ddl/src/types.rs)
checks which declarations and storage attributes each object supports.
[SQL](../../../rust/sql/src/column_defaults.rs) compiles a default and
prepares the value or row transform needed for existing rows. Changing
a default for future writes must preserve historical values.

The SQL adapter still contains code specific to the services it provides.
For instance, [column conversion](../../../rust/sql/src/session/ddl/column_changes.rs)
compiles executable row transforms, [CTAS](../../../rust/sql/src/session/ddl/create_as.rs)
runs prepared queries and EXPLAIN, and [routine compilation](../../../rust/sql/src/session/ddl/routine.rs)
handles the SQL and procedural languages. The extension script interpreter
also restricts the statements that may run during installation. Keep these
boundaries explicit when adding host services.

## Dependency rules and verification

[Architecture checks](../../../tools/arch/check_arch.rs) allow DDL to expose
parser types and the shared SQL diagnostics used by notices and index error
translation. The grants apply to the entire crate. They do not constrain
individual modules. DDL has no dependency on SQL, binding, codegen, the
optimizer or the concrete engine. Catalog has no dependency on the parser or
SQL diagnostics. The general binder still resolves expressions, including the
expression behind a serial default.

Run `python3 build.py check-arch --offline`, the Binding, DDL and SQL library tests,
the server build and the pgtest DDL suite. Include concurrency and catalog
cases when changing lookup or locking. In particular, two indexes can share a
heap lock while retaining different identities. A rename during the wait must
invalidate the original decision. Exercise the [rename](../../../tests/pgtest/cases/concurrency/t/drop_index_rename.test)
and [authority](../../../tests/pgtest/cases/concurrency/t/drop_index_authority.test)
cases. The [command context test](../../../tests/pgtest/cases/ddl/t/ddl_command_context.test)
covers conflict resolution, notices, a nested default change and ON COMMIT DROP.

Run the four complementary nested DDL regressions together.

* [Definer](../../../tests/pgtest/cases/ddl/t/utility_definer.test) checks
  that CREATE and ALTER agree on the owner schema when the path uses `"$user"`.
* [Pending settings](../../../tests/pgtest/cases/ddl/t/utility_settings.test)
  checks that CREATE skips an existing table and ALTER adds the column in
  the schema selected by `set_config`.
* [Object binding](../../../tests/pgtest/cases/ddl/t/utility_binding.test)
  uses different data in two identically named tables. It checks the
  namespaces of the index, view and CTAS target and the data read by both
  query-backed objects.
* [Scope rollback](../../../tests/pgtest/cases/ddl/t/utility_scope.test)
  switches paths twice, rolls back the inner DDL in a PL exception block
  and checks the outer statement's target and the caller's restored path.
