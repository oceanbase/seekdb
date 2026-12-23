#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/../../.."
if [[ $# -gt 1 || ( $# -eq 1 && $1 != --interactive ) ]]; then
    echo "Usage: $0 [--interactive]" >&2
    exit 2
fi
for tool in cargo rustup python3 psql; do
    command -v "$tool" >/dev/null || { echo "Missing dependency: $tool" >&2; exit 1; }
done

dir=$(mktemp -d "${TMPDIR:-/tmp}/seekdb-math.XXXXXXXX")
pid=
cleanup_demo() {
    local rc=$?
    if [[ -n $pid ]]; then
        kill -TERM "$pid" 2>/dev/null || true
        wait "$pid" || rc=1
    fi
    if [[ $rc == 0 ]]; then
        rm -rf -- "$dir"
    else
        echo "Demo failed. Logs and data retained in $dir" >&2
        if [[ -f $dir/server.log ]]; then tail -n 15 "$dir/server.log" >&2; fi
    fi
    exit "$rc"
}
trap cleanup_demo EXIT
trap 'exit 130' INT TERM

echo 'Building the server and standalone math component'
if ! rustup target list --installed | grep -qx wasm32-wasip2; then
    rustup target add wasm32-wasip2
fi
target_dir=${CARGO_TARGET_DIR:-target}
if ! (cargo build --locked -p server --features wasm --target-dir "$target_dir" &&
      cargo build --locked --release --manifest-path plugins/wasm/Cargo.toml \
        --target wasm32-wasip2 --target-dir plugins/wasm/target) >"$dir/build.log" 2>&1; then
    tail -n 50 "$dir/build.log" >&2
    exit 1
fi

unset PGHOSTADDR PGSERVICE
SEEKDB_ROOT_PASSWORD=$(python3 -c 'import secrets; print(secrets.token_hex(24))')
export SEEKDB_ROOT_PASSWORD PGPASSWORD="$SEEKDB_ROOT_PASSWORD"
export SEEKDB_PLUGIN_DIR="$dir/plugins"
package=$SEEKDB_PLUGIN_DIR/math
mkdir -p "$package"
cp plugins/wasm/math/math{.control,--1.0.sql} "$package/"
cp plugins/wasm/target/wasm32-wasip2/release/math_component.wasm "$package/math.wasm"
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
client=(psql -X -h 127.0.0.1 -p "$port" -U root -d test -P pager=off)
start_demo() {
    echo "Starting a temporary server on port $port"
    "$target_dir/debug/seekdb" --base-dir "$dir/data" --port "$port" >"$dir/server.log" 2>&1 &
    pid=$!
    local started=$SECONDS
    until grep -q "listening on .*:$port$" "$dir/server.log"; do
        if ! kill -0 "$pid" 2>/dev/null || (( SECONDS - started >= 180 )); then
            echo 'Server failed to become ready.' >&2
            exit 1
        fi
        sleep 1
    done
}
run_sql() {
    "${client[@]}" -v ON_ERROR_STOP=1 -qAtc "$1"
}
expect_sql() {
    local actual
    actual=$(run_sql "$1")
    if [[ "$actual" != "$2" ]]; then
        echo "Unexpected result for $1. Got [$actual], expected [$2]" >&2
        exit 1
    fi
    echo "PASS  $1  =>  $actual"
}
expect_error() {
    if run_sql "$1" 2>"$dir/error.log" || ! grep -q "$2" "$dir/error.log"; then
        echo "Expected $2 for $1" >&2
        cat "$dir/error.log" >&2
        exit 1
    fi
    echo "PASS  rejected $1"
}

mkdir -p "$dir/data"
start_demo
expect_sql "SELECT name, default_version FROM pg_available_extensions()" 'math|1.0'
run_sql 'CREATE ROLE math_reader'
if "${client[@]}" -v ON_ERROR_STOP=1 -q -c 'SET ROLE math_reader' -c 'CREATE EXTENSION math' 2>"$dir/role.log" || ! grep -q 'require superuser' "$dir/role.log"; then
    cat "$dir/role.log"
    exit 1
fi
echo "PASS  denied non-admin installation"
expect_error "CREATE FUNCTION bad(float8) RETURNS float8 AS '\$libdir/math','add' LANGUAGE WASM STRICT" 'signature mismatch'
run_sql "CREATE FUNCTION diff(float8,float8) RETURNS float8 AS '\$libdir/math','sub' LANGUAGE WASM STRICT"
expect_sql 'SELECT diff(2,7)' '-5'
run_sql 'DROP FUNCTION diff(float8,float8)'
# Discover another package after startup. Pure SQL needs no component.
mkdir "$SEEKDB_PLUGIN_DIR/utils"
echo "default_version = '1.0'" >"$SEEKDB_PLUGIN_DIR/utils/utils.control"
echo 'CREATE FUNCTION answer() RETURNS int PARALLEL RESTRICTED LANGUAGE SQL AS $$SELECT 42$$;' >"$SEEKDB_PLUGIN_DIR/utils/utils--1.0.sql"
run_sql 'CREATE EXTENSION utils'
expect_sql 'SELECT answer()' '42'
expect_sql "SELECT proparallel FROM pg_proc WHERE proname='answer'" 'r'
run_sql 'DROP EXTENSION utils'
expect_error 'SELECT answer()' 'does not exist'
run_sql 'CREATE EXTENSION math'
run_sql 'CREATE EXTENSION IF NOT EXISTS math'
expect_sql "SELECT probin,prosrc FROM pg_proc WHERE proname='wasm_add'" '$libdir/math|add'
expect_sql "SELECT extversion FROM pg_extension WHERE extname='math'" '1.0'
expect_sql 'SELECT wasm_add(10,20), wasm_sub(10,20), wasm_in_range(15,10,20), wasm_add(NULL,1) IS NULL' '30|-10|t|t'
expect_sql "SELECT p.proname FROM pg_extension e
JOIN pg_depend d ON d.refclassid = 3079 AND d.refobjid = e.oid
JOIN pg_proc p ON d.classid = 1255 AND d.objid = p.oid
WHERE d.deptype = 'e' AND e.extname = 'math' ORDER BY p.proname" $'wasm_add\nwasm_in_range\nwasm_sub'
run_sql 'CREATE TABLE orders (id int, price float8, freight float8)'
run_sql 'INSERT INTO orders VALUES (1,100,10),(2,200,20),(3,300,30),(4,NULL,40)'
expect_sql 'SELECT id,wasm_add(price,freight) FROM orders WHERE wasm_in_range(price,100,200) ORDER BY id' $'1|110\n2|220'
kill -TERM "$pid"
wait "$pid"
pid=
start_demo
expect_sql 'SELECT wasm_add(1,2)' '3'
expect_error 'DROP FUNCTION wasm_add(float8,float8)' 'depend'
run_sql 'CREATE VIEW totals AS SELECT wasm_add(price,freight) AS total FROM orders'
expect_error 'DROP EXTENSION math' 'depend'
run_sql 'DROP VIEW totals'
"${client[@]}" -v ON_ERROR_STOP=1 -q -c BEGIN -c 'DROP EXTENSION math' -c ROLLBACK
expect_sql 'SELECT wasm_sub(2,7)' '-5'
printf 'changed' >>"$package/math.wasm"
expect_error 'SELECT wasm_add(1,2)' 'component changed'
cp plugins/wasm/target/wasm32-wasip2/release/math_component.wasm "$package/math.wasm"
run_sql 'CREATE VIEW sums AS SELECT wasm_add(price,freight) AS total FROM orders'
run_sql 'DROP EXTENSION math CASCADE'
expect_error 'SELECT * FROM sums' 'does not exist'
expect_sql "SELECT count(*) FROM pg_extension WHERE extname='math'" '0'
expect_error 'SELECT wasm_add(1,2)' 'does not exist'
sed -i "s/'in-range'/'missing'/" "$package/math--1.0.sql"
expect_error 'CREATE EXTENSION math' 'missing component export'
expect_sql "SELECT count(*) FROM pg_proc WHERE proname='wasm_add'" '0'
cp plugins/wasm/math/math--1.0.sql "$package/"
run_sql 'CREATE EXTENSION math'
expect_sql 'SELECT wasm_add(1,2)' '3'
echo 'PASS  reinstalled math'
if [[ ${1:-} == --interactive ]]; then
    echo 'Try SELECT wasm_sub(10,20);  Use \q to quit.'
    "${client[@]}"
fi
