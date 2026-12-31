--
-- PARALLEL
--

-- Skip both checks until pg_stat_force_next_flush() and the parallel worker
-- counters in pg_stat_database are available.
\set check_parallel_worker_stats false
\if :check_parallel_worker_stats
-- Save parallel worker stats, used for comparison at the end
select pg_stat_force_next_flush();
select parallel_workers_to_launch as parallel_workers_to_launch_before,
       parallel_workers_launched as parallel_workers_launched_before
  from pg_stat_database
  where datname = current_database() \gset
\endif

-- A one-line identity can be simplified away.  Capture the leader's PID
-- once and check the caller inside the restricted function on every row.
select format($body$
  begin
    if pg_backend_pid() <> %s then
      raise exception 'restricted function called by a worker';
    end if;
    return $1;
  end
$body$, pg_backend_pid()) as restricted_body \gset
create function sp_parallel_restricted(int) returns int as :'restricted_body'
language plpgsql parallel restricted;
\unset restricted_body

begin;

-- encourage use of parallel plans
set parallel_setup_cost=0;
set parallel_tuple_cost=0;
set min_parallel_table_scan_size=0;
set max_parallel_workers_per_gather=4;

-- EXPLAIN reports mean rows per loop.  Recover the total delivered by a
-- named scan, rounding away the two-decimal display error.
create function sp_rows(report text, node_name text) returns bigint
language plpgsql as $$
declare
  counters text[];
begin
  counters := regexp_match(report, node_name || ' \(actual rows=([0-9.]+) loops=([0-9]+)\)');
  if counters is null then
    raise exception 'missing actual rows and loops for %', node_name;
  end if;
  return round(counters[1]::numeric * counters[2]::int)::bigint;
end;
$$;

-- Use disjoint key ranges so that a missing or replayed branch is visible.
create table sp_low as select unique1 as id from tenk1;
create table sp_high as select unique1 + 10000 as id from tenk1;
analyze sp_low;
analyze sp_high;

-- Parallel Append with partial-subplans
with measured as (
  select core_plan($plan$
    explain (costs off)
      select round(avg(aa)), sum(aa) from a_star
  $plan$) as report
)
select report ~ 'Aggregate' and report ~ 'Append' as append_aggregate,
       regexp_count(report, 'Scan on [a-f]_star ') as branch_count,
       report ~ 'Scan on a_star ' and report ~ 'Scan on b_star ' and
         report ~ 'Scan on c_star ' and report ~ 'Scan on d_star ' and
         report ~ 'Scan on e_star ' and report ~ 'Scan on f_star ' as inherited
from measured;

select round(avg(aa)), sum(aa) from a_star a1;
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select count(id), sum(id) from (select id from sp_low union all select id from sp_high) u
  $plan$) as report
)
select sp_rows(report, 'Seq Scan on sp_low') as low_rows,
       sp_rows(report, 'Seq Scan on sp_high') as high_rows,
       report ~ 'Workers Launched: [1-9]' and report ~ 'Partial Aggregate'
         and report ~ 'Finalize Aggregate' as combined
from measured;
select count(id), sum(id) from (select id from sp_low union all select id from sp_high) u;

-- Parallel Append with both partial and non-partial subplans
alter table c_star set (parallel_workers = 0);
alter table d_star set (parallel_workers = 0);
with measured as (
  select core_plan($plan$
    explain (costs off)
      select round(avg(aa)), sum(aa) from a_star
  $plan$) as report
)
select report ~ 'Aggregate' and report ~ 'Append' as append_aggregate,
       regexp_count(report, 'Scan on [a-f]_star ') as branch_count,
       report ~ 'Scan on a_star ' and report ~ 'Scan on b_star ' and
         report ~ 'Scan on c_star ' and report ~ 'Scan on d_star ' and
         report ~ 'Scan on e_star ' and report ~ 'Scan on f_star ' as inherited,
       report !~ 'Parallel Seq Scan on [cd]_star ' as whole_branches
from measured;

select round(avg(aa)), sum(aa) from a_star a2;
alter table sp_high set (parallel_workers = 0);
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select count(id), sum(id) from (select id from sp_low union all select id from sp_high) u
  $plan$) as report
)
select sp_rows(report, 'Seq Scan on sp_low') as low_rows,
       sp_rows(report, 'Seq Scan on sp_high') as high_rows,
       report ~ '->  Seq Scan on sp_high \(actual rows=10000\.0+ loops=1\)' as whole_high
from measured;
select count(id), sum(id) from (select id from sp_low union all select id from sp_high) u;

-- Parallel Append with only non-partial subplans
alter table a_star set (parallel_workers = 0);
alter table b_star set (parallel_workers = 0);
alter table e_star set (parallel_workers = 0);
alter table f_star set (parallel_workers = 0);
with measured as (
  select core_plan($plan$
    explain (costs off)
      select round(avg(aa)), sum(aa) from a_star
  $plan$) as report
)
select report ~ 'Aggregate' and report ~ 'Append' as append_aggregate,
       regexp_count(report, 'Scan on [a-f]_star ') as branch_count,
       report ~ 'Scan on a_star ' and report ~ 'Scan on b_star ' and
         report ~ 'Scan on c_star ' and report ~ 'Scan on d_star ' and
         report ~ 'Scan on e_star ' and report ~ 'Scan on f_star ' as inherited,
       report !~ 'Parallel Seq Scan on [a-f]_star ' as whole_branches
from measured;

select round(avg(aa)), sum(aa) from a_star a3;
alter table sp_low set (parallel_workers = 0);
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select count(id), sum(id) from (select id from sp_low union all select id from sp_high) u
  $plan$) as report
)
select sp_rows(report, 'Seq Scan on sp_low') as low_rows,
       sp_rows(report, 'Seq Scan on sp_high') as high_rows,
       report ~ '->  Seq Scan on sp_high \(actual rows=10000\.0+ loops=1\)' as whole_high,
       report ~ '->  Seq Scan on sp_low \(actual rows=10000\.0+ loops=1\)' as whole_low
from measured;
select count(id), sum(id) from (select id from sp_low union all select id from sp_high) u;

