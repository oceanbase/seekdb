#!/usr/bin/env python3
"""Package the Rust service and the notices from its Cargo build."""

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import platform
import re
import shutil
import tempfile

import binary_distribution
import debug_symbols

ROOT = Path(__file__).resolve().parents[1]
SERVER = ROOT / "rust/server/Cargo.toml"
REGISTRY_PACKAGE = re.compile(r"registry\+.+#([a-zA-Z0-9_-]+)@([a-zA-Z0-9.+-]+)")
LICENSE_PREFIXES = ("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE", "UNLICENSE")


def build_artifacts(messages, *, require_dist=False):
    binary = None
    packages = {}
    succeeded = False
    with messages.open(encoding="utf-8") as stream:
        for line in stream:
            record = json.loads(line)
            if record["reason"] == "build-finished":
                succeeded = record["success"]
            if record["reason"] != "compiler-artifact":
                continue
            manifest = Path(record["manifest_path"]).resolve(strict=True)
            package_id = record["package_id"]
            package = REGISTRY_PACKAGE.fullmatch(package_id)
            if package:
                name, version = package.groups()
                if name in {"cxx", "cxx-build", "cxxbridge-macro", "cxxbridge-flags", "link-cplusplus", "seekdb-rust"}:
                    raise ValueError("C++ dependency in the native server build: " + package_id)
                packages[(name, version)] = manifest.parent
            elif ROOT / "rust" not in manifest.parents or manifest.parent.name == "seekdb-rust":
                raise ValueError("unexpected package in the native server build: " + package_id)
            if manifest == SERVER and record["target"]["name"] == "seekdb" and record["executable"]:
                profile = record["profile"]
                if profile["opt_level"] == "0" or profile["test"]:
                    raise ValueError("an optimized build of the seekdb executable is required")
                binary = Path(record["executable"]).resolve(strict=True)
                # Cargo reports the settings but omits the profile name from its JSON.
                if require_dist and (binary.parent.name != "dist" or profile["debuginfo"] != 2):
                    raise ValueError("build with --profile dist and full debug information before packaging")
                server_version = package_id.rsplit("#", 1)[-1].rsplit("@", 1)[-1]
    if not succeeded or binary is None or not packages:
        raise ValueError("the Cargo log must record a successful seekdb build")
    return binary, packages, server_version


