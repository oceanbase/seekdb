# TLS for PostgreSQL Client Connections

seekdb supports optional and mandatory server-side TLS encryption for its PostgreSQL wire endpoint using `rustls` (TLS 1.3 and TLS 1.2).

## Default Behavior (TLS Unconfigured)

TLS is **disabled by default** (`ssl = off`, `ssl_required = off`):

- Plaintext PostgreSQL clients (`sslmode=disable`, `sslmode=allow`, `sslmode=prefer`) connect without encryption, preserving existing local development and test workflows.
- If a client probes with a PostgreSQL `SSLRequest`, seekdb replies `N`; clients configured with `sslmode=require`, `sslmode=verify-ca`, or `sslmode=verify-full` refuse the unencrypted connection instead of proceeding in plaintext.
- Direct TLS handshakes (`sslnegotiation=direct`) are closed when `ssl = off`.

## Configuration Options

All TLS settings have `postmaster` context and are loaded once at server startup from `etc/seekdb.conf` (relative to `--base-dir` or the working directory) or from command-line flags:

| Setting | CLI Flag | Default | Description |
| --- | --- | --- | --- |
| `ssl` | `--ssl <on\|off>` | `off` | Enable TLS on the PostgreSQL listener. |
| `ssl_cert_file` | `--ssl-cert-file <path>` | `server.crt` | PEM file containing the server leaf certificate followed by any intermediate CA certificates. |
| `ssl_key_file` | `--ssl-key-file <path>` | `server.key` | PEM file containing a single unencrypted server private key (PKCS#8, PKCS#1 RSA, or SEC1 EC). |
| `ssl_required` | `--ssl-required <on\|off>` | `off` | Require clients to negotiate TLS before authentication. |

Relative certificate and key paths are resolved relative to `--base-dir` (or the current working directory if `--base-dir` is omitted).

### Private Key & Startup Validation Rules

seekdb validates TLS settings at startup before opening the data directory or binding the network listener:

- Both `ssl_cert_file` and `ssl_key_file` must refer to regular files (`<= 1 MiB`) containing valid, matching PEM credentials. Every certificate in `ssl_cert_file` (the server leaf certificate `#1` and all trailing intermediate CA certificates `#2..#N`) is parsed and validated as X.509 DER at startup; any malformed certificate fails startup immediately with its 1-based certificate index before initializing storage or announcing readiness. Setting `ssl_required = on` while `ssl = off` also fails startup immediately.
- On Unix platforms, `ssl_key_file` must match PostgreSQL's private-key ownership and permission rules:
  - Owned by the effective server user with permissions `0600` (`u=rw`) or stricter, **or**
  - Owned by `root` with permissions `0640` (`u=rw,g=r`) or stricter.
- Never commit private keys or real credentials to source control. Startup and runtime diagnostics report only the setting name, file path, and failure reason without printing PEM or key contents.

### Mandatory Encryption and Protocol Security

- When `ssl = on` and `ssl_required = on`:
  - Plaintext `StartupMessage` connections are rejected **before** role lookup or password authentication with `FATAL` SQLSTATE `28000` (`INVALID_AUTHORIZATION_SPECIFICATION`), then closed immediately.
  - Out-of-band PostgreSQL `CancelRequest` packets remain accepted because cancellation is authorized by the per-backend secret key.
- Failed or aborted TLS handshakes (untrusted certificate alerts, invalid records, pre-TLS cleartext injection, or handshake timeouts) immediately close the connection and **never** fall back to plaintext.
- Once TLS is negotiated, every protocol message on the session—authentication, simple and extended queries, streamed large result sets, `ParameterStatus`, `NoticeResponse`, `ErrorResponse`, `COPY FROM STDIN`, and `COPY TO STDOUT`—is encrypted over the negotiated TLS session.
- Supported PostgreSQL TLS extensions and capability policies:
  - **Direct TLS negotiation** (`sslnegotiation=direct` in `libpq` 17+) via the `postgresql` ALPN protocol identifier, in addition to classic `SSLRequest` negotiation.
  - **SCRAM channel binding** (`SCRAM-SHA-256-PLUS` / `tls-server-end-point`, e.g. `channel_binding=require` in `libpq`) is advertised on TLS connections when the leaf certificate uses a signature algorithm supported by `pgwire` for RFC 5929 `tls-server-end-point` (`RSA` PKCS#1 v1.5 with SHA-1/SHA-256/SHA-384/SHA-512, or `ECDSA` with SHA-256/SHA-384). Valid certificate chains whose leaf uses an algorithm without `pgwire` channel-binding support (such as `RSA-PSS` or `Ed25519`) still load and serve verified TLS normally (`sslmode=verify-full`), advertising `SCRAM-SHA-256` without `SCRAM-SHA-256-PLUS` (`channel_binding=prefer` succeeds; `channel_binding=require` is refused by the client).
  - **Orderly TLS shutdown and pipelined disconnect probing**: clean PostgreSQL `Terminate` messages send a TLS `close_notify` alert before closing the transport; while a synchronous SQL statement runs, the server buffers up to `1 MiB` of pipelined encrypted client traffic in FIFO order so a trailing `close_notify` disconnect is detected immediately without cancelling healthy pipelines that exceed `1 MiB` (which apply standard TCP flow-control backpressure).

## Sample Local Configuration (`sslmode=verify-full`)

Generate an ephemeral local CA and a server certificate with Subject Alternative Names (`SAN`) for `localhost` and `127.0.0.1` outside the repository:

```bash
mkdir -p /tmp/seekdb-tls-demo/etc
cd /tmp/seekdb-tls-demo

# 1. Generate a local Root CA
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
  -nodes -keyout ca.key -out ca.crt -days 365 \
  -subj "/CN=seekdb Local Test CA"

# 2. Generate the server private key and CSR
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
  -nodes -keyout etc/server.key -out server.csr \
  -subj "/CN=localhost"
chmod 600 etc/server.key

# 3. Sign the server certificate with DNS and IP Subject Alternative Names
cat > server.ext <<'EOF'
basicConstraints = CA:FALSE
keyUsage = digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always
subjectAltName = DNS:localhost, IP:127.0.0.1
EOF

openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
  -out etc/server.crt -days 365 -extfile server.ext
rm -f server.csr server.ext ca.srl
```

Create `/tmp/seekdb-tls-demo/etc/seekdb.conf`:

```ini
ssl = on
ssl_cert_file = "etc/server.crt"
ssl_key_file = "etc/server.key"
ssl_required = on
```

Start `seekdb` (setting `SEEKDB_ROOT_PASSWORD` on first boot to initialize a SCRAM password for `root`):

```bash
SEEKDB_ROOT_PASSWORD='change-me-locally' target/release/seekdb --base-dir /tmp/seekdb-tls-demo
```

Connect with `psql` (or any `libpq` client such as `psycopg`) using `sslmode=verify-full`:

```bash
PGPASSWORD='change-me-locally' psql \
  "host=localhost port=5432 dbname=test user=root sslmode=verify-full sslrootcert=/tmp/seekdb-tls-demo/ca.crt" \
  -c "SELECT name, setting FROM pg_settings WHERE name LIKE 'ssl%' ORDER BY name;"
```