-- Disable Parallel Append
alter table a_star reset (parallel_workers);
alter table b_star reset (parallel_workers);
alter table c_star reset (parallel_workers);
alter table d_star reset (parallel_workers);
alter table e_star reset (parallel_workers);
alter table f_star reset (parallel_workers);
set enable_parallel_append to off;
with measured as (
  select core_plan($plan$
    explain (costs off)
      select round(avg(aa)), sum(aa) from a_star
  $plan$) as report
)
select report ~ 'Aggregate' and report ~ 'Append' as append_aggregate,
       regexp_count(report, 'Scan on [a-f]_star ') as branch_count,
       report ~ 'Scan on a_star ' and report ~ 'Scan on b_star ' and
         report ~ 'Scan on c_star ' and report ~ 'Scan on d_star ' and
         report ~ 'Scan on e_star ' and report ~ 'Scan on f_star ' as inherited,
       report !~ 'Parallel Append' as disabled
from measured;

select round(avg(aa)), sum(aa) from a_star a4;
alter table sp_low reset (parallel_workers);
alter table sp_high reset (parallel_workers);
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select count(id), sum(id) from (select id from sp_low union all select id from sp_high) u
  $plan$) as report
)
select sp_rows(report, 'Seq Scan on sp_low') as low_rows,
       sp_rows(report, 'Seq Scan on sp_high') as high_rows,
       report ~ 'Workers Launched: [1-9]' and report ~ 'Partial Aggregate'
         and report ~ 'Finalize Aggregate' as combined,
       report !~ 'Parallel Append' as disabled
from measured;
select count(id), sum(id) from (select id from sp_low union all select id from sp_high) u;
reset enable_parallel_append;
select id / 10000 as branch, count(*) as delivered, count(distinct id) as distinct_keys,
       min(id), max(id), sum(id)
from (select id from sp_low union all select id from sp_high) u
group by id / 10000 order by 1;

-- Parallel Append that runs serially
create function sp_test_func() returns setof text as
$$ select 'foo'::varchar union all select 'bar'::varchar $$
language sql stable;
select sp_test_func() order by 1;

-- Parallel Append is not to be used when the subpath depends on the outer param
create table part_pa_test(a int, b int) partition by range(a);
create table part_pa_test_p1 partition of part_pa_test for values from (minvalue) to (0);
create table part_pa_test_p2 partition of part_pa_test for values from (0) to (maxvalue);
insert into part_pa_test values (-1,11), (0,22), (1,33);
with measured as (
  select core_plan($plan$
    explain (costs off)
      select (select max((select pa1.b from part_pa_test pa1 where pa1.a = pa2.a)))
      from part_pa_test pa2
  $plan$) as report
)
select report ~ 'SubPlan' and report ~ 'a = pa2\.a' as bound,
       split_part(report, 'SubPlan', 2) !~ 'Parallel Append' and
         split_part(report, 'SubPlan', 3) !~ 'Parallel Append' as dependent
from measured;

select pa2.a, (select pa1.b from part_pa_test pa1 where pa1.a = pa2.a)
from part_pa_test pa2 order by pa2.a;
select (select max((select pa1.b from part_pa_test pa1 where pa1.a = pa2.a)))
from part_pa_test pa2;
savepoint duplicate_key;
insert into part_pa_test values (1,44);
select (select pa1.b from part_pa_test pa1 where pa1.a = pa2.a)
from part_pa_test pa2 where pa2.a = 1;
\echo :SQLSTATE
rollback to duplicate_key;

drop table part_pa_test;

-- test with leader participation disabled
set parallel_leader_participation = off;
with measured as (
  select core_plan($plan$
    explain (costs off)
      select count(*) from tenk1 where stringu1 = 'GRAAAA'
  $plan$) as report
)
select report ~ 'Seq Scan on tenk1' and report ~ 'stringu1 = ''GRAAAA''' as filtered
from measured;

select count(*) from tenk1 where stringu1 = 'GRAAAA';
set enable_indexscan = off;
set enable_indexonlyscan = off;

-- Compare the worker count with scan loops using a splittable predicate.
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select count(*) from tenk1 where hundred > 1
  $plan$) as report
)
select report ~ 'Workers Planned: [1-9]' as planned,
       report ~ 'Workers Launched: [1-9]' as launched,
       substring(report from 'Workers Launched: ([0-9]+)') =
         substring(report from 'Parallel Seq Scan on tenk1 \(actual rows=[0-9.]+ loops=([0-9]+)\)') as workers_only,
       sp_rows(report, 'Parallel Seq Scan on tenk1') as matches
from measured;
select count(*) from tenk1 where hundred > 1;

-- test with leader participation disabled, but no workers available (so
-- the leader will have to run the plan despite the setting)
set max_parallel_workers = 0;
with measured as (
  select core_plan($plan$
    explain (costs off)
      select count(*) from tenk1 where stringu1 = 'GRAAAA'
  $plan$) as report
)
select report ~ 'Seq Scan on tenk1' and report ~ 'stringu1 = ''GRAAAA''' as filtered
from measured;

select count(*) from tenk1 where stringu1 = 'GRAAAA';
-- Compare the worker count with scan loops using a splittable predicate.
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select count(*) from tenk1 where hundred > 1
  $plan$) as report
)
select report ~ 'Workers Planned: [1-9]' as planned,
       report ~ 'Workers Launched: 0\n' as no_workers,
       report ~ 'Parallel Seq Scan on tenk1 \(actual rows=9800\.0+ loops=1\)' as leader_only,
       sp_rows(report, 'Parallel Seq Scan on tenk1') as matches
from measured;
select count(*) from tenk1 where hundred > 1;
reset enable_indexscan;
reset enable_indexonlyscan;

reset max_parallel_workers;
reset parallel_leader_participation;

-- test that parallel_restricted function doesn't run in worker
alter table tenk1 set (parallel_workers = 4);
with measured as (
  select core_plan($plan$
    explain (verbose, costs off)
    select sp_parallel_restricted(unique1) from tenk1
      where stringu1 = 'GRAAAA' order by 1
  $plan$) as report
)
select report ~ 'Sort Key: [^\n]*sp_parallel_restricted\(tenk1\.unique1\)' as sort_key,
       report ~ 'stringu1 = ''GRAAAA''' as filtered,
       report like '%Seq Scan on public.tenk1%'
       and split_part(report, 'Seq Scan on public.tenk1', 2) !~ 'sp_parallel_restricted' as leader_call
from measured;

select sp_parallel_restricted(unique1) from tenk1
  where stringu1 = 'GRAAAA' order by 1;

-- test parallel plan when group by expression is in target list.
with measured as (
  select core_plan($plan$
    explain (costs off)
      select length(stringu1) from tenk1 group by length(stringu1)
  $plan$) as report
)
select report ~ 'Group Key: [^\n]*length\([^\n]*stringu1' as grouped_expression
from measured;

