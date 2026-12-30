--
-- EAGER AGGREGATION
-- Test we can push aggregation down below join
--

CREATE TABLE eager_agg_t1 (a int, b int, c double precision);
CREATE TABLE eager_agg_t2 (a int, b int, c double precision);
CREATE TABLE eager_agg_t3 (a int, b int, c double precision);

INSERT INTO eager_agg_t1 SELECT i, i, i FROM generate_series(1, 1000) i;
INSERT INTO eager_agg_t2 SELECT i, i%10, i FROM generate_series(1, 1000) i;
INSERT INTO eager_agg_t3 SELECT i%10, i%10, i FROM generate_series(1, 1000) i;

ANALYZE eager_agg_t1;
ANALYZE eager_agg_t2;
ANALYZE eager_agg_t3;


--
-- Test eager aggregation over base rel
--

-- Perform scan of a table, aggregate the result, join it to the other table
-- and finalize the aggregation.
SELECT plan ~ 'Finalize (Group|Hash)Aggregate.*Group Key: t1.a.*Join' AS final_group,
       plan ~ 'Cond: [(]t1.b = t2.b' AS join_key,
       plan ~ 'Join.*Partial HashAggregate.*PARTIAL avg[(]t2.c[)].*Group Key: t2.b.*Scan on public.eager_agg_t2' AS early_average
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.a, avg(t2.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a
$plan$) AS plan) p;

SELECT t1.a, avg(t2.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a;

-- Produce results with sorting aggregation
SET enable_hashagg TO off;

SELECT plan ~ 'Finalize GroupAggregate.*Group Key: t1.a.*Join' AS final_group,
       plan ~ 'Cond: [(]t1.b = t2.b' AS join_key,
       plan ~ 'Join.*Partial GroupAggregate.*PARTIAL avg[(]t2.c[)].*Group Key: t2.b.*Scan on public.eager_agg_t2' AS early_average
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.a, avg(t2.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a
$plan$) AS plan) p;

SELECT t1.a, avg(t2.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a;

RESET enable_hashagg;


--
-- Test eager aggregation over join rel
--

-- Perform join of tables, aggregate the result, join it to the other table
-- and finalize the aggregation.
SELECT plan ~ 'Aggregate.*avg[(][(]t2.c [+] t3.c[)].*Group Key: t1.a' AS group_by_a,
       plan ~ 'Cond: [(]t1.b = t2.b[)]' AS join_b,
       plan ~ 'Cond: [(](t2.a = t3.a|t3.a = t2.a)[)]' AS join_a
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.a, avg(t2.c + t3.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
  JOIN eager_agg_t3 t3 ON t2.a = t3.a
GROUP BY t1.a ORDER BY t1.a
$plan$) AS plan) p;

SELECT t1.a, avg(t2.c + t3.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
  JOIN eager_agg_t3 t3 ON t2.a = t3.a
GROUP BY t1.a ORDER BY t1.a;

-- The explicit partial result carries both sum and weight.
CREATE TEMP VIEW eager_by_b AS
SELECT t2.b, sum(t2.c + t3.c) AS total, count(*) AS n
FROM eager_agg_t2 t2 JOIN eager_agg_t3 t3 ON t2.a = t3.a GROUP BY t2.b;

SELECT t1.a, sum(p.total), sum(p.n), sum(p.total)/sum(p.n) AS weighted_avg,
       count(*) AS joined_groups
FROM eager_agg_t1 t1 JOIN eager_by_b p ON t1.b = p.b
GROUP BY t1.a ORDER BY t1.a;

-- Produce results with sorting aggregation
SET enable_hashagg TO off;

SELECT plan ~ 'GroupAggregate.*avg[(][(]t2.c [+] t3.c[)].*Group Key: t1.a' AS group_by_a,
       plan ~ 'Cond: [(]t1.b = t2.b[)]' AS join_b,
       plan ~ 'Cond: [(](t2.a = t3.a|t3.a = t2.a)[)]' AS join_a
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.a, avg(t2.c + t3.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
  JOIN eager_agg_t3 t3 ON t2.a = t3.a
GROUP BY t1.a ORDER BY t1.a
$plan$) AS plan) p;

