#!/usr/bin/env bash
# Copyright (c) 2026 OceanBase.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
PG_REPO="${PG_REPO:-}"
PG_REF=""
OUTPUT_DIR="${REPO_ROOT}/build/pg19-client"
OUTPUT_ARCHIVE=""
JOBS="$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)"

usage() {
    cat <<EOF
Usage: $(basename "$0") --pg-repo <path> [--ref <git-ref>] [--output-dir <dir>] [--archive <tar.gz>] [-j <jobs>]
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --pg-repo)
            PG_REPO="$2"
            shift 2
            ;;
        --ref)
            PG_REF="$2"
            shift 2
            ;;
        --output-dir)
            OUTPUT_DIR="$2"
            shift 2
            ;;
        --archive)
            OUTPUT_ARCHIVE="$2"
            shift 2
            ;;
        -j|--jobs)
            JOBS="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

if [[ -z "$PG_REPO" ]]; then
    echo "Missing --pg-repo <path> (or PG_REPO environment variable)." >&2
    usage >&2
    exit 2
fi

if [[ -n "$PG_REF" ]]; then
    COMMIT_SHA="$(git -C "$PG_REPO" rev-parse --verify "${PG_REF}^{commit}")"
    RESOLVED_REF="$PG_REF"
elif COMMIT_SHA="$(git -C "$PG_REPO" rev-parse --verify --quiet "REL_19_STABLE^{commit}")"; then
    RESOLVED_REF="REL_19_STABLE"
elif COMMIT_SHA="$(git -C "$PG_REPO" rev-parse --verify --quiet "origin/REL_19_STABLE^{commit}")"; then
    RESOLVED_REF="origin/REL_19_STABLE"
else
    echo "Could not resolve REL_19_STABLE or origin/REL_19_STABLE in $PG_REPO" >&2
    exit 2
fi

COMMIT_DATE="$(git -C "$PG_REPO" show -s --format=%cI "$COMMIT_SHA")"
ARCH="$(uname -m)"
OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
BUNDLE_NAME="pg19-client-${OS}-${ARCH}"

WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pg19_client_build.XXXXXX")"
trap 'rm -rf "$WORK_DIR"' EXIT

SRC_DIR="${WORK_DIR}/src"
BUILD_DIR="${WORK_DIR}/build"
STAGE_DIR="${WORK_DIR}/${BUNDLE_NAME}"
mkdir -p "$SRC_DIR" "$BUILD_DIR" "${STAGE_DIR}/bin" "${STAGE_DIR}/lib"

git -C "$PG_REPO" archive "$COMMIT_SHA" | tar -x -C "$SRC_DIR"

PG_VERSION="$(sed -n 's/^AC_INIT(\[PostgreSQL\], \[\([^]]*\)\].*/\1/p' "${SRC_DIR}/configure.ac" | head -n 1)"

CONFIGURE_LDFLAGS=""
if [[ "$OS" == "linux" ]]; then
    CONFIGURE_LDFLAGS='-Wl,-rpath,\$$ORIGIN/../lib -Wl,--disable-new-dtags'
elif [[ "$OS" == "darwin" ]]; then
    CONFIGURE_LDFLAGS='-Wl,-rpath,@loader_path/../lib'
fi

pushd "$BUILD_DIR" >/dev/null
LDFLAGS="$CONFIGURE_LDFLAGS" \
    "${SRC_DIR}/configure" \
    --prefix="/opt/${BUNDLE_NAME}" \
    --without-readline \
    --without-zlib \
    --without-icu \
    --without-ldap \
    --without-perl \
    --without-python \
    --without-tcl

make -j"$JOBS" -C src/backend generated-headers
make -j"$JOBS" -C src/port all
make -j"$JOBS" -C src/common all
make -j"$JOBS" -C src/interfaces/libpq all
make -j"$JOBS" -C src/bin/psql all
make -j"$JOBS" -C src/test/regress pg_regress
make -j"$JOBS" -C src/test/isolation pg_isolation_regress isolationtester
popd >/dev/null

if [[ "$OS" == "darwin" ]]; then
    cp -P "${BUILD_DIR}/src/interfaces/libpq"/libpq*.dylib "${STAGE_DIR}/lib/"
else
    cp -P "${BUILD_DIR}/src/interfaces/libpq"/libpq.so* "${STAGE_DIR}/lib/"
fi

cp "${BUILD_DIR}/src/bin/psql/psql" "${STAGE_DIR}/bin/"
cp "${BUILD_DIR}/src/test/regress/pg_regress" "${STAGE_DIR}/bin/"
cp "${BUILD_DIR}/src/test/isolation/pg_isolation_regress" "${STAGE_DIR}/bin/"
cp "${BUILD_DIR}/src/test/isolation/isolationtester" "${STAGE_DIR}/bin/"

if [[ "$OS" == "linux" ]]; then
    strip --strip-unneeded "${STAGE_DIR}/lib"/libpq.so.5.* 2>/dev/null || true
    strip "${STAGE_DIR}/bin/psql" \
          "${STAGE_DIR}/bin/pg_regress" \
          "${STAGE_DIR}/bin/pg_isolation_regress" \
          "${STAGE_DIR}/bin/isolationtester" 2>/dev/null || true
fi

chmod 755 "${STAGE_DIR}/bin/psql" \
          "${STAGE_DIR}/bin/pg_regress" \
          "${STAGE_DIR}/bin/pg_isolation_regress" \
          "${STAGE_DIR}/bin/isolationtester"

cat > "${STAGE_DIR}/UPSTREAM_VERSION" <<EOF
upstream_repo=https://git.postgresql.org/git/postgresql.git
upstream_ref=${RESOLVED_REF}
upstream_commit=${COMMIT_SHA}
upstream_commit_date=${COMMIT_DATE}
pg_version=${PG_VERSION}
bundle=${BUNDLE_NAME}
EOF

rm -rf "${OUTPUT_DIR}/bin" "${OUTPUT_DIR}/lib"
mkdir -p "${OUTPUT_DIR}"
cp -a "${STAGE_DIR}/bin" "${STAGE_DIR}/lib" "${STAGE_DIR}/UPSTREAM_VERSION" "${OUTPUT_DIR}/"

if [[ -n "$OUTPUT_ARCHIVE" ]]; then
    mkdir -p "$(dirname "$OUTPUT_ARCHIVE")"
    tar -C "$WORK_DIR" -czf "$OUTPUT_ARCHIVE" "$BUNDLE_NAME"
    ls -lh "$OUTPUT_ARCHIVE"
fi

echo "Installed PG ${PG_VERSION} client tools to ${OUTPUT_DIR}/bin"
ls -lh "${OUTPUT_DIR}/bin"
