# Copyright (c) 2026 OceanBase.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Verify PostgreSQL TLS with real, disposable certificates and a libpq client."""

from contextlib import closing
import os
from pathlib import Path
import secrets
import signal
import socket
import struct
import subprocess
import sys
import tempfile

import psycopg

from native_server import server, server_command


def certificates(root):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=30)

    for ca in ["trusted", "other"]:
        openssl("req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                "-subj", f"/CN=Local {ca} CA", "-keyout", f"{ca}.key", "-out", f"{ca}.crt",
                "-addext", "basicConstraints=critical,CA:TRUE")
    (root / "extensions").write_text(
        "subjectAltName=DNS:localhost\nbasicConstraints=critical,CA:FALSE\nextendedKeyUsage=serverAuth\n"
    )
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
            "-keyout", "server.key", "-out", "server.csr")
    openssl("x509", "-req", "-in", "server.csr", "-CA", "trusted.crt", "-CAkey", "trusted.key",
            "-CAcreateserial", "-days", "1", "-extfile", "extensions", "-out", "server.crt")
    (root / "server.key").chmod(0o600)


def exercise(binary, root):
    certificates(root)
    password = secrets.token_hex(16)
    options = ("--ssl=on", "--ssl-cert-file=../server.crt", "--ssl-key-file=../server.key")

    def client(port, *, host="localhost", ca="trusted", mode="verify-full"):
        return psycopg.connect(host=host, hostaddr="127.0.0.1", port=port, user="root",
                               dbname="test", sslmode=mode, sslrootcert=str(root / f"{ca}.crt"),
                               password=password, connect_timeout=5, autocommit=True)

    def rejects(port, expected, **kwargs):
        try:
            client(port, **kwargs).close()
        except psycopg.OperationalError as exc:
            assert expected in str(exc), str(exc)
        else:
            raise AssertionError(f"connection succeeded unexpectedly with {kwargs}")

    def invalid(label, flags, message):
        work = root / label
        result = subprocess.run([*server_command(binary, work), *flags], cwd=work,
                                capture_output=True, text=True, timeout=10)
        assert result.returncode != 0 and message in result.stderr, result.stderr
        assert "PRIVATE KEY" not in result.stderr and password not in result.stderr

    invalid("contradiction", ("--ssl-required=on",), "ssl_required")
    invalid("absent", ("--ssl=on",), "ssl_cert_file")
    invalid("mismatch", (*options[:2], "--ssl-key-file=../other.key"), "mismatched")
    if os.name == "posix":
        (root / "server.key").chmod(0o644)
        invalid("public", options, "permissions")
        (root / "server.key").chmod(0o600)
        os.mkfifo(root / "fifo")
        invalid("pipe", (*options[:2], "--ssl-key-file=../fifo"), "regular file")

    with server(binary, root / "plain", password, root / "plain.log") as port:
        with closing(client(port, mode="disable")) as db:
            assert not db.pgconn.ssl_in_use
            assert db.execute("SHOW ssl").fetchone() == ("off",)
        rejects(port, "does not support SSL")

    with server(binary, root / "optional", password, root / "optional.log", options=options) as port:
        with closing(client(port, mode="disable")) as db, closing(client(port)) as secure:
            assert not db.pgconn.ssl_in_use and secure.pgconn.ssl_in_use
            assert secure.execute("SELECT 42").fetchone() == (42,)

    work = root / "required"
    (work / "etc").mkdir(parents=True)
    (work / "etc" / "seekdb.conf").write_text(
        'ssl=on\nssl_cert_file="../server.crt"\nssl_key_file="../server.key"\nssl_required=on\n'
    )
    with server(binary, work, password, root / "required.log", signal.SIGTERM) as port:
        rejects(port, "TLS connection required", mode="disable")
        rejects(port, "certificate verify failed", ca="other")
        rejects(port, "does not match host name", host="wrong.invalid")
        # A failed negotiation must end this connection, never resume startup.
        with socket.create_connection(("127.0.0.1", port), timeout=5) as channel:
            channel.sendall(struct.pack("!II", 8, 80877103))
            assert channel.recv(1) == b"S"
            channel.sendall(b"invalid handshake")
            try:
                while data := channel.recv(1024):
                    assert b"Authentication" not in data
            except ConnectionResetError:
                pass

        with closing(client(port)) as db:
            assert db.pgconn.ssl_in_use
            assert db.execute("SHOW ssl_required").fetchone() == ("on",)
            assert db.execute("SELECT %s::int + 1", (41,), binary=True, prepare=True).fetchone() == (42,)
            payload = secrets.token_hex(256 * 1024)
            assert db.execute("SELECT %s::text", (payload,)).fetchone() == (payload,)
            db.execute("CREATE TABLE secure_copy(n int PRIMARY KEY, v text)")
            with db.cursor().copy("COPY secure_copy FROM STDIN") as writer:
                writer.write_row((7, payload))
            with db.cursor().copy("COPY secure_copy TO STDOUT") as reader:
                assert b"".join(reader) == f"7\t{payload}\n".encode()
            try:
                db.execute("INSERT INTO secure_copy VALUES (7, 'duplicate')")
            except psycopg.errors.UniqueViolation as exc:
                assert exc.sqlstate == "23505"
            else:
                raise AssertionError("duplicate key accepted")
            assert db.execute("SELECT n FROM secure_copy").fetchall() == [(7,)]
    for log in root.glob("*.log"):
        assert password not in log.read_text() and "PRIVATE KEY" not in log.read_text()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(sys.argv[1]).resolve(), Path(directory))
    print("PostgreSQL TLS configuration, client verification, SQL, COPY and errors passed")