SELECT t1.a, avg(t2.c + t3.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
  JOIN eager_agg_t3 t3 ON t2.a = t3.a
GROUP BY t1.a ORDER BY t1.a;

SELECT t1.a, sum(p.total), sum(p.n), sum(p.total)/sum(p.n) AS weighted_avg,
       count(*) AS joined_groups
FROM eager_agg_t1 t1 JOIN eager_by_b p ON t1.b = p.b
GROUP BY t1.a ORDER BY t1.a;

DROP VIEW eager_by_b;

RESET enable_hashagg;


--
-- Test that eager aggregation works for outer join
--

-- Ensure aggregation can be pushed down to the non-nullable side
SELECT plan ~ 'Group Key: t1.a.*Right Join.*Cond: [(]t1.b = t2.b[)]' AS group_after_join,
       plan ~ 'Scan on public.eager_agg_t2' AS preserved_input
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.a, avg(t2.c)
  FROM eager_agg_t1 t1
  RIGHT JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a
$plan$) AS plan) p;

SELECT t1.a, avg(t2.c)
  FROM eager_agg_t1 t1
  RIGHT JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a;

-- Include duplicate matches, unequal group sizes and an unmatched key.
WITH probes(a,b) AS (VALUES (1,1),(1,1),(1,2)),
     detail(b,c) AS (VALUES (1,10),(1,20),(2,30),(3,40)),
     partial AS (SELECT b, sum(c) AS total, count(*) AS n FROM detail GROUP BY b)
SELECT a, sum(total), sum(n), sum(total)/sum(n) AS weighted_avg, count(*) AS joined_groups
FROM probes RIGHT JOIN partial USING (b) GROUP BY a ORDER BY a;
SELECT a, sum(c), count(*), avg(c)
FROM (VALUES (1,1),(1,1),(1,2)) probes(a,b)
RIGHT JOIN (VALUES (1,10),(1,20),(2,30),(3,40)) detail(b,c) USING (b)
GROUP BY a ORDER BY a;

-- Ensure aggregation cannot be pushed down to the nullable side
SELECT plan ~ 'avg[(]t2.c[)].*Group Key: t2.b.*Right Join.*t2.b = t1.b' AS nullable_average,
       plan !~ 'Partial .*Aggregate|PARTIAL avg' AS no_early_average
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t2.b, avg(t2.c)
  FROM eager_agg_t1 t1
  LEFT JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t2.b ORDER BY t2.b
$plan$) AS plan) p;

SELECT t2.b, avg(t2.c)
  FROM eager_agg_t1 t1
  LEFT JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t2.b ORDER BY t2.b;

-- Compare the same uneven input with and without parallelism.
CREATE TABLE eager_probe AS SELECT i % 10 AS b FROM generate_series(1, 2003) i;
CREATE TABLE eager_detail AS
SELECT i % 10 AS b, nullif(i % 41, 0) AS n FROM generate_series(1, 5003) i;
ANALYZE eager_probe;
ANALYZE eager_detail;
SET max_parallel_workers_per_gather = 0;
CREATE TEMP VIEW eager_weighted AS
SELECT p.b, count(d.n) AS n, sum(d.n) AS total, avg(d.n) AS mean
FROM eager_probe p JOIN eager_detail d ON p.b = d.b GROUP BY p.b;
SELECT * FROM eager_weighted ORDER BY b;


--
-- Test that eager aggregation works for parallel plans
--

SET parallel_setup_cost=0;
SET parallel_tuple_cost=0;
SET min_parallel_table_scan_size=0;
SET max_parallel_workers_per_gather=4;

SELECT plan ~ 'Finalize (Group|Hash)Aggregate.*Group Key: t1.a.*Join' AS final_group,
       plan ~ 'Cond: [(]t1.b = t2.b' AS join_key,
       plan ~ 'Join.*Partial HashAggregate.*PARTIAL avg[(]t2.c[)].*Group Key: t2.b.*Scan on public.eager_agg_t2' AS early_average
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.a, avg(t2.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a
$plan$) AS plan) p;

SELECT t1.a, avg(t2.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a;

SELECT * FROM eager_weighted ORDER BY b;
DROP VIEW eager_weighted;
DROP TABLE eager_probe, eager_detail;

RESET parallel_setup_cost;
RESET parallel_tuple_cost;
RESET min_parallel_table_scan_size;
RESET max_parallel_workers_per_gather;

--
-- Test eager aggregation with GEQO
--

SET geqo = on;
SET geqo_threshold = 2;

SELECT plan ~ 'Finalize (Group|Hash)Aggregate.*Group Key: t1.a.*Join' AS final_group,
       plan ~ 'Cond: [(]t1.b = t2.b' AS join_key,
       plan ~ 'Join.*Partial HashAggregate.*PARTIAL avg[(]t2.c[)].*Group Key: t2.b.*Scan on public.eager_agg_t2' AS early_average
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.a, avg(t2.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a
$plan$) AS plan) p;

