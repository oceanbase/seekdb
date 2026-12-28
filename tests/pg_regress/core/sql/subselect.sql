--
-- SUBSELECT
--

SELECT 1 AS one WHERE 1 IN (SELECT 1);

SELECT 1 AS zero WHERE 1 NOT IN (SELECT 1);

SELECT 1 AS zero WHERE 1 IN (SELECT 2);

-- Check grammar's handling of extra parens in assorted contexts

SELECT * FROM (SELECT 1 AS x) ss;
SELECT * FROM ((SELECT 1 AS x)) ss;

SELECT * FROM ((SELECT 1 AS x)), ((SELECT * FROM ((SELECT 2 AS y))));

(SELECT 2) UNION SELECT 2;
((SELECT 2)) UNION SELECT 2;

SELECT ((SELECT 2) UNION SELECT 2);
SELECT (((SELECT 2)) UNION SELECT 2);

SELECT (SELECT ARRAY[1,2,3])[1];
SELECT ((SELECT ARRAY[1,2,3]))[2];
SELECT (((SELECT ARRAY[1,2,3])))[3];

-- Set up some simple test tables

CREATE TABLE SUBSELECT_TBL (
  f1 integer,
  f2 integer,
  f3 float
);

INSERT INTO SUBSELECT_TBL VALUES (1, 2, 3);
INSERT INTO SUBSELECT_TBL VALUES (2, 3, 4);
INSERT INTO SUBSELECT_TBL VALUES (3, 4, 5);
INSERT INTO SUBSELECT_TBL VALUES (1, 1, 1);
INSERT INTO SUBSELECT_TBL VALUES (2, 2, 2);
INSERT INTO SUBSELECT_TBL VALUES (3, 3, 3);
INSERT INTO SUBSELECT_TBL VALUES (6, 7, 8);
INSERT INTO SUBSELECT_TBL VALUES (8, 9, NULL);

SELECT * FROM SUBSELECT_TBL;

-- Uncorrelated subselects

SELECT f1 AS "Constant Select" FROM SUBSELECT_TBL
  WHERE f1 IN (SELECT 1);

SELECT f1 AS "Uncorrelated Field" FROM SUBSELECT_TBL
  WHERE f1 IN (SELECT f2 FROM SUBSELECT_TBL);

SELECT f1 AS "Uncorrelated Field" FROM SUBSELECT_TBL
  WHERE f1 IN (SELECT f2 FROM SUBSELECT_TBL WHERE
    f2 IN (SELECT f1 FROM SUBSELECT_TBL));

SELECT f1, f2
  FROM SUBSELECT_TBL
  WHERE (f1, f2) NOT IN (SELECT f2, CAST(f3 AS int4) FROM SUBSELECT_TBL
                         WHERE f3 IS NOT NULL);

-- Correlated subselects

SELECT f1 AS "Correlated Field", f2 AS "Second Field"
  FROM SUBSELECT_TBL upper
  WHERE f1 IN (SELECT f2 FROM SUBSELECT_TBL WHERE f1 = upper.f1);

SELECT f1 AS "Correlated Field", f3 AS "Second Field"
  FROM SUBSELECT_TBL upper
  WHERE f1 IN
    (SELECT f2 FROM SUBSELECT_TBL WHERE CAST(upper.f2 AS float) = f3);

SELECT f1 AS "Correlated Field", f3 AS "Second Field"
  FROM SUBSELECT_TBL upper
  WHERE f3 IN (SELECT upper.f1 + f2 FROM SUBSELECT_TBL
               WHERE f2 = CAST(f3 AS integer));

SELECT f1 AS "Correlated Field"
  FROM SUBSELECT_TBL
  WHERE (f1, f2) IN (SELECT f2, CAST(f3 AS int4) FROM SUBSELECT_TBL
                     WHERE f3 IS NOT NULL);

-- Check ROWCOMPARE cases, both correlated and not

select plan like '%SubPlan rowcompare%Output: subselect_tbl.f1, subselect_tbl.f2%'
   and plan like '%1 = %col1%AND%2 = %col2%' as correlated_pair
from (select core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT ROW(1, 2) = (SELECT f1, f2) AS eq FROM SUBSELECT_TBL
$plan$) as plan) p;

SELECT ROW(1, 2) = (SELECT f1, f2) AS eq FROM SUBSELECT_TBL;

select plan like '%1 = (InitPlan rowcompare%col1%AND%2 = (InitPlan rowcompare%col2%'
   and regexp_count(plan, 'Output: 3, 4') = 1 as constant_pair
from (select core_plan($plan$
EXPLAIN (VERBOSE, COSTS OFF)
SELECT ROW(1, 2) = (SELECT 3, 4) AS eq FROM SUBSELECT_TBL
$plan$) as plan) p;

SELECT ROW(1, 2) = (SELECT 3, 4) AS eq FROM SUBSELECT_TBL;

SELECT ROW(1, 2) = (SELECT f1, f2 FROM SUBSELECT_TBL);  -- error

-- Subselects without aliases

SELECT count FROM (SELECT COUNT(DISTINCT name) FROM road);
SELECT COUNT(*) FROM (SELECT DISTINCT name FROM road);

SELECT * FROM (SELECT * FROM int4_tbl), (VALUES (123456)) WHERE f1 = column1;

CREATE VIEW view_unnamed_ss AS
SELECT * FROM (SELECT * FROM (SELECT abs(f1) AS a1 FROM int4_tbl)),
              (SELECT * FROM int8_tbl)
  WHERE a1 < 10 AND q1 > a1 ORDER BY q1, q2;

SELECT * FROM view_unnamed_ss;

\sv view_unnamed_ss

DROP VIEW view_unnamed_ss;

-- Test matching of locking clause to correct alias

CREATE VIEW view_unnamed_ss_locking AS
SELECT * FROM (SELECT * FROM int4_tbl), int8_tbl AS unnamed_subquery
  WHERE f1 = q1
  FOR UPDATE OF unnamed_subquery;

\sv view_unnamed_ss_locking

DROP VIEW view_unnamed_ss_locking;

--
-- Use some existing tables in the regression test
--

SELECT ss.f1 AS "Correlated Field", ss.f3 AS "Second Field"
  FROM SUBSELECT_TBL ss
  WHERE f1 NOT IN (SELECT f1+1 FROM INT4_TBL
                   WHERE f1 != ss.f1 AND f1 < 2147483647);

select q1, float8(count(*)) / (select count(*) from int8_tbl)
from int8_tbl group by q1 order by q1;

-- Unspecified-type literals in output columns should resolve as text

SELECT *, pg_typeof(f1) FROM
  (SELECT 'foo' AS f1 FROM generate_series(1,3)) ss ORDER BY 1;

-- ... unless there's context to suggest differently

explain (verbose, costs off) select '42' union all select '43';
explain (verbose, costs off) select '42' union all select 43;

-- check materialization of an initplan reference (bug #14524)
select plan like '%ALL%InitPlan expr%Output: 1%' as scalar_in_all
from (select core_plan($plan$
explain (verbose, costs off)
select 1 = all (select (select 1))
$plan$) as plan) p;
-- Reuse the same scalar through a complete scan and an early exit.
select v.x, v.x = all (select (select 1) from generate_series(1,3)) as matches
from (values (1), (2), (1), (null)) v(x)
order by v.x;
select 1 = all (select (select 1));

--
-- Check EXISTS simplification with LIMIT
--
select plan ~ 'o\.f1 = i\.f1|i\.f1 = o\.f1'
   and plan ~ 'Semi Join|EXISTS'
   and plan not like '%Limit%' as semi_probe
from (select core_plan($plan$
explain (costs off)
select * from int4_tbl o where exists
  (select 1 from int4_tbl i where i.f1=o.f1 limit null)
$plan$) as plan) p;
select * from int4_tbl o where exists
  (select 1 from int4_tbl i where i.f1=o.f1 limit null) order by f1;
select plan ~ 'o\.f1 = i\.f1|i\.f1 = o\.f1'
   and plan ~ 'Anti Join|NOT EXISTS'
   and plan not like '%Limit%' as anti_probe
from (select core_plan($plan$
explain (costs off)
select * from int4_tbl o where not exists
  (select 1 from int4_tbl i where i.f1=o.f1 limit 1)
$plan$) as plan) p;
select * from int4_tbl o where not exists
  (select 1 from int4_tbl i where i.f1=o.f1 limit 1);
select plan like '%EXISTS%Limit%int4_tbl i%' as zero_limit
from (select core_plan($plan$
explain (costs off)
select * from int4_tbl o where exists
  (select 1 from int4_tbl i where i.f1=o.f1 limit 0)
$plan$) as plan) p;
select * from int4_tbl o where exists
  (select 1 from int4_tbl i where i.f1=o.f1 limit 0);

--
-- Test cases to catch unpleasant interactions between IN-join processing
-- and subquery pullup.
--

select count(*) from
  (select 1 from tenk1 a
   where unique1 IN (select hundred from tenk1 b)) ss;
select count(distinct ss.ten) from
  (select ten from tenk1 a
   where unique1 IN (select hundred from tenk1 b)) ss;
select count(*) from
  (select 1 from tenk1 a
   where unique1 IN (select distinct hundred from tenk1 b)) ss;
select count(distinct ss.ten) from
  (select ten from tenk1 a
   where unique1 IN (select distinct hundred from tenk1 b)) ss;

--
-- Test cases to check for overenthusiastic optimization of
-- "IN (SELECT DISTINCT ...)" and related cases.  Per example from
-- Luca Pireddu and Michael Fuhr.
--

CREATE TEMP TABLE foo (id integer);
CREATE TEMP TABLE bar (id1 integer, id2 integer);

INSERT INTO foo VALUES (1);

INSERT INTO bar VALUES (1, 1);
INSERT INTO bar VALUES (2, 2);
INSERT INTO bar VALUES (3, 1);

-- These cases require an extra level of distinct-ing above subquery s
SELECT * FROM foo WHERE id IN
    (SELECT id2 FROM (SELECT DISTINCT id1, id2 FROM bar) AS s);
SELECT * FROM foo WHERE id IN
    (SELECT id2 FROM (SELECT id1,id2 FROM bar GROUP BY id1,id2) AS s);
SELECT * FROM foo WHERE id IN
    (SELECT id2 FROM (SELECT id1, id2 FROM bar UNION
                      SELECT id1, id2 FROM bar) AS s);

-- These cases do not
SELECT * FROM foo WHERE id IN
    (SELECT id2 FROM (SELECT DISTINCT ON (id2) id1, id2 FROM bar) AS s);
SELECT * FROM foo WHERE id IN
    (SELECT id2 FROM (SELECT id2 FROM bar GROUP BY id2) AS s);
SELECT * FROM foo WHERE id IN
    (SELECT id2 FROM (SELECT id2 FROM bar UNION
                      SELECT id2 FROM bar) AS s);

--
-- Test case to catch problems with multiply nested sub-SELECTs not getting
-- recalculated properly.  Per bug report from Didier Moens.
--

CREATE TABLE orderstest (
    approver_ref integer,
    po_ref integer,
    ordercanceled boolean
);

INSERT INTO orderstest VALUES (1, 1, false);
INSERT INTO orderstest VALUES (66, 5, false);
INSERT INTO orderstest VALUES (66, 6, false);
INSERT INTO orderstest VALUES (66, 7, false);
INSERT INTO orderstest VALUES (66, 1, true);
INSERT INTO orderstest VALUES (66, 8, false);
INSERT INTO orderstest VALUES (66, 1, false);
INSERT INTO orderstest VALUES (77, 1, false);
INSERT INTO orderstest VALUES (1, 1, false);
INSERT INTO orderstest VALUES (66, 1, false);
INSERT INTO orderstest VALUES (1, 1, false);

CREATE VIEW orders_view AS
SELECT *,
(SELECT CASE
   WHEN ord.approver_ref=1 THEN '---' ELSE 'Approved'
 END) AS "Approved",
(SELECT CASE
 WHEN ord.ordercanceled
 THEN 'Canceled'
 ELSE
  (SELECT CASE
		WHEN ord.po_ref=1
		THEN
		 (SELECT CASE
				WHEN ord.approver_ref=1
				THEN '---'
				ELSE 'Approved'
			END)
		ELSE 'PO'
	END)
END) AS "Status",
(CASE
 WHEN ord.ordercanceled
 THEN 'Canceled'
 ELSE
  (CASE
		WHEN ord.po_ref=1
		THEN
		 (CASE
				WHEN ord.approver_ref=1
				THEN '---'
				ELSE 'Approved'
			END)
		ELSE 'PO'
	END)
END) AS "Status_OK"
FROM orderstest ord;

SELECT * FROM orders_view;

DROP TABLE orderstest cascade;

--
-- Check that subqueries in INSERT and UPDATE survive rewriting through
-- an automatically updatable view.  Adapted from an example by Kyle Bateman.
--

create temp table parts (
    partnum     text,
    cost        float8
);

create temp table shipped (
    ttype       char(2),
    ordnum      int4,
    partnum     text,
    value       float8
);

create temp view shipped_view as
    select * from shipped where ttype = 'wt';

insert into parts (partnum, cost) values (1, 1234.56);

insert into shipped_view (ttype, ordnum, partnum, value)
    values ('wt', 0, 1, (select cost from parts where partnum = '1'));

select * from shipped_view;

update shipped_view set value = 11
    from int4_tbl a join int4_tbl b
      on (a.f1 = (select f1 from int4_tbl c where c.f1=b.f1))
    where ordnum = a.f1;

select * from shipped_view;

select f1, ss1 as relabel from
    (select *, (select sum(f1) from int4_tbl b where f1 >= a.f1) as ss1
     from int4_tbl a) ss;

--
-- Test cases involving PARAM_EXEC parameters and min/max index optimizations.
-- Per bug report from David Sanchez i Gregori.
--

select * from (
  select max(unique1) from tenk1 as a
  where exists (select 1 from tenk1 as b where b.thousand = a.unique2)
) ss;

select * from (
  select min(unique1) from tenk1 as a
  where not exists (select 1 from tenk1 as b where b.unique2 = 10000)
) ss;


--
-- Test cases for interactions between PARAM_EXEC, subplans and array
-- subscripts
--

-- check that array subscription doesn't conflict with PARAM_EXEC (see #19370)
SELECT (array[1,2])[(SELECT g.i)] FROM generate_series(1, 1) g(i);
SELECT (array[1,2])[(SELECT g.i):(SELECT g.i + 1)] FROM generate_series(1, 1) g(i);


--
-- Test that an IN implemented using a UniquePath does unique-ification
-- with the right semantics, as per bug #4113.  (Unfortunately we have
-- no simple way to ensure that this test case actually chooses that type
-- of plan, but it does in releases 7.4-8.3.  Note that an ordering difference
-- here might mean that some other plan type is being used, rendering the test
-- pointless.)
--

