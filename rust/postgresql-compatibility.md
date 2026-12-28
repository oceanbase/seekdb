# PostgreSQL compatibility decision for seekrust

Accepted 2026-12-25 for new deployments. This branch follows
[oceanbase/seekdb#2894](https://github.com/oceanbase/seekdb/pull/2894)
([6b7cada535](https://github.com/oceanbase/seekdb/commit/6b7cada5355a71727e2ae21ab51f2859ce6eed54)).

## Why

Integer BRIN indexes maintained summaries on writes that no scan consumed.
The separate text BRIN bitmap scan read every index entry to rebuild
ranges at query time. Both paths advertised BRIN in the catalog.
Similarly, a successful foreign data wrapper declaration made the wrapper
discoverable even though queries could not use it to reach a remote source.
These entries made feature detection unreliable. Simulated page counts
also made storage tests pass without measuring the storage engine.

## Decision

| Area | Behavior on this branch | Regression coverage in pgtest |
| --- | --- | --- |
| Foreign data | Reject wrapper, server and foreign table creation. Remove the local `information_schema.foreign_data_wrapper_options` view and its success test. A failed declaration leaves no wrapper or server after restart. | `ddl.foreign_server`, `ddl.foreign_table_like` |
| Indexes | Reject BRIN creation with `0A000`, including explicit operator classes. Unrecognized index options such as `pages_per_range` fail earlier with `42601`. Remove the access method, summary routines, backfill and write maintenance. Restrict unsupported box and composite keys. Keep supported hash, GIN, text SP-GiST and GiST exclusion paths. | `ddl.unsupported_indexes`, `ddl.box_index`, `ddl.record_postings` |
| Storage | Remove simulated heap packing, TOAST chunk scans and auxiliary locks. Use persisted bytes for `pg_relation_size`. During maintenance, derive heap `relpages` from persisted bytes in whole 8192-byte units. Unflushed writes can contribute rows while reporting zero bytes. Keep compression, value reads and explicit column cardinality overrides. | `catalog.relation_pages`, `ddl.column_storage`, `ddl.attribute_options` |
| Temporary tables | Drop simulated `cmin` and `cmax`, local buffer pin accounting, `temp_buffers` and `block_size`. Keep row locators, cursor snapshots, savepoint rollback and the checks against dropping or truncating a table in use by an open read cursor. | `dml.temporary_row_visibility`, `ddl.temporary_cursor_pins`, `ddl.temporary_buffer_limit` |
| Catalog and DDL | Withdraw user tablespaces, publication and replica identity changes, custom text search and conversion objects, declaration-only routines, empty monitoring views, and MySQL-style `charset()` and `collation()`. Reject obsolete `WITHOUT OIDS` syntax and unsupported storage options. Keep working built-in text search, conversions and session trigger settings. | `ddl.support_objects`, `ddl.replica_identity`, `ddl.storage_options`, `catalog.builtin_resolution` |
| Settings and plans | Drop regression-only database name handling and `regress` values for `debug_parallel_query` and `compute_query_id`. Remove `allow_in_place_tablespaces` and remote synchronous commit modes. Reject explicit JSON `COSTS ON` by upstream decision even though this branch had estimates. Keep default JSON, JSON `COSTS OFF` and text cost output. | `settings.compute_query_id`, `dml.explain_defaults`, `ddl.in_place_tablespace` |

## Custom rewrite rules

Follow [oceanbase/seekdb#2897](https://github.com/oceanbase/seekdb/pull/2897).
User-defined `CREATE RULE` actions are unsupported (`0A000`). Keep ordinary
view updates, triggers and data-modifying CTEs on their own execution paths.
The `ddl.create_rule_unsupported` case checks rejection. The EXPLAIN cases
exercise supported statements directly. Core's `subselect`, `join` and
`with` tests omit custom rule actions. They still exercise subqueries in
view writes, self-joins and data-modifying CTEs. Keep the original rule
tests in the upstream fixtures.

This change provides no migration for previously stored BRIN indexes or
catalog formats.

## Test policy

Keep the PostgreSQL fixtures in `tests/pg_regress/upstream` intact. In Core,
test observable results such as full values, rollback and visibility. For
example, `select_parallel` exercises a set-returning function on two real
input rows and checks three result rows. It no longer depends on the removed
wrapper view returning an empty set. Keep plan assertions for supported
queries. Use pgtest for intentional rejections and for checking that failed
DDL leaves no residual metadata.

Revisit a removed feature when its implementation can demonstrate the
corresponding behavior end to end. For example, a future BRIN implementation
should show a scan using the summaries and correct results after updates.
