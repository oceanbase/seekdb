--
-- PARALLEL
--

begin;

-- encourage use of parallel plans
set parallel_setup_cost=0;
set parallel_tuple_cost=0;
set min_parallel_table_scan_size=0;
set max_parallel_workers_per_gather=4;

--
-- Test write operations that has an underlying query that is eligible
-- for parallel plans
--
create table parallel_write as
    select length(stringu1) from tenk1 group by length(stringu1);
select * from parallel_write order by 1;
drop table parallel_write;

select length(stringu1) into parallel_write
    from tenk1 group by length(stringu1);
select * from parallel_write order by 1;
drop table parallel_write;

prepare prep_stmt as select length(stringu1) from tenk1 group by length(stringu1);
create table parallel_write as execute prep_stmt;
select * from parallel_write order by 1;
drop table parallel_write;

rollback;
