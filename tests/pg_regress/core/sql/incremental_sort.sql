-- When there is a LIMIT clause, incremental sort is beneficial because
-- it only has to sort some of the groups, and not the entire table.
select plan_text ~ 'Limit' as bounded,
       plan_text ~ 'Sort Key: (t|tenk1)[.]four, (t|tenk1)[.]ten' as both_keys
from (select core_plan($plan$explain (costs off)
select * from (select * from tenk1 order by four) t order by four, ten
limit 1
$plan$) as plan_text) p;
select four, ten from (
  select * from (select * from tenk1 order by four) t order by four, ten limit 1
) first_row;

-- Force the incremental path and distinguish input consumed by the prefix
-- sort from the first group plus one lookahead row consumed by its parent.
set enable_sort = off;
select plan_text ~ 'Incremental Sort [(]actual rows=1[.]00 loops=1[)]' as one_row,
       plan_text ~ 'Presorted Key: (t|tenk1)[.]four' as prefix_four,
       plan_text ~ 'Sort [(]actual rows=2501[.]00 loops=1[)]' as one_group_and_lookahead,
       plan_text ~ 'Scan on tenk1 [(]actual rows=10000[.]00 loops=1[)]' as whole_input
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
select * from (select * from tenk1 order by four) t order by four, ten
limit 1
$plan$) as plan_text) p;
reset enable_sort;

-- When work_mem is not enough to sort the entire table, incremental sort
-- may be faster if individual groups still fit into work_mem.
set work_mem to '2MB';
select plan_text ~ 'Incremental Sort [(]actual rows=10000[.]00 loops=1[)]' as all_rows,
       plan_text ~ 'Sort Key: (t|tenk1)[.]four, (t|tenk1)[.]ten' as both_keys,
       plan_text ~ 'Presorted Key: (t|tenk1)[.]four' as prefix_four
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
select * from (select * from tenk1 order by four) t order by four, ten
$plan$) as plan_text) p;
-- Ties can occur in any order, but every input must keep its own sort keys.
select count(*), count(distinct unique1) as inputs,
       count(*) filter (where unique1 not between 0 and 9999 or four is distinct from unique1 % 4
                          or ten is distinct from unique1 % 10 or key < previous_key) as wrong
from (select unique1, four, ten, four * 10 + ten as key, lag(four * 10 + ten) over () as previous_key
      from (select * from (select * from tenk1 order by four) t order by four, ten) ordered) s;
reset work_mem;

create table t(a integer, b integer);

-- Check that LIMIT is above the incremental sort, allowing the derived
-- table's alias or its base table name in the sort keys.
create function check_bounded_sort(row_limit int) returns bool language plpgsql as $$
declare
  plan_text text;
begin
  plan_text := core_plan('explain (costs off) select * from (select * from t order by a) s '
                         || 'order by a, b limit ' || row_limit);
  return position('Limit' in plan_text) between 1 and position('Incremental Sort' in plan_text)
     and plan_text ~ 'Sort Key: [st][.]a, [st][.]b'
     and plan_text ~ 'Presorted Key: [st][.]a';
end;
$$;

create or replace function explain_analyze_inc_sort_nodes(query text)
returns jsonb language plpgsql
as
$$
declare
  elements jsonb;
  element jsonb;
  matching_nodes jsonb := '[]'::jsonb;
begin
  execute 'explain (analyze, costs off, summary off, timing off, buffers off, format ''json'') ' || query into strict elements;
  while jsonb_array_length(elements) > 0 loop
    element := elements->0;
    elements := elements - 0;
    case jsonb_typeof(element)
    when 'array' then
      if jsonb_array_length(element) > 0 then
        elements := elements || element;
      end if;
    when 'object' then
      if element ? 'Plan' then
        elements := elements || jsonb_build_array(element->'Plan');
        element := element - 'Plan';
      else
        if element ? 'Plans' then
          elements := elements || jsonb_build_array(element->'Plans');
          element := element - 'Plans';
        end if;
        if (element->>'Node Type')::text = 'Incremental Sort' then
          matching_nodes := matching_nodes || element;
        end if;
      end if;
    end case;
  end loop;
  return matching_nodes;
end;
$$;

-- Validate the raw statistics. A plan may report one space measurement
-- for the node or separate averages and peaks for its sort groups.
create function check_sort_stats(query text, expected_rows int)
returns bool language plpgsql as $$
declare
  nodes jsonb;
  node jsonb;
  group_stats jsonb;
  space_stats jsonb;
  group_key text;
  space_key text;
  average_space bigint;
  peak_space bigint;