select length(stringu1) from tenk1 group by length(stringu1);
select length(label), count(*) from (
  select case when four = 0 then null else left(stringu1::text, four) end as label
  from tenk1
) labels group by length(label) order by 1 nulls last;

with measured as (
  select core_plan($plan$
    explain (costs off)
      select stringu1, count(*) from tenk1 group by stringu1 order by stringu1
  $plan$) as report
)
select report ~ 'Group Key: stringu1' and report ~ 'Sort Key: stringu1' as ordered_groups
from measured;

-- Keep every ordered key and its multiplicity, including groups split across input pages.
select stringu1, count(*) from tenk1 group by stringu1 order by stringu1;

-- test that parallel plan for aggregates is not selected when
-- target list contains parallel restricted clause.
with measured as (
  select core_plan($plan$
    explain (costs off)
      select  sum(sp_parallel_restricted(unique1)) from tenk1
      group by(sp_parallel_restricted(unique1))
  $plan$) as report
)
select report ~ 'Group Key: [^\n]*sp_parallel_restricted\(' as restricted_key,
       report !~ 'Partial [^\n]*Aggregate' as leader_groups
from measured;

select count(*) as groups, sum(total) as combined, bool_and(key_value = total) as each_group
from (
  select sp_parallel_restricted(unique1) as key_value, sum(sp_parallel_restricted(unique1)) as total
  from tenk1 group by sp_parallel_restricted(unique1)
) grouped;

-- test prepared statement
prepare tenk1_count(integer) As select  count((unique1)) from tenk1 where hundred > $1;
explain (costs off) execute tenk1_count(1);
execute tenk1_count(1);
deallocate tenk1_count;

-- test parallel plans for queries containing un-correlated subplans.
alter table tenk2 set (parallel_workers = 0);
with measured as (
  select core_plan($plan$
    explain (costs off)
      select count(*) from tenk1 where (two, four) not in
      (select hundred, thousand from tenk2 where thousand > 100)
  $plan$) as report
)
select report ~ 'SubPlan' and report ~ 'tenk2' and report ~ 'thousand > 100' as inner_filter,
       report !~ 'Parallel Seq Scan on tenk2' as zero_quota
from measured;

select count(*) from tenk1 where (two, four) not in
	(select hundred, thousand from tenk2 where thousand > 100);
select a, b, (a,b) not in (select x,y from (values (1,2),(1,2),(2,null),(null,3)) r(x,y)) as absent
from (values (1,2),(2,1),(4,3),(4,5),(null,2)) l(a,b) order by a nulls last, b;
-- this is not parallel-safe due to use of random() within SubLink's testexpr:
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
      select * from tenk1 where (unique1 + random())::integer not in
      (select ten from tenk2)
  $plan$) as report
)
select report ~ 'Filter: [^\n]*random\(\)' and report !~ 'Gather' as leader_comparison,
       report ~ 'Seq Scan on tenk2 \(actual rows=10000\.0+ loops=1\)' as inner_once,
       report ~ '^(Seq Scan on tenk1|Result) \(actual rows=999[01]\.0+ loops=1\)' as valid_size
from measured;

-- Rounding can include or exclude key 9.  Every key from 10 through
-- 9999 must occur exactly once and no key below 9 can be returned.
select count(*) filter (where unique1 < 9) as too_small,
       count(distinct unique1) filter (where unique1 >= 10) as required,
       count(*) = count(distinct unique1) as no_duplicates
from (
  select * from tenk1 where (unique1 + random())::integer not in (select ten from tenk2)
) matched;
select k, (k + 0) not in (select ten from tenk2 where false) as empty_set,
       (k + 0) not in (select ten from tenk2) as repeated,
       (k + 0) not in (select ten from tenk2 union all select null::integer) as with_null
from (values (1),(10),(null)) keys(k) order by k nulls last;

-- An independent set can be reused, but never reuse the computed search
-- expression across duplicate outer keys or re-evaluate it per inner row.
create sequence sp_ticks;
create table sp_keys(k integer);
insert into sp_keys values (1), (9), (9), (10), (10), (null);
select k from sp_keys
where (nextval('sp_ticks') % 1)::int + k not in (select ten from tenk2)
order by k;
select currval('sp_ticks') as evaluations;

alter table tenk2 reset (parallel_workers);

-- test parallel plan for a query containing initplan.
set enable_indexscan = off;
set enable_indexonlyscan = off;
set enable_bitmapscan = off;
alter table tenk2 set (parallel_workers = 2);

with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
      select count(*) from tenk1
            where tenk1.unique1 = (Select max(tenk2.unique1) from tenk2)
  $plan$) as report
)
select report ~ 'InitPlan expr_1' and report ~ 'unique1 = \(InitPlan expr_1\)' as initialized,
       split_part(report, 'InitPlan expr_1' || chr(10), 2) ~ 'Aggregate \(actual rows=1\.0+ loops=1\)' and
         sp_rows(report, 'Seq Scan on tenk2') = 10000 as inner_once
from measured;

select count(*) from tenk1
    where tenk1.unique1 = (Select max(tenk2.unique1) from tenk2);
select unique1 from tenk1 where unique1 = (select max(unique1) from tenk2);

reset enable_indexscan;
reset enable_indexonlyscan;
reset enable_bitmapscan;
alter table tenk2 reset (parallel_workers);

-- test parallel index scans.
set enable_seqscan to off;
set enable_bitmapscan to off;
set random_page_cost = 2;

with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
      select  count((unique1)) from tenk1 where hundred > 1
  $plan$) as report
)
select report ~ 'Workers Launched: [1-9]' as workers,
       report ~ 'Partial Aggregate' and report ~ 'Finalize Aggregate' as combined,
       report ~ 'Index Cond: \(hundred (> 1|>= 2)\)' as lower_bound,
       sp_rows(report, 'Parallel Index Scan using tenk1_hundred on tenk1') as delivered
from measured;

select  count((unique1)) from tenk1 where hundred > 1;

-- Parallel ScalarArrayOp index scan
with measured as (
  select core_plan($plan$
    explain (costs off)
      select count((unique1)) from tenk1
      where hundred = any ((select array_agg(i) from generate_series(1, 100, 15) i)::int[])
  $plan$) as report
)
select report ~ 'Index Scan using tenk1_hundred' and report ~ 'Index Cond: \(hundred = ' as indexed,
       report ~ 'InitPlan' and report ~ 'Function Scan on generate_series' as keys
from measured;