create temp table numeric_table (num_col numeric);
insert into numeric_table values (1), (1.000000000000000000001), (2), (3);

create temp table float_table (float_col float8);
insert into float_table values (1), (2), (3);

select * from float_table
  where float_col in (select num_col from numeric_table);

select * from numeric_table
  where num_col in (select float_col from float_table);

--
-- Test that a semijoin implemented by unique-ifying the RHS can explore
-- different paths of the RHS rel.
--

create table semijoin_unique_tbl (a int, b int);
insert into semijoin_unique_tbl select i%10, i%10 from generate_series(1,1000)i;
create index on semijoin_unique_tbl(a, b);
analyze semijoin_unique_tbl;

-- Ensure that we get a plan with Unique + IndexScan
select plan like '%Unique%Output: t3.a, t3.b%using semijoin_unique_tbl_a_b_idx on public.semijoin_unique_tbl t3%'
   and plan like '%t3.a = t1.a%'
   and plan like '%t2.a = t3.b%' as ordered_unique
from (select core_plan($plan$
explain (verbose, costs off)
select * from semijoin_unique_tbl t1, semijoin_unique_tbl t2
where (t1.a, t2.a) in (select a, b from semijoin_unique_tbl t3)
order by t1.a, t2.a
$plan$) as plan) p;
select a1, a2, count(*) from (
  select t1.a as a1, t2.a as a2 from semijoin_unique_tbl t1, semijoin_unique_tbl t2
  where (t1.a, t2.a) in (select a, b from semijoin_unique_tbl t3)
) pairs group by a1, a2 order by a1, a2;

-- Ensure that we can unique-ify expressions more complex than plain Vars
select plan like '%Sort Key: t1.a, t2.a%'
   and plan like '%t1.a = %t3.a + 1%'
   and plan like '%t2.a = (t3.b + 1)%'
   and plan like '%Group Key: (t3.a + 1), (t3.b + 1)%' as grouped_expressions
from (select core_plan($plan$
explain (verbose, costs off)
select * from semijoin_unique_tbl t1, semijoin_unique_tbl t2
where (t1.a, t2.a) in (select a+1, b+1 from semijoin_unique_tbl t3)
order by t1.a, t2.a
$plan$) as plan) p;
select a1, a2, count(*) from (
  select t1.a as a1, t2.a as a2 from semijoin_unique_tbl t1, semijoin_unique_tbl t2
  where (t1.a, t2.a) in (select a+1, b+1 from semijoin_unique_tbl t3)
) pairs group by a1, a2 order by a1, a2;

-- encourage use of parallel plans
set parallel_setup_cost=0;
set parallel_tuple_cost=0;
set min_parallel_table_scan_size=0;
set max_parallel_workers_per_gather=4;

set enable_indexscan to off;

-- Ensure that we get a parallel plan for the unique-ification
select plan like '%Unique%Gather Merge%Group Key: t3.a, t3.b%Parallel Seq Scan on public.semijoin_unique_tbl t3%' as parallel_unique
from (select core_plan($plan$
explain (verbose, costs off)
select * from semijoin_unique_tbl t1, semijoin_unique_tbl t2
where (t1.a, t2.a) in (select a, b from semijoin_unique_tbl t3)
order by t1.a, t2.a
$plan$) as plan) p;
select a1, a2, count(*) from (
  select t1.a as a1, t2.a as a2 from semijoin_unique_tbl t1, semijoin_unique_tbl t2
  where (t1.a, t2.a) in (select a, b from semijoin_unique_tbl t3)
) pairs group by a1, a2 order by a1, a2;

reset enable_indexscan;

reset max_parallel_workers_per_gather;
reset min_parallel_table_scan_size;
reset parallel_tuple_cost;
reset parallel_setup_cost;

drop table semijoin_unique_tbl;

create table unique_tbl_p (a int, b int) partition by range(a);
create table unique_tbl_p1 partition of unique_tbl_p for values from (0) to (5);
create table unique_tbl_p2 partition of unique_tbl_p for values from (5) to (10);
create table unique_tbl_p3 partition of unique_tbl_p for values from (10) to (20);
insert into unique_tbl_p select i%12, i from generate_series(0, 1000)i;
create index on unique_tbl_p1(a);
create index on unique_tbl_p2(a);
create index on unique_tbl_p3(a);
analyze unique_tbl_p;

set enable_partitionwise_join to on;

-- Ensure that the unique-ification works for partition-wise join
-- (Only one of the two joins will be done partitionwise, but that's good
-- enough for our purposes.)
select plan like '%Merge Cond: (t1.a = t2.a)%Merge Append%Sort Key: t1.a%'
   and plan like '%Unique%unique_tbl_p1 t3%Unique%unique_tbl_p2 t3%Unique%unique_tbl_p3 t3%' as partition_unique
from (select core_plan($plan$
explain (verbose, costs off)
select * from unique_tbl_p t1, unique_tbl_p t2
where (t1.a, t2.a) in (select a, a from unique_tbl_p t3)
order by t1.a, t2.a
$plan$) as plan) p;
select a1, a2, count(*) from (
  select t1.a as a1, t2.a as a2 from unique_tbl_p t1, unique_tbl_p t2
  where (t1.a, t2.a) in (select a, a from unique_tbl_p t3)
) pairs group by a1, a2 order by a1, a2;

reset enable_partitionwise_join;

drop table unique_tbl_p;

--
-- Test case for bug #4290: bogus calculation of subplan param sets
--

create temp table ta (id int primary key, val int);

insert into ta values(1,1);
insert into ta values(2,2);

create temp table tb (id int primary key, aval int);

insert into tb values(1,1);
insert into tb values(2,1);
insert into tb values(3,2);
insert into tb values(4,2);

create temp table tc (id int primary key, aid int);

insert into tc values(1,1);
insert into tc values(2,2);

select
  ( select min(tb.id) from tb
    where tb.aval = (select ta.val from ta where ta.id = tc.aid) ) as min_tb_id
from tc;

--
-- Test case for 8.3 "failed to locate grouping columns" bug
--

create temp table t1 (f1 numeric(14,0), f2 varchar(30));

select * from
  (select distinct f1, f2, (select f2 from t1 x where x.f1 = up.f1) as fs
   from t1 up) ss
group by f1,f2,fs;

--
-- Test case for bug #5514 (mishandling of whole-row Vars in subselects)
--

create temp table table_a(id integer);
insert into table_a values (42);

create temp view view_a as select * from table_a;

select view_a from view_a;
select (select view_a) from view_a;
select (select (select view_a)) from view_a;
select (select (a.*)::text) from view_a a;

--
-- Test case for bug #19037: no relation entry for relid N
--

select plan like '%Aggregate%Scan on int4_tbl%'
   and plan ~ '(SubPlan any|InitPlan array)' as aggregate_and_compare
from (select core_plan($plan$
explain (costs off)
select (1 = any(array_agg(f1))) = any (select false) from int4_tbl
$plan$) as plan) p;

select (1 = any(array_agg(f1))) = any (select false) from int4_tbl;

--
-- Check that whole-row Vars reading the result of a subselect don't include
-- any junk columns therein
--

select q from (select max(f1) from int4_tbl group by f1 order by f1) q;
with q as (select max(f1) from int4_tbl group by f1 order by f1)
  select q from q;

--
-- Test case for sublinks pulled up into joinaliasvars lists in an
-- inherited update/delete query
--

begin;  --  this shouldn't delete anything, but be safe

delete from road
where exists (
  select 1
  from
    int4_tbl cross join
    ( select f1, array(select q1 from int8_tbl) as arr
      from text_tbl ) ss
  where road.name = ss.f1 );

rollback;

--
-- Test case for sublinks pushed down into subselects via join alias expansion
--

select
  (select sq1) as qq1
from
  (select exists(select 1 from int4_tbl where f1 = q2) as sq1, 42 as dummy
   from int8_tbl) sq0
  join
  int4_tbl i4 on dummy = i4.f1;

-- Likewise, but with the sublink inserted into a whole-row reference.

select 1 from ((select (select 1) as x) ss1 cross join int4_tbl i4) j
  where (select 1 where j is null) is null;

select 1 from ((select (select 1) as x) ss1 cross join int4_tbl i4) j
  where (1, 1) in (select (j is null)::int, count(*) from int4_tbl);

--
-- Test case for subselect within UPDATE of INSERT...ON CONFLICT DO UPDATE
--
create temp table upsert(key int4 primary key, val text);
insert into upsert values(1, 'val') on conflict (key) do update set val = 'not seen';
insert into upsert values(1, 'val') on conflict (key) do update set val = 'seen with subselect ' || (select f1 from int4_tbl where f1 != 0 limit 1)::text;

select * from upsert;

with aa as (select 'int4_tbl' u from int4_tbl limit 1)
insert into upsert values (1, 'x'), (999, 'y')
on conflict (key) do update set val = (select u from aa)
returning *;

