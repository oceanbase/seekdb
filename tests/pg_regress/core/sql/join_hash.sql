--
-- exercises for the hash join code
--

begin;

set local min_parallel_table_scan_size = 0;
set local parallel_setup_cost = 0;
set local enable_hashjoin = on;

-- Extract the requested execution node, including nodes below Gather.
create or replace function hash_test_node(node json, kind text)
returns json language plpgsql
as
$$
declare
  x json;
  child json;
begin
  if node->>'Node Type' = kind then
    return node;
  else
    for child in select json_array_elements(node->'Plans')
    loop
      x := hash_test_node(child, kind);
      if x is not null then
        return x;
      end if;
    end loop;
    return null;
  end if;
end;
$$;

-- Compare the actual joined rows across all loops. A private hash builds
-- the complete input per participant, a shared hash divides it among them.
-- A counted hash may store just one entry for a single repeated key.
create function check_hash_build(query text, mode text, budget text, skewed bool default false)
returns bool language plpgsql as $$
declare
  root json;
  hash_node json;
  join_node json;
  gather_node json;
  shared bool;
  built numeric;
  joined numeric;
  original int;
  final int;
begin
  root := core_plan('explain (analyze, costs off, timing off, buffers off, summary off, format json) '
                    || query)::json->0->'Plan';
  hash_node := hash_test_node(root, 'Hash');
  join_node := hash_test_node(root, 'Hash Join');
  gather_node := hash_test_node(root, 'Gather');
  shared := coalesce((hash_node->>'Parallel Aware')::bool, false);
  if hash_node is null or join_node is null then
    return false;
  end if;
  if mode = 'serial' and (shared or gather_node is not null) then
    return false;
  end if;
  if mode = 'one_worker' and coalesce((gather_node->>'Workers Planned')::int, 0) > 1 then
    return false;
  end if;
  if mode in ('shared', 'private', 'workers') then
    if coalesce((gather_node->>'Workers Launched')::int, 0) < 1 then
      return false;
    end if;
    if mode = 'workers' and (join_node->>'Actual Loops')::int is distinct from
         (gather_node->>'Workers Launched')::int then
      return false;
    end if;
    if (mode = 'shared' and not shared) or (mode = 'private' and shared) then
      return false;
    end if;
  end if;
  joined := round((join_node->>'Actual Rows')::numeric * (join_node->>'Actual Loops')::int);
  built := (hash_node->>'Actual Rows')::numeric;
  if shared then
    built := round(built * (hash_node->>'Actual Loops')::int);
  end if;
  if joined is distinct from 20000 or coalesce((hash_node->>'Actual Loops')::int, 0) <= 0
     or (built is distinct from 20000 and (not skewed or built is distinct from 1)) then
    return false;
  end if;

  -- Validate batch transitions when the build exposes batch accounting.
  original := (hash_node->>'Original Hash Batches')::int;
  final := (hash_node->>'Hash Batches')::int;
  if original is not null or final is not null then
    if original is null or final is null or original < 1 or final < original
       or coalesce((hash_node->>'Peak Memory Usage')::int, 0) < 1 then
      return false;
    end if;
    if budget = 'fits' then
      return final = 1;
    elsif budget = 'multibatch' then
      return original > 1 and final = original;
    elsif budget = 'underestimated' then
      return final > original;
    end if;
  end if;
  return true;
end;
$$;

-- Make a simple relation with well distributed keys and correctly
-- estimated size.
create table simple as
  select generate_series(1, 20000) AS id, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
insert into simple values (null, null);
alter table simple set (parallel_workers = 2);
analyze simple;

-- Make a relation whose size we will under-estimate.  We want stats
-- to say 1000 rows, but actually there are 20,000 rows.
create table bigger_than_it_looks as
  select generate_series(1, 20000) as id, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
alter table bigger_than_it_looks set (parallel_workers = 2);
analyze bigger_than_it_looks;
update pg_class set reltuples = 1000 where relname = 'bigger_than_it_looks';

-- Make a relation whose size we underestimate and that also has a
-- kind of skew that breaks our batching scheme.  We want stats to say
-- 2 rows, but actually there are 20,000 rows with the same key.
create table extremely_skewed (id int, t text);
alter table extremely_skewed set (parallel_workers = 2);
analyze extremely_skewed;
insert into extremely_skewed
  select 42 as id, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'
  from generate_series(1, 20000);
