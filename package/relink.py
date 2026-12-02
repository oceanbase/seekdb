#!/usr/bin/env python3
"""Deliver and rebuild the sources for Linux's statically linked libquadmath."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
GCC = "gcc-12.4.0"
RECIPE = "ctng-compilers-feedstock-8da70a056deac8170bd5fbdf93af535dc03c302b"
SOURCES = {
    "gcc.tar.gz": (
        "https://ftp.gnu.org/gnu/gcc/gcc-12.4.0/gcc-12.4.0.tar.gz",
        "5a30de2be740062bb3ddd3fd13c9b1bb4584d8f85616d33f23a713439d714148"),
    "recipe.tar.gz": (
        "https://codeload.github.com/conda-forge/ctng-compilers-feedstock/tar.gz/8da70a056deac8170bd5fbdf93af535dc03c302b",
        "04244b38be5e81076c1baaf4c3ebcb52635fcb0bdebad1f2cac60784ee2da19b"),
}
PATCHES = (
    "0002-allow-commands-in-main-specfile.patch",
    "0005-Hardcode-HAVE_ALIGNED_ALLOC-1-in-libstdc-v3-configur.patch",
)


def digest(path):
    result = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            result.update(block)
    return result.hexdigest()


def download(name, url, checksum):
    cache = Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "seekdb/relink-sources"
    cache.mkdir(parents=True, exist_ok=True)
    target = cache / (checksum + "-" + name)
    if target.is_file() and digest(target) == checksum:
        return target
    with tempfile.NamedTemporaryFile(dir=cache, delete=False) as output:
        temporary = Path(output.name)
        try:
            with urllib.request.urlopen(url, timeout=60) as source:
                shutil.copyfileobj(source, output)
            output.flush()
            if digest(temporary) != checksum:
                raise ValueError("source checksum mismatch: " + url)
            os.replace(temporary, target)
        finally:
            temporary.unlink(missing_ok=True)
    return target


README = """Corresponding source and static-library rebuilding materials

Keep this source archive and its SHA256 file available alongside the matching
seekdb binary and system packages. Do not publish only the binary archive.
manifest.json binds these materials to the exact engine source revision, binary
SHA256, platform and build configuration. The engine source, GCC 12.4.0 source,
downstream patch/build recipe, original licenses and rebuilding program are
included, rather than only URLs or a promise to provide them later.

On Linux x86_64, with Python >= 3.11.8, git, GCC, make, patch, tar, curl, wget,
cpio, m4 and the normal SeekDB build prerequisites:

  python3 rebuild.py verify
  python3 rebuild.py prepare
  # Edit work/gcc-12.4.0/libquadmath as desired, then:
  python3 rebuild.py library --jobs 16
  python3 rebuild.py engine --jobs 16
  work/seekdb/build/bin/src/observer/seekdb --version

The library step builds a replacement static libquadmath from the supplied
source. CC and CFLAGS can select a suitable C compiler and compiler flags.
The engine step uses the supplied SeekDB source and its pinned build.py,
deps.lock.json, Cargo.lock and MODULE.bazel.lock. It initializes the declared
dependencies, installs the replacement library AFTER initialization, and builds
SeekDB with the recorded configuration. It does not modify the dependency lock
or require credentials for a private source repository. Initialization needs
network access to the public dependency/toolchain downloads named in that source.
Extra Bazel options can be passed after `--` to the engine command.

Use a compatible Linux build environment. To preserve a release's glibc baseline,
set SEEKDB_SYSROOT to the matching sysroot documented by the supplied
seekdb/.github/packaging.json and .github/scripts/package.py, or build on that
baseline OS. A rebuild on a newer host without that sysroot may require newer
glibc. The included upstream/conda recipe records how the original GCC runtime
was built; the standalone library step rebuilds the same library ABI and is not
a promise of byte-for-byte reproduction of the original compiler build.

The executable rebuilt from this source export reports an unknown Git revision
because the export has no Git history. manifest.json records the originating
revision; user modifications must not be represented as an unchanged release.