--
-- Test case for cross-type partial matching in hashed subplan (bug #7597)
--

create temp table outer_7597 (f1 int4, f2 int4);
insert into outer_7597 values (0, 0);
insert into outer_7597 values (1, 0);
insert into outer_7597 values (0, null);
insert into outer_7597 values (1, null);

create temp table inner_7597(c1 int8, c2 int8);
insert into inner_7597 values(0, null);

select * from outer_7597 where (f1, f2) not in (select * from inner_7597);

--
-- Similar test case using text that verifies that collation
-- information is passed through by execTuplesEqual() in nodeSubplan.c
-- (otherwise it would error in texteq())
--

create temp table outer_text (f1 text, f2 text);
insert into outer_text values ('a', 'a');
insert into outer_text values ('b', 'a');
insert into outer_text values ('a', null);
insert into outer_text values ('b', null);

create temp table inner_text (c1 text, c2 text);
insert into inner_text values ('a', null);
insert into inner_text values ('123', '456');

select * from outer_text where (f1, f2) not in (select * from inner_text);

--
-- Another test case for cross-type hashed subplans: comparison of
-- inner-side values must be done with appropriate operator
--

select plan like '%''foo''::text%Append%'
   and regexp_count(plan, 'Output: ''bar''::name') = 2 as cross_type_any
from (select core_plan($plan$
explain (verbose, costs off)
select 'foo'::text in (select 'bar'::name union all select 'bar'::name)
$plan$) as plan) p;
-- Duplicates must not multiply matches. A NULL defeats a definite miss.
select x, x in (select n from (values ('bar'::name), ('bar'), (null)) s(n)) as found,
       x in (select n from (values ('bar'::name), ('bar')) s(n)) as found_nonnull
from (values ('bar'::text), ('foo'), (null)) v(x)
order by x;
-- Probe a large duplicate set and distinguish a NULL key from a miss.
create temp table probe_names (n name);
insert into probe_names select ('item-' || (i % 100))::name from generate_series(1,1000) i;
insert into probe_names values (null);
analyze probe_names;
select x, x in (select n from probe_names) as all_names,
       x in (select n from probe_names group by n having count(*) > 1) as repeated_names
from (values ('item-4'::text), ('missing'), (null)) v(x) order by x;
drop table probe_names;

select 'foo'::text in (select 'bar'::name union all select 'bar'::name);

--
-- Test that we don't try to hash nested records (bug #17363)
-- (Hashing could be supported, but for now we don't)
--

select plan like '%ANY%SubPlan%Materialize%(1)%::record%'
   and plan not like '%hashed%' as nested_non_hash
from (select core_plan($plan$
explain (verbose, costs off)
select row(row(row(1))) = any (select row(row(1)))
$plan$) as plan) p;

select row(row(row(1))) = any (select row(row(1)));

--
-- Test case for premature memory release during hashing of subplan output
--

select '1'::text in (select '1'::name union all select '1'::name);

--
-- Test that we don't try to use a hashed subplan if the simplified
-- testexpr isn't of the right shape
--

-- this fails by default, of course
select * from int8_tbl where q1 in (select c1 from inner_text);

--
-- Test resolution of hashed vs non-hashed implementation of EXISTS subplan
--
select plan ~ 'hashed SubPlan|Strategy: Hash Inner'
   and plan like '%OR (%ten < 0%'
   and plan like '%tenk1_unique1 on tenk1 k%' as hash_membership
from (select core_plan($plan$
explain (costs off)
select count(*) from tenk1 t
where (exists(select 1 from tenk1 k where k.unique1 = t.unique2) or ten < 0)
$plan$) as plan) p;
select count(*) from tenk1 t
where (exists(select 1 from tenk1 k where k.unique1 = t.unique2) or ten < 0);

select plan like '%OR (%ten < 0%'
   and plan like '%Index Cond: (thousand = 1)%'
   and plan like '%Index Cond: (unique1 = t.unique2)%'
   and plan not like '%Hash Inner%'
   and plan not like '%hashed SubPlan%' as parameter_probe
from (select core_plan($plan$
explain (costs off)
select count(*) from tenk1 t
where (exists(select 1 from tenk1 k where k.unique1 = t.unique2) or ten < 0)
  and thousand = 1
$plan$) as plan) p;
select count(*) from tenk1 t
where (exists(select 1 from tenk1 k where k.unique1 = t.unique2) or ten < 0)
  and thousand = 1;

-- It's possible for the same EXISTS to get resolved both ways
create temp table exists_tbl (c1 int, c2 int, c3 int) partition by list (c1);
create temp table exists_tbl_null partition of exists_tbl for values in (null);
create temp table exists_tbl_def partition of exists_tbl default;
insert into exists_tbl select x, x/2, x+1 from generate_series(0,10) x;
analyze exists_tbl;
select plan ~ 'hashed SubPlan|Strategy: Hash Inner'
   and plan ~ 'Strategy: Rescan|t1_1\.c1 = c2'
   and regexp_count(plan, 'OR \([^)]*c3 < 0') = 2 as partition_strategies
from (select core_plan($plan$
explain (costs off)
select * from exists_tbl t1
  where (exists(select 1 from exists_tbl t2 where t1.c1 = t2.c2) or c3 < 0)
$plan$) as plan) p;
insert into exists_tbl values (null, null, -1), (null, null, 1);
select * from exists_tbl t1
where t1.c1 is null
  and (exists(select 1 from exists_tbl t2 where t1.c1 = t2.c2) or c3 < 0);
select * from exists_tbl t1
  where (exists(select 1 from exists_tbl t2 where t1.c1 = t2.c2) or c3 < 0);

--
-- Test case for planner bug with nested EXISTS handling
--
select a.thousand from tenk1 a, tenk1 b
where a.thousand = b.thousand
  and exists ( select 1 from tenk1 c where b.hundred = c.hundred
                   and not exists ( select 1 from tenk1 d
                                    where a.thousand = d.thousand ) );

--
-- Check that nested sub-selects are not pulled up if they contain volatiles
--
select plan like '%InitPlan expr%InitPlan expr%'
   and plan ~ 'now\(\)|CURRENT_TIMESTAMP' as uncorrelated_time
from (select core_plan($plan$
explain (verbose, costs off)
  select x, x from
    (select (select now()) as x from (values(1),(2)) v(y)) ss
$plan$) as plan) p;
select x = now() as first_value, x = now() as second_value
from (select (select now()) as x from (values(1),(2)) v(y)) ss;
select plan like '%Output: ss.x, ss.x%'
   and plan like '%InitPlan expr%'
   and regexp_count(plan, 'Output: random\(\)') = 1 as shared_random
from (select core_plan($plan$
explain (verbose, costs off)
  select x, x from
    (select (select random()) as x from (values(1),(2)) v(y)) ss
$plan$) as plan) p;
select count(*), bool_and(x = x) as same_row, min(x) = max(x) as shared
from (select (select random()) as x from (values(1),(2)) v(y)) ss;
select plan like '%SubPlan expr%column1 = %column1%'
   and plan ~ 'now\(\)|CURRENT_TIMESTAMP' as correlated_time
from (select core_plan($plan$
explain (verbose, costs off)
  select x, x from
    (select (select now() where y=y) as x from (values(1),(2)) v(y)) ss
$plan$) as plan) p;
select y, x = now() as first_value, x = now() as second_value
from (select y, (select now() where y=y) as x from (values(1),(2),(null)) v(y)) ss
order by y;
select plan like '%Output: ss.x, ss.x%SubPlan expr%column1 = %column1%'
   and regexp_count(plan, 'Output: random\(\)') = 1 as random_per_row
from (select core_plan($plan$
explain (verbose, costs off)
  select x, x from
    (select (select random() where y=y) as x from (values(1),(2)) v(y)) ss
$plan$) as plan) p;
select y, x = x as shared, x >= 0 and x < 1 as in_range
from (select y, (select random() where y=y) as x from (values(1),(2),(null)) v(y)) ss
order by y;

-- Each qualifying outer row gets one value shared by both references.
create temp sequence corr_calls;
select count(distinct x), bool_and(x = x)
from (select (select nextval('corr_calls') where y=y) as x from (values(1),(2),(null)) v(y)) ss;
select currval('corr_calls');
drop sequence corr_calls;

--
-- Test rescan of a hashed subplan (the use of random() is to prevent the
-- sub-select from being pulled up, which would result in not hashing)
--
select plan ~ 'hashed SubPlan|ARRAY\(InitPlan'
   and plan like '%i.unique1 = o.unique1%'
   and plan like '%int4_tbl.f1 <= o.hundred%' as correlated_membership
from (select core_plan($plan$
explain (verbose, costs off)
select sum(ss.tst::int) from
  onek o cross join lateral (
  select i.ten in (select f1 from int4_tbl where f1 <= o.hundred) as tst,
         random() as r
  from onek i where i.unique1 = o.unique1 ) ss
where o.ten = 0
$plan$) as plan) p;
-- Alternate empty and populated inputs. Each change must revisit the inner set.
select plan like '%Function Scan on generate_series k (actual rows=40.00 loops=4)%' as refreshed
from (select core_plan($plan$
explain (costs off, analyze, buffers off, timing off, summary off)
select o.id, s.hit
from (values (1,-1), (2,1), (3,-1), (4,2)) o(id,hundred)
cross join lateral (
  select i.ten in (select k % 8 from generate_series(1,256) k where k % 8 <= o.hundred) as hit, random() as r
  from (values (1)) i(ten)
) s order by o.id
$plan$) as plan) p;
select o.id, s.hit
from (values (1,-1), (2,1), (3,-1), (4,2)) o(id,hundred)
cross join lateral (
  select i.ten in (select k % 8 from generate_series(1,256) k where k % 8 <= o.hundred) as hit, random() as r
  from (values (1)) i(ten)
) s order by o.id;

select sum(ss.tst::int) from
  onek o cross join lateral (
  select i.ten in (select f1 from int4_tbl where f1 <= o.hundred) as tst,
         random() as r
  from onek i where i.unique1 = o.unique1 ) ss
where o.ten = 0;

--
-- Test rescan of a hashed subplan that is referenced more than once (here
-- the equivalence class produces two copies of it in the scan filter)
--
select plan like '%two = %ANY%AND%four = %ANY%'
   and plan like '%SubPlan expr%Aggregate%' as shared_set
from (select core_plan($plan$
explain (costs off)
select i4.f1, (select count(*) from onek
               where two = four and two = (0 in (select i4.f1))::int)
from int4_tbl i4 order by i4.f1
$plan$) as plan) p;
-- Different counts for 0 and 1 make stale copies of the same test visible.
select v.id, (select count(*) from (values (0,0),(1,1),(1,1),(0,1)) t(two,four)
              where two = four and two = (0 in (select v.f1 from generate_series(1,256)))::int)
from (values (1,0), (2,1), (3,0), (4,null)) v(id,f1)
order by v.id;

select i4.f1, (select count(*) from onek
               where two = four and two = (0 in (select i4.f1))::int)
from int4_tbl i4 order by i4.f1;

--
-- Test rescan of a hashed SetOp node
--
begin;
set local enable_sort = off;

select plan like '%HashSetOp Except%'
   and plan like '%onek i1%Index Cond: (unique1 = o.unique1)%'
   and plan like '%onek i2%Index Cond: (unique1 = o.unique2)%' as hash_except
from (select core_plan($plan$
explain (costs off)
select count(*) from
  onek o cross join lateral (
    select * from onek i1 where i1.unique1 = o.unique1
    except
    select * from onek i2 where i2.unique1 = o.unique2
  ) ss
where o.ten = 1
$plan$) as plan) p;
select o.id, s.unique1 from (values (1,1,2), (2,2,2), (3,2,1)) o(id,unique1,unique2)
left join lateral (
  select unique1 from onek i1 where i1.unique1 = o.unique1
  except
  select unique1 from onek i2 where i2.unique1 = o.unique2
) s on true order by o.id;

select count(*) from
  onek o cross join lateral (
    select * from onek i1 where i1.unique1 = o.unique1
    except
    select * from onek i2 where i2.unique1 = o.unique2
  ) ss
where o.ten = 1;

rollback;

--
-- Test rescan of a sorted SetOp node
--
begin;
set local enable_hashagg = off;

select plan like '%SetOp Except%Sort Key: i1.unique1%Sort Key: i2.unique1%'
   and plan not like '%HashSetOp%'
   and plan like '%onek i1%Index Cond: (unique1 = o.unique1)%'
   and plan like '%onek i2%Index Cond: (unique1 = o.unique2)%' as sorted_except
from (select core_plan($plan$
explain (costs off)
select count(*) from
  onek o cross join lateral (
    select * from onek i1 where i1.unique1 = o.unique1
    except
    select * from onek i2 where i2.unique1 = o.unique2
  ) ss
where o.ten = 1
$plan$) as plan) p;
select o.id, s.unique1 from (values (1,1,2), (2,2,2), (3,2,1)) o(id,unique1,unique2)
left join lateral (
  select unique1 from onek i1 where i1.unique1 = o.unique1
  except
  select unique1 from onek i2 where i2.unique1 = o.unique2
) s on true order by o.id;

select count(*) from
  onek o cross join lateral (
    select * from onek i1 where i1.unique1 = o.unique1
    except
    select * from onek i2 where i2.unique1 = o.unique2
  ) ss
where o.ten = 1;

rollback;

--
-- Test rescan of a RecursiveUnion node
--
select plan like '%Cache Key: o.four%Recursive Union%WorkTable Scan on x%a < 10%' as recursive_rescan
from (select core_plan($plan$
explain (costs off)
select sum(o.four), sum(ss.a) from
  onek o cross join lateral (
    with recursive x(a) as
      (select o.four as a
       union
       select a + 1 from x
       where a < 10)
    select * from x
  ) ss
where o.ten = 1
$plan$) as plan) p;

select sum(o.four), sum(ss.a) from
  onek o cross join lateral (
    with recursive x(a) as
      (select o.four as a
       union
       select a + 1 from x
       where a < 10)
    select * from x
  ) ss
where o.ten = 1;

--
-- Test rescan of an initplan moved to a lower plan node by setrefs.c, here
-- from a removed single-child Append
--
create temp table rescan_ptbl (a int) partition by list (a);
create temp table rescan_ptbl_1 partition of rescan_ptbl for values in (1);
insert into rescan_ptbl values (1);

select regexp_count(plan, 'Scan on rescan_ptbl') = 1
   and plan like '%Scan on rescan_ptbl_1%'
   and plan like '%InitPlan expr%' as one_partition
from (select core_plan($plan$
explain (costs off)
select v.x, s.y from (values (1), (2)) v(x),
  lateral (select (select v.x) as y from rescan_ptbl offset 0) s
  where s.y > 0
$plan$) as plan) p;

select v.x, s.y from (values (1), (2)) v(x),
  lateral (select (select v.x) as y from rescan_ptbl offset 0) s
  where s.y > 0;

--
-- Check we don't misoptimize a NOT IN where the subquery returns no rows.
--
create temp table notinouter (a int);
create temp table notininner (b int not null);
insert into notinouter values (null), (1);

select * from notinouter where a not in (select b from notininner);

--
-- Check we behave sanely in corner case of empty SELECT list (bug #8648)
--
create temp table nocolumns();
select exists(select * from nocolumns);

--
-- Check behavior with a SubPlan in VALUES (bug #14924)
--
select val.x
  from generate_series(1,10) as s(i),
  lateral (
    values ((select s.i + 1)), (s.i + 101)
  ) as val(x)
where s.i < 10 and (select val.x) < 110;

-- another variant of that (bug #16213)
select plan like '%Values Scan%'
   and plan ~ 'SubPlan any|InitPlan array' as boolean_values
from (select core_plan($plan$
explain (verbose, costs off)
select * from
(values
  (3 not in (select * from (values (1), (2)) ss1)),
  (false)
) ss
$plan$) as plan) p;
select pg_typeof(b) from (values (3 not in (values (1),(2))), (false)) v(b);

select * from
(values
  (3 not in (select * from (values (1), (2)) ss1)),
  (false)
) ss;

--
-- Check sane behavior with nested IN SubLinks
--
select plan like '%CASE WHEN%ANY%THEN int4_tbl.f1 ELSE NULL::integer END = b.ten%'
   and plan like '%tenk1_unique1 on public.tenk1 a%' as nested_membership
from (select core_plan($plan$
explain (verbose, costs off)
select * from int4_tbl where
  (case when f1 in (select unique1 from tenk1 a) then f1 else null end) in
  (select ten from tenk1 b)
$plan$) as plan) p;
select * from int4_tbl where
  (case when f1 in (select unique1 from tenk1 a) then f1 else null end) in
  (select ten from tenk1 b);

--
-- Check for incorrect optimization when IN subquery contains a SRF
--
select plan like '%Semi Join%Filter: %f1 = %ProjectSet%generate_series(1, 50)%Group Key: i.f1%' as filter_after_expansion
from (select core_plan($plan$
explain (verbose, costs off)
select * from int4_tbl o where (f1, f1) in
  (select f1, generate_series(1,50) / 10 g from int4_tbl i group by f1)
$plan$) as plan) p;
select count(*) as expanded, count(*) filter (where f1 = g) as matching
from (select f1, generate_series(1,50) / 10 g from int4_tbl group by f1) s;
select * from int4_tbl o where (f1, f1) in
  (select f1, generate_series(1,50) / 10 g from int4_tbl i group by f1);

--
-- check for over-optimization of whole-row Var referencing an Append plan
--
select (select q from
         (select 1,2,3 where f1 > 0
          union all
          select 4,5,6.0 where f1 <= 0
         ) q )
from int4_tbl;

--
-- Check for sane handling of a lateral reference in a subquery's quals
-- (most of the complication here is to prevent the test case from being
-- flattened too much)
--
select plan like '%i4.f1 >= 0%Append%Filter: (i4.f1 > 1)%Sort Key: %random()%Output: true, 2%' as filtered_append
from (select core_plan($plan$
explain (verbose, costs off)
select * from
    int4_tbl i4,
    lateral (
        select i4.f1 > 1 as b, 1 as id
        from (select random() order by 1) as t1
      union all
        select true as b, 2 as id
    ) as t2
where b and f1 >= 0
$plan$) as plan) p;

select * from
    int4_tbl i4,
    lateral (
        select i4.f1 > 1 as b, 1 as id
        from (select random() order by 1) as t1
      union all
        select true as b, 2 as id
    ) as t2
where b and f1 >= 0;

--
-- Check that volatile quals aren't pushed down past a DISTINCT:
-- nextval() should not be called more than the nominal number of times
--
create temp sequence ts1;

select * from
  (select distinct ten from tenk1) ss
  where ten < 10 + nextval('ts1')
  order by 1;

select nextval('ts1');

--
-- Check that volatile quals aren't pushed down past a set-returning function;
-- while a nonvolatile qual can be, if it doesn't reference the SRF.
--
create function tattle(x int, y int) returns bool
volatile language plpgsql as $$
begin
  raise notice 'x = %, y = %', x, y;
  return x > y;
end$$;

select plan ~ 'Filter: tattle\((ss\.x|9), 8\)'
   and plan like '%ProjectSet%'
   and plan not like '%One-Time Filter%' as volatile_filter
from (select core_plan($plan$
explain (verbose, costs off)
select * from
  (select 9 as x, unnest(array[1,2,3,11,12,13]) as u) ss
  where tattle(x, 8)
$plan$) as plan) p;

select * from
  (select 9 as x, unnest(array[1,2,3,11,12,13]) as u) ss
  where tattle(x, 8);

-- if we pretend it's stable, we get different results:
alter function tattle(x int, y int) stable;

select plan like '%ProjectSet%Result%Filter: tattle(9, 8)%' as constant_filter
from (select core_plan($plan$
explain (verbose, costs off)
select * from
  (select 9 as x, unnest(array[1,2,3,11,12,13]) as u) ss
  where tattle(x, 8)
$plan$) as plan) p;

select * from
  (select 9 as x, unnest(array[1,2,3,11,12,13]) as u) ss
  where tattle(x, 8);

-- although even a stable qual should not be pushed down if it references SRF
select plan ~ 'Filter: tattle\((ss\.x, ss\.u|9, unnest)'
   and plan like '%ProjectSet%' as set_dependent_filter
from (select core_plan($plan$
explain (verbose, costs off)
select * from
  (select 9 as x, unnest(array[1,2,3,11,12,13]) as u) ss
  where tattle(x, u)
$plan$) as plan) p;

select * from
  (select 9 as x, unnest(array[1,2,3,11,12,13]) as u) ss
  where tattle(x, u);

--
-- check that an upper-level qual is not pushed down if it references a grouped
-- Var whose underlying expression contains SRFs
--
select plan like '%Filter: (ss.g = 1)%Group Key: %generate_series(1, tenk1.ten)%ProjectSet%' as filter_after_group
from (select core_plan($plan$
explain (verbose, costs off)
select * from
  (select generate_series(1, ten) as g, count(*) from tenk1 group by 1) ss
  where ss.g = 1
$plan$) as plan) p;

select * from
  (select generate_series(1, ten) as g, count(*) from tenk1 group by 1) ss
  where ss.g = 1;

--
-- check that an upper-level qual is not pushed down if it references a grouped
-- Var whose underlying expression contains volatile functions
--
alter function tattle(x int, y int) volatile;

select plan like '%Filter: ss.v%Group Key: %tattle(3, tenk1.ten)%'
   and plan not like '%Filter: tattle%' as filter_after_group
from (select core_plan($plan$
explain (verbose, costs off)
select * from
  (select tattle(3, ten) as v, count(*) from tenk1 where unique1 < 3 group by 1) ss
  where ss.v
$plan$) as plan) p;

select * from
  (select tattle(3, ten) as v, count(*) from tenk1 where unique1 < 3 group by 1) ss
  where ss.v;

-- if we pretend it's stable, we get different results:
alter function tattle(x int, y int) stable;

select plan like '%Group Key: %tattle(3, tenk1.ten)%Filter: tattle(3, tenk1.ten)%' as filter_before_group
from (select core_plan($plan$
explain (verbose, costs off)
select * from
  (select tattle(3, ten) as v, count(*) from tenk1 where unique1 < 3 group by 1) ss
  where ss.v
$plan$) as plan) p;

select * from
  (select tattle(3, ten) as v, count(*) from tenk1 where unique1 < 3 group by 1) ss
  where ss.v;

drop function tattle(x int, y int);

--
-- check that an upper-level qual is not pushed down if its operator is from a
-- different btree opfamily than the subquery's grouping eqop
--
BEGIN;

CREATE TYPE t_rec AS (x numeric);
CREATE TEMP TABLE pdt (id int, a t_rec);
INSERT INTO pdt VALUES
  (1, ROW(1.00)::t_rec),
  (2, ROW(1.0)::t_rec),
  (3, ROW(2)::t_rec);

-- DISTINCT ON: conflict, qual stays in outer query
EXPLAIN (COSTS OFF)
SELECT * FROM (SELECT DISTINCT ON (a) id, a FROM pdt ORDER BY a, id) s
WHERE a *= ROW(1.0)::t_rec;

SELECT * FROM (SELECT DISTINCT ON (a) id, a FROM pdt ORDER BY a, id) s
WHERE a *= ROW(1.0)::t_rec;

-- Window function PARTITION BY: conflict, qual stays outside the WindowAgg
EXPLAIN (COSTS OFF)
SELECT * FROM (
  SELECT id, a, count(*) OVER (PARTITION BY a) AS cnt FROM pdt
) s
WHERE a *= ROW(1.0)::t_rec;

SELECT * FROM (
  SELECT id, a, count(*) OVER (PARTITION BY a) AS cnt FROM pdt
) s
WHERE a *= ROW(1.0)::t_rec;

-- Plain DISTINCT: conflict, qual stays in outer query
EXPLAIN (COSTS OFF)
SELECT * FROM (SELECT DISTINCT a FROM pdt) s WHERE a *= ROW(1.0)::t_rec;

SELECT * FROM (SELECT DISTINCT a FROM pdt) s WHERE a *= ROW(1.0)::t_rec;

-- Positive: compatible opfamily, safe to push past the grouping
EXPLAIN (COSTS OFF)
SELECT * FROM (SELECT DISTINCT ON (a) id, a FROM pdt ORDER BY a, id) s
WHERE a = ROW(1.0)::t_rec;

SELECT * FROM (SELECT DISTINCT ON (a) id, a FROM pdt ORDER BY a, id) s
WHERE a = ROW(1.0)::t_rec;

-- Simple CASE: the arg is compared by each WHEN, so the same rules apply.
-- The relabeled arg is compared by oid's "=", not the grouping eqop.
EXPLAIN (COSTS OFF)
SELECT * FROM (SELECT DISTINCT id FROM pdt) s
WHERE (CASE id::oid WHEN 1 THEN 1 ELSE 0 END) = 1;

-- Positive: compatible opfamily, safe to push past the grouping
EXPLAIN (COSTS OFF)
SELECT * FROM (SELECT DISTINCT id FROM pdt) s
WHERE (CASE id WHEN 1 THEN 1 ELSE 0 END) = 1;

-- Set operations: any operation other than UNION ALL groups rows by equality,
-- so the same opfamily-mismatch rules apply.
CREATE TEMP TABLE u1 (a t_rec);
CREATE TEMP TABLE u2 (a t_rec);
INSERT INTO u1 VALUES (ROW(1.00)::t_rec), (ROW(1.0)::t_rec);
INSERT INTO u2 VALUES (ROW(1.0)::t_rec);

-- UNION: conflict, qual stays in outer query
select plan like '%Group Key: u1.a%'
   and plan like '%Filter: %a *= ''(1.0)''::t_rec%Append%Scan on u1%Scan on u2%' as image_after_group
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM (SELECT a FROM u1 UNION SELECT a FROM u2) s
WHERE a *= ROW(1.0)::t_rec
$plan$) as plan) p;

SELECT * FROM (SELECT a FROM u1 UNION SELECT a FROM u2) s
WHERE a *= ROW(1.0)::t_rec;

-- INTERSECT: same
select plan like '%Filter: (s.a *= ''(1.0)''::t_rec)%SetOp Intersect%'
   and plan not like '%Intersect All%' as image_after_intersect
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM (SELECT a FROM u1 INTERSECT SELECT a FROM u2) s
WHERE a *= ROW(1.0)::t_rec
$plan$) as plan) p;

SELECT * FROM (SELECT a FROM u1 INTERSECT SELECT a FROM u2) s
WHERE a *= ROW(1.0)::t_rec;

-- INTERSECT ALL: still groups
select plan like '%Filter: (s.a *= ''(1.0)''::t_rec)%SetOp Intersect All%' as image_after_intersect_all
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM (SELECT a FROM u1 INTERSECT ALL SELECT a FROM u2) s
WHERE a *= ROW(1.0)::t_rec
$plan$) as plan) p;