update pg_class
  set reltuples = 2, relpages = pg_relation_size('extremely_skewed') / 8192
  where relname = 'extremely_skewed';

-- Make a relation with several enormous tuples.
create table wide as select generate_series(1, 3) as id, rpad('', 320000, 'x') as t;
-- Check both the intentional estimate error and the actual multiplicities.
select relname, reltuples < 20000 as underestimated
from pg_class where relname in ('bigger_than_it_looks', 'extremely_skewed') order by relname;
select count(*), count(distinct id) from bigger_than_it_looks;
select id, count(*) from extremely_skewed group by id;
-- The "optimal" case: the hash table fits in memory; we plan for 1
-- batch, we stick to that number, and peak memory usage stays within
-- our work_mem budget

-- non-parallel
savepoint settings;
set local max_parallel_workers_per_gather = 0;
set local work_mem = '4MB';
set local hash_mem_multiplier = 1.0;
explain (costs off)
  select count(*) from simple r join simple s using (id);
select count(*) from simple r join simple s using (id);
select check_hash_build('select count(*) from simple r join simple s using (id)',
                        'serial', 'fits');
rollback to settings;

-- parallel with parallel-oblivious hash join
savepoint settings;
set local max_parallel_workers_per_gather = 2;
set local work_mem = '4MB';
set local hash_mem_multiplier = 1.0;
set local enable_parallel_hash = off;
explain (costs off)
  select count(*) from simple r join simple s using (id);
select count(*) from simple r join simple s using (id);
select check_hash_build('select count(*) from simple r join simple s using (id)',
                        'private', 'fits');
rollback to settings;

-- parallel with parallel-aware hash join
savepoint settings;
set local max_parallel_workers_per_gather = 2;
set local work_mem = '4MB';
set local hash_mem_multiplier = 1.0;
set local enable_parallel_hash = on;
select plan_text ~ 'Hash Join' and plan_text ~ 'Hash Cond: [(]r[.]id = s[.]id[)]' as id_join,
       plan_text ~ 'Parallel Hash' and plan_text ~ 'Parallel Seq Scan on simple s' as shared_build
from (select core_plan($plan$explain (costs off)
select count(*) from simple r join simple s using (id)
$plan$) as plan_text) p;
select count(*) from simple r join simple s using (id);
select check_hash_build('select count(*) from simple r join simple s using (id)',
                        'shared', 'fits');
rollback to settings;

-- The "good" case: batches required, but we plan the right number; we
-- plan for some number of batches, and we stick to that number, and
-- peak memory usage says within our work_mem budget

-- non-parallel
savepoint settings;
set local max_parallel_workers_per_gather = 0;
set local work_mem = '128kB';
set local hash_mem_multiplier = 1.0;
explain (costs off)
  select count(*) from simple r join simple s using (id);
select count(*) from simple r join simple s using (id);
select check_hash_build('select count(*) from simple r join simple s using (id)',
                        'serial', 'multibatch');
rollback to settings;

-- parallel with parallel-oblivious hash join
savepoint settings;
set local max_parallel_workers_per_gather = 2;
set local work_mem = '128kB';
set local hash_mem_multiplier = 1.0;
set local enable_parallel_hash = off;
explain (costs off)
  select count(*) from simple r join simple s using (id);
select count(*) from simple r join simple s using (id);
select check_hash_build('select count(*) from simple r join simple s using (id)',
                        'private', 'multibatch');
rollback to settings;

-- parallel with parallel-aware hash join
savepoint settings;
set local max_parallel_workers_per_gather = 2;
set local work_mem = '192kB';
set local hash_mem_multiplier = 1.0;
set local enable_parallel_hash = on;
select plan_text ~ 'Hash Join' and plan_text ~ 'Hash Cond: [(]r[.]id = s[.]id[)]' as id_join,
       plan_text ~ 'Parallel Hash' and plan_text ~ 'Parallel Seq Scan on simple s' as shared_build
from (select core_plan($plan$explain (costs off)
select count(*) from simple r join simple s using (id)
$plan$) as plan_text) p;
select count(*) from simple r join simple s using (id);
select check_hash_build('select count(*) from simple r join simple s using (id)',
                        'shared', 'multibatch');
-- parallel full multi-batch hash join
select count(*) from simple r full outer join simple s using (id);
rollback to settings;

