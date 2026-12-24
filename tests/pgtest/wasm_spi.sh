#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
export SEEKDB_PLUGIN_DIR="$PWD/target/test-plugins"
python3 extensions/build_plpgsql.py "$SEEKDB_PLUGIN_DIR"
export RUST_MIN_STACK=${RUST_MIN_STACK:-33554432}
cargo test --locked --package sql --lib -- session::tests::plpgsql:: session::tests::language:: session::tests::wasm_spi::
