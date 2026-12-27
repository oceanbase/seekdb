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
import getpass
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from collections import Counter
from pathlib import Path
from typing import Dict, List, Optional, Set, Tuple


TAP_RESULT_RE = re.compile(r"^(not ok|ok)\s+\d+\s+[-+]\s+(\S+)(?:\s+(\d+)\s*ms)?")
DIFF_HEADER_RE = re.compile(r"^diff\s+.*?\s+(\S+)\s+(\S+)\s*$")

CRASH_PATTERNS = (
    re.compile(r"server closed the connection unexpectedly", re.IGNORECASE),
    re.compile(r"connection to server .* was lost", re.IGNORECASE),
    re.compile(r"could not connect to server", re.IGNORECASE),
    re.compile(r"psql: error: connection to server .* failed:", re.IGNORECASE),
    re.compile(r"terminating connection because of crash", re.IGNORECASE),
    re.compile(r"the database system is in recovery mode", re.IGNORECASE),
    re.compile(r"the database system is not accepting connections", re.IGNORECASE),
    re.compile(r"connection reset by peer", re.IGNORECASE),
    re.compile(r"broken pipe", re.IGNORECASE),
    re.compile(r"\b57P0[123]\b"),
    re.compile(r"\b0800[036]\b"),
    re.compile(r"FATAL:\s+terminating connection", re.IGNORECASE),
    re.compile(r"Bail out!", re.IGNORECASE),
)

INTERNAL_ERROR_PATTERNS = (
    re.compile(r"\bXX00[012]\b"),
    re.compile(r"PANIC:", re.IGNORECASE),
    re.compile(r"ERROR:\s+internal error", re.IGNORECASE),
    re.compile(r"TRAP:\s+FailedAssertion", re.IGNORECASE),
)

SYNTAX_ERROR_PATTERNS = (
    re.compile(r"\b42601\b"),
    re.compile(r"ERROR:\s+syntax error", re.IGNORECASE),
)

NOT_SUPPORTED_PATTERNS = (
    re.compile(r"\b0A000\b"),
    re.compile(r"ERROR:\s+.*\bnot supported\b", re.IGNORECASE),
    re.compile(r"ERROR:\s+.*\bnot implemented\b", re.IGNORECASE),
    re.compile(r"ERROR:\s+.*\bfeature not supported\b", re.IGNORECASE),
    re.compile(r"ERROR:\s+.*\bunimplemented\b", re.IGNORECASE),
)

SQLSTATE_RE = re.compile(r"\b([0-9A-Z]{5})\b")
KNOWN_SQLSTATE_PREFIXES = ("0A", "08", "22", "23", "42", "53", "54", "55", "57", "58", "XX")


def parse_endpoint(raw: str) -> Tuple[str, int]:
    val = (raw or os.environ.get("DATABASE") or "").strip()
    if val:
        if ":" not in val:
            raise ValueError(f"Invalid --database endpoint (expected host:port): {val}")
        host, port_s = val.rsplit(":", 1)
    else:
        host = (os.environ.get("DB_HOST") or "").strip()
        port_s = (os.environ.get("DB_PORT") or "").strip()
    if not host or not port_s:
        raise ValueError("Database endpoint is required (--database <host:port> or --seekdb <bin> --run-dir <dir>).")
    port = int(port_s)
    if port < 1 or port > 65535:
        raise ValueError(f"Port out of range: {port}")
    return host.strip(), port


def find_free_port(ipv6: bool) -> int:
    with socket.socket(socket.AF_INET6 if ipv6 else socket.AF_INET, socket.SOCK_STREAM) as sock:
        if ipv6:
            sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
        sock.bind(("::" if ipv6 else "0.0.0.0", 0))
        return int(sock.getsockname()[1])


def required_client_binaries(suite: str) -> Tuple[str, ...]:
    if suite == "isolation":
        return ("psql", "pg_isolation_regress", "isolationtester")
    return ("psql", "pg_regress")


def has_required_binaries(bin_dir: Path, required: Tuple[str, ...]) -> bool:
    return bin_dir.is_dir() and all((bin_dir / name).is_file() for name in required)


