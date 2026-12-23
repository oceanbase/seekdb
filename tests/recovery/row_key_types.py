"""Compare clustered keys against sorting the same values in an unindexed column."""

from pathlib import Path
import sys
from tempfile import TemporaryDirectory

from native_server import connect, server


# Use distinct keys. A missing row or a tie would invalidate the order comparison.
CASES = {
    'date': ['2025-11-21', '1900-01-01', '1970-01-01', '2001-01-01', 'infinity', '-infinity'],
    'timestamp': ['2025-11-21', '1900-01-01', '1970-01-01', '2024-03-04 03:00:00.001', 'infinity',
         '-infinity'],
    'timestamptz': ['2025-11-21 01:20:00+03', '1900-01-01', '1970-01-01', '2024-03-04 03:00:00.001',
         'infinity', '-infinity'],
    'time': ['01:20:00', '11:01:00.001', '00:00:00', '23:59:59.999'],
    'timetz': ['01:20:00+03', '11:01:00.001+05', '00:00:00-03', '23:59:59.999+00'],
    'inet': ['::1', '1.1.1.1/24', '10.0.0.1', '2.2.2.2', '1.1.1.1', '1.1.1.0/24', '1.1.1.1/8',
         '1.1.1.0'],
    'cidr': ['::1', '10.0.0.1', '2.2.2.2', '1.1.1.1', '1.1.1.0/24', '1.0.0.0/8', '1.1.1.0'],
    'macaddr': ['00:11:22:33:44:55', '00:11:22:33:44:56', 'aa:bb:cc:dd:ee:ff'],
    'bit varying': ['1', '0', '11', '01', '111', '10', '00'],
    'point': ['(2,2)', '(10,1)', '(1,2)'],
    'int4range': ['[1,2)', '[10,20)', '(,)', 'empty', '[2,8)'],
    'oidvector': ['1 2', '2', '10', '11 12'],
    'int2vector': ['1 2', '-8 1', '2', '10', '11 12'],
    'uuid': ['00000000-0000-0000-0000-000000000002', '00000000-0000-0000-0000-000000000010',
         'ffffffff-ffff-ffff-ffff-ffffffffffff'],
    'interval': ['1 day', '1 month', '-2 days', '4 hours', '35 days'],
    'pg_lsn': ['0/9', '0/10', '1/0', '0/F', '0/1'],
    'money': ['1.00', '10.20', '-1.01', '2.00'],
    'jsonb': ['null', 'false', '1.00', '10', '2', 'true', '[1]', '[1,2]', '{}', '{"foo":1}'],
}


def run(binary, data):
    directory = data / "cluster"
    log = data / "server.log"
    expected = {}
    with server(binary, directory, "", log) as port, connect(port, "") as db:
        for i, (kind, inputs) in enumerate(CASES.items()):
            table = f"typed_{i}"
            db.execute(f"CREATE TABLE {table}(k {kind} PRIMARY KEY, original {kind}, n int UNIQUE)")
            rows = ",".join(f"('{v}','{v}',{j})" for j, v in enumerate(inputs))
            db.execute(f"INSERT INTO {table} VALUES " + rows)
        db.execute("SET enable_indexscan=off")
        db.execute("SET enable_indexonlyscan=off")
        for i, (kind, inputs) in enumerate(CASES.items()):
            rows = db.execute(f"SELECT n,original::text FROM typed_{i} ORDER BY original").fetchall()
            assert sorted(n for n, _ in rows) == list(range(len(inputs))), (kind, rows)
            expected[kind] = rows

    with server(binary, directory, "", log) as port, connect(port, "") as db:
        db.execute("SET enable_seqscan=off")
        for i, kind in enumerate(CASES):
            table = f"typed_{i}"
            rows = db.execute(f"SELECT n,k::text FROM {table} ORDER BY k").fetchall()
            assert rows == expected[kind], (kind, rows, expected[kind])
            reverse = db.execute(f"SELECT n,k::text FROM {table} ORDER BY k DESC").fetchall()
            assert reverse == rows[::-1], (kind, reverse, rows)
            # Fetch by an independent integer index carrying this typed locator.
            n, value = rows[len(rows) // 2]
            fetched = db.execute(f"SELECT k::text FROM {table} WHERE n={n}").fetchall()
            assert fetched == [(value,)], (kind, fetched, value)


if __name__ == "__main__":
    with TemporaryDirectory() as tmp:
        run(Path(sys.argv[1]).resolve(strict=True), Path(tmp))
    print(f"Ordering, recovery and secondary lookups passed for {len(CASES)} key types")