begin
  nodes := explain_analyze_inc_sort_nodes(query);
  if jsonb_array_length(nodes) is distinct from 1 then
    return false;
  end if;
  node := nodes->0;
  if (node->>'Actual Rows')::numeric is distinct from expected_rows
     or (node->>'Actual Loops')::int is distinct from 1
     or jsonb_array_length(node->'Presorted Key') is distinct from 1
     or jsonb_array_length(node->'Sort Key') is distinct from 2
     or (node->'Presorted Key'->>0) is distinct from (node->'Sort Key'->>0)
     or coalesce(node->'Sort Key'->>0, '') !~ '[.]a$'
     or coalesce(node->'Sort Key'->>1, '') !~ '[.]b$' then
    return false;
  end if;
  if not (node ? 'Full-sort Groups') then
    return coalesce(node->>'Sort Method', '') <> ''
       and coalesce(node->>'Sort Space Type', '') in ('Memory', 'Disk')
       and coalesce((node->>'Sort Space Used')::bigint, 0) > 0;
  end if;
  for group_key in select unnest(array['Full-sort Groups', 'Pre-sorted Groups']::text[]) loop
    group_stats := node->group_key;
    if group_stats is null then
      continue;
    end if;
    if coalesce((group_stats->>'Group Count')::int, 0) <= 0
       or coalesce(group_stats->'Sort Methods Used'->>0, '') = ''
       or not (group_stats ? 'Sort Space Memory' or group_stats ? 'Sort Space Disk') then
      return false;
    end if;
    for space_key in select unnest(array['Sort Space Memory', 'Sort Space Disk']::text[]) loop
      space_stats := group_stats->space_key;
      if space_stats is not null then
        average_space := (space_stats->>'Average Sort Space Used')::bigint;
        peak_space := (space_stats->>'Peak Sort Space Used')::bigint;
        if average_space is null or peak_space is null or average_space <= 0 or peak_space < average_space then
          return false;
        end if;
      end if;
    end loop;
  end loop;
  return true;
end;
$$;

-- A single large group tested around each mode transition point.
insert into t(a, b) select i/100 + 1, i + 1 from generate_series(0, 999) n(i);
analyze t;
select check_bounded_sort(31);
select * from (select * from t order by a) s order by a, b limit 31;
select check_bounded_sort(32);
select * from (select * from t order by a) s order by a, b limit 32;
select check_bounded_sort(33);
select * from (select * from t order by a) s order by a, b limit 33;
select check_bounded_sort(65);
select * from (select * from t order by a) s order by a, b limit 65;
select check_bounded_sort(66);
select * from (select * from t order by a) s order by a, b limit 66;
delete from t;

-- Reverse each group so that keeping the first N inputs would be wrong.
-- With sufficient memory, the top-N heap starts just above 2*N input rows.
set work_mem = '4MB';
set enable_sort = off;
insert into t select i/140 + 1, i%140 + 1 from generate_series(0,1399) g(i);
analyze t;
create function check_top_n(n int, group_size int) returns bool language plpgsql as $$
declare
  query text;
  plan_text text;
  result int[];
begin
  query := format('select * from (select * from t where b <= %s order by a, b desc) s '
                  || 'order by a, b limit %s', group_size, n);
  plan_text := core_plan('explain (analyze, costs off, timing off, summary off, buffers off) ' || query);
  execute 'select array_agg(b) from (' || query || ') ordered where a = 1' into strict result;
  return plan_text ~ 'Incremental Sort' and plan_text ~ 'Presorted Key: [st][.]a'
     and (plan_text ~ 'Sort Method: top-N heapsort') = (group_size > 2*n)
     and result = array(select generate_series(1, n));
end;
$$;
select n, check_top_n(n, 2*n) as at_bound, check_top_n(n, 2*n+1) as above_bound
from (values (31), (32), (33), (65), (66)) limits(n) order by n;
drop function check_top_n(int, int);
delete from t;
reset enable_sort;
reset work_mem;

