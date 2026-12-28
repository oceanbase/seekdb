--
-- grouping sets
--

-- test data sources

create temp view gstest1(a,b,v)
  as values (1,1,10),(1,1,11),(1,2,12),(1,2,13),(1,3,14),
            (2,3,15),
            (3,3,16),(3,4,17),
            (4,1,18),(4,1,19);

create temp table gstest2 (a integer, b integer, c integer, d integer,
                           e integer, f integer, g integer, h integer);
copy gstest2 from stdin;
1	1	1	1	1	1	1	1
1	1	1	1	1	1	1	2
1	1	1	1	1	1	2	2
1	1	1	1	1	2	2	2
1	1	1	1	2	2	2	2
1	1	1	2	2	2	2	2
1	1	2	2	2	2	2	2
1	2	2	2	2	2	2	2
2	2	2	2	2	2	2	2
\.

create temp table gstest3 (a integer, b integer, c integer, d integer);
copy gstest3 from stdin;
1	1	1	1
2	2	2	2
\.
alter table gstest3 add primary key (a);

create temp table gstest4(id integer, v integer,
                          unhashable_col bit(4), unsortable_col xid);
insert into gstest4
values (1,1,b'0000','1'), (2,2,b'0001','1'),
       (3,4,b'0010','2'), (4,8,b'0011','2'),
       (5,16,b'0000','2'), (6,32,b'0001','2'),
       (7,64,b'0010','1'), (8,128,b'0011','1');

create temp table gstest_empty (a integer, b integer, v integer);

create function gstest_data(v integer, out a integer, out b integer)
  returns setof record
  as $f$
    begin
      return query select v, i from generate_series(1,3) i;
    end;
  $f$ language plpgsql;

-- basic functionality

set enable_hashagg = false;  -- test hashing explicitly later

-- simple rollup with multiple plain aggregates, with and without ordering
-- (and with ordering differing from grouping)

select * from (select a, b, grouping(a,b), sum(v), count(*), max(v)
  from gstest1 group by rollup (a,b)) as grouped order by 1, 2, 3;
select a, b, grouping(a,b), sum(v), count(*), max(v)
  from gstest1 group by rollup (a,b) order by a,b;
select a, b, grouping(a,b), sum(v), count(*), max(v)
  from gstest1 group by rollup (a,b) order by b desc, a;
select a, b, grouping(a,b), sum(v), count(*), max(v)
  from gstest1 group by rollup (a,b) order by coalesce(a,0)+coalesce(b,0), a, b;

-- various types of ordered aggs
select a, b, grouping(a,b),
       array_agg(v order by v),
       string_agg(v::text, ':' order by v desc),
       percentile_disc(0.5) within group (order by v),
       rank(1,2,12) within group (order by a,b,v)
  from gstest1 group by rollup (a,b) order by a,b;

-- test usage of grouped columns in direct args of aggs
select grouping(a), a, array_agg(b),
       rank(a) within group (order by b nulls first),
       rank(a) within group (order by b nulls last)
  from (values (1,1),(1,4),(1,5),(3,1),(3,2)) v(a,b)
 group by rollup (a) order by a;

-- nesting with window functions
select a, b, sum(c), sum(sum(c)) over (order by a,b) as rsum
  from gstest2 group by rollup (a,b) order by rsum, a, b;

-- nesting with grouping sets
select sum(c) from gstest2
  group by grouping sets((), grouping sets((), grouping sets(())))
  order by 1 desc;
select sum(c) from gstest2
  group by grouping sets((), grouping sets((), grouping sets(((a, b)))))
  order by 1 desc;
select sum(c) from gstest2
  group by grouping sets(grouping sets(rollup(c), grouping sets(cube(c))))
  order by 1 desc;
select sum(c) from gstest2
  group by grouping sets(a, grouping sets(a, cube(b)))
  order by 1 desc;
select sum(c) from gstest2
  group by grouping sets(grouping sets((a, (b))))
  order by 1 desc;
select sum(c) from gstest2
  group by grouping sets(grouping sets((a, b)))
  order by 1 desc;
select sum(c) from gstest2
  group by grouping sets(grouping sets(a, grouping sets(a), a))
  order by 1 desc;
select sum(c) from gstest2
  group by grouping sets(grouping sets(a, grouping sets(a, grouping sets(a), ((a)), a, grouping sets(a), (a)), a))
  order by 1 desc;
select sum(c) from gstest2
  group by grouping sets((a,(a,b)), grouping sets((a,(a,b)),a))
  order by 1 desc;

-- empty input: first is 0 rows, second 1, third 3 etc.
select a, b, sum(v), count(*) from gstest_empty group by grouping sets ((a,b),a);
select a, b, sum(v), count(*) from gstest_empty group by grouping sets ((a,b),());
select a, b, sum(v), count(*) from gstest_empty group by grouping sets ((a,b),(),(),());
select sum(v), count(*) from gstest_empty group by grouping sets ((),(),());

-- empty input with joins tests some important code paths
select t1.a, t2.b, sum(t1.v), count(*) from gstest_empty t1, gstest_empty t2
 group by grouping sets ((t1.a,t2.b),());

-- simple joins, var resolution, GROUPING on join vars
select t1.a, t2.b, grouping(t1.a, t2.b), sum(t1.v), max(t2.a)
  from gstest1 t1, gstest2 t2
 group by grouping sets ((t1.a, t2.b), ());

select t1.a, t2.b, grouping(t1.a, t2.b), sum(t1.v), max(t2.a)
  from gstest1 t1 join gstest2 t2 on (t1.a=t2.a)
 group by grouping sets ((t1.a, t2.b), ());

select a, b, grouping(a, b), sum(t1.v), max(t2.c)
  from gstest1 t1 join gstest2 t2 using (a,b)
 group by grouping sets ((a, b), ());

select a, b, grouping(a, b), sum(t1.v), max(t2.c)
  from gstest1 t1 full join gstest2 t2 using (a,b)
 group by grouping sets ((a, b), ());

-- references in subqueries should work too
select (select a),
       (select b),
       (select grouping(a, b)),
       (select sum(t1.v)),
       (select max(t2.c))
  from gstest1 t1 full join gstest2 t2 using (a,b)
 group by grouping sets ((a, b), ());

-- check that functionally dependent cols are not nulled
select a, d, grouping(a,b,c)
  from gstest3
 group by grouping sets ((a,b), (a,c));

-- check that distinct grouping columns are kept separate
-- even if they are equal()
SELECT core_plan($plan$
explain (costs off)
select g as alias1, g as alias2
  from generate_series(1,3) g
 group by alias1, rollup(alias2) order by 1, 2
$plan$) ~ 'GroupAggregate.*Group Key: g, g.*Group Key: g.*Function Scan on generate_series' AS detail_and_subtotal;

select g as alias1, g as alias2
  from generate_series(1,3) g
 group by alias1, rollup(alias2) order by 1, 2;

-- check that pulled-up subquery outputs still go to null when appropriate
select four, x
  from (select four, ten, 'foo'::text as x from tenk1) as t
  group by grouping sets (four, x)
  having x = 'foo';

select four, x || 'x'
  from (select four, ten, 'foo'::text as x from tenk1) as t
  group by grouping sets (four, x)
  order by four;

select (x+y)*1, sum(z)
 from (select 1 as x, 2 as y, 3 as z) s
 group by grouping sets (x+y, x);

select x, not x as not_x, q2 from
  (select *, q1 = 1 as x from int8_tbl i1) as t
  group by grouping sets(x, q2)
  order by x, q2;

select x, y
  from (select four as x, four as y from tenk1) as t
  group by grouping sets (x, y)
  having y is null
  order by 1, 2;

select x, y || 'y'
  from (select four as x, four as y from tenk1) as t
  group by grouping sets (x, y)
  order by 1, 2;

