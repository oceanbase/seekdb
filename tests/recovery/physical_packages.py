"""Run the same Rust executable with local packages, damaged input and role changes."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import tempfile
import time

import psycopg


def port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class Deployment:
    def __init__(self, binary, directory, policy=None):
        self.binary = str(binary)
        self.directory = directory
        directory.mkdir(exist_ok=True)
        self.env = os.environ.copy()
        self.env.pop("SEEKDB_ROOT_PASSWORD", None)
        self.env.pop("SEEKDB_PACKAGES", None)
        self.env.pop("SEEKDB_PLUGIN_DIR", None)
        if policy:
            self.env["SEEKDB_PACKAGES"] = str(policy)

    def command(self, job):
        args = [self.binary, "--data-directory=storage"]
        if job:
            (self.directory / "job.json").write_text(json.dumps(job))
            args += ["--recovery", "job.json"]
        return args

    def job(self, action, fail=False, **kwargs):
        args = self.command(dict(action=action, **kwargs) if action else None)
        out = subprocess.run(args, cwd=self.directory, env=self.env, capture_output=True, timeout=90)
        if fail:
            assert out.returncode > 0, out
            return out.stderr.decode()
        assert out.returncode == 0, (action, out.stderr.decode())
        return json.loads(out.stdout)

    @contextmanager
    def server(self, job=None, kill=False):
        address = port()
        args = self.command(job) + [f"--port={address}"]
        with (self.directory / "stderr").open("w+") as log:
            proc = subprocess.Popen(args, cwd=self.directory, env=self.env, stderr=log)
            try:
                deadline = time.monotonic() + 90
                while b"listening on " not in (self.directory / "stderr").read_bytes():
                    assert proc.poll() is None and time.monotonic() < deadline, (self.directory / "stderr").read_text()
                    time.sleep(0.05)
                with psycopg.connect(host="127.0.0.1", port=address, user="root", dbname="test",
                                      sslmode="disable", autocommit=True, prepare_threshold=None,
                                      connect_timeout=30) as db:
                    yield db
            finally:
                if proc.poll() is None:
                    proc.send_signal(signal.SIGKILL if kill else signal.SIGTERM)
                    try:
                        proc.wait(timeout=40)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
                        raise
                assert proc.returncode == (-signal.SIGKILL if kill else 0), (self.directory / "stderr").read_text()


def write_rejected(db):
    for sql in ("update events set value=90", "create table forbidden (i int)", "select nextval('ids')"):
        try:
            db.execute(sql)
        except psycopg.Error as exc:
            assert exc.sqlstate == "25006", (sql, exc)
        else:
            raise AssertionError(f"standby accepted {sql}")


def check_rows(db, value):
    assert db.execute("select value from events where id=1").fetchall() == [(value,)]
    assert db.execute("select count(*) from events").fetchone() == (2,)


def initialize(db):
    db.execute("create sequence ids")
    db.execute("create table events(id int primary key, value int)")
    db.execute("insert into events values(1, 10),(2, 20)")
    db.execute("create index by_value on events(value)")
    db.execute("begin")
    db.execute("create table rolled_back(k int)")
    db.execute("update events set value=-1")
    db.execute("rollback")


def local(binary, policy, root):
    writer = Deployment(binary, root / "source", policy)
    with writer.server(kill=True) as db:
        initialize(db)
    base, wal = root / "base", root / "wal"
    initial = writer.job("backup", destination=str(base))
    print("base", initial["cut"]["position"], flush=True)
    with writer.server() as db:
        db.execute("update events set value=11 where id=1")
    mid = writer.job("status")["cut"]
    with writer.server() as db:
        db.execute("update events set value=12 where id=1")
    end = writer.job("archive", destination=str(wal), **{"from": initial["cut"]})
    print("archive", end["cut"]["position"], flush=True)

    clone = Deployment(binary, root / "clone", policy)
    bad = root / "damaged"
    shutil.copytree(base, bad)
    with (bad / "data").open("r+b") as file:
        file.truncate(37)
    assert "damaged" in clone.job("restore", base=str(bad), fail=True)
    assert "incomplete" in clone.job(None, fail=True)
    clone.job("restore", base=str(base), archives=[str(wal)], target=mid["position"][2], following=False)
    assert "empty" in clone.job("restore", base=str(base), fail=True)
    for _ in range(2):
        with clone.server() as db:
            check_rows(db, 11)
    print("bounded restore and retry passed", flush=True)
    follower = Deployment(binary, root / "follower", policy)
    info = follower.job("restore", base=str(base), following=True)
    plain = Deployment(binary, follower.directory)
    with plain.server() as db:
        check_rows(db, 10)
        write_rejected(db)
    proof = root / "fence"
    # Fail proof publication after the old writer has durably fenced.
    proof.write_bytes(b"occupied")
    final = root / "last"
    writer.job("fence", successor=info["instance"], proof=str(proof), fail=True,
               final_archive=[str(final), info["cut"]])
    assert proof.read_bytes() == b"occupied"
    assert "forbids" in writer.job(None, fail=True)
    proof.unlink()
    writer.job("fence", successor=info["instance"], proof=str(proof))
    assert "forbids" in writer.job(None, fail=True)
    assert "handoff" in follower.job("promote", proof=str(proof), fail=True)
    applied = follower.job("apply", archive=str(final))
    assert applied["cut"] == end["cut"]
    assert "divergent" in follower.job("apply", archive=str(wal), fail=True)
    other = Deployment(binary, root / "other", policy)
    other_cut = other.job("restore", base=str(base), archives=[str(wal)], following=True)
    assert other_cut["cut"] == applied["cut"]
    assert "handoff" in other.job("promote", proof=str(proof), fail=True)
    record = other.directory / "storage" / "instance.control"
    raw = bytearray(record.read_bytes())
    raw[-1] ^= 1
    record.write_bytes(raw)
    assert "corrupt control" in other.job(None, fail=True)
    record.unlink()
    assert "missing role" in other.job(None, fail=True)
    print("wrong successor and damaged or absent role rejected", flush=True)
    fake = json.loads(proof.read_text())
    fake["signature"][0] ^= 1
    forged = root / "forged"
    forged.write_text(json.dumps(fake))
    assert "unverified" in follower.job("promote", proof=str(forged), fail=True)
    with plain.server() as db:
        check_rows(db, 12)
        write_rejected(db)
    follower.job("promote", proof=str(proof))
    with plain.server() as db:
        check_rows(db, 12)
        db.execute("update events set value=13 where id=1")
    with plain.server() as db:
        check_rows(db, 13)
    assert "forbids" in writer.job(None, fail=True)
    print("read fence, rejected stale and forged proofs, promotion and restart passed", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("policy", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        local(args.binary.resolve(), args.policy.resolve(), Path(work))