-- An initial large group followed by a small group.
insert into t(a, b) select i/50 + 1, i + 1 from generate_series(0, 999) n(i);
analyze t;
select check_bounded_sort(55);
select * from (select * from t order by a) s order by a, b limit 55;
-- Check statistics when the limit crosses two groups.
select plan_text ~ 'Incremental Sort [(]actual rows=55[.]00 loops=1[)]' as bounded_sort,
       plan_text ~ 'Presorted Key: [st][.]a\n[^\n]*Sort Methods?: [^\n]*Memory: [1-9][0-9]*kB' as method_and_space
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
select * from (select * from t order by a) s order by a, b limit 55
$plan$) as plan_text) p;
select check_sort_stats('select * from (select * from t order by a) s order by a, b limit 55', 55);
delete from t;

-- An initial small group followed by a large group.
insert into t(a, b) select (case when i < 5 then i else 9 end), i from generate_series(1, 1000) n(i);
analyze t;
select check_bounded_sort(70);
select * from (select * from t order by a) s order by a, b limit 70;
-- Checks case where we hit a group boundary at the last tuple of a batch.
-- Because the full sort state is bounded, we scan 64 tuples (the mode
-- transition point) but only retain 5. Thus when we transition modes, all
-- tuples in the full sort state have different prefix keys.
select check_bounded_sort(5);
select * from (select * from t order by a) s order by a, b limit 5;
-- Make the minimum of the large group arrive last.
select * from (select * from t order by a, b desc) s order by a, b limit 5;
-- Test rescan.
begin;
-- We force the planner to choose a plan with incremental sort on the right side
-- of a nested loop join node. That way we trigger the rescan code path.
set local enable_hashjoin = off;
set local enable_mergejoin = off;
set local enable_material = off;
set local enable_sort = off;
select plan_text ~ 'Nested Loop Left Join' as nested_left,
       plan_text ~ 'Incremental Sort [(]actual rows=1000[.]00 loops=([2-9]|[1-9][0-9]+)[)]' as rescanned,
       plan_text ~ 'Presorted Key: t_1[.]a' as presorted_inner
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
select * from t left join (select * from (select * from t order by a) v order by a, b) s on s.a = t.a where t.a in (1, 2)
$plan$) as plan_text) p;
select * from t left join (select * from (select * from t order by a) v order by a, b) s on s.a = t.a where t.a in (1, 2);
rollback;

-- try rescan with a LIMIT node where some scans receive a LIMIT NULL and
-- others receive a LIMIT <n>.

select plan_text ~ 'Limit [(]actual rows=134[.]33 loops=3[)]' as three_limits,
       plan_text ~ 'Sort Key: tenk1[.]hundred, tenk1[.]unique1' as both_keys
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
select v.n, count(*) from (values (null::int), (3), (null::int)) v(n),
lateral (select unique1 from tenk1 where hundred < 2
         order by hundred, unique1 limit v.n) s
group by v.n
order by v.n
$plan$) as plan_text) p;
-- Distinguish the first and last unbounded scan, including the ordered values.
select v.i, v.n, count(*), min(unique1), max(unique1)
from (values (1,null::int), (2,3), (3,null::int)) v(i,n),
lateral (select unique1 from (select hundred, unique1 from tenk1
                             where hundred < 2 order by hundred) u
         order by hundred, unique1 limit v.n) s
group by v.i, v.n order by v.i;

-- Check we get the correct results from that plan
select v.n, count(*) from (values (null::int), (3), (null::int)) v(n),
lateral (select unique1 from tenk1 where hundred < 2
         order by hundred, unique1 limit v.n) s
group by v.n
order by v.n;

-- Check statistics for singleton groups followed by a large group.
select plan_text ~ 'Incremental Sort [(]actual rows=70[.]00 loops=1[)]' as bounded_sort,
       plan_text ~ 'Presorted Key: [st][.]a\n[^\n]*Sort Methods?: [^\n]*Memory: [1-9][0-9]*kB' as method_and_space
from (select core_plan($plan$explain (analyze, costs off, buffers off, timing off, summary off)
select * from (select * from t order by a) s order by a, b limit 70
$plan$) as plan_text) p;
select check_sort_stats('select * from (select * from t order by a) s order by a, b limit 70', 70);
delete from t;

-- Small groups of 10 tuples each tested around each mode transition point.
insert into t(a, b) select i / 10, i from generate_series(1, 1000) n(i);
analyze t;
select check_bounded_sort(31);
select * from (select * from t order by a) s order by a, b limit 31;
select check_bounded_sort(32);
select * from (select * from t order by a) s order by a, b limit 32;
select check_bounded_sort(33);
select * from (select * from t order by a) s order by a, b limit 33;
select check_bounded_sort(65);
select * from (select * from t order by a) s order by a, b limit 65;
select check_bounded_sort(66);
select * from (select * from t order by a) s order by a, b limit 66;
-- Stop exactly at the group boundary, then include the lookahead row.
select * from (select * from t order by a, b desc) s order by a, b limit 9;
select * from (select * from t order by a, b desc) s order by a, b limit 10;
delete from t;