-- check that operands wrapped in PlaceHolderVars are capable of index matching
begin;

set local enable_bitmapscan = off;

SELECT plan ~ '(Group|Hash) Key: [(]*(tenk1.unique1|t.x)' AS left_key,
       plan ~ '(Group|Hash) Key: (tenk1.unique2|t.y|t1.unique2)' AS right_key,
       plan ~ 'Aggregate.*(Index Cond|Filter): [(]*(unique1|t.x|t1.unique1) = 1[)]' AS filters_before_group
FROM (SELECT core_plan($plan$
explain (costs off)
select x, y
  from (select unique1 as x, unique2 as y from tenk1) as t
  where x = 1
  group by grouping sets (x, y)
  order by 1, 2
$plan$) AS plan) p;

select x, y
  from (select unique1 as x, unique2 as y from tenk1) as t
  where x = 1
  group by grouping sets (x, y)
  order by 1, 2;

-- Use the unwrapped column as an indexable control.
SELECT core_plan($plan$
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
SELECT unique1, unique2 FROM tenk1 WHERE unique1 = 1
$plan$) ~ 'Index Scan using tenk1_unique1.*rows=1[.]00 loops=1.*Index Cond: [(]unique1 = 1' AS indexed_lookup;
SELECT unique1, unique2 FROM tenk1 WHERE unique1 = 1
GROUP BY GROUPING SETS (unique1, unique2) ORDER BY 1, 2;

SELECT plan ~ '(Group|Hash) Key: [(]*(tenk1.unique1[)]::oid|t.x)' AS left_key,
       plan ~ '(Group|Hash) Key: (tenk1.unique2|t.y|t1.unique2)' AS right_key,
       plan ~ 'Aggregate.*(Index Cond|Filter): [(]*(unique1|t.x|t1.unique1)[)]::(oid[)]::)?integer = 1[)]' AS filters_before_group
FROM (SELECT core_plan($plan$
explain (costs off)
select x, y
  from (select unique1::oid as x, unique2 as y from tenk1) as t
  where x::integer = 1
  group by grouping sets (x, y)
  order by 1, 2
$plan$) AS plan) p;

select x, y
  from (select unique1::oid as x, unique2 as y from tenk1) as t
  where x::integer = 1
  group by grouping sets (x, y)
  order by 1, 2;

-- The cast must preserve both endpoints and the grouping column's type.
SELECT x, pg_typeof(x), y, grouping(x, y)
FROM (SELECT unique1::oid AS x, unique2 AS y FROM tenk1) t
WHERE x::integer IN (0, 1, 9999)
GROUP BY GROUPING SETS (x, y) ORDER BY 1, 3;
SELECT unique1::oid, unique2 FROM tenk1
WHERE unique1 IN (0, 1, 9999)
GROUP BY GROUPING SETS (unique1, unique2) ORDER BY 1, 2;

SELECT plan ~ '(Group|Hash) Key: [(]*t1.unique1' AS left_key,
       plan ~ '(Group|Hash) Key: (tenk1.unique2|t.y|t1.unique2)' AS right_key,
       plan ~ 'Aggregate.*(Index Cond|Filter): [(]*(unique1|t.x|t1.unique1) = 1[)]' AS filters_before_group
FROM (SELECT core_plan($plan$
explain (costs off)
select x, y
  from (select t1.unique1 as x, t1.unique2 as y from tenk1 t1, tenk1 t2) as t
  where x = 1
  group by grouping sets (x, y)
  order by 1, 2
$plan$) AS plan) p;

select x, y
  from (select t1.unique1 as x, t1.unique2 as y from tenk1 t1, tenk1 t2) as t
  where x = 1
  group by grouping sets (x, y)
  order by 1, 2;

-- A single match on t1 contributes once for every t2 row.
SELECT t1.unique1, t1.unique2, count(*)
FROM tenk1 t1 CROSS JOIN tenk1 t2
WHERE t1.unique1 = 1
GROUP BY GROUPING SETS (t1.unique1, t1.unique2) ORDER BY 1, 2;

rollback;

-- check qual push-down rules for a subquery with grouping sets
SELECT core_plan($plan$
explain (verbose, costs off)
select * from (
  select 1 as x, q1, sum(q2)
  from int8_tbl i1
  group by grouping sets(1, 2)
) ss
where x = 1 and q1 = 123
$plan$) ~ 'Filter: .*ss.x = 1[)] AND [(]ss.q1 = 123.*GroupAggregate.*Group Key: [(]1[)].*Group Key: i1.q1' AS filter_after_groups;

select * from (
  select 1 as x, q1, sum(q2)
  from int8_tbl i1
  group by grouping sets(1, 2)
) ss
where x = 1 and q1 = 123;

