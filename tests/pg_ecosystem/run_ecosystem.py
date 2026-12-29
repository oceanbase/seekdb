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

"""Unified runner for external PostgreSQL ecosystem compatibility suites."""

import argparse
from contextlib import contextmanager
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import time
import xml.etree.ElementTree as ET
from collections import Counter
from pathlib import Path
from typing import Dict, Iterator, List, Optional, Tuple


CAT_PROTOCOL = "protocol_extended_query"
CAT_CATALOG = "catalog_introspection"
CAT_UNSUPPORTED = "syntax_or_unsupported"
CAT_POOL = "pool_state_error"
CAT_BEHAVIOR = "behavior_diff"

PYTEST_SUITES: Dict[str, str] = {
    "psycopg3": "test_psycopg3.py",
    "sqlalchemy": "test_sqlalchemy.py",
    "pgbouncer": "test_pgbouncer.py",
}


def classify_failure(suite: str, test_name: str, message: str) -> str:
    """Classify one ecosystem failure into an actionable friction bucket."""
    low = f"{test_name}\n{message}".lower()
    if suite == "pgbouncer" or any(k in low for k in ("pgbouncer", "discard all", "application_name", "prepared statement already exists")):
        return CAT_POOL
    if any(k in low for k in ("0a000", "not supported", "not implemented", "42601", "syntax error")):
        return CAT_UNSUPPORTED
    if any(k in low for k in (
        "pg_catalog", "information_schema", "inspector", "autoload", "get_columns",
        "get_foreign_keys", "get_indexes", "get_unique_constraints", "get_check_constraints",
        "databasemetadata", "gettables", "getcolumns", "getprimarykeys", "getindexinfo",
        "getimportedkeys", "getschemas",
        "pg_get_expr", "pg_get_indexdef", "pg_attribute", "pg_constraint", "pg_class",
        "column", "relation", "does not exist",
    )) and suite in ("sqlalchemy", "pgjdbc"):
        return CAT_CATALOG
    if any(k in low for k in (
        "protocol", "binary", "decode", "encode", "pipeline", "copy", "parse", "bind",
        "describe", "sync", "param", "indeterminate datatype", "42p18", "08p01", "invalid input syntax",
        "unexpected message", "prepared statement", "cursor", "portal",
    )):
        return CAT_PROTOCOL
    return CAT_BEHAVIOR


def parse_junit_xml(xml_path: Path, suite: str) -> Dict[str, object]:
    """Parse pytest JUnit XML output into normalized suite metrics."""
    passed = 0
    failed = 0
    skipped = 0
    failures: List[Dict[str, str]] = []
    if not xml_path.is_file():
        return {"suite": suite, "passed": 0, "failed": 0, "skipped": 0, "total": 0, "failures": []}

    root = ET.parse(xml_path).getroot()
    for tc in root.iter("testcase"):
        name = tc.attrib.get("name", "unknown")
        failure_el = tc.find("failure")
        error_el = tc.find("error")
        skip_el = tc.find("skipped")
        if skip_el is not None:
            skipped += 1
        elif failure_el is not None or error_el is not None:
            failed += 1
            el = failure_el if failure_el is not None else error_el
            summary_msg = (el.attrib.get("message") or "").strip()
            body_msg = (el.text or "").strip()
            classify_src = summary_msg or body_msg
            failures.append(
                {
                    "name": name,
                    "category": classify_failure(suite, name, classify_src),
                    "message": _excerpt(classify_src),
                }
            )
        else:
            passed += 1
    return {
        "suite": suite,
        "passed": passed,
        "failed": failed,
        "skipped": skipped,
        "total": passed + failed + skipped,
        "failures": failures,
    }


