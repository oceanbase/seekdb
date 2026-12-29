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

import sys
import tempfile
import unittest
from pathlib import Path

SUITE_DIR = Path(__file__).resolve().parent
if str(SUITE_DIR) not in sys.path:
    sys.path.insert(0, str(SUITE_DIR))

import run_ecosystem as eco


class TestEcosystemRunner(unittest.TestCase):
    def test_classify_failure_buckets(self) -> None:
        self.assertEqual(
            eco.classify_failure("psycopg3", "test_binary", "IndeterminateDatatype: 42P18"),
            eco.CAT_PROTOCOL,
        )
        self.assertEqual(
            eco.classify_failure("sqlalchemy", "test_inspector", "column pg_constraint.conkey does not exist"),
            eco.CAT_CATALOG,
        )
        self.assertEqual(
            eco.classify_failure("psycopg3", "test_x", "FeatureNotSupported: 0A000 not supported"),
            eco.CAT_UNSUPPORTED,
        )
        self.assertEqual(
            eco.classify_failure("pgbouncer", "test_pool", "DISCARD ALL failed"),
            eco.CAT_POOL,
        )
        self.assertEqual(
            eco.classify_failure("psycopg3", "test_cursor", 'InvalidCursorName: portal "srv_cur" does not exist'),
            eco.CAT_PROTOCOL,
        )
        self.assertEqual(
            eco.classify_failure("psycopg3", "test_math", "AssertionError: 1 != 2"),
            eco.CAT_BEHAVIOR,
        )
        self.assertEqual(
            eco.classify_failure("pgjdbc", "testDatabaseMetaDataIntrospection", "getImportedKeys missing FK"),
            eco.CAT_CATALOG,
        )
        self.assertEqual(
            eco.classify_failure("pgjdbc", "testServerCursorSetFetchSize", "PSQLException [SQLState=0A000]: suspended PostgreSQL portals are not supported"),
            eco.CAT_UNSUPPORTED,
        )

    def test_parse_junit_and_render_report(self) -> None:
        xml = """\
<?xml version="1.0" encoding="utf-8"?>
<testsuite name="pytest" tests="3" failures="1" skipped="1">
  <testcase name="test_ok" />
  <testcase name="test_skip"><skipped message="no url"/></testcase>
  <testcase name="test_reflect"><failure message="pg_get_expr failed">boom</failure></testcase>
</testsuite>
"""
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "sa.junit.xml"
            p.write_text(xml, encoding="utf-8")
            parsed = eco.parse_junit_xml(p, "sqlalchemy")
            self.assertEqual(parsed["passed"], 1)
            self.assertEqual(parsed["failed"], 1)
            self.assertEqual(parsed["skipped"], 1)
            self.assertEqual(parsed["failures"][0]["category"], eco.CAT_CATALOG)
            md = eco.render_markdown_report({
                "target_kind": "seekdb",
                "duration_sec": 1.2,
                "suites": [parsed, {"suite": "pgbouncer", "total": 2, "passed": 0, "failed": 0, "skipped": 2, "failures": []}],
            })
            self.assertIn("catalog_introspection", md)
            self.assertIn("test_reflect", md)
            self.assertIn("| `pgbouncer` | 2 | 0 | 0 | 2 | SKIPPED |", md)

    def test_parse_go_test_json(self) -> None:
        stream = "\n".join([
            '{"Action":"pass","Test":"TestA"}',
            '{"Action":"output","Test":"TestB","Output":"bad binary format\\n"}',
            '{"Action":"fail","Test":"TestB"}',
            '{"Action":"skip","Test":"TestC"}',
        ])
        parsed = eco.parse_go_test_json(stream, "pgx")
        self.assertEqual(parsed["passed"], 1)
        self.assertEqual(parsed["failed"], 1)
        self.assertEqual(parsed["skipped"], 1)
        self.assertEqual(parsed["failures"][0]["category"], eco.CAT_PROTOCOL)


    def test_parse_go_test_json_build_failure(self) -> None:
        stream = "\n".join([
            '{"Action":"build-output","Output":"cannot find package github.com/jackc/pgx/v5\\n"}',
            '{"Action":"build-fail"}',
            '{"Action":"fail","Package":"command-line-arguments"}',
        ])
        parsed = eco.parse_go_test_json(stream, "pgx")
        self.assertEqual(parsed["failed"], 1)
        self.assertEqual(parsed["total"], 1)
        self.assertEqual(parsed["failures"][0]["name"], "build")
        self.assertIn("pgx/v5", parsed["failures"][0]["message"])

    def test_pgx_cmd_detects_vendored_pgx_and_suite_registry(self) -> None:
        self.assertEqual(set(eco.PYTEST_SUITES), {"psycopg3", "sqlalchemy", "pgbouncer"})
        with tempfile.TemporaryDirectory() as tmp:
            sqltest_dir = Path(tmp)
            self.assertNotIn("-mod=vendor", eco._pgx_test_cmd("go", sqltest_dir))
            pgx_dir = sqltest_dir / "vendor" / "github.com" / "jackc" / "pgx" / "v5"
            pgx_dir.mkdir(parents=True)
            self.assertIn("-mod=readonly", eco._pgx_test_cmd("go", sqltest_dir))
            (pgx_dir / "conn.go").write_text("package pgx\n", encoding="utf-8")
            self.assertIn("-mod=vendor", eco._pgx_test_cmd("go", sqltest_dir))

    def test_pgjdbc_compile_cmd_and_missing_jar(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_javac = root / "javac"
            fake_javac.write_text("", encoding="utf-8")
            fake_ecj = root / "ecj.jar"
            fake_ecj.write_text("", encoding="utf-8")
            jar = root / "postgresql.jar"
            classes = root / "classes"
            src = root / "PgJdbcCompatTest.java"

            cmd_javac = eco._pgjdbc_compile_cmd("java", str(fake_javac), str(fake_ecj), jar, classes, src)
            self.assertIsNotNone(cmd_javac)
            self.assertEqual(cmd_javac[0], str(fake_javac))

            cmd_ecj = eco._pgjdbc_compile_cmd("java", "", str(fake_ecj), jar, classes, src)
            self.assertIsNotNone(cmd_ecj)
            self.assertEqual(cmd_ecj[:4], ["java", "-jar", str(fake_ecj), "-1.8"])

            self.assertIsNone(eco._pgjdbc_compile_cmd("java", "", "", jar, classes, src))

            skip_res = eco._run_pgjdbc_suite("java", "", "", "", root, root, {})
            self.assertEqual((skip_res["passed"], skip_res["failed"], skip_res["skipped"], skip_res["exit_code"]), (0, 0, 1, 0))

            missing_res = eco._run_pgjdbc_suite("java", "", "", str(root / "missing.jar"), root, root, {})
            self.assertEqual((missing_res["passed"], missing_res["failed"], missing_res["exit_code"]), (0, 1, 1))
            self.assertEqual(missing_res["failures"][0]["name"], "setup")


if __name__ == "__main__":
    unittest.main()