The library's LGPL-2.1 text and additional notices are in
work/seekdb/licenses/gcc-libquadmath after preparation. The library may be
modified and the application rebuilt; preserve those notices and applicable
redistribution terms. No written source offer is substituted for these files.
"""


def create(output, source_commit, binary, version, release, metadata, build_config):
    import binary_distribution

    lock = json.loads((ROOT / "deps.lock.json").read_text())
    sdks = {packages["vsag"]["sha256"] for name, packages in lock["platforms"].items()
            if name.startswith("linux-x86_64-")}
    if sdks != {"d9b9d2d7f6122d6e4a2e60c46afa2ec7d3e3858db42c194687d234fd4f086a53"}:
        raise ValueError("VSAG SDK changed; update and verify the libquadmath source delivery")
    subprocess.run(["git", "diff", "--quiet", source_commit, "--"], cwd=ROOT, check=True)
    with tempfile.TemporaryDirectory(prefix="seekdb-relink-sources-") as temporary:
        payload = Path(temporary)
        subprocess.run(["git", "archive", "--format=tar.gz", "--prefix=seekdb/",
                        "--output=" + str(payload / "seekdb.tar.gz"), source_commit], cwd=ROOT, check=True)
        for name, (url, checksum) in SOURCES.items():
            shutil.copyfile(download(name, url, checksum), payload / name)
        shutil.copyfile(Path(__file__), payload / "rebuild.py")
        (payload / "README.txt").write_text(README, encoding="utf-8")
        return binary_distribution.write(
            payload, output, version, release, source_commit, metadata,
            kind="seekdb-relink-sources", relink={
                "binary_sha256": digest(binary), "build_config": build_config,
                "source_archives": {name: {"url": url, "sha256": checksum}
                                    for name, (url, checksum) in SOURCES.items()},
            })


def verify(root):
    checksums = dict(line.split("  ", 1)[::-1]
                     for line in (root / "SHA256SUMS").read_text().splitlines())
    if digest(root / "manifest.json") != checksums.get("manifest.json"):
        raise ValueError("source bundle manifest checksum mismatch")
    manifest = json.loads((root / "manifest.json").read_text())
    if manifest["format"] != "seekdb-relink-sources":
        raise ValueError("not a source/relink bundle")
    for name, info in manifest["files"].items():
        path = root / name
        if path.parent != root or digest(path) != info["sha256"]:
            raise ValueError("source bundle checksum mismatch: " + name)
    return manifest


def record(archive, binary):
    return {"archive": archive.name, "sha256": digest(archive),
            "binary_sha256": digest(binary)}


def attach(licenses, delivery):
    import compliance

    (licenses / "gcc-libquadmath/DELIVERY.json").write_text(
        json.dumps(delivery, indent=2, sort_keys=True) + "\n")
    compliance.write_manifest(licenses)


def reuse(package, original, output):
    """Carry the original source delivery forward when repackaging a binary."""
    pointer = package / "licenses/gcc-libquadmath/DELIVERY.json"
    if not pointer.is_file():
        raise ValueError("Linux x86_64 binary package is missing its source/relink delivery")
    delivery = json.loads(pointer.read_text())
    name = delivery["archive"]
    if Path(name).name != name or not name.startswith("seekdb-relink-sources-"):
        raise ValueError("invalid source/relink archive name")
    archive = original.parent / name
    if digest(archive) != delivery["sha256"]:
        raise ValueError("source/relink archive checksum mismatch")
    if digest(package / "bin/seekdb") != delivery["binary_sha256"]:
        raise ValueError("source/relink delivery does not match the packaged binary")
    target = output / name
    if archive.resolve() != target.resolve():
        shutil.copyfile(archive, target)
    target.with_name(name + ".sha256").write_text(delivery["sha256"] + "  " + name + "\n")
    return delivery


def prepare(root):
    verify(root)
    work = root / "work"
    if (work / ".prepared").is_file():
        return work
    work.mkdir(exist_ok=True)
    for name in ("seekdb.tar.gz", "gcc.tar.gz", "recipe.tar.gz"):
        with tarfile.open(root / name) as archive:
            archive.extractall(work, filter="data")
    for name in PATCHES:
        subprocess.run(["patch", "-p1", "--batch", "-i",
                        str(work / RECIPE / "recipe/patches" / name)], cwd=work / GCC, check=True)
    (work / ".prepared").touch()
    return work


def library(root, jobs):
    work = prepare(root)
    build = work / "libquadmath-build"
    build.mkdir(exist_ok=True)
    environment = {**os.environ, "CFLAGS": os.environ.get("CFLAGS", "-O2 -fPIC")}
    subprocess.run([str(work / GCC / "libquadmath/configure"), "--enable-static",
                    "--disable-shared", "--disable-multilib"], cwd=build, env=environment, check=True)
    subprocess.run(["make", "-j" + str(jobs)], cwd=build, check=True)
    print(build / ".libs/libquadmath.a")


def engine(root, jobs, options):
    work = prepare(root)
    replacement = work / "libquadmath-build/.libs/libquadmath.a"
    if not replacement.is_file():
        raise ValueError("build the replacement with `rebuild.py library` first")
    source = work / "seekdb"
    subprocess.run([sys.executable, "build.py", "init"], cwd=source, check=True)
    shutil.copyfile(replacement, source / "deps/prebuilt/native/lib/libquadmath_static.a")
    manifest = json.loads((root / "manifest.json").read_text())
    configs = ["--config=" + value for value in manifest["relink"]["build_config"].split(",") if value]
    subprocess.run([sys.executable, "build.py", "build", "--lockfile_mode=error",
                    "-j" + str(jobs), *configs, *options, "//src/observer:seekdb"], cwd=source, check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("verify", "prepare", "library", "engine"))
    parser.add_argument("--jobs", type=int, default=2)
    args, options = parser.parse_known_args()
    if args.jobs < 1 or (options and args.command != "engine"):
        parser.error("positive --jobs required; extra Bazel options are only accepted by engine")
    root = Path(__file__).resolve().parent
    if args.command == "verify":
        verify(root)
    elif args.command == "prepare":
        prepare(root)
    elif args.command == "library":
        library(root, args.jobs)
    else:
        engine(root, args.jobs, options[1:] if options[:1] == ["--"] else options)


if __name__ == "__main__":
    main()
