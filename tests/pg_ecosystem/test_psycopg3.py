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

"""Real psycopg v3 Extended Query, binary protocol, pipeline, cursor, and COPY tests."""

import datetime
import decimal
import os
import uuid

import psycopg
from psycopg.types.json import Jsonb
import pytest


def _dsn() -> str:
    dsn = os.environ.get("DATABASE_URL", "").strip()
    if not dsn:
        pytest.skip("DATABASE_URL is not set")
    return dsn


@pytest.fixture()
def conn():
    with psycopg.connect(_dsn(), autocommit=False) as c:
        yield c
        try:
            c.rollback()
        except psycopg.Error:
            pass


def _unique(prefix: str) -> str:
    return f"{prefix}_{uuid.uuid4().hex[:10]}"


def test_extended_query_prepared_reuse_and_param_inference(conn):
    tbl = _unique("eco_prep")
    with conn.cursor() as cur:
        cur.execute(f"CREATE TABLE {tbl} (id int4 PRIMARY KEY, val text, score numeric(10,2))")
        for i in range(1, 5):
            cur.execute(
                f"INSERT INTO {tbl} (id, val, score) VALUES (%s, %s, %s)",
                (i, f"row-{i}", decimal.Decimal(f"{i}.25")),
                prepare=True,
            )
        cur.execute(f"SELECT id, val, score FROM {tbl} WHERE id >= %s ORDER BY id", (3,), prepare=True)
        assert cur.fetchall() == [
            (3, "row-3", decimal.Decimal("3.25")),
            (4, "row-4", decimal.Decimal("4.25")),
        ]
        # Repeat execution on the same prepared statement with different parameters.
        cur.execute(f"SELECT id, val FROM {tbl} WHERE id = %s", (2,), prepare=True)
        assert cur.fetchone() == (2, "row-2")
        # Unknown NULL parameter inference in INSERT and SELECT.
        cur.execute(f"INSERT INTO {tbl} (id, val, score) VALUES (%s, %s, %s)", (5, None, None), prepare=True)
        cur.execute(f"SELECT val IS NULL, score IS NULL FROM {tbl} WHERE id = %s", (5,), prepare=True)
        assert cur.fetchone() == (True, True)


def test_binary_roundtrip_scalar_types(conn):
    uid = uuid.UUID("12345678-1234-5678-1234-567812345678")
    dt = datetime.date(2026, 12, 28)
    ts = datetime.datetime(2026, 12, 28, 17, 30, 45, 123456)
    tstz = datetime.datetime(2026, 12, 28, 9, 30, 45, 654321, tzinfo=datetime.timezone.utc)
    num = decimal.Decimal("1234567890.12345")
    raw = b"\x00\x01\x02\xfe\xffhello"
    tbl = _unique("eco_bin")

    with conn.cursor(binary=True) as cur:
        cur.execute(
            f"""
            CREATE TABLE {tbl} (
                c_bool bool,
                c_int2 int2,
                c_int4 int4,
                c_int8 int8,
                c_float4 float4,
                c_float8 float8,
                c_numeric numeric(20,5),
                c_text text,
                c_bytea bytea,
                c_date date,
                c_ts timestamp,
                c_tstz timestamptz,
                c_uuid uuid,
                c_jsonb jsonb,
                c_i4arr int4[],
                c_tarr text[]
            )
            """
        )
        cur.execute(
            f"""
            INSERT INTO {tbl} VALUES (
                %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s
            )
            """,
            (
                True,
                -32000,
                2147483647,
                -9000000000000000000,
                1.5,
                3.141592653589793,
                num,
                "hello-数据库",
                raw,
                dt,
                ts,
                tstz,
                uid,
                Jsonb({"k": "v", "nums": [1, 2, 3], "nested": {"ok": True}}),
                [1, None, 3],
                ["alpha", None, "gamma"],
            ),
            binary=True,
        )
        cur.execute(f"SELECT * FROM {tbl}", binary=True)
        row = cur.fetchone()
        assert row is not None
        assert row[0] is True
        assert row[1] == -32000
        assert row[2] == 2147483647
        assert row[3] == -9000000000000000000
        assert row[4] == pytest.approx(1.5)
        assert row[5] == pytest.approx(3.141592653589793)
        assert row[6] == num
        assert row[7] == "hello-数据库"
        assert row[8] == raw
        assert row[9] == dt
        assert row[10] == ts
        assert row[11] == tstz
        assert row[12] == uid
        assert row[13] == {"k": "v", "nums": [1, 2, 3], "nested": {"ok": True}}
        assert row[14] == [1, None, 3]
        assert row[15] == ["alpha", None, "gamma"]


def test_binary_roundtrip_nulls(conn):
    tbl = _unique("eco_bin_null")
    with conn.cursor(binary=True) as cur:
        cur.execute(f"CREATE TABLE {tbl} (a int4, b text, c numeric, d jsonb, e int4[])")
        cur.execute(f"INSERT INTO {tbl} VALUES (%s, %s, %s, %s, %s)", (None, None, None, None, None))
        cur.execute(f"SELECT a, b, c, d, e FROM {tbl}")
        assert cur.fetchone() == (None, None, None, None, None)


