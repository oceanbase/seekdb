-- Perform tests on the Memoize node.

-- Retain the actual hit and miss counts for fixed-cardinality keys.
-- Memory sizes vary, but a reported allocation must be positive and
-- these small working sets should neither evict nor overflow.
create function check_memoize(query text, key_pattern text, hits int, misses int)
returns bool language plpgsql as $$
declare
  plan_text text;
begin
  plan_text := core_plan('explain (analyze, costs off, summary off, timing off, buffers off) ' || query);
  return plan_text ~ 'Nested Loop' and plan_text ~ 'Memoize [(]actual rows='
     and plan_text ~ ('Cache Key: [^\n]*' || key_pattern)
     and plan_text ~ ('Hits: ' || hits || ' +Misses: ' || misses || ' +')
     and plan_text ~ 'Overflows: 0( |$|\n)'
     and plan_text !~ 'Evictions: [1-9]'
     and (plan_text !~ 'Memory Usage:' or plan_text ~ 'Memory Usage: [1-9][0-9]*kB');
end;
$$;

-- Ensure we get a memoize node on the inner side of the nested loop
SET enable_hashjoin TO off;
SET enable_bitmapscan TO off;

SELECT check_memoize($query$
SELECT COUNT(*),AVG(t1.unique1) FROM tenk1 t1
INNER JOIN tenk1 t2 ON t1.unique1 = t2.twenty
WHERE t2.unique1 < 1000
$query$, 't2[.]twenty', 980, 20);

-- And check we get the expected results.
SELECT COUNT(*),AVG(t1.unique1) FROM tenk1 t1
INNER JOIN tenk1 t2 ON t1.unique1 = t2.twenty
WHERE t2.unique1 < 1000;

-- Try with LATERAL joins
SELECT check_memoize($query$
SELECT COUNT(*),AVG(t2.unique1) FROM tenk1 t1,
LATERAL (SELECT t2.unique1 FROM tenk1 t2
         WHERE t1.twenty = t2.unique1 OFFSET 0) t2
WHERE t1.unique1 < 1000
$query$, 't1[.]twenty', 980, 20);

-- And check we get the expected results.
SELECT COUNT(*),AVG(t2.unique1) FROM tenk1 t1,
LATERAL (SELECT t2.unique1 FROM tenk1 t2
         WHERE t1.twenty = t2.unique1 OFFSET 0) t2
WHERE t1.unique1 < 1000;

-- Try with LATERAL joins
SELECT check_memoize($query$
SELECT COUNT(*),AVG(t2.t1two) FROM tenk1 t1 LEFT JOIN
LATERAL (
    SELECT t1.two as t1two, * FROM tenk1 t2 WHERE t2.unique1 < 4 OFFSET 0
) t2
ON t1.two = t2.two
WHERE t1.unique1 < 10
$query$, 't1[.]two', 8, 2);

-- And check we get the expected results.
SELECT COUNT(*),AVG(t2.t1two) FROM tenk1 t1 LEFT JOIN
LATERAL (
    SELECT t1.two as t1two, * FROM tenk1 t2 WHERE t2.unique1 < 4 OFFSET 0
) t2
ON t1.two = t2.two
WHERE t1.unique1 < 10;

-- Try with LATERAL references within PlaceHolderVars
SELECT check_memoize($query$
SELECT COUNT(*), AVG(t1.twenty) FROM tenk1 t1 LEFT JOIN
LATERAL (SELECT t1.two+1 AS c1, t2.unique1 AS c2 FROM tenk1 t2) s ON TRUE
WHERE s.c1 = s.c2 AND t1.unique1 < 1000
$query$, 't1[.]two', 998, 2);

-- And check we get the expected results.
SELECT COUNT(*), AVG(t1.twenty) FROM tenk1 t1 LEFT JOIN
LATERAL (SELECT t1.two+1 AS c1, t2.unique1 AS c2 FROM tenk1 t2) s ON TRUE
WHERE s.c1 = s.c2 AND t1.unique1 < 1000;

-- Ensure we do not omit the cache keys from PlaceHolderVars
SELECT check_memoize($query$
SELECT COUNT(*), AVG(t1.twenty) FROM tenk1 t1 LEFT JOIN
LATERAL (SELECT t1.twenty AS c1, t2.unique1 AS c2, t2.two FROM tenk1 t2) s
ON t1.two = s.two
WHERE s.c1 = s.c2 AND t1.unique1 < 1000
$query$, 't1[.]twenty', 980, 20);

