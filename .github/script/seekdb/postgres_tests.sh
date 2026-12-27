#!/usr/bin/env bash
set -euo pipefail

seekdb="$GITHUB_WORKSPACE/$SEEKDB_BINARY_PATH"
pgtest_dir=$(mktemp -d "${RUNNER_TEMP:?}/sqltest.XXXXXX")
regress_dir=$(mktemp -d "$RUNNER_TEMP/pg-regress.XXXXXX")

run_pgtest() {
  go -C tools/sqltest run -mod=vendor . --seekdb "$seekdb" \
    --test-root "$GITHUB_WORKSPACE/tests/pgtest" --run-dir "$pgtest_dir" -j 24 --case-timeout 1h \
    2>&1 | tee "$pgtest_dir/runner.log"
}

run_pg_regress() {
  export LC_ALL=C
  unset DATABASE DB_HOST DB_PORT PGOPTIONS
  timeout -k 30s 15m bash .github/script/seekdb/setup_pg19_client.sh "$regress_dir/client" \
    > "$regress_dir/setup.log" 2>&1 || {
      local status=$?
      tail -n 40 "$regress_dir/setup.log"
      return "$status"
    }
  grep -E '^(Building pg19-client-|Using cached pg19-client-|pg_regress |psql |pg_dump |pg_restore )' \
    "$regress_dir/setup.log" || true
  timeout -k 30s 15m tests/pg_regress/run.sh --schedule ci --logical-backup --user root --run-dir "$regress_dir" \
    --seekdb "$seekdb" --pg-bin-dir "$regress_dir/client/bin" \
    2>&1 | tee "$regress_dir/runner.log"
  test -s "$regress_dir/pg_regress_output/summary.json"
}

# Wait for both suites even when one fails, then publish their summaries together.
run_pgtest &
pgtest_pid=$!
run_pg_regress &
regress_pid=$!
pgtest_status=0
regress_status=0
wait "$pgtest_pid" || pgtest_status=$?
wait "$regress_pid" || regress_status=$?
{
  printf '### pgtest\n\n'
  grep -E '^(\[SUMMARY\] |FAILS: )' "$pgtest_dir/runner.log" ||
    printf 'No pgtest summary was produced (exit code %s).\n' "$pgtest_status"
  printf '\n### pg_regress (exit %s)\n\n' "$regress_status"
  if [[ -s "$regress_dir/runner.log" ]]; then
    grep '^\[logical_backup\]' "$regress_dir/runner.log" || true
  fi
  if [[ ! -s "$regress_dir/runner.log" ]] ||
      ! grep -E '^(\[pg_regress\] suite=|  [[:alnum:]_]+ \([0-9]+\): |  FATAL: )' "$regress_dir/runner.log"; then
    echo "No pg_regress summary was produced. See the step log."
  fi
} >> "$GITHUB_STEP_SUMMARY"

if (( pgtest_status != 0 )); then
  exit "$pgtest_status"
fi
exit "$regress_status"
