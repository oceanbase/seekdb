#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
export TMPDIR=/data/wangzelin.wzl/tmp
out=${OUT:-"$TMPDIR/hnsw-wasm-exp"}
cpu=${CPU:-3}
mkdir -p "$out"
out=$(realpath "$out")
sdk="$PWD/bazel-$(basename "$PWD")/external/+third_party_headers_repository+third_party_native"
gcc="$PWD/bazel-$(basename "$PWD")/external/+linux_cc_toolchain_repository+linux_cc_toolchain/gcc/lib64"
g++ -std=c++17 -O3 -I"$sdk/include" tests/wasm_hnsw/vsag.cpp -L"$sdk/lib" \
  -Wl,--start-group -lvsag_static -lsimd -lcpuinfo -ldiskann -lopenblas \
  -lantlr4-runtime -lantlr4-autogen -lfmt -lroaring -lgfortran_static \
  -L"$gcc" -Wl,-rpath,"$gcc" -Wl,--end-group -lquadmath -lgomp -laio -lpthread -ldl -o "$out/vsag"
cargo_args=(--locked --offline --release --target-dir "$out/target")
CARGO_TARGET_WASM32_WASIP2_RUSTFLAGS=-Ctarget-feature=+simd128 \
  cargo --config bazel/rust_cargo_config.toml build "${cargo_args[@]}" \
    --target wasm32-wasip2 --manifest-path tests/wasm_hnsw/guest/Cargo.toml
cargo --config bazel/rust_cargo_config.toml rustc "${cargo_args[@]}" -j 8 \
  --manifest-path tests/wasm_hnsw/Cargo.toml -- -C target-cpu=native -C opt-level=3
for n in ${SIZES:-10000 25000 50000 100000}; do
  mkdir -p "$out/$n"
  (
    cd "$out/$n"
    taskset -c "$cpu" "$out/vsag" "$n" | tee build.txt
    taskset -c "$cpu" "$out/target/release/bench" \
      "$out/target/wasm32-wasip2/release/hnsw_guest.wasm" | tee result.txt
  )
done