-- The "bad" case: during execution we need to increase number of
-- batches; in this case we plan for 1 batch, and increase at least a
-- couple of times, and peak memory usage stays within our work_mem
-- budget

-- non-parallel
savepoint settings;
set local max_parallel_workers_per_gather = 0;
set local work_mem = '128kB';
set local hash_mem_multiplier = 1.0;
explain (costs off)
  select count(*) FROM simple r JOIN bigger_than_it_looks s USING (id);
select count(*) FROM simple r JOIN bigger_than_it_looks s USING (id);
select check_hash_build('select count(*) FROM simple r JOIN bigger_than_it_looks s USING (id)',
                        'serial', 'underestimated');
rollback to settings;

-- parallel with parallel-oblivious hash join
savepoint settings;
set local max_parallel_workers_per_gather = 2;
set local work_mem = '128kB';
set local hash_mem_multiplier = 1.0;
set local enable_parallel_hash = off;
explain (costs off)
  select count(*) from simple r join bigger_than_it_looks s using (id);
select count(*) from simple r join bigger_than_it_looks s using (id);
select check_hash_build('select count(*) from simple r join bigger_than_it_looks s using (id)',
                        'private', 'underestimated');
rollback to settings;

-- parallel with parallel-aware hash join
savepoint settings;
set local max_parallel_workers_per_gather = 1;
set local work_mem = '192kB';
set local hash_mem_multiplier = 1.0;
set local enable_parallel_hash = on;
select plan_text ~ 'Hash Join' and plan_text ~ 'Hash Cond: [(]r[.]id = s[.]id[)]' as id_join,
       plan_text ~ 'Scan on bigger_than_it_looks s' as build_input
from (select core_plan($plan$explain (costs off)
select count(*) from simple r join bigger_than_it_looks s using (id)
$plan$) as plan_text) p;
select count(*) from simple r join bigger_than_it_looks s using (id);
select check_hash_build('select count(*) from simple r join bigger_than_it_looks s using (id)',
                        'one_worker', 'underestimated');

-- A one-worker limit can result in a serial plan. Provide two workers to
-- exercise the shared build under the same underestimated statistics.
set local max_parallel_workers_per_gather = 2;
select check_hash_build('select count(*) from simple r join bigger_than_it_looks s using (id)',
                        'shared', 'underestimated');
select count(*) from simple r join bigger_than_it_looks s using (id);
rollback to settings;

-- The "ugly" case: increasing the number of batches during execution
-- doesn't help, so stop trying to fit in work_mem and hope for the
-- best; in this case we plan for 1 batch, increases just once and
-- then stop increasing because that didn't help at all, so we blow
-- right through the work_mem budget and hope for the best...

-- non-parallel
savepoint settings;
set local max_parallel_workers_per_gather = 0;
set local work_mem = '128kB';
set local hash_mem_multiplier = 1.0;
explain (costs off)
  select count(*) from simple r join extremely_skewed s using (id);
select count(*) from simple r join extremely_skewed s using (id);
select check_hash_build('select count(*) from simple r join extremely_skewed s using (id)',
                        'serial', 'underestimated', true);
rollback to settings;

-- parallel with parallel-oblivious hash join
savepoint settings;
set local max_parallel_workers_per_gather = 2;
set local work_mem = '128kB';
set local hash_mem_multiplier = 1.0;
set local enable_parallel_hash = off;
select plan_text ~ 'Hash Join' and plan_text ~ 'Hash Cond: [(]r[.]id = s[.]id[)]' as id_join,
       plan_text ~ 'Gather' and plan_text !~ 'Parallel Hash' as private_build
from (select core_plan($plan$explain (costs off)
select count(*) from simple r join extremely_skewed s using (id)
$plan$) as plan_text) p;
select count(*) from simple r join extremely_skewed s using (id);
select check_hash_build('select count(*) from simple r join extremely_skewed s using (id)',
                        'private', 'underestimated', true);
rollback to settings;

-- parallel with parallel-aware hash join
savepoint settings;
set local max_parallel_workers_per_gather = 1;
set local work_mem = '128kB';
set local hash_mem_multiplier = 1.0;
set local enable_parallel_hash = on;
select plan_text ~ 'Hash Join' and plan_text ~ 'Hash Cond: [(]r[.]id = s[.]id[)]' as id_join,
       plan_text ~ 'Scan on extremely_skewed s' as build_input
