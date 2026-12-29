-- Sort spill: top-N, payload offload, external merge and temp_file_limit.
-- Run with psql 19 in a fresh database.
\pset format unaligned
\pset pager off
\encoding UTF8
CREATE TABLE spill_t (k int, v text);
INSERT INTO spill_t SELECT g, repeat('x', 100) || g FROM generate_series(1, 4000) AS g;
SET work_mem = '64kB';
-- A top-N heap of two rows fits in work_mem, as in PostgreSQL.
EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF) SELECT k, v FROM spill_t ORDER BY k DESC LIMIT 2;
SELECT k, v FROM spill_t ORDER BY k DESC LIMIT 2;
-- The keys of 4000 rows alone exceed work_mem: sorted runs and a merge.
-- The Limit above takes what it needs from the merged output.
EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF) SELECT k FROM spill_t ORDER BY k LIMIT 2500;
SELECT count(*), min(k), max(k) FROM (SELECT k FROM spill_t ORDER BY k OFFSET 0) AS s;
SELECT k FROM (SELECT k FROM spill_t ORDER BY k OFFSET 3990) AS tail;
-- Fewer rows: the payloads move to a partition and the keys sort in memory.
EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF) SELECT k, v FROM spill_t WHERE k <= 300 ORDER BY k DESC;
SELECT k, v FROM spill_t WHERE k <= 300 ORDER BY k DESC LIMIT 2;
-- BUFFERS reports the temporary-file I/O in PostgreSQL's 8kB blocks.
-- The input comes from generate_series so no shared-buffer count varies.
EXPLAIN (ANALYZE, FORMAT JSON, COSTS OFF, TIMING OFF, BUFFERS) SELECT count(*) FROM (SELECT g AS k FROM generate_series(1, 4000) AS g ORDER BY k OFFSET 0) AS s;
-- temp_file_limit is enforced per statement with PostgreSQL's SQLSTATE.
SET temp_file_limit = '8kB';
SELECT count(*) FROM (SELECT k FROM spill_t ORDER BY k OFFSET 0) AS s;
RESET temp_file_limit;
RESET work_mem;
DROP TABLE spill_t;
