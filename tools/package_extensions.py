#!/usr/bin/env python3
"""Install a new immutable Linux native package generation and emit its grants."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil

PACKAGES = ("backup", "wasm", "rpc", "replication")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("build", type=Path, help="Cargo profile directory")
    parser.add_argument("destination", type=Path)
    parser.add_argument("packages", nargs="+", choices=PACKAGES)
    args = parser.parse_args()
    if platform.system() != "Linux":
        parser.error("this package ABI currently supports Linux")
    if len(set(args.packages)) != len(args.packages):
        parser.error("duplicate package")
    if "replication" in args.packages and not {"backup", "rpc"}.issubset(args.packages):
        parser.error("replication requires backup and rpc")
    root = args.destination.resolve()
    root.mkdir(mode=0o700)
    enabled = {}
    for name in args.packages:
        filename = f"lib{name}_provider.so"
        library = root / filename
        shutil.copyfile(args.build / filename, library)
        library.chmod(0o500)
        with library.open("rb") as source:
            digest = hashlib.file_digest(source, "sha256").hexdigest()
        manifest = dict(id=name, abi=1, os="linux", arch=platform.machine(),
                        sha256=digest, requires=["backup", "rpc"] if name == "replication" else [])
        (root / f"{name}.json").write_text(json.dumps(manifest, indent=2) + "\n")
        enabled[name] = digest
    print(json.dumps(dict(root=os.fspath(root), enabled=enabled), indent=2))


if __name__ == "__main__":
    main()