select count((unique1)) from tenk1
where hundred = any ((select array_agg(i) from generate_series(1, 100, 15) i)::int[]);
select count(unique1), count(distinct unique1) from tenk1
where hundred = any ((select array_agg(i % 50) from generate_series(1,1000) i)::int[]);
select count(*) filter (where hundred = any(array[1,1,null,2])) as matches,
       count(*) filter (where hundred = any(array[]::integer[])) as no_matches
from tenk1;

-- test parallel index-only scans.
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
      select  count(*) from tenk1 where thousand > 95
  $plan$) as report
)
select report ~ 'Workers Launched: [1-9]' and report ~ 'Partial Aggregate' as workers,
       report ~ 'thousand (> 95|>= 96)\)' as lower_bound,
       sp_rows(report, 'Parallel (?:Index Only Scan using tenk1_thous_tenthous|Seq Scan) on tenk1') as delivered
from measured;

select  count(*) from tenk1 where thousand > 95;
select min(thousand), max(thousand), count(*) from tenk1 where thousand > 995;

-- test rescan cases too
set enable_material = false;

with measured as (
  select core_plan($plan$
    explain (costs off)
    select * from
      (select count(unique1) from tenk1 where hundred > 10) ss
      right join (values (1),(2),(3)) v(x) on true
  $plan$) as report
)
select report ~ 'Nested Loop (Left|Right) Join' and report ~ 'Values Scan' as preserved,
       report ~ 'hundred (> 10|>= 11)\)' as lower_bound
from measured;

select * from
  (select count(unique1) from tenk1 where hundred > 10) ss
  right join (values (1),(2),(3)) v(x) on true;
select x, (select count(*) from tenk1 where hundred > x) as matches
from (values (10), (11), (12)) v(x) order by x;

with measured as (
  select core_plan($plan$
    explain (costs off)
    select * from
      (select count(*) from tenk1 where thousand > 99) ss
      right join (values (1),(2),(3)) v(x) on true
  $plan$) as report
)
select report ~ 'Nested Loop (Left|Right) Join' and report ~ 'Values Scan' as preserved,
       report ~ 'thousand (> 99|>= 100)\)' as lower_bound
from measured;

select * from
  (select count(*) from tenk1 where thousand > 99) ss
  right join (values (1),(2),(3)) v(x) on true;
select x, (select count(*) from tenk1 where thousand > x) as matches
from (values (99), (100), (101)) v(x) order by x;

-- test rescans for a Limit node with a parallel node beneath it.
reset enable_seqscan;
set enable_indexonlyscan to off;
set enable_indexscan to off;
alter table tenk1 set (parallel_workers = 0);
alter table tenk2 set (parallel_workers = 1);
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select count(*) from tenk1
      left join (select tenk2.unique1 from tenk2 order by 1 limit 1000) ss
      on tenk1.unique1 < ss.unique1 + 1
      where tenk1.unique1 < 2
  $plan$) as report
)
select report ~ 'Nested Loop Left Join' and report ~ 'tenk1\.unique1 < \(tenk2\.unique1 \+ 1\)' as joined,
       report ~ 'Limit \(actual rows=1000\.0+ loops=2\)' and
         report ~ 'Sort Key: tenk2\.unique1' as restarted
from measured;

select count(*) from tenk1
  left join (select tenk2.unique1 from tenk2 order by 1 limit 1000) ss
  on tenk1.unique1 < ss.unique1 + 1
  where tenk1.unique1 < 2;
select x, min(unique1), max(unique1), count(*)
from (values (0),(1),(2)) v(x) cross join lateral
  (select unique1 from tenk2 where unique1 >= v.x order by unique1 limit 1000) s
group by x order by x;
--reset the value of workers for each table as it was before this test.
alter table tenk1 set (parallel_workers = 4);
alter table tenk2 reset (parallel_workers);

reset enable_material;
reset enable_bitmapscan;
reset enable_indexonlyscan;
reset enable_indexscan;

-- test parallel bitmap heap scan.
set enable_seqscan to off;
set enable_indexscan to off;
set enable_hashjoin to off;
set enable_mergejoin to off;
set enable_material to off;
-- test prefetching, if the platform allows it
DO $$
BEGIN
 SET effective_io_concurrency = 50;
EXCEPTION WHEN invalid_parameter_value THEN
END $$;
set work_mem='64kB';  --set small work mem to force lossy pages
with measured as (
  select core_plan($plan$
    explain (costs off)
      select count(*) from tenk1, tenk2 where tenk1.hundred > 1 and tenk2.thousand=0
  $plan$) as report
)
select report ~ 'Nested Loop' and report ~ 'hundred > 1\)' and report ~ 'thousand = 0\)' as joined
from measured;

select count(*) from tenk1, tenk2 where tenk1.hundred > 1 and tenk2.thousand=0;

create table bmscantest (a int, t text);
insert into bmscantest select r, 'fooooooooooooooooooooooooooooooooooooooooooooooooooooooooooooooo' FROM generate_series(1,100000) r;
create index i_bmtest ON bmscantest(a);
select count(*) from bmscantest where a>1;
select count(*), count(distinct a), min(a), max(a), sum(a)
from bmscantest where a > 1 and a % 3 = 1;

-- test accumulation of stats for parallel nodes
reset enable_seqscan;
alter table tenk2 set (parallel_workers = 0);
with measured as (
  select core_plan($plan$
    explain (analyze, timing off, summary off, costs off, buffers off)
       select count(*) from tenk1, tenk2 where tenk1.hundred > 1
            and tenk2.thousand=0
  $plan$) as report
)
select sp_rows(report, 'Nested Loop') as joined,
       sp_rows(report, 'Seq Scan on tenk2') as outer_rows,
       report ~ 'Rows Removed by Filter: 9990\n' as filtered_outer,
       sp_rows(report, 'Seq Scan on tenk1') -
         coalesce(substring(report from 'Rows Removed by Join Filter: ([0-9]+)')::bigint, 0)
         as accepted_inner,
       report !~ 'Buffers:|actual time=|Planning Time:|Execution Time:|cost=' as quiet
from measured;

alter table tenk2 reset (parallel_workers);

reset work_mem;
with measured as (
  select core_plan($plan$
    explain (analyze, timing off, summary off, costs off, buffers off)
    select * from (select ten from tenk1 where ten < 100 order by ten) ss
    right join (values (1),(2),(3)) v(x) on true
  $plan$) as report
)
select sp_rows(report, 'Nested Loop (?:Left|Right) Join') as joined,
       report ~ 'Sort Key: tenk1\.ten' and report ~ 'Sort Method: [a-z]+ +Memory: [0-9]+kB' as sorted,
       report ~ 'Filter: \(ten < 100\)' as filtered