def resolve_pg_bin_dir(script_dir: Path, pg_bin_dir_arg: Optional[str], suite: str) -> Path:
    if pg_bin_dir_arg:
        candidate = Path(pg_bin_dir_arg).resolve()
        if not candidate.is_dir():
            raise FileNotFoundError(f"--pg-bin-dir does not exist: {candidate}")
        return candidate

    required = required_client_binaries(suite)
    runner_name = "pg_isolation_regress" if suite == "isolation" else "pg_regress"

    runner_in_path = shutil.which(runner_name)
    if runner_in_path:
        path_bin_dir = Path(runner_in_path).resolve().parent
        if has_required_binaries(path_bin_dir, required):
            return path_bin_dir

    repo_root = script_dir.parents[1]
    default_bin_dir = repo_root / "build" / "pg19-client" / "bin"
    if has_required_binaries(default_bin_dir, required):
        return default_bin_dir

    raise FileNotFoundError(
        f"PostgreSQL 19 client binaries ({', '.join(required)}) not found. "
        "Provide --pg-bin-dir, set PG_BIN_DIR, add them to PATH, or build them with "
        "tests/pg_regress/build_pg19_client.sh --pg-repo <postgresql-repo>."
    )


def build_client_env(pg_bin_dir: Path, user: str) -> Dict[str, str]:
    env = os.environ.copy()
    env["PATH"] = f"{pg_bin_dir}{os.pathsep}{env.get('PATH', '')}"
    lib_dir = pg_bin_dir.parent / "lib"
    if lib_dir.is_dir():
        lib_var = "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
        existing = env.get(lib_var, "")
        env[lib_var] = f"{lib_dir}{os.pathsep}{existing}" if existing else str(lib_dir)
    if user:
        env["PGUSER"] = user
    return env


def run_psql_query(
    psql_bin: Path,
    env: Dict[str, str],
    host: str,
    port: int,
    user: str,
    dbname: str,
    sql: str,
    timeout: int = 15,
) -> subprocess.CompletedProcess:
    cmd = [
        str(psql_bin),
        "-h",
        host,
        "-p",
        str(port),
        "-U",
        user,
        "-d",
        dbname,
        "-X",
        "-q",
        "-t",
        "-A",
        "-v",
        "ON_ERROR_STOP=1",
        "-c",
        sql,
    ]
    return subprocess.run(
        cmd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        universal_newlines=True,
        timeout=timeout,
    )


def wait_for_pg_ready(
    psql_bin: Path,
    env: Dict[str, str],
    host: str,
    port: int,
    user: str,
    probe_db: str,
    proc: subprocess.Popen,
    timeout_sec: int,
    run_dir: Path,
) -> int:
    deadline = time.monotonic() + max(1, timeout_sec)
    last_err = ""
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"Spawned seekdb process exited early with code {proc.returncode}")
        if port == 0:
            # As in pgtest, wait for this child to publish its bound port.
            try:
                record = (run_dir / "run" / "instance.lock").read_text(encoding="ascii")
            except FileNotFoundError:
                record = ""
            match = re.fullmatch(rf"{proc.pid}\n([0-9]+)\n", record)
            if not match:
                last_err = "waiting for instance.lock"
                time.sleep(0.05)
                continue
            port = int(match.group(1))
            if not 1 <= port <= 65535:
                raise RuntimeError(f"Invalid port in instance.lock: {port}")
        try:
            res = run_psql_query(psql_bin, env, host, port, user, probe_db, "SELECT 1", timeout=5)
            if res.returncode == 0:
                return port
            last_err = (res.stderr or res.stdout).strip()
        except subprocess.TimeoutExpired:
            last_err = "psql probe timed out"
        time.sleep(0.5)
    raise RuntimeError(f"Timed out waiting for PostgreSQL endpoint {host}:{port} ({last_err})")


