SELECT count(*) = 2
FROM pg_index i
JOIN pg_class idx ON idx.oid = i.indexrelid
JOIN pg_class tbl ON tbl.oid = i.indrelid
WHERE i.indisvalid AND i.indisready AND idx.relowner = tbl.relowner
  AND ((i.indrelid = 'onek'::regclass AND idx.relname = 'onek_unique1')
    OR (i.indrelid = 'tenk1'::regclass AND idx.relname = 'tenk1_unique1'));
SELECT count(*) = 5 FROM tenk1 WHERE unique1 < 5;
