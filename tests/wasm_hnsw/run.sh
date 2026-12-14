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
if [[ ${1:-} == parallel ]]; then
  cp "$out/target/wasm32-wasip2/release/hnsw_guest.wasm" "$out/resident.wasm"
  CARGO_TARGET_WASM32_WASIP2_RUSTFLAGS=-Ctarget-feature=+simd128 \
    cargo --config bazel/rust_cargo_config.toml build "${cargo_args[@]}" --features shared \
      --target wasm32-wasip2 --manifest-path tests/wasm_hnsw/guest/Cargo.toml
  cp "$out/target/wasm32-wasip2/release/hnsw_guest.wasm" "$out/shared.wasm"
  cargo --config bazel/rust_cargo_config.toml rustc --bin parallel "${cargo_args[@]}" -j 8 \
    --manifest-path tests/wasm_hnsw/Cargo.toml -- -C target-cpu=native -C opt-level=3
  summary="$PWD/tests/wasm_hnsw/summarize.py"
  cd "$out/${SIZE:-100000}"
  if [[ ! -s hnsw_data.bin || ! -s query.bin || ! -s native.txt ]]; then
    echo "Run SIZES=${SIZE:-100000} tests/wasm_hnsw/run.sh first" >&2
    exit 1
  fi
  read -ra counts <<< "${WORKERS:-1 2 4 8}"
  for workers in "${counts[@]}"; do
    [[ $workers =~ ^[1-9][0-9]?$ && $workers -le 64 ]] || exit 1
  done
  measurements=$(mktemp concurrency.XXXXXX)
  # Read the exact snapshot and Top-K reference produced by the single-thread benchmark.
  modes=(vsag native resident shared)
  echo 'round,mode,workers,rss_mib,qps,p50_us,p99_us,callbacks' > "$measurements"
  for ((round=1;round<=${ROUNDS:-3};round++)); do
    for workers in "${counts[@]}"; do
      for offset in 0 1 2 3; do
        mode=${modes[(offset+round-1)%4]}
        cmd=("$out/target/release/parallel" "$mode")
        if [[ $mode == vsag ]]; then cmd=("$out/vsag" --parallel); fi
        timeout 180 taskset -c "${CPUS:-0-7}" "${cmd[@]}" "$workers" \
          | grep "^$mode," | sed "s/^/$round,/" | tee -a "$measurements"
      done
    done
  done
  python3 "$summary" "$measurements" "${ROUNDS:-3}" "${counts[@]}" | tee summary.csv
  mv "$measurements" concurrency.csv
  exit 0
fi
cargo --config bazel/rust_cargo_config.toml rustc --bin bench "${cargo_args[@]}" -j 8 \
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
