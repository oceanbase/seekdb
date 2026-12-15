-- Check the failed transaction state before undoing the statement.
--error 25P02
SELECT * FROM ddl_race;
ROLLBACK TO probe;
--source include/catalog_state.inc
if ($baseline != $catalog_state) {
  --die catalog changed after rollback to probe
}
if ($original_rows != query_digest("SELECT * FROM ddl_race")) {
  --die failed DDL changed user data
}
if ($aux_rows != query_digest("SELECT * FROM ddl_aux")) {
  --die failed multi-table drop changed the second table
}