-- check handling of pulled-up SubPlan in GROUPING() argument (bug #17479)
SELECT plan ~ 'GROUPING[(][(](Sub|Init)Plan expr_' AS grouping_bit,
       plan ~ 'GroupAggregate.*Group Key: [(]+(Sub|Init)Plan .*Scan on public.int8_tbl i1.*Output: i1.q1' AS subquery_key
FROM (SELECT core_plan($plan$
explain (verbose, costs off)
select grouping(ss.x)
from int8_tbl i1
cross join lateral (select (select i1.q1) as x) ss
group by ss.x
$plan$) AS plan) p;

select grouping(ss.x)
from int8_tbl i1
cross join lateral (select (select i1.q1) as x) ss
group by ss.x;

SELECT plan ~ 'GROUPING[(][(](Sub|Init)Plan expr_' AS grouping_bit,
       plan ~ 'GroupAggregate.*Group Key: [(]+(Sub|Init)Plan .*Scan on public.int8_tbl i1.*Output: i1.q1' AS subquery_key
FROM (SELECT core_plan($plan$
explain (verbose, costs off)
select (select grouping(ss.x))
from int8_tbl i1
cross join lateral (select (select i1.q1) as x) ss
group by ss.x
$plan$) AS plan) p;

select (select grouping(ss.x))
from int8_tbl i1
cross join lateral (select (select i1.q1) as x) ss
group by ss.x;

-- Bind the scalar grouping key directly to the outer row.
SELECT (SELECT i1.q1) AS x, grouping((SELECT i1.q1)), count(*)
FROM int8_tbl i1 GROUP BY ROLLUP((SELECT i1.q1)) ORDER BY 1;

-- simple rescan tests

select a, b, sum(v.x)
  from (values (1),(2)) v(x), gstest_data(v.x)
 group by rollup (a,b) order by 1, 2;

select *
  from (values (1),(2)) v(x),
       lateral (select a, b, sum(v.x) from gstest_data(v.x) group by rollup (a,b)) s;

-- min max optimization should still work with GROUP BY ()
explain (costs off)
  select min(unique1) from tenk1 GROUP BY ();

-- Views with GROUPING SET queries
CREATE VIEW gstest_view AS select a, b, grouping(a,b), sum(c), count(*), max(c)
  from gstest2 group by rollup ((a,b,c),(c,d));

select pg_get_viewdef('gstest_view'::regclass, true);

-- Nested queries with 3 or more levels of nesting
select(select (select grouping(a,b) from (values (1)) v2(c)) from (values (1,2)) v1(a,b) group by (a,b)) from (values(6,7)) v3(e,f) GROUP BY ROLLUP(e,f);
select(select (select grouping(e,f) from (values (1)) v2(c)) from (values (1,2)) v1(a,b) group by (a,b)) from (values(6,7)) v3(e,f) GROUP BY ROLLUP(e,f);
select(select (select grouping(c) from (values (1)) v2(c) GROUP BY c) from (values (1,2)) v1(a,b) group by (a,b)) from (values(6,7)) v3(e,f) GROUP BY ROLLUP(e,f);

-- Combinations of operations
select a, b, c, d from gstest2 group by rollup(a,b),grouping sets(c,d) order by 1, 2, 3, 4;
select a, b from (values (1,2),(2,3)) v(a,b) group by a,b, grouping sets(a);

-- Tests for chained aggregates
select a, b, grouping(a,b), sum(v), count(*), max(v)
  from gstest1 group by grouping sets ((a,b),(a+1,b+1),(a+2,b+2)) order by 3,6;
select(select (select grouping(a,b) from (values (1)) v2(c)) from (values (1,2)) v1(a,b) group by (a,b)) from (values(6,7)) v3(e,f) GROUP BY ROLLUP((e+1),(f+1));
select(select (select grouping(a,b) from (values (1)) v2(c)) from (values (1,2)) v1(a,b) group by (a,b)) from (values(6,7)) v3(e,f) GROUP BY CUBE((e+1),(f+1)) ORDER BY (e+1),(f+1);
select a, b, sum(c), sum(sum(c)) over (order by a,b) as rsum
  from gstest2 group by cube (a,b) order by rsum, a, b;
select a, b, sum(c) from (values (1,1,10),(1,1,11),(1,2,12),(1,2,13),(1,3,14),(2,3,15),(3,3,16),(3,4,17),(4,1,18),(4,1,19)) v(a,b,c) group by rollup (a,b) order by 1, 2;
select a, b, sum(v.x)
  from (values (1),(2)) v(x), gstest_data(v.x)
 group by cube (a,b) order by a,b;

-- Test reordering of grouping sets
SELECT plan ~ 'Sort Key: .*column3, .*column2, .*column1.*GroupAggregate' AS v_b_a_order,
       plan ~ 'Group Key: .*column3.*Group Key: .*column3.*Values Scan' AS subtotal
FROM (SELECT core_plan($plan$
explain (costs off)
select * from gstest1 group by grouping sets((a,b,v),(v)) order by v,b,a
$plan$) AS plan) p;
select * from gstest1 group by grouping sets((a,b,v),(v)) order by v,b,a;
SELECT * FROM gstest1 GROUP BY GROUPING SETS ((v,b,a),(v)) ORDER BY v,b,a;

-- Agg level check. This query should error out.
-- Check only SQLSTATE and message because the error position varies.
\set VERBOSITY sqlstate
select (select grouping(a,b) from gstest2) from gstest2 group by a,b;
\echo :LAST_ERROR_MESSAGE
\set VERBOSITY default

--Nested queries
select a, b, sum(c), count(*) from gstest2 group by grouping sets (rollup(a,b),a) order by 1, 2;

-- HAVING queries
select ten, sum(distinct four) from onek a
group by grouping sets((ten,four),(ten))
having exists (select 1 from onek b where sum(distinct a.four) = b.four) order by 1, 2;

-- Tests around pushdown of HAVING clauses, partially testing against previous bugs
select a,count(*) from gstest2 group by rollup(a) order by a;
select a,count(*) from gstest2 group by rollup(a) having a is distinct from 1 order by a;
SELECT plan ~ 'Group Key: [(][)].*Filter: .*a (IS DISTINCT FROM|<=>) 1.*Scan on gstest2' AS having_after_rollup,
       plan !~ 'Scan on gstest2.*Filter:' AS no_scan_filter
FROM (SELECT core_plan($plan$
explain (costs off)
  select a,count(*) from gstest2 group by rollup(a) having a is distinct from 1 order by a
$plan$) AS plan) p;

select v.c, (select count(*) from gstest2 group by () having v.c)
  from (values (false),(true)) v(c) order by v.c;
SELECT core_plan($plan$
explain (costs off)
  select v.c, (select count(*) from gstest2 group by () having v.c)
    from (values (false),(true)) v(c) order by v.c
$plan$) ~ 'Values Scan.*SubPlan.*Aggregate.*Group Key: [(][)].*Filter: .*([.]column1|v.c).*Scan on gstest2' AS correlated_having;
SELECT v.c, (SELECT count(*) FROM gstest2 GROUP BY () HAVING v.c)
FROM (VALUES (false),(true),(NULL::boolean)) v(c) ORDER BY v.c;

-- test pushdown of non-degenerate HAVING clause that does not reference any
-- columns that are nullable by grouping sets
SELECT plan ~ 'Group Key: a, b.*Group Key: a.*Filter: [(]b > 1[)].*Scan on gstest2' AS having_b,
       plan ~ 'Scan on gstest2.*Filter: [(]a > 1[)]' AS push_a
FROM (SELECT core_plan($plan$
explain (costs off)
select a, b, count(*) from gstest2 group by grouping sets ((a, b), (a)) having a > 1 and b > 1
$plan$) AS plan) p;
select a, b, count(*) from gstest2 group by grouping sets ((a, b), (a)) having a > 1 and b > 1;

SELECT plan ~ 'Group Key: (b, a|a, b).*Group Key: b' AS subtotal_b,
       plan ~ 'Scan on gstest2.*Filter: [(]b > 1[)]' AS push_b
FROM (SELECT core_plan($plan$
explain (costs off)
select a, b, count(*) from gstest2 group by rollup(a), b having b > 1
$plan$) AS plan) p;
select a, b, count(*) from gstest2 group by rollup(a), b having b > 1;

-- test pushdown of degenerate HAVING clause
SELECT core_plan($plan$
explain (costs off)
select count(*) from gstest2 group by grouping sets (()) having false
$plan$) ~ 'Aggregate.*Group Key: [(][)].*Filter: false' AS no_output;
SELECT core_plan($plan$
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
select count(*) from gstest2 group by grouping sets (()) having false
$plan$) ~ 'Aggregate +[(]actual rows=0[.]00 loops=1' AS no_groups_returned;
select count(*) from gstest2 group by grouping sets (()) having false;

SELECT core_plan($plan$
explain (costs off)
select a, count(*) from gstest2 group by grouping sets ((a), ()) having false
$plan$) ~ 'Aggregate.*Group Key: a.*Group Key: [(][)].*Filter: false' AS no_output;
SELECT core_plan($plan$
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
select a, count(*) from gstest2 group by grouping sets ((a), ()) having false
$plan$) ~ 'Aggregate +[(]actual rows=0[.]00 loops=1' AS no_groups_returned;
select a, count(*) from gstest2 group by grouping sets ((a), ()) having false;

SELECT core_plan($plan$
explain (costs off)
select a, b, count(*) from gstest2 group by grouping sets ((a), (b)) having false
$plan$) ~ 'Aggregate.*Group Key: a.*Group Key: b.*Filter: false' AS no_output;
SELECT core_plan($plan$
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
select a, b, count(*) from gstest2 group by grouping sets ((a), (b)) having false
$plan$) ~ 'Aggregate +[(]actual rows=0[.]00 loops=1' AS no_groups_returned;
select a, b, count(*) from gstest2 group by grouping sets ((a), (b)) having false;

-- HAVING with GROUPING queries
select ten, grouping(ten) from onek
group by grouping sets(ten) having grouping(ten) >= 0
order by 2,1;
select ten, grouping(ten) from onek
group by grouping sets(ten, four) having grouping(ten) > 0
order by 2,1;
select ten, grouping(ten) from onek
group by rollup(ten) having grouping(ten) > 0
order by 2,1;
select ten, grouping(ten) from onek
group by cube(ten) having grouping(ten) > 0
order by 2,1;
select ten, grouping(ten) from onek
group by (ten) having grouping(ten) >= 0
order by 2,1;

-- FILTER queries
select ten, sum(distinct four) filter (where four::text ~ '123') from onek a
group by rollup(ten);

-- More rescan tests
select * from (values (1),(2)) v(a) left join lateral (select v.a, four, ten, count(*) from onek group by cube(four,ten)) s on true order by v.a,four,ten;
select array(select row(v.a,s1.*) from (select two,four, count(*) from onek group by cube(two,four) order by two,four) s1) from (values (1),(2)) v(a);

-- Grouping on text columns
select sum(ten) from onek group by two, rollup(four::text) order by 1;
select sum(ten) from onek group by rollup(four::text), two order by 1;

-- hashing support

set enable_hashagg = true;

-- No common grouping strategy for these two keys.

select count(*) from gstest4 group by rollup(unhashable_col,unsortable_col);

-- PostgreSQL needs sortable keys for an ordered aggregate. Test the
-- original xid grouping key directly in pgtest's dml.ordered_xid_groups.
select id, grouping(unsortable_col::text) as subtotal,
       unsortable_col::text as xid_key, array_agg(v order by v)
  from gstest4
 group by grouping sets ((id, unsortable_col::text), (id))
 order by 1, 2, 3;

-- simple cases

select a, b, grouping(a,b), sum(v), count(*), max(v)
  from gstest1 group by grouping sets ((a),(b)) order by 3,1,2;
explain (costs off) select a, b, grouping(a,b), sum(v), count(*), max(v)
  from gstest1 group by grouping sets ((a),(b)) order by 3,1,2;

select a, b, grouping(a,b), sum(v), count(*), max(v)
  from gstest1 group by cube(a,b) order by 3,1,2;
explain (costs off) select a, b, grouping(a,b), sum(v), count(*), max(v)
  from gstest1 group by cube(a,b) order by 3,1,2;

-- shouldn't try and hash
SELECT core_plan($plan$
explain (costs off)
  select a, b, grouping(a,b), array_agg(v order by v)
    from gstest1 group by cube(a,b)
$plan$) ~ 'GroupAggregate.*Group Key: .*column1, .*column2.*Group Key: [(][)].*Values Scan' AS ordered_cube;
select a, b, grouping(a,b), array_agg(v order by v)
    from gstest1 group by cube(a,b) ORDER BY 3,1,2;

-- The two equal values are separate aggregate inputs.
SELECT a, b, grouping(a,b), array_agg(v ORDER BY v)
FROM (VALUES (1,1,4),(1,1,2),(1,1,4),(1,2,1)) t(a,b,v)
GROUP BY CUBE(a,b) ORDER BY 3,1,2;

-- unsortable cases
select unsortable_col, count(*)
  from gstest4 group by grouping sets ((unsortable_col),(unsortable_col))
  order by unsortable_col::text;

-- mixed hashable/sortable cases
select unhashable_col, unsortable_col,
       grouping(unhashable_col, unsortable_col),
       count(*), sum(v)
  from gstest4 group by grouping sets ((unhashable_col),(unsortable_col))
 order by 3, 5;
SELECT plan ~ 'Sort Key: .*GROUPING[(]unhashable_col, unsortable_col[)].*sum[(]v[)]' AS mask_order,
       plan ~ 'Group Key: unhashable_col' AS bits,
       plan ~ '(Hash|Group) Key: unsortable_col' AS xids
FROM (SELECT core_plan($plan$
explain (costs off)
  select unhashable_col, unsortable_col,
         grouping(unhashable_col, unsortable_col),
         count(*), sum(v)
    from gstest4 group by grouping sets ((unhashable_col),(unsortable_col))
   order by 3,5
$plan$) AS plan) p;

select unhashable_col, unsortable_col,
       grouping(unhashable_col, unsortable_col),
       count(*), sum(v)
  from gstest4 group by grouping sets ((v,unhashable_col),(v,unsortable_col))
 order by 3,5;
SELECT plan ~ 'Sort Key: .*GROUPING[(]unhashable_col, unsortable_col[)].*sum[(]v[)]' AS mask_order,
       plan ~ 'Group Key: v, unhashable_col' AS bits,
       plan ~ '(Hash|Group) Key: v, unsortable_col' AS xids
FROM (SELECT core_plan($plan$
explain (costs off)
  select unhashable_col, unsortable_col,
         grouping(unhashable_col, unsortable_col),
         count(*), sum(v)
    from gstest4 group by grouping sets ((v,unhashable_col),(v,unsortable_col))
   order by 3,5
$plan$) AS plan) p;

-- Cover repeated xid values and distinguish real NULLs from subtotals.
BEGIN;
INSERT INTO gstest4 VALUES (9,1,NULL,'1'), (10,1,NULL,NULL),
                           (11,1,B'1111','4294967295'), (12,1,B'1111','4294967295');
SELECT v, unhashable_col, unsortable_col::text AS xid_key,
       grouping(unhashable_col, unsortable_col), count(*), sum(v)
FROM gstest4 WHERE v = 1
GROUP BY GROUPING SETS ((v,unhashable_col),(v,unsortable_col))
ORDER BY 4,2,3;
ROLLBACK;

-- empty input: first is 0 rows, second 1, third 3 etc.
select a, b, sum(v), count(*) from gstest_empty group by grouping sets ((a,b),a);
SELECT plan ~ '(Group|Hash) Key: a, b.*(Group|Hash) Key: a.*Scan on gstest_empty' AS two_keys,
       plan !~ 'Group Key: [(][)]' AS no_grand_total
FROM (SELECT core_plan($plan$
explain (costs off)
  select a, b, sum(v), count(*) from gstest_empty group by grouping sets ((a,b),a)
$plan$) AS plan) p;

SELECT core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT a, b, sum(v), count(*)
FROM (VALUES (1,2,3),(2,3,4)) t(a,b,v)
WHERE v < 0 GROUP BY GROUPING SETS ((a,b),a)
$plan$) ~ '(Mixed|Hash)Aggregate.*Hash Key: .*Values Scan' AS hashed_keys;
SELECT a, b, sum(v), count(*)
FROM (VALUES (1,2,3),(2,3,4)) t(a,b,v)
WHERE v < 0 GROUP BY GROUPING SETS ((a,b),a);
select a, b, sum(v), count(*) from gstest_empty group by grouping sets ((a,b),());
select a, b, sum(v), count(*) from gstest_empty group by grouping sets ((a,b),(),(),());
SELECT core_plan($plan$
explain (costs off)
  select a, b, sum(v), count(*) from gstest_empty group by grouping sets ((a,b),(),(),())
$plan$) ~ '(Group|Hash) Key: a, b.*Group Key: [(][)].*Group Key: [(][)].*Group Key: [(][)].*Scan on gstest_empty' AS three_totals;