SELECT t1.a, avg(t2.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a;

RESET geqo;
RESET geqo_threshold;

-- Ensure eager aggregation is not applied because random() is a volatile
-- function
SELECT plan ~ 'Aggregate.*Group Key: t1.a.*Join.*Cond: [(](t2.b = t1.b|t1.b = t2.b)[)]' AS after_join,
       plan !~ 'Partial .*Aggregate|Join.*Aggregate' AS no_preaggregation
FROM (SELECT core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT t1.a, avg(t2.c + random())
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a
$plan$) AS plan) p;

-- Two probes and three matches per probe require six evaluations.
CREATE TEMP SEQUENCE eager_calls;
SELECT count(*), avg(d.c + nextval('eager_calls'))
FROM (VALUES (1),(1)) p(b)
JOIN (VALUES (1,10),(1,20),(1,30)) d(b,c) ON p.b = d.b;
SELECT currval('eager_calls');

SELECT plan ~ 'Aggregate.*Group Key: t1.a.*Join.*Cond: [(](t2.b = t1.b|t1.b = t2.b)[)]' AS after_join,
       plan !~ 'Partial .*Aggregate|Join.*Aggregate' AS no_preaggregation
FROM (SELECT core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT t1.a, avg(t2.c) FILTER (WHERE random() > 0.5)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b
GROUP BY t1.a ORDER BY t1.a
$plan$) AS plan) p;

-- Identical input values make the selected sum independent of join order.
SELECT sum(d.c) FILTER (WHERE nextval('eager_calls') % 2 = 0)
FROM (VALUES (1),(1)) p(b)
JOIN (VALUES (1,10),(1,10),(1,10)) d(b,c) ON p.b = d.b;
SELECT currval('eager_calls');

-- Ensure eager aggregation is not applied below a volatile join clause
SELECT plan ~ 'Aggregate.*Group Key: t1.a.*Join.*Cond: [(](t2.b = t1.b|t1.b = t2.b)[)]' AS after_join,
       plan !~ 'Partial .*Aggregate|Join.*Aggregate' AS no_preaggregation,
       plan ~ 'Join Filter: .*t1.c > .*t2.b.*random[(][)]' AS volatile_filter
FROM (SELECT core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT t1.a, avg(t2.c)
  FROM eager_agg_t1 t1
  JOIN eager_agg_t2 t2 ON t1.b = t2.b AND t1.c > t2.b * random()
GROUP BY t1.a ORDER BY t1.a
$plan$) AS plan) p;

SELECT count(*)
FROM (VALUES (1,1),(1,1)) p(b,c)
JOIN (VALUES (1,10),(1,20),(1,30)) d(b,c)
  ON p.b = d.b AND p.c > d.b * (nextval('eager_calls') % 2);
SELECT currval('eager_calls');
DROP SEQUENCE eager_calls;

-- Eager aggregation must not push a partial aggregate onto the inner side of a
-- SEMI or ANTI join
SELECT plan ~ 'Aggregate.*Group Key: t2.b.*(Anti Join|NOT EXISTS).*Scan on public.eager_agg_t3' AS anti_filter,
       plan !~ 'PARTIAL count' AS no_partial_count
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t2.b, count(*)
  FROM eager_agg_t2 t2
  WHERE NOT EXISTS (SELECT 1 FROM eager_agg_t3 t3 WHERE t3.a = t2.a)
GROUP BY t2.b ORDER BY t2.b
$plan$) AS plan) p;

SELECT t2.b, count(*)
  FROM eager_agg_t2 t2
  WHERE NOT EXISTS (SELECT 1 FROM eager_agg_t3 t3 WHERE t3.a = t2.a)
GROUP BY t2.b ORDER BY t2.b;

-- Eager aggregation may still push a partial aggregate onto the outer side of
-- a SEMI or ANTI join
SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t2.b, count(*)
  FROM eager_agg_t2 t2
  WHERE EXISTS (SELECT 1 FROM eager_agg_t1 t1 WHERE t1.b = t2.b)
GROUP BY t2.b ORDER BY t2.b
$plan$) ~ 'Aggregate.*Group Key: t2.b.*(Semi Join|Filter: EXISTS).*Scan on public.eager_agg_t1' AS semi_filter;