-- And check we get the expected results.
SELECT COUNT(*), AVG(t1.twenty) FROM tenk1 t1 LEFT JOIN
LATERAL (SELECT t1.twenty AS c1, t2.unique1 AS c2, t2.two FROM tenk1 t2) s
ON t1.two = s.two
WHERE s.c1 = s.c2 AND t1.unique1 < 1000;
-- Same lookup key, different join filter. The third probe must match again.
SELECT v.probe, s.c2
FROM (VALUES (1,2,0), (2,2,1), (3,2,0)) v(probe,twenty,two)
LEFT JOIN LATERAL (
  SELECT v.twenty AS c1, t.unique1 AS c2, t.two FROM tenk1 t WHERE t.unique1 < 4
) s ON v.two = s.two AND s.c1 = s.c2
ORDER BY v.probe;
SET enable_mergejoin TO off;

-- Test for varlena datatype with expr evaluation
CREATE TABLE expr_key (x numeric, t text);
INSERT INTO expr_key (x, t)
SELECT d1::numeric, d1::text FROM (
    SELECT round((d / pi())::numeric, 7) AS d1 FROM generate_series(1, 20) AS d
) t;

-- duplicate rows so we get some cache hits
INSERT INTO expr_key SELECT * FROM expr_key;

CREATE INDEX expr_key_idx_x_t ON expr_key (x, t);
VACUUM ANALYZE expr_key;

-- Check one cache miss and one hit per distinct value.
SELECT check_memoize($query$
SELECT * FROM expr_key t1 INNER JOIN expr_key t2
ON t1.x = t2.t::numeric AND t1.t::numeric = t2.x
$query$, 't1[.]x, [^\n]*t1[.]t', 20, 20);
SELECT count(*), count(DISTINCT t1.x) FROM expr_key t1 INNER JOIN expr_key t2
ON t1.x = t2.t::numeric AND t1.t::numeric = t2.x;

-- Different text representations map to the same numeric value.
INSERT INTO expr_key VALUES (42, '42'), (42, '42.0'), (42, '042'), (42, '42.0');
SELECT t1.t, count(*), count(DISTINCT t2.t) FROM expr_key t1 INNER JOIN expr_key t2
ON t1.x = t2.t::numeric AND t1.t::numeric = t2.x
WHERE t1.x = 42 GROUP BY t1.t ORDER BY t1.t;
DROP TABLE expr_key;

-- Restrict the cache budget and verify results under eviction or overflow.
SET work_mem TO '64kB';
SET hash_mem_multiplier TO 1.0;
select plan_text ~ 'Nested Loop [(]actual rows=1200[.]00 loops=1[)]' as all_matches,
       plan_text ~ '(unique1 = t2[.]thousand|thousand = t1[.]unique1)' as key_lookup
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
SELECT COUNT(*),AVG(t1.unique1) FROM tenk1 t1
INNER JOIN tenk1 t2 ON t1.unique1 = t2.thousand
WHERE t2.unique1 < 1200
$plan$) as plan_text) p;
SELECT COUNT(*),AVG(t1.unique1) FROM tenk1 t1
INNER JOIN tenk1 t2 ON t1.unique1 = t2.thousand
WHERE t2.unique1 < 1200;

-- Fix the driver with LATERAL so that all 1000 keys compete for 64kB.
select plan_text ~ 'Memoize' AND plan_text ~ 'Cache Key: t2[.]thousand' as cached,
       plan_text ~ 'Hits: [1-9]' AND plan_text ~ 'Misses: [1-9]' as reuse,
       (regexp_match(plan_text, 'Hits: ([0-9]+)'))[1]::int +
       (regexp_match(plan_text, 'Misses: ([0-9]+)'))[1]::int = 1200 as probes,
       plan_text ~ '(Evictions|Overflows): [1-9]' as under_pressure
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
SELECT COUNT(*), AVG(t1.unique1) FROM tenk1 t2,
LATERAL (SELECT t1.unique1 FROM tenk1 t1 WHERE t1.unique1 = t2.thousand OFFSET 0) t1
WHERE t2.unique1 < 1200
$plan$) as plan_text) p;
SELECT COUNT(*), AVG(t1.unique1) FROM tenk1 t2,
LATERAL (SELECT t1.unique1 FROM tenk1 t1 WHERE t1.unique1 = t2.thousand OFFSET 0) t1
WHERE t2.unique1 < 1200;

