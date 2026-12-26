"""Two live PostgreSQL servers with pinned mTLS, optional scheduling and reconnect."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import time

import psycopg

from physical_packages import Deployment, check_rows, initialize, port, write_rejected


def tls(root):
    def run(*args):
        return subprocess.run(["openssl", *args], cwd=root, check=True, capture_output=True).stdout

    (root / "ca.cnf").write_text(
        "[req]\ndistinguished_name=dn\nx509_extensions=extensions\n[dn]\n"
        "[extensions]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n"
    )
    run("req", "-x509", "-config", "ca.cnf", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-keyout", "ca.key",
        "-out", "ca.pem", "-subj", "/CN=test-ca")
    address = f"127.0.0.1:{port()}"
    configs = []
    for name in ("reader", "writer"):
        run("req", "-newkey", "rsa:2048", "-nodes", "-keyout", name + ".key", "-out", name + ".csr",
            "-subj", "/CN=localhost")
        (root / "identities").write_text("subjectAltName=DNS:localhost\n"
                                          "basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth,clientAuth\n")
        run("x509", "-req", "-in", name + ".csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
            "-days", "1", "-out", name + ".pem", "-extfile", "identities")
        run("verify", "-CAfile", "ca.pem", name + ".pem")
        cfg = dict(address=address, ca=str(root / "ca.pem"), cert=str(root / (name + ".pem")),
                   key=str(root / (name + ".key")))
        if name == "writer":
            cert = run("x509", "-in", "reader.pem", "-outform", "DER")
            cfg["peer_sha256"] = hashlib.sha256(cert).hexdigest()
        else:
            cfg["server_name"] = "localhost"
        path = root / (name + ".json")
        path.write_text(json.dumps(cfg))
        configs.append(str(path))
    return configs


def wait_until(test, message):
    deadline = time.monotonic() + 90
    while not test():
        assert time.monotonic() < deadline, message
        time.sleep(0.2)


def streaming(binary, policy, root, workflow):
    reader, writer = tls(root)
    source = Deployment(binary, root / "source", policy)
    standby = Deployment(binary, root / "standby", policy)
    serve = dict(action="source", rpc=writer)
    follow = dict(action="follow", rpc=reader, interval_ms=250)
    if workflow:
        follow["workflow"] = dict(module=str(workflow), export="delay", grant="follow_delay",
                                  sha256=hashlib.sha256(workflow.read_bytes()).hexdigest())
    with source.server(serve) as main:
        initialize(main)
        bad = root / "bad.json"
        bad.write_text(json.dumps(dict(json.loads(Path(reader).read_text()), server_name="invalid.example")))
        standby.job("seed", rpc=str(bad), fail=True)
        # Both certificates chain to this CA and permit client auth. Only
        # the designated client leaf may read the physical stream.
        wrong = json.loads(Path(reader).read_text())
        for key in ("cert", "key"):
            wrong[key] = json.loads(Path(writer).read_text())[key]
        bad.write_text(json.dumps(wrong))
        standby.job("seed", rpc=str(bad), fail=True)
        standby.job("seed", rpc=reader)
        print("wrong DNS name and unpinned client rejected, online seed passed", flush=True)
        with standby.server(follow) as replica:
            check_rows(replica, 10)
            write_rejected(replica)
            replica.execute("begin isolation level repeatable read")
            check_rows(replica, 10)
            main.execute("update events set value=17 where id=1")
            wait_until(lambda: list((standby.directory / "storage").glob("store-*/follow.json")), "no progress")
            status = next((standby.directory / "storage").glob("store-*/follow.json"))
            time.sleep(1)
            check_rows(replica, 10)
            replica.execute("commit")
            wait_until(lambda: replica.execute("select value from events where id=1").fetchone() == (17,),
                       f"no replay, see {status}")
            main.execute("create table after_seed(id int primary key)")
            main.execute("insert into after_seed values(42)")
            wait_until(lambda: replica.execute("select count(*) from pg_class where relname='after_seed'").fetchone() == (1,),
                       "catalog changes not replayed")
            wait_until(lambda: replica.execute("select * from after_seed").fetchall() == [(42,)], "row replay")
            write_rejected(replica)
            print("SQL snapshots, new DDL, commit visibility and read-only fence passed", flush=True)

    # A follower can serve its verified local prefix while the primary is away.
    with standby.server(follow) as replica:
        check_rows(replica, 17)
        wait_until(lambda: json.loads(status.read_text())["error"], "missing disconnect diagnostic")
        disconnected = json.loads(status.read_text())
        with source.server(serve) as main:
            main.execute("update events set value=21 where id=1")
            wait_until(lambda: replica.execute("select value from events where id=1").fetchone() == (21,),
                       "no replay after reconnect")
            # SQL visibility precedes publication of the diagnostic file.
            def published():
                track = json.loads(status.read_text())
                return (track["durable_lsn"] == track["applied_lsn"] > disconnected["durable_lsn"]
                        and track["error"] is None)
            wait_until(published, "progress did not advance after reconnect")
            main.execute("create unlogged table local_only(i int primary key)")
            main.execute("insert into local_only values(567)")
            main.execute("update events set value=22 where id=1")
            wait_until(lambda: replica.execute("select value from events where id=1").fetchone() == (22,),
                       "post-DDL commit not visible")
            for query in ("select * from local_only", "select i from local_only where i=567"):
                try:
                    replica.execute(query)
                except psycopg.Error as exc:
                    assert exc.sqlstate == "0A000", exc
                else:
                    raise AssertionError("standby exposed an unlogged relation created after seeding")
            check_rows(replica, 22)
            print("unlogged reads blocked while logged tables remain visible", flush=True)
    print("restart, disconnected reads, durable reconnect and catch-up passed", flush=True)


def archive(binary, policy, root):
    directory = root / "archives"
    catalog = directory / "catalog.json"
    source = Deployment(binary, root / "archiver", policy)
    with source.server(dict(action="continuous_archive", directory=str(directory), interval_ms=200)) as db:
        wait_until(catalog.exists, "missing base")
        initialize(db)
        wait_until(lambda: len(json.loads(catalog.read_text())) > 1, "no archive")
        # An in-flight range may predate the first commit. Wait for one
        # more publication before stopping the archiver.
        for key in (1, 2):
            previous = len(json.loads(catalog.read_text()))
            db.execute("update events set value=24 where id=%s", (key,))
            wait_until(lambda: len(json.loads(catalog.read_text())) > previous, "archive stalled")
    rows = json.loads(catalog.read_text())
    restored = Deployment(binary, root / "archived", policy)
    base = str(directory / rows[0][0])
    archives = [str(directory / row[0]) for row in rows[1:]]
    assert "missing range" in restored.job("restore", base=base, archives=archives[1:], fail=True)
    restored.job("restore", base=base, archives=archives)
    with restored.server() as db:
        check_rows(db, 24)
    print("online base, continuous archive and independent restore passed", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("policy", type=Path)
    parser.add_argument("--workflow", type=Path)
    parser.add_argument("--only", choices=["streaming", "archive"])
    options = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        args = options.binary.resolve(), options.policy.resolve(), Path(work)
        if options.only != "archive":
            streaming(*args, options.workflow and options.workflow.resolve())
        if options.only != "streaming":
            archive(*args)