SELECT core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT a, b, sum(v), count(*)
FROM (VALUES (1,2,3),(2,3,4)) t(a,b,v)
WHERE v < 0 GROUP BY GROUPING SETS ((a,b),(),(),())
$plan$) ~ '(Mixed|Hash)Aggregate.*Hash Key: .*Values Scan' AS hashed_keys;
SELECT a, b, sum(v), count(*)
FROM (VALUES (1,2,3),(2,3,4)) t(a,b,v)
WHERE v < 0 GROUP BY GROUPING SETS ((a,b),(),(),());
select sum(v), count(*) from gstest_empty group by grouping sets ((),(),());
SELECT core_plan($plan$
explain (costs off)
  select sum(v), count(*) from gstest_empty group by grouping sets ((),(),())
$plan$) ~ 'Aggregate.*Group Key: [(][)].*Group Key: [(][)].*Group Key: [(][)].*Scan on gstest_empty' AS three_totals;

-- check that functionally dependent cols are not nulled
select a, d, grouping(a,b,c)
  from gstest3
 group by grouping sets ((a,b), (a,c));
SELECT core_plan($plan$
explain (costs off)
  select a, d, grouping(a,b,c)
    from gstest3
   group by grouping sets ((a,b), (a,c))
$plan$) ~ '(Group|Hash) Key: a, b.*(Group|Hash) Key: a, c.*Scan on gstest3' AS both_keys;
BEGIN;
UPDATE gstest3 SET d = 10 + a;
SELECT a, d, grouping(a,b,c) FROM gstest3
GROUP BY GROUPING SETS ((a,b),(a,c)) ORDER BY 1,3;
ROLLBACK;