CREATE TABLE flt (f float);
CREATE INDEX flt_f_idx ON flt (f);
INSERT INTO flt VALUES('-0.0'::float),('+0.0'::float);
ANALYZE flt;

SET enable_seqscan TO off;
SET enable_material TO off;

-- Compare signed zeros using =.
select plan_text ~ 'Nested Loop [(]actual rows=4[.]00 loops=1[)]' as all_four,
       plan_text ~ '(f1[.]f = (f2[.])?f|(f2[.])?f = f1[.]f)' as zero_comparison
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
SELECT * FROM flt f1 INNER JOIN flt f2 ON f1.f = f2.f
$plan$) as plan_text) p;

-- Compare signed zeros using >=.
select plan_text ~ 'Nested Loop [(]actual rows=4[.]00 loops=1[)]' as all_four,
       plan_text ~ '(f1[.]f >= (f2[.])?f|(f2[.])?f <= f1[.]f)' as zero_comparison
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
SELECT * FROM flt f1 INNER JOIN flt f2 ON f1.f >= f2.f
$plan$) as plan_text) p;
-- Repeated bit patterns must retain their signs when projected. Equality
-- treats signed zeros as equal, while a lateral result can depend on the sign.
INSERT INTO flt SELECT * FROM flt;
ANALYZE flt;
SELECT f1.f::text, f2.f::text, count(*) FROM flt f1 JOIN flt f2 ON f1.f = f2.f
GROUP BY 1,2 ORDER BY 1,2;
SELECT f1.f::text, s.sign, count(*) FROM flt f1,
LATERAL (SELECT f1.f::text AS sign FROM flt f2 WHERE f1.f >= f2.f OFFSET 0) s
GROUP BY 1,2 ORDER BY 1,2;
DROP TABLE flt;

-- Check parameterized range scans on a fixed-width and a varlena type.
CREATE TABLE strtest (n name, t text);
CREATE INDEX strtest_n_idx ON strtest (n);
CREATE INDEX strtest_t_idx ON strtest (t);
INSERT INTO strtest VALUES('one','one'),('two','two'),('three',repeat(fipshash('three'),100));
-- duplicate rows so we get some cache hits
INSERT INTO strtest SELECT * FROM strtest;
ANALYZE strtest;

-- Test the parameterized range on n.
select plan_text ~ 'Nested Loop [(]actual rows=24[.]00 loops=1[)]' as all_pairs,
       plan_text ~ '(s1[.]n >= (s2[.])?n|(s2[.])?n <= s1[.]n)' as range_lookup
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
SELECT * FROM strtest s1 INNER JOIN strtest s2 ON s1.n >= s2.n
$plan$) as plan_text) p;
SELECT s1.n, s2.n, length(s2.t), fipshash(s2.t), count(*)
FROM strtest s1,
LATERAL (SELECT * FROM strtest s2 WHERE s1.n >= s2.n OFFSET 0) s2
GROUP BY 1,2,3,4 ORDER BY 1,2,3,4;

-- Test the parameterized range on t.
select plan_text ~ 'Nested Loop [(]actual rows=24[.]00 loops=1[)]' as all_pairs,
       plan_text ~ '(s1[.]t >= (s2[.])?t|(s2[.])?t <= s1[.]t)' as range_lookup
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
SELECT * FROM strtest s1 INNER JOIN strtest s2 ON s1.t >= s2.t
$plan$) as plan_text) p;
SELECT s1.n, s2.n, length(s2.t), fipshash(s2.t), count(*)
FROM strtest s1,
LATERAL (SELECT * FROM strtest s2 WHERE s1.t >= s2.t OFFSET 0) s2
GROUP BY 1,2,3,4 ORDER BY 1,2,3,4;

DROP TABLE strtest;

-- Ensure memoize works with partitionwise join
SET enable_partitionwise_join TO on;