from (select core_plan($plan$explain (costs off)
select count(*) from simple r join extremely_skewed s using (id)
$plan$) as plan_text) p;
select count(*) from simple r join extremely_skewed s using (id);
select check_hash_build('select count(*) from simple r join extremely_skewed s using (id)',
                        'one_worker', 'underestimated', true);

-- A one-worker limit can result in a serial plan. Provide two workers to
-- exercise the shared build under the same underestimated statistics.
set local max_parallel_workers_per_gather = 2;
select check_hash_build('select count(*) from simple r join extremely_skewed s using (id)',
                        'shared', 'underestimated', true);
select count(*) from simple r join extremely_skewed s using (id);
rollback to settings;

-- A couple of other hash join tests unrelated to work_mem management.

-- Check that EXPLAIN ANALYZE has data even if the leader doesn't participate
savepoint settings;
set local max_parallel_workers_per_gather = 2;
set local work_mem = '4MB';
set local hash_mem_multiplier = 1.0;
set local parallel_leader_participation = off;
select check_hash_build('select count(*) from simple r join simple s using (id)',
                        'workers', 'fits');
select count(*) from simple r join simple s using (id);
rollback to settings;

-- Exercise rescans.  We'll turn off parallel_leader_participation so
-- that we can check that instrumentation comes back correctly.

create table join_foo as select generate_series(1, 3) as id, 'xxxxx'::text as t;
alter table join_foo set (parallel_workers = 0);
create table join_bar as select generate_series(1, 10000) as id, 'xxxxx'::text as t;
alter table join_bar set (parallel_workers = 2);
analyze join_foo, join_bar;

-- Three rescans must consume 30000 rows in total. When there are workers,
-- include all of their loops in that total. Check batching where reported.
create function check_hash_rescan(query text, multibatch bool) returns bool language plpgsql as $$
declare
  root json;
  join_node json;
  hash_node json;
  batches int;
begin
  root := core_plan('explain (analyze, costs off, timing off, buffers off, summary off, format json) '
                    || query)::json->0->'Plan';
  join_node := hash_test_node(root, 'Hash Join');
  hash_node := hash_test_node(root, 'Hash');
  batches := (hash_node->>'Hash Batches')::int;
  return coalesce((join_node->>'Actual Loops')::int, 0) >= 3
     and round((join_node->>'Actual Rows')::numeric * (join_node->>'Actual Loops')::int) = 30000
     and coalesce((hash_node->>'Actual Loops')::int, 0) >= 3
     and (batches is null or (batches > 1) = multibatch);
end;
$$;

-- multi-batch with rescan, parallel-oblivious
savepoint settings;
set enable_parallel_hash = off;
set parallel_leader_participation = off;
set min_parallel_table_scan_size = 0;
set parallel_setup_cost = 0;
set parallel_tuple_cost = 0;
set max_parallel_workers_per_gather = 2;
set enable_material = off;
set enable_mergejoin = off;
set work_mem = '64kB';
set hash_mem_multiplier = 1.0;
select plan_text ~ 'Nested Loop Left Join' and plan_text ~ 'Hash Join' as hashed_inner,
       plan_text ~ 'Hash Cond: [(]b1[.]id = b2[.]id[)]' as id_join,
       plan_text !~ 'Materialize' as direct_rescan,
       plan_text !~ 'Parallel Hash' as no_shared_build
from (select core_plan($plan$explain (costs off)
select count(*) from join_foo
    left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
    on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
$plan$) as plan_text) p;
select count(*) from join_foo
  left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
  on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1;
select check_hash_rescan($query$
select count(*) from join_foo
    left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
    on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
$query$, true);
-- A total of three alone would also pass if all three probes missed.
select join_foo.id, ss.id from join_foo
  left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
  on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
order by join_foo.id;
rollback to settings;

-- single-batch with rescan, parallel-oblivious
savepoint settings;
set enable_parallel_hash = off;
set parallel_leader_participation = off;
set min_parallel_table_scan_size = 0;
set parallel_setup_cost = 0;
set parallel_tuple_cost = 0;
set max_parallel_workers_per_gather = 2;
set enable_material = off;
set enable_mergejoin = off;
set work_mem = '4MB';
set hash_mem_multiplier = 1.0;
select plan_text ~ 'Nested Loop Left Join' and plan_text ~ 'Hash Join' as hashed_inner,
       plan_text ~ 'Hash Cond: [(]b1[.]id = b2[.]id[)]' as id_join,
       plan_text !~ 'Materialize' as direct_rescan,
       plan_text !~ 'Parallel Hash' as no_shared_build
