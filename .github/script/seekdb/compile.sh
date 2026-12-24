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
# The architecture check reads the full workspace graph, including other targets.
# Fetch it under the CI lock because Cargo skips its cache locks on NFS.
flock --close "$CARGO_HOME/.seekdb-vendor.lock" \
  cargo fetch --locked 2>&1 | tee "$task_dir/compile_fetch.output"
flock --close "$CARGO_HOME/.seekdb-vendor.lock" \
  cargo fetch --locked --manifest-path extensions/Cargo.toml --target wasm32-wasip2
python3 ./build.py build --offline --release --jobs="${BUILD_JOBS:-24}" \
  --message-format=json-render-diagnostics >"$task_dir/seekdb.cargo.jsonl" \
  2> >(tee "$task_dir/compile.output" >&2)
python3 extensions/build_plpgsql.py --offline --with-math "$task_dir/plugins"
PYTHONPATH="$workspace/package" python3 - "$task_dir/seekdb.cargo.jsonl" "$task_dir/plugins" <<'PYCODE'
from pathlib import Path
import sys

from native_binary import build_artifacts
from binary_distribution import LANGUAGE_FILES

binary, *_ = build_artifacts(Path(sys.argv[1]))
for name in LANGUAGE_FILES:
    if (binary.parent / "plugins/plpgsql" / name).read_bytes() != (Path(sys.argv[2]) / "plpgsql" / name).read_bytes():
        raise SystemExit(f"independent plugin differs from standard package: {name}")
print(f"Verified Cargo dependencies and independent plugin for {binary}")
PYCODE
echo "[compile.sh] total elapsed=$((SECONDS - started))s"
