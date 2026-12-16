#!/usr/bin/env bash
# Assemble the EL7-compatible client runtime on the hosted Linux x86_64 runner.
set -euo pipefail

archive="$1"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/prefix" "$work/client/"{bin,lib,licenses}

while read -r digest package; do
  file="$work/$package"
  echo "Downloading $package"
  curl --fail --silent --show-error --location --retry 3 --connect-timeout 10 --max-time 120 \
    "https://conda.anaconda.org/conda-forge/linux-64/$package" -o "$file"
  echo "$digest  $file" | sha256sum --check
  unzip -p "$file" 'pkg-*.tar.zst' | zstd -dc | tar -xf - -C "$work/prefix"
  mkdir "$work/client/licenses/$package"
  unzip -p "$file" 'info-*.tar.zst' | zstd -dc |
    tar -xf - -C "$work/client/licenses/$package" --strip-components=2 --wildcards 'info/licenses/*'
done <<'PACKAGES'
563636db9cec694743609e102157590e77b652b0b8993d864cde06586c39c995  postgresql-19.0-hd68c0a2_5.conda
4beba0f22f1546699f43e1ce3829c0760a308950ce66e7166393fbae826b344b  postgresql-client-19.0-h14bf09d_5.conda
cb8620055e343bae285b9ba520a013654804f2a8857031039c9b6a5f91ef2576  libpq-19.0-hf93e2bc_5.conda
ccbf9d768e84148486f7145aafb4c2ded28c8ce507530b48df17a52a9167a9fb  readline-8.3-h45f7bd0_2.conda
371de7877c5bd7298e7aa4c541b8d401166e142de7c21baef8b631e1c53647b5  krb5-1.22.3-hcdfc7bb_1.conda
dd053c96dcb0dcfd59422aefea9d2fe937a190167f34fba7893ec1e10a7e8963  keyutils-1.6.3-h7cc23a3_1.conda
5d46557214ed184381dafe835b7c94a474a1c3b307a08a250b1ea4779b44ffb3  ncurses-6.6-hdb14827_1.conda
e69ce751a67f3ee1b1629d74e4a16327f73a3882160730fc99ba0cf513d33ab4  openldap-2.7.2-hbc21106_1.conda
57e4df9df78560e0399ed0c43d13889f9f3196a7d34da00b804dd22477dbf735  openssl-3.5.10-h781a0a9_0.conda
67b2cde024e570dca31bbc9a7b3570da08e11416a7d64f04292e9fe8a38f2093  cyrus-sasl-2.1.28-h33492a9_2.conda
PACKAGES

# Keep the server and development files out of the test job. run.py adds
# the sibling lib directory to the client processes' library search path.
cp "$work/prefix/"{bin/psql,lib/pgxs/src/test/regress/pg_regress} "$work/client/bin/"
cp -L "$work/prefix/lib/"{libpq.so.5,libreadline.so.8,libtinfo.so.6,libssl.so.3,libcrypto.so.3} \
  "$work/prefix/lib/"{libgssapi_krb5.so.2,libkrb5.so.3,libk5crypto.so.3,libkrb5support.so.0,libcom_err.so.3} \
  "$work/prefix/lib/"{libkeyutils.so.1,libldap.so.2,liblber.so.2,libsasl2.so.3} "$work/client/lib/"
tar -czf "$archive" -C "$work/client" bin lib licenses