-- Small groups of only 1 tuple each tested around each mode transition point.
insert into t(a, b) select i, i from generate_series(1, 1000) n(i);
analyze t;
select check_bounded_sort(31);
select * from (select * from t order by a) s order by a, b limit 31;
select check_bounded_sort(32);
select * from (select * from t order by a) s order by a, b limit 32;
select check_bounded_sort(33);
select * from (select * from t order by a) s order by a, b limit 33;
select check_bounded_sort(65);
select * from (select * from t order by a) s order by a, b limit 65;
select check_bounded_sort(66);
select * from (select * from t order by a) s order by a, b limit 66;
-- Cross multiple input batches of singleton groups.
insert into t select i, i from generate_series(5000, 1001, -1) g(i);
analyze t;
select count(*), count(*) filter (where a is distinct from pos or b is distinct from pos) as misplaced
from (select row_number() over () as pos, a, b
      from (select * from (select * from t order by a) s order by a, b limit 4097) ordered) numbered;
drop function check_bounded_sort(int);
drop function check_sort_stats(text, int);
drop function explain_analyze_inc_sort_nodes(text);
drop table t;

-- Incremental sort vs. parallel queries
set min_parallel_table_scan_size = '1kB';
set min_parallel_index_scan_size = '1kB';
set parallel_setup_cost = 0;
set parallel_tuple_cost = 0;
set max_parallel_workers_per_gather = 2;

create table t (a int, b int, c int);
insert into t select mod(i,10),mod(i,10),i from generate_series(1,10000) s(i);
create index on t (a);
analyze t;

set enable_incremental_sort = off;
select plan_text ~ 'Sort Key: a, b, [(]?sum[(]c[)]' as order_by_sum,
       plan_text ~ 'Gather' as parallel_plan,
       plan_text !~ 'Incremental Sort' as no_incremental_sort
from (select core_plan($plan$explain (costs off)
select a,b,sum(c) from t group by 1,2 order by 1,2,3 limit 1
$plan$) as plan_text) p;
select a,b,sum(c) from t group by 1,2 order by 1,2,3 limit 1;

set enable_incremental_sort = on;
select plan_text ~ 'Sort Key: a, b, [(]?sum[(]c[)]' as order_by_sum,
       plan_text ~ 'Gather' as parallel_plan,
       plan_text ~ 'Incremental Sort' and plan_text ~ 'Presorted Key: a, b' as reuse_group_order
from (select core_plan($plan$explain (costs off)
select a,b,sum(c) from t group by 1,2 order by 1,2,3 limit 1
$plan$) as plan_text) p;
select a,b,sum(c) from t group by 1,2 order by 1,2,3 limit 1;

-- Incremental sort vs. set operations with varno 0
set enable_hashagg to off;
select plan_text ~ 'Unique' as deduplicate,
       plan_text ~ 'Sort Key: t[.]a, t[.]c' as sorted_by_a_c
from (select core_plan($plan$explain (costs off)
select * from t union select * from t order by 1,3
$plan$) as plan_text) p;
select count(*), count(distinct c),
       count(*) filter (where c not between 1 and 10000 or a is distinct from c % 10
                          or a is distinct from b or key <= prev) as wrong
from (select *, a * 10001 + c as key, lag(a * 10001 + c) over () as prev
      from (select * from t union select * from t order by 1,3) ordered) s;

-- The (a,b,c) order of the inputs conflicts with the requested (a,c) order.
select * from
  (select * from (values (1,1,3), (1,2,1), (2,1,2)) p(a,b,c) order by 1,2,3) p
union select * from
  (select * from (values (1,1,3), (1,3,0), (2,2,1)) q(a,b,c) order by 1,2,3) q
order by 1,3;

-- Check the complete keys after removing duplicates.
select plan_text ~ 'Unique' and plan_text ~ 'Sort Key: a, b' as sorted_distinct
from (select core_plan($plan$explain (costs off)
select distinct a,b from t
$plan$) as plan_text) p;
select distinct a,b from t order by a,b;