SELECT t2.b, count(*)
  FROM eager_agg_t2 t2
  WHERE EXISTS (SELECT 1 FROM eager_agg_t1 t1 WHERE t1.b = t2.b)
GROUP BY t2.b ORDER BY t2.b;

-- The duplicated inner relation contributes at most one match per outer row.
SELECT p.b, p.n
FROM (SELECT b, count(*) AS n FROM eager_agg_t2 GROUP BY b) p
WHERE EXISTS (SELECT FROM (SELECT b FROM eager_agg_t1 UNION ALL SELECT b FROM eager_agg_t1) d
              WHERE d.b = p.b)
ORDER BY p.b;

-- Ensure a join key of a different type than the grouping key is not grouped
-- using the grouping key's operators
CREATE TABLE eager_agg_s1 (a int2);
CREATE TABLE eager_agg_s2 (b int4, c double precision);
INSERT INTO eager_agg_s1 VALUES (5);
INSERT INTO eager_agg_s2 SELECT 5, 1 FROM generate_series(1, 100);
INSERT INTO eager_agg_s2 SELECT 65541, 1 FROM generate_series(1, 100);
ANALYZE eager_agg_s1, eager_agg_s2;

SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT s1.a, sum(s2.c)
  FROM eager_agg_s1 s1
  JOIN eager_agg_s2 s2 ON s1.a = s2.b
GROUP BY s1.a
$plan$) ~ 'Aggregate.*sum[(]s2.c[)].*Group Key: s1.a.*s1.a = s2.b.*Scan on public.eager_agg_s2' AS different_widths;

SELECT s1.a, sum(s2.c)
  FROM eager_agg_s1 s1
  JOIN eager_agg_s2 s2 ON s1.a = s2.b
GROUP BY s1.a;

-- 65541 and 5 share the same low 16 bits.
SELECT b, pg_typeof(b), sum(c) FROM eager_agg_s2 GROUP BY b ORDER BY b;
SELECT a, total FROM eager_agg_s1
JOIN (SELECT b, sum(c) AS total FROM eager_agg_s2 GROUP BY b) partial ON a = b;

DROP TABLE eager_agg_s1;
DROP TABLE eager_agg_s2;

DROP TABLE eager_agg_t1;
DROP TABLE eager_agg_t2;
DROP TABLE eager_agg_t3;


--
-- Test eager aggregation for partitionwise join
--

-- Enable partitionwise aggregate, which by default is disabled.
SET enable_partitionwise_aggregate TO true;
-- Enable partitionwise join, which by default is disabled.
SET enable_partitionwise_join TO true;

CREATE TABLE eager_agg_tab1(x int, y int) PARTITION BY RANGE(x);
CREATE TABLE eager_agg_tab1_p1 PARTITION OF eager_agg_tab1 FOR VALUES FROM (0) TO (5);
CREATE TABLE eager_agg_tab1_p2 PARTITION OF eager_agg_tab1 FOR VALUES FROM (5) TO (10);
CREATE TABLE eager_agg_tab1_p3 PARTITION OF eager_agg_tab1 FOR VALUES FROM (10) TO (15);
CREATE TABLE eager_agg_tab2(x int, y int) PARTITION BY RANGE(y);
CREATE TABLE eager_agg_tab2_p1 PARTITION OF eager_agg_tab2 FOR VALUES FROM (0) TO (5);
CREATE TABLE eager_agg_tab2_p2 PARTITION OF eager_agg_tab2 FOR VALUES FROM (5) TO (10);
CREATE TABLE eager_agg_tab2_p3 PARTITION OF eager_agg_tab2 FOR VALUES FROM (10) TO (15);
INSERT INTO eager_agg_tab1 SELECT i % 15, i % 10 FROM generate_series(1, 1000) i;
INSERT INTO eager_agg_tab2 SELECT i % 10, i % 15 FROM generate_series(1, 1000) i;

ANALYZE eager_agg_tab1;
ANALYZE eager_agg_tab2;

-- When GROUP BY clause matches; full aggregation is performed for each
-- partition.
SELECT plan ~ 'Append.*Aggregate.*Group Key: t1.x.*Join.*Aggregate.*Join.*Aggregate.*Join' AS group_per_leaf,
       plan ~ '(t1.x = t2.y|t2.y = t1.x)' AS join_keys,
       plan ~ 'tab1_p1.*tab1_p2.*tab1_p3' AS all_leaves
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.x, sum(t1.y), count(*)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab2 t2 ON t1.x = t2.y
GROUP BY t1.x ORDER BY t1.x
$plan$) AS plan) p;

