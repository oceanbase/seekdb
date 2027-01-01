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

TLS is disabled by default (`ssl = off`, `ssl_required = off`), preserving
plaintext connections. To enable TLS, provide a PEM certificate chain and
matching private key in `etc/seekdb.conf` or as startup flags (all four
settings require a restart):

```ini
# etc/seekdb.conf
ssl = on
ssl_cert_file = /path/to/server.crt
ssl_key_file = /path/to/server.key
ssl_required = on
```

Equivalent command-line flags:

```bash
target/release/seekdb --base-dir ./instance \
  --ssl=on \
  --ssl-cert-file=/path/to/server.crt \
  --ssl-key-file=/path/to/server.key \
  --ssl-required=on
```

On Unix, the private key file must be a regular file owned by the server's
effective user (mode `0600` or stricter) or by `root` (no group-write or
world-access bits, e.g. `0640`). Startup fails if `ssl_required = on` without
`ssl = on`, or if the certificate chain or private key is missing, unreadable,
or mismatched.

Both standard PostgreSQL `SSLRequest` negotiation and direct TLS (`0x16` with
ALPN `postgresql`) are supported. When `ssl_required = on`, plaintext logins
are rejected before authentication with SQLSTATE `28000` (plaintext
`CancelRequest` packets remain accepted). Failed TLS handshakes close the
connection and never fall back to plaintext.

Verify with a trusted CA and hostname:

```bash
psql 'postgresql://root@db.example.com:5432/test?sslmode=verify-full&sslrootcert=/path/to/ca.crt' -c 'SELECT 1;'
```

Client certificate authentication, certificate hot-reload, and SCRAM channel
binding are not currently supported.