def parse_go_test_json(json_lines: str, suite: str = "pgx") -> Dict[str, object]:
    """Parse `go test -json` event stream into normalized suite metrics."""
    passed = 0
    failed = 0
    skipped = 0
    outputs: Dict[str, List[str]] = {}
    build_errors: List[str] = []
    package_failed = False
    failures: List[Dict[str, str]] = []

    for line in json_lines.splitlines():
        line = line.strip()
        if not line or not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        action = ev.get("Action")
        test = ev.get("Test")
        if not test:
            if action == "build-output":
                build_errors.append(str(ev.get("Output", "")))
            elif action == "fail":
                package_failed = True
            continue
        if action == "output":
            outputs.setdefault(test, []).append(str(ev.get("Output", "")))
        elif action == "pass":
            passed += 1
        elif action == "skip":
            skipped += 1
        elif action == "fail":
            failed += 1
            msg = "".join(outputs.get(test, [])).strip()
            failures.append(
                {
                    "name": test,
                    "category": classify_failure(suite, test, msg),
                    "message": _excerpt(msg),
                }
            )
    if package_failed and failed == 0:
        failed = 1
        msg = "".join(build_errors).strip() or "go test failed before running tests"
        failures.append(
            {
                "name": "build",
                "category": classify_failure(suite, "build", msg),
                "message": _excerpt(msg),
            }
        )
    return {
        "suite": suite,
        "passed": passed,
        "failed": failed,
        "skipped": skipped,
        "total": passed + failed + skipped,
        "failures": failures,
    }


def _excerpt(text: str, limit: int = 320) -> str:
    compact = re.sub(r"\s+", " ", text).strip()
    if len(compact) <= limit:
        return compact
    return compact[:limit - 3] + "..."


def render_markdown_report(summary: Dict[str, object]) -> str:
    suites = summary.get("suites", [])
    cat_counts = Counter()
    lines = [
        "# PostgreSQL Ecosystem Compatibility Report",
        "",
        f"- Target: `{summary.get('target_kind', 'unknown')}`",
        f"- Duration: `{summary.get('duration_sec', 0)}s`",
        "",
        "## Suite Summary",
        "",
        "| Suite | Total | Passed | Failed | Skipped | Status |",
        "| --- | ---: | ---: | ---: | ---: | --- |",
    ]
    for s in suites:
        if not isinstance(s, dict):
            continue
        for f in s.get("failures", []):
            cat_counts[f["category"]] += 1
        if s.get("passed", 0) == 0 and s.get("failed", 0) == 0 and s.get("skipped", 0) > 0:
            status = "SKIPPED"
        elif s.get("failed", 0) == 0 and s.get("total", 0) > 0:
            status = "PASS"
        else:
            status = "FAIL"
        lines.append(
            f"| `{s.get('suite')}` | {s.get('total', 0)} | {s.get('passed', 0)} | "
            f"{s.get('failed', 0)} | {s.get('skipped', 0)} | {status} |"
        )

    if cat_counts:
        lines.extend(["", "## Failure Categories", "", "| Category | Count |", "| --- | ---: |"])
        for cat, cnt in sorted(cat_counts.items(), key=lambda kv: (-kv[1], kv[0])):
            lines.append(f"| `{cat}` | {cnt} |")

        lines.extend(["", "## Failure Details", "", "| Suite | Test | Category | Error Excerpt |", "| --- | --- | --- | --- |"])
        for s in suites:
            for f in s.get("failures", []):
                msg = str(f.get("message", "")).replace("|", "\\|")
                lines.append(f"| `{s.get('suite')}` | `{f.get('name')}` | `{f.get('category')}` | {msg} |")
    lines.append("")
    return "\n".join(lines)


