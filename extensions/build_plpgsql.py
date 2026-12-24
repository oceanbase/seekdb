"""Build the PL/pgSQL component independently of the server workspace."""
import os
from pathlib import Path
import shutil
import subprocess
import sys

HERE = Path(__file__).resolve().parent


def install(root, offline=False):
    target = Path(os.environ.get("WASM_GUEST_TARGET_DIR", HERE / "target")).resolve()
    env = dict(os.environ, CARGO_PROFILE_RELEASE_OPT_LEVEL="s", CARGO_PROFILE_RELEASE_STRIP="true")
    for key in ("CARGO_BUILD_BUILD_DIR", "CARGO_ENCODED_RUSTFLAGS", "RUSTFLAGS"):
        env.pop(key, None)
    command = ["cargo", "build", "--locked", "--release", "--target", "wasm32-wasip2",
               "--target-dir", str(target), "--package", "plpgsql-component",
               "--message-format=json-render-diagnostics"]
    if offline:
        command.append("--offline")
    # Keep guest artifacts out of the server Cargo JSON stream.
    records = subprocess.check_output(command, cwd=HERE, env=env)
    package = root / "plpgsql"
    package.mkdir(parents=True, exist_ok=True)
    for source in (HERE / "plpgsql/plpgsql.control", HERE / "plpgsql/plpgsql--1.0.sql",
                   target / "wasm32-wasip2/release/plpgsql.wasm"):
        shutil.copyfile(source, package / source.name)
    return records


if __name__ == "__main__":
    install(Path(sys.argv[1]))