SELECT * FROM (SELECT a FROM u1 INTERSECT ALL SELECT a FROM u2) s
WHERE a *= ROW(1.0)::t_rec;

-- UNION ALL of (UNION ...): an inner grouping node still exposes the
-- conflict to a qual pushed down through the outer UNION ALL.
select plan like '%Filter: (s.a *= ''(1.0)''::t_rec)%Append%Group Key: u1.a%Append%Scan on u2%Scan on u2%' as image_after_append
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM (
  (SELECT a FROM u1 UNION SELECT a FROM u2)
  UNION ALL
  SELECT a FROM u2
) s
WHERE a *= ROW(1.0)::t_rec
$plan$) as plan) p;

SELECT * FROM (
  (SELECT a FROM u1 UNION SELECT a FROM u2)
  UNION ALL
  SELECT a FROM u2
) s
WHERE a *= ROW(1.0)::t_rec;

-- UNION ALL only: no grouping anywhere, pushdown remains allowed.
EXPLAIN (COSTS OFF)
SELECT * FROM (SELECT a FROM u1 UNION ALL SELECT a FROM u2) s
WHERE a *= ROW(1.0)::t_rec;

SELECT * FROM (SELECT a FROM u1 UNION ALL SELECT a FROM u2) s
WHERE a *= ROW(1.0)::t_rec;

