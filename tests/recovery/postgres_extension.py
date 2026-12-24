#!/usr/bin/env python3
"""Exercise extension installation with a server-local PL/pgSQL package."""
import os
from pathlib import Path
import signal
import sys
import tempfile
from unittest.mock import patch

import psycopg

from native_server import connect, server


def main(binary):
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        root = work / "extensions"
        package = root / "arithmetic"
        package.mkdir(parents=True)
        (package / "arithmetic.control").write_text("default_version = '1.0'\n")
        (package / "arithmetic--1.0.sql").write_text("""
            CREATE FUNCTION twice(x int) RETURNS int NOT LEAKPROOF LANGUAGE plpgsql AS $$
            BEGIN
                RETURN x * 2;
            END;
            $$;
        """)
        with patch.dict(os.environ, SEEKDB_PLUGIN_DIR=str(root)), \
                server(binary, work, None, work / "log", signal.SIGTERM) as port, \
                connect(port, None) as db:
            names = {row[0] for row in db.execute("SELECT name FROM pg_available_extensions()")}
            assert {"arithmetic", "pgcrypto", "pg_trgm"} <= names
            db.execute("CREATE EXTENSION pgcrypto")
            db.execute("CREATE EXTENSION arithmetic")
            assert db.execute("SELECT twice(21)").fetchone() == (42,)
            db.execute("DROP EXTENSION arithmetic")
            assert db.execute("SELECT count(*) FROM pg_extension WHERE extname = 'pgcrypto'").fetchone() == (1,)
            db.execute("DROP EXTENSION pgcrypto")
            try:
                db.execute("SELECT twice(21)")
            except psycopg.errors.UndefinedFunction:
                pass
            else:
                raise AssertionError("DROP EXTENSION left twice(int) callable")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
