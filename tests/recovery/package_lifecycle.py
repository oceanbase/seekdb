"""Check native provider negotiation, missing providers and SQL component integrity."""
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
    local = root / "native"
    local.mkdir()
    library = package / "libwasm_provider.so"
    manifest = json.loads((package / "wasm.json").read_text())
    shutil.copyfile(library, local / library.name)
    digest = spec["enabled"]["wasm"]
    test_policy.write_text(json.dumps({"root": str(local), "enabled": {"wasm": digest}}))
    for change in ({"abi": 9}, {"arch": "unknown"}, {"requires": ["unauthorized"]}):
        (local / "wasm.json").write_text(json.dumps(dict(manifest, **change)))
        assert "incompatible" in service.job(None, fail=True)
    (local / "wasm.json").write_text(json.dumps(dict(manifest, sha256="0" * 64)))
    test_policy.write_text(json.dumps({"root": str(local), "enabled": {"wasm": "0" * 64}}))
    assert "digest mismatch" in service.job(None, fail=True)
    assert not (service.directory / "storage").exists()
    print("denied incompatible, unauthorized and unpinned packages")
    test_policy.write_text(json.dumps({"root": str(package), "enabled": {"wasm": digest}}))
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
    test_policy.write_text(json.dumps({"root": str(package), "enabled": {}}))
    with service.server() as db:
        assert db.execute("select 42").fetchone() == (42,)
        try:
            db.execute("select wasm_add(1.0,2.0)")
        except psycopg.Error as exc:
            assert "provider is disabled" in str(exc), exc
        else:
            raise AssertionError("ungranted Wasm execution")
    test_policy.write_text(json.dumps(spec))
    with service.server() as db:
        assert db.execute("select wasm_add(1.0,2.0)").fetchone() == (3.0,)
    print("SQL Wasm enabled, changed guest rejected, disabled and re-enabled on one binary")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("policy", type=Path)
    parser.add_argument("guests", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        run(args.binary.resolve(), args.policy.resolve(), args.guests.resolve(), Path(work))
