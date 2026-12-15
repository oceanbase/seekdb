-- The caller supplies one DDL statement and a query for the affected data.
-- Compare visible rows and all catalogs after each independent undo path.
--source include/all_catalog_state.inc
--let $before_ddl = $all_catalog_state
--let $before_data = query_digest("$probe")
BEGIN;
SAVEPOINT before_change;
--eval $ddl
--source include/all_catalog_state.inc
if ($all_catalog_state == $before_ddl) {
  --die DDL had no catalog effect: $ddl
}
ROLLBACK TO before_change;
--source include/all_catalog_state.inc
if ($all_catalog_state != $before_ddl) {
  --die savepoint failed to restore catalogs: $ddl
}
if ($before_data != query_digest("$probe")) {
  --die savepoint failed to restore rows: $ddl
}
--eval $ddl
ROLLBACK;
--source include/all_catalog_state.inc
if ($all_catalog_state != $before_ddl) {
  --die transaction failed to restore catalogs: $ddl
}
if ($before_data != query_digest("$probe")) {
  --die transaction failed to restore rows: $ddl
}