SELECT t1.x, sum(t1.y), count(*)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab2 t2 ON t1.x = t2.y
GROUP BY t1.x ORDER BY t1.x;

-- Join one row per key, carrying each group's original multiplicity.
CREATE TEMP VIEW eager_x AS
SELECT x, sum(y) AS sy, sum(x) AS sx, count(*) AS n
FROM eager_agg_tab1 GROUP BY x;

SELECT p.x, sum(p.sy), sum(p.n), count(*) AS joined_groups
FROM eager_x p JOIN eager_agg_tab2 t2 ON p.x = t2.y
GROUP BY p.x ORDER BY p.x;

-- GROUP BY having other matching key
SELECT plan ~ 'Append.*Aggregate.*Group Key: t2.y.*Join.*Aggregate.*Join.*Aggregate.*Join' AS group_per_leaf,
       plan ~ '(t1.x = t2.y|t2.y = t1.x)' AS join_keys,
       plan ~ 'tab1_p1.*tab1_p2.*tab1_p3' AS all_leaves
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t2.y, sum(t1.y), count(*)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab2 t2 ON t1.x = t2.y
GROUP BY t2.y ORDER BY t2.y
$plan$) AS plan) p;

SELECT t2.y, sum(t1.y), count(*)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab2 t2 ON t1.x = t2.y
GROUP BY t2.y ORDER BY t2.y;

SELECT t2.y, sum(p.sy), sum(p.n), count(*) AS joined_groups
FROM eager_x p JOIN eager_agg_tab2 t2 ON p.x = t2.y
GROUP BY t2.y ORDER BY t2.y;

-- When GROUP BY clause does not match; partial aggregation is performed for
-- each partition.
SELECT plan ~ 'Finalize .*Aggregate.*Group Key: t2.x.*Filter: .*avg[(]t1.x[)] > .*5.*Append' AS global_average,
       plan ~ 'Append.*PARTIAL avg.*PARTIAL avg.*PARTIAL avg' AS partial_states
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t2.x, sum(t1.x), count(*)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab2 t2 ON t1.x = t2.y
GROUP BY t2.x HAVING avg(t1.x) > 5 ORDER BY t2.x
$plan$) AS plan) p;

SELECT t2.x, sum(t1.x), count(*)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab2 t2 ON t1.x = t2.y
GROUP BY t2.x HAVING avg(t1.x) > 5 ORDER BY t2.x;

SELECT t2.x, sum(p.sx), sum(p.n), count(*) AS joined_groups
FROM eager_x p JOIN eager_agg_tab2 t2 ON p.x = t2.y
GROUP BY t2.x HAVING sum(p.sx) > 5*sum(p.n) ORDER BY t2.x;

-- Check with eager aggregation over join rel
-- full aggregation
SELECT plan ~ 'Append.*Finalize .*Aggregate.*Group Key: t1.x.*Join' AS leaf_final,
       plan ~ 'Join.*Partial HashAggregate.*PARTIAL sum.*Group Key: t2.x.*Join.*t2.x = t3.x' AS early_sum,
       plan ~ '(Partial HashAggregate.*Join.*){3}' AS all_leaves
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.x, sum(t2.y + t3.y)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab1 t2 ON t1.x = t2.x
  JOIN eager_agg_tab1 t3 ON t2.x = t3.x
GROUP BY t1.x ORDER BY t1.x
$plan$) AS plan) p;

SELECT t1.x, sum(t2.y + t3.y)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab1 t2 ON t1.x = t2.x
  JOIN eager_agg_tab1 t3 ON t2.x = t3.x
GROUP BY t1.x ORDER BY t1.x;

-- partial aggregation
SET enable_hashagg TO off;
SET max_parallel_workers_per_gather TO 0;

SELECT plan ~ 'Finalize GroupAggregate.*Group Key: t3.y.*Append' AS final_by_y,
       plan ~ 'Join.*Partial GroupAggregate.*Group Key: t2.x, t3.y.*Join' AS partial_by_x_y,
       plan ~ 'PARTIAL sum[(][(]t2.y [+] t3.y[)]' AS partial_sum
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t3.y, sum(t2.y + t3.y)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab1 t2 ON t1.x = t2.x
  JOIN eager_agg_tab1 t3 ON t2.x = t3.x
