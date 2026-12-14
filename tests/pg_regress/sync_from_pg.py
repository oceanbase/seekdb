#!/usr/bin/env python3
# Copyright (c) 2026 OceanBase.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

import argparse
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path
from typing import Dict, List, Tuple


UPSTREAM_LICENSE_FILES = ("COPYRIGHT",)
UPSTREAM_LICENSE_NAME = "PostgreSQL License (COPYRIGHT)"
REGRESS_TOP_FILES = ("parallel_schedule", "serial_schedule", "resultmap")
REGRESS_DIRS = ("sql/", "expected/", "data/")
ISOLATION_TOP_FILES = ("isolation_schedule",)
ISOLATION_DIRS = ("specs/", "expected/")
CONTRIB_SUBDIRS = ("sql", "expected", "data")


def git_output(pg_repo: str, args: List[str]) -> str:
    return subprocess.check_output(
        ["git", "-C", pg_repo] + args,
        stderr=subprocess.PIPE,
    ).decode("utf-8").strip()


def resolve_git_ref(pg_repo: str, requested_ref: str) -> Tuple[str, str]:
    candidates = [requested_ref] if requested_ref else ["REL_19_STABLE", "origin/REL_19_STABLE"]
    for ref in candidates:
        res = subprocess.run(
            ["git", "-C", pg_repo, "rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        if res.returncode == 0:
            return ref, res.stdout.decode("utf-8").strip()
    raise RuntimeError(f"Could not resolve git ref in {pg_repo}: {', '.join(candidates)}")


def git_archive_extract(pg_repo: str, commit_sha: str, paths: List[str], strip_prefix: str, target_dir: Path) -> Tuple[int, int]:
    if not paths:
        return 0, 0
    proc = subprocess.Popen(
        ["git", "-C", pg_repo, "archive", "--format=tar", commit_sha, "--"] + paths,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    tar_bytes, stderr_bytes = proc.communicate()
    if proc.returncode != 0:
        raise RuntimeError(stderr_bytes.decode("utf-8", errors="replace").strip())

    file_count = 0
    byte_count = 0
    with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:") as tf:
        for member in tf.getmembers():
            if not member.isfile():
                continue
            rel = member.name
            if strip_prefix and rel.startswith(strip_prefix):
                rel = rel[len(strip_prefix):]
            dest_path = target_dir / rel
            dest_path.parent.mkdir(parents=True, exist_ok=True)
            src_fh = tf.extractfile(member)
            if src_fh is None:
                continue
            data = src_fh.read()
            dest_path.write_bytes(data)
            file_count += 1
            byte_count += len(data)
    return file_count, byte_count


def list_tree_paths(pg_repo: str, commit_sha: str, prefix: str) -> List[str]:
    out = git_output(pg_repo, ["ls-tree", "-r", "--name-only", commit_sha, prefix])
    return [line for line in out.splitlines() if line.strip()]


def collect_regress_paths(pg_repo: str, commit_sha: str) -> List[str]:
    all_paths = list_tree_paths(pg_repo, commit_sha, "src/test/regress")
    selected = []
    prefix = "src/test/regress/"
    for p in all_paths:
        if not p.startswith(prefix):
            continue
        rel = p[len(prefix):]
        if rel in REGRESS_TOP_FILES or any(rel.startswith(d) for d in REGRESS_DIRS):
            selected.append(p)
    return selected


def collect_isolation_paths(pg_repo: str, commit_sha: str) -> List[str]:
    all_paths = list_tree_paths(pg_repo, commit_sha, "src/test/isolation")
    selected = []
    prefix = "src/test/isolation/"
    for p in all_paths:
        if not p.startswith(prefix):
            continue
        rel = p[len(prefix):]
        if rel in ISOLATION_TOP_FILES or any(rel.startswith(d) for d in ISOLATION_DIRS):
            selected.append(p)
    return selected


def collect_contrib_paths(pg_repo: str, commit_sha: str) -> Tuple[List[str], int]:
    all_paths = list_tree_paths(pg_repo, commit_sha, "contrib")
    selected = []
    modules = set()
    for p in all_paths:
        parts = p.split("/")
        if len(parts) >= 4 and parts[0] == "contrib" and parts[2] in CONTRIB_SUBDIRS:
            selected.append(p)
            modules.add(parts[1])
    return selected, len(modules)


def detect_pg_version(pg_repo: str, commit_sha: str) -> str:
    configure_ac = git_output(pg_repo, ["show", f"{commit_sha}:configure.ac"])
    match = re.search(r"^AC_INIT\(\[PostgreSQL\],\s*\[([^\]]+)\]", configure_ac, re.MULTILINE)
    return match.group(1) if match else "unknown"


def count_dir_files(directory: Path) -> Tuple[int, int]:
    if not directory.is_dir():
        return 0, 0
    files = 0
    total_bytes = 0
    for root, _, names in os.walk(directory):
        for name in names:
            fp = Path(root) / name
            files += 1
            total_bytes += fp.stat().st_size
    return files, total_bytes


def main() -> int:
    script_dir = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser(description="Sync PostgreSQL regression and isolation tests from a PG git repository.")
    parser.add_argument("--pg-repo", default=os.environ.get("PG_REPO", ""), help="Path to local PostgreSQL git repository")
    parser.add_argument("--ref", default="", help="Git ref to sync (default: REL_19_STABLE or origin/REL_19_STABLE)")
    parser.add_argument("--dest", default=str(script_dir / "upstream"))
    parser.add_argument("--no-contrib", action="store_true")
    args = parser.parse_args()

    if not args.pg_repo:
        print("Missing --pg-repo <path> (or PG_REPO environment variable).", file=sys.stderr)
        return 2

    resolved_ref, commit_sha = resolve_git_ref(args.pg_repo, args.ref)
    commit_date = git_output(args.pg_repo, ["show", "-s", "--format=%cI", commit_sha])
    pg_version = detect_pg_version(args.pg_repo, commit_sha)

    dest_root = Path(args.dest).resolve()
    regress_dir = dest_root / "regress"
    isolation_dir = dest_root / "isolation"
    contrib_dir = dest_root / "contrib"

    for sub in (regress_dir, isolation_dir, contrib_dir):
        if sub.exists():
            shutil.rmtree(sub)

    license_files, license_bytes = git_archive_extract(
        args.pg_repo, commit_sha, list(UPSTREAM_LICENSE_FILES), "", dest_root
    )
    if license_files != len(UPSTREAM_LICENSE_FILES):
        raise RuntimeError(
            f"Failed to export upstream license files from {commit_sha}: "
            f"expected {len(UPSTREAM_LICENSE_FILES)}, got {license_files}"
        )

    regress_paths = collect_regress_paths(args.pg_repo, commit_sha)
    regress_files, regress_bytes = git_archive_extract(
        args.pg_repo, commit_sha, regress_paths, "src/test/regress/", regress_dir
    )

    isolation_paths = collect_isolation_paths(args.pg_repo, commit_sha)
    isolation_files, isolation_bytes = git_archive_extract(
        args.pg_repo, commit_sha, isolation_paths, "src/test/isolation/", isolation_dir
    )

    contrib_files = 0
    contrib_bytes = 0
    contrib_modules = 0
    if not args.no_contrib:
        contrib_paths, contrib_modules = collect_contrib_paths(args.pg_repo, commit_sha)
        contrib_files, contrib_bytes = git_archive_extract(
            args.pg_repo, commit_sha, contrib_paths, "contrib/", contrib_dir
        )

    full_schedule_src = regress_dir / "parallel_schedule"
    schedules_dir = script_dir / "schedules"
    schedules_dir.mkdir(parents=True, exist_ok=True)
    if full_schedule_src.is_file():
        shutil.copy2(full_schedule_src, schedules_dir / "full_regress.schedule")

    regress_sql_cnt, _ = count_dir_files(regress_dir / "sql")
    regress_exp_cnt, _ = count_dir_files(regress_dir / "expected")
    regress_data_cnt, _ = count_dir_files(regress_dir / "data")
    iso_specs_cnt, _ = count_dir_files(isolation_dir / "specs")
    iso_exp_cnt, _ = count_dir_files(isolation_dir / "expected")

    version_lines = [
        "upstream_repo=https://git.postgresql.org/git/postgresql.git",
        f"upstream_ref={resolved_ref}",
        f"upstream_commit={commit_sha}",
        f"upstream_commit_date={commit_date}",
        f"upstream_license={UPSTREAM_LICENSE_NAME}",
        f"pg_version={pg_version}",
        f"license_files={license_files}",
        f"license_bytes={license_bytes}",
        f"regress_files={regress_files}",
        f"regress_bytes={regress_bytes}",
        f"regress_sql_files={regress_sql_cnt}",
        f"regress_expected_files={regress_exp_cnt}",
        f"regress_data_files={regress_data_cnt}",
        f"isolation_files={isolation_files}",
        f"isolation_bytes={isolation_bytes}",
        f"isolation_spec_files={iso_specs_cnt}",
        f"isolation_expected_files={iso_exp_cnt}",
        f"contrib_modules={contrib_modules}",
        f"contrib_files={contrib_files}",
        f"contrib_bytes={contrib_bytes}",
    ]
    version_file = script_dir / "UPSTREAM_VERSION"
    version_file.write_text("\n".join(version_lines) + "\n", encoding="utf-8")

    summary: Dict[str, object] = {
        "upstream_ref": resolved_ref,
        "upstream_commit": commit_sha,
        "upstream_license": UPSTREAM_LICENSE_NAME,
        "pg_version": pg_version,
        "license": {"files": license_files, "bytes": license_bytes},
        "regress": {"files": regress_files, "bytes": regress_bytes, "sql": regress_sql_cnt, "expected": regress_exp_cnt, "data": regress_data_cnt},
        "isolation": {"files": isolation_files, "bytes": isolation_bytes, "specs": iso_specs_cnt, "expected": iso_exp_cnt},
        "contrib": {"modules": contrib_modules, "files": contrib_files, "bytes": contrib_bytes},
    }
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