drop table t;

-- Sort pushdown can't go below where expressions are part of the rel target.
-- In particular this is interesting for volatile expressions which have to
-- go above joins since otherwise we'll incorrectly use expression evaluations
-- across multiple rows.
set enable_hashagg=off;
set enable_seqscan=off;
set enable_incremental_sort = off;
set parallel_tuple_cost=0;
set parallel_setup_cost=0;
set min_parallel_table_scan_size = 0;
set min_parallel_index_scan_size = 0;

-- Parallel sort below join.
select plan_text ~ 'Unique' as deduplicates,
       position('Nested Loop' in plan_text) between 1 and position('Sort Key:' in plan_text) as sort_before_expansion,
       plan_text ~ 'Sort Key: (t|tenk1)[.]unique1, [^\n]*stringu1' as both_keys
from (select core_plan($plan$explain (costs off)
select distinct sub.unique1, stringu1
from tenk1, lateral (select tenk1.unique1 from generate_series(1, 1000)) as sub
$plan$) as plan_text) p;
select position('Nested Loop' in plan_text) between 1 and position('Sort Key:' in plan_text) as sort_before_expansion,
       plan_text ~ 'Sort Key: (t|tenk1)[.]unique1, [^\n]*stringu1' as both_keys
from (select core_plan($plan$explain (costs off)
select sub.unique1, stringu1
from tenk1, lateral (select tenk1.unique1 from generate_series(1, 1000)) as sub
order by 1, 2
$plan$) as plan_text) p;
-- Parallel sort but with expression that can be safely generated at the base rel.
select plan_text ~ 'Unique' as deduplicates,
       position('Nested Loop' in plan_text) between 1 and position('Sort Key:' in plan_text) as sort_before_expansion,
       plan_text ~ 'Sort Key: (t|tenk1)[.]unique1, [^\n]*md5' as both_keys
from (select core_plan($plan$explain (costs off)
select distinct sub.unique1, md5(stringu1)
from tenk1, lateral (select tenk1.unique1 from generate_series(1, 1000)) as sub
$plan$) as plan_text) p;
select position('Nested Loop' in plan_text) between 1 and position('Sort Key:' in plan_text) as sort_before_expansion,
       plan_text ~ 'Sort Key: (t|tenk1)[.]unique1, [^\n]*md5' as both_keys
from (select core_plan($plan$explain (costs off)
select sub.unique1, md5(stringu1)
from tenk1, lateral (select tenk1.unique1 from generate_series(1, 1000)) as sub
order by 1, 2
$plan$) as plan_text) p;
-- Parallel sort with an aggregate that can be safely generated in parallel,
-- but we can't sort by partial aggregate values.
select plan_text ~ 'Sort Key: [(]?count[(][*][)]' as order_by_count,
       position('Aggregate' in plan_text) > position('Sort Key:' in plan_text) as final_count_first
from (select core_plan($plan$explain (costs off)
select count(*)
from tenk1 t1
join tenk1 t2 on t1.unique1 = t2.unique2
join tenk1 t3 on t2.unique1 = t3.unique1
order by count(*)
$plan$) as plan_text) p;
select count(*)
from tenk1 t1
join tenk1 t2 on t1.unique1 = t2.unique2
join tenk1 t3 on t2.unique1 = t3.unique1
order by count(*);
-- The ordering of partial counts differs from that of the final counts.
select a, count(*) from (
  select case when i <= 2000 then 1 else 2 end as a from generate_series(1, 5000) g(i)
  union all
  select 2 from generate_series(1, 5000)
) combined group by a order by count(*);
-- Parallel sort but with expression (correlated subquery) that
-- is prohibited in parallel plans.
select plan_text ~ 'Unique' as deduplicates,
       plan_text ~ 'Sort Key: (t|tenk1)[.]unique1, [^\n]*SubPlan' as both_keys
from (select core_plan($plan$explain (costs off)
select distinct
  unique1,
  (select t.unique1 from tenk1 where tenk1.unique1 = t.unique1)
from tenk1 t, generate_series(1, 1000)
$plan$) as plan_text) p;
select plan_text ~ 'Sort Key: (t|tenk1)[.]unique1, [^\n]*SubPlan' as both_keys
from (select core_plan($plan$explain (costs off)
select
  unique1,
  (select t.unique1 from tenk1 where tenk1.unique1 = t.unique1)
from tenk1 t, generate_series(1, 1000)
order by 1, 2
$plan$) as plan_text) p;
-- Parallel sort but with expression not available until the upper rel.
select plan_text ~ 'Unique' as deduplicates,
       position('Nested Loop' in plan_text) > position('Sort Key:' in plan_text) as sort_after_expansion,
       plan_text ~ 'Sort Key: (t|tenk1)[.]unique1, [^\n]*random' as both_keys