GROUP BY t3.y ORDER BY t3.y
$plan$) AS plan) p;

SELECT t3.y, sum(t2.y + t3.y)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab1 t2 ON t1.x = t2.x
  JOIN eager_agg_tab1 t3 ON t2.x = t3.x
GROUP BY t3.y ORDER BY t3.y;

-- partial aggregation with an extra grouping key needed by a non-equality
-- join clause
SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.x, sum(t1.y)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab1 t2 ON t1.x = t2.x AND t1.y < t2.y
GROUP BY t1.x ORDER BY t1.x
$plan$) ~ 'GroupAggregate.*Group Key: t1.x.*Join.*t1.x = t2.x.*Join Filter: [(]t1.y < t2.y[)]' AS key_and_filter;

SELECT t1.x, sum(t1.y)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab1 t2 ON t1.x = t2.x AND t1.y < t2.y
GROUP BY t1.x ORDER BY t1.x;

SELECT p.x, sum(p.sy), count(*) AS joined_groups
FROM (SELECT x, y, sum(y) AS sy FROM eager_agg_tab1 GROUP BY x,y) p
JOIN eager_agg_tab1 t2 ON p.x = t2.x AND p.y < t2.y
GROUP BY p.x ORDER BY p.x;

-- same, with the extra grouping key nullable by an outer join below
SELECT plan ~ 'Group Key: t1.x.*Join Filter: [(]COALESCE[(]t2.y, 0[)] < t3.y[)].*Left Join' AS null_extended_key,
       plan ~ 'Left Join.*t1.x = t2.x.*t1.y = t2.y' AS both_equalities
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.x, sum(t2.y)
  FROM eager_agg_tab1 t1
  LEFT JOIN eager_agg_tab1 t2 ON t1.x = t2.x AND t1.y = t2.y
  JOIN eager_agg_tab1 t3 ON t1.x = t3.x AND COALESCE(t2.y, 0) < t3.y
GROUP BY t1.x ORDER BY t1.x
$plan$) AS plan) p;

SELECT t1.x, sum(t2.y)
  FROM eager_agg_tab1 t1
  LEFT JOIN eager_agg_tab1 t2 ON t1.x = t2.x AND t1.y = t2.y
  JOIN eager_agg_tab1 t3 ON t1.x = t3.x AND COALESCE(t2.y, 0) < t3.y
GROUP BY t1.x ORDER BY t1.x;

-- Unlike the self join above, key 2 has no matching right-hand row.
WITH paired AS (
  SELECT l.x, r.y
  FROM (VALUES (1,1),(1,1),(2,4)) l(x,y)
  LEFT JOIN (VALUES (1,1),(1,1),(2,2)) r(x,y) ON l.x = r.x AND l.y = r.y
), limits(x,y) AS (VALUES (1,2),(1,3),(2,1),(2,0))
SELECT p.x, sum(p.y), count(*) AS matches
FROM paired p JOIN limits t ON p.x = t.x AND coalesce(p.y,0) < t.y
GROUP BY p.x ORDER BY p.x;
WITH paired AS (
  SELECT l.x, r.y, sum(r.y) AS sy, count(*) AS n
  FROM (VALUES (1,1),(1,1),(2,4)) l(x,y)
  LEFT JOIN (VALUES (1,1),(1,1),(2,2)) r(x,y) ON l.x = r.x AND l.y = r.y
  GROUP BY l.x,r.y
), limits(x,y) AS (VALUES (1,2),(1,3),(2,1),(2,0))
SELECT p.x, sum(p.sy), sum(p.n) AS matches, count(*) AS joined_groups
FROM paired p JOIN limits t ON p.x = t.x AND coalesce(p.y,0) < t.y
GROUP BY p.x ORDER BY p.x;

RESET enable_hashagg;
RESET max_parallel_workers_per_gather;

-- try that with GEQO too
SET geqo = on;
SET geqo_threshold = 2;

SELECT plan ~ 'Append.*Aggregate.*Group Key: t1.x.*Join.*Aggregate.*Join.*Aggregate.*Join' AS group_per_leaf,
       plan ~ '(t1.x = t2.y|t2.y = t1.x)' AS join_keys,
       plan ~ 'tab1_p1.*tab1_p2.*tab1_p3' AS all_leaves
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.x, sum(t1.y), count(*)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab2 t2 ON t1.x = t2.y
GROUP BY t1.x ORDER BY t1.x
$plan$) AS plan) p;

