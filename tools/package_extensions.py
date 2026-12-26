#!/usr/bin/env python3
"""Install a new generation of explicitly granted Wasm recovery components."""
import argparse
import hashlib
import json
from pathlib import Path

PACKAGES = ("backup", "replication")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("build", type=Path, help="wasm32-wasip2 profile directory")
    parser.add_argument("destination", type=Path)
    parser.add_argument("packages", nargs="+", choices=PACKAGES)
    args = parser.parse_args()
    if len(set(args.packages)) != len(args.packages):
        parser.error("duplicate package")

    components = {}
    for name in args.packages:
        with (args.build / f"{name}.wasm").open("rb") as source:
            data = source.read((8 << 20) + 1)
        if len(data) > 8 << 20 or not data.startswith(b"\0asm\x0d\0\x01\0"):
            parser.error(f"expected a Wasm component up to 8 MiB for {name}")
        components[name] = data

    root = args.destination.resolve()
    root.mkdir(mode=0o700)
    enabled = {}
    for name, data in components.items():
        path = root / f"{name}.wasm"
        path.write_bytes(data)
        path.chmod(0o400)
        enabled[name] = hashlib.sha256(data).hexdigest()
    print(json.dumps(dict(root=str(root), enabled=enabled), indent=2))


if __name__ == "__main__":
    main()
