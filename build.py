#!/usr/bin/env python3
"""Install the pinned Bazel and keep build outputs and caches in known locations."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import urllib.parse
import urllib.request
from typing import Dict, List, Tuple


class BuildError(RuntimeError):
    """The seekdb build environment could not be prepared."""


def _check_windows_toolset() -> None:
    # Released Windows dependencies were built with MSVC 14.44; linking needs
    # the same or a newer compatible toolset.
    version = os.environ.get("VCToolsVersion", "")
    match = re.fullmatch(r"14\.(\d+)\.\d+", version)
    if match is None or int(match.group(1)) < 44:
        raise BuildError(
            "Windows builds require MSVC 14.44 or newer compatible 14.x tools; "
            "initialize the x64 developer environment with a supported toolset "
            "(found %s)" % (version or "no active MSVC toolset")
        )


def _host_platform() -> str:
    system = {"Linux": "linux", "Darwin": "darwin", "Windows": "windows"}.get(
        platform.system()
    )
    machine = platform.machine().lower()
    architecture = {
        "x86_64": "x86_64", "amd64": "x86_64",
        "aarch64": "arm64", "arm64": "arm64",
    }.get(machine)
    if not system or not architecture:
        raise BuildError("unsupported Bazel host: %s %s" % (platform.system(), machine))
    return "%s-%s%s" % (system, architecture, ".exe" if system == "windows" else "")


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _download_binary(url: str, destination: Path, checksum: str) -> Path:
    """Verify before atomic installation; use the environment's proxy settings."""
    if destination.is_file() and _sha256_file(destination) == checksum:
        return destination
    destination.parent.mkdir(parents=True, exist_ok=True)
    opener = urllib.request.build_opener()
    descriptor, temporary_name = tempfile.mkstemp(
        prefix=destination.name + ".", dir=str(destination.parent)
    )
    temporary = Path(temporary_name)
    display_url = urllib.parse.urlsplit(url)._replace(query="", fragment="").geturl()
    try:
        print("Downloading Bazel: %s" % display_url, file=sys.stderr, flush=True)
        request = urllib.request.Request(url, headers={"User-Agent": "seekdb-bazel-bootstrap/1"})
        with os.fdopen(descriptor, "wb") as output:
            with opener.open(request, timeout=30) as response:
                for chunk in iter(lambda: response.read(1024 * 1024), b""):
                    output.write(chunk)
        if _sha256_file(temporary) != checksum:
            raise BuildError("SHA256 mismatch for %s" % display_url)
        temporary.chmod(0o755)
        os.replace(str(temporary), str(destination))
        return destination
    except (OSError, ValueError) as error:
        raise BuildError("cannot download Bazel from %s: %s" % (display_url, error)) from error
    finally:
        if temporary.exists():
            temporary.unlink()


def _ensure_bazel(root: Path, cache_directory: Path, version: str) -> Path:
    manifest_path = root / "bazel" / "binaries.json"
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        host = _host_platform()
        checksum = manifest["sha256"][host]
        if manifest["version"] != version or not re.fullmatch(r"[0-9a-f]{64}", checksum):
            raise ValueError("version/checksum does not match .bazelversion")
        url = manifest["url_template"]
        if not isinstance(url, str):
            raise ValueError("url must be an HTTP or HTTPS URL")
        url = url.format(version=version, platform=host)
        source = urllib.parse.urlsplit(url)
        if source.scheme not in ("http", "https") or not source.hostname or source.fragment:
            raise ValueError("url must be an HTTP or HTTPS URL without a fragment")
    except (OSError, ValueError, KeyError, TypeError) as error:
        raise BuildError("invalid Bazel binary manifest %s: %s" % (manifest_path, error))
    filename = "bazel-%s-%s" % (version, host)
    destination = cache_directory / "binaries" / version / filename
    _reuse_legacy_binary(destination, version, filename, checksum)
    return _download_binary(url, destination, checksum)


def _reuse_legacy_binary(destination: Path, version: str, filename: str, checksum: str) -> None:
    # DEP_CACHE_DIR moved the cache away from the default location; reuse a
    # matching binary prepared there instead of downloading it again.
    if destination.is_file():
        return
    legacy = _default_cache_directory() / "binaries" / version / filename
    if not legacy.is_file() or _sha256_file(legacy) != checksum:
        return
    destination.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.link(legacy, destination)
    except OSError:
        descriptor, temporary_name = tempfile.mkstemp(
            prefix=filename + ".", dir=destination.parent
        )
        temporary = Path(temporary_name)
        try:
            shutil.copyfile(legacy, temporary)
            os.chmod(temporary, 0o755)
            os.replace(temporary, destination)
        finally:
            if temporary.exists():
                temporary.unlink()
        return
    os.chmod(destination, 0o755)