-- simple rescan tests

select a, b, sum(v.x)
  from (values (1),(2)) v(x), gstest_data(v.x)
 group by grouping sets (a,b)
 order by 1, 2, 3;
SELECT plan ~ 'Sort Key: [(]?sum.*gstest_data.a, gstest_data.b' AS output_order,
       plan ~ 'Aggregate.*Nested Loop.*Values Scan.*Function Scan on gstest_data' AS lateral_input
FROM (SELECT core_plan($plan$
explain (costs off)
  select a, b, sum(v.x)
    from (values (1),(2)) v(x), gstest_data(v.x)
   group by grouping sets (a,b)
   order by 3, 1, 2
$plan$) AS plan) p;
select a, b, sum(v.x)
    from (values (1),(2)) v(x), gstest_data(v.x)
   group by grouping sets (a,b)
   order by 3, 1, 2;
SELECT core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT a, b, sum(n) AS total
FROM (VALUES (1,1,3),(1,2,5),(2,1,7)) items(a,b,n)
GROUP BY GROUPING SETS (a,b) ORDER BY a,b
$plan$) ~ '(Mixed|Hash)Aggregate.*Hash Key: .*Values Scan' AS hashed_keys;
SELECT a, b, sum(n) AS total
FROM (VALUES (1,1,3),(1,2,5),(2,1,7)) items(a,b,n)
GROUP BY GROUPING SETS (a,b) ORDER BY a,b;
-- Repeat with a different subset for each outer row.
SELECT x, a, b, total
FROM (VALUES (1),(2)) v(x)
CROSS JOIN LATERAL (
  SELECT a, b, sum(n) AS total
  FROM (VALUES (1,1,3),(1,2,5),(2,1,7)) items(a,b,n)
  WHERE a = v.x GROUP BY GROUPING SETS (a,b)
) s ORDER BY x,a,b;
select *
  from (values (1),(2)) v(x),
       lateral (select a, b, sum(v.x) from gstest_data(v.x) group by grouping sets (a,b)) s;
explain (costs off)
  select *
    from (values (1),(2)) v(x),
         lateral (select a, b, sum(v.x) from gstest_data(v.x) group by grouping sets (a,b)) s;

-- Tests for chained aggregates
select a, b, grouping(a,b), sum(v), count(*), max(v)
  from gstest1 group by grouping sets ((a,b),(a+1,b+1),(a+2,b+2)) order by 3,6;
SELECT plan ~ 'Sort Key: .*GROUPING.*max[(].*HashAggregate' AS mask_and_max,
       plan ~ 'Hash Key: .*column1, .*column2.*Hash Key: .*column1 [+] 1.*column2 [+] 1.*Hash Key: .*column1 [+] 2.*column2 [+] 2' AS separate_keys
FROM (SELECT core_plan($plan$
explain (costs off)
  select a, b, grouping(a,b), sum(v), count(*), max(v)
    from gstest1 group by grouping sets ((a,b),(a+1,b+1),(a+2,b+2)) order by 3,6
$plan$) AS plan) p;
select a, b, sum(c), sum(sum(c)) over (order by a,b) as rsum
  from gstest2 group by cube (a,b) order by rsum, a, b;
SELECT core_plan($plan$
explain (costs off)
  select a, b, sum(c), sum(sum(c)) over (order by a,b) as rsum
    from gstest2 group by cube (a,b) order by rsum, a, b
$plan$) ~ 'Sort Key: .*sum.* OVER w1.*WindowAgg.*ORDER BY a, b.*Sort Key: a, b.*Aggregate.*Group Key: [(][)]' AS running_sum;
SELECT core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT a, b, subtotal, sum(subtotal) OVER (ORDER BY a,b) AS rsum
FROM (SELECT a,b,sum(c) AS subtotal
      FROM (VALUES (1,1,1),(1,1,1),(1,1,1),(1,1,1),(1,1,1),(1,1,1),
             (1,1,2),(1,2,2),(2,2,2)) t(a,b,c)
      GROUP BY CUBE(a,b)) totals ORDER BY rsum,a,b
$plan$) ~ '(Mixed|Hash)Aggregate.*Hash Key: .*Values Scan' AS hashed_keys;
SELECT a, b, subtotal, sum(subtotal) OVER (ORDER BY a,b) AS rsum
FROM (SELECT a,b,sum(c) AS subtotal
      FROM (VALUES (1,1,1),(1,1,1),(1,1,1),(1,1,1),(1,1,1),(1,1,1),
             (1,1,2),(1,2,2),(2,2,2)) t(a,b,c)
      GROUP BY CUBE(a,b)) totals ORDER BY rsum,a,b;
select a, b, sum(v.x)
  from (values (1),(2)) v(x), gstest_data(v.x)
 group by cube (a,b) order by a,b;
SELECT plan ~ 'Sort Key: gstest_data.a, gstest_data.b.*Group Key: [(][)]' AS output_order,
       plan ~ 'Aggregate.*Nested Loop.*Values Scan.*Function Scan on gstest_data' AS lateral_input
FROM (SELECT core_plan($plan$
explain (costs off)
  select a, b, sum(v.x)
    from (values (1),(2)) v(x), gstest_data(v.x)
   group by cube (a,b) order by a,b
$plan$) AS plan) p;
SELECT core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT a, b, sum(n) AS total
FROM (VALUES (1,1,3),(1,2,5),(2,1,7)) items(a,b,n)
GROUP BY CUBE (a,b) ORDER BY a,b
$plan$) ~ '(Mixed|Hash)Aggregate.*Hash Key: .*Values Scan' AS hashed_keys;
SELECT a, b, sum(n) AS total
FROM (VALUES (1,1,3),(1,2,5),(2,1,7)) items(a,b,n)
GROUP BY CUBE (a,b) ORDER BY a,b;
-- Repeat with a different subset for each outer row.
SELECT x, a, b, total
FROM (VALUES (1),(2)) v(x)
CROSS JOIN LATERAL (
  SELECT a, b, sum(n) AS total
  FROM (VALUES (1,1,3),(1,2,5),(2,1,7)) items(a,b,n)
  WHERE a = v.x GROUP BY CUBE (a,b)
) s ORDER BY x,a,b;

-- Verify that we correctly handle the child node returning a
-- non-minimal slot, which happens if the input is pre-sorted,
-- e.g. due to an index scan.
BEGIN;
SET LOCAL enable_hashagg = false;
SELECT plan ~ 'Sort Key: a, b.*GroupAggregate.*Group Key: a' AS group_a,
       plan ~ 'Group Key: b.*Scan .*gstest3' AS group_b,
       plan ~ 'Group Key: [(][)]' AS grand_total
FROM (SELECT core_plan($plan$
EXPLAIN (COSTS OFF) SELECT a, b, count(*), max(a), max(b) FROM gstest3 GROUP BY GROUPING SETS(a, b,()) ORDER BY a, b
$plan$) AS plan) p;
SELECT a, b, count(*), max(a), max(b) FROM gstest3 GROUP BY GROUPING SETS(a, b,()) ORDER BY a, b;
SET LOCAL enable_seqscan = false;
SELECT plan ~ 'Sort Key: a, b.*GroupAggregate.*Group Key: a' AS group_a,
       plan ~ 'Group Key: b.*Scan .*gstest3' AS group_b,
       plan ~ 'Group Key: [(][)]' AS grand_total
FROM (SELECT core_plan($plan$
EXPLAIN (COSTS OFF) SELECT a, b, count(*), max(a), max(b) FROM gstest3 GROUP BY GROUPING SETS(a, b,()) ORDER BY a, b
$plan$) AS plan) p;
SELECT a, b, count(*), max(a), max(b) FROM gstest3 GROUP BY GROUPING SETS(a, b,()) ORDER BY a, b;

