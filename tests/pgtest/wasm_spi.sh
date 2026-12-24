#!/usr/bin/env bash
# Build the actual interpreter component before running the SQL Session test.
set -euo pipefail
cd "$(dirname "$0")/../.."
guest_target=${WASM_GUEST_TARGET_DIR:-"$PWD/extensions/target"}
CARGO_PROFILE_RELEASE_OPT_LEVEL=s CARGO_PROFILE_RELEASE_STRIP=true \
    cargo build --locked --release --target wasm32-wasip2 \
    --manifest-path extensions/Cargo.toml --target-dir "$guest_target" \
    --package plpgsql-component
export PLPGSQL_WASM="$(cd "$guest_target" && pwd)/wasm32-wasip2/release/plpgsql.wasm"
export RUST_MIN_STACK=${RUST_MIN_STACK:-33554432}
cargo test --locked --package sql --lib wasm_spi -- --ignored --nocapture
