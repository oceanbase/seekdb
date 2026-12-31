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

## PostgreSQL TLS

Set the following environment variables **before startup**. The listener reads
them once. Restart the server after changing the policy or replacing a file.

| `SEEKDB_PG_TLS` | Listener behavior |
| --- | --- |
| `off` (default) | Accept plaintext connections and decline PostgreSQL SSL requests. Leave both file variables unset. |
| `allow` | Accept both plaintext and TLS connections. A failed TLS handshake closes that connection. |
| `require` | Reject plaintext before authentication, including on loopback. |

For `allow` and `require`, set `SEEKDB_PG_TLS_CERT` to a PEM chain with the
server certificate first and `SEEKDB_PG_TLS_KEY` to its matching unencrypted
PEM private key. Restrict access to the key to the server account. Use
absolute paths to avoid resolving files relative to `--base-dir`. An unknown
mode, file settings with TLS off, missing or invalid credentials or a key
mismatch prevent startup. Existing password and loopback rules still apply.
This listener authenticates the server to clients and does not request client
certificates.

For example, start with a certificate whose DNS names include `localhost`.

```sh
SEEKDB_PG_TLS=require \
SEEKDB_PG_TLS_CERT=/path/to/server-chain.pem \
SEEKDB_PG_TLS_KEY=/path/to/server-key.pem \
target/release/seekdb --base-dir ./instance
```

In a second terminal, use the issuing CA and a hostname covered by the
certificate. [libpq verify-full](https://www.postgresql.org/docs/current/libpq-ssl.html)
checks both. An unrelated CA or a different hostname fails verification.

```sh
psql 'host=localhost hostaddr=127.0.0.1 port=5432 dbname=test user=root sslmode=verify-full sslrootcert=/path/to/ca.pem' \
  -c '\conninfo' -c 'SELECT 42'
```

The client reports an SSL connection and returns `42`. A second connection
with `sslmode=disable` receives `TLS is required`. This policy also applies
to cancellation requests. Use a client that supports encrypted cancellation,
such as libpq 17 or later with psycopg's `cancel_safe()`.

### Run the TLS regression

With Python 3.10+, OpenSSL 3 and a built server, run the following in a
virtual environment from the repository root.

```sh
python -m pip install -r tests/recovery/requirements.txt
python tests/recovery/postgres_tls.py target/release/seekdb
```

The script generates short-lived local certificates in a private temporary
directory and starts disposable instances. It checks all three modes, invalid
configuration, failed verification, interrupted negotiation, encrypted row
and COPY traffic, errors, notices and cancellation. It also runs as part of
`tests/recovery/native_server.py`.