def stop_process(proc: Optional[subprocess.Popen]) -> None:
    if proc is None or proc.poll() is not None:
        return
    try:
        if os.name == "nt":
            proc.terminate()
        else:
            os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
    except OSError:
        proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        try:
            if os.name == "nt":
                proc.kill()
            else:
                os.killpg(os.getpgid(proc.pid), signal.SIGKILL)
        except OSError:
            proc.kill()
        proc.wait(timeout=5)


def create_target_database(
    psql_bin: Path,
    env: Dict[str, str],
    host: str,
    port: int,
    user: str,
    maintenance_db: str,
    dbname: str,
    encoding: str,
) -> None:
    quoted_db = dbname.replace('"', '""')
    create_sql = f'CREATE DATABASE "{quoted_db}" TEMPLATE=template0 LC_COLLATE=\'C\' LC_CTYPE=\'C\''
    if encoding:
        create_sql += f" ENCODING='{encoding}'"
    create_res = run_psql_query(psql_bin, env, host, port, user, maintenance_db, create_sql, timeout=30)
    if create_res.returncode != 0:
        fallback_res = run_psql_query(
            psql_bin, env, host, port, user, maintenance_db, f'CREATE DATABASE "{quoted_db}"', timeout=30
        )
        if fallback_res.returncode != 0:
            raise RuntimeError(f"Failed to create database {dbname}: {create_res.stderr.strip()}")
    else:
        alter_sql = (
            f'ALTER DATABASE "{quoted_db}" SET lc_messages TO \'C\'; '
            f'ALTER DATABASE "{quoted_db}" SET lc_monetary TO \'C\'; '
            f'ALTER DATABASE "{quoted_db}" SET lc_numeric TO \'C\'; '
            f'ALTER DATABASE "{quoted_db}" SET lc_time TO \'C\'; '
            f'ALTER DATABASE "{quoted_db}" SET bytea_output TO \'hex\'; '
            f'ALTER DATABASE "{quoted_db}" SET timezone_abbreviations TO \'Default\';'
        )
        run_psql_query(psql_bin, env, host, port, user, maintenance_db, alter_sql, timeout=15)


def prepare_database(
    psql_bin: Path,
    env: Dict[str, str],
    host: str,
    port: int,
    user: str,
    maintenance_db: str,
    dbname: str,
    encoding: str,
    recreate_db: bool,
) -> None:
    quoted_db = dbname.replace('"', '""')
    if recreate_db:
        if dbname == maintenance_db:
            raise ValueError(f"--recreate-db cannot drop the '{maintenance_db}' maintenance database")
        run_psql_query(
            psql_bin, env, host, port, user, maintenance_db, "DROP TABLESPACE IF EXISTS regress_tblspace", timeout=15
        )
        drop_res = run_psql_query(
            psql_bin,
            env,
            host,
            port,
            user,
            maintenance_db,
            f'DROP DATABASE IF EXISTS "{quoted_db}" WITH (FORCE)',
            timeout=30,
        )
        if drop_res.returncode != 0:
            drop_res = run_psql_query(
                psql_bin, env, host, port, user, maintenance_db, f'DROP DATABASE IF EXISTS "{quoted_db}"', timeout=30
            )
            if drop_res.returncode != 0:
                raise RuntimeError(f"Failed to drop database {dbname}: {drop_res.stderr.strip()}")
        create_target_database(psql_bin, env, host, port, user, maintenance_db, dbname, encoding)
        return

    probe = run_psql_query(psql_bin, env, host, port, user, dbname, "SELECT 1", timeout=15)
    if probe.returncode == 0:
        return
    err_text = (probe.stderr or probe.stdout).strip()
    if "does not exist" in err_text.lower() and dbname != maintenance_db:
        create_target_database(psql_bin, env, host, port, user, maintenance_db, dbname, encoding)
        return
    raise RuntimeError(f"Failed to connect to PostgreSQL endpoint {host}:{port}/{dbname}: {err_text}")


