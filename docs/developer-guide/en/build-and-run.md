# Build and run seekdb

Install the host dependencies and the PostgreSQL client `psql`.

## Build

```bash
git clone --branch seekrust https://github.com/oceanbase/seekdb.git
cd seekdb
./build.py init
./build.py build --release
```

Both `./build.py build` and `./build.py build seekdb` run the
[workspace boundary checks](../../../rust/README.md#verify-the-boundary)
alongside compilation. A failed check stops any running server build and
prints its diagnostics. Run `./build.py check-arch` to check the boundaries
separately.

## Run

Start with a fresh instance directory. Data defaults to `./instance/store`.
To change it, pass `--data-directory PATH` on the first start.
Check `data_directory` in `pg_settings` for the active value and `pg_file_settings` for the file entry.

```bash
target/release/seekdb --base-dir ./instance
```

The server listens on `0.0.0.0:5432`. Without a password, only loopback
connections are allowed. Set `SEEKDB_ROOT_PASSWORD` before startup for remote access.

In another terminal, check that the query returns `1`.

```bash
psql 'postgresql://root@127.0.0.1:5432/test?sslmode=disable' -w -c 'SELECT 1;'
```

Press Ctrl+C to stop the server. Restart with the same `--base-dir`.

## TLS for PostgreSQL connections

By default, TLS is unconfigured (`SHOW ssl` returns `off`): the server replies `N` to PostgreSQL `SSLRequest` packets and accepts plaintext connections.

To enable TLS, provide both a PEM certificate chain (`ssl_cert_file`) and a matching unencrypted PEM private key (`ssl_key_file`). Relative paths are resolved against `--base-dir` (the instance root). All three TLS settings require a server restart to take effect:

| Setting | CLI flag | Default | Description |
| --- | --- | --- | --- |
| `ssl_cert_file` | `--ssl-cert-file <path>` | `""` | Path to the server PEM certificate chain (leaf certificate first, followed by any intermediate CA certificates). |
| `ssl_key_file` | `--ssl-key-file <path>` | `""` | Path to the server unencrypted PEM private key (PKCS#8, PKCS#1, or SEC1). |
| `ssl_require` | `--ssl-require [on\|off]` | `off` | Reject plaintext startup connections (`FATAL`, SQLSTATE `28000`) and require TLS. |

When `ssl_cert_file` and `ssl_key_file` are configured:

- `SHOW ssl` returns `on`.
- With `ssl_require = off` (optional TLS), clients can negotiate TLS via `SSLRequest` or PostgreSQL 17 direct TLS (`sslnegotiation=direct` with ALPN `postgresql`), while plaintext connections remain accepted.
- With `ssl_require = on` (mandatory TLS), plaintext `StartupMessage` connections are rejected with PostgreSQL SQLSTATE `28000` (`connection requires TLS encryption`) before authentication. Out-of-band `CancelRequest` packets remain accepted so clients can cancel active queries.
- Startup fails fast if only one of `ssl_cert_file` / `ssl_key_file` is set, if `ssl_require = on` without both files, or if the certificate and private key are missing, unreadable, malformed, or mismatched.

### Private-key file requirements

Following PostgreSQL's server key checks, `ssl_cert_file` and `ssl_key_file` must both resolve to regular files (FIFOs, directories, sockets, and devices are rejected immediately without blocking). On Unix systems, `ssl_key_file` must also satisfy:

- Owned by the server's effective user with mode `0600` or stricter (no group or world access), **or**
- Owned by `root` (UID 0) with mode `0640` or stricter (no group write/execute or world access).

### Sample configuration

Add the TLS settings to `<base-dir>/etc/seekdb.conf`:

```ini
ssl_cert_file = "/etc/seekdb/tls/server.crt"
ssl_key_file = "/etc/seekdb/tls/server.key"
ssl_require = on
```

Or pass them on the command line:

```bash
chmod 600 /etc/seekdb/tls/server.key
target/release/seekdb --base-dir ./instance \
  --ssl-cert-file /etc/seekdb/tls/server.crt \
  --ssl-key-file /etc/seekdb/tls/server.key \
  --ssl-require
```

Connect with `psql` using full certificate and hostname verification:

```bash
psql 'postgresql://root@localhost:5432/test?sslmode=verify-full&sslrootcert=/etc/seekdb/tls/ca.crt' -w -c 'SHOW ssl;'
```