ROLLBACK;

--
-- Test that LIMIT can be pushed to SORT through a subquery that just projects
-- columns.  We check for that having happened by looking to see if EXPLAIN
-- ANALYZE shows that a top-N sort was used.  We must suppress or filter away
-- all the non-invariant parts of the EXPLAIN ANALYZE output.
--
create table sq_limit (pk int primary key, c1 int, c2 int);
insert into sq_limit values
    (1, 1, 1),
    (2, 2, 2),
    (3, 3, 3),
    (4, 4, 4),
    (5, 1, 1),
    (6, 2, 2),
    (7, 3, 3),
    (8, 4, 4);

create function explain_sq_limit() returns setof text language plpgsql as
$$
declare ln text;
begin
    for ln in
        explain (analyze, summary off, timing off, costs off, buffers off)
        select * from (select pk,c2 from sq_limit order by c1,pk) as x limit 3
    loop
        ln := regexp_replace(ln, 'Memory: \S*',  'Memory: xxx');
        return next ln;
    end loop;
end;
$$;

select * from explain_sq_limit();

select * from (select pk,c2 from sq_limit order by c1,pk) as x limit 3;

drop function explain_sq_limit();

drop table sq_limit;

--
-- Ensure that backward scan direction isn't propagated into
-- expression subqueries (bug #15336)
--

begin;

declare c1 scroll cursor for
 select * from generate_series(1,4) i
  where i <> all (values (2),(3));

move forward all in c1;
fetch backward all in c1;

commit;

--
-- Check that JsonConstructorExpr is treated as non-strict, and thus can be
-- wrapped in a PlaceHolderVar
--

begin;

create temp table json_tab (a int);
insert into json_tab values (1);

select plan like '%Left Join%Join Filter: false%One-Time Filter: false%'
   and plan like '%JSON_ARRAY(1, t2.a RETURNING json)%' as skip_inner
from (select core_plan($plan$
explain (verbose, costs off)
select * from json_tab t1 left join (select json_array(1, a) from json_tab t2) s on false
$plan$) as plan) p;

select * from json_tab t1 left join (select json_array(1, a) from json_tab t2) s on false;

rollback;

--
-- Verify that we correctly flatten cases involving a subquery output
-- expression that doesn't need to be wrapped in a PlaceHolderVar
--

select plan like '%relname = ''tenk1''%attrelid = c.oid%attnum = 1%' as catalog_keys
from (select core_plan($plan$
explain (costs off)
select tname, attname from (
select relname::information_schema.sql_identifier as tname, * from
  (select * from pg_class c) ss1) ss2
  right join pg_attribute a on a.attrelid = ss2.oid
where tname = 'tenk1' and attnum = 1
$plan$) as plan) p;
select pg_typeof(relname::information_schema.sql_identifier)
from pg_class where relname = 'tenk1';

select tname, attname from (
select relname::information_schema.sql_identifier as tname, * from
  (select * from pg_class c) ss1) ss2
  right join pg_attribute a on a.attrelid = ss2.oid
where tname = 'tenk1' and attnum = 1;

-- Check behavior when there's a lateral reference in the output expression
select plan like '%Sort Key: t1.ten%Group Key: t1.ten%Right Join%t2.fivethous = t1.unique1%'
   and plan like '%sum((t1.ten + t2.ten))%' as aggregate_after_join
from (select core_plan($plan$
explain (verbose, costs off)
select t1.ten, sum(x) from
  tenk1 t1 left join lateral (
    select t1.ten + t2.ten as x, t2.fivethous from tenk1 t2
  ) ss on t1.unique1 = ss.fivethous
group by t1.ten
order by t1.ten
$plan$) as plan) p;

select t1.ten, sum(x) from
  tenk1 t1 left join lateral (
    select t1.ten + t2.ten as x, t2.fivethous from tenk1 t2
  ) ss on t1.unique1 = ss.fivethous
group by t1.ten
order by t1.ten;

select plan like '%Sort Key: t1.q1, %t2.q1 + t3.q1%Left Join%t2.q2 = t3.q2%Left Join%t1.q2 = t2.q2%' as sum_after_join
from (select core_plan($plan$
explain (verbose, costs off)
select t1.q1, x from
  int8_tbl t1 left join
  (int8_tbl t2 left join
   lateral (select t2.q1+t3.q1 as x, * from int8_tbl t3) t3 on t2.q2 = t3.q2)
  on t1.q2 = t2.q2
order by 1, 2
$plan$) as plan) p;

select t1.q1, x from
  int8_tbl t1 left join
  (int8_tbl t2 left join
   lateral (select t2.q1+t3.q1 as x, * from int8_tbl t3) t3 on t2.q2 = t3.q2)
  on t1.q2 = t2.q2
order by 1, 2;

-- strict expressions containing variables of rels under the same lowest
-- nulling outer join can escape being wrapped
select plan like '%Sort Key: t1.q1, %t2.q1 + 1%Right Join%t2.q2 = t1.q2%Hash Join%t2.q2 = t3.q2%' as inner_projection
from (select core_plan($plan$
explain (verbose, costs off)
select t1.q1, x from
  int8_tbl t1 left join
  (int8_tbl t2 inner join
   lateral (select t2.q1+1 as x, * from int8_tbl t3) t3 on t2.q2 = t3.q2)
  on t1.q2 = t2.q2
order by 1, 2
$plan$) as plan) p;

select t1.q1, x from
  int8_tbl t1 left join
  (int8_tbl t2 inner join
   lateral (select t2.q1+1 as x, * from int8_tbl t3) t3 on t2.q2 = t3.q2)
  on t1.q2 = t2.q2
order by 1, 2;

-- otherwise we need to wrap the strict expressions
select plan like '%Sort Key: t1.q1, %t2.q1 + 1%Right Join%t2.q2 = t1.q2%Left Join%t2.q1 + 1%t2.q2 = t3.q2%' as nullable_projection
from (select core_plan($plan$
explain (verbose, costs off)
select t1.q1, x from
  int8_tbl t1 left join
  (int8_tbl t2 left join
   lateral (select t2.q1+1 as x, * from int8_tbl t3) t3 on t2.q2 = t3.q2)
  on t1.q2 = t2.q2
order by 1, 2
$plan$) as plan) p;

select t1.q1, x from
  int8_tbl t1 left join
  (int8_tbl t2 left join
   lateral (select t2.q1+1 as x, * from int8_tbl t3) t3 on t2.q2 = t3.q2)
  on t1.q2 = t2.q2
order by 1, 2;

-- lateral references for simple Vars can escape being wrapped if the
-- referenced rel is under the same lowest nulling outer join
select plan like '%Sort Key: t1.q1, t2.q2%Right Join%t2.q1 = t1.q1%Hash Join%t2.q2 = t3.q1%' as inner_projection
from (select core_plan($plan$
explain (verbose, costs off)
select t1.q1, x from
  int8_tbl t1 left join
  (int8_tbl t2 inner join
   lateral (select t2.q2 as x, * from int8_tbl t3) ss on t2.q2 = ss.q1)
  on t1.q1 = t2.q1
order by 1, 2
$plan$) as plan) p;

select t1.q1, x from
  int8_tbl t1 left join
  (int8_tbl t2 inner join
   lateral (select t2.q2 as x, * from int8_tbl t3) ss on t2.q2 = ss.q1)
  on t1.q1 = t2.q1
order by 1, 2;

-- otherwise we need to wrap the Vars
select plan like '%Sort Key: t1.q1, (t2.q2)%Right Join%t2.q1 = t1.q1%Left Join%t2.q2 = t3.q1%' as nullable_projection
from (select core_plan($plan$
explain (verbose, costs off)
select t1.q1, x from
  int8_tbl t1 left join
  (int8_tbl t2 left join
   lateral (select t2.q2 as x, * from int8_tbl t3) ss on t2.q2 = ss.q1)
  on t1.q1 = t2.q1
order by 1, 2
$plan$) as plan) p;

select t1.q1, x from
  int8_tbl t1 left join
  (int8_tbl t2 left join
   lateral (select t2.q2 as x, * from int8_tbl t3) ss on t2.q2 = ss.q1)
  on t1.q1 = t2.q1
order by 1, 2;

-- lateral references for PHVs can also escape being wrapped if the
-- referenced rel is under the same lowest nulling outer join
select plan like '%Sort Key: %COALESCE(t3.q1, t3.q1)%, t4.q1, t4.q2%Right Join%t4.q1 = t1.q2%t2.q2 = t4.q1%Left Join%t2.q1 = t3.q2%' as inner_projection
from (select core_plan($plan$
explain (verbose, costs off)
select ss2.* from
  int8_tbl t1 left join
  (int8_tbl t2 left join
   (select coalesce(q1, q1) as x, * from int8_tbl t3) ss1 on t2.q1 = ss1.q2 inner join
   lateral (select ss1.x as y, * from int8_tbl t4) ss2 on t2.q2 = ss2.q1)
  on t1.q2 = ss2.q1
order by 1, 2, 3
$plan$) as plan) p;

select ss2.* from
  int8_tbl t1 left join
  (int8_tbl t2 left join
   (select coalesce(q1, q1) as x, * from int8_tbl t3) ss1 on t2.q1 = ss1.q2 inner join
   lateral (select ss1.x as y, * from int8_tbl t4) ss2 on t2.q2 = ss2.q1)
  on t1.q2 = ss2.q1
order by 1, 2, 3;

-- otherwise we need to wrap the PHVs
select plan like '%Sort Key: %COALESCE(t3.q1, t3.q1)%, t4.q1, t4.q2%Right Join%t4.q1 = t1.q2%Nested Loop%t2.q2 = t4.q1%Left Join%t2.q1 = t3.q2%' as lateral_projection
from (select core_plan($plan$
explain (verbose, costs off)
select ss2.* from
  int8_tbl t1 left join
  (int8_tbl t2 left join
   (select coalesce(q1, q1) as x, * from int8_tbl t3) ss1 on t2.q1 = ss1.q2 left join
   lateral (select ss1.x as y, * from int8_tbl t4) ss2 on t2.q2 = ss2.q1)
  on t1.q2 = ss2.q1
order by 1, 2, 3
$plan$) as plan) p;

select ss2.* from
  int8_tbl t1 left join
  (int8_tbl t2 left join
   (select coalesce(q1, q1) as x, * from int8_tbl t3) ss1 on t2.q1 = ss1.q2 left join
   lateral (select ss1.x as y, * from int8_tbl t4) ss2 on t2.q2 = ss2.q1)
  on t1.q2 = ss2.q1
order by 1, 2, 3;

--
-- Tests for CTE inlining behavior
--

-- Basic subquery that can be inlined
explain (verbose, costs off)
with x as (select * from (select f1 from subselect_tbl) ss)
select * from x where f1 = 1;

-- Explicitly request materialization
explain (verbose, costs off)
with x as materialized (select * from (select f1 from subselect_tbl) ss)
select * from x where f1 = 1;

-- Stable functions are safe to inline
select plan not like '%CTE Scan%'
   and plan like '%subselect_tbl.f1 = 1%'
   and plan ~ 'now\(\)|CURRENT_TIMESTAMP' as inline_stable
from (select core_plan($plan$
explain (verbose, costs off)
with x as (select * from (select f1, now() from subselect_tbl) ss)
select * from x where f1 = 1
$plan$) as plan) p;
with x as (select * from (select f1, now() from subselect_tbl) ss)
select f1, x.now = now() as same_time from x where f1 = 1;
select s.now = now(), s.n = now() from (select now(), now() as n) s;

-- Volatile functions prevent inlining
select plan ~ 'Filter: \((x|subselect_tbl)\.f1 = 1\)'
   and plan like '%Output: subselect_tbl.f1, random()%' as materialize_volatile
from (select core_plan($plan$
explain (verbose, costs off)
with x as (select * from (select f1, random() from subselect_tbl) ss)
select * from x where f1 = 1
$plan$) as plan) p;
with x as (select * from (select f1, random() from subselect_tbl) ss)
select f1, x.random >= 0 and x.random < 1 as in_range from x where f1 = 1;
-- The volatile projection runs for every producer row, even if filtered out.
create temp sequence projection_calls;
with x as (select * from (select f1, nextval('projection_calls') as n from subselect_tbl) ss)
select count(n) from x where f1 = 1;
select currval('projection_calls');
drop sequence projection_calls;

-- SELECT FOR UPDATE cannot be inlined
select plan like '%Filter: %f1 = 1)%LockRows%Scan on public.subselect_tbl%' as lock_before_filter
from (select core_plan($plan$
explain (verbose, costs off)
with x as (select * from (select f1 from subselect_tbl for update) ss)
select * from x where f1 = 1
$plan$) as plan) p;
with x as (select * from (select f1 from subselect_tbl for update) ss)
select * from x where f1 = 1;

-- Multiply-referenced CTEs are inlined only when requested
select regexp_count(plan, 'CTE x') = 1
   and regexp_count(plan, 'CTE Scan on x') = 2
   and plan like '%x.n = x2.n%' as shared_cte
from (select core_plan($plan$
explain (verbose, costs off)
with x as (select * from (select f1, now() as n from subselect_tbl) ss)
select * from x, x x2 where x.n = x2.n
$plan$) as plan) p;
with x as (select * from (select f1, now() as n from subselect_tbl) ss)
select count(*) from x, x x2 where x.n = x2.n;

select plan ~ 'now\(\) = now\(\)|CURRENT_TIMESTAMP\(6\) = CURRENT_TIMESTAMP\(6\)'
   and plan not like '%CTE Scan on x%'
   and plan like '%Scan on public.subselect_tbl%Scan on public.subselect_tbl%' as equal_timestamps
from (select core_plan($plan$
explain (verbose, costs off)
with x as not materialized (select * from (select f1, now() as n from subselect_tbl) ss)
select * from x, x x2 where x.n = x2.n
$plan$) as plan) p;
with x as not materialized (select * from (select f1, now() as n from subselect_tbl) ss)
select count(*) from x, x x2 where x.n = x2.n;
-- Both readers bind their own key.
with x as not materialized (select k, 12 / k as quotient from (values(1),(2),(3)) v(k))
select x.quotient, y.quotient from x, x y where x.k = 2 and y.k = 3;

-- Multiply-referenced CTEs can't be inlined if they contain outer self-refs
select plan like '%Recursive Union%CTE z%WorkTable Scan on x%'
   and plan like '%length((z.a || z1.a)) < 5%'
   and regexp_count(plan, 'CTE Scan on z') = 2 as shared_recursive_input
from (select core_plan($plan$
explain (verbose, costs off)
with recursive x(a) as
  ((values ('a'), ('b'))
   union all
   (with z as not materialized (select * from x)
    select z.a || z1.a as a from z cross join z as z1
    where length(z.a || z1.a) < 5))
select * from x
$plan$) as plan) p;

with recursive x(a) as
  ((values ('a'), ('b'))
   union all
   (with z as not materialized (select * from x)
    select z.a || z1.a as a from z cross join z as z1
    where length(z.a || z1.a) < 5))
select * from x;

select plan like '%Recursive Union%WorkTable Scan on x%length((%a || %a)) < 5%'
   and plan not like '%CTE Scan on z%' as inline_recursive_input
from (select core_plan($plan$
explain (verbose, costs off)
with recursive x(a) as
  ((values ('a'), ('b'))
   union all
   (with z as not materialized (select * from x)
    select z.a || z.a as a from z
    where length(z.a || z.a) < 5))
select * from x
$plan$) as plan) p;

with recursive x(a) as
  ((values ('a'), ('b'))
   union all
   (with z as not materialized (select * from x)
    select z.a || z.a as a from z
    where length(z.a || z.a) < 5))
select * from x;

-- Check handling of outer references
explain (verbose, costs off)
with x as (select * from int4_tbl)
select * from (with y as (select * from x) select * from y) ss;

explain (verbose, costs off)
with x as materialized (select * from int4_tbl)
select * from (with y as (select * from x) select * from y) ss;

-- Ensure that we inline the correct CTE when there are
-- multiple CTEs with the same name
explain (verbose, costs off)
with x as (select 1 as y)
select * from (with x as (select 2 as y) select * from x) ss;

-- Row marks are not pushed into CTEs
explain (verbose, costs off)
with x as (select * from subselect_tbl)
select * from x for update;

-- Pull up direct-correlated ANY_SUBLINKs
explain (costs off)
select * from tenk1 A where hundred in (select hundred from tenk2 B where B.odd = A.odd);

select plan ~ 'Semi Join|ANY \(a\.hundred = c\.hundred\)'
   and plan like '%a.hundred%'
   and plan ~ 'odd = b\.odd|b\.odd = c\.odd'
   and plan like '%tenk2 c%' as correlated_semijoin
from (select core_plan($plan$
explain (costs off)
select * from tenk1 A where exists
(select 1 from tenk2 B
where A.hundred in (select C.hundred FROM tenk2 C
WHERE c.odd = b.odd))
$plan$) as plan) p;

-- we should only try to pull up the sublink into RHS of a left join
-- but a.hundred is not available.
select plan ~ '(Left|Right) Join'
   and plan like '%a.hundred%'
   and plan ~ 'odd = b\.odd|b\.odd = c\.odd'
   and plan like '%tenk2 c%' as correlated_left_join
from (select core_plan($plan$
explain (costs off)
SELECT * FROM tenk1 A LEFT JOIN tenk2 B
ON A.hundred in (SELECT c.hundred FROM tenk2 C WHERE c.odd = b.odd)
$plan$) as plan) p;

-- we should only try to pull up the sublink into RHS of a left join
-- but a.odd is not available for this.
select plan ~ '(Left|Right) Join'
   and plan like '%b.hundred%'
   and plan ~ 'odd = a\.odd|a\.odd = c\.odd'
   and plan like '%tenk2 c%' as correlated_left_join
from (select core_plan($plan$
explain (costs off)
SELECT * FROM tenk1 A LEFT JOIN tenk2 B
ON B.hundred in (SELECT c.hundred FROM tenk2 C WHERE c.odd = a.odd)
$plan$) as plan) p;

-- should be able to pull up since all the references are available.
explain (costs off)
SELECT * FROM tenk1 A LEFT JOIN tenk2 B
ON B.hundred in (SELECT c.hundred FROM tenk2 C WHERE c.odd = b.odd);

-- we can pull up the sublink into the inner JoinExpr.
explain (costs off)
SELECT * FROM tenk1 A INNER JOIN tenk2 B
ON A.hundred in (SELECT c.hundred FROM tenk2 C WHERE c.odd = b.odd)
WHERE a.thousand < 750;

-- we can pull up the aggregate sublink into RHS of a left join.
select plan like '%Left Join%'
   and plan like '%b.hundred = %min%'
   and plan ~ 'odd = b\.odd|b\.odd = c\.odd'
   and plan like '%tenk2 c%' as minimum_per_key
from (select core_plan($plan$
explain (costs off)
SELECT * FROM tenk1 A LEFT JOIN tenk2 B
ON B.hundred in (SELECT min(c.hundred) FROM tenk2 C WHERE c.odd = b.odd)
$plan$) as plan) p;
-- An extra C row tests duplicate membership, a NULL-only group tests MIN.
create temp table sublink_a (id int, hundred int, odd int);
create temp table sublink_b (id int, hundred int, odd int);
create temp table sublink_c (hundred int, odd int);
insert into sublink_a values (1,1,1), (2,2,2), (3,3,3), (4,null,1), (5,1,null);
insert into sublink_b values (10,1,1), (11,1,1), (12,2,2), (13,null,null);
-- The value 3 occurs only in a group with no matching B row.
insert into sublink_c values (1,1), (1,1), (2,2), (null,1), (null,3), (3,9);
create temp view sublink_exists as
select a.id from sublink_a a where exists
  (select 1 from sublink_b b where a.hundred in
     (select c.hundred from sublink_c c where c.odd = b.odd));
create temp view sublink_by_b as
select a.id, b.id as bid from sublink_a a left join sublink_b b
  on a.hundred in (select c.hundred from sublink_c c where c.odd = b.odd);
create temp view sublink_by_a as
select a.id, b.id as bid from sublink_a a left join sublink_b b
  on b.hundred in (select c.hundred from sublink_c c where c.odd = a.odd);
create temp view sublink_min as
select a.id, b.id as bid from sublink_a a left join sublink_b b
  on b.hundred in (select min(c.hundred) from sublink_c c where c.odd = b.odd);
select * from sublink_exists order by id;
select * from sublink_by_b order by id, bid;
select * from sublink_by_a order by id, bid;
-- Separate the lookup key from the correlation key. Group 3 has only NULL.
insert into sublink_b values (14,2,1), (15,0,3);
select * from sublink_by_b order by id, bid;
select * from sublink_by_a order by id, bid;
insert into sublink_c values (0,2);
select * from sublink_min order by id, bid;
delete from sublink_b;
select * from sublink_exists;
select * from sublink_by_b order by id, bid;
select * from sublink_by_a order by id, bid;
select * from sublink_min order by id, bid;
insert into sublink_b values (10,1,1);
delete from sublink_a;
select * from sublink_exists;
select * from sublink_by_b;
select * from sublink_by_a;
select * from sublink_min;
drop view sublink_exists, sublink_by_b, sublink_by_a, sublink_min;
drop table sublink_a, sublink_b, sublink_c;

--
-- Test VALUES to ARRAY (VtA) transformation
--

-- VtA transformation for joined VALUES is not supported
select plan like '%Values Scan%Index Cond: (stringu1 = %column1%' as joined_values
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM onek, (VALUES('RFAAAA'), ('VJAAAA')) AS v (i)
  WHERE onek.stringu1 = v.i
$plan$) as plan) p;
SELECT * FROM onek, (VALUES('RFAAAA'), ('VJAAAA')) AS v (i)
  WHERE onek.stringu1 = v.i order by unique1;

