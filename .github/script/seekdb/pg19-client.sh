#!/usr/bin/env bash
# Assemble the EL7-compatible client runtime on the hosted Linux x86_64 runner.
set -euo pipefail

manifest="$(dirname "$0")/pg19-client.sha256"
cache="$1"
archive="$2"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$cache" "$work/prefix" "$work/client/"{bin,lib,licenses}

valid() {
  [[ -f "$1" ]] && echo "$digest  $1" | sha256sum --check --status
}

while read -r digest package; do
  file="$cache/$package"
  if ! valid "$file"; then
    echo "Downloading $package"
    curl --fail --silent --show-error --location --retry 3 --connect-timeout 10 --max-time 120 \
      "https://conda.anaconda.org/conda-forge/linux-64/$package" -o "$work/download"
    valid "$work/download" || { echo "SHA256 mismatch for $package" >&2; exit 1; }
    mv "$work/download" "$file"
  fi
  unzip -p "$file" 'pkg-*.tar.zst' | zstd -dc | tar -xf - -C "$work/prefix"
  mkdir "$work/client/licenses/$package"
  unzip -p "$file" 'info-*.tar.zst' | zstd -dc |
    tar -xf - -C "$work/client/licenses/$package" --strip-components=2 --wildcards 'info/licenses/*'
done < "$manifest"

# Keep the server and development files out of the test job. run.py adds
# the sibling lib directory to the client processes' library search path.
cp "$work/prefix/"{bin/psql,lib/pgxs/src/test/regress/pg_regress} "$work/client/bin/"
cp -L "$work/prefix/lib/"{libpq.so.5,libreadline.so.8,libtinfo.so.6,libssl.so.3,libcrypto.so.3} \
  "$work/prefix/lib/"{libgssapi_krb5.so.2,libkrb5.so.3,libk5crypto.so.3,libkrb5support.so.0,libcom_err.so.3} \
  "$work/prefix/lib/"{libkeyutils.so.1,libldap.so.2,liblber.so.2,libsasl2.so.3} "$work/client/lib/"
tar -czf "$archive" -C "$work/client" bin lib licenses
