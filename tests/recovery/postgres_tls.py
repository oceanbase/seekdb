#!/usr/bin/env python3
"""Verify configurable PostgreSQL TLS with ephemeral local certificates."""
from contextlib import closing
import os
from pathlib import Path
import re
import select
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time

import psycopg


def generate_certificates(directory: Path) -> None:
    def openssl(*args: str) -> None:
        subprocess.run(
            ["openssl", *args],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    ca_cfg = directory / "ca.cnf"
    ca_cfg.write_text(
        "[req]\ndistinguished_name=dn\nx509_extensions=v3\nprompt=no\n"
        "[dn]\nCN=SeekDB-Test-CA\n"
        "[v3]\nbasicConstraints=critical,CA:TRUE\n"
        "keyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n"
    )
    openssl(
        "req", "-x509", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(directory / "ca.key"), "-out", str(directory / "ca.crt"),
        "-days", "1", "-config", str(ca_cfg),
    )
    openssl(
        "req", "-x509", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(directory / "other_ca.key"), "-out", str(directory / "other_ca.crt"),
        "-days", "1", "-subj", "/CN=Untrusted-CA",
    )

    ext = directory / "ext.cnf"
    ext.write_text(
        "subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\n"
        "keyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n"
        "subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid,issuer\n"
    )
    openssl(
        "req", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(directory / "server.key"), "-out", str(directory / "server.csr"),
        "-subj", "/CN=localhost",
    )
    openssl(
        "x509", "-req", "-in", str(directory / "server.csr"),
        "-CA", str(directory / "ca.crt"), "-CAkey", str(directory / "ca.key"),
        "-CAcreateserial", "-out", str(directory / "server_raw.crt"),
        "-days", "1", "-extfile", str(ext),
    )
    # Include a deceptive preamble comment before the first BEGIN CERTIFICATE line.
    (directory / "server.crt").write_text(
        "# archived marker -----END CERTIFICATE-----\n"
        + (directory / "server_raw.crt").read_text()
    )
    os.chmod(directory / "server.key", 0o600)

    openssl(
        "req", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(directory / "wrong.key"), "-out", str(directory / "wrong.csr"),
        "-subj", "/CN=wrong",
    )
    os.chmod(directory / "wrong.key", 0o600)

    ext_dns = directory / "ext_dns.cnf"
    ext_dns.write_text(
        "subjectAltName=DNS:db.internal.invalid\nbasicConstraints=CA:FALSE\n"
        "keyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n"
        "subjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid,issuer\n"
    )
    openssl(
        "req", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(directory / "dns.key"), "-out", str(directory / "dns.csr"),
        "-subj", "/CN=db.internal.invalid",
    )
    openssl(
        "x509", "-req", "-in", str(directory / "dns.csr"),
        "-CA", str(directory / "ca.crt"), "-CAkey", str(directory / "ca.key"),
        "-CAcreateserial", "-out", str(directory / "dns.crt"),
        "-days", "1", "-extfile", str(ext_dns),
    )
    os.chmod(directory / "dns.key", 0o600)


def start_server(binary: Path, work: Path, args: list[str], expect_fail: bool = False):
    env = os.environ.copy()
    env["SEEKDB_ROOT_PASSWORD"] = "tls_test_pw"
    log_path = work / f"srv_{time.monotonic_ns()}.log"
    log_file = open(log_path, "w+")
    proc = subprocess.Popen(
        [str(binary), "--base-dir", str(work), "--port", "0", *args],
        env=env, stdout=log_file, stderr=subprocess.STDOUT, text=True,
    )
    # Match native_server.wait_for_log. A cold Windows debug build can
    # take more than five seconds to initialize a new data directory.
    deadline = time.monotonic() + 30.0
    while time.monotonic() < deadline:
        rc = proc.poll()
        log_file.flush()
        text = log_path.read_text()
        match = re.search(r"listening on 0\.0\.0\.0:(\d+)", text)
        if match:
            if expect_fail:
                proc.terminate()
                proc.wait(timeout=5)
                log_file.close()
                raise AssertionError(f"expected startup failure, got port {match.group(1)}")
            return proc, int(match.group(1)), log_file
        if rc is not None:
            log_file.close()
            if expect_fail:
                return None, rc, text
            raise AssertionError(f"server exited {rc}: {text}")
        time.sleep(0.05)
    proc.kill()
    proc.wait(timeout=5)
    log_file.close()
    raise AssertionError(f"server timed out: {log_path.read_text()}")


def wire_proxy(target_port: int):
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.bind(("127.0.0.1", 0))
    listener.listen(4)
    captured = bytearray()
    stop = threading.Event()

    def relay(src: socket.socket, dst: socket.socket, record: bool) -> None:
        try:
            while not stop.is_set():
                chunk = src.recv(4096)
                if not chunk:
                    break
                if record:
                    captured.extend(chunk)
                dst.sendall(chunk)
        except OSError:
            pass

    def serve() -> None:
        listener.settimeout(0.1)
        while not stop.is_set():
            try:
                client, _ = listener.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            upstream = socket.create_connection(("127.0.0.1", target_port))
            threading.Thread(target=relay, args=(client, upstream, False), daemon=True).start()
            threading.Thread(target=relay, args=(upstream, client, True), daemon=True).start()

    threading.Thread(target=serve, daemon=True).start()
    return listener.getsockname()[1], captured, lambda: (stop.set(), listener.close())


def expect_disconnect(sock: socket.socket) -> None:
    # Dropping a connection with unread input can produce a reset on
    # Windows instead of EOF. Neither a timeout nor a reply is acceptable.
    sock.settimeout(2.0)
    try:
        reply = sock.recv(1024)
    except ConnectionResetError:
        return
    assert reply == b"", reply


def check_slow_reader(port: int, certs: Path | None) -> None:
    """Force synchronous output to block, resume before the server's 30s deadline."""
    connect_options = {"sslmode": "disable"} if certs is None else {
        "sslmode": "verify-full", "sslrootcert": str(certs / "ca.crt"),
    }
    with closing(psycopg.connect(
        host="127.0.0.1", port=port, user="root", password="tls_test_pw",
        dbname="test", autocommit=True, connect_timeout=5, **connect_options,
    )) as conn:
        pgconn = conn.pgconn
        assert pgconn.ssl_in_use == (certs is not None)
        assert pgconn.nonblocking, "slow-reader fixture requires nonblocking libpq"
        # Borrow the socket only to inspect readiness and queue sizes. Never read
        # wire/SSL bytes outside libpq. Detach on exit; libpq owns the descriptor.
        client = socket.socket(fileno=pgconn.socket)
        try:
            row_count = 2048
            payload = b"x" * 8192  # 16 MiB total, far larger than a socket window.
            pgconn.send_query(
                f"SELECT g, repeat('x', {len(payload)}) FROM generate_series(1, {row_count}) g ORDER BY g".encode()
            )
            deadline = time.monotonic() + 10.0
            while pgconn.flush() != 0:
                remaining = deadline - time.monotonic()
                assert remaining > 0 and select.select([], [client], [], remaining)[1], "query write timed out"
            assert select.select([client], [], [], 10.0)[0], "server did not start sending rows"
            # Stop consuming input without changing the TCP receive window.
            # On Linux, setting SO_RCVBUF disables receive autotuning even
            # after restoring its previous value. A tiny window can throttle
            # the drain itself, obscuring whether the server resumed writes.
            time.sleep(1.0)
            capacity = client.getsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF)
            total = row_count * len(payload)
            assert 0 < capacity < total, f"receive buffer too large for fixture: {capacity}"
            if os.name == "posix":
                import fcntl
                import termios

                data = fcntl.ioctl(client.fileno(), termios.FIONREAD, bytes(4))
                queued = struct.unpack("I", data)[0]
                assert len(payload) <= queued < total, f"unexpected queued bytes: {queued}"
                print(f"slow reader ({connect_options['sslmode']}): {queued} bytes queued, "
                      f"SO_RCVBUF={capacity}, payload={total}", flush=True)
            deadline = time.monotonic() + 20.0
            results = []
            while True:
                while pgconn.is_busy():
                    remaining = deadline - time.monotonic()
                    assert remaining > 0 and select.select([client], [], [], remaining)[0], (
                        "large result did not resume after socket backpressure"
                    )
                    pgconn.consume_input()
                result = pgconn.get_result()
                if result is None:
                    break
                results.append(result)
            assert len(results) == 1 and results[0].status == psycopg.pq.ExecStatus.TUPLES_OK
            rows = results[0]
            assert rows.ntuples == row_count
            for index in range(row_count):
                assert rows.get_value(index, 0) == str(index + 1).encode()
                assert rows.get_value(index, 1) == payload
            # Libpq reaches IDLE only after ReadyForQuery. A subsequent query
            # also proves the shared sync/async transport remains usable.
            assert pgconn.transaction_status == psycopg.pq.TransactionStatus.IDLE
            assert conn.execute("SELECT 42").fetchone() == (42,)
            print(f"slow reader ({connect_options['sslmode']}): {row_count} rows and ReadyForQuery OK", flush=True)
        finally:
            client.detach()


