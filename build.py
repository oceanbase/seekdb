#!/usr/bin/env python3
"""Prepare dependencies or build the Rust server with Cargo."""

import argparse
from datetime import datetime, timezone
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parent


def git(*args):
    if not (ROOT / ".git").exists():
        return None
    try:
        return subprocess.check_output(
            ["git", *args], cwd=ROOT, text=True, stderr=subprocess.DEVNULL
        ).strip()
    except (FileNotFoundError, subprocess.CalledProcessError):
        return None


def build_flags(profile):
    # The workspace enables debug info in release and its inherited ci profile.
    prefix = "CARGO_PROFILE_" + profile.upper().replace("-", "_") + "_"
    opt_level = os.environ.get(prefix + "OPT_LEVEL")
    if opt_level == "0" or (opt_level is None and profile in ("dev", "test")):
        return "Debug"
    debug = os.environ.get(prefix + "DEBUG", "true")
    return "Release" if debug in ("0", "false", "none") else "RelWithDebInfo"


def build_target(target):
    target = target or os.environ.get("CARGO_BUILD_TARGET")
    if target and target != "host-tuple":
        return target
    rustc = os.environ.get("RUSTC") or "rustc"
    return subprocess.check_output([rustc, "--print", "host-tuple"], cwd=ROOT, text=True).strip()


def build_metadata(arguments):
    parser = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    parser.add_argument("-r", "--release", dest="profile", action="store_const", const="release")
    parser.add_argument("--profile")
    parser.add_argument("--target")
    options, _ = parser.parse_known_args(arguments)

    version = os.environ.get("PACKAGE_VERSION") or (ROOT / "VERSION").read_text().strip()
    if not re.fullmatch(r"[0-9a-zA-Z.+~_]+", version):
        raise ValueError("invalid release version")
    revision = git("rev-parse", "--verify", "HEAD") or "unknown"
    branch = git("symbolic-ref", "--short", "-q", "HEAD") or os.environ.get("GITHUB_REF_NAME")
    epoch = os.environ.get("SOURCE_DATE_EPOCH")
    if epoch is None:
        now = datetime.now(timezone.utc)
    else:
        try:
            now = datetime.fromtimestamp(int(epoch), timezone.utc)
        except (ValueError, OverflowError, OSError) as error:
            raise ValueError("invalid SOURCE_DATE_EPOCH") from error
    return {
        "PRODUCT_VERSION": version,
        "BUILD_REVISION": "1-" + revision,
        "BUILD_BRANCH": branch or ("HEAD" if revision != "unknown" else "unknown"),
        "BUILD_TIME": f"{now:%b} {now.day:2d} {now:%Y %H:%M:%S}",
        "BUILD_FLAGS": build_flags(options.profile or "dev"),
        "BUILD_INFO": build_target(options.target),
    }


def main(arguments):
    parser = argparse.ArgumentParser(
        description=__doc__,
        usage="%(prog)s {init,build} [options]",
        epilog="Run ./build.py build --release to build target/release/seekdb.",
    )
    parser.add_argument("command", choices=["init", "build"],
                        help="forward options to the dependency installer or cargo build")
    if not arguments:
        parser.print_help()
        return 0
    command = parser.parse_args(arguments[:1]).command
    if os.environ.get("GITHUB_ACTIONS") != "true":
        os.environ.setdefault("RUSTUP_DIST_SERVER", "https://rsproxy.cn")
        os.environ.setdefault("RUSTUP_UPDATE_ROOT", "https://rsproxy.cn/rustup")
    cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
    cargo_bin = str((cargo_home / "bin").expanduser().resolve())
    path = os.environ.get("PATH", os.defpath)
    if cargo_bin not in path.split(os.pathsep):
        os.environ["PATH"] = cargo_bin + os.pathsep + path

    if command == "init":
        args = [sys.executable, str(ROOT / "deps/init/prepare.py")]
    else:
        os.environ.update(build_metadata(arguments[1:]))
        args = ["cargo", "build", "--locked", "-p", "server", "--bin", "seekdb"]
    return subprocess.run([*args, *arguments[1:]], cwd=ROOT).returncode


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