from (select core_plan($plan$explain (costs off)
select count(*) from join_foo
    left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
    on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
$plan$) as plan_text) p;
select count(*) from join_foo
  left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
  on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1;
select check_hash_rescan($query$
select count(*) from join_foo
    left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
    on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
$query$, false);
-- A total of three alone would also pass if all three probes missed.
select join_foo.id, ss.id from join_foo
  left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
  on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
order by join_foo.id;
rollback to settings;

-- multi-batch with rescan, parallel-aware
savepoint settings;
set enable_parallel_hash = on;
set parallel_leader_participation = off;
set min_parallel_table_scan_size = 0;
set parallel_setup_cost = 0;
set parallel_tuple_cost = 0;
set max_parallel_workers_per_gather = 2;
set enable_material = off;
set enable_mergejoin = off;
set work_mem = '64kB';
set hash_mem_multiplier = 1.0;
select plan_text ~ 'Nested Loop Left Join' and plan_text ~ 'Hash Join' as hashed_inner,
       plan_text ~ 'Hash Cond: [(]b1[.]id = b2[.]id[)]' as id_join,
       plan_text !~ 'Materialize' as direct_rescan
from (select core_plan($plan$explain (costs off)
select count(*) from join_foo
    left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
    on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
$plan$) as plan_text) p;
select count(*) from join_foo
  left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
  on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1;
select check_hash_rescan($query$
select count(*) from join_foo
    left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
    on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
$query$, true);
-- A total of three alone would also pass if all three probes missed.
select join_foo.id, ss.id from join_foo
  left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
  on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
order by join_foo.id;
rollback to settings;

-- single-batch with rescan, parallel-aware
savepoint settings;
set enable_parallel_hash = on;
set parallel_leader_participation = off;
set min_parallel_table_scan_size = 0;
set parallel_setup_cost = 0;
set parallel_tuple_cost = 0;
set max_parallel_workers_per_gather = 2;
set enable_material = off;
set enable_mergejoin = off;
set work_mem = '4MB';
set hash_mem_multiplier = 1.0;
select plan_text ~ 'Nested Loop Left Join' and plan_text ~ 'Hash Join' as hashed_inner,
       plan_text ~ 'Hash Cond: [(]b1[.]id = b2[.]id[)]' as id_join,
       plan_text !~ 'Materialize' as direct_rescan
from (select core_plan($plan$explain (costs off)
select count(*) from join_foo
    left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
    on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
$plan$) as plan_text) p;
select count(*) from join_foo
  left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
  on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1;
select check_hash_rescan($query$
select count(*) from join_foo
    left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
    on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
$query$, false);
-- A total of three alone would also pass if all three probes missed.
select join_foo.id, ss.id from join_foo
  left join (select b1.id, b1.t from join_bar b1 join join_bar b2 using (id)) ss
  on join_foo.id < ss.id + 1 and join_foo.id > ss.id - 1
order by join_foo.id;
rollback to settings;

-- A full outer join where every non-NULL key is matched.

-- non-parallel
savepoint settings;
set local max_parallel_workers_per_gather = 0;
explain (costs off)
     select  count(*) from simple r full outer join simple s using (id);
select  count(*) from simple r full outer join simple s using (id);
rollback to settings;

-- parallelism not possible with parallel-oblivious full hash join
savepoint settings;
set enable_parallel_hash = off;
set local max_parallel_workers_per_gather = 2;
explain (costs off)
     select  count(*) from simple r full outer join simple s using (id);
select  count(*) from simple r full outer join simple s using (id);
rollback to settings;

-- Allow a shared build if the full join supports it.
savepoint settings;
set local max_parallel_workers_per_gather = 2;
select plan_text ~ 'Hash Full Join' as full_hash,
       plan_text ~ 'Hash Cond: [(]r[.]id = s[.]id[)]' as equal_keys
from (select core_plan($plan$explain (costs off)
select  count(*) from simple r full outer join simple s using (id)
$plan$) as plan_text) p;
select  count(*) from simple r full outer join simple s using (id);
-- Count both NULL rows separately by tagging the source side.
select count(*) filter (where r.present and s.present) as matched,
       count(*) filter (where s.present is null and r.id is null) as left_null,
       count(*) filter (where r.present is null and s.id is null) as right_null