def main(binary: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="postgres_tls_") as tmp:
        base = Path(tmp)
        certs = base / "certs"
        certs.mkdir()
        generate_certificates(certs)

        bad = base / "bad"
        bad.mkdir()
        bad_perm = certs / "perm.key"
        bad_perm.write_bytes((certs / "server.key").read_bytes())
        os.chmod(bad_perm, 0o644)
        empty_crt = certs / "empty.crt"
        empty_crt.write_text("# no certificates\n")
        rejections = [
            (["--ssl-required=on"], "ssl_required requires ssl"),
            (["--ssl=on", f"--ssl-key-file={certs / 'server.key'}"], "ssl_cert_file"),
            (["--ssl=on", f"--ssl-cert-file={certs / 'server.crt'}"], "ssl_key_file"),
            (["--ssl=on", f"--ssl-cert-file={empty_crt}", f"--ssl-key-file={certs / 'server.key'}"], "no certificates"),
            (["--ssl=on", f"--ssl-cert-file={certs / 'server.crt'}", f"--ssl-key-file={certs / 'wrong.key'}"], "do not match"),
        ]
        if hasattr(os, "mkfifo"):
            fifo = certs / "fifo.key"
            os.mkfifo(fifo)
            rejections.append((["--ssl=on", f"--ssl-cert-file={certs / 'server.crt'}", f"--ssl-key-file={bad_perm}"], "0600"))
            rejections.append((["--ssl=on", f"--ssl-cert-file={certs / 'server.crt'}", f"--ssl-key-file={fifo}"], "regular file"))
        for flags, needle in rejections:
            _, rc, text = start_server(binary, bad, flags, expect_fail=True)
            assert rc != 0 and needle in text and "PRIVATE KEY" not in text, (flags, text)

        req = base / "req"
        (req / "etc").mkdir(parents=True)
        (req / "etc" / "seekdb.conf").write_text(
            f"ssl = on\nssl_cert_file = {certs / 'server.crt'}\n"
            f"ssl_key_file = {certs / 'server.key'}\nssl_required = on\n"
        )
        proc, port, log_file = start_server(binary, req, [])
        try:
            proxy_port, captured, stop_proxy = wire_proxy(port)
            sentinel = "SECRET_TLS_WIRE_SENTINEL_9f8e7d6c5b4a"
            try:
                with psycopg.connect(
                    host="localhost", port=proxy_port, user="root", password="tls_test_pw",
                    dbname="test", sslmode="verify-full", sslrootcert=str(certs / "ca.crt"),
                    autocommit=True,
                ) as conn:
                    assert conn.execute("SHOW ssl").fetchone() == ("on",)
                    assert conn.execute("SHOW ssl_required").fetchone() == ("on",)
                    assert conn.execute(f"SELECT '{sentinel}'").fetchone() == (sentinel,)
                    assert conn.execute("SELECT %s::int + %s::int", (19, 23), prepare=True).fetchone() == (42,)
                    try:
                        conn.execute("SELECT 1/0")
                        raise AssertionError("expected 22012")
                    except psycopg.Error as error:
                        assert error.sqlstate == "22012"
                    notices = []
                    conn.add_notice_handler(lambda d: notices.append(d.message_primary))
                    conn.execute("DO $$ BEGIN RAISE NOTICE 'tls_notice_ok'; END $$;")
                    assert any("tls_notice_ok" in msg for msg in notices), notices
                    conn.execute("CREATE TABLE tls_big(id int, payload text)")
                    conn.execute(
                        f"INSERT INTO tls_big SELECT g, '{sentinel}_' || repeat('x', 1200) "
                        "FROM generate_series(1, 200) g"
                    )
                    rows = conn.execute("SELECT id, payload FROM tls_big ORDER BY id").fetchall()
                    assert len(rows) == 200 and rows[0][1].startswith(sentinel)
                    with conn.cursor().copy("COPY tls_big(id, payload) FROM STDIN") as copy:
                        copy.write_row((201, f"{sentinel}_copy_in"))
                    out = bytearray()
                    with conn.cursor().copy(
                        "COPY (SELECT id, payload FROM tls_big WHERE id = 201) TO STDOUT"
                    ) as copy:
                        for chunk in copy:
                            out.extend(chunk)
                    assert bytes(out) == f"201\t{sentinel}_copy_in\n".encode()
                    conn.execute("SET TimeZone = 'UTC'")
                    assert conn.info.parameter_status("TimeZone") == "UTC"
            finally:
                stop_proxy()
            assert sentinel.encode() not in captured
            assert captured.startswith(b"S\x16")
            check_slow_reader(port, certs)

            try:
                psycopg.connect(
                    host="localhost", port=port, user="root", password="tls_test_pw",
                    dbname="test", sslmode="verify-full", sslrootcert=str(certs / "other_ca.crt"),
                )
                raise AssertionError("expected untrusted CA failure")
            except psycopg.OperationalError:
                pass

            with socket.create_connection(("127.0.0.1", port)) as sock:
                payload = struct.pack("!I", 196608) + b"user\x00root\x00database\x00test\x00\x00"
                sock.sendall(struct.pack("!I", len(payload) + 4) + payload)
                resp = sock.recv(4096)
                assert resp[:1] == b"E" and b"FATAL" in resp and b"28000" in resp, resp

            with socket.create_connection(("127.0.0.1", port)) as sock:
                sock.sendall(struct.pack("!II", 8, 80877103))
                assert sock.recv(1) == b"S"
                sock.sendall(b"\x00\x00\x00\x10\x00\x03\x00\x00user\x00x\x00\x00")
                sock.settimeout(2.0)
                tail = sock.recv(4096)
                assert tail == b"" or tail[0] == 0x15, tail

            with socket.create_connection(("127.0.0.1", port)) as sock:
                sock.sendall(struct.pack("!II", 8, 80877103) + b"INJECTED")
                expect_disconnect(sock)

            with socket.create_connection(("127.0.0.1", port)) as sock:
                sock.sendall(struct.pack("!IIII", 16, 80877102, 99999, 12345))
                expect_disconnect(sock)

            ctx_ok = ssl.create_default_context(cafile=str(certs / "ca.crt"))
            ctx_ok.set_alpn_protocols(["postgresql"])
            with socket.create_connection(("127.0.0.1", port)) as raw:
                with ctx_ok.wrap_socket(raw, server_hostname="localhost") as tls_sock:
                    assert tls_sock.selected_alpn_protocol() == "postgresql"
                    payload = struct.pack("!I", 196608) + b"user\x00root\x00database\x00test\x00\x00"
                    tls_sock.sendall(struct.pack("!I", len(payload) + 4) + payload)
                    assert tls_sock.recv(4096)[:1] == b"R"

            ctx_no_alpn = ssl.create_default_context(cafile=str(certs / "ca.crt"))
            try:
                with socket.create_connection(("127.0.0.1", port)) as raw:
                    with ctx_no_alpn.wrap_socket(raw, server_hostname="localhost") as tls_sock:
                        tls_sock.settimeout(2.0)
                        payload = struct.pack("!I", 196608) + b"user\x00root\x00\x00"
                        tls_sock.sendall(struct.pack("!I", len(payload) + 4) + payload)
                        assert tls_sock.recv(1024) == b""
            except (ssl.SSLError, OSError):
                pass
        finally:
            proc.terminate()
            proc.wait(timeout=10)
            log_file.close()

        opt = base / "opt"
        opt.mkdir()
        proc, port, log_file = start_server(binary, opt, [
            "--ssl=on", f"--ssl-cert-file={certs / 'dns.crt'}", f"--ssl-key-file={certs / 'dns.key'}",
        ])
        try:
            try:
                psycopg.connect(
                    host="127.0.0.1", port=port, user="root", password="tls_test_pw",
                    dbname="test", sslmode="verify-full", sslrootcert=str(certs / "ca.crt"),
                )
                raise AssertionError("expected hostname mismatch failure")
            except psycopg.OperationalError:
                pass
            with psycopg.connect(
                host="127.0.0.1", port=port, user="root", password="tls_test_pw",
                dbname="test", sslmode="disable",
            ) as conn:
                assert conn.execute("SHOW ssl").fetchone() == ("on",)
                assert conn.execute("SHOW ssl_required").fetchone() == ("off",)
                assert conn.execute("SELECT 7").fetchone() == (7,)
        finally:
            proc.terminate()
            proc.wait(timeout=10)
            log_file.close()

        off = base / "off"
        off.mkdir()
        proc, port, log_file = start_server(binary, off, [])
        try:
            with socket.create_connection(("127.0.0.1", port)) as sock:
                sock.sendall(struct.pack("!II", 8, 80877103))
                assert sock.recv(1) == b"N"
            with psycopg.connect(
                host="127.0.0.1", port=port, user="root", password="tls_test_pw",
                dbname="test", sslmode="prefer",
            ) as conn:
                assert conn.execute("SHOW ssl").fetchone() == ("off",)
                assert conn.execute("SHOW ssl_required").fetchone() == ("off",)
                assert conn.execute("SELECT 1").fetchone() == (1,)
            check_slow_reader(port, None)
        finally:
            proc.terminate()
            proc.wait(timeout=10)
            log_file.close()


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
