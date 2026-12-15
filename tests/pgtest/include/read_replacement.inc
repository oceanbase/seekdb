-- The writer has staged a replacement. Start the read before commit.
--switch waiter
--send
SELECT id,v FROM replaced;
--source include/wait_for_ddl_lock.inc
COMMIT;
--switch waiter
--reap
