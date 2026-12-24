# DDL command ownership

A developer adding an object command should be able to follow its SQL semantics
from syntax through execution in one place. Migrate one production command
family at a time. Keep the existing transaction and catalog consistency protocols.

| Owner | Responsibility | Boundary |
| --- | --- | --- |
| SQL session | Dispatch queries and commands, provide role, search path and session state, run the statement transaction and retries, deliver replies and notices | Ask a command for its session requirements. Discard failed-attempt effects before retrying from syntax. |
| DDL | Interpret syntax and options, request binding, choose targets and operation order, produce diagnostics and tags, coordinate catalog and physical changes | Operate inside the caller's transaction. Keep one catalog edit per atomic operation. |
| Binding | Resolve expressions and queries against a supplied environment | Share only the binding operations that query and DDL actually consume. |
| Catalog | Own metadata invariants, role and namespace checks, object locks, dependency closure and typed changes | Revalidate identity and privileges after waits. Return a stale-schema error when a decision must be made again. Keep parser nodes and session objects out. |
| Storage | Implement savepoints, lock primitives, revisions, layout changes and tablet retirement | Publish physical changes with the transaction. |

## Migration order

1. **Relation drops.** Move table, view, materialized view, sequence and index
   drops together. They share missing-name diagnostics, batch ordering and
   dependency handling. Check concurrent options before resolving names.
   Resolve in input order and lock distinct targets in stable order. Preserve
   separate internal operations for transaction-end temporary table cleanup.
   Test duplicates, wrong types, role inheritance, lock waits, rollback and restart.
2. **Other drops and renames.** Move each object family's lookup, options and
   diagnostics together. Keep object-specific lock protocols in catalog.
   Test search paths, IF EXISTS, ownership and RESTRICT/CASCADE.
3. **CREATE TABLE and ALTER TABLE.** Give DDL the command sequence, including
   inherited defaults and expression binding. Keep inherited-column conflicts,
   locked descendants and catalog versions behind catalog operations. Test
   multiple inheritance, explicit DEFAULT NULL, backfill and savepoint rollback.
4. **Indexes, views and query-backed definitions.** Extract the shared binding
   operations required by actual callers before granting dependencies. Test
   expression indexes, concurrent build failures, view replacement and CTAS.
5. **Remaining object commands.** Cover schemas, types, routines, roles,
   privileges, databases and extensions. Keep session-local changes and
   transaction restrictions explicit. Exercise nested SQL and cluster edits.
   Classify any remaining utility statements by their actual execution owner.

## Exit criteria

For each family, switch both top-level and nested dispatch where supported.
Remove its old SQL lowering, execution arms and unused public staging methods.
SQL should need no object-specific lookup or lock sequence. A new option on a
migrated command should normally change DDL and its tests alone.

Run the server build, architecture check and relevant pgtests at each step.
Pin existing SQL behavior before moving code. Isolate intentional compatibility
fixes with failing examples. Verify lock waits, retries, error precedence,
notices and physical effects where applicable. Record downstream coverage.

The migration is complete when SQL dispatches a DDL-owned command type,
session DDL code contains only session integration, and the dependency rules
enforce the boundaries above. DDL must not import SQL or its private crates.
Keep the parser grant on the syntax entry point and diagnostics internal.
