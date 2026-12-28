--
-- EXPLAIN
--
-- There are many test cases elsewhere that use EXPLAIN as a vehicle for
-- checking something else (usually planner behavior).  This file is
-- concerned with testing EXPLAIN in its own right.
--

-- To produce stable regression test output, it's usually necessary to
-- ignore details such as exact costs or row counts.  These filter
-- functions replace changeable output details with fixed strings.

create function explain_filter(text) returns setof text
language plpgsql as
$$
declare
    ln text;
begin
    for ln in execute $1
    loop
        -- Replace any numeric word with just 'N'
        ln := regexp_replace(ln, '-?\m\d+\M', 'N', 'g');
        -- In sort output, the above won't match units-suffixed numbers
        ln := regexp_replace(ln, '\m\d+kB', 'NkB', 'g');
        -- Ignore text-mode buffers output because it varies depending
        -- on the system state
        CONTINUE WHEN (ln ~ ' +Buffers: .*');
        -- Ignore text-mode "Planning:" line because whether it's output
        -- varies depending on the system state
        CONTINUE WHEN (ln = 'Planning:');
        return next ln;
    end loop;
end;
$$;

-- To produce valid JSON output, replace numbers with "0" or "0.0" not "N"
create function explain_filter_to_json(text) returns jsonb
language plpgsql as
$$
declare
    data text := '';
    ln text;
begin
    for ln in execute $1
    loop
        -- Replace any numeric word with just '0'
        ln := regexp_replace(ln, '\m\d+\M', '0', 'g');
        data := data || ln;
    end loop;
    return data::jsonb;
end;
$$;

-- Disable track_io_timing, to avoid output differences when
-- enabled.
set track_io_timing = off;

-- Simple cases

explain (costs off) select 1 as a, 2 as b having false;
select explain_filter('explain select * from int8_tbl i8');
select explain_filter('explain (analyze, buffers off) select * from int8_tbl i8');
-- Check the raw statistics before explain_filter removes buffer lines.
with measured as (
  select core_plan('explain (analyze, buffers off, verbose) select * from int8_tbl i8') as report
)
select report ~ 'Seq Scan on public\.int8_tbl i8 ' as source,
       report ~ 'Output: (i8\.)?q1, (i8\.)?q2\n' as columns,
       report ~ 'actual time=[0-9]+\.[0-9]+\.\.[0-9]+\.[0-9]+ rows=5\.0+ loops=1\)' as measured,
       report ~ 'Planning Time: [0-9.]+ ms' and report ~ 'Execution Time: [0-9.]+ ms' as summary,
       report !~ 'Buffers:' as no_buffers
from measured;
select explain_filter('explain (analyze, buffers, format text) select * from int8_tbl i8');
select explain_filter('explain (buffers, format text) select * from int8_tbl i8');

-- Extract each flat YAML mapping by indentation.  Keep the original
-- numeric values and distinguish scan, planning and serialization I/O.
with measured as (
  select core_plan('explain (analyze, serialize, buffers, io, format yaml) select * from int8_tbl i8') as report
), sections as (
  select report,
         substring(report from '^- Plan: *\n((?:    [^\n]+\n)+)') as scan,
         substring(report from '\n  Planning: *\n((?:    [^\n]+\n)+)') as planning,
         substring(report from '\n  Serialization: *\n((?:    [^\n]+\n)+)') as serialization
  from measured
)
select scan ~ 'Node Type: "Seq Scan"' and scan ~ 'Relation Name: "int8_tbl"' as source,
       scan ~ 'Actual Rows: 5\.0+\n' and scan ~ 'Actual Loops: 1\n' as measured,
       scan ~ 'Shared Read Blocks: [0-9]+\n' as scan_reads,
       planning ~ 'Shared Read Blocks: [0-9]+\n' as planning_reads,
       serialization ~ 'Shared Read Blocks: [0-9]+\n' as serialization_reads,
       scan ~ 'Average Prefetch Distance: [0-9]+\.[0-9]+\n' and
         scan ~ 'Max Prefetch Distance: [0-9]+\n' and scan ~ 'Prefetch Capacity: [0-9]+\n' as prefetch,
       scan ~ 'I/O Count: [0-9]+\n' and scan ~ 'I/O Waits: [0-9]+\n'
         and scan ~ 'Average I/O Size: [0-9]+\.[0-9]+\n'
         and scan ~ 'Average I/Os In Progress: [0-9]+\.[0-9]+\n' as io,
       serialization ~ 'Format: "text"' and serialization ~ 'Output Volume: [1-9][0-9]*\n'
         and serialization ~ 'Time: [0-9]+\.[0-9]+\n' as serialized,
       report !~ 'I/O (Read|Write) Time' as no_io_timing