from measured;
select x, min(ten), max(ten), count(*), sum(ten)
from (values (0),(1),(2)) v(x) cross join lateral
  (select ten from tenk1 where ten >= v.x order by ten) s
group by x order by x;

reset enable_indexscan;
reset enable_hashjoin;
reset enable_mergejoin;
reset enable_material;
reset effective_io_concurrency;
drop table bmscantest;

-- test parallel merge join path.
set enable_hashjoin to off;
set enable_nestloop to off;

with measured as (
  select core_plan($plan$
    explain (costs off)
      select  count(*) from tenk1, tenk2 where tenk1.unique1 = tenk2.unique1
  $plan$) as report
)
select report ~ 'Merge Join' and report ~ 'Merge Cond: \(tenk1\.unique1 = tenk2\.unique1\)' as merge_keys
from measured;

select  count(*) from tenk1, tenk2 where tenk1.unique1 = tenk2.unique1;
select a.two, count(*), count(distinct a.unique1), count(distinct b.unique1)
from tenk1 a join tenk2 b on a.two = b.two
where a.unique1 < 8 and b.unique1 < 6 group by a.two order by 1;

reset enable_hashjoin;
reset enable_nestloop;

-- test parallel nestloop join path with materialization of the inner path
alter table tenk2 set (parallel_workers = 0);
with measured as (
  select core_plan($plan$
    explain (costs off)
    select * from tenk1 t1, tenk2 t2 where t1.two > t2.two
  $plan$) as report
)
select report ~ 'Nested Loop' and report ~ 'Join Filter: \(t1\.two > t2\.two\)' as join_keys,
       report ~ 'Materialize' and report ~ 'Seq Scan on tenk2 t2' as reused_inner
from measured;

-- Count the full join without returning 25 million wide rows.
select count(*) from tenk1 t1, tenk2 t2 where t1.two > t2.two;
select t1.unique1, t2.unique1 from tenk1 t1, tenk2 t2
where t1.two > t2.two and t1.unique1 < 5 and t2.unique1 < 4 order by 1, 2;

-- test that parallel nestloop join is not generated if the inner path is
-- not parallel-safe
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select * from tenk1 t1
        left join lateral
          (select t1.unique1 as x, * from tenk2 t2 order by 1) t2
        on true
    where t1.two > t2.two
  $plan$) as report
)
select split_part(report, 'Gather', 1) ~ 'Nested Loop'
       and report ~ 'Filter: \(t1\.two > t2\.two\)' as join_keys,
       report !~ 'Parallel Seq Scan on tenk2' and report !~ 'Sort Key: ' as inner_path,
       sp_rows(report, 'Nested Loop') as joined
from measured;

-- Keep x visible.  The inner query must bind it afresh on every match.
select t1.unique1, s.x, s.unique1
from tenk1 t1 left join lateral
  (select t1.unique1 as x, unique1, two from tenk2 where unique1 < 4 order by 1) s
  on t1.two > s.two
where t1.unique1 < 5 order by 1, 3;

alter table tenk2 reset (parallel_workers);

-- test gather merge
set enable_hashagg = false;

explain (costs off)
   select count(*) from tenk1 group by twenty;

select count(*) from tenk1 group by twenty;

--test expressions in targetlist are pushed down for gather merge
create function sp_simple_func(var1 integer) returns integer
as $$
begin
        return var1 + 10;
end;
$$ language plpgsql PARALLEL SAFE;

with measured as (
  select core_plan($plan$
    explain (costs off, verbose)
        select ten, sp_simple_func(ten) from tenk1 where ten < 100 order by ten
  $plan$) as report
)
select report ~ 'Output: [^\n]*sp_simple_func\([^\n]*ten\)' as expression,
       report ~ 'Sort Key: tenk1\.ten' and report ~ 'tenk1\.ten < 100' as ordered
from measured;

select count(*), bool_and(added = ten + 10) as projected,
       bool_and(ten = (position_in_result - 1) / 1000) as ordered
from (
  select ten, added, row_number() over () as position_in_result
  from (select ten, sp_simple_func(ten) as added from tenk1 where ten < 100 order by ten) ordered_rows
) numbered;

drop function sp_simple_func(integer);

-- test handling of SRFs in targetlist (bug in 10.0)

explain (costs off)
   select count(*), generate_series(1,2) from tenk1 group by twenty;

select count(*), generate_series(1,2) from tenk1 group by twenty;

-- test gather merge with parallel leader participation disabled
set parallel_leader_participation = off;

explain (costs off)
   select count(*) from tenk1 group by twenty;

select count(*) from tenk1 group by twenty;

reset parallel_leader_participation;

--test rescan behavior of gather merge
set enable_material = false;

with measured as (
  select core_plan($plan$
    explain (costs off)
    select * from
      (select string4, count(unique2)
       from tenk1 group by string4 order by string4) ss
      right join (values (1),(2),(3)) v(x) on true order by v.x, ss.string4
  $plan$) as report
)
select report ~ 'Group Key: tenk1\.string4' and report ~ 'Sort Key: [^\n]*column1, tenk1\.string4' as ordered_groups,
       report ~ 'Nested Loop (Left|Right) Join' as preserved
from measured;

select * from
  (select string4, count(unique2)
   from tenk1 group by string4 order by string4) ss
  right join (values (1),(2),(3)) v(x) on true order by v.x, ss.string4;
select x, s.string4, s.n
from (values (1),(2),(3)) v(x) cross join lateral
  (select string4, count(unique2) as n from tenk1 where unique1 >= v.x
   group by string4 order by string4) s
order by x, s.string4;

reset enable_material;

reset enable_hashagg;

-- check parallelized int8 aggregate (bug #14897)
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select avg(unique1::int8) from tenk1
  $plan$) as report
)
select report ~ 'Workers Launched: [1-9]' as workers,
       report ~ 'Finalize Aggregate' and report ~ 'Partial Aggregate' as combined,
       sp_rows(report, 'Parallel (?:Index Only Scan using tenk1_unique1|Seq Scan) on tenk1') as delivered
from measured;

select avg(unique1::int8) from tenk1;

-- gather merge test with a LIMIT
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
      select fivethous from tenk1 order by fivethous limit 4
  $plan$) as report
)
select report ~ '^Limit \(actual rows=4\.0+ loops=1\)' and report ~ 'Sort Key: fivethous' as bounded
from measured;