CREATE TABLE prt (a int) PARTITION BY RANGE(a);
CREATE TABLE prt_p1 PARTITION OF prt FOR VALUES FROM (0) TO (10);
CREATE TABLE prt_p2 PARTITION OF prt FOR VALUES FROM (10) TO (20);
INSERT INTO prt VALUES (0), (0), (0), (0);
INSERT INTO prt VALUES (10), (10), (10), (10);
CREATE INDEX iprt_p1_a ON prt_p1 (a);
CREATE INDEX iprt_p2_a ON prt_p2 (a);
ANALYZE prt;

select plan_text ~ 'Append [(]actual rows=32[.]00' OR plan_text ~ 'Nested Loop [(]actual rows=32[.]00' as all_pairs,
       plan_text ~ 'prt_p1' AND plan_text ~ 'prt_p2' as both_partitions
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
SELECT * FROM prt t1 INNER JOIN prt t2 ON t1.a = t2.a
$plan$) as plan_text) p;
SELECT t1.a, t2.a, count(*) FROM prt t1 INNER JOIN prt t2 ON t1.a = t2.a
GROUP BY 1,2 ORDER BY 1,2;

-- Parameterize each partition separately and observe both caches.
select regexp_count(plan_text, 'Memoize [(]actual rows=4[.]00 loops=4[)]') = 2 as two_caches,
       regexp_count(plan_text, 'Hits: 3 +Misses: 1 +') = 2 as both_reused
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
SELECT * FROM prt_p1 t1, LATERAL (SELECT * FROM prt_p1 t2 WHERE t1.a = t2.a OFFSET 0) t2
UNION ALL
SELECT * FROM prt_p2 t1, LATERAL (SELECT * FROM prt_p2 t2 WHERE t1.a = t2.a OFFSET 0) t2
$plan$) as plan_text) p;

-- Ensure memoize works with parameterized union-all Append path
SET enable_partitionwise_join TO off;

select plan_text ~ 'Nested Loop [(]actual rows=16[.]00' as all_pairs,
       plan_text ~ 'Append' AND plan_text ~ 'prt_p1' AND plan_text ~ 'prt_p2' as both_branches
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
SELECT * FROM prt_p1 t1 INNER JOIN
(SELECT * FROM prt_p1 UNION ALL SELECT * FROM prt_p2) t2
ON t1.a = t2.a
$plan$) as plan_text) p;
SELECT s.branch, count(*) FROM prt_p1 t1,
LATERAL (SELECT 1 AS branch FROM prt_p1 WHERE t1.a = a
         UNION ALL SELECT 2 FROM prt_p2 WHERE t1.a = a OFFSET 0) s
GROUP BY s.branch ORDER BY s.branch;

DROP TABLE prt;

RESET enable_partitionwise_join;

-- Exercise Memoize code that flushes the cache when a parameter changes which
-- is not part of the cache key.

select plan_text ~ 'SubPlan' AND plan_text ~ 't0[.]ten' AND plan_text ~ 't0[.]two' as both_parameters,
       plan_text ~ 'hundred = t1[.]unique1|unique1 = t2[.]hundred' as lookup_key
from (select core_plan($plan$explain (costs off)
SELECT unique1 FROM tenk1 t0
WHERE unique1 < 3
  AND EXISTS (
	SELECT 1 FROM tenk1 t1
	INNER JOIN tenk1 t2 ON t1.unique1 = t2.hundred
	WHERE t0.ten = t1.twenty AND t0.two <> t2.four OFFSET 0)
$plan$) as plan_text) p;

-- Ensure the above query returns the correct result
SELECT unique1 FROM tenk1 t0
WHERE unique1 < 3
  AND EXISTS (
	SELECT 1 FROM tenk1 t1
	INNER JOIN tenk1 t2 ON t1.unique1 = t2.hundred
	WHERE t0.ten = t1.twenty AND t0.two <> t2.four OFFSET 0);

-- Ensure a Param which is buried inside a larger cache key expression is made
-- a cache key by itself too.

select plan_text ~ 't2[.]hundred [+] t0[.]ten' as computed_key,
       plan_text ~ 'twenty = t0[.]ten' as additional_filter
from (select core_plan($plan$explain (costs off)
SELECT sum(c) FROM (
  SELECT (SELECT count(*) FROM tenk1 t1
          INNER JOIN tenk1 t2 ON t1.unique1 = t2.hundred + t0.ten
          WHERE t1.twenty = t0.ten) AS c
  FROM tenk1 t0 WHERE t0.unique1 < 2) s
$plan$) as plan_text) p;