def resolve_schedule(script_dir: Path, suite: str, schedule_arg: Optional[str]) -> Path:
    schedules_dir = script_dir / "schedules"
    upstream_dir = script_dir / "upstream"
    if not schedule_arg:
        if suite == "isolation":
            return upstream_dir / "isolation" / "isolation_schedule"
        return schedules_dir / "basic_track.schedule"
    if schedule_arg == "psql":
        return schedules_dir / "psql.schedule"
    if schedule_arg == "gate":
        return schedules_dir / "gate.schedule"
    if schedule_arg == "basic":
        return schedules_dir / "basic_track.schedule"
    if schedule_arg in ("core", "ci"):
        return script_dir / "core" / "parallel_schedule"
    if schedule_arg == "full":
        if suite == "isolation":
            return upstream_dir / "isolation" / "isolation_schedule"
        return schedules_dir / "full_regress.schedule"
    custom = Path(schedule_arg)
    if not custom.is_absolute():
        candidate = (Path.cwd() / custom).resolve()
        if candidate.is_file():
            return candidate
        alt = (script_dir / custom).resolve()
        if alt.is_file():
            return alt
    return custom.resolve()


def prepare_ci_schedule(core_dir: Path, schedule_path: Path, expected_dir: Path) -> Set[str]:
    # ci.list selects cases. Only the core schedule determines order and parallelism.
    cases: Set[str] = set()
    for line in (core_dir.parent / "ci.list").read_text(encoding="utf-8").splitlines():
        name = line.strip()
        if not name or name.startswith("#"):
            continue
        if not re.fullmatch(r"[a-zA-Z0-9_]+", name):
            raise ValueError(f"Invalid case name in ci.list: {name!r}")
        if name in cases:
            raise ValueError(f"Duplicate case in ci.list: {name}")
        cases.add(name)
    if not cases:
        raise ValueError("ci.list is empty")

    groups = []
    scheduled = Counter()
    for line in (core_dir / "parallel_schedule").read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        if not line.startswith("test: "):
            raise ValueError(f"Invalid core schedule line: {line!r}")
        group = [name for name in line.split()[1:] if name in cases]
        if group:
            groups.append("test: " + " ".join(group))
            scheduled.update(group)
    for name in sorted(cases):
        if scheduled[name] != 1:
            raise ValueError(f"Expected {name} once in core/parallel_schedule, found {scheduled[name]}")
        if not (core_dir / "sql" / f"{name}.sql").is_file():
            raise ValueError(f"Missing core/sql/{name}.sql")

    # pg_regress also accepts *_N.out beside the primary output. Keep CI strict.
    expected = expected_dir / "expected"
    expected.mkdir()
    for name in cases:
        filename = f"{name}.out"
        shutil.copyfile(core_dir / "expected" / filename, expected / filename)
    schedule_path.write_text("\n".join(groups) + "\n", encoding="utf-8")
    return cases


def load_unsupported_tests(path: Path) -> Set[str]:
    tests: Set[str] = set()
    if not path.is_file():
        return tests
    test_re = re.compile(r"^\s*-\s+test:\s*(\S+)\s*$")
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        m = test_re.match(line)
        if m:
            tests.add(m.group(1).strip().strip("'\""))
    return tests


