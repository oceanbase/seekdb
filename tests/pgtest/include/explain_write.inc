-- Compare plans and visible rows for the same $mutation with and without ANALYZE.
-- Run $probe before each rollback, including after direct execution.
begin;
--eval explain(costs off,verbose) $mutation
--eval $probe
rollback;

begin;
--eval explain(format json,costs off,verbose) $mutation
--eval $probe
rollback;

begin;
--eval explain(analyze,timing off,buffers off,summary off,format json,costs off,verbose) $mutation
--eval $probe
rollback;

begin;
--eval explain(analyze,timing off,buffers off,summary off,costs off,verbose) $mutation
--eval $probe
rollback;

begin;
--eval $mutation
--eval $probe
rollback;