-- Ensure the above query returns the correct result
SELECT sum(c) FROM (
  SELECT (SELECT count(*) FROM tenk1 t1
          INNER JOIN tenk1 t2 ON t1.unique1 = t2.hundred + t0.ten
          WHERE t1.twenty = t0.ten) AS c
  FROM tenk1 t0 WHERE t0.unique1 < 2) s;

-- Ensure an initplan's output Param isn't made a cache key, as that would run
-- the initplan where it's not needed.

select plan_text ~ 'COALESCE[(]t2[.]twenty, [(]InitPlan' as lazy_default
from (select core_plan($plan$explain (costs off)
SELECT count(*) FROM tenk1 t1 INNER JOIN tenk1 t2
  ON t1.unique1 = COALESCE(t2.twenty, (SELECT 1 / unique1 FROM tenk1 WHERE unique1 = 0))
$plan$) as plan_text) p;

-- Ensure the above query doesn't run the initplan
SELECT count(*) FROM tenk1 t1 INNER JOIN tenk1 t2
  ON t1.unique1 = COALESCE(t2.twenty, (SELECT 1 / unique1 FROM tenk1 WHERE unique1 = 0));

-- Ensure a SubPlan's output Param isn't made a cache key, as it has no value
-- outside the SubPlan.

select plan_text ~ 'CASE WHEN' AND plan_text ~ 'ALL ' AND plan_text ~ 'THEN t2[.]twenty' as conditional_key
from (select core_plan($plan$explain (costs off)
SELECT count(*) FROM tenk1 t1 INNER JOIN tenk1 t2
  ON t1.unique1 = CASE WHEN t2.twenty < ALL (SELECT 10000) THEN t2.twenty END
$plan$) as plan_text) p;

-- Ensure the above query returns the correct result
SELECT count(*) FROM tenk1 t1 INNER JOIN tenk1 t2
  ON t1.unique1 = CASE WHEN t2.twenty < ALL (SELECT 10000) THEN t2.twenty END;
-- Both a NULL key and an empty inner result must be reusable. Keep the
-- simple lookups separate from the initplan and subplan checks above.
CREATE TABLE cache_probe(k int);
INSERT INTO cache_probe
SELECT CASE WHEN i % 3 = 0 THEN NULL ELSE i % 3 END FROM generate_series(1,30) g(i);
ANALYZE cache_probe;
SELECT check_memoize($query$
SELECT d.k, s.unique1 FROM cache_probe d,
LATERAL (SELECT unique1 FROM tenk1 WHERE unique1 = COALESCE(d.k, 7) OFFSET 0) s
$query$, 'd[.]k', 27, 3);
SELECT d.k, s.unique1, count(*) FROM cache_probe d,
LATERAL (SELECT unique1 FROM tenk1 WHERE unique1 = COALESCE(d.k, 7) OFFSET 0) s
GROUP BY 1,2 ORDER BY 1,2;
SELECT check_memoize($query$
SELECT d.k, s.unique1 FROM cache_probe d,
LATERAL (SELECT unique1 FROM tenk1 WHERE unique1 = CASE WHEN d.k < 2 THEN d.k END OFFSET 0) s
$query$, 'd[.]k', 27, 3);
SELECT d.k, s.unique1, count(*) FROM cache_probe d,
LATERAL (SELECT unique1 FROM tenk1 WHERE unique1 = CASE WHEN d.k < 2 THEN d.k END OFFSET 0) s
GROUP BY 1,2 ORDER BY 1,2;
DROP TABLE cache_probe;

-- Probe the same key before and after an outer parameter change. The sum
-- stays at 2, but the twenty filter matches only one of the parameter sets.
-- Include repeated and NULL CASE results and exercise both COALESCE arms.
SELECT $$
  SELECT v.probe, s.matched, s.fallback, s.conditional
  FROM (VALUES (1,0,2,0,2), (2,1,1,0,2), (3,0,2,0,2),
               (4,0,2,0,NULL::int), (5,0,2,0,10000), (6,0,2,1,2)) v(probe,hundred,ten,two,k)
  LEFT JOIN LATERAL (
    SELECT t.unique1 AS matched, COALESCE(v.k, (SELECT 7)) AS fallback,
           CASE WHEN v.k < ALL (SELECT 10000) THEN v.k END AS conditional
    FROM tenk1 t WHERE t.unique1 = v.hundred + v.ten AND t.twenty = v.ten
      AND t.two = v.two OFFSET 0
  ) s ON TRUE
  ORDER BY v.probe
