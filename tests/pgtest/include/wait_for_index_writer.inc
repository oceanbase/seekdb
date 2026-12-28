-- The original blocker committed. Wait until the builder observes the
-- second writer, who started after registration and still owns its changes.
--let $polls = 1000
--let $blocked = f
while ($blocked != t) {
  --let $blocked = `SELECT pg_catalog.pg_isolation_test_session_is_blocked($waiter_pid,'{$observer_pid}')`
  if ($blocked != t) {
    --dec $polls
    if ($polls == 0) {
      --die expected the index builder to wait for the concurrent writer
    }
    --sleep 0.005
  }
}