select fivethous from tenk1 order by fivethous limit 4;
-- Fetch across a duplicate key and close the cursor before end of input.
declare early_stop cursor for select fivethous, unique1 from tenk1 order by fivethous, unique1;
fetch forward 3 from early_stop;
fetch forward 1 from early_stop;
close early_stop;

-- gather merge test with 0 worker
set max_parallel_workers = 0;
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
       select string4 from tenk1 order by string4 limit 5
  $plan$) as report
)
select report ~ '^Limit \(actual rows=5\.0+ loops=1\)' and report ~ 'Sort Key: string4' as bounded
from measured;

select string4 from tenk1 order by string4 limit 5;
-- A full integer sort uses a parallel merge even without worker slots.
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select * from tenk1 order by tenthous
  $plan$) as report
)
select report ~ 'Workers Planned: [1-9]' and report ~ 'Workers Launched: 0\n' as fallback,
       report ~ '^Gather Merge \(actual rows=10000\.0+ loops=1\)' and
         report ~ 'Sort Key: tenthous' as merged,
       report ~ 'Parallel Seq Scan on tenk1 \(actual rows=10000\.0+ loops=1\)' as leader_only
from measured;
select count(*), bool_and(tenthous = position_in_result - 1) as ordered
from (select tenthous, row_number() over () as position_in_result
      from (select * from tenk1 order by tenthous) sorted) numbered;

-- gather merge test with 0 workers, with parallel leader
-- participation disabled (the leader will have to run the plan
-- despite the setting)
set parallel_leader_participation = off;
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
       select string4 from tenk1 order by string4 limit 5
  $plan$) as report
)
select report ~ '^Limit \(actual rows=5\.0+ loops=1\)' and report ~ 'Sort Key: string4' as bounded
from measured;

select string4 from tenk1 order by string4 limit 5;
-- A full integer sort uses a parallel merge even without worker slots.
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select * from tenk1 order by tenthous
  $plan$) as report
)
select report ~ 'Workers Planned: [1-9]' and report ~ 'Workers Launched: 0\n' as fallback,
       report ~ '^Gather Merge \(actual rows=10000\.0+ loops=1\)' and
         report ~ 'Sort Key: tenthous' as merged,
       report ~ 'Parallel Seq Scan on tenk1 \(actual rows=10000\.0+ loops=1\)' as leader_only
from measured;
select count(*), bool_and(tenthous = position_in_result - 1) as ordered
from (select tenthous, row_number() over () as position_in_result
      from (select * from tenk1 order by tenthous) sorted) numbered;

reset parallel_leader_participation;
reset max_parallel_workers;

create function parallel_safe_volatile(a int) returns int as
  $$ begin return a; end; $$ parallel safe volatile language plpgsql;

-- Test gather merge atop of a sort of a partial path
with measured as (
  select core_plan($plan$
    explain (costs off)
    select * from tenk1 where four = 2
    order by four, hundred, parallel_safe_volatile(thousand)
  $plan$) as report
)
select report ~ 'four = 2\)' and report ~ 'Sort Key: [^\n]*hundred, [^\n]*thousand' as sort_keys
from measured;

select count(*), bool_and(four = 2) as filtered,
       bool_and(hundred = 2 + 4 * ((position_in_result - 1) / 100)) as prefix_order,
       bool_and(thousand = hundred + 100 * (((position_in_result - 1) % 100) / 10)) as suffix_order
from (
  select four, hundred, thousand, row_number() over () as position_in_result
  from (select * from tenk1 where four = 2
        order by four, hundred, parallel_safe_volatile(thousand)) sorted
) numbered;

-- Test gather merge atop of an incremental sort a of partial path
set min_parallel_index_scan_size = 0;
set enable_seqscan = off;

with measured as (
  select core_plan($plan$
    explain (costs off)
    select * from tenk1 where four = 2
    order by four, hundred, parallel_safe_volatile(thousand)
  $plan$) as report
)
select report ~ 'four = 2\)' and report ~ 'Sort Key: [^\n]*hundred, [^\n]*thousand' as sort_keys
from measured;

select count(*), bool_and(four = 2) as filtered,
       bool_and(hundred = 2 + 4 * ((position_in_result - 1) / 100)) as prefix_order,
       bool_and(thousand = hundred + 100 * (((position_in_result - 1) % 100) / 10)) as suffix_order
from (
  select four, hundred, thousand, row_number() over () as position_in_result
  from (select * from tenk1 where four = 2
        order by four, hundred, parallel_safe_volatile(thousand)) sorted
) numbered;

reset min_parallel_index_scan_size;
reset enable_seqscan;
-- This full sort puts equal prefixes in different worker inputs.
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select * from tenk1 order by hundred, thousand
  $plan$) as report
)
select report ~ 'Workers Launched: [1-9]' and report ~ 'Gather Merge' as merged,
       report ~ 'Sort Key: hundred, thousand' as keys,
       sp_rows(report, 'Parallel Seq Scan on tenk1') as input_rows
from measured;

-- Test GROUP BY with a gather merge path atop of a sort of a partial path
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
    select count(*) from tenk1
    group by twenty, parallel_safe_volatile(two)
  $plan$) as report
)
select report ~ '^Finalize GroupAggregate \(actual rows=20\.0+ loops=1\)' as complete,
       report ~ 'Gather Merge' and report ~ 'Workers Launched: [1-9]' as merged,
       report ~ 'Sort Key: twenty, [^\n]*two' as ordered,
       sp_rows(report, 'Parallel Seq Scan on tenk1') as input_rows,
       sp_rows(report, 'Partial (?:Hash|Group)Aggregate') between 20 and
         20 * (1 + substring(report from 'Workers Launched: ([0-9]+)')::int) as partial_groups
from measured;

select twenty, parallel_safe_volatile(two), count(*) from tenk1
group by twenty, parallel_safe_volatile(two) order by 1,2;

drop function parallel_safe_volatile(int);
-- A standalone safe function is eligible for a single-copy worker even
-- when a cast of the scanned column is evaluated by the leader.
create function sp_worker_error(n int) returns int language plpgsql parallel safe as $$
begin
  return ('BAAAAA' || repeat('abcd', n))::int2;
end;
$$;

SAVEPOINT settings;
SET LOCAL debug_parallel_query = 1;
with measured as (
  select core_plan($plan$
    explain (costs off)
      select stringu1::int2 from tenk1 where unique1 = 1
  $plan$) as report
)
select report ~ 'Index Scan using tenk1_unique1 on tenk1' and
         report ~ 'Index Cond: \(unique1 = 1\)' as point_lookup