def _load_stop_process(repo_root: Path):
    spec = importlib.util.spec_from_file_location(
        "pg_regress_run", repo_root / "tests" / "pg_regress" / "run.py"
    )
    if spec is None or spec.loader is None:
        raise RuntimeError("Unable to load stop_process from tests/pg_regress/run.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod.stop_process


@contextmanager
def _managed_seekdb(
    repo_root: Path, seekdb_bin: Path, run_dir: Path, timeout_sec: int = 60
) -> Iterator[str]:
    stop_process = _load_stop_process(repo_root)
    run_dir.mkdir(parents=True, exist_ok=True)
    proc: Optional[subprocess.Popen] = None
    with (run_dir / "seekdb_server.log").open("w", encoding="utf-8") as log_fh:
        try:
            proc = subprocess.Popen(
                [str(seekdb_bin.resolve()), "--port=0"],
                cwd=str(run_dir),
                stdout=log_fh,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
            lock_file = run_dir / "run" / "instance.lock"
            deadline = time.monotonic() + timeout_sec
            dsn: Optional[str] = None
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    raise RuntimeError(f"seekdb exited early with code {proc.returncode}")
                if lock_file.is_file():
                    content = lock_file.read_text(encoding="ascii", errors="ignore")
                    m = re.fullmatch(rf"{proc.pid}\n([0-9]+)\n", content)
                    if m:
                        port = int(m.group(1))
                        dsn = f"postgresql://root@127.0.0.1:{port}/test?sslmode=disable"
                        break
                time.sleep(0.1)
            if dsn is None:
                raise RuntimeError("Timed out waiting for seekdb instance.lock")
            yield dsn
        finally:
            stop_process(proc)


def _run_pytest_suite(python_bin: str, test_file: Path, suite: str, output_dir: Path, env: Dict[str, str]) -> Dict[str, object]:
    xml_path = output_dir / f"{suite}.junit.xml"
    cmd = [python_bin, "-m", "pytest", "-q", f"--junitxml={xml_path}", str(test_file)]
    proc = subprocess.run(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, universal_newlines=True, timeout=300)
    (output_dir / f"{suite}.log").write_text(proc.stdout or "", encoding="utf-8")
    result = parse_junit_xml(xml_path, suite)
    result["exit_code"] = proc.returncode
    return result


def _pgx_test_cmd(go_bin: str, sqltest_dir: Path) -> List[str]:
    cmd = [go_bin, "-C", str(sqltest_dir), "test"]
    vendored_pgx = sqltest_dir / "vendor" / "github.com" / "jackc" / "pgx" / "v5" / "conn.go"
    if vendored_pgx.is_file():
        cmd.append("-mod=vendor")
    elif (sqltest_dir / "vendor").is_dir():
        cmd.append("-mod=readonly")
    cmd.extend(["-json", "-count=1", "../../tests/pg_ecosystem/pgx_compat_test.go"])
    return cmd


def _run_pgx_suite(go_bin: str, repo_root: Path, output_dir: Path, env: Dict[str, str]) -> Dict[str, object]:
    sqltest_dir = repo_root / "tools" / "sqltest"
    cmd = _pgx_test_cmd(go_bin, sqltest_dir)
    proc = subprocess.run(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, universal_newlines=True, timeout=300)
    raw = proc.stdout or ""
    (output_dir / "pgx.jsonl").write_text(raw, encoding="utf-8")
    result = parse_go_test_json(raw, suite="pgx")
    result["exit_code"] = proc.returncode
    return result


def _resolve_tool(binary: str) -> Optional[str]:
    if not binary:
        return None
    if Path(binary).is_file():
        return str(Path(binary))
    return shutil.which(binary)


def _pgjdbc_compile_cmd(
    java_bin: str,
    javac_bin: str,
    ecj_jar: str,
    pgjdbc_jar: Path,
    classes_dir: Path,
    source_file: Path,
) -> Optional[List[str]]:
    resolved_javac = _resolve_tool(javac_bin)
    if resolved_javac:
        return [
            resolved_javac, "-encoding", "UTF-8",
            "-cp", str(pgjdbc_jar), "-d", str(classes_dir), str(source_file),
        ]
    if ecj_jar and Path(ecj_jar).is_file():
        return [
            java_bin, "-jar", ecj_jar, "-1.8", "-encoding", "UTF-8", "-proc:none",
            "-cp", str(pgjdbc_jar), "-d", str(classes_dir), str(source_file),
        ]
    return None


def _run_pgjdbc_suite(
    java_bin: str,
    javac_bin: str,
    ecj_jar: str,
    pgjdbc_jar: str,
    suite_dir: Path,
    output_dir: Path,
    env: Dict[str, str],
) -> Dict[str, object]:
    log_path = output_dir / "pgjdbc.log"
    if not pgjdbc_jar:
        log_path.write_text(
            "Skipped pgjdbc suite: --pgjdbc-jar / PGJDBC_JAR not configured.\n",
            encoding="utf-8",
        )
        return {
            "suite": "pgjdbc",
            "passed": 0,
            "failed": 0,
            "skipped": 1,
            "total": 1,
            "failures": [],
            "exit_code": 0,
        }

    jar_path = Path(pgjdbc_jar)
    if not jar_path.is_file():
        msg = f"pgjdbc jar not found: {jar_path}"
        log_path.write_text(msg + "\n", encoding="utf-8")
        return {
            "suite": "pgjdbc",
            "passed": 0,
            "failed": 1,
            "skipped": 0,
            "total": 1,
            "failures": [{"name": "setup", "category": classify_failure("pgjdbc", "setup", msg), "message": _excerpt(msg)}],
            "exit_code": 1,
        }

    resolved_java = _resolve_tool(java_bin)
    if not resolved_java:
        msg = f"java runtime not found: {java_bin}"
        log_path.write_text(msg + "\n", encoding="utf-8")
        return {
            "suite": "pgjdbc",
            "passed": 0,
            "failed": 1,
            "skipped": 0,
            "total": 1,
            "failures": [{"name": "compile", "category": classify_failure("pgjdbc", "compile", msg), "message": _excerpt(msg)}],
            "exit_code": 1,
        }

    classes_dir = output_dir / "pgjdbc_classes"
    if classes_dir.exists():
        shutil.rmtree(classes_dir)
    classes_dir.mkdir(parents=True, exist_ok=True)
    source_file = suite_dir / "PgJdbcCompatTest.java"
    compile_cmd = _pgjdbc_compile_cmd(resolved_java, javac_bin, ecj_jar, jar_path, classes_dir, source_file)
    if compile_cmd is None:
        msg = "No Java compiler found; install javac or pass --ecj-jar / ECJ_JAR."
        log_path.write_text(msg + "\n", encoding="utf-8")
        return {
            "suite": "pgjdbc",
            "passed": 0,
            "failed": 1,
            "skipped": 0,
            "total": 1,
            "failures": [{"name": "compile", "category": classify_failure("pgjdbc", "compile", msg), "message": _excerpt(msg)}],
            "exit_code": 1,
        }

    comp = subprocess.run(
        compile_cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        universal_newlines=True, timeout=120,
    )
    if comp.returncode != 0:
        msg = (comp.stdout or "").strip() or f"Java compile failed with exit code {comp.returncode}"
        log_path.write_text(comp.stdout or "", encoding="utf-8")
        return {
            "suite": "pgjdbc",
            "passed": 0,
            "failed": 1,
            "skipped": 0,
            "total": 1,
            "failures": [{"name": "compile", "category": classify_failure("pgjdbc", "compile", msg), "message": _excerpt(msg)}],
            "exit_code": comp.returncode,
        }

    xml_path = output_dir / "pgjdbc.junit.xml"
    if xml_path.exists():
        xml_path.unlink()
    run_cmd = [
        resolved_java,
        "-cp", f"{classes_dir}{os.pathsep}{jar_path}",
        "PgJdbcCompatTest",
        str(xml_path),
    ]
    proc = subprocess.run(
        run_cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        universal_newlines=True, timeout=300,
    )
    log_path.write_text(proc.stdout or "", encoding="utf-8")
    result = parse_junit_xml(xml_path, "pgjdbc")
    if proc.returncode != 0 and int(result["failed"]) == 0:
        msg = (proc.stdout or "").strip() or f"pgjdbc exited with code {proc.returncode}"
        failures = list(result["failures"])
        failures.append({"name": "runtime", "category": classify_failure("pgjdbc", "runtime", msg), "message": _excerpt(msg)})
        result["failures"] = failures
        result["failed"] = 1
        result["total"] = max(int(result["total"]), 1)
    result["exit_code"] = proc.returncode
    return result


def main() -> int:
    suite_dir = Path(__file__).resolve().parent
    repo_root = suite_dir.parents[1]
    parser = argparse.ArgumentParser(description="Run PostgreSQL ecosystem compatibility suites.")
    parser.add_argument("--database", default="", help="Existing PostgreSQL DSN (e.g. postgres://user@127.0.0.1:5432/postgres?sslmode=disable)")
    parser.add_argument("--seekdb", default="", help="Path to seekdb binary to start automatically")
    parser.add_argument("--run-dir", default="", help="Runtime dir when using --seekdb")
    parser.add_argument("--output-dir", default="", help="Directory for summary.json and ecosystem_report.md")
    parser.add_argument("--suites", default="psycopg3,sqlalchemy,pgx,pgjdbc,pgbouncer", help="Comma-separated suite list")
    parser.add_argument("--python", default=sys.executable, help="Python interpreter with psycopg/SQLAlchemy/pytest")
    parser.add_argument("--go", default=shutil.which("go") or "go", help="Go toolchain binary")
    parser.add_argument("--java", default=shutil.which("java") or "java", help="Java runtime binary for pgjdbc")
    parser.add_argument("--javac", default=shutil.which("javac") or "", help="Optional javac compiler binary for pgjdbc")
    parser.add_argument("--ecj-jar", default=os.environ.get("ECJ_JAR", ""), help="Optional ECJ compiler jar fallback when javac is unavailable")
    parser.add_argument("--pgjdbc-jar", default=os.environ.get("PGJDBC_JAR", ""), help="Path to postgresql-*.jar for pgjdbc suite")
    parser.add_argument("--pgbouncer-url", default=os.environ.get("PGBOUNCER_URL", ""), help="PgBouncer DSN for pool_mode=transaction tests")
    args = parser.parse_args()

    if bool(args.database) == bool(args.seekdb):
        parser.error("Specify exactly one of --database or --seekdb")
    if args.seekdb and not args.run_dir:
        parser.error("--run-dir is required with --seekdb")

    if args.output_dir:
        output_dir = Path(args.output_dir).resolve()
    elif args.run_dir:
        output_dir = Path(args.run_dir).resolve() / "ecosystem_output"
    else:
        output_dir = (repo_root / "build" / "pg_ecosystem_output").resolve()
    output_dir.mkdir(parents=True, exist_ok=True)

    selected = [s.strip() for s in args.suites.split(",") if s.strip()]
    start = time.monotonic()

    def _run_selected(target_dsn: str) -> List[Dict[str, object]]:
        env = os.environ.copy()
        env["DATABASE_URL"] = target_dsn
        if args.pgbouncer_url:
            env["PGBOUNCER_URL"] = args.pgbouncer_url
        else:
            env.pop("PGBOUNCER_URL", None)

        out: List[Dict[str, object]] = []
        for suite in selected:
            if suite in PYTEST_SUITES:
                out.append(_run_pytest_suite(args.python, suite_dir / PYTEST_SUITES[suite], suite, output_dir, env))
            elif suite == "pgx":
                out.append(_run_pgx_suite(args.go, repo_root, output_dir, env))
            elif suite == "pgjdbc":
                out.append(_run_pgjdbc_suite(args.java, args.javac, args.ecj_jar, args.pgjdbc_jar, suite_dir, output_dir, env))
            else:
                raise ValueError(f"Unknown suite: {suite}")
        return out

    if args.seekdb:
        target_kind = "seekdb"
        with _managed_seekdb(repo_root, Path(args.seekdb), Path(args.run_dir).resolve()) as target_dsn:
            results = _run_selected(target_dsn)
    else:
        target_kind = "postgres"
        results = _run_selected(args.database)

    duration = round(time.monotonic() - start, 3)
    summary: Dict[str, object] = {
        "target_kind": target_kind,
        "duration_sec": duration,
        "suites": results,
    }
    (output_dir / "summary.json").write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    (output_dir / "ecosystem_report.md").write_text(render_markdown_report(summary), encoding="utf-8")

    for r in results:
        print(f"[ecosystem] suite={r['suite']} passed={r['passed']} failed={r['failed']} skipped={r['skipped']}")
    print(f"[ecosystem] report={output_dir / 'ecosystem_report.md'}")
    return 1 if any(int(r["failed"]) > 0 or int(r.get("exit_code", 0)) != 0 for r in results) else 0


if __name__ == "__main__":
    sys.exit(main())
