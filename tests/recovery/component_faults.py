"""Run a deliberately faulty backup component against a disposable database."""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import tempfile

from physical_packages import Deployment, check_rows, initialize, write_rejected


def run(binary, policy, fixture, root):
    component = root / "backup.wasm"
    shutil.copyfile(fixture, component)
    digest = hashlib.sha256(component.read_bytes()).hexdigest()
    faulty = root / "faulty.json"
    faulty.write_text(json.dumps(dict(root=str(root), enabled={"backup": digest})))

    owner = Deployment(binary, root / "owner", policy)
    broken = Deployment(binary, owner.directory, faulty)
    with owner.server() as db:
        initialize(db)
    base, wal = root / "base", root / "wal"
    start = owner.job("backup", destination=str(base))["cut"]
    with owner.server() as db:
        db.execute("update events set value=11 where id=1")

    for job, error, args in [("backup", "unreachable", {}), ("archive", "fuel", {"from": start})]:
        output = root / error
        message = broken.job(job, destination=str(output), fail=True, **args)
        assert error in message.lower(), message
        assert (output / "data").exists() and not (output / "manifest").exists()
    with owner.server() as db:
        check_rows(db, 11)
        db.execute("update events set value=12 where id=1")
    end = owner.job("archive", destination=str(wal), **{"from": start})["cut"]
    print("trap and fuel exhaustion after publish left no manifest, next export succeeded")

    follower = Deployment(binary, root / "standby", policy)
    broken = Deployment(binary, follower.directory, faulty)
    denied = "invalid backup capability or sequence"
    assert denied in broken.job("restore", base=str(base), archives=[str(wal)], following=True, fail=True)
    assert "incomplete" in follower.job(None, fail=True)
    follower.job("restore", base=str(base), following=True)
    assert denied in broken.job("apply", archive=str(wal), fail=True)
    assert follower.job("status")["cut"] == start
    with follower.server() as db:
        check_rows(db, 10)
        write_rejected(db)
    follower.job("apply", archive=str(wal))
    assert follower.job("status")["cut"] == end
    with follower.server() as db:
        check_rows(db, 12)
        write_rejected(db)
    print("incomplete chain and unauthorized output rejected, authorized replay succeeded")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("policy", type=Path)
    parser.add_argument("fixture", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        run(args.binary.resolve(), args.policy.resolve(), args.fixture.resolve(), Path(work).resolve())
