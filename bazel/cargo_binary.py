"""Run Cargo on the source workspace and export the selected binary."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def build(manifest, cargo, rustc, target, profile, line_tables_only, binary, messages):
    environment = dict(os.environ)
    progress_path = environment.pop("SEEKDB_CARGO_INVOCATION", None)
    if not progress_path:
        raise RuntimeError("Build the service with ./build.py build seekdb")
    manifest = Path(manifest).resolve(strict=True)
    binary = Path(binary).absolute()
    messages = Path(messages).absolute()
    cache = binary.parent / ".cargo-target"
    environment["RUSTC"] = str(Path(rustc).resolve(strict=True))
    if line_tables_only == "yes":
        environment[f"CARGO_PROFILE_{profile.upper()}_DEBUG"] = "line-tables-only"
    command = [
        str(Path(cargo).resolve(strict=True)),
        "build", "--locked", "--bin", "seekdb",
        "--target", target, "--profile", profile, "--target-dir", str(cache),
        "--message-format=json-render-diagnostics",
    ]
    if jobs := environment.pop("SEEKDB_CARGO_JOBS", None):
        command.extend(["--jobs", jobs])

    server_manifest = manifest.parent / "rust/service/server/Cargo.toml"
    with tempfile.TemporaryFile(mode="w+", encoding="utf-8") as output:
        with open(progress_path, "wb") as progress:
            subprocess.run(
                command, cwd=manifest.parent, env=environment,
                stdout=output, stderr=progress, check=True,
            )
        output.seek(0)
        with messages.open("w", encoding="utf-8") as published:
            found = False
            for line in output:
                message = json.loads(line)
                if (message["reason"] == "compiler-artifact"
                        and Path(message["manifest_path"]) == server_manifest
                        and message["target"]["name"] == "seekdb" and message["executable"]):
                    shutil.copyfile(message["executable"], binary)
                    binary.chmod(0o755)
                    message["executable"] = str(binary)
                    line = json.dumps(message) + "\n"
                    found = True
                published.write(line)
    if not found:
        raise RuntimeError("Cargo did not produce the seekdb executable")


if __name__ == "__main__":
    try:
        build(*sys.argv[1:])
    except subprocess.CalledProcessError as error:
        sys.exit(error.returncode)