from measured;
explain (costs off) select sp_worker_error(5000);

ROLLBACK TO SAVEPOINT settings;

-- exercise record typmod remapping between backends
CREATE FUNCTION make_record(n int)
  RETURNS RECORD LANGUAGE plpgsql PARALLEL SAFE AS
$$
BEGIN
  RETURN CASE n
           WHEN 1 THEN ROW(1)
           WHEN 2 THEN ROW(1, 2)
           WHEN 3 THEN ROW(1, 2, 3)
           WHEN 4 THEN ROW(1, 2, 3, 4)
           ELSE ROW(1, 2, 3, 4, 5)
         END;
END;
$$;
SAVEPOINT settings;
SET LOCAL debug_parallel_query = 1;
SELECT make_record(x) FROM (SELECT generate_series(1, 5) x) ss ORDER BY x;
ROLLBACK TO SAVEPOINT settings;
DROP function make_record(n int);

-- test the sanity of parallel query after the active role is dropped.
drop role if exists regress_parallel_worker;
create role regress_parallel_worker;
set role regress_parallel_worker;
reset session authorization;
drop role regress_parallel_worker;
set debug_parallel_query = 1;
select count(*) from tenk1;
reset debug_parallel_query;
reset role;

-- Window function calculation can't be pushed to workers.
with measured as (
  select core_plan($plan$
    explain (costs off, verbose)
      select count(*) from tenk1 a where (unique1, two) in
        (select unique1, row_number() over() from tenk1 b)
  $plan$) as report
)
select report ~ 'WindowAgg' and report ~ 'row_number\(\) OVER w1' as numbered,
       report ~ 'a\.unique1 = b\.unique1|b\.unique1 = a\.unique1'
       and report ~ 'a\.two = row_number\(\) OVER w1|\(row_number\(\) OVER w1\) = a\.two' as both_keys,
       split_part(report, 'Gather', 1) ~ 'WindowAgg' as global_window
from measured;

-- No order is specified for the first window.  Either 0 or 1 row can match.
select count(*) between 0 and 1 as at_most_one from tenk1 a where (unique1, two) in
  (select unique1, row_number() over() from tenk1 b);
select min(rn), max(rn), count(distinct rn), bool_and(unique1 + 1 = rn) as bound
from (select unique1, row_number() over(order by unique1) as rn from tenk1) numbered;

-- LIMIT/OFFSET within sub-selects can't be pushed to workers.
with measured as (
  select core_plan($plan$
    explain (analyze, costs off, timing off, summary off, buffers off)
      select * from tenk1 a where two in
        (select two from tenk1 b where stringu1 like '%AAAA' limit 3)
  $plan$) as report
)
-- A Gather on the outer scan is independent of the build-side limit.
select split_part(split_part(report, '->  Hash', 2), 'Gather', 1)
         ~ 'Limit \(actual rows=3(\.0+)? loops=1\)' as global_limit,
       report ~ 'stringu1 ~~ ''%AAAA''' as limited,
       report ~ 'a\.two = b\.two' as membership
from measured;

-- The fourth key would add another match if de-duplication preceded LIMIT.
select two, count(*) from tenk1 where two in
  (select case when unique1 < 3 then 0 else 1 end from tenk1
   where stringu1 like '%AAAA' order by unique1 limit 3)
group by two order by two;

-- to increase the parallel query test coverage
SAVEPOINT settings;
SET LOCAL debug_parallel_query = 1;
with measured as (
  select core_plan($plan$
    EXPLAIN (analyze, timing off, summary off, costs off, buffers off) SELECT * FROM tenk1
  $plan$) as report
)
select report ~ '^Gather \(actual rows=10000\.0+ loops=1\)' as complete,
       report ~ 'Workers Launched: [1-9]' as launched,
       sp_rows(report, 'Seq Scan on tenk1') as delivered,
       report !~ 'Buffers:|actual time=|Planning Time:|Execution Time:|cost=' as quiet
from measured;

select count(*), count(distinct unique1), min(unique1), max(unique1) from tenk1;
ROLLBACK TO SAVEPOINT settings;

-- The cast itself may be evaluated by the leader or a worker.  Compare
-- the entire long input, SQLSTATE and recovery for both execution paths.
savepoint settings;
set local debug_parallel_query = 1;
\set SHOW_CONTEXT never
select (stringu1 || repeat('abcd', 5000))::int2 from tenk1 where unique1 = 1;
\echo :SQLSTATE
\set SHOW_CONTEXT errors
rollback to savepoint settings;
select unique1, stringu1 from tenk1 where unique1 = 1;

-- The single-copy plan above must deliver the worker's error context.
savepoint settings;
set local debug_parallel_query = 1;
select sp_worker_error(5000);
\echo :SQLSTATE
rollback to savepoint settings;
select unique1, stringu1 from tenk1 where unique1 = 1;

-- test interaction with set-returning functions
SAVEPOINT settings;

-- multiple subqueries under a single Gather node
-- must set parallel_setup_cost > 0 to discourage multiple Gather nodes
SET LOCAL parallel_setup_cost = 10;
with measured as (
  select core_plan($plan$
    EXPLAIN (COSTS OFF)
    SELECT unique1 FROM tenk1 WHERE fivethous = tenthous + 1
    UNION ALL
    SELECT unique1 FROM tenk1 WHERE fivethous = tenthous + 1
  $plan$) as report
)
select report ~ 'Append' and regexp_count(report, 'fivethous = \(tenthous \+ 1\)') = 2 as both_branches
from measured;

insert into tenk1(unique1, unique2, fivethous, tenthous) values (10000, 10000, 2, 1);
select 1 as branch, unique1 from tenk1 where fivethous = tenthous + 1
union all
select 2, unique1 from tenk1 where fivethous = tenthous + 1
order by 1, 2;

ROLLBACK TO SAVEPOINT settings;

-- can't use multiple subqueries under a single Gather node due to initPlans
with measured as (
  select core_plan($plan$
    EXPLAIN (analyze, costs off, timing off, summary off, buffers off)
    SELECT unique1 FROM tenk1 WHERE fivethous =
      (SELECT unique1 FROM tenk1 WHERE fivethous = 1 LIMIT 1)
    UNION ALL
    SELECT unique1 FROM tenk1 WHERE fivethous =
      (SELECT unique2 FROM tenk1 WHERE fivethous = 1 LIMIT 1)
    ORDER BY 1
  $plan$) as report
)
select report ~ 'Append' and report ~ 'Sort Key: tenk1\.unique1' as ordered,
       regexp_count(report, 'InitPlan expr_1') = 2 and
         regexp_count(report, 'InitPlan expr_2') = 2 as independent,
       regexp_count(report, 'Limit \(actual rows=1\.0+ loops=1\)') as initializations