-- Supply the ordered rows explicitly to the grouping step.
SELECT core_plan($plan$
EXPLAIN (COSTS OFF) SELECT * FROM gstest3 ORDER BY a
$plan$) ~ 'Index Scan using gstest3_pkey' AS ordered_source;
SELECT a, b, count(*), max(a), max(b)
FROM (SELECT * FROM gstest3 ORDER BY a) ordered
GROUP BY GROUPING SETS (a,b,()) ORDER BY a,b;
COMMIT;

-- Verify handling of injecting NULL values for the rollup row works correctly
-- when additional columns need to be deformed from the tuple after the NULL
-- is added.
begin;
insert into gstest3 values(3,4,null,5);
set enable_hashagg = false;
select b, c, d, grouping(b, c) AS g from gstest3 where a = 3 group by grouping sets ((a, b), (a, c));
rollback;

-- More rescan tests
select * from (values (1),(2)) v(a) left join lateral (select v.a, four, ten, count(*) from onek group by cube(four,ten)) s on true order by v.a,four,ten;
select array(select row(v.a,s1.*) from (select two,four, count(*) from onek group by cube(two,four) order by two,four) s1) from (values (1),(2)) v(a);

-- Rescan logic changes when there are no empty grouping sets, so test
-- that too:
select * from (values (1),(2)) v(a) left join lateral (select v.a, four, ten, count(*) from onek group by grouping sets(four,ten)) s on true order by v.a,four,ten;
select array(select row(v.a,s1.*) from (select two,four, count(*) from onek group by grouping sets(two,four) order by two,four) s1) from (values (1),(2)) v(a);

-- test the knapsack

set enable_indexscan = false;
set hash_mem_multiplier = 1.0;
set work_mem = '64kB';
SELECT plan ~ '(Group|Hash) Key: unique1\s' AS groups_unique1,
       plan ~ '(Group|Hash) Key: twothousand\s' AS groups_twothousand,
       plan ~ '(Group|Hash) Key: thousand\s' AS groups_thousand,
       plan ~ '(Group|Hash) Key: hundred\s' AS groups_hundred,
       plan ~ '(Group|Hash) Key: ten\s' AS groups_ten,
       plan ~ '(Group|Hash) Key: four\s' AS groups_four,
       plan ~ '(Group|Hash) Key: two\s' AS groups_two
FROM (SELECT core_plan($plan$
explain (costs off)
  select unique1,
         count(two), count(four), count(ten),
         count(hundred), count(thousand), count(twothousand),
         count(*)
    from tenk1 group by grouping sets (unique1,twothousand,thousand,hundred,ten,four,two)
$plan$) AS plan) p;

WITH grouped AS (
  SELECT grouping(unique1, twothousand, thousand, hundred, ten, four, two) AS mask,
         coalesce(unique1, twothousand, thousand, hundred, ten, four, two) AS k,
         count(two) AS c2, count(four) AS c4, count(ten) AS c10,
         count(hundred) AS c100, count(thousand) AS c1000,
         count(twothousand) AS c2000, count(*) AS n
  FROM tenk1 GROUP BY GROUPING SETS (unique1,twothousand,thousand,hundred,ten,four,two)
), reference AS (
  SELECT 63 AS mask, unique1 AS k, count(*) AS n FROM tenk1 GROUP BY unique1
  UNION ALL SELECT 95 AS mask, twothousand AS k, count(*) AS n FROM tenk1 GROUP BY twothousand
  UNION ALL SELECT 111 AS mask, thousand AS k, count(*) AS n FROM tenk1 GROUP BY thousand
  UNION ALL SELECT 119 AS mask, hundred AS k, count(*) AS n FROM tenk1 GROUP BY hundred
  UNION ALL SELECT 123 AS mask, ten AS k, count(*) AS n FROM tenk1 GROUP BY ten
  UNION ALL SELECT 125 AS mask, four AS k, count(*) AS n FROM tenk1 GROUP BY four
  UNION ALL SELECT 126 AS mask, two AS k, count(*) AS n FROM tenk1 GROUP BY two
)
SELECT count(*) AS differences FROM (
  (SELECT * FROM grouped
   EXCEPT ALL SELECT mask,k,n,n,n,n,n,n,n FROM reference)
  UNION ALL
  (SELECT mask,k,n,n,n,n,n,n,n FROM reference
   EXCEPT ALL SELECT * FROM grouped)
) differences;
SELECT plan ~ '(Group|Hash) Key: unique1\s' AS groups_unique1,
       plan ~ '(Group|Hash) Key: hundred\s' AS groups_hundred,
       plan ~ '(Group|Hash) Key: ten\s' AS groups_ten,
       plan ~ '(Group|Hash) Key: four\s' AS groups_four,
       plan ~ '(Group|Hash) Key: two\s' AS groups_two
FROM (SELECT core_plan($plan$
explain (costs off)
  select unique1,
         count(two), count(four), count(ten),
         count(hundred), count(thousand), count(twothousand),
         count(*)
    from tenk1 group by grouping sets (unique1,hundred,ten,four,two)
$plan$) AS plan) p;

WITH grouped AS (
  SELECT grouping(unique1, hundred, ten, four, two) AS mask,
         coalesce(unique1, hundred, ten, four, two) AS k,
         count(two) AS c2, count(four) AS c4, count(ten) AS c10,
         count(hundred) AS c100, count(thousand) AS c1000,
         count(twothousand) AS c2000, count(*) AS n
  FROM tenk1 GROUP BY GROUPING SETS (unique1,hundred,ten,four,two)
), reference AS (
  SELECT 15 AS mask, unique1 AS k, count(*) AS n FROM tenk1 GROUP BY unique1
  UNION ALL SELECT 23 AS mask, hundred AS k, count(*) AS n FROM tenk1 GROUP BY hundred
  UNION ALL SELECT 27 AS mask, ten AS k, count(*) AS n FROM tenk1 GROUP BY ten
  UNION ALL SELECT 29 AS mask, four AS k, count(*) AS n FROM tenk1 GROUP BY four
  UNION ALL SELECT 30 AS mask, two AS k, count(*) AS n FROM tenk1 GROUP BY two
)
SELECT count(*) AS differences FROM (
  (SELECT * FROM grouped
   EXCEPT ALL SELECT mask,k,n,n,n,n,n,n,n FROM reference)
  UNION ALL
  (SELECT mask,k,n,n,n,n,n,n,n FROM reference
   EXCEPT ALL SELECT * FROM grouped)
) differences;

set work_mem = '384kB';
SELECT plan ~ '(Group|Hash) Key: unique1\s' AS groups_unique1,
       plan ~ '(Group|Hash) Key: twothousand\s' AS groups_twothousand,
       plan ~ '(Group|Hash) Key: thousand\s' AS groups_thousand,
       plan ~ '(Group|Hash) Key: hundred\s' AS groups_hundred,
       plan ~ '(Group|Hash) Key: ten\s' AS groups_ten,
       plan ~ '(Group|Hash) Key: four\s' AS groups_four,
       plan ~ '(Group|Hash) Key: two\s' AS groups_two
FROM (SELECT core_plan($plan$
explain (costs off)
  select unique1,
         count(two), count(four), count(ten),
         count(hundred), count(thousand), count(twothousand),
         count(*)
    from tenk1 group by grouping sets (unique1,twothousand,thousand,hundred,ten,four,two)
$plan$) AS plan) p;

