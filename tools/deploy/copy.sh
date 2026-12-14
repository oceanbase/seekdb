#!/usr/bin/env bash
set -euo pipefail
source_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
artifacts="${1:-$source_dir/target/release}"
if (( $# > 1 )); then
  echo "Usage: $0 [Cargo artifact directory]" >&2
  exit 64
fi
mkdir -p "bin${VER:-}" lib tools etc debug
install -m 0755 "$artifacts/seekdb" "bin${VER:-}/seekdb"
install -m 0644 "$source_dir/tools/default_srs_data_mysql.sql" etc/
obshell="$source_dir/deps/prebuilt/native/bin/obshell"
if [[ -f "$obshell" && "$(uname -s)" == "Linux" ]]; then
  install -m 0755 "$obshell" "bin${VER:-}/obshell"
fi
