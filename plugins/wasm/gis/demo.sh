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

dir=$(mktemp -d "${TMPDIR:-/tmp}/seekdb-gis.XXXXXXXX")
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

echo '[1/4] Building SeekDB with wasm-gis'
if ! rustup target list --installed | grep -qx wasm32-wasip2; then
    rustup target add wasm32-wasip2
fi
target_dir=${CARGO_TARGET_DIR:-target}
if ! cargo build --locked -p server --features wasm-gis --target-dir "$target_dir" --quiet >"$dir/build.log" 2>&1; then
    tail -n 40 "$dir/build.log" >&2
    exit 1
fi

unset SEEKDB_ROOT_PASSWORD PGHOSTADDR PGSERVICE
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
echo "[2/4] Starting a temporary instance on port $port"
"$target_dir/debug/seekdb" --base-dir "$dir" --port "$port" >"$dir/server.log" 2>&1 &
pid=$!
started=$SECONDS
until grep -q "listening on .*:$port$" "$dir/server.log"; do
    if ! kill -0 "$pid" 2>/dev/null || (( SECONDS - started >= 180 )); then
        echo 'Server failed to become ready.' >&2
        exit 1
    fi
    sleep 1
done

client=(psql -X -h 127.0.0.1 -p "$port" -U root -d test -P pager=off)
echo '[3/4] Installing geo.geometry and GIS functions'
"${client[@]}" -v ON_ERROR_STOP=1 -f plugins/wasm/gis/install.sql
echo '[4/4] Testing an outside point, a boundary point, a 3D point and NULL'
"${client[@]}" -v ON_ERROR_STOP=1 <<'SQL'
CREATE TABLE buildings (id int PRIMARY KEY, geom geo.geometry);
INSERT INTO buildings VALUES
    (1, geo.st_point(3, 4)),
    (2, geo.st_makepoint(10, 20)),
    (3, geo.st_makepoint(12, 13, 5)),
    (4, NULL);
SELECT id, (geom).srid, length((geom).wkb) AS wkb_bytes,
       geo.st_intersects(geom, geo.st_makeenvelope(10,10,20,20)) AS hit
FROM buildings ORDER BY id;
SQL

ids=$("${client[@]}" -v ON_ERROR_STOP=1 -Atc \
    'SELECT id FROM buildings WHERE geo.st_intersects(geom, geo.st_makeenvelope(10,10,20,20)) ORDER BY id')
if [[ $ids != $'2\n3' ]]; then
    echo "Expected IDs 2 and 3, got: $ids" >&2
    exit 1
fi
echo 'PASS: matched IDs 2 and 3'
if [[ ${1:-} == --interactive ]]; then
    echo 'Try SELECT * FROM buildings;  Use \q to quit and discard the demo data.'
    "${client[@]}"
fi