SELECT t1.x, sum(t1.y), count(*)
  FROM eager_agg_tab1 t1
  JOIN eager_agg_tab2 t2 ON t1.x = t2.y
GROUP BY t1.x ORDER BY t1.x;

SELECT p.x, sum(p.sy), sum(p.n), count(*) AS joined_groups
FROM eager_x p JOIN eager_agg_tab2 t2 ON p.x = t2.y
GROUP BY p.x ORDER BY p.x;

DROP VIEW eager_x;

RESET geqo;
RESET geqo_threshold;

DROP TABLE eager_agg_tab1;
DROP TABLE eager_agg_tab2;


--
-- Test with multi-level partitioning scheme
--
CREATE TABLE eager_agg_tab_ml(x int, y int) PARTITION BY RANGE(x);
CREATE TABLE eager_agg_tab_ml_p1 PARTITION OF eager_agg_tab_ml FOR VALUES FROM (0) TO (10);
CREATE TABLE eager_agg_tab_ml_p2 PARTITION OF eager_agg_tab_ml FOR VALUES FROM (10) TO (20) PARTITION BY RANGE(x);
CREATE TABLE eager_agg_tab_ml_p2_s1 PARTITION OF eager_agg_tab_ml_p2 FOR VALUES FROM (10) TO (15);
CREATE TABLE eager_agg_tab_ml_p2_s2 PARTITION OF eager_agg_tab_ml_p2 FOR VALUES FROM (15) TO (20);
CREATE TABLE eager_agg_tab_ml_p3 PARTITION OF eager_agg_tab_ml FOR VALUES FROM (20) TO (30) PARTITION BY RANGE(x);
CREATE TABLE eager_agg_tab_ml_p3_s1 PARTITION OF eager_agg_tab_ml_p3 FOR VALUES FROM (20) TO (25);
CREATE TABLE eager_agg_tab_ml_p3_s2 PARTITION OF eager_agg_tab_ml_p3 FOR VALUES FROM (25) TO (30);
INSERT INTO eager_agg_tab_ml SELECT i % 30, i % 30 FROM generate_series(1, 1000) i;

ANALYZE eager_agg_tab_ml;

-- When GROUP BY clause matches; full aggregation is performed for each
-- partition.
SELECT plan ~ 'Append.*Aggregate.*Group Key: t1.x.*Join' AS leaf_groups,
       plan ~ 'Cond: [(]t1.x = t2.x[)]' AS equijoin,
       plan ~ 'tab_ml_p1.*tab_ml_p2_s1.*tab_ml_p2_s2.*tab_ml_p3_s1.*tab_ml_p3_s2' AS all_leaves
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.x, sum(t2.y), count(*)
  FROM eager_agg_tab_ml t1
  JOIN eager_agg_tab_ml t2 ON t1.x = t2.x
GROUP BY t1.x ORDER BY t1.x
$plan$) AS plan) p;

SELECT t1.x, sum(t2.y), count(*)
  FROM eager_agg_tab_ml t1
  JOIN eager_agg_tab_ml t2 ON t1.x = t2.x
GROUP BY t1.x ORDER BY t1.x;

CREATE TEMP VIEW eager_ml_x AS
SELECT x, sum(y) AS sy, count(*) AS n FROM eager_agg_tab_ml GROUP BY x;

SELECT t1.x, sum(p.sy), sum(p.n), count(*) AS joined_groups
FROM eager_agg_tab_ml t1 JOIN eager_ml_x p ON t1.x = p.x
GROUP BY t1.x ORDER BY t1.x;

-- When GROUP BY clause does not match; partial aggregation is performed for
-- each partition.
SELECT plan ~ 'Finalize .*Aggregate.*Group Key: t1.y.*Append' AS global_merge,
       plan ~ 'Cond: [(]t1.x = t2.x[)]' AS equijoin,
       plan ~ 'tab_ml_p1.*tab_ml_p2_s1.*tab_ml_p2_s2.*tab_ml_p3_s1.*tab_ml_p3_s2' AS all_leaves
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.y, sum(t2.y), count(*)
  FROM eager_agg_tab_ml t1
  JOIN eager_agg_tab_ml t2 ON t1.x = t2.x
GROUP BY t1.y ORDER BY t1.y
$plan$) AS plan) p;