from (select core_plan($plan$explain (costs off)
select distinct sub.unique1, stringu1 || random()::text
from tenk1, lateral (select tenk1.unique1 from generate_series(1, 1000)) as sub
$plan$) as plan_text) p;
select position('Nested Loop' in plan_text) > position('Sort Key:' in plan_text) as sort_after_expansion,
       plan_text ~ 'Sort Key: (t|tenk1)[.]unique1, [^\n]*random' as both_keys
from (select core_plan($plan$explain (costs off)
select sub.unique1, stringu1 || random()::text
from tenk1, lateral (select tenk1.unique1 from generate_series(1, 1000)) as sub
order by 1, 2
$plan$) as plan_text) p;
-- Check deterministic projections across duplicate expansion on a bounded
-- sample. Every source row produces twenty copies and ten distinct text keys.
select count(*) as keys, sum(copies) as rows_seen, count(*) filter
       (where copies <> 20 or strings <> 1 or hashes <> 1 or refs <> 1 or variants <> 10) as wrong
from (
  select unique1, count(*) as copies, count(distinct stringu1) as strings,
         count(distinct hash_value) as hashes, count(distinct ref) as refs,
         count(distinct variant) as variants
  from (
    select t.unique1, t.stringu1, md5(t.stringu1) as hash_value,
           (select t.unique1 from tenk1 where tenk1.unique1 = t.unique1) as ref,
           t.stringu1 || (i % 10)::text as variant
    from tenk1 t, generate_series(1,20) g(i) where t.unique1 < 100
    order by 1,5
  ) expanded
  where unique1 = ref and hash_value = md5(stringu1)
  group by unique1
) checked;

-- Each copy must get its own volatile expression. Do not compare random values.
select count(*) as keys, min(copies) > 1 as per_row_evaluation
from (select unique1, count(*) as copies from (
        select distinct sub.unique1, stringu1 || random()::text
        from tenk1, lateral (select tenk1.unique1 from generate_series(1, 20)) as sub
        where tenk1.unique1 < 100
      ) expanded group by unique1) checked;
reset enable_hashagg;
reset enable_seqscan;
reset enable_incremental_sort;
reset parallel_tuple_cost;
reset parallel_setup_cost;
reset min_parallel_table_scan_size;
reset min_parallel_index_scan_size;

--
-- Test incremental sort for Append/MergeAppend
--
create table prt_tbl (a int, b int) partition by range (a);
create table prt_tbl_1 partition of prt_tbl for values from (0) to (100);
create table prt_tbl_2 partition of prt_tbl for values from (100) to (200);
insert into prt_tbl select i%200, i from generate_series(1,1000)i;
create index on prt_tbl_1(a);
create index on prt_tbl_2(a, b);
analyze prt_tbl;

set enable_seqscan to off;
set enable_bitmapscan to off;

-- Ensure we get an incremental sort for the subpath of Append
select plan_text ~ 'Append' and plan_text ~ 'Incremental Sort' as sort_partition,
       plan_text ~ 'Presorted Key: prt_tbl(_1)?[.]a' and plan_text ~ 'prt_tbl_1_a_idx' as first_prefix,
       plan_text ~ 'Index (Only )?Scan using prt_tbl_2_a_b_idx' as second_index
from (select core_plan($plan$explain (costs off)
select * from prt_tbl order by a, b
$plan$) as plan_text) p;
select count(*) filter (where a < 100) as first_partition,
       count(*) filter (where a >= 100) as second_partition,
       count(*) filter (where key is null or key <= prev or b not between 1 and 1000
                          or b % 200 <> a) as wrong
from (select *, a * 1001 + b as key, lag(a * 1001 + b) over () as prev
      from (select * from prt_tbl order by a, b) ordered) s;
select * from prt_tbl order by a,b limit 6;

-- Ensure we get an incremental sort for the subpath of MergeAppend
explain (costs off) select * from prt_tbl_1 union all select * from prt_tbl_2 order by a, b;

reset enable_bitmapscan;
reset enable_seqscan;
drop table prt_tbl;
