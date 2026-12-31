"""Exercise PostgreSQL transport policy, verified login and streamed results using libpq."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
import os
from pathlib import Path
import secrets
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time

import psycopg

from postgres_copy import fails, read, send


def certificates(root):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, capture_output=True)

    # 明确写出信任链扩展，避免不同 OpenSSL 版本的默认配置影响严格验证。
    (root / "ca.conf").write_text("""[req]
distinguished_name=dn
x509_extensions=issuer
[dn]
[issuer]
basicConstraints=critical,CA:TRUE,pathlen:0
keyUsage=critical,keyCertSign,cRLSign
subjectKeyIdentifier=hash
authorityKeyIdentifier=keyid:always
""")
    for ca in ("trusted", "other"):
        openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-sha256",
                "-subj", "/CN=" + ca, "-config", "ca.conf",
                "-keyout", ca + ".key", "-out", ca + ".crt")
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-sha256", "-subj", "/CN=localhost",
            "-keyout", "server.key", "-out", "server.csr")
    (root / "server.ext").write_text("""basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost
subjectKeyIdentifier=hash
authorityKeyIdentifier=keyid:always
""")
    openssl("x509", "-req", "-in", "server.csr", "-days", "1", "-sha256", "-CA", "trusted.crt",
            "-CAkey", "trusted.key", "-CAcreateserial", "-extfile", "server.ext", "-out", "server.crt")
    openssl("verify", "-x509_strict", "-purpose", "sslserver", "-verify_hostname", "localhost",
            "-CAfile", "trusted.crt", "server.crt")
    return {"SEEKDB_PG_TLS_CERT": str(root / "server.crt"), "SEEKDB_PG_TLS_KEY": str(root / "server.key")}


def login(port, password, ca, *, host="localhost", mode="verify-full"):
    return psycopg.connect(host=host, hostaddr="127.0.0.1", port=port, user="root", dbname="test",
                           password=password, sslmode=mode, sslrootcert=str(ca), gssencmode="disable",
                           connect_timeout=5, autocommit=True)


def rejected(port, password, ca, expected, **options):
    try:
        login(port, password, ca, **options).close()
    except psycopg.OperationalError as error:
        assert expected in str(error).lower(), f"expected {expected!r} from libpq"
    else:
        raise AssertionError(f"unexpected login, expected {expected!r}")


@contextmanager
def wire(port):
    # 只在临时内存中记录本次合成流量，检查后立即释放。
    def relay():
        with closing(listener.accept()[0]) as client, socket.create_connection(("127.0.0.1", port), 5) as server:
            client.settimeout(5)
            while True:
                readable, _, _ = select.select([client, server], [], [], 15)
                assert readable, "TLS test relay stalled"
                for source in readable:
                    data = source.recv(65536)
                    if not data:
                        return
                    peer = server if source == client else client
                    captured[source == server].extend(data)
                    peer.sendall(data)

    captured = (bytearray(), bytearray())
    with socket.socket() as listener, ThreadPoolExecutor(max_workers=1) as pool:
        listener.settimeout(5)
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        worker = pool.submit(relay)
        yield listener.getsockname()[1]
        worker.result(timeout=10)
    requests, replies = captured
    assert requests.startswith(struct.pack("!II", 8, 80877103) + b"\x16")
    assert replies.startswith(b"S\x16")
    for stream in captured:
        for marker in (b"tls_query_marker", b"tls_result_marker", b"tls_notice_marker", b"tls_copy_marker"):
            assert marker not in stream, "plaintext on TLS connection"


def round_trip(port, password, ca):
    with wire(port) as proxy, closing(login(proxy, password, ca)) as db:
        assert db.pgconn.ssl_in_use
        result = db.execute("SELECT 'tls_' || 'result_marker' AS tls_query_marker")
        assert result.fetchone() == ("tls_result_marker",)
        row = "x" * (256 * 1024)
        assert db.execute("SELECT %s::text", (row,), binary=True, prepare=True).fetchone() == (row,)
        rows = db.execute("SELECT i, repeat('z',256) FROM generate_series(1,8192) s(i)")
        for expected in range(1, 8193):
            assert rows.fetchone() == (expected, "z" * 256)
        assert rows.fetchone() is None
        with fails("22012"):
            db.execute("SELECT 1/0")
        notices = []
        db.add_notice_handler(lambda diag: notices.append(diag.message_primary))
        db.execute("DO $$ BEGIN RAISE NOTICE 'tls_notice_marker'; END $$")
        assert notices == ["tls_notice_marker"], notices
        db.execute("CREATE TEMP TABLE tls_data (v text)")
        payload = b"tls_copy_marker\n" + row.encode() + b"\n"
        assert send(db, "COPY tls_data FROM STDIN", payload) == 2
        assert read(db, "COPY (SELECT v FROM tls_data ORDER BY v) TO STDOUT", 2) == payload
        assert db.execute("SELECT 42").fetchone() == (42,)


def cancellation(port, password, ca):
    with closing(login(port, password, ca)) as db, closing(login(port, password, ca)) as observer, \
            ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(db.execute, "SELECT pg_sleep(10)")
        deadline = time.monotonic() + 5
        while not observer.execute("SELECT 1 FROM pg_stat_activity WHERE pid=%s AND wait_event='PgSleep'",
                                   (db.info.backend_pid,)).fetchone():
            assert not pending.done() and time.monotonic() < deadline, "sleep did not start"
            time.sleep(0.01)
        db.cancel_safe(timeout=5)
        with fails("57014"):
            pending.result(timeout=5)
        assert db.execute("SELECT 7").fetchone() == (7,)


def broken_handshake(port):
    with socket.create_connection(("127.0.0.1", port), 5) as stream:
        stream.sendall(struct.pack("!II", 8, 80877103))
        assert stream.recv(1) == b"S"
        stream.sendall(b"invalid TLS handshake")
        try:
            reply = stream.recv(1024)
            assert not reply or reply.startswith(b"\x15"), "connection continued as plaintext"
            if reply:
                assert not stream.recv(1), "connection survived a TLS alert"
        except ConnectionResetError:
            pass


def run_tls(binary, work, server):
    root = work / "postgres-tls"
    root.mkdir(mode=0o700)
    config = certificates(root)
    ca = root / "trusted.crt"
    password = secrets.token_hex(16)
    log = root / "server.log"
    for settings in ({"SEEKDB_PG_TLS": "require"}, {**config, "SEEKDB_PG_TLS": "invalid"},
                     {**config, "SEEKDB_PG_TLS": "allow", "SEEKDB_PG_TLS_KEY": str(root / "other.key")},
                     {**config, "SEEKDB_PG_TLS": "require", "SEEKDB_PG_TLS_CERT": str(root / "server.ext")}):
        env = {k: v for k, v in os.environ.items() if not k.startswith(("SEEKDB_PG_TLS", "SEEKDB_ROOT_PASSWORD"))}
        result = subprocess.run([binary, "--port=0"], env={**env, **settings}, cwd=root,
                                capture_output=True, timeout=5)
        assert result.returncode != 0 and b"TLS" in result.stderr, "bad TLS configuration accepted"

    with server(binary, root / "off", None, log, signal.SIGTERM) as port:
        with closing(login(port, "", ca, mode="prefer")) as db:
            assert not db.pgconn.ssl_in_use
            assert db.execute("SELECT 1").fetchone() == (1,)
        rejected(port, "", ca, "does not support ssl")

    with server(binary, root / "allow", password, log, signal.SIGTERM,
                tls={**config, "SEEKDB_PG_TLS": "allow"}) as port:
        with closing(login(port, password, ca, mode="disable")) as db:
            assert not db.pgconn.ssl_in_use
        with closing(login(port, password, ca)) as db:
            assert db.pgconn.ssl_in_use
        broken_handshake(port)

    with server(binary, root / "require", password, log, signal.SIGTERM,
                tls={**config, "SEEKDB_PG_TLS": "require"}) as port:
        rejected(port, password, ca, "tls is required", mode="disable")
        rejected(port, password, ca, "does not match", host="wrong.invalid")
        rejected(port, password, root / "other.crt", "certificate verify failed")
        broken_handshake(port)
        round_trip(port, password, ca)
        cancellation(port, password, ca)
    print("PostgreSQL TLS policy, verify-full, rejection, wire, streaming, errors, COPY and cancellation passed")


if __name__ == "__main__":
    from native_server import server

    with tempfile.TemporaryDirectory(prefix="seekdb-tls-") as directory:
        run_tls(Path(sys.argv[1]).resolve(strict=True), Path(directory), server)