SELECT t1.y, sum(t2.y), count(*)
  FROM eager_agg_tab_ml t1
  JOIN eager_agg_tab_ml t2 ON t1.x = t2.x
GROUP BY t1.y ORDER BY t1.y;

-- One y now spans leaves in three separate top-level partitions.
BEGIN;
INSERT INTO eager_agg_tab_ml VALUES (1,50),(12,50),(25,50);
SELECT t1.y, sum(t2.y), count(*)
FROM eager_agg_tab_ml t1 JOIN eager_agg_tab_ml t2 ON t1.x = t2.x
WHERE t1.y = 50 GROUP BY t1.y;
SELECT t1.y, sum(p.sy), sum(p.n), count(*) AS joined_groups
FROM eager_agg_tab_ml t1 JOIN eager_ml_x p ON t1.x = p.x
WHERE t1.y = 50 GROUP BY t1.y;
ROLLBACK;

-- Check with eager aggregation over join rel
-- full aggregation
SELECT plan ~ 'Append.*Finalize .*Aggregate.*Group Key: t1.x.*Join' AS leaf_final,
       plan ~ 'Join.*Partial HashAggregate.*PARTIAL sum.*Group Key: t2.x.*Join.*t2.x = t3.x' AS early_sum,
       plan ~ '(Partial HashAggregate.*Join.*){5}' AS all_leaves
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.x, sum(t2.y + t3.y), count(*)
  FROM eager_agg_tab_ml t1
  JOIN eager_agg_tab_ml t2 ON t1.x = t2.x
  JOIN eager_agg_tab_ml t3 ON t2.x = t3.x
GROUP BY t1.x ORDER BY t1.x
$plan$) AS plan) p;

SELECT t1.x, sum(t2.y + t3.y), count(*)
  FROM eager_agg_tab_ml t1
  JOIN eager_agg_tab_ml t2 ON t1.x = t2.x
  JOIN eager_agg_tab_ml t3 ON t2.x = t3.x
GROUP BY t1.x ORDER BY t1.x;

-- partial aggregation
SELECT plan ~ 'Finalize HashAggregate.*Group Key: t3.y.*Append' AS final_by_y,
       plan ~ 'Join.*Partial HashAggregate.*Group Key: t2.x, t3.y.*Join' AS partial_by_x_y,
       plan ~ 'PARTIAL sum[(][(]t2.y [+] t3.y[)]' AS partial_sum
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t3.y, sum(t2.y + t3.y), count(*)
  FROM eager_agg_tab_ml t1
  JOIN eager_agg_tab_ml t2 ON t1.x = t2.x
  JOIN eager_agg_tab_ml t3 ON t2.x = t3.x
GROUP BY t3.y ORDER BY t3.y
$plan$) AS plan) p;

SELECT t3.y, sum(t2.y + t3.y), count(*)
  FROM eager_agg_tab_ml t1
  JOIN eager_agg_tab_ml t2 ON t1.x = t2.x
  JOIN eager_agg_tab_ml t3 ON t2.x = t3.x
GROUP BY t3.y ORDER BY t3.y;

-- try that with GEQO too
SET geqo = on;
SET geqo_threshold = 2;

SELECT plan ~ 'Append.*Aggregate.*Group Key: t1.x.*Join' AS leaf_groups,
       plan ~ 'Cond: [(]t1.x = t2.x[)]' AS equijoin,
       plan ~ 'tab_ml_p1.*tab_ml_p2_s1.*tab_ml_p2_s2.*tab_ml_p3_s1.*tab_ml_p3_s2' AS all_leaves
FROM (SELECT core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT t1.x, sum(t2.y), count(*)
  FROM eager_agg_tab_ml t1
  JOIN eager_agg_tab_ml t2 ON t1.x = t2.x
GROUP BY t1.x ORDER BY t1.x
$plan$) AS plan) p;

SELECT t1.x, sum(t2.y), count(*)
  FROM eager_agg_tab_ml t1
  JOIN eager_agg_tab_ml t2 ON t1.x = t2.x
GROUP BY t1.x ORDER BY t1.x;

SELECT t1.x, sum(p.sy), sum(p.n), count(*) AS joined_groups
FROM eager_agg_tab_ml t1 JOIN eager_ml_x p ON t1.x = p.x
GROUP BY t1.x ORDER BY t1.x;

DROP VIEW eager_ml_x;

RESET geqo;
RESET geqo_threshold;

DROP TABLE eager_agg_tab_ml;
