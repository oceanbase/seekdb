-- Hash aggregation, DISTINCT and set operations beyond hash_mem.
-- Run with psql 19 in a fresh database.
\pset format unaligned
\pset pager off
\encoding UTF8
CREATE TABLE hash_t (g int, v int, t text);
INSERT INTO hash_t SELECT g % 700, v, repeat('y', 80) || v FROM generate_series(1, 6000) AS g, generate_series(1, 3) AS v;
-- The planner sorts for aggregation unless it is disabled; the hashed
-- path is then the one that spills.
SET enable_sort = off;
SET work_mem = '64kB';
SET hash_mem_multiplier = 1;
-- Groups beyond hash_mem spill to partitions and aggregate again.
EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF) SELECT g, count(*), min(v), max(v) FROM hash_t GROUP BY g;
EXPLAIN (ANALYZE, FORMAT JSON, COSTS OFF, TIMING OFF, BUFFERS) SELECT g % 700 AS g, count(*) FROM generate_series(1, 18000) AS g GROUP BY g;
-- A state-heavy aggregate gives its state back between partitions.
EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF) SELECT g, array_length(array_agg(v), 1) FROM hash_t GROUP BY g;
-- The spilled results equal the in-memory ones.
CREATE VIEW spilled AS
    SELECT g, count(*) AS n, min(v) AS lo, max(v) AS hi, array_length(array_agg(v ORDER BY v), 1) AS items FROM hash_t GROUP BY g;
RESET work_mem;
RESET hash_mem_multiplier;
CREATE VIEW in_memory AS
    SELECT g, count(*) AS n, min(v) AS lo, max(v) AS hi, array_length(array_agg(v ORDER BY v), 1) AS items FROM hash_t GROUP BY g;
SELECT count(*) AS aggregate_diff FROM ((SELECT * FROM spilled EXCEPT ALL SELECT * FROM in_memory) UNION ALL (SELECT * FROM in_memory EXCEPT ALL SELECT * FROM spilled)) AS d;
SET work_mem = '64kB';
SET hash_mem_multiplier = 1;
-- DISTINCT through a hashed aggregate spills the same way.
EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF) SELECT count(*) FROM (SELECT DISTINCT g, v FROM hash_t) AS d;
SELECT count(*) FROM (SELECT DISTINCT g, v FROM hash_t) AS d;
-- Set operations build a hash table that spills; build rows still come
-- before probe rows inside every partition.
EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF) SELECT count(*) FROM (SELECT g FROM hash_t EXCEPT SELECT g + 700 FROM hash_t) AS e;
SELECT count(*) FROM (SELECT g FROM hash_t EXCEPT SELECT g + 700 FROM hash_t) AS e;
SELECT count(*) FROM (SELECT g FROM hash_t INTERSECT ALL SELECT g + 700 FROM hash_t) AS i;
-- CREATE TABLE AS carries the memory targets of the written query: its
-- hash aggregation spills like an INSERT ... SELECT would.
EXPLAIN (ANALYZE, COSTS OFF, BUFFERS OFF, TIMING OFF, SUMMARY OFF) CREATE TABLE ctas_h AS SELECT g, count(*) AS n FROM hash_t GROUP BY g;
SELECT count(*) AS groups FROM ctas_h;
DROP TABLE ctas_h;
-- A hashed subplan on the same small work_mem: rows past the statement
-- budget go to a temporary file in insertion order and every scan reads
-- the file from the start, so the result is the same as in memory.
CREATE TABLE sub_inner (g int, v int, t text);
INSERT INTO sub_inner SELECT g, g % 3, repeat('s', 240) FROM generate_series(1, 300) AS g;
CREATE TABLE sub_outer (g int, v int);
INSERT INTO sub_outer SELECT g, g % 4 FROM generate_series(1, 300) AS g;
SELECT count(*) FROM sub_outer WHERE (g, v) IN (SELECT g, v FROM sub_inner);
RESET enable_sort;
RESET work_mem;
RESET hash_mem_multiplier;
DROP VIEW spilled, in_memory;
DROP TABLE sub_inner, sub_outer, hash_t;
