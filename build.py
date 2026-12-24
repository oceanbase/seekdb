#!/usr/bin/env python3
"""Prepare dependencies, check Rust architecture, or build the server with Cargo."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import suppress
from datetime import datetime, timezone
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import time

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
    prefix = "CARGO_PROFILE_" + profile.upper().replace("-", "_") + "_"
    default_opt = "0" if profile in ("dev", "debug", "test") else "3"
    if os.environ.get(prefix + "OPT_LEVEL", default_opt) == "0":
        return "Debug"
    debug = os.environ.get(prefix + "DEBUG", "true")
    return "Release" if debug in ("0", "false", "none") else "RelWithDebInfo"


def build_target(target):
    target = target or os.environ.get("CARGO_BUILD_TARGET")
    if target and target != "host-tuple":
        return target
    rustc = os.environ.get("RUSTC") or "rustc"
    return subprocess.check_output([rustc, "--print", "host-tuple"], cwd=ROOT, text=True).strip()


def build_options(arguments):
    parser = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    parser.add_argument("-r", "--release", dest="profile", action="store_const", const="release")
    parser.add_argument("--profile")
    parser.add_argument("--target", default=os.environ.get("CARGO_BUILD_TARGET"))
    parser.add_argument("--target-dir", default=os.environ.get("CARGO_TARGET_DIR", "target"))
    return parser.parse_known_args(arguments)[0]


def build_metadata(arguments):
    options = build_options(arguments)

    version = os.environ.get("PACKAGE_VERSION")
    if version and not re.fullmatch(r"[0-9a-zA-Z.+~_]+", version):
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
        "BUILD_REVISION": "1-" + revision,
        "BUILD_BRANCH": branch or ("HEAD" if revision != "unknown" else "unknown"),
        "BUILD_TIME": f"{now:%b} {now.day:2d} {now:%Y %H:%M:%S}",
        "BUILD_FLAGS": build_flags(options.profile or "dev"),
        "BUILD_INFO": build_target(options.target),
    }


def run_arch_check(*, install=False, offline=False, capture=False):
    environment = os.environ.copy()
    # The checker runs on the build host, even when the server is cross-compiled.
    environment.pop("CARGO_BUILD_TARGET", None)
    if offline:
        environment["CARGO_NET_OFFLINE"] = "true"
    # A custom Cargo build directory must not put both concurrent jobs under one lock.
    target = ROOT / environment.get("CARGO_TARGET_DIR", "target") / "arch"
    environment["CARGO_BUILD_BUILD_DIR"] = str(target)
    command = [
        "cargo", "run", "--quiet", "--locked", "--manifest-path",
        "tools/arch/Cargo.toml", "--target-dir", str(target),
    ]
    if install:
        command.extend(["--", "--init"])
    elif capture:
        command.extend(["--", "--quiet"])
    return subprocess.run(command, cwd=ROOT, env=environment,
                          stdout=subprocess.PIPE if capture else None,
                          stderr=subprocess.STDOUT if capture else None)


def cancel_server_build(build):
    if build.poll() is not None:
        return False
    # Cargo may still have rustc, linker and build-script children.
    if os.name == "nt":
        subprocess.run(["taskkill", "/T", "/F", "/PID", str(build.pid)], stdout=subprocess.DEVNULL)
        if build.poll() is None:
            build.kill()
        return True

    try:
        os.killpg(build.pid, signal.SIGTERM)
    except ProcessLookupError:
        return False
    with suppress(subprocess.TimeoutExpired):
        build.wait(timeout=5)
    # A child can ignore SIGTERM and outlive Cargo, even when wait() succeeded.
    with suppress(ProcessLookupError):
        os.killpg(build.pid, signal.SIGKILL)
    return True


def build_server(options):
    command = ["cargo", "build", "--locked", "-p", "server", "--bin", "seekdb", *options]
    if "--help" in options or "-h" in options:
        return subprocess.run(command, cwd=ROOT).returncode

    def collect_build(build):
        # Leave progress on stderr live, but hold back the artifact list until the check passes.
        output, _ = build.communicate()
        return output, time.monotonic() - started

    environment = {**os.environ, **build_metadata(options)}
    offline = "--offline" in options or "--frozen" in options
    print("Building seekdb and checking architecture in parallel", file=sys.stderr, flush=True)
    started = time.monotonic()
    with ThreadPoolExecutor(max_workers=1) as pool, subprocess.Popen(
        command, cwd=ROOT, env=environment, stdout=subprocess.PIPE, start_new_session=os.name != "nt"
    ) as build:
        try:
            compiling = pool.submit(collect_build, build)
            check = run_arch_check(offline=offline, capture=True)
            check_time = time.monotonic() - started
            cancelled = check.returncode != 0 and cancel_server_build(build)
            output, build_time = compiling.result()
        except BaseException:
            cancel_server_build(build)
            raise

    if cancelled:
        status = "CANCELLED"
    else:
        status = "FAIL" if build.returncode else "PASS"
        # Preserve compiler diagnostics in JSON mode even when both tasks fail.
        if build.returncode or not check.returncode:
            sys.stdout.buffer.write(output)
            sys.stdout.flush()
    print(f"[{status}] build seekdb {build_time:.1f}s", file=sys.stderr)
    print(f"[{'FAIL' if check.returncode else 'PASS'}] check-arch   {check_time:.1f}s", file=sys.stderr)
    if check.returncode:
        print(file=sys.stderr, flush=True)
        sys.stderr.buffer.write(check.stdout)
    if build.returncode or check.returncode:
        print("BUILD FAILED", file=sys.stderr)
    return check.returncode if cancelled else build.returncode or check.returncode


def main(arguments):
    parser = argparse.ArgumentParser(
        description=__doc__,
        usage="%(prog)s {init,check-arch,build} [options]",
        epilog="Use build --minimal for the server alone, build --release for daily builds or build --profile dist for packaging.",
    )
    parser.add_argument("command", choices=["init", "check-arch", "build"],
                        help="initialize the toolchain, verify crate boundaries, or build seekdb")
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
        status = subprocess.run([*args, *arguments[1:]], cwd=ROOT).returncode
        if status or len(arguments) > 1:
            return status
        return run_arch_check(install=True).returncode
    if command == "check-arch":
        parser = argparse.ArgumentParser(prog="build.py check-arch", description="Check Rust dependencies and public APIs.")
        parser.add_argument("--offline", action="store_true", help="use the local Cargo cache")
        return run_arch_check(offline=parser.parse_args(arguments[1:]).offline).returncode

    options = arguments[2:] if arguments[1:2] == ["seekdb"] else arguments[1:]
    minimal = "--minimal" in options
    if minimal:
        options.remove("--minimal")
        # A previous standard build may already have staged a plugin here.
        if not any(arg == "--target-dir" or arg.startswith("--target-dir=") for arg in options):
            options.extend(["--target-dir", str(Path(build_options(options).target_dir) / "minimal")])
    status = build_server(options)
    if not status and not minimal:
        from extensions.build_plpgsql import install
        args = build_options(options)
        directory = ROOT / args.target_dir
        if args.target:
            directory /= args.target
        output = directory / ("debug" if args.profile in (None, "dev") else args.profile)
        records = install(output / "plugins", offline="--offline" in options or "--frozen" in options)
        if args.profile == "dist":
            (output / "plpgsql.cargo.jsonl").write_bytes(records)
    return status


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
