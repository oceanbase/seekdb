#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
export CARGO_PROFILE_DEV_OPT_LEVEL="${CARGO_PROFILE_DEV_OPT_LEVEL:-1}"
target=wasm32-unknown-emscripten
cargo build --locked -p browser --target "$target"
dist="$CARGO_TARGET_DIR/browser-site"
mkdir -p "$dist"
cp rust/browser/web/* "$CARGO_TARGET_DIR/$target/debug/browser."{js,wasm} "$dist/"
gzip -6 -c "$dist/browser.wasm" > "$dist/browser.wasm.gz"
echo "Static files in $dist"
