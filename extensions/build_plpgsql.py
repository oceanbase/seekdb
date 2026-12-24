"""Build the PL/pgSQL component independently of the server workspace."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess

HERE = Path(__file__).resolve().parent


def install(root, offline=False, with_math=False):
    target = Path(os.environ.get("WASM_GUEST_TARGET_DIR", HERE / "target")).resolve()
    env = dict(os.environ, CARGO_PROFILE_RELEASE_OPT_LEVEL="3",
               CARGO_PROFILE_RELEASE_LTO="fat", CARGO_PROFILE_RELEASE_CODEGEN_UNITS="1",
               CARGO_PROFILE_RELEASE_STRIP="true")
    for key in ("CARGO_BUILD_BUILD_DIR", "CARGO_ENCODED_RUSTFLAGS", "RUSTFLAGS"):
        env.pop(key, None)
    command = ["cargo", "build", "--locked", "--release", "--target", "wasm32-wasip2",
               "--target-dir", str(target), "--package", "plpgsql-component",
               "--message-format=json-render-diagnostics"]
    if with_math:
        command.extend(["--package", "math-component"])
    if offline:
        command.append("--offline")
    # Keep guest artifacts out of the server Cargo JSON stream.
    records = subprocess.check_output(command, cwd=HERE, env=env)
    package = root / "plpgsql"
    package.mkdir(parents=True, exist_ok=True)
    for source in (HERE / "plpgsql/plpgsql.control", HERE / "plpgsql/plpgsql--1.0.sql",
                   target / "wasm32-wasip2/release/plpgsql.wasm"):
        shutil.copyfile(source, package / source.name)
    if with_math:
        math = root / "math"
        math.mkdir(exist_ok=True)
        for name in ("math.control", "math--1.0.sql"):
            shutil.copyfile(HERE / "math" / name, math / name)
        shutil.copyfile(target / "wasm32-wasip2/release/math_component.wasm", math / "math.wasm")
    return records


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--with-math", action="store_true")
    parser.add_argument("--offline", action="store_true")
    install(**vars(parser.parse_args()))
