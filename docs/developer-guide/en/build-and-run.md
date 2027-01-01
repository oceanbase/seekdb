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

## Encrypt client connections

TLS is off by default. The server then answers a TLS request with "not
supported": clients using `sslmode=prefer` continue in plaintext and clients
using `sslmode=require` or stricter fail to connect.

To enable it, add these settings to `etc/seekdb.conf` in the instance directory
and restart the server:

```ini
ssl = on
ssl_cert_file = "server.crt"
ssl_key_file = "server.key"
ssl_required = on
```

| Setting | Default | Meaning |
| --- | --- | --- |
| `ssl` | `off` | Accept TLS 1.2 and TLS 1.3 connections. |
| `ssl_cert_file` | `server.crt` | PEM certificate, followed by any intermediate certificates. |
| `ssl_key_file` | `server.key` | Unencrypted PEM private key for that certificate. |
| `ssl_required` | `off` | Reject logins that do not use TLS, before authentication. |

Relative paths start at the instance directory. The same settings are available
as startup options, such as `--ssl=on --ssl-cert-file=PATH`. They are read once
at startup, so replacing a certificate also needs a restart.

On Unix, the key must be owned by the user running the server or by root, and
must not be accessible to its group or others (mode `0600`). A key owned by root
may be readable by its group (`0640`). The server refuses to start if a file is
missing, invalid or not a regular file, if the key does not match the
certificate, or if `ssl_required` is on while `ssl` is off.

With `ssl` on and `ssl_required` off, the client chooses between TLS and
plaintext. A failed TLS handshake closes the connection and never continues in
plaintext. With `ssl_required` on, the server still accepts plaintext cancel
requests because many clients send them that way. A cancel request carries only
the session's cancel key, never SQL or credentials.

`ALTER SYSTEM RESET ALL` also removes these settings from `etc/seekdb.conf`. The
running server keeps using TLS, but the next start accepts only
plaintext. Add the settings again before restarting, or pass them as startup
options.

The server does not verify client certificates and does not offer SCRAM channel
binding or post-quantum key exchange.

### Try it with a local certificate

Create a test authority and a certificate for `localhost`. Keep the private
keys out of version control.

```bash
mkdir -p certs
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj '/CN=seekdb test CA' \
  -keyout certs/ca.key -out certs/ca.crt
openssl req -new -newkey rsa:2048 -nodes -subj '/CN=localhost' \
  -keyout instance/server.key -out certs/server.csr
printf 'basicConstraints=critical,CA:FALSE\nsubjectAltName=DNS:localhost\n' > certs/server.ext
openssl x509 -req -in certs/server.csr -CA certs/ca.crt -CAkey certs/ca.key -CAcreateserial \
  -days 30 -extfile certs/server.ext -out instance/server.crt
chmod 600 instance/server.key
```

Start the server with the settings above, then connect. `verify-full` checks both
the trust chain and the host name.

```bash
psql 'postgresql://root@localhost:5432/test?sslmode=verify-full&sslrootcert=certs/ca.crt' \
  -c '\conninfo' -c 'SELECT 1;'
```

With `ssl_required` on, the same command with `sslmode=disable` fails with
`this server requires TLS connections`.