def _default_cache_directory() -> Path:
    if os.name == "nt":
        return Path(os.environ["LOCALAPPDATA"]) / "bazel"
    if sys.platform == "darwin":
        return Path.home() / "Library/Caches/bazel"
    return Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "bazel"


def _cache_directory() -> Path:
    # Pods share one DEP_CACHE_DIR over NFS; keep the launcher binary beside
    # the dependency archives so an ephemeral machine downloads it once.
    dependency_cache = os.environ.get("DEP_CACHE_DIR")
    if dependency_cache:
        return Path(dependency_cache).expanduser().resolve() / "bazel"
    return _default_cache_directory()


def _quote(value: str) -> str:
    return '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'


def _bazel_options(bazel: Path, command: str) -> Tuple[Dict[str, bool], Dict[str, bool]]:
    """Read option names and value requirements from this Bazel, without caching."""
    with tempfile.TemporaryDirectory(prefix="options.", dir=bazel.parent) as directory:
        result = subprocess.run([
            str(bazel), "--batch", "--ignore_all_rc_files", "--output_base=" + directory,
            "help", "completion",
        ], cwd=directory, stdout=subprocess.PIPE, stderr=subprocess.PIPE, encoding="utf-8")
    if result.returncode:
        raise BuildError("cannot read Bazel options: " + result.stderr.strip())
    sections = dict(re.findall(r'^BAZEL_(\w+)="([^"]*)"', result.stdout, re.MULTILINE))
    command_section = "COMMAND_" + command.upper().replace("-", "_") + "_FLAGS"
    if "STARTUP_OPTIONS" not in sections:
        raise BuildError("Bazel completion output is missing startup options")
    if command_section not in sections:
        raise BuildError("unknown Bazel command: " + command)
    return tuple({
        option.split("=", 1)[0]: "=" in option
        for option in sections[section].split()
    } for section in ("STARTUP_OPTIONS", command_section))


def _route_options(
    command: str,
    arguments: List[str],
    startup_options: Dict[str, bool],
    command_options: Dict[str, bool],
) -> Tuple[List[str], List[str], List[str]]:
    """Move startup options before the command, keeping option values together."""
    startup, forwarded = [], [command]
    jobs, remote_executor, remote_config = "", "", False
    takes_value = {**command_options, **startup_options}
    remaining = iter(arguments)
    for argument in remaining:
        if argument == "--":
            forwarded.extend([argument, *remaining])
            break
        if argument.startswith("-o") and not argument.startswith("--"):
            suffix = argument[3:] if argument.startswith("-o=") else argument[2:]
            argument = "--output_base" + ("=" + suffix if argument[2:] else "")
        elif argument == "-j" or re.fullmatch(r"-j[0-9]+", argument):
            argument = "--jobs" + ("=" + argument[2:] if argument[2:] else "")
        name, equals, value = argument.partition("=")
        group = [argument]
        if takes_value.get(name) and not equals:
            try:
                value = next(remaining)
            except StopIteration:
                raise BuildError(name + " requires a value") from None
            group.append(value)
        if name in startup_options:
            startup.extend([name + "=" + value] if takes_value[name] else group)
        else:
            forwarded.extend(group)
            if name == "--jobs":
                jobs = value
            elif name == "--remote_executor":
                remote_executor = value
            elif name == "--config" and value == "remote":
                remote_config = True
    defaults = []
    if (
        command in ("build", "test", "run")
        and re.fullmatch(r"[0-9]+", jobs)
        and not remote_executor
        and not remote_config
    ):
        defaults.append("build --local_resources=cpu=" + jobs)
    return startup, forwarded, defaults


def _normalize_cxxbridge_lockfile_paths(root: Path, output_base: Path) -> None:
    """Keep watched-file labels independent of an output base inside the workspace."""
    try:
        output_directory = output_base.relative_to(root).as_posix()
    except ValueError:
        return
    repository = "+cxxbridge_repository+cxxbridge_source"
    local_prefix = ("FILE:@@//%s/external/%s/" % (output_directory, repository)).encode()
    canonical_prefix = ("FILE:@@%s//" % repository).encode()
    lockfile = root / "MODULE.bazel.lock"
    contents = lockfile.read_bytes()
    normalized = contents.replace(local_prefix, canonical_prefix)
    if normalized != contents:
        lockfile.write_bytes(normalized)