-- VtA transformation for a composite argument is not supported
select plan like '%Unique%Values Scan%Index Cond: (unique1 = %column1%'
   and plan ~ 'column2 = ten|ten = .*column2' as composite_values
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM onek
  WHERE (unique1,ten) IN (VALUES (1,1), (20,0), (99,9), (17,99))
  ORDER BY unique1
$plan$) as plan) p;
SELECT * FROM onek
  WHERE (unique1,ten) IN (VALUES (1,1), (20,0), (99,9), (17,99))
  ORDER BY unique1;

EXPLAIN (COSTS OFF)
SELECT * FROM onek
    WHERE unique1 IN (VALUES(10000), (2), (389), (1000), (2000), (10029))
    ORDER BY unique1;

EXPLAIN (COSTS OFF)
SELECT * FROM onek
    WHERE unique1 IN (VALUES(1200), (1));

-- Recursive evaluation of constant queries is not yet supported
select plan like '%Values Scan%Index Cond: (unique1 = %column1 * %column1%' as squared_value
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM onek
  WHERE unique1 IN (SELECT x * x FROM (VALUES(1200), (1)) AS x(x))
$plan$) as plan) p;
SELECT * FROM onek
  WHERE unique1 IN (SELECT x * x FROM (VALUES(1200), (1)) AS x(x));

