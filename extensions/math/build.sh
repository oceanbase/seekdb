#!/usr/bin/env bash
set -euo pipefail

if (( $# != 1 )); then
    echo "usage: bash extensions/math/build.sh /absolute/plugin/directory" >&2
    exit 2
fi
case "$1" in
    /*) plugin_directory="$1" ;;
    *) echo "plugin directory must be absolute" >&2; exit 2 ;;
esac

cd "$(dirname "$0")"
target_directory="$(pwd)/../../target/math"
cargo rustc --locked --release --target wasm32-unknown-unknown --target-dir "$target_directory" -j"${JOBS:-32}" -- \
    -C link-arg=--import-memory \
    -C link-arg=-z -C link-arg=stack-size=16384 \
    -C link-arg=--initial-memory=131072 \
    -C link-arg=--max-memory=16777216
install -d "$plugin_directory/math"
install -m 644 math.control math--1.0.sql "$target_directory/wasm32-unknown-unknown/release/math.wasm" "$plugin_directory/math/"
