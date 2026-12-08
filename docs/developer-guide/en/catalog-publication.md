# Add a catalog change for a Rust DDL statement

Use one catalog snapshot during binding. Submit one change set for each catalog
state the DDL makes visible to other statements.

## Bind the change

1. Read the objects the DDL references at the statement's catalog version. Use
   [`CatalogSnapshot`](../../../rust/catalog/table-access/src/snapshot.rs) for the
   version cutoff. Apply name resolution and access checks in SQL.
2. Build the final definition of each changed object. Keep intermediate changes
   from multiple DDL clauses in the DDL plan.
3. Add object version checks for any existing database or base table the change
   relies on. Use
   [`ChangeSet`](../../../rust/catalog/catalog-metadata/src/change.rs) to pass the
   definitions and checks to the catalog writer.

The current creation path supports databases, tables, and ordinary local indexes.
For an
index created with its base table, put the base first and give the index a
`BaseRelation::Created` reference to that entry. Use `BaseRelation::Existing`
and a table version check for a standalone index.

## Publish the change

Call [`CatalogWriter::publish`](../../../rust/catalog/table-access/src/publication.rs).
The writer checks the object versions and names before staging definitions. It
assigns object and tablet IDs and resolves references to objects in the batch.

Use the storage callback to create a tablet or backfill an index in the same
transaction. The callback receives the staged relation and its resolved
identities. A database reserves an object ID and skips the storage callback. The catalog writer writes the operation journal, end marker, and
published version. A successful return contains the committed version.

Keep C++ schema cache readiness in the DDL caller for storage paths that
require it. A refresh error occurs after catalog commit. Handle it as a
post-commit failure.

For a new object kind, add its definition and change variant in
`catalog-metadata`. Add its catalog rows, history, and journal mapping to the
publication implementation in `table-access`. Use the same publication
transaction and end marker.

## Verify publication

Create a table with an inline index, insert a row, and query it through the
index. This exercises a batch with two related objects.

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