from (select id, true as present from simple) r
full join (select id, true as present from simple) s using(id);
rollback to settings;

-- A full outer join where every record is not matched.

-- non-parallel
savepoint settings;
set local max_parallel_workers_per_gather = 0;
select plan_text ~ 'Hash Full Join' as full_hash,
       plan_text ~ 'Hash Cond: [^\n]*[(]0 - s[.]id[)]' and plan_text ~ 'Hash Cond: [^\n]*r[.]id' as negated_key,
       plan_text !~ 'Parallel Hash' as no_shared_build
from (select core_plan($plan$explain (costs off)
select  count(*) from simple r full outer join simple s on (r.id = 0 - s.id)
$plan$) as plan_text) p;
select  count(*) from simple r full outer join simple s on (r.id = 0 - s.id);
rollback to settings;

-- parallelism not possible with parallel-oblivious full hash join
savepoint settings;
set enable_parallel_hash = off;
set local max_parallel_workers_per_gather = 2;
select plan_text ~ 'Hash Full Join' as full_hash,
       plan_text ~ 'Hash Cond: [^\n]*[(]0 - s[.]id[)]' and plan_text ~ 'Hash Cond: [^\n]*r[.]id' as negated_key,
       plan_text !~ 'Parallel Hash' as no_shared_build
from (select core_plan($plan$explain (costs off)
select  count(*) from simple r full outer join simple s on (r.id = 0 - s.id)
$plan$) as plan_text) p;
select  count(*) from simple r full outer join simple s on (r.id = 0 - s.id);
rollback to settings;

-- Allow a shared build if the full join supports it.
savepoint settings;
set local max_parallel_workers_per_gather = 2;
select plan_text ~ 'Hash Full Join' as full_hash,
       plan_text ~ 'Hash Cond: [^\n]*[(]0 - s[.]id[)]' and plan_text ~ 'Hash Cond: [^\n]*r[.]id' as negated_key
from (select core_plan($plan$explain (costs off)
select  count(*) from simple r full outer join simple s on (r.id = 0 - s.id)
$plan$) as plan_text) p;
select  count(*) from simple r full outer join simple s on (r.id = 0 - s.id);
-- Check every unmatched key, including the NULL from each side.
select side, count(*) as keys, count(*) filter (where copies <> 1) as repeated
from (
  select case when r.present then 'left' else 'right' end as side,
         coalesce(r.id, s.id) as id, count(*) as copies
  from (select id, true as present from simple) r
  full join (select id, true as present from simple) s on r.id = 0 - s.id
  group by 1,2
) unmatched group by side order by side;
rollback to settings;


-- exercise special code paths for huge tuples (note use of non-strict
-- expression and left join required to get the detoasted tuple into
-- the hash table)

-- A wide value exceeds the entire budget before accounting for other rows.
savepoint settings;
set max_parallel_workers_per_gather = 2;
set enable_parallel_hash = on;
set work_mem = '128kB';
set hash_mem_multiplier = 1.0;
select plan_text ~ 'Left Join' and plan_text ~ 'id = wide(_1)?[.]id' as left_join,
       plan_text ~ 'id < 3' as inner_filter
from (select core_plan($plan$explain (costs off)
select length(max(s.t))
  from wide left join (select id, coalesce(t, '') || '' as t from wide where id < 3) s using (id)
$plan$) as plan_text) p;
select length(max(s.t))
from wide left join (select id, coalesce(t, '') || '' as t from wide where id < 3) s using (id);
-- Use distinct wide payloads and verify the whole value after the join,
-- including the one unmatched probe. A length check cannot detect swaps.
insert into wide select i, rpad(i::text, 320000, 'x') from generate_series(4, 32) g(i);
analyze wide;
select count(*) as probes, count(s.t) as matches,
       count(*) filter (where s.t is distinct from r.t and r.id < 32) as bad_values,
       count(*) filter (where r.id = 32 and s.t is null) as unmatched
from wide r left join
  (select id, coalesce(t, '') || '' as t from wide where id < 32) s using (id);
rollback to settings;


