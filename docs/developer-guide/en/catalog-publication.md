# Add a catalog change for a Rust DDL statement

Use one catalog snapshot during binding. Execute one statement's catalog
changes in one DDL transaction.

## Bind the objects

1. Resolve referenced objects at the statement's catalog version and check SQL
   permissions. Use [`CatalogSnapshot`](../../../rust/catalog/table-access/src/snapshot.rs)
   for the version cutoff.
2. Build the object definitions in [`catalog-metadata`](../../../rust/catalog/catalog-metadata/src/change.rs).
   Use the same column definition for binding, storage, and catalog reads.
3. Keep the expected versions of existing databases and tables in the DDL plan.
   Recheck those versions inside the catalog write transaction.

## Publish the objects

Call [`CatalogWriter::publish`](../../../rust/catalog/catalog/src/publication.rs)
and perform the object operations inside its transaction. Get an object ID
from the instance's WAL-backed allocator before each create operation. Pass
the allocated ID and object definition to the catalog writer.

For an inline index, create the base table first and pass its returned object
ID to the index operation. For a standalone index, verify the existing base
table version before staging the index. Create tablets and backfill indexes in
the same transaction as the catalog records.

The writer appends the end marker and advances the committed catalog version
after all operations succeed. Refresh the schema cache after commit. Handle a
refresh error as a post-commit failure.

## Verify publication

Create a table with an inline index, insert a row, and query it through the
index. This exercises two object operations in one DDL transaction.

```sql
CREATE TABLE catalog_example (
  id INT PRIMARY KEY,
  tag INT NOT NULL,
  INDEX idx_tag(tag)
);
INSERT INTO catalog_example VALUES (19, 102);
EXPLAIN SELECT id FROM catalog_example WHERE tag = 102;
SELECT id FROM catalog_example WHERE tag = 102;
```

Expect `SECONDARY INDEX LOOKUP` on `idx_tag` and the row `19`. Restart the
server and repeat the last query. To verify rollback, fail the second tablet
creation before commit. Check that the table is absent and that a retry under
the same name succeeds.

Test a catalog object without a tablet with the following SQL.

```sql
CREATE DATABASE catalog_database_example;
CREATE TABLE catalog_database_example.records (id INT PRIMARY KEY);
INSERT INTO catalog_database_example.records VALUES (22);
SELECT id FROM catalog_database_example.records WHERE id = 22;
```

Expect the row `22`. Repeat the query after restart. A repeated
`CREATE DATABASE catalog_database_example` returns error 1007.
`CREATE DATABASE IF NOT EXISTS catalog_database_example` succeeds.
