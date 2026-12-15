-- After --send on waiter, return to default only once the expected edge
-- exists. Flushing the request alone does not guarantee a conflict.
--switch observer
--let $polls = 1000
--let $blocked = f
while ($blocked != t) {
  --let $blocked = `SELECT pg_catalog.pg_isolation_test_session_is_blocked($waiter_pid,'{$holder_pid}')`
  if ($blocked != t) {
    --dec $polls
    if ($polls == 0) {
      --die waiter $waiter_pid never blocked on holder $holder_pid
    }
    --sleep 0.005
  }
}
--let $unrelated = `SELECT pg_catalog.pg_isolation_test_session_is_blocked($waiter_pid,'{$observer_pid}')`
if ($unrelated != f) {
  --die unrelated observer was reported as a blocker
}
--switch default
