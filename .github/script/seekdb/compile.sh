#!/usr/bin/env bash
set -euo pipefail
workspace="${GITHUB_WORKSPACE:?}"
task_dir="${SEEKDB_TASK_DIR:?}"
cd "$workspace"
mkdir -p "$task_dir"
args=(--jobs="${BUILD_JOBS:-24}" --config=dev --lockfile_mode=error)
case "${PACKAGE_TYPE:-release}" in
  release) ;;
  sanity) args+=(--sanity) ;;
  *) echo "Unsupported package type: $PACKAGE_TYPE" >&2; exit 2 ;;
esac
if [[ -n "${BAZEL_DISK_CACHE:-}" ]]; then
  args+=(--disk_cache="$BAZEL_DISK_CACHE"
    --experimental_disk_cache_gc_max_size=500G --experimental_disk_cache_gc_idle_delay=0)
fi
if [[ -n "${FORWARDING_HOST:-}" ]]; then
  echo "$FORWARDING_HOST mirrors.oceanbase.com" >> /etc/hosts
fi
started=$SECONDS
# Trust the CI proxy's CA alongside the bundled public CAs.
bazel_java_home=$(python3 ./build.py info --batch --lockfile_mode=error java-home)
bazel_trust_store="$task_dir/bazel-cacerts"
install -m 644 "$bazel_java_home/lib/security/cacerts" "$bazel_trust_store"
"$bazel_java_home/bin/keytool" -importcert -noprompt -alias ci-root \
  -file /usr/local/share/ca-certificates/rootCA.crt \
  -keystore "$bazel_trust_store" -storepass changeit
args+=(--host_jvm_args="-Djavax.net.ssl.trustStore=$bazel_trust_store")
flock --close "$CARGO_HOME/.rustup-install.lock" \
  python3 ./build.py init 2>&1 | tee "$task_dir/compile_init.output"
# Cargo skips its cache locks on NFS. Fetch under a CI lock, then build offline.
host_target=$(rustc -vV | awk '$1 == "host:" {print $2}')
flock --close "$CARGO_HOME/.seekdb-vendor.lock" \
  cargo fetch --locked --target "$host_target" 2>&1 | tee "$task_dir/compile_fetch.output"
python3 ./build.py build seekdb --offline --output_groups=+cargo_messages "${args[@]}" \
  2>&1 | tee "$task_dir/compile.output"
PYTHONPATH="$workspace/package" python3 - <<'PYCODE'
from pathlib import Path

from native_binary import build_artifacts

binary, _ = build_artifacts(Path("build/bin/rust/service/server/seekdb.cargo.jsonl"))
print(f"Verified Cargo dependencies for {binary}")
PYCODE
echo "[compile.sh] total elapsed=$((SECONDS - started))s"
