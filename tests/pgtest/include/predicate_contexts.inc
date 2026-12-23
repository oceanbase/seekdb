-- Check one input in each boolean context, including unreachable branches.
--eval select 1 from sem_probe where $predicate order by i
--eval select 1 from sem_probe where $predicate limit 0
--eval select not $predicate from sem_probe order by i
--eval select $predicate is true from sem_probe order by i
--eval select $predicate is unknown from sem_probe order by i
--eval select false and $predicate from sem_probe order by i
--eval select true or $predicate from sem_probe order by i
--eval select case when $predicate then 1 else 0 end from sem_probe order by i
--eval select count(*) filter (where $predicate) from sem_probe
--eval select 1 from sem_probe join (select 2 as x) s on $predicate order by i
--eval select count(*) from sem_probe group by i,t,b having $predicate
begin;
--eval update sem_probe set i=i where $predicate
rollback;
--eval delete from sem_probe where false and $predicate