def main(arguments: List[str]) -> int:
    root = Path(__file__).resolve().parent
    if os.environ.get("GITHUB_ACTIONS") != "true":
        os.environ.setdefault("RUSTUP_DIST_SERVER", "https://rsproxy.cn")
        os.environ.setdefault("RUSTUP_UPDATE_ROOT", "https://rsproxy.cn/rustup")
    cargo_bin = str((Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo")) / "bin").expanduser().resolve())
    path = os.environ.get("PATH", os.defpath)
    if cargo_bin not in path.split(os.pathsep):
        os.environ["PATH"] = cargo_bin + os.pathsep + path

    # Find the binary before asking it which options belong before the command.
    bootstrap = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    bootstrap.add_argument("--launcher_cache_dir", type=Path, default=_cache_directory(),
                           help="directory for the downloaded Bazel binary")
    version = (root / ".bazelversion").read_text().strip()
    if arguments and arguments[0] == "init":
        # Prepare the pinned Bazel together with the other dependencies, so that
        # the first build does not depend on the network. The build path still
        # calls _ensure_bazel(), which only verifies an already prepared binary.
        options, arguments = bootstrap.parse_known_args(arguments[1:])
        if "-h" not in arguments and "--help" not in arguments:
            _ensure_bazel(root, options.launcher_cache_dir.expanduser().resolve(), version)
        return subprocess.run([
            sys.executable, str(root / "deps/init/prepare.py"), *arguments,
        ], cwd=root).returncode

    parser = argparse.ArgumentParser(
        parents=[bootstrap],
        description=__doc__,
        usage="%(prog)s <command> [-o PATH] [-j N] [Bazel options] [targets]",
        epilog="Prepare project dependencies with: ./build.py init [--android | --ios [--simulator] | --wasm]",
        allow_abbrev=False,
    )
    parser.add_argument("-o", "--output_base", type=Path, default=Path("build"),
                        help="directory for build state and output links (default: build)")
    if not arguments or arguments[0] in ("-h", "--help"):
        parser.print_help()
        return 0
    command, *arguments = arguments
    if command.startswith("-"):
        parser.error("put the command before its options, for example: build -o build3 seekdb")
    if os.name == "nt" and command in ("build", "test", "run"):
        _check_windows_toolset()
    separator = arguments.index("--") if "--" in arguments else len(arguments)
    options, remaining = bootstrap.parse_known_args(arguments[:separator])
    cache = options.launcher_cache_dir.expanduser().resolve()
    bazel = _ensure_bazel(root, cache, version)
    startup_options, bazel_arguments, concurrency_defaults = _route_options(
        command, remaining + arguments[separator:], *_bazel_options(bazel, command),
    )
    options, startup_options = parser.parse_known_args(startup_options, namespace=options)
    output_base = (root / options.output_base.expanduser()).resolve()
    if output_base == root:
        raise BuildError("--output_base must not name the workspace root")
    output_base.mkdir(parents=True, exist_ok=True)

    # Build policy lives in .bazelrc; paths and explicit local concurrency go
    # here. Bazel flags on the command line override these defaults.
    status_command = (
        "python bazel/build_metadata.py status"
        if os.name == "nt" else " ".join(shlex.quote(argument) for argument in [
            sys.executable,
            str(root / "bazel/build_metadata.py"),
            "status",
        ])
    )
    lines = [
        "common --downloader_config=" + _quote((root / "bazel/downloader.cfg").as_posix()),
        "build --symlink_prefix=" + _quote(output_base.as_posix() + "/"),
        "build --workspace_status_command=" + _quote(status_command),
    ]
    if os.environ.get("DEP_CACHE_DIR"):
        # Ephemeral pods share fetched repository archives through DEP_CACHE_DIR.
        lines.append("common --repository_cache=" + _quote((cache / "repos").as_posix()))
    lines.extend(concurrency_defaults)
    if os.name == "nt":
        # Starlark can inspect fixed action variables, but not inherited ones.
        # Native build scripts need both the compiler's PATH and shell tools.
        lines.append("build --action_env=" + _quote("PATH=" + os.environ.get("PATH", os.defpath)))
        llvm = root / "deps" / "prebuilt" / "native" / "llvm"
        if not (llvm / "bin" / "clang-cl.exe").is_file():
            raise BuildError("Bundled LLVM is missing; run python build.py init")
        lines.append("build --repo_env=" + _quote("BAZEL_LLVM=" + llvm.resolve().as_posix()))
    descriptor, name = tempfile.mkstemp(prefix="runtime.", suffix=".bazelrc", dir=cache)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as stream:
            stream.write("\n".join(lines) + "\n")
        return subprocess.run([
            str(bazel), "--output_base=" + str(output_base),
            "--bazelrc=" + name,
        ] + startup_options + bazel_arguments, cwd=root).returncode
    finally:
        _normalize_cxxbridge_lockfile_paths(root, output_base)
        Path(name).unlink()


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except (BuildError, OSError) as error:
        print("ERROR: %s" % error, file=sys.stderr)
        sys.exit(2)
    except KeyboardInterrupt:
        sys.exit(130)
