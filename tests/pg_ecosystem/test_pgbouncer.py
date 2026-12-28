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

"""PgBouncer transaction-pooling compatibility tests (enabled via PGBOUNCER_URL)."""

import concurrent.futures
import os
import uuid

import psycopg
import pytest


def _pool_dsn() -> str:
    dsn = os.environ.get("PGBOUNCER_URL", "").strip()
    if not dsn:
        pytest.skip("PGBOUNCER_URL is not configured")
    return dsn


def test_transaction_pooling_multiplex_and_set_local_isolation():
    dsn = _pool_dsn()
    tbl = f"eco_pgb_{uuid.uuid4().hex[:10]}"
    with psycopg.connect(dsn, autocommit=True, prepare_threshold=None) as admin:
        admin.execute(f"CREATE TABLE {tbl} (id int4 PRIMARY KEY, app text)")

    def worker(idx: int) -> tuple[str, str]:
        with psycopg.connect(dsn, autocommit=False, prepare_threshold=None) as conn:
            with conn.cursor() as cur:
                cur.execute(f"SET LOCAL application_name = 'worker_{idx}'")
                cur.execute("SHOW application_name")
                local_name = cur.fetchone()[0]
                cur.execute(f"INSERT INTO {tbl} VALUES (%s, %s)", (idx, local_name))
            conn.commit()
            with conn.cursor() as cur:
                cur.execute("SHOW application_name")
                after_commit = cur.fetchone()[0]
            conn.commit()
            return local_name, after_commit

    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            results = list(pool.map(worker, range(1, 9)))
        for idx, (local_name, after_commit) in enumerate(results, start=1):
            assert local_name == f"worker_{idx}"
            assert after_commit != f"worker_{idx}"
    finally:
        with psycopg.connect(dsn, autocommit=True, prepare_threshold=None) as admin:
            admin.execute(f"DROP TABLE IF EXISTS {tbl}")


def test_transaction_pooling_rollback_and_discard_all():
    dsn = _pool_dsn()
    with psycopg.connect(dsn, autocommit=False, prepare_threshold=None) as conn:
        with conn.cursor() as cur:
            with pytest.raises(psycopg.errors.DivisionByZero):
                cur.execute("SELECT 1 / 0")
        conn.rollback()
        with conn.cursor() as cur:
            cur.execute("SELECT %s::int4 + 1", (41,))
            assert cur.fetchone() == (42,)
        conn.commit()
    with psycopg.connect(dsn, autocommit=True, prepare_threshold=None) as conn:
        conn.execute("DISCARD ALL")
        assert conn.execute("SELECT 1").fetchone() == (1,)