EXPLAIN (COSTS OFF)
SELECT unique1, stringu1 FROM onek WHERE stringu1::name IN (VALUES('RFAAAA'), ('VJAAAA'));

select plan like '%stringu1%ANY (''{RFAAAA,VJAAAA}''::text[])%' as text_values
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT unique1, stringu1 FROM onek WHERE stringu1::text IN (VALUES('RFAAAA'), ('VJAAAA'))
$plan$) as plan) p;
SELECT unique1, stringu1 FROM onek WHERE stringu1::text IN (VALUES('RFAAAA'), ('VJAAAA')) order by unique1;

EXPLAIN (COSTS OFF)
SELECT * from onek WHERE unique1 in (VALUES(1200::bigint), (1));

-- VtA shouldn't depend on the side of the join probing with the VALUES expression.
EXPLAIN (COSTS OFF)
SELECT c.unique1,c.ten FROM tenk1 c JOIN onek a USING (ten)
WHERE a.ten IN (VALUES (1), (2));
EXPLAIN (COSTS OFF)
SELECT c.unique1,c.ten FROM tenk1 c JOIN onek a USING (ten)
WHERE c.ten IN (VALUES (1), (2));

-- Constant expressions are simplified
EXPLAIN (COSTS OFF)
SELECT ten FROM onek WHERE sin(two ) +four IN (VALUES (sin(0.5)), (2));
EXPLAIN (COSTS OFF)

-- VtA allows NULLs in the list
SELECT ten FROM onek WHERE sin(two)+four IN (VALUES (sin(0.5)), (NULL), (2));

-- VtA is supported for custom plans where params are substituted with
-- constants.  VtA is not supported with generic plans where params prevent
-- us from building a constant array.
PREPARE test (int, numeric, text) AS
  SELECT ten FROM onek WHERE sin(two) * four / ($3::real) IN (VALUES (sin($2)), (2), ($1));
EXPLAIN (COSTS OFF) EXECUTE test(42, 3.14, '-1.5');
EXPLAIN (COSTS OFF) EXECUTE test(NULL, 3.14, NULL);
EXPLAIN (COSTS OFF) EXECUTE test(NULL, 3.14, '-1.5');
SET plan_cache_mode = 'force_generic_plan';
select plan like '%($3)::real%column1%Values Scan%' as generic_plan
from (select core_plan($plan$
EXPLAIN (COSTS OFF) EXECUTE test(NULL, 3.14, '-1.5')
$plan$) as plan) p;
execute test(null, 3.14, '-1.5');
execute test(42, 3.14, '-1.5');
execute test(null, 3.14, null);
prepare generic_counts(int, numeric, text) as
  select ten, count(*) from onek
  where sin(two) * four / ($3::real) in (values (sin($2)), (2), ($1))
  group by ten order by ten;
execute generic_counts(0, 3.14, '-1.5');
execute generic_counts(null, 3.14, null);
execute generic_counts(null, 0, '1.0');
deallocate generic_counts;
RESET plan_cache_mode;

--  VtA doesn't support LIMIT, OFFSET, and ORDER BY clauses
EXPLAIN (COSTS OFF)
SELECT ten FROM onek WHERE unique1 IN (VALUES (1), (2) OFFSET 1);
EXPLAIN (COSTS OFF)
SELECT ten FROM onek WHERE unique1 IN (VALUES (1), (2) ORDER BY 1);
EXPLAIN (COSTS OFF)
SELECT ten FROM onek WHERE unique1 IN (VALUES (1), (2) LIMIT 1);

select plan like '%Values Scan%Index Cond: (unique2 = t.unique1)%' as parameterized_values
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT ten FROM onek t
WHERE unique1 IN (VALUES (0), ((2 IN (SELECT unique2 FROM onek c
  WHERE c.unique2 = t.unique1))::integer))
$plan$) as plan) p;
SELECT ten FROM onek t
WHERE unique1 IN (VALUES (0), ((2 IN (SELECT unique2 FROM onek c
  WHERE c.unique2 = t.unique1))::integer)) order by ten;

select plan like '%Values Scan%using onek_unique2%ANY%using onek_unique1%' as nested_values
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT ten FROM onek t
WHERE unique1 IN (VALUES (0), ((2 IN (SELECT unique2 FROM onek c
  WHERE c.unique2 IN (VALUES (sin(0.5)), (2))))::integer))
$plan$) as plan) p;
SELECT ten FROM onek t
WHERE unique1 IN (VALUES (0), ((2 IN (SELECT unique2 FROM onek c
  WHERE c.unique2 IN (VALUES (sin(0.5)), (2))))::integer)) order by ten;

-- VtA is not allowed with subqueries
select plan like '%Unique%Values Scan%Result%Index Cond: (unique1 = %column1%' as unique_values
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT ten FROM onek t WHERE unique1 IN (VALUES (0), ((2 IN
  (SELECT (3)))::integer)
)
$plan$) as plan) p;
SELECT ten FROM onek t WHERE unique1 IN (VALUES (0), ((2 IN
  (SELECT (3)))::integer)
);

-- VtA is not allowed with non-constant expressions
select plan like '%Values Scan%'
   and plan like '%unique1 = %' as correlated_values
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT ten FROM onek t WHERE unique1 IN (VALUES (0), (unique2))
$plan$) as plan) p;
SELECT ten FROM onek t WHERE unique1 IN (VALUES (0), (unique2)) order by ten;
select plan like '%Nested Loop%onek t1%t2.ten = %column1%Values Scan%' as lateral_values
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM onek t1, lateral (SELECT * FROM onek t2 WHERE t2.ten IN (values (t1.ten), (1)))
$plan$) as plan) p;
select t1.ten, t2.ten, count(*)
from onek t1, lateral (select * from onek t2 where t2.ten in (values(t1.ten), (1))) t2
group by t1.ten, t2.ten order by t1.ten, t2.ten;

-- VtA causes the whole expression to be evaluated as a constant
EXPLAIN (COSTS OFF)
SELECT ten FROM onek t WHERE 1.0::integer IN ((VALUES (1), (3)));

--
-- Check NOT IN performs an ANTI JOIN when both the outer query's expressions
-- and the sub-select's output columns are provably non-nullable, and the
-- operator itself cannot return NULL for non-null inputs.
--

BEGIN;

CREATE TEMP TABLE not_null_tab (id int NOT NULL, val int NOT NULL);
CREATE TEMP TABLE null_tab (id int, val int);

-- ANTI JOIN: both sides are defined NOT NULL
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT id FROM not_null_tab);

-- No ANTI JOIN: outer side is nullable
select plan not like '%Anti Join%'
   and plan ~ 'NOT \(ANY|ALL \('
   and plan like '%Scan on null_tab%'
   and plan like '%Scan on not_null_tab%' as nullable_outer
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM null_tab
WHERE id NOT IN (SELECT id FROM not_null_tab)
$plan$) as plan) p;

-- No ANTI JOIN: inner side is nullable
select plan not like '%Anti Join%'
   and plan ~ 'NOT \(ANY|ALL \('
   and plan like '%Scan on null_tab%'
   and plan like '%Scan on not_null_tab%' as nullable_inner
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT id FROM null_tab)
$plan$) as plan) p;

-- ANTI JOIN: outer side is defined NOT NULL, inner side is forced nonnullable
-- by qual clause
select plan like '%Anti Join%not_null_tab.id = null_tab.id%'
   and plan like '%id IS NOT NULL%' as filtered_inner
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT id FROM null_tab WHERE id IS NOT NULL)
$plan$) as plan) p;

-- No ANTI JOIN: outer side is nullable (we don't check outer query quals for now)
select plan not like '%Anti Join%'
   and plan ~ 'NOT \(ANY|ALL \('
   and plan like '%id IS NOT NULL%' as nullable_outer
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM null_tab
WHERE id IS NOT NULL
  AND id NOT IN (SELECT id FROM not_null_tab)
$plan$) as plan) p;

-- ANTI JOIN: outer side is defined NOT NULL, inner side is defined NOT NULL
-- and is not nulled by outer join
select plan like '%Anti Join%not_null_tab.id = t1.id%Left Join%t1.id = t2.id%' as preserved_key
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT t1.id
    FROM not_null_tab t1
    LEFT JOIN not_null_tab t2 ON t1.id = t2.id
)
$plan$) as plan) p;

-- No ANTI JOIN: inner side is defined NOT NULL but is nulled by outer join
select plan not like '%Anti Join%'
   and plan ~ 'NOT \(ANY|ALL \('
   and plan like '%Left Join%t1.id = t2.id%' as nullable_key
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT t2.id
    FROM not_null_tab t1
    LEFT JOIN not_null_tab t2 ON t1.id = t2.id
)
$plan$) as plan) p;

