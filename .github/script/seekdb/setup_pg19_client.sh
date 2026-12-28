#!/usr/bin/env bash
set -euo pipefail

manifest=tests/pg_regress/UPSTREAM_VERSION
commit=$(sed -n 's/^upstream_commit=//p' "$manifest")
version=$(sed -n 's/^pg_version=//p' "$manifest")
[[ "$commit" =~ ^[0-9a-f]{40}$ && "$version" == 19.* ]]
builder=tests/pg_regress/build_pg19_client.sh
build_id=$({ sha256sum "$builder"; getconf GNU_LIBC_VERSION; } | sha256sum | cut -d ' ' -f 1)
archive="pg19-client-$(uname -m)-$commit-$build_id.tar.gz"
cache="$DEP_CACHE_DIR/$archive"
dir=$(mktemp -d "${RUNNER_TEMP:?}/pg19-client.XXXXXX")
client="${1:?missing PG19 client directory}"
mkdir -p "$client"

# The Ubuntu amd64 job runs without root. Unpack the missing build tools
# in the job's temporary directory using checksums from the Jammy main index.
unpack_deb() {
  local package=$1 sha256=$2 mirror
  for mirror in https://mirrors.aliyun.com/ubuntu https://archive.ubuntu.com/ubuntu; do
    if curl -fsSL --connect-timeout 10 --max-time 60 "$mirror/pool/main/$package" -o "$dir/tool.deb" &&
        echo "$sha256  $dir/tool.deb" | sha256sum -c -; then
      dpkg-deb -x "$dir/tool.deb" "$dir/tools"
      return
    fi
  done
  echo "Failed to download or verify $package" >&2
  return 1
}

prepare_generators() {
  unpack_deb b/bison/bison_3.8.2+dfsg-1build1_amd64.deb fdc67291b88b5e28d43687c391a04f088c753de673e791db6ee64e32a3abcb38
  unpack_deb f/flex/flex_2.6.4-8build2_amd64.deb 980674f410fa6cb5e41d1bdf434a9391dcec0ac8fae5194cd90f9598ae074d8d
  unpack_deb m/m4/m4_1.4.18-5ubuntu2_amd64.deb 572a544d2c18bf49d25c465720c570cd8e6e38731386ac9c0a7f29bed2486f3e
  unpack_deb libs/libsigsegv/libsigsegv2_2.13-1ubuntu3_amd64.deb 894fcb0804df54dca59edbd0860d6f3eeac25d1555aebd3fa99d80665969f891
  export PATH="$dir/tools/usr/bin:$PATH"
  export BISON_PKGDATADIR="$dir/tools/usr/share/bison"
  export M4="$dir/tools/usr/bin/m4"
  export LD_LIBRARY_PATH="$dir/tools/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
}

valid() {
  test -f "$1/lib/libpq.so.5" &&
    grep -Fxq "upstream_commit=$commit" "$1/UPSTREAM_VERSION" &&
    grep -Fxq "pg_version=$version" "$1/UPSTREAM_VERSION" &&
    "$1/bin/pg_regress" --version | grep -Fx "pg_regress (PostgreSQL) $version" &&
    "$1/bin/psql" --version | grep -Fx "psql (PostgreSQL) $version" &&
    "$1/bin/pg_dump" --version | grep -Fx "pg_dump (PostgreSQL) $version" &&
    "$1/bin/pg_restore" --version | grep -Fx "pg_restore (PostgreSQL) $version"
}

# Share only the archive, like the Go toolchain. Run from the job's local copy.
(
  flock 9
  if [[ -f "$cache" && -f "$cache.sha256" ]] &&
      cp "$cache" "$dir/$archive" &&
      sha256sum < "$dir/$archive" | cmp -s - "$cache.sha256" &&
      tar -xzf "$dir/$archive" -C "$client" --strip-components=1 --no-same-owner &&
      valid "$client"; then
    echo "Using cached $archive"
    exit 0
  fi
  echo "Building $archive"
  if ! command -v bison || ! command -v flex || ! command -v m4; then
    prepare_generators
  fi
  source_dir="$dir/postgres"
  git init -q "$source_dir"
  # Retry transient GitHub gateway failures before falling back to the upstream server.
  for attempt in 1 2 3; do
    if timeout 120 git -C "$source_dir" fetch --no-tags --depth=1 https://github.com/postgres/postgres.git "$commit"; then
      break
    fi
    if [[ "$attempt" == 3 ]]; then
      timeout 120 git -C "$source_dir" fetch --no-tags --depth=1 https://git.postgresql.org/git/postgresql.git "$commit"
      break
    fi
    sleep "$((attempt * 5))"
  done
  "$builder" --pg-repo "$source_dir" --ref "$commit" --output-dir "$client" \
    --archive "$dir/$archive" -j "${BUILD_JOBS:-24}"
  valid "$client"
  cp "$dir/$archive" "$cache"
  sha256sum < "$dir/$archive" > "$cache.sha256"
) 9>"$cache.lock"