def stage_notices(destination, packages):
    lines = ["# Third-party components", "",
             "Cargo packages reported by the release build, including build dependencies.", "",
             "| Package | Version | License and notice files |",
             "| --- | --- | --- |"]
    for (name, version), source in sorted(packages.items()):
        target = destination / "licenses" / (name + "-" + version)
        notices = sorted(path for path in source.iterdir()
                         if path.is_file() and path.name.upper().startswith(LICENSE_PREFIXES))
        # Both 3.6.2 crates ship from 3263b3380ef7. The proc macro crate
        # lives under src/proc_macros and omits the repository root license.
        if not notices and (name, version) == ("lazy-regex-proc_macros", "3.6.2"):
            parent = packages.get(("lazy-regex", version))
            if parent and (parent / "LICENSE").is_file():
                notices = [parent / "LICENSE"]
        # Some Bytecode Alliance workspace crates omit the repository-level
        # license. Use the matching text from the locked Wasmtime distribution
        # only when the published manifest explicitly offers that license.
        if not notices and name.startswith(("cranelift-", "pulley-", "wasm", "wit-")):
            parent = packages.get(("wasmtime", "38.0.4"))
            manifest = (source / "Cargo.toml").read_text(encoding="utf-8")
            if parent and re.search(r'^license = "Apache-2.0 WITH LLVM-exception(?: OR Apache-2.0 OR MIT)?"$',
                                    manifest, re.MULTILINE):
                notices = [parent / "LICENSE"]
        if not notices:
            raise ValueError("no license or notice file found for " + name + " " + version)
        target.mkdir(parents=True)
        links = []
        for path in notices:
            shutil.copyfile(path, target / path.name)
            relative = (target / path.name).relative_to(destination).as_posix()
            links.append(f"[{path.name}]({relative})")
        lines.append(f"| {name} | {version} | {', '.join(links)} |")
    std = ROOT / "licenses/rust-standard-library"
    std_notices = destination / "licenses/rust-standard-library"
    shutil.copytree(std, std_notices, ignore=shutil.ignore_patterns("METADATA.json"))
    lines.extend(["", "Rust standard library and toolchain notices are under "
                  "[licenses/rust-standard-library](licenses/rust-standard-library)."])
    (destination / "THIRD_PARTY_COMPONENTS.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    for name in ("LICENSE", "NOTICE", "Cargo.lock"):
        shutil.copyfile(ROOT / name, destination / name)


def export(messages, output, version, release, source_commit):
    layout = {"Linux": "linux", "Darwin": "macos"}.get(platform.system())
    if layout is None:
        raise ValueError("native server archives are built on Linux or macOS")
    original, packages, server_version = build_artifacts(messages, require_dist=True)
    version = version or server_version
    if not re.fullmatch(r"[0-9a-zA-Z.+~_]+", version):
        raise ValueError("invalid release version")
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".seekdb-native-release-", dir=output) as temporary:
        work = Path(temporary)
        prefix = work / "server"
        staging = work / "archives"
        staging.mkdir()
        primary = Path("bin/seekdb")
        (prefix / "bin").mkdir(parents=True)
        executable = prefix / primary
        shutil.copyfile(original, executable)
        executable.chmod(0o755)
        metadata = binary_distribution.native_server_platform(prefix, layout)
        # The standard build placed an independently built language package
        # beside the server. Reuse those exact bytes in the archive.
        guest = original.parent / "plugins/plpgsql"
        for filename in binary_distribution.LANGUAGE_FILES:
            source = guest / filename
            destination = prefix / "bin/plugins/plpgsql" / filename
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, destination)
        for line in (original.parent / "plpgsql.cargo.jsonl").read_bytes().splitlines():
            record = json.loads(line)
            if record["reason"] == "compiler-artifact":
                package = REGISTRY_PACKAGE.fullmatch(record["package_id"])
                if package:
                    packages[package.groups()] = Path(record["manifest_path"]).parent
        stage_notices(prefix, packages)
        shutil.copyfile(ROOT / "extensions/Cargo.lock", prefix / "extensions.Cargo.lock")
        debug = work / "debug"
        records = debug_symbols.separate(prefix, debug, layout, original, primary)
        built_at = datetime.now(timezone.utc).replace(microsecond=0)
        if primary.as_posix() not in records:
            raise ValueError("missing debug symbols for the seekdb executable")
        symbols = binary_distribution.write(
            debug, staging, version, release, source_commit, metadata,
            kind="seekdb-debug-info", built_at=built_at, announce=False, binaries=records,
        )
        archive = binary_distribution.write(
            prefix, staging, version, release, source_commit, metadata,
            built_at=built_at, announce=False, engine="rust",
            build_config="cargo-dist-locked",
            debug_info={"archive": symbols.name, "sha256": binary_distribution.digest(symbols)},
        )
        binary_distribution.load(archive, work / "verify", version)
        for file in sorted(staging.iterdir()):
            file.replace(output / file.name)
        target = output / archive.name
        print(target)
        return target


def main(arguments=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cargo-output", required=True, type=Path, help="Cargo build JSON messages")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--version")
    parser.add_argument("--source-commit", required=True)
    options = parser.parse_args(arguments)
    if not re.fullmatch(r"[0-9a-f]{40}", options.source_commit):
        parser.error("--source-commit requires the full Git commit")
    release = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    export(options.cargo_output, options.output, options.version, release, options.source_commit)


if __name__ == "__main__":
    main()