$$ AS param_probe \gset
:param_probe;
SET enable_memoize TO off;
:param_probe;
RESET enable_memoize;
RESET enable_seqscan;
RESET enable_material;
RESET enable_mergejoin;
RESET work_mem;
RESET hash_mem_multiplier;
RESET enable_bitmapscan;
RESET enable_hashjoin;

-- Test parallel plans with Memoize
SET min_parallel_table_scan_size TO 0;
SET parallel_setup_cost TO 0;
SET parallel_tuple_cost TO 0;
SET max_parallel_workers_per_gather TO 2;

select plan_text ~ 'Nested Loop' AND plan_text ~ 'unique1 = t1[.]twenty' as key_lookup
from (select core_plan($plan$explain (costs off)
SELECT COUNT(*),AVG(t2.unique1) FROM tenk1 t1,
LATERAL (SELECT t2.unique1 FROM tenk1 t2 WHERE t1.twenty = t2.unique1) t2
WHERE t1.unique1 < 1000
$plan$) as plan_text) p;

-- Check the result with parallel execution enabled.
SELECT COUNT(*),AVG(t2.unique1) FROM tenk1 t1,
LATERAL (SELECT t2.unique1 FROM tenk1 t2 WHERE t1.twenty = t2.unique1) t2
WHERE t1.unique1 < 1000;

-- With the same worker settings, keep the parameterized lookup intact.
-- Compare the aggregate with the serial result above.
SELECT COUNT(*),AVG(t2.unique1) FROM tenk1 t1,
LATERAL (SELECT t2.unique1 FROM tenk1 t2 WHERE t1.twenty = t2.unique1 OFFSET 0) t2
WHERE t1.unique1 < 1000;

RESET max_parallel_workers_per_gather;
RESET parallel_tuple_cost;
RESET parallel_setup_cost;
RESET min_parallel_table_scan_size;

-- Ensure memoize works for ANTI joins
CREATE TABLE tab_anti (a int, b boolean);
INSERT INTO tab_anti SELECT i%3, false FROM generate_series(1,100)i;
ANALYZE tab_anti;

-- Ensure we get a Memoize plan for ANTI join
SELECT check_memoize($query$
SELECT COUNT(*) FROM tab_anti t1 LEFT JOIN
LATERAL (SELECT DISTINCT ON (a) a, b, t1.a AS x FROM tab_anti t2) t2
ON t1.a+1 = t2.a
WHERE t2.a IS NULL
$query$, 't1[.]a', 97, 3);

-- And check we get the expected results.
SELECT COUNT(*) FROM tab_anti t1 LEFT JOIN
LATERAL (SELECT DISTINCT ON (a) a, b, t1.a AS x FROM tab_anti t2) t2
ON t1.a+1 = t2.a
WHERE t2.a IS NULL;

select plan_text !~ 'Memoize' as no_partial_cache,
       plan_text ~ 't2[.]a > 1' as inner_filter
from (select core_plan($plan$explain (costs off)
SELECT * FROM tab_anti t1 WHERE t1.a IN
 (SELECT a FROM tab_anti t2 WHERE t2.b IN
  (SELECT t1.b FROM tab_anti t3 WHERE t2.a > 1 OFFSET 0))
$plan$) as plan_text) p;
SELECT count(*) FROM tab_anti t1 WHERE t1.a IN
 (SELECT a FROM tab_anti t2 WHERE t2.b IN
  (SELECT t1.b FROM tab_anti t3 WHERE t2.a > 1 OFFSET 0));

-- Early success for a repeated key must not truncate the next probe's input.
-- Probe 1 stops at the first false. Probe 2 needs the last row for that key.
INSERT INTO tab_anti VALUES (2, true);
SELECT v.probe FROM (VALUES (1,2,false), (2,2,true), (3,2,false), (4,2,NULL::bool)) v(probe,a,b)
WHERE EXISTS (SELECT 1 FROM LATERAL
              (SELECT b FROM tab_anti t WHERE t.a = v.a ORDER BY b OFFSET 0) s
              WHERE s.b = v.b OFFSET 0)
ORDER BY v.probe;

DROP FUNCTION check_memoize(text, text, int, int);
DROP TABLE tab_anti;
