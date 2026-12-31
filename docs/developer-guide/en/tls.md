# Encrypt client connections with TLS

seekdb accepts plaintext connections by default. Turn on `ssl` to let PostgreSQL
clients encrypt a connection, and `ssl_required` to refuse those that do not.

## Settings

Put these settings in `etc/seekdb.conf` under the instance directory, or pass
them as options such as `--ssl=on` and `--ssl-cert-file=PATH`. You can also use
`ALTER SYSTEM`. Every change takes effect after a restart.

| Setting | Default | Description |
| --- | --- | --- |
| `ssl` | `off` | Accept TLS connections. |
| `ssl_cert_file` | `server.crt` | PEM file with the server certificate, followed by any intermediate certificates. |
| `ssl_key_file` | `server.key` | PEM file with the unencrypted private key in PKCS#8, PKCS#1 or SEC1 format. |
| `ssl_required` | `off` | Refuse logins that do not use TLS. Requires `ssl = on`. |

Relative paths start at the instance directory (`--base-dir`). A sample configuration:

```ini
ssl = on
ssl_cert_file = "server.crt"
ssl_key_file = "server.key"
ssl_required = on
```

The server reads both files once at startup and refuses to start if a file is
missing or invalid, or if the key does not belong to the certificate. The error
names the setting and the file and never includes key material. On Unix the key
file must be inaccessible to group and others (mode `0600`). A key owned by root
may be readable by its group (`0640`).

The server negotiates TLS 1.2 or 1.3 and needs an X.509 version 3 certificate.
It does not check the validity period at startup. Clients that verify the
certificate reject an expired one.

## Try it locally

Create a test authority and a certificate for `localhost`. Keep the keys out of
version control.

```bash
mkdir -p instance/etc && cd instance
umask 077
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=Test CA" \
  -addext "keyUsage=critical,keyCertSign,cRLSign" -keyout ca.key -out ca.crt
openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" -keyout server.key -out server.csr
printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\n' > server.ext
openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial \
  -days 30 -extfile server.ext -out server.crt
printf 'ssl = on\nssl_required = on\n' > etc/seekdb.conf
cd ..
target/release/seekdb --base-dir ./instance
```

In another terminal, connect with full verification.

```console
$ psql "host=localhost port=5432 user=root dbname=test sslmode=verify-full sslrootcert=instance/ca.crt" -w -c '\conninfo' -c 'SELECT 1'
You are connected to database "test" as user "root" on host "localhost" (address "127.0.0.1") at port "5432".
SSL connection (protocol: TLSv1.3, cipher: TLS_AES_256_GCM_SHA384, compression: off, ALPN: postgresql)
 ?column?
----------
        1
(1 row)
```

A client that does not trust the authority, or that expects another name, stops
before it sends a password or a query.

```console
$ psql "host=localhost hostaddr=127.0.0.1 user=root dbname=test sslmode=verify-full sslrootcert=unrelated.crt" -w -c 'SELECT 1'
psql: error: connection to server at "127.0.0.1", port 5432 failed: SSL error: certificate verify failed
$ psql "host=db.example hostaddr=127.0.0.1 user=root dbname=test sslmode=verify-full sslrootcert=instance/ca.crt" -w -c 'SELECT 1'
psql: error: connection to server at "127.0.0.1", port 5432 failed: server certificate for "localhost" (and 1 other name) does not match host name "db.example"
```

With `ssl_required = on` a plaintext login fails with SQLSTATE `28000` before
authentication.

```console
$ psql "host=localhost hostaddr=127.0.0.1 user=root dbname=test sslmode=disable" -w -c 'SELECT 1'
psql: error: connection to server at "127.0.0.1", port 5432 failed: FATAL:  server requires an SSL encrypted connection
HINT:  Connect with sslmode=require or a stricter mode.
```

## Behavior by client mode

| `sslmode` | `ssl = off` | `ssl = on` | `ssl_required = on` |
| --- | --- | --- | --- |
| `disable` | plaintext | plaintext | refused |
| `allow` | plaintext | plaintext | encrypted |
| `prefer` | plaintext | encrypted | encrypted |
| `require` | refused by the client | encrypted | encrypted |
| `verify-ca`, `verify-full` | refused by the client | encrypted if verification succeeds | encrypted if verification succeeds |

Only `verify-full` protects against an impersonated server. `prefer` and `allow`
do not guarantee encryption unless the server requires it.

- A failed handshake closes the connection. The server never continues in
  plaintext on the same connection. The handshake and authentication together
  must finish within 60 seconds.
- Loopback connections follow the same rules as remote ones. The server listens
  on TCP only and has no Unix-domain socket.
- Without a root password, the server still accepts loopback connections only.
- `ssl_required` does not apply to CancelRequest. Many clients, including older versions of
  libpq, send it without encryption. As in PostgreSQL, the secret key of
  the session authorizes it.
- The server declines GSSAPI encryption. Clients then request TLS or plaintext.
- Clients can start TLS immediately with `sslnegotiation=direct` (libpq 17).

Client certificates, SCRAM channel binding (`channel_binding=require`),
encrypted private keys and reloading a certificate without a restart are not supported.