from measured;

select unique1, 1 as branch from tenk1 where fivethous =
  (select unique1 from tenk1 where fivethous = 1 order by unique1 limit 1)
union all
select unique1, 2 from tenk1 where fivethous =
  (select unique2 from tenk1 where fivethous = 1 order by unique1 limit 1)
order by 1;

-- test interaction with SRFs
SELECT unique1, generate_series(1, unique1) AS item
  FROM tenk1 WHERE unique1 BETWEEN 1 AND 2
  ORDER BY 1, 2;

with measured as (
  select core_plan($plan$
    EXPLAIN (VERBOSE, COSTS OFF)
    SELECT generate_series(1, two), array(select generate_series(1, two))
      FROM tenk1 ORDER BY tenthous
  $plan$) as report
)
select report ~ '^ProjectSet' and report ~ 'Sort Key: tenk1\.tenthous' as ordered,
       report ~ 'ARRAY\(SubPlan array_1\)' and
         regexp_count(report, 'generate_series\(1, tenk1\.two\)') >= 2 as bound
from measured;

select count(*), count(distinct tenthous), bool_and(two = 1 and item = 1 and items = array[1]) as bound,
       bool_and(tenthous = 2 * position_in_result - 1) as ordered
from (
  select tenthous, two, item, items, row_number() over () as position_in_result
  from (select tenthous, two, generate_series(1, two) as item,
               array(select generate_series(1, two)) as items
        from tenk1 order by tenthous) expanded
) numbered;

-- must disallow pushing sort below gather when pathkey contains an SRF
with measured as (
  select core_plan($plan$
    EXPLAIN (VERBOSE, COSTS OFF)
    SELECT unnest(ARRAY[]::integer[]) + 1 AS pathkey
      FROM tenk1 t1 JOIN tenk1 t2 ON TRUE
      ORDER BY pathkey
  $plan$) as report
)
select report ~ '^Sort\n' and report ~ 'Sort Key: [^\n]*unnest' and report ~ 'ProjectSet' as sorted_after_expansion
from measured;

select unnest(array[]::integer[]) + 1 as pathkey
from tenk1 t1 join tenk1 t2 on true where t1.unique1 < 2 and t2.unique1 < 3
order by pathkey;
select unnest(array[2,1,2]) + 1 as pathkey
from tenk1 t1 join tenk1 t2 on true where t1.unique1 < 2 and t2.unique1 < 3
order by pathkey;

-- test passing expanded-value representations to workers
CREATE FUNCTION make_some_array(int,int) returns int[] as
$$declare x int[];
  begin
    x[1] := $1;
    x[2] := $2;
    return x;
  end$$ language plpgsql parallel safe;
CREATE TABLE fooarr(f1 text, f2 int[], f3 text);
INSERT INTO fooarr VALUES('1', ARRAY[1,2], 'one');

PREPARE pstmt(text, int[]) AS SELECT * FROM fooarr WHERE f1 = $1 AND f2 = $2;
with measured as (
  select core_plan($plan$
    EXPLAIN (COSTS OFF) EXECUTE pstmt('1', make_some_array(1,2))
  $plan$) as report
)
select report ~ 'Scan on fooarr' and report ~ 'f1 = ''1''::text'
         and report ~ 'f2 = ''\{1,2\}''::integer\[\]' as bound
from measured;
EXECUTE pstmt('1', make_some_array(1,2));
insert into fooarr select i::text, array[i,i+1], 'other' from generate_series(2,1001) i;
analyze fooarr;
execute pstmt('499', make_some_array(499,500));
execute pstmt('499', make_some_array(500,499));
execute pstmt('499', null);
DEALLOCATE pstmt;

-- test interaction between subquery and partial_paths
CREATE VIEW tenk1_vw_sec WITH (security_barrier) AS SELECT * FROM tenk1;
with measured as (
  select core_plan($plan$
    EXPLAIN (COSTS OFF)
    SELECT 1 FROM tenk1_vw_sec
      WHERE (SELECT sum(f1) FROM int4_tbl WHERE f1 < unique1) < 100
  $plan$) as report
)
select report ~ 'SubPlan expr_1' and report ~ 'Aggregate' and report ~ 'Scan on int4_tbl' as correlated,
       report ~ 'f1 < [^\n]*unique1' and report ~ '< 100\)' as predicates
from measured;

-- An outer function must never observe rows excluded by the barrier.
create view sp_visible with (security_barrier) as select * from tenk1 where unique1 < 4;
create function sp_observe(key_value integer) returns integer language plpgsql parallel safe as $$
begin
  if key_value >= 4 then raise exception 'hidden key %', key_value; end if;
  return key_value;
end;
$$;
select unique1, (select sum(f1) from int4_tbl where f1 < unique1) as total
from sp_visible where sp_observe(unique1) >= 0 order by 1;

rollback;

-- test that a newly-created session role propagates to workers.
begin;
create role regress_parallel_worker;
set session authorization regress_parallel_worker;
select current_setting('session_authorization');
set debug_parallel_query = 1;
select current_setting('session_authorization');
rollback;

-- test that function option SET ROLE works in parallel workers.
create role regress_parallel_worker;

create function set_and_report_role() returns text as
  $$ select current_setting('role') $$ language sql parallel safe
  set role = regress_parallel_worker;

create function set_role_and_error(int) returns int as
  $$ select 1 / $1 $$ language sql parallel safe
  set role = regress_parallel_worker;

set debug_parallel_query = 0;
select set_and_report_role();
select set_role_and_error(0);
set debug_parallel_query = 1;
select set_and_report_role();
select set_role_and_error(0);
reset debug_parallel_query;

drop function set_and_report_role();
drop function set_role_and_error(int);
drop role regress_parallel_worker;

\if :check_parallel_worker_stats
-- Check parallel worker stats
select pg_stat_force_next_flush();
select parallel_workers_to_launch > :'parallel_workers_to_launch_before'  AS wrk_to_launch,
       parallel_workers_launched > :'parallel_workers_launched_before' AS wrk_launched
  from pg_stat_database
  where datname = current_database();
\endif
\unset check_parallel_worker_stats
