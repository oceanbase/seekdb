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
   the caller allows, then enters the same `stage_utility` path. A nested
   statement can be the first user of a temporary namespace. Attach that
   namespace to the command context even when the caller predates it.
3. [Command execution](../../../rust/ddl/src/command/execute.rs) resolves
   targets, orders operations and produces command tags. The SQL
   [runtime](../../../rust/sql/src/session/ddl/runtime.rs) supplies the live
   binding environment and runs queries, expressions and procedures. For
   example, a rule needs a resolver with session literal and date settings.
   SQL can provide it without exposing its session or physical plan to DDL.
4. [DDL operations](../../../rust/ddl/src/lib.rs) coordinate catalog and row
   changes through the caller's transaction. [Catalog edits](../../../rust/catalog/src/edit)
   enforce metadata invariants, authorization, dependency closure and
   revalidation under lock. The storage implementation provides snapshots,
   savepoints, locks, revisions and physical changes.
5. On a stale schema, unwind all the attempt's operations, discard notices
   and prepare a fresh command from the original syntax. A concurrent index
   build and a concurrent partition detach require separate transactions.
   The session owns the commit boundaries and DDL owns the individual steps.

## Where to make changes

| Change | Start here | Invariant |
| --- | --- | --- |
| Column declarations and inherited defaults | [Column binding](../../../rust/ddl/src/command/columns.rs), [inheritance](../../../rust/ddl/src/command/inheritance.rs), [catalog parents](../../../rust/catalog/src/edit/ordinary.rs) | A local default can resolve a conflict. Report the first remaining conflict in inherited column order. |
| CREATE TABLE and schema elements | [Table creation](../../../rust/ddl/src/command/table.rs), [schema](../../../rust/ddl/src/command/schema.rs) | Create indexes before binding deferred cross-table foreign keys, including cycles. |
| ALTER TABLE and composite types | [Target checks](../../../rust/ddl/src/command/alter_table.rs), [batch](../../../rust/ddl/src/command/batch.rs), [locked tree](../../../rust/catalog/src/edit/alteration.rs) | Bind against a locked parent-first hierarchy. Each descendant refers to its parent by a stable slot. Keep the conversion source layout separate from the replacement layout. |
| Indexes and partitions | [Indexes](../../../rust/ddl/src/command/index.rs), [partitions](../../../rust/ddl/src/command/partition.rs) | Bind exclusions against the final layout. Evaluate bounds against the locked partition map. |
| Views, rules and CTAS | [Query-backed relations](../../../rust/ddl/src/command/as_query.rs), [rules](../../../rust/ddl/src/command/rule.rs) | SQL plans the source before publication. Creation and population share a savepoint. |
| Routines and types | [Routines](../../../rust/ddl/src/command/routine.rs), [domains](../../../rust/ddl/src/command/domain.rs), [triggers](../../../rust/ddl/src/command/trigger.rs) | DDL resolves signatures and changes objects. SQL compiles bodies and validates language handlers. |
| Roles, grants, policies and extensions | [Privileges](../../../rust/ddl/src/command/privileges.rs), [extensions](../../../rust/ddl/src/command/extension.rs) | Recheck authority in Catalog. SQL supplies effective settings and loads extension packages. |
| Multi-object drops | [Relation drops](../../../rust/ddl/src/drop_relation.rs), [index deletion](../../../rust/catalog/src/edit/index_drop.rs) | Check options against the original target count, resolve in input order and acquire distinct locks in stable order. |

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

Run `python3 build.py check-arch --offline`, the DDL and SQL library tests,
the server build and the pgtest DDL suite. Include concurrency and catalog
cases when changing lookup or locking. In particular, two indexes can share a
heap lock while retaining different identities. A rename during the wait must
invalidate the original decision. Exercise the [rename](../../../tests/pgtest/cases/concurrency/t/drop_index_rename.test)
and [authority](../../../tests/pgtest/cases/concurrency/t/drop_index_authority.test)
cases. The [command context test](../../../tests/pgtest/cases/ddl/t/ddl_command_context.test)
covers conflict resolution, notices, a nested default change and ON COMMIT DROP.