def test_pipeline_execution_and_error_recovery(conn):
    tbl = _unique("eco_pipe")
    with conn.cursor() as cur:
        cur.execute(f"CREATE TABLE {tbl} (id int4 PRIMARY KEY, label text)")
    conn.commit()

    with conn.pipeline():
        with conn.cursor() as cur:
            cur.execute(f"INSERT INTO {tbl} VALUES (%s, %s)", (1, "one"))
            cur.execute(f"INSERT INTO {tbl} VALUES (%s, %s)", (2, "two"))
            cur.execute(f"SELECT id, label FROM {tbl} ORDER BY id")
            rows = cur.fetchall()
            assert rows == [(1, "one"), (2, "two")]
    conn.commit()

    # Error inside pipeline must not desynchronize the connection after rollback.
    with pytest.raises(psycopg.Error):
        with conn.pipeline():
            with conn.cursor() as cur:
                cur.execute(f"INSERT INTO {tbl} VALUES (%s, %s)", (1, "dup"))
                cur.execute(f"INSERT INTO {tbl} VALUES (%s, %s)", (3, "after-err"))
    conn.rollback()

    with conn.cursor() as cur:
        cur.execute(f"SELECT count(*) FROM {tbl}")
        assert cur.fetchone() == (2,)
        cur.execute(f"DROP TABLE {tbl}")
    conn.commit()


def test_server_side_named_cursor_streaming(conn):
    tbl = _unique("eco_cur")
    with conn.cursor() as cur:
        cur.execute(f"CREATE TABLE {tbl} (id int4 PRIMARY KEY)")
        cur.execute(f"INSERT INTO {tbl} SELECT generate_series(1, 25)")

    collected = []
    with conn.cursor(name=_unique("srv_cur")) as cur:
        cur.execute(f"SELECT id FROM {tbl} ORDER BY id")
        while True:
            batch = cur.fetchmany(7)
            if not batch:
                break
            collected.extend(r[0] for r in batch)
    assert collected == list(range(1, 26))


def test_copy_text_and_binary_roundtrip(conn):
    tbl = _unique("eco_copy")
    with conn.cursor() as cur:
        cur.execute(f"CREATE TABLE {tbl} (id int4, name text)")
        with cur.copy(f"COPY {tbl} (id, name) FROM STDIN") as copy:
            for i in range(1, 6):
                copy.write_row((i, f"item-{i}"))
        out_rows = []
        with cur.copy(f"COPY {tbl} (id, name) TO STDOUT") as copy:
            for row in copy.rows():
                out_rows.append(row)
        assert out_rows == [(str(i), f"item-{i}") for i in range(1, 6)]

        # Binary COPY round-trip.
        cur.execute(f"TRUNCATE {tbl}")
        with cur.copy(f"COPY {tbl} (id, name) FROM STDIN (FORMAT BINARY)") as copy:
            copy.set_types(["int4", "text"])
            for i in range(10, 14):
                copy.write_row((i, f"bin-{i}"))
        cur.execute(f"SELECT id, name FROM {tbl} ORDER BY id")
        assert cur.fetchall() == [(i, f"bin-{i}") for i in range(10, 14)]


def test_transaction_savepoint_and_error_recovery(conn):
    tbl = _unique("eco_sp")
    with conn.cursor() as cur:
        cur.execute(f"CREATE TABLE {tbl} (id int4 PRIMARY KEY)")
        cur.execute(f"INSERT INTO {tbl} VALUES (1)")
        with pytest.raises(psycopg.errors.UniqueViolation):
            with conn.transaction():
                cur.execute(f"INSERT INTO {tbl} VALUES (2)")
                cur.execute(f"INSERT INTO {tbl} VALUES (1)")
        cur.execute(f"INSERT INTO {tbl} VALUES (3)")
        cur.execute(f"SELECT id FROM {tbl} ORDER BY id")
        assert cur.fetchall() == [(1,), (3,)]

        # Full failed transaction recovery without savepoint.
        with pytest.raises(psycopg.errors.DivisionByZero):
            cur.execute("SELECT 1 / 0")
        with pytest.raises(psycopg.errors.InFailedSqlTransaction):
            cur.execute("SELECT 1")
    conn.rollback()
    with conn.cursor() as cur:
        cur.execute("SELECT 42")
        assert cur.fetchone() == (42,)


def test_insert_returning_and_on_conflict(conn):
    tbl = _unique("eco_upsert")
    with conn.cursor() as cur:
        cur.execute(
            f"""
            CREATE TABLE {tbl} (
                id int4 GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
                k text UNIQUE NOT NULL,
                v int4 NOT NULL
            )
            """
        )
        cur.execute(
            f"INSERT INTO {tbl} (k, v) VALUES (%s, %s) RETURNING id, k, v",
            ("alpha", 1),
            prepare=True,
        )
        first_id, k, v = cur.fetchone()
        assert isinstance(first_id, int) and (k, v) == ("alpha", 1)

        cur.execute(
            f"""
            INSERT INTO {tbl} (k, v) VALUES (%s, %s)
            ON CONFLICT (k) DO UPDATE SET v = {tbl}.v + EXCLUDED.v
            RETURNING id, v
            """,
            ("alpha", 9),
            prepare=True,
        )
        assert cur.fetchone() == (first_id, 10)