-- ANTI JOIN: outer side is defined NOT NULL, inner side is forced nonnullable
-- by qual clause
select plan like '%Anti Join%not_null_tab.id = t2.id%t1.id = t2.id%'
   and plan not like '%Left Join%' as reject_unmatched
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT t2.id
    FROM not_null_tab t1
    LEFT JOIN not_null_tab t2 ON t1.id = t2.id
    WHERE t2.id IS NOT NULL
)
$plan$) as plan) p;

-- ANTI JOIN: outer side is defined NOT NULL, inner side is forced nonnullable
-- by qual clause
select plan like '%Anti Join%not_null_tab.id = t1.id%Left Join%id IS NOT NULL%' as filtered_preserved_key
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT t1.id
    FROM null_tab t1
    LEFT JOIN null_tab t2 ON t1.id = t2.id
    WHERE t1.id IS NOT NULL
)
$plan$) as plan) p;

-- ANTI JOIN: outer side is defined NOT NULL, inner side is forced nonnullable
-- by qual clause
select plan like '%Anti Join%not_null_tab.id = t1.id%Left Join%t1.id = t2.id%' as inner_key
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT t1.id
    FROM null_tab t1
    INNER JOIN null_tab t2 ON t1.id = t2.id
    LEFT JOIN null_tab t3 ON TRUE
)
$plan$) as plan) p;

-- ANTI JOIN: outer side is defined NOT NULL and is not nulled by outer join,
-- inner side is defined NOT NULL
select plan like '%Left Join%Anti Join%t1.id = not_null_tab.id%' as preserved_outer
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab t1
LEFT JOIN not_null_tab t2 ON t1.id = t2.id
WHERE t1.id NOT IN (SELECT id FROM not_null_tab)
$plan$) as plan) p;

-- No ANTI JOIN: outer side is nulled by outer join
select plan not like '%Anti Join%'
   and plan ~ 'NOT \(ANY|ALL \('
   and plan like '%Left Join%'
   and plan like '%Filter: %t2.id%' as nullable_outer
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab t1
LEFT JOIN not_null_tab t2 ON t1.id = t2.id
WHERE t2.id NOT IN (SELECT id FROM not_null_tab)
$plan$) as plan) p;

-- No ANTI JOIN: sublink is in an outer join's ON qual and references the
-- non-nullable side
select plan like '%Left Join%Join Filter: (NOT %t1.id%'
   and plan not like '%Anti Join%' as preserve_on_failure
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab t1
LEFT JOIN not_null_tab t2
ON t1.id NOT IN (SELECT id FROM not_null_tab)
$plan$) as plan) p;

-- ANTI JOIN: outer side is defined NOT NULL and is not nulled by outer join,
-- inner side is defined NOT NULL
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab t1
LEFT JOIN not_null_tab t2
ON t2.id NOT IN (SELECT id FROM not_null_tab);

-- ANTI JOIN: both sides are defined NOT NULL
select plan like '%Anti Join%not_null_tab.id = not_null_tab_1.id%not_null_tab.val = not_null_tab_1.val%' as pair_comparison
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE (id, val) NOT IN (SELECT id, val FROM not_null_tab)
$plan$) as plan) p;

-- ANTI JOIN: both sides are defined NOT NULL
select plan like '%Anti Join%Join Filter: %not_null_tab.id%not_null_tab.val%> %not_null_tab_1.val%' as row_comparison
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE NOT (id, val) > ANY (SELECT id, val FROM not_null_tab)
$plan$) as plan) p;

-- No ANTI JOIN: one column of the outer side is nullable
select plan not like '%Anti Join%'
   and plan ~ 'NOT \(ANY|ALL \('
   and plan like '%t1.id%t2.id%' as nullable_outer_pair
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab t1, null_tab t2
WHERE (t1.id, t2.id) NOT IN (SELECT id, val FROM not_null_tab)
$plan$) as plan) p;

-- No ANTI JOIN: one column of the inner side is nullable
select plan not like '%Anti Join%'
   and plan ~ 'NOT \(ANY|ALL \('
   and plan like '%Filter: %id%val%' as nullable_inner_pair
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE (id, val) NOT IN (SELECT t1.id, t2.id FROM not_null_tab t1, null_tab t2)
$plan$) as plan) p;

-- ANTI JOIN: COALESCE(nullable, constant) is non-nullable
select plan like '%Anti Join%COALESCE(null_tab.id, ''-1''::integer) = not_null_tab.id%' as replace_outer_null
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM null_tab
WHERE COALESCE(id, -1) NOT IN (SELECT id FROM not_null_tab)
$plan$) as plan) p;

select plan like '%Anti Join%not_null_tab.id = COALESCE(null_tab.id, ''-1''::integer)%' as replace_inner_null
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT COALESCE(id, -1) FROM null_tab)
$plan$) as plan) p;

-- ANTI JOIN: GROUP BY (without Grouping Sets) preserves the non-nullability of
-- the column
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT id FROM not_null_tab GROUP BY id);

-- No ANTI JOIN: GROUP BY on a nullable column
select plan not like '%Anti Join%'
   and plan ~ 'NOT \(ANY|ALL \('
   and plan like '%Group Key: null_tab.id%' as nullable_group
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT id FROM null_tab GROUP BY id)
$plan$) as plan) p;

-- No ANTI JOIN: Grouping Sets can introduce NULLs
select plan not like '%Anti Join%'
   and plan ~ 'NOT \(ANY|ALL \('
   and plan like '%Hash Key: not_null_tab_1.id%Hash Key: not_null_tab_1.val%' as nullable_grouping_sets
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT id
    FROM not_null_tab
    GROUP BY GROUPING SETS ((id), (val))
)
$plan$) as plan) p;

-- No ANTI JOIN: the inner side has an unvalidated NOT NULL constraint, so
-- the column might contain NULLs.
CREATE TEMP TABLE notnull_notvalid_tab (id int);
INSERT INTO notnull_notvalid_tab VALUES (NULL);
ALTER TABLE notnull_notvalid_tab ADD CONSTRAINT nn NOT NULL id NOT VALID;

-- Exercise the same nullability boundaries on populated relations.
insert into null_tab values (null,7), (1,8), (3,9), (1,10);
SELECT * FROM null_tab
WHERE id NOT IN (SELECT id FROM not_null_tab) order by 1,2;
insert into not_null_tab values (1,1), (1,2), (2,1), (2,1);
SELECT * FROM null_tab
WHERE id NOT IN (SELECT id FROM not_null_tab) order by 1,2;
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT id FROM null_tab) order by 1,2;
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT id FROM null_tab WHERE id IS NOT NULL) order by 1,2;
SELECT * FROM null_tab
WHERE id IS NOT NULL
  AND id NOT IN (SELECT id FROM not_null_tab) order by 1,2;
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT t1.id
    FROM not_null_tab t1
    LEFT JOIN not_null_tab t2 ON t1.id = t2.id
) order by 1,2;
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT t2.id
    FROM not_null_tab t1
    LEFT JOIN not_null_tab t2 ON t1.id = t2.id
) order by 1,2;
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT t2.id
    FROM not_null_tab t1
    LEFT JOIN not_null_tab t2 ON t1.id = t2.id
    WHERE t2.id IS NOT NULL
) order by 1,2;
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT t1.id
    FROM null_tab t1
    LEFT JOIN null_tab t2 ON t1.id = t2.id
    WHERE t1.id IS NOT NULL
) order by 1,2;
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT t1.id
    FROM null_tab t1
    INNER JOIN null_tab t2 ON t1.id = t2.id
    LEFT JOIN null_tab t3 ON TRUE
) order by 1,2;
SELECT * FROM not_null_tab t1
LEFT JOIN not_null_tab t2 ON t1.id = t2.id
WHERE t1.id NOT IN (SELECT id FROM not_null_tab) order by 1,2,3,4;
SELECT * FROM not_null_tab t1
LEFT JOIN not_null_tab t2 ON t1.id = t2.id
WHERE t2.id NOT IN (SELECT id FROM not_null_tab) order by 1,2,3,4;
SELECT * FROM not_null_tab t1
LEFT JOIN not_null_tab t2
ON t1.id NOT IN (SELECT id FROM not_null_tab) order by 1,2,3,4;
SELECT * FROM not_null_tab
WHERE (id, val) NOT IN (SELECT id, val FROM not_null_tab) order by 1,2;
SELECT * FROM not_null_tab
WHERE NOT (id, val) > ANY (SELECT id, val FROM not_null_tab) order by 1,2;
SELECT * FROM not_null_tab t1, null_tab t2
WHERE (t1.id, t2.id) NOT IN (SELECT id, val FROM not_null_tab) order by 1,2,3,4;
SELECT * FROM not_null_tab
WHERE (id, val) NOT IN (SELECT t1.id, t2.id FROM not_null_tab t1, null_tab t2) order by 1,2;
SELECT * FROM null_tab
WHERE COALESCE(id, -1) NOT IN (SELECT id FROM not_null_tab) order by 1,2;
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT COALESCE(id, -1) FROM null_tab) order by 1,2;
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT id FROM null_tab GROUP BY id) order by 1,2;
SELECT * FROM not_null_tab
WHERE id NOT IN (
    SELECT id
    FROM not_null_tab
    GROUP BY GROUPING SETS ((id), (val))
) order by 1,2;

-- Make missing matches observable, including after null-extension.
select id, val from not_null_tab
where id not in (
  select t2.id from not_null_tab t1 left join not_null_tab t2
  on t1.id = t2.id and t2.id = 1
) order by id, val;
select t1.id, t2.id from not_null_tab t1 left join not_null_tab t2
on t1.id = t2.id and t2.id = 1
where t2.id not in (select id from not_null_tab where id = 2)
order by 1, 2;
select id, val from not_null_tab
where (id, val) not in (select id, val from not_null_tab where val = 1)
order by 1, 2;
select v.id, v.val, (v.id,v.val) not in (select id, val from not_null_tab) as excluded
from (values (1,null), (3,null), (1,1), (1,3)) v(id,val)
order by 1, 2;
select v.id, v.val, (v.id,v.val) not in (select id, val from null_tab) as excluded
from (values (1,8), (3,7), (1,3)) v(id,val)
order by 1, 2;
insert into not_null_tab values (-1,1);
SELECT * FROM null_tab
WHERE COALESCE(id, -1) NOT IN (SELECT id FROM not_null_tab) order by 1,2;
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT COALESCE(id, -1) FROM null_tab) order by 1,2;
select id, val from not_null_tab
where id not in (
  select id from not_null_tab where id = 1 group by grouping sets ((id), (val))
) order by 1, 2;
select plan not like '%Anti Join%'
   and plan ~ 'NOT \(ANY|ALL \('
   and plan like '%Scan on notnull_notvalid_tab%' as unvalidated_null
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT id FROM notnull_notvalid_tab)
$plan$) as plan) p;

-- NOT IN with NULL on inner side should return no rows
SELECT * FROM not_null_tab
WHERE id NOT IN (SELECT id FROM notnull_notvalid_tab);

-- No ANTI JOIN: the sub-select's output is an upper-level Var, so the
-- sub-select's own quals tell us nothing about its nullability
delete from null_tab;
delete from not_null_tab;
INSERT INTO null_tab VALUES (1, NULL);
INSERT INTO not_null_tab VALUES (2, 2);

select plan not like '%Anti Join%'
   and plan ~ 'NOT \(ANY|ALL \('
   and plan like '%COALESCE(%id,%''-1''%'
   and plan like '%Scan on not_null_tab t2%' as outer_reference
from (select core_plan($plan$
EXPLAIN (COSTS OFF)
SELECT * FROM null_tab t1
WHERE COALESCE(t1.id, -1) NOT IN
    (SELECT t1.val FROM not_null_tab t2 WHERE t2.val IS NOT NULL)
$plan$) as plan) p;

-- NOT IN with NULL on inner side should return no rows
SELECT * FROM null_tab t1
WHERE COALESCE(t1.id, -1) NOT IN
    (SELECT t1.val FROM not_null_tab t2 WHERE t2.val IS NOT NULL);

ROLLBACK;
