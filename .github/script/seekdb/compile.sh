#!/usr/bin/env bash
set -euo pipefail
workspace="${GITHUB_WORKSPACE:?}"
task_dir="${SEEKDB_TASK_DIR:?}"
cd "$workspace"
mkdir -p "$task_dir"
if [[ -n "${FORWARDING_HOST:-}" ]]; then
  echo "$FORWARDING_HOST mirrors.oceanbase.com" >> /etc/hosts
fi
started=$SECONDS
flock --close "$CARGO_HOME/.rustup-install.lock" \
  python3 ./build.py init 2>&1 | tee "$task_dir/compile_init.output"
# Cargo skips its cache locks on NFS. Fetch under a CI lock, then build offline.
host_target=$(rustc -vV | awk '$1 == "host:" {print $2}')
flock --close "$CARGO_HOME/.seekdb-vendor.lock" \
  cargo fetch --locked --target "$host_target" 2>&1 | tee "$task_dir/compile_fetch.output"
export CARGO_PROFILE_CI_DEBUG=line-tables-only
cargo build --locked --offline --profile ci -p server --bin seekdb --jobs="${BUILD_JOBS:-24}" \
  --message-format=json-render-diagnostics >"$task_dir/seekdb.cargo.jsonl" \
  2> >(tee "$task_dir/compile.output" >&2)
PYTHONPATH="$workspace/package" python3 - "$task_dir/seekdb.cargo.jsonl" <<'PYCODE'
from pathlib import Path
import sys

from native_binary import build_artifacts

binary, _ = build_artifacts(Path(sys.argv[1]))
print(f"Verified Cargo dependencies for {binary}")
PYCODE
echo "[compile.sh] total elapsed=$((SECONDS - started))s"