def parse_diff_added_lines(diffs_path: Path) -> Dict[str, List[str]]:
    added_by_test: Dict[str, List[str]] = {}
    if not diffs_path.is_file():
        return added_by_test
    current_test: Optional[str] = None
    with diffs_path.open("r", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            m = DIFF_HEADER_RE.match(line)
            if m:
                target_path = Path(m.group(2))
                current_test = target_path.stem
                added_by_test.setdefault(current_test, [])
                continue
            if current_test is None:
                continue
            if line.startswith("+") and not line.startswith("+++"):
                added_by_test[current_test].append(line[1:])
    return added_by_test


def extract_sqlstates(text: str) -> List[str]:
    found: List[str] = []
    for code in SQLSTATE_RE.findall(text):
        if code[:2] in KNOWN_SQLSTATE_PREFIXES and code not in found:
            found.append(code)
    return found


def classify_text(text: str) -> Tuple[str, List[str]]:
    sqlstates = extract_sqlstates(text)
    for pat in CRASH_PATTERNS:
        if pat.search(text):
            return "server_crash_or_disconnect", sqlstates
    for pat in INTERNAL_ERROR_PATTERNS:
        if pat.search(text):
            return "internal_error_XX000", sqlstates
    for pat in SYNTAX_ERROR_PATTERNS:
        if pat.search(text):
            return "syntax_error_42601", sqlstates
    for pat in NOT_SUPPORTED_PATTERNS:
        if pat.search(text):
            return "feature_not_supported_0A000", sqlstates
    return "result_diff", sqlstates


def has_fatal_pattern(text: str) -> bool:
    for pat in CRASH_PATTERNS:
        if pat.search(text):
            return True
    for pat in INTERNAL_ERROR_PATTERNS:
        if pat.search(text):
            return True
    return False


def parse_tap_results(log_text: str) -> Tuple[List[Dict[str, object]], List[Dict[str, object]]]:
    passed: List[Dict[str, object]] = []
    failed: List[Dict[str, object]] = []
    for line in log_text.splitlines():
        m = TAP_RESULT_RE.match(line.strip())
        if not m:
            continue
        status, name, ms_s = m.group(1), m.group(2), m.group(3)
        entry: Dict[str, object] = {"name": name}
        if ms_s is not None:
            entry["duration_ms"] = int(ms_s)
        if status == "ok":
            passed.append(entry)
        else:
            failed.append(entry)
    return passed, failed


def main() -> int:
    script_dir = Path(__file__).resolve().parent
    repo_root = script_dir.parents[1]
    parser = argparse.ArgumentParser(description="Run PostgreSQL 19 pg_regress / pg_isolation_regress suites.")
    parser.add_argument("--database", default="", help="Existing PostgreSQL endpoint host:port")
    parser.add_argument("--seekdb", default=os.environ.get("SEEKDB_BIN", ""), help="Path to seekdb binary")
    parser.add_argument("--run-dir", default=os.environ.get("RUN_DIR", ""), help="Runtime directory for self-started seekdb and test output")
    parser.add_argument("--port", type=int, default=0, help="PostgreSQL port for self-started seekdb mode")
    parser.add_argument("--seekdb-arg", action="append", default=[], help="Extra argument forwarded to seekdb binary (repeatable)")
    parser.add_argument("--startup-timeout", type=int, default=60, help="Seconds to wait for self-started seekdb readiness")
    parser.add_argument("--suite", choices=("regress", "isolation"), default="regress")
    parser.add_argument("--schedule", default="",
                        help="psql | gate | basic | core | ci (filter core by ci.list) | full | <custom schedule path>")
    parser.add_argument("--user", default="")
    parser.add_argument("--dbname", default="")
    parser.add_argument("--maintenance-db", default="")
    parser.add_argument("--pg-bin-dir", default=os.environ.get("PG_BIN_DIR", ""))
    parser.add_argument("--logical-backup", action="store_true",
                        help="Also test pg_dump and pg_restore on the self-started seekdb instance")
    parser.add_argument("--dlpath", default="", help="Dynamic library path for regress.so (native PG 19)")
    parser.add_argument("--encoding", default="UTF8")
    parser.add_argument("--use-server-timezone", action="store_true",
                        help="Let psql use the server default instead of pg_regress's America/Los_Angeles")
    parser.add_argument("--max-connections", type=int, default=0)
    parser.add_argument("--recreate-db", action="store_true", help="Drop and recreate target database before running")
    parser.add_argument("--output-dir", default="")
    parser.add_argument("--unsupported-file", help="Override the upstream unsupported test list")
    args = parser.parse_args()

    schedule_path = resolve_schedule(script_dir, args.suite, args.schedule)
    local_psql = schedule_path == script_dir / "schedules" / "psql.schedule"
    ci = args.schedule == "ci"
    core = schedule_path == script_dir / "core" / "parallel_schedule"
    if core and args.suite != "regress":
        parser.error(f"--schedule {args.schedule} requires --suite regress")
    if args.use_server_timezone and args.suite != "regress":
        parser.error("--use-server-timezone requires --suite regress")
    if local_psql and args.suite != "regress":
        parser.error("--schedule psql requires --suite regress")
    has_db = bool(args.database or os.environ.get("DATABASE") or (os.environ.get("DB_HOST") and os.environ.get("DB_PORT")))
    has_seekdb = bool(args.seekdb)
    if has_db and has_seekdb:
        print("Specify either --database or --seekdb, not both.", file=sys.stderr)
        return 2
    if not has_db and not has_seekdb:
        print("Either --database host:port or --seekdb <bin> --run-dir <dir> is required.", file=sys.stderr)
        return 2
    if has_seekdb and not args.run_dir:
        print("--run-dir is required when using --seekdb.", file=sys.stderr)
        return 2
    if args.logical_backup and not has_seekdb:
        parser.error("--logical-backup requires --seekdb")

    user = args.user or os.environ.get("PGUSER") or ("root" if has_seekdb else getpass.getuser())
    maintenance_db = args.maintenance_db or ("test" if has_seekdb else "postgres")
    default_db = "isolation_regression" if args.suite == "isolation" else "regression"
    if has_seekdb and local_psql:
        default_db = "test"
    dbname = args.dbname or default_db
    if not schedule_path.is_file():
        print(f"Schedule file not found: {schedule_path}", file=sys.stderr)
        return 2

    input_dir = script_dir / "upstream" / args.suite
    if core:
        input_dir = script_dir / "core"
    elif local_psql:
        input_dir = script_dir / "local"
    if not input_dir.is_dir():
        print(f"Test directory not found: {input_dir}", file=sys.stderr)
        return 2

    try:
        pg_bin_dir = resolve_pg_bin_dir(script_dir, args.pg_bin_dir or None, args.suite)
    except Exception as exc:
        print(str(exc), file=sys.stderr)
        return 2

    psql_bin = pg_bin_dir / "psql"
    runner_name = "pg_isolation_regress" if args.suite == "isolation" else "pg_regress"
    runner_bin = pg_bin_dir / runner_name
    required = required_client_binaries(args.suite)
    if args.logical_backup:
        required += ("pg_dump", "pg_restore")
    for req_name in required:
        req_bin = pg_bin_dir / req_name
        if not req_bin.is_file():
            print(f"Required PostgreSQL client binary not found: {req_bin}", file=sys.stderr)
            return 2

    if args.output_dir:
        output_dir = Path(args.output_dir).resolve()
    elif args.run_dir:
        output_dir = Path(args.run_dir).resolve() / f"pg_{args.suite}_output"
    else:
        stamp = time.strftime("%Y%m%d_%H%M%S")
        output_dir = (repo_root / "build" / "pg_regress_runtime" / f"run-{args.suite}-{stamp}-{os.getpid()}").resolve()
    output_dir.mkdir(parents=True, exist_ok=True)

    env = build_client_env(pg_bin_dir, user)
    spawned_proc: Optional[subprocess.Popen] = None
    server_log_fh = None

    def handle_signal(signum, frame):
        stop_process(spawned_proc)
        sys.exit(128 + signum)

    signal.signal(signal.SIGTERM, handle_signal)
    signal.signal(signal.SIGINT, handle_signal)

    start_ts = time.monotonic()
    server_crashed = False
    backup_status = None
    ci_expected = None
    try:
        if ci:
            # pg_regress looks in outputdir/sql before inputdir/sql.
            if (output_dir / "sql").exists():
                parser.error("Use a CI output directory without SQL overrides")
            schedule_path = output_dir / "ci.schedule"
            ci_expected = tempfile.TemporaryDirectory(dir=output_dir)
            try:
                ci_cases = prepare_ci_schedule(input_dir, schedule_path, Path(ci_expected.name))
            except (OSError, ValueError) as exc:
                parser.error(str(exc))

        if has_seekdb:
            run_dir = Path(args.run_dir).resolve()
            run_dir.mkdir(parents=True, exist_ok=True)
            ipv6 = "--ipv6" in args.seekdb_arg
            host = "::1" if ipv6 else "127.0.0.1"
            port = args.port if ci or args.port > 0 else find_free_port(ipv6)
            seekdb_bin = str(Path(args.seekdb).resolve())
            seekdb_cmd = [seekdb_bin, f"--port={port}"] + list(args.seekdb_arg)
            server_log_path = run_dir / "seekdb_server.log"
            server_log_fh = server_log_path.open("w", encoding="utf-8")
            popen_kwargs: Dict[str, object] = {
                "cwd": str(run_dir),
                "stdout": server_log_fh,
                "stderr": subprocess.STDOUT,
            }
            if core:
                # Only the server started for this run needs access to COPY fixtures.
                server_env = os.environ.copy()
                if ci or "SEEKDB_COPY_ROOT" not in server_env:
                    server_env["SEEKDB_COPY_ROOT"] = str(input_dir / "data")
                popen_kwargs["env"] = server_env
            if os.name != "nt":
                popen_kwargs["start_new_session"] = True
            spawned_proc = subprocess.Popen(seekdb_cmd, **popen_kwargs)
            port = wait_for_pg_ready(
                psql_bin, env, host, port, user, maintenance_db, spawned_proc, args.startup_timeout, run_dir
            )
            if args.logical_backup:
                backup_env = dict(env, PGHOST=host, PGHOSTADDR=host, PGPORT=str(port), PGDATABASE=maintenance_db)
                backup_status = subprocess.run(
                    [str(repo_root / "tests/pgtest/logical_backup.sh")], env=backup_env
                ).returncode
                print(f"[logical_backup] pg_dump + pg_restore exit={backup_status}", flush=True)
        else:
            host, port = parse_endpoint(args.database)

        prepare_database(psql_bin, env, host, port, user, maintenance_db, dbname, args.encoding, args.recreate_db)

        cmd = [
            str(runner_bin),
            "--use-existing",
            f"--bindir={pg_bin_dir}",
            f"--inputdir={input_dir}",
            f"--outputdir={output_dir}",
            f"--host={host}",
            f"--port={port}",
            f"--user={user}",
            f"--dbname={dbname}",
            f"--schedule={schedule_path}",
        ]
        if args.suite == "regress":
            if core:
                cmd.append(f"--expecteddir={ci_expected.name if ci_expected else input_dir}")
            if args.use_server_timezone:
                # pg_regress overrides PGTZ after startup, before invoking psql.
                cmd.append("--launcher=env -u PGTZ")
            if args.dlpath:
                cmd.append(f"--dlpath={Path(args.dlpath).resolve()}")
            if args.encoding:
                cmd.append(f"--encoding={args.encoding}")
            if args.max_connections > 0:
                cmd.append(f"--max-connections={args.max_connections}")

        runner_proc = subprocess.run(
            cmd,
            cwd=str(output_dir),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            universal_newlines=True,
        )
        runner_output = runner_proc.stdout or ""
        (output_dir / "pg_regress.log").write_text(runner_output, encoding="utf-8")

        if spawned_proc is not None and spawned_proc.poll() is not None:
            server_crashed = True

        post_probe = run_psql_query(psql_bin, env, host, port, user, dbname, "SELECT 1", timeout=15)
        post_probe_ok = post_probe.returncode == 0
        post_probe_err = (post_probe.stderr or post_probe.stdout).strip()
    finally:
        stop_process(spawned_proc)
        if server_log_fh is not None:
            server_log_fh.close()
        if ci_expected is not None:
            ci_expected.cleanup()

    duration_sec = round(time.monotonic() - start_ts, 3)
    passed_tests, failed_tests = parse_tap_results(runner_output)
    unsupported_set = set()
    if args.suite == "regress" and (args.unsupported_file or not core):
        unsupported_file = args.unsupported_file or script_dir / "schedules" / "unsupported.yaml"
        unsupported_set = load_unsupported_tests(Path(unsupported_file))
    xpass_tests = [str(item["name"]) for item in passed_tests if str(item["name"]) in unsupported_set]

    diffs_path = output_dir / "regression.diffs"
    added_by_test = parse_diff_added_lines(diffs_path)

    categories: Dict[str, List[str]] = {
        "server_crash_or_disconnect": [],
        "internal_error_XX000": [],
        "syntax_error_42601": [],
        "feature_not_supported_0A000": [],
        "result_diff": [],
    }
    detailed_failures: List[Dict[str, object]] = []
    fatal_reasons: List[str] = []

    for item in failed_tests:
        name = str(item["name"])
        added_lines = added_by_test.get(name)
        if added_lines is not None:
            snippet_text = "".join(added_lines)
        else:
            out_file = output_dir / "results" / f"{name}.out"
            snippet_text = out_file.read_text(encoding="utf-8", errors="replace") if out_file.is_file() else ""
        category, sqlstates = classify_text(snippet_text)
        categories[category].append(name)
        failure_record: Dict[str, object] = {
            "name": name,
            "category": category,
            "sqlstates": sqlstates,
        }
        if "duration_ms" in item:
            failure_record["duration_ms"] = item["duration_ms"]
        detailed_failures.append(failure_record)
        if category in ("server_crash_or_disconnect", "internal_error_XX000"):
            fatal_reasons.append(f"test {name}: {category}")

    for test_name, lines in added_by_test.items():
        if test_name in {str(x["name"]) for x in failed_tests}:
            continue
        if has_fatal_pattern("".join(lines)):
            fatal_reasons.append(f"diff {test_name}: fatal pattern in unexpected diff output")

    if has_fatal_pattern(runner_output):
        fatal_reasons.append("runner output indicates server crash, disconnect, or XX000")
    if server_crashed:
        fatal_reasons.append("spawned seekdb process crashed during test execution")
    if not post_probe_ok:
        fatal_reasons.append(f"post-run health check failed: {post_probe_err}")

    total_tests = len(passed_tests) + len(failed_tests)
    has_fatal_server_error = len(fatal_reasons) > 0
    coverage_error = ""
    if ci:
        # Check what pg_regress actually ran against the allowlist.
        planned = Counter(ci_cases)
        executed = Counter(str(item["name"]) for item in passed_tests + failed_tests)
        if planned != executed:
            coverage_error = (f"ci must run each listed case once. Missing {sorted(planned - executed)}, "
                              f"unexpected or repeated {sorted(executed - planned)}")

    summary: Dict[str, object] = {
        "suite": args.suite,
        "schedule": str(schedule_path),
        "use_server_timezone": args.use_server_timezone,
        "target": f"{host}:{port}/{dbname}",
        "duration_sec": duration_sec,
        "pg_regress_exit_code": runner_proc.returncode,
        "total": total_tests,
        "passed": len(passed_tests),
        "failed": len(failed_tests),
        "xpass_count": len(xpass_tests),
        "xpass": xpass_tests,
        "has_fatal_server_error": has_fatal_server_error,
        "fatal_reasons": fatal_reasons,
        "failure_categories": {
            key: {"count": len(vals), "tests": vals}
            for key, vals in categories.items()
        },
        "failed_tests": detailed_failures,
        "output_dir": str(output_dir),
    }

    if backup_status is not None:
        summary["logical_backup_exit_code"] = backup_status
    if coverage_error:
        summary["coverage_error"] = coverage_error
        print(coverage_error, file=sys.stderr)
    summary_path = output_dir / "summary.json"
    summary_path.write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    print(
        f"[pg_regress] suite={args.suite} schedule={schedule_path.name} target={host}:{port}/{dbname} "
        f"total={total_tests} passed={len(passed_tests)} failed={len(failed_tests)} "
        f"xpass={len(xpass_tests)} duration={duration_sec}s fatal_server_error={has_fatal_server_error}"
    )
    if failed_tests:
        for cat, vals in categories.items():
            if vals:
                print(f"  {cat} ({len(vals)}): {', '.join(vals)}")
    if xpass_tests:
        print(f"  XPASS ({len(xpass_tests)}): {', '.join(xpass_tests)}")
    if fatal_reasons:
        for reason in fatal_reasons:
            print(f"  FATAL: {reason}", file=sys.stderr)
    print(f"[pg_regress] summary={summary_path}")

    if has_fatal_server_error:
        return 3
    if backup_status or runner_proc.returncode != 0 or len(failed_tests) > 0 or total_tests == 0 or coverage_error:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