from sections;

with measured as (
  select core_plan('explain (buffers, format json) select * from int8_tbl i8')::jsonb -> 0 as report
)
select report #>> '{Plan,Node Type}' as node,
       report #>> '{Plan,Relation Name}' as relation,
       jsonb_typeof(report #> '{Planning,Shared Read Blocks}') = 'number'
         and (report #>> '{Planning,Shared Read Blocks}') ~ '^[0-9]+$' as planning_reads,
       report #> '{Plan,Actual Rows}' is null and report #> '{Plan,Actual Loops}' is null as planning_only,
       report::text !~ 'I/O (Read|Write) Time' as no_io_timing
from measured;

-- Check expansion of window definitions

with windows as (
  select core_plan('explain verbose select sum(unique1) over w, sum(unique2) over (w order by hundred),
                    sum(tenthous) over (w order by hundred) from tenk1 window w as (partition by ten)') as report
)
select report ~ 'Output: sum\((tenk1\.)?unique1\) OVER w, \(?sum\((tenk1\.)?unique2\) OVER w1\)?, \(?sum\((tenk1\.)?tenthous\) OVER w1\M' as columns,
       report ~ 'Window: w AS \(PARTITION BY tenk1\.ten\)' as partitioned,
       report ~ 'Window: w1 AS \(PARTITION BY tenk1\.ten ORDER BY tenk1\.hundred\)' as ordered,
       regexp_count(report, 'Window: ') as definitions
from windows;

with windows as (
  select core_plan('explain verbose select sum(unique1) over w1, sum(unique2) over (w1 order by hundred),
                    sum(tenthous) over (w1 order by hundred rows 10 preceding)
                    from tenk1 window w1 as (partition by ten)') as report
)
select report ~ 'Output: sum\((tenk1\.)?unique1\) OVER w1, \(?sum\((tenk1\.)?unique2\) OVER w2\)?, \(?sum\((tenk1\.)?tenthous\) OVER w3\M' as columns,
       report ~ 'Window: w1 AS \(PARTITION BY tenk1\.ten\)' as partitioned,
       report ~ 'Window: w2 AS \(PARTITION BY tenk1\.ten ORDER BY tenk1\.hundred\)' as ordered,
       report ~ 'Window: w3 AS \(PARTITION BY tenk1\.ten ORDER BY tenk1\.hundred ROWS (''10''::bigint PRECEDING|BETWEEN ''10''::bigint PRECEDING AND CURRENT ROW)\)' as framed,
       regexp_count(report, 'Window: ') as definitions
from windows;

-- Check output including I/O timings.  These fields are conditional
-- but always set in JSON format, so check them only in this case.
set track_io_timing = on;
with measured as (
  select core_plan('explain (analyze, buffers, format json) select * from int8_tbl i8')::jsonb -> 0 as report
)
select report #>> '{Plan,Relation Name}' as relation,
       (report #>> '{Plan,Actual Rows}')::numeric = 5 as five_rows,
       (report #>> '{Plan,Actual Loops}')::integer as loops,
       section,
       jsonb_typeof(report -> section -> 'Shared Read Blocks') = 'number'
         and (report -> section ->> 'Shared Read Blocks') ~ '^[0-9]+$' as reads,
       count(*) filter (where jsonb_typeof(report -> section -> field) = 'number'
                         and (report -> section ->> field)::numeric >= 0) as valid_timings
from measured cross join (values ('Plan'), ('Planning')) as stages(section)
cross join (values ('Shared I/O Read Time'), ('Shared I/O Write Time'),
                   ('Local I/O Read Time'), ('Local I/O Write Time'),
                   ('Temp I/O Read Time'), ('Temp I/O Write Time')) as timings(field)
group by report, section order by section;
set track_io_timing = off;

-- SETTINGS option
-- We have to ignore other settings that might be imposed by the environment,
-- so printing the whole Settings field unfortunately won't do.

begin;
set local plan_cache_mode = force_generic_plan;
select true as "OK"
  from explain_filter('explain (settings) select * from int8_tbl i8') ln
  where ln ~ '^ *Settings: .*plan_cache_mode = ''force_generic_plan''';
select explain_filter_to_json('explain (settings, format json) select * from int8_tbl i8') #> '{0,Settings,plan_cache_mode}';
rollback;

-- GENERIC_PLAN option

select explain_filter('explain (generic_plan) select unique1 from tenk1 where thousand = $1');
-- should fail
-- The server may also report the dynamic SQL.  Check the failing frame.
do $$
declare failure_context text;
begin
  perform explain_filter('explain (analyze, generic_plan) select unique1 from tenk1 where thousand = $1');
  raise exception 'conflicting EXPLAIN options succeeded';
exception when sqlstate '22023' then
  get stacked diagnostics failure_context = pg_exception_context;
  raise notice '% %', sqlstate, sqlerrm;
  raise notice '%', substring(failure_context from 'PL/pgSQL function explain_filter\(text\) line [0-9]+ at FOR over EXECUTE statement');
end;
$$;

-- MEMORY option
select explain_filter('explain (memory) select * from int8_tbl i8');
select explain_filter('explain (memory, analyze, buffers off) select * from int8_tbl i8');
with measured as (
  select core_plan('explain (memory, summary, format yaml) select * from int8_tbl i8') as report
), sections as (
  select report, substring(report from '\n  Planning: *\n((?:    [^\n]+\n)+)') as planning
  from measured
)
select report ~ 'Relation Name: "int8_tbl"' as source,
       substring(planning from 'Memory Allocated: ([0-9]+)\n')::bigint >=
         substring(planning from 'Memory Used: ([0-9]+)\n')::bigint as allocated,
       substring(planning from 'Memory Used: ([0-9]+)\n')::bigint > 0 as used,
       report ~ '\n  Planning Time: [0-9]+\.[0-9]+\n' as timed,
       report !~ '(Actual Rows|Actual Loops|Execution Time):' as planning_only
from sections;
with measured as (
  select core_plan('explain (memory, analyze, format json) select * from int8_tbl i8')::jsonb -> 0 as report
)
select (report #>> '{Planning,Memory Allocated}')::bigint >=
         (report #>> '{Planning,Memory Used}')::bigint as allocated,
       (report #>> '{Planning,Memory Used}')::bigint > 0 as used,
       (report #>> '{Plan,Actual Rows}')::numeric = 5 as five_rows,
       (report #>> '{Plan,Actual Loops}')::integer as loops
from measured;

prepare int8_query as select * from int8_tbl i8;
select explain_filter('explain (memory) execute int8_query');

-- Test EXPLAIN (GENERIC_PLAN) with partition pruning
-- partitions should be pruned at plan time, based on constants,
-- but there should be no pruning based on parameter placeholders
create table gen_part (
  key1 integer not null,
  key2 integer not null
) partition by list (key1);
create table gen_part_1
  partition of gen_part for values in (1)
  partition by range (key2);
create table gen_part_1_1
  partition of gen_part_1 for values from (1) to (2);
create table gen_part_1_2
  partition of gen_part_1 for values from (2) to (3);
create table gen_part_2
  partition of gen_part for values in (2);
-- should scan gen_part_1_1 and gen_part_1_2, but not gen_part_2
insert into gen_part values (1,1), (1,2), (2,1);
with generic as (
  select core_plan('explain (generic_plan) select key1, key2 from gen_part where key1 = 1 and key2 = $1') as report
)
select report ~ 'Append' and report ~ 'Scan on gen_part_1_1 ' and report ~ 'Scan on gen_part_1_2 ' as both_leaves,
       report !~ 'Scan on gen_part_2 ' and regexp_count(report, 'Scan on gen_part_') = 2 as pruned,
       report ~ 'key1 = 1\)' and report ~ 'key2 = \$1\)' as predicates
from generic;
set plan_cache_mode = force_generic_plan;
prepare gen_part_lookup(int) as select key1, key2 from gen_part where key1 = 1 and key2 = $1;
execute gen_part_lookup(1);
execute gen_part_lookup(2);
execute gen_part_lookup(3);
execute gen_part_lookup(null);
deallocate gen_part_lookup;
reset plan_cache_mode;
drop table gen_part;

--
-- Test production of per-worker data
--
-- Read raw worker objects before projecting stable fields.  A parallel
-- plan may run entirely in the leader when no workers are available.

begin;
-- encourage use of parallel plans
set parallel_setup_cost=0;
set parallel_tuple_cost=0;
set min_parallel_table_scan_size=0;
set max_parallel_workers_per_gather=4;

with measured as (
  select core_plan('explain (analyze, verbose, buffers, format json)
                    select * from tenk1 order by tenthous')::jsonb -> 0 as report
), stages as (
  select report -> 'Plan' as root, report #> '{Plan,Plans,0}' as sorter,
         report #> '{Plan,Plans,0,Plans,0}' as scan
  from measured
)
select root ->> 'Node Type' as merge_node,
       (root ->> 'Actual Rows')::numeric = 10000 and (root ->> 'Actual Loops')::int = 1 as complete,
       (root ->> 'Workers Planned')::int > 0 and
         (root ->> 'Workers Launched')::int between 0 and (root ->> 'Workers Planned')::int as launched,
       (root ->> 'Shared Read Blocks') ~ '^[0-9]+$' as reads,
       sorter ->> 'Node Type' as sort_node, sorter -> 'Sort Key' as sort_key,
       scan ->> 'Relation Name' as relation, scan ->> 'Parallel Aware' as parallel,
       case when (root ->> 'Workers Launched')::int = 0 then
              coalesce(jsonb_array_length(sorter -> 'Workers'), 0) = 0 and
              coalesce(jsonb_array_length(scan -> 'Workers'), 0) = 0
            else
              jsonb_typeof(sorter -> 'Workers') = 'array' and
              jsonb_typeof(scan -> 'Workers') = 'array' and
              jsonb_array_length(sorter -> 'Workers') = (root ->> 'Workers Launched')::int and
              jsonb_array_length(scan -> 'Workers') = (root ->> 'Workers Launched')::int and
              (select bool_and(coalesce(
                        jsonb_typeof(worker -> 'Worker Number') = 'number' and
                        jsonb_typeof(worker -> 'Actual Rows') = 'number' and
                        jsonb_typeof(worker -> 'Actual Loops') = 'number' and
                        (worker ->> 'Actual Rows')::numeric >= 0 and (worker ->> 'Actual Loops')::int > 0,
                        false))
                 from jsonb_array_elements((sorter -> 'Workers') || (scan -> 'Workers')) as w(worker))
       end as worker_stats
from stages;

rollback;

-- Test display of temporary objects
create temp table t1(f1 float8);

create function pg_temp.mysin(float8) returns float8 language plpgsql
as 'begin return sin($1); end';

with measured as (
  select core_plan('explain (verbose) select * from t1 where pg_temp.mysin(f1) < 0.5') as report
)
select report ~ 'Scan on pg_temp\.t1\M' as temporary_table,
       report ~ 'Output: (t1\.)?f1\n' as column_name,
       replace(report, nspname::text || '.', 'pg_temp.') ~
         'Filter: \(pg_temp\.mysin\(t1\.f1\) < ''0\.5''::double precision\)' as temporary_function
from measured, pg_namespace where oid = pg_my_temp_schema();

-- Test compute_query_id
set compute_query_id = on;
with measured as (
  select core_plan('explain (verbose) select * from int8_tbl i8') as first_plan,
         core_plan('explain (verbose) select * from int8_tbl i8') as second_plan
)
select first_plan ~ 'Scan on public\.int8_tbl i8 ' and first_plan ~ 'Output: (i8\.)?q1, (i8\.)?q2\n' as columns,
       substring(first_plan from 'Query Identifier: (-?[0-9]+)\n') =
         substring(second_plan from 'Query Identifier: (-?[0-9]+)\n') as stable_id
from measured;
set compute_query_id = off;
with measured as (
  select core_plan('explain (verbose) select * from int8_tbl i8') as report
)
select report ~ 'Scan on public\.int8_tbl i8 ' and report !~ 'Query Identifier:' as no_id
from measured;
set compute_query_id = on;

-- Test compute_query_id with utility statements containing plannable query
with measured as (
  select core_plan('explain (verbose) declare test_cur cursor for select * from int8_tbl') as cursor_plan,
         core_plan('explain (verbose) select * from int8_tbl') as inner_plan
)
select cursor_plan ~ 'Scan on public\.int8_tbl ' and
         cursor_plan ~ 'Output: (int8_tbl\.)?q1, (int8_tbl\.)?q2\n' as columns,
       substring(cursor_plan from 'Query Identifier: (-?[0-9]+)\n') =
         substring(inner_plan from 'Query Identifier: (-?[0-9]+)\n') as inner_id
from measured;
select explain_filter('explain (verbose) create table test_ctas as select 1');

-- Test SERIALIZE option
select explain_filter('explain (analyze,buffers off,serialize) select * from int8_tbl i8');
select explain_filter('explain (analyze,serialize text,buffers,timing off) select * from int8_tbl i8');
select explain_filter('explain (analyze,serialize binary,buffers,timing) select * from int8_tbl i8');
-- this tests an edge case where we have no data to return
select explain_filter('explain (analyze,buffers off,serialize) create temp table explain_temp as select * from int8_tbl i8');

-- Test tuplestore storage usage in Window aggregate (memory case)
select explain_filter('explain (analyze,buffers off,costs off) select sum(n) over() from generate_series(1,10) a(n)');
-- Test tuplestore storage usage in Window aggregate (disk case)
set work_mem to 64;
select explain_filter('explain (analyze,buffers off,costs off) select sum(n) over() from generate_series(1,2500) a(n)');
-- Test tuplestore storage usage in Window aggregate (memory and disk case, final result is disk)
-- The large partition is followed by two rows that fit in memory.
-- The peak must still be the peak of the large partition alone.
with measured as (
  select core_plan('explain (analyze,buffers off,costs off) select sum(n) over(partition by m)
                    from (select n < 3 as m, n from generate_series(1,2500) a(n))') as mixed,
         core_plan('explain (analyze,buffers off,costs off) select sum(n) over(partition by m)
                    from (select n < 3 as m, n from generate_series(3,2500) a(n))') as large
)
select mixed ~ '^WindowAgg \(actual time=[0-9.]+ rows=2500\.0+ loops=1\)' as complete,
       mixed ~ 'Window: w1 AS \(PARTITION BY ' as partitioned,
       substring(mixed from 'Storage: Disk  Maximum Storage: ([1-9][0-9]*)kB')::int =
         substring(large from 'Storage: Disk  Maximum Storage: ([1-9][0-9]*)kB')::int as disk_peak
from measured;
reset work_mem;
