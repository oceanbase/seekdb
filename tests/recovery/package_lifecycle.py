"""Check WIT worlds, administrator grants and SQL component integrity."""
import argparse
import json
from pathlib import Path
import shutil
import tempfile

import psycopg

from physical_packages import Deployment


def run(binary, policy, guests, root):
    spec = json.loads(policy.read_text())
    test_policy = root / "test.json"
    service = Deployment(binary, root / "db", test_policy)
    package = Path(spec["root"])
    local = root / "components"
    local.mkdir()
    # A valid component with a matching digest still cannot change worlds.
    shutil.copyfile(package / "replication.wasm", local / "backup.wasm")
    test_policy.write_text(json.dumps(dict(root=str(local), enabled={"backup": spec["enabled"]["replication"]})))
    assert "unauthorized component import" in service.job(None, fail=True)
    test_policy.write_text(json.dumps(dict(root=str(local), enabled={"backup": "0" * 64})))
    assert "digest mismatch" in service.job(None, fail=True)
    test_policy.write_text(json.dumps(dict(root=str(local), enabled={"rpc": "0" * 64})))
    assert "unknown recovery component" in service.job(None, fail=True)
    assert not (service.directory / "storage").exists()
    print("wrong world, unpinned component and unknown grant rejected")

    test_policy.write_text(json.dumps(dict(root=str(local), enabled={})))
    for action in ("source", "seed"):
        assert "missing replication component" in service.job(action, rpc="missing.json", fail=True)
    assert not (service.directory / "storage").exists()
    print("missing replication grant rejected before storage initialization and credential lookup")

    # Exercise an ordinary SQL deployment without a system policy file.
    service.env.pop("SEEKDB_PACKAGES")
    guest = root / "guest"
    shutil.copytree(guests / "math", guest / "math")
    service.env["SEEKDB_PLUGIN_DIR"] = str(guest)
    with service.server() as db:
        db.execute("create extension math")
        assert db.execute("select wasm_add(4.0,3.0), wasm_sub(4.0,2.0), wasm_in_range(2.0,1.0,3.0)").fetchone() == (7.0, 2.0, True)
        (guest / "math/math.wasm").write_bytes(b"changed")
        try:
            db.execute("select wasm_add(1.0,2.0)")
        except psycopg.Error as exc:
            assert "changed since registration" in str(exc), exc
        else:
            raise AssertionError("modified guest was executed")
    shutil.copyfile(guests / "math/math.wasm", guest / "math/math.wasm")
    service.env["SEEKDB_PACKAGES"] = str(test_policy)
    destination = root / "denied"
    assert "missing backup component" in service.job("backup", destination=str(destination), fail=True)
    assert not destination.exists()
    service.env.pop("SEEKDB_PLUGIN_DIR")
    with service.server() as db:
        assert db.execute("select 42").fetchone() == (42,)
        try:
            db.execute("select wasm_add(1.0,2.0)")
        except psycopg.Error as exc:
            assert "not available" in str(exc), exc
        else:
            raise AssertionError("ungranted Wasm execution")
    service.env["SEEKDB_PLUGIN_DIR"] = str(guest)
    test_policy.write_text(json.dumps(spec))
    with service.server() as db:
        assert db.execute("select wasm_add(1.0,2.0)").fetchone() == (3.0,)
    print("SQL Wasm independent of system grants, changed and unavailable modules rejected, rebinding passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("policy", type=Path)
    parser.add_argument("guests", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        run(args.binary.resolve(), args.policy.resolve(), args.guests.resolve(), Path(work))