-- Hash join reuses the HOT status bit to indicate match status. This can only
-- be guaranteed to produce correct results if all the hash join tuple match
-- bits are reset before reuse. This is done upon loading them into the
-- hashtable.
SAVEPOINT settings;
SET enable_parallel_hash = on;
SET min_parallel_table_scan_size = 0;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;
CREATE TABLE hjtest_matchbits_t1(id int);
CREATE TABLE hjtest_matchbits_t2(id int);
INSERT INTO hjtest_matchbits_t1 VALUES (1);
INSERT INTO hjtest_matchbits_t2 VALUES (2);
-- Update should create a HOT tuple. If this status bit isn't cleared, we won't
-- correctly emit the NULL-extended unmatching tuple in full hash join.
UPDATE hjtest_matchbits_t2 set id = 2;
SELECT * FROM hjtest_matchbits_t1 t1 FULL JOIN hjtest_matchbits_t2 t2 ON t1.id = t2.id
  ORDER BY t1.id;
-- Test serial full hash join.
-- Resetting parallel_setup_cost should force a serial plan.
-- Just to be safe, however, set enable_parallel_hash to off, as parallel full
-- hash joins are only supported with shared hashtables.
RESET parallel_setup_cost;
SET enable_parallel_hash = off;
SELECT * FROM hjtest_matchbits_t1 t1 FULL JOIN hjtest_matchbits_t2 t2 ON t1.id = t2.id;
ROLLBACK TO settings;

rollback;