WITH grouped AS (
  SELECT grouping(unique1, twothousand, thousand, hundred, ten, four, two) AS mask,
         coalesce(unique1, twothousand, thousand, hundred, ten, four, two) AS k,
         count(two) AS c2, count(four) AS c4, count(ten) AS c10,
         count(hundred) AS c100, count(thousand) AS c1000,
         count(twothousand) AS c2000, count(*) AS n
  FROM tenk1 GROUP BY GROUPING SETS (unique1,twothousand,thousand,hundred,ten,four,two)
), reference AS (
  SELECT 63 AS mask, unique1 AS k, count(*) AS n FROM tenk1 GROUP BY unique1
  UNION ALL SELECT 95 AS mask, twothousand AS k, count(*) AS n FROM tenk1 GROUP BY twothousand
  UNION ALL SELECT 111 AS mask, thousand AS k, count(*) AS n FROM tenk1 GROUP BY thousand
  UNION ALL SELECT 119 AS mask, hundred AS k, count(*) AS n FROM tenk1 GROUP BY hundred
  UNION ALL SELECT 123 AS mask, ten AS k, count(*) AS n FROM tenk1 GROUP BY ten
  UNION ALL SELECT 125 AS mask, four AS k, count(*) AS n FROM tenk1 GROUP BY four
  UNION ALL SELECT 126 AS mask, two AS k, count(*) AS n FROM tenk1 GROUP BY two
)
SELECT count(*) AS differences FROM (
  (SELECT * FROM grouped
   EXCEPT ALL SELECT mask,k,n,n,n,n,n,n,n FROM reference)
  UNION ALL
  (SELECT mask,k,n,n,n,n,n,n,n FROM reference
   EXCEPT ALL SELECT * FROM grouped)
) differences;

-- check collation-sensitive matching between grouping expressions
-- (similar to a check for aggregates, but there are additional code
-- paths for GROUPING, so check again here)

select v||'a', case grouping(v||'a') when 1 then 1 else 0 end, count(*)
  from unnest(array[1,1], array['a','b']) u(i,v)
 group by rollup(i, v||'a') order by 1,3;
select v||'a', case when grouping(v||'a') = 1 then 1 else 0 end, count(*)
  from unnest(array[1,1], array['a','b']) u(i,v)
 group by rollup(i, v||'a') order by 1,3;

-- Bug #16784
create table bug_16784(i int, j int);
analyze bug_16784;
update pg_class set reltuples = 10 where relname='bug_16784';

insert into bug_16784 select g/10, g from generate_series(1,40) g;

set work_mem='64kB';
set enable_sort = false;

select * from
  (values (1),(2)) v(a),
  lateral (select a, i, j, count(*) from
             bug_16784 group by cube(i,j)) s
  order by v.a, i, j;

--
-- Compare results between plans using sorting and plans using hash
-- aggregation. Force spilling in both cases by setting work_mem low
-- and altering the statistics.
--

create table gs_data_1 as
select g%1000 as g1000, g%100 as g100, g%10 as g10, g
   from generate_series(0,1999) g;

analyze gs_data_1;
update pg_class set reltuples = 10 where relname='gs_data_1';

set work_mem='64kB';

-- Produce results with sorting.

set enable_sort = true;
set enable_hashagg = false;

SELECT plan ~ 'Group Key: g1000, g100, g10' AS detail_key,
       plan ~ 'Group Key: g100, g10.*Group Key: (g1000, g10|g10, g1000)' AS subtotals,
       plan ~ 'Group Key: [(][)]' AS grand_total
FROM (SELECT core_plan($plan$
explain (costs off)
select g100, g10, sum(g::numeric), count(*), max(g::text)
from gs_data_1 group by cube (g1000, g100,g10)
$plan$) AS plan) p;

create table gs_group_1 as
select g100, g10, sum(g::numeric), count(*), max(g::text)
from gs_data_1 group by cube (g1000, g100,g10);

-- Produce results with hash aggregation.

set enable_hashagg = true;
set enable_sort = false;

SELECT plan ~ '(Group|Hash) Key: g1000, g100, g10' AS detail_key,
       plan ~ '(Group|Hash) Key: g100, g10.*(Group|Hash) Key: (g1000, g10|g10, g1000)' AS subtotals,
       plan ~ 'Group Key: [(][)]' AS grand_total
FROM (SELECT core_plan($plan$
explain (costs off)
select g100, g10, sum(g::numeric), count(*), max(g::text)
from gs_data_1 group by cube (g1000, g100,g10)
$plan$) AS plan) p;

create table gs_hash_1 as
select g100, g10, sum(g::numeric), count(*), max(g::text)
from gs_data_1 group by cube (g1000, g100,g10);

SELECT count(*) AS sorted_rows FROM gs_group_1;
SELECT count(*) AS unsorted_rows FROM gs_hash_1;
SET work_mem = '16MB';
WITH bigger AS (
  SELECT g100, g10, sum(g::numeric), count(*), max(g::text)
  FROM gs_data_1 GROUP BY CUBE (g1000,g100,g10))
(SELECT * FROM bigger EXCEPT ALL SELECT * FROM gs_group_1)
UNION ALL
(SELECT * FROM gs_group_1 EXCEPT ALL SELECT * FROM bigger);
SELECT core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT grouping(a,b,c), count(*), sum(v)
FROM (VALUES (1,2,3,4),(1,2,3,5),(2,2,3,6),(2,3,4,7)) t(a,b,c,v)
GROUP BY CUBE (a,b,c) ORDER BY 1,2,3
$plan$) ~ '(Mixed|Hash)Aggregate.*Hash Key: .*Values Scan' AS hashed_keys;
SELECT grouping(a,b,c), count(*), sum(v)
FROM (VALUES (1,2,3,4),(1,2,3,5),(2,2,3,6),(2,3,4,7)) t(a,b,c,v)
GROUP BY CUBE (a,b,c) ORDER BY 1,2,3;

set enable_sort = true;
set work_mem to default;
set hash_mem_multiplier to default;

-- Compare results

(select * from gs_hash_1 except all select * from gs_group_1)
  union all
(select * from gs_group_1 except all select * from gs_hash_1);

drop table gs_group_1;
drop table gs_hash_1;

-- GROUP BY DISTINCT

-- "normal" behavior...
select a, b, c
from (values (1, 2, 3), (4, null, 6), (7, 8, 9)) as t (a, b, c)
group by all rollup(a, b), rollup(a, c)
order by a, b, c;

-- ...which is also the default
select a, b, c
from (values (1, 2, 3), (4, null, 6), (7, 8, 9)) as t (a, b, c)
group by rollup(a, b), rollup(a, c)
order by a, b, c;

-- "group by distinct" behavior...
select a, b, c
from (values (1, 2, 3), (4, null, 6), (7, 8, 9)) as t (a, b, c)
group by distinct rollup(a, b), rollup(a, c)
order by a, b, c;

-- ...which is not the same as "select distinct"
select distinct a, b, c
from (values (1, 2, 3), (4, null, 6), (7, 8, 9)) as t (a, b, c)
group by rollup(a, b), rollup(a, c)
order by a, b, c;

-- test handling of outer GroupingFunc within subqueries
SELECT core_plan($plan$
explain (costs off)
select (select grouping(v1)) from (values ((select 1))) v(v1) group by cube(v1)
$plan$) ~ 'MixedAggregate.*Hash Key: [(]InitPlan.*Group Key: [(][)]' AS cube_total;
select (select grouping(v1)) from (values ((select 1))) v(v1) group by cube(v1);

SELECT plan ~ 'GroupAggregate.*InitPlan.*Result' AS scalar_key,
       plan !~ 'Group Key: [(][)]' AS no_grand_total
FROM (SELECT core_plan($plan$
explain (costs off)
select (select grouping(v1)) from (values ((select 1))) v(v1) group by v1
$plan$) AS plan) p;
select (select grouping(v1)) from (values ((select 1))) v(v1) group by v1;

-- test handling of subqueries in grouping sets
create temp table gstest5(id integer primary key, v integer);
insert into gstest5 select i, i from generate_series(1,5)i;

