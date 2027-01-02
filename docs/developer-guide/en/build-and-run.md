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

## Enable TLS for PostgreSQL clients

TLS is off by default. An unconfigured server declines PostgreSQL SSL
requests, so clients that require TLS cannot connect. To enable TLS,
put a PEM server certificate followed by any intermediate certificates
in `instance/etc/server.crt`. Put the matching unencrypted PEM private
key in `instance/etc/server.key`. Keep it out of version control. On Unix,
use mode 0600 and the account that runs the server. A root-owned key
may also grant read access to the server's group (0640).

Add these settings to `instance/etc/seekdb.conf` and restart the server.

```ini
ssl = on
ssl_cert_file = "etc/server.crt"
ssl_key_file = "etc/server.key"
ssl_required = on
```

Paths are relative to the instance directory. The default filenames
are `server.crt` and `server.key`. The corresponding startup overrides
are `--ssl=on`, `--ssl-cert-file=PATH`, `--ssl-key-file=PATH` and
`--ssl-required=on`. Restart after replacing certificates. An invalid
key pair or `ssl_required=on` with `ssl=off` prevents startup.

With `ssl=on` and the default `ssl_required=off`, both encrypted and
plaintext clients can connect. Set `ssl_required=on` to refuse plaintext
before authentication, including unencrypted cancel connections from
older clients. A failed TLS handshake closes that connection. Password
and loopback access rules still apply.

Use the hostname in the server certificate and a trusted CA file on
the client. PostgreSQL's [verify-full mode](https://www.postgresql.org/docs/16/libpq-ssl.html)
checks both the chain and the hostname. For a local certificate with
`DNS:localhost` in the subject alternative names, run

```sh
PGSSLROOTCERT="$HOME/.postgresql/root.crt" \
  psql 'host=localhost hostaddr=127.0.0.1 port=5432 dbname=test user=root sslmode=verify-full' \
  -c '\conninfo' -c 'SELECT 6 * 7'
```

Check the negotiated SSL connection in `\conninfo` and the result 42.
`SHOW ssl` reports the server configuration. It does not indicate whether
a particular session uses TLS.

For an isolated end-to-end check, install OpenSSL and the dependencies
in `tests/recovery/requirements.txt`. Run the following from the checkout.
The test creates disposable certificates, keys and database directories
and removes them on exit.

```sh
python3 tests/recovery/postgres_tls.py target/release/seekdb
```