-- Verify that hash key expressions reference the correct
-- nodes. Hashjoin's hashkeys need to reference its outer plan, Hash's
-- need to reference Hash's outer plan (which is below HashJoin's
-- inner plan). It's not trivial to verify that the references are
-- correct (we don't display the hashkeys themselves), but if the
-- hashkeys contain subplan references, those will be displayed. Force
-- subplans to appear just about everywhere.
--
-- Bug report:
-- https://www.postgresql.org/message-id/CAPpHfdvGVegF_TKKRiBrSmatJL2dR9uwFCuR%2BteQ_8tEXU8mxg%40mail.gmail.com
--
BEGIN;
SET LOCAL enable_sort = OFF; -- avoid mergejoins
SET LOCAL from_collapse_limit = 1; -- allows easy changing of join order

CREATE TABLE hjtest_1 (a text, b int, id int, c bool);
CREATE TABLE hjtest_2 (a bool, id int, b text, c int);

INSERT INTO hjtest_1(a, b, id, c) VALUES ('text', 2, 1, false); -- matches
INSERT INTO hjtest_1(a, b, id, c) VALUES ('text', 1, 2, false); -- fails id join condition
INSERT INTO hjtest_1(a, b, id, c) VALUES ('text', 20, 1, false); -- fails < 50
INSERT INTO hjtest_1(a, b, id, c) VALUES ('text', 1, 1, false); -- fails (SELECT hjtest_1.b * 5) = (SELECT hjtest_2.c*5)

INSERT INTO hjtest_2(a, id, b, c) VALUES (true, 1, 'another', 2); -- matches
INSERT INTO hjtest_2(a, id, b, c) VALUES (true, 3, 'another', 7); -- fails id join condition
INSERT INTO hjtest_2(a, id, b, c) VALUES (true, 1, 'another', 90);  -- fails < 55
INSERT INTO hjtest_2(a, id, b, c) VALUES (true, 1, 'another', 3); -- fails (SELECT hjtest_1.b * 5) = (SELECT hjtest_2.c*5)
INSERT INTO hjtest_2(a, id, b, c) VALUES (true, 1, 'text', 1); --  fails hjtest_1.a <> hjtest_2.b;

-- At key 10 all four pairs pass the text and range filters. Only (1,1)
-- satisfies both sides of the correlated ID test, in either join order.
INSERT INTO hjtest_1 VALUES ('text', 2, 2, false);
INSERT INTO hjtest_2 VALUES (true, 3, 'another', 2);
-- Key 50 passes the ID test and the upper bound on hjtest_2 only.
INSERT INTO hjtest_1 VALUES ('text', 10, 1, false);
INSERT INTO hjtest_2 VALUES (true, 1, 'another', 10);

select plan_text ~ 'Hash Join' and plan_text ~ 'Hash Cond: [^\n]*SubPlan' as subplan_key,
       plan_text ~ 'Output: [(]hjtest_1[.]b [*] 5[)]' and plan_text ~ 'Output: [(]hjtest_2[.]c [*] 5[)]' as both_expressions,
       plan_text ~ 'hjtest_1[.]tableoid' and plan_text ~ 'hjtest_2[.]tableoid' as both_relations
from (select core_plan($plan$explain (costs off, verbose)
SELECT hjtest_1.a a1, hjtest_2.a a2,hjtest_1.tableoid::regclass t1, hjtest_2.tableoid::regclass t2
FROM hjtest_1, hjtest_2
WHERE
    hjtest_1.id = (SELECT 1 WHERE hjtest_2.id = 1)
    AND (SELECT hjtest_1.b * 5) = (SELECT hjtest_2.c*5)
    AND (SELECT hjtest_1.b * 5) < 50
    AND (SELECT hjtest_2.c * 5) < 55
    AND hjtest_1.a <> hjtest_2.b
$plan$) as plan_text) p;

SELECT hjtest_1.a a1, hjtest_2.a a2,hjtest_1.tableoid::regclass t1, hjtest_2.tableoid::regclass t2
FROM hjtest_1, hjtest_2
WHERE
    hjtest_1.id = (SELECT 1 WHERE hjtest_2.id = 1)
    AND (SELECT hjtest_1.b * 5) = (SELECT hjtest_2.c*5)
    AND (SELECT hjtest_1.b * 5) < 50
    AND (SELECT hjtest_2.c * 5) < 55
    AND hjtest_1.a <> hjtest_2.b;

select plan_text ~ 'Hash Join' and plan_text ~ 'Hash Cond: [^\n]*SubPlan' as subplan_key,
       plan_text ~ 'Output: [(]hjtest_1[.]b [*] 5[)]' and plan_text ~ 'Output: [(]hjtest_2[.]c [*] 5[)]' as both_expressions,
       plan_text ~ 'hjtest_1[.]tableoid' and plan_text ~ 'hjtest_2[.]tableoid' as both_relations
from (select core_plan($plan$explain (costs off, verbose)
SELECT hjtest_1.a a1, hjtest_2.a a2,hjtest_1.tableoid::regclass t1, hjtest_2.tableoid::regclass t2
FROM hjtest_2, hjtest_1
WHERE
    hjtest_1.id = (SELECT 1 WHERE hjtest_2.id = 1)
    AND (SELECT hjtest_1.b * 5) = (SELECT hjtest_2.c*5)
    AND (SELECT hjtest_1.b * 5) < 50
    AND (SELECT hjtest_2.c * 5) < 55
    AND hjtest_1.a <> hjtest_2.b
$plan$) as plan_text) p;

SELECT hjtest_1.a a1, hjtest_2.a a2,hjtest_1.tableoid::regclass t1, hjtest_2.tableoid::regclass t2
FROM hjtest_2, hjtest_1
WHERE
    hjtest_1.id = (SELECT 1 WHERE hjtest_2.id = 1)
    AND (SELECT hjtest_1.b * 5) = (SELECT hjtest_2.c*5)
    AND (SELECT hjtest_1.b * 5) < 50
    AND (SELECT hjtest_2.c * 5) < 55
    AND hjtest_1.a <> hjtest_2.b;
-- Isolate the two computed keys before applying the other join predicates.
-- Both input orders must produce exactly the same seven candidate pairs.
select x.k, x.id, y.id, y.b from
  (select *, (select hjtest_1.b * 5) as k from hjtest_1 offset 0) x
join (select *, (select hjtest_2.c * 5) as k from hjtest_2 offset 0) y using (k)
order by 1,2,3,4;
select x.k, x.id, y.id, y.b from
  (select *, (select hjtest_2.c * 5) as k from hjtest_2 offset 0) y
join (select *, (select hjtest_1.b * 5) as k from hjtest_1 offset 0) x using (k)
order by 1,2,3,4;
ROLLBACK;

-- Verify that we behave sanely when the inner hash keys contain parameters
-- (that is, outer or lateral references).  This situation has to defeat
-- re-use of the inner hash table across rescans.
begin;
set local enable_hashjoin = on;

explain (costs off)
select i8.q2, ss.* from
int8_tbl i8,
lateral (select t1.fivethous, i4.f1 from tenk1 t1 join int4_tbl i4
         on t1.fivethous = i4.f1+i8.q2 order by 1,2) ss;

select i8.q2, ss.* from
int8_tbl i8,
lateral (select t1.fivethous, i4.f1 from tenk1 t1 join int4_tbl i4
         on t1.fivethous = i4.f1+i8.q2 order by 1,2) ss;

rollback;