SELECT plan ~ 'Sort Key: .*CASE WHEN .*GROUPING.*SubPlan.* = 0.*NULLS FIRST' AS sort_by_mask,
       plan ~ 'Hash Key: t1.v.*Hash Key: [(]SubPlan' AS groups,
       plan ~ 'gstest5 t1.*gstest5 t2.*t2.id = t1.id' AS outer_key
FROM (SELECT core_plan($plan$
explain (verbose, costs off)
select grouping((select t1.v from gstest5 t2 where id = t1.id)),
       (select t1.v from gstest5 t2 where id = t1.id) as s
from gstest5 t1
group by grouping sets(v, s)
order by case when grouping((select t1.v from gstest5 t2 where id = t1.id)) = 0
              then (select t1.v from gstest5 t2 where id = t1.id)
              else null end
         nulls first
$plan$) AS plan) p;

select grouping((select t1.v from gstest5 t2 where id = t1.id)),
       (select t1.v from gstest5 t2 where id = t1.id) as s
from gstest5 t1
group by grouping sets(v, s)
order by case when grouping((select t1.v from gstest5 t2 where id = t1.id)) = 0
              then (select t1.v from gstest5 t2 where id = t1.id)
              else null end
         nulls first;

SELECT plan ~ 'Sort Key: .*CASE WHEN .*GROUPING.*SubPlan.* = 0.*NULLS FIRST' AS sort_by_mask,
       plan ~ 'Hash Key: t1.v.*Hash Key: [(]SubPlan' AS groups,
       plan ~ 'gstest5 t1.*gstest5 t2.*t2.id = t1.id' AS outer_key
FROM (SELECT core_plan($plan$
explain (verbose, costs off)
select grouping((select t1.v from gstest5 t2 where id = t1.id)),
       (select t1.v from gstest5 t2 where id = t1.id) as s,
       case when grouping((select t1.v from gstest5 t2 where id = t1.id)) = 0
            then (select t1.v from gstest5 t2 where id = t1.id)
            else null end as o
from gstest5 t1
group by grouping sets(v, s)
order by o nulls first
$plan$) AS plan) p;

select grouping((select t1.v from gstest5 t2 where id = t1.id)),
       (select t1.v from gstest5 t2 where id = t1.id) as s,
       case when grouping((select t1.v from gstest5 t2 where id = t1.id)) = 0
            then (select t1.v from gstest5 t2 where id = t1.id)
            else null end as o
from gstest5 t1
group by grouping sets(v, s)
order by o nulls first;

-- test handling of expressions that should match lower target items
SELECT core_plan($plan$
explain (costs off)
select a < b and b < 3 from (values (1, 2)) t(a, b) group by rollup(a < b and b < 3) having a < b and b < 3
$plan$) ~ 'Hash Key: .*1 < 2.*AND.*2 < 3.*Group Key: [(][)].*Filter: .*1 < 2.*AND.*2 < 3' AS filtered_total;
select a < b and b < 3 from (values (1, 2)) t(a, b) group by rollup(a < b and b < 3) having a < b and b < 3;

SELECT core_plan($plan$
explain (costs off)
select not a from (values(true)) t(a) group by rollup(not a) having not not a
$plan$) ~ 'Hash Key: [(]NOT true[)].*Group Key: [(][)].*Filter: [(]NOT [(]+NOT true' AS filtered_total;
select not a from (values(true)) t(a) group by rollup(not a) having not not a;

-- test handling of expressions nullable by grouping sets
SELECT plan ~ '^Unique.*Sort Key: ("[*]VALUES[*]".column1|t.a), [(]*("[*]VALUES[*]".column2|t.b)' AS two_keys,
       plan ~ '(Hash|Group) Key: .*, .*(Hash|Group) Key: .*Values Scan.*Filter:' AS detail_and_subtotal
FROM (SELECT core_plan($plan$
explain (costs off)
select distinct on (a, b) a, b
from (values (1, 1), (2, 2)) as t (a, b) where a = b
group by grouping sets((a, b), (a))
order by a, b
$plan$) AS plan) p;

select distinct on (a, b) a, b
from (values (1, 1), (2, 2)) as t (a, b) where a = b
group by grouping sets((a, b), (a))
order by a, b;

SELECT plan ~ '^Unique.*Sort Key: ("[*]VALUES[*]".column1|t.a), [(]*("[*]VALUES[*]".column2|t.b) [+] 1' AS two_keys,
       plan ~ '(Hash|Group) Key: .*, .*(Hash|Group) Key: .*Values Scan.*Filter:' AS detail_and_subtotal
FROM (SELECT core_plan($plan$
explain (costs off)
select distinct on (a, b+1) a, b+1
from (values (1, 0), (2, 1)) as t (a, b) where a = b+1
group by grouping sets((a, b+1), (a))
order by a, b+1
$plan$) AS plan) p;

select distinct on (a, b+1) a, b+1
from (values (1, 0), (2, 1)) as t (a, b) where a = b+1
group by grouping sets((a, b+1), (a))
order by a, b+1;

SELECT plan ~ '^Sort.*Sort Key: ("[*]VALUES[*]".column1|t.a), [(]*("[*]VALUES[*]".column2|t.b) NULLS FIRST' AS two_keys,
       plan ~ '(Hash|Group) Key: .*, .*(Hash|Group) Key: .*Values Scan.*Filter:' AS detail_and_subtotal
FROM (SELECT core_plan($plan$
explain (costs off)
select a, b
from (values (1, 1), (2, 2)) as t (a, b) where a = b
group by grouping sets((a, b), (a))
order by a, b nulls first
$plan$) AS plan) p;

select a, b
from (values (1, 1), (2, 2)) as t (a, b) where a = b
group by grouping sets((a, b), (a))
order by a, b nulls first;

SELECT core_plan($plan$
explain (costs off)
select 1 as one group by rollup(one) order by one nulls first
$plan$) ~ 'Sort Key: [(]1[)] NULLS FIRST.*Hash Key: [(]?1[)]?.*Group Key: [(][)]' AS nulls_first;
select 1 as one group by rollup(one) order by one nulls first;

SELECT plan ~ '^WindowAgg.*Sort Key: ("[*]VALUES[*]".column1|t.a), [(]*("[*]VALUES[*]".column2|t.b) NULLS FIRST' AS two_keys,
       plan ~ '(Hash|Group) Key: .*, .*(Hash|Group) Key: .*Values Scan.*Filter:' AS detail_and_subtotal
FROM (SELECT core_plan($plan$
explain (costs off)
select a, b, row_number() over (order by a, b nulls first)
from (values (1, 1), (2, 2)) as t (a, b) where a = b
group by grouping sets((a, b), (a))
$plan$) AS plan) p;

select a, b, row_number() over (order by a, b nulls first)
from (values (1, 1), (2, 2)) as t (a, b) where a = b
group by grouping sets((a, b), (a));

-- test handling of SRFs with grouping sets
SELECT core_plan($plan$
explain (verbose, costs off)
select generate_series(1, a) as g
from (values (1, 1), (2, 2)) as t (a, b)
group by rollup(g)
order by 1
$plan$) ~ 'Sort Key: .*generate_series.*Aggregate.*Hash Key: .*generate_series.*Group Key: [(][)].*ProjectSet' AS expand_before_rollup;

select generate_series(1, a) as g
from (values (1, 1), (2, 2)) as t (a, b)
group by rollup(g)
order by 1;

SELECT core_plan($plan$
explain (verbose, costs off)
select generate_series(1, a) as g, a+b as ab
from (values (1, 1), (2, 2)) as t (a, b)
group by rollup(a, ab)
order by 1, 2
$plan$) ~ 'Sort Key: .*generate_series.* [+] .*ProjectSet.*Aggregate.*(Group|Hash) Key: .* [+] .*Group Key: [(][)]' AS rollup_before_expand;

select generate_series(1, a) as g, a+b as ab
from (values (1, 1), (2, 2)) as t (a, b)
group by rollup(a, ab)
order by 1, 2;

-- end
