"""Check independent installation and component identity over the PG protocol."""
import os
from pathlib import Path
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time


def check(binary, package, directory, standard=False):
    root = directory / "plugins"
    root.mkdir()
    with socket.socket() as listener:
        listener.bind(("0.0.0.0", 0))
        port = str(listener.getsockname()[1])
    env = dict(os.environ, SEEKDB_PLUGIN_DIR=str(root), SEEKDB_ROOT_PASSWORD="")
    if standard:
        env.pop("SEEKDB_PLUGIN_DIR")
    server = subprocess.Popen([binary, "--port=" + port], cwd=directory, env=env)

    def sql(statement, error=None, database="test"):
        result = subprocess.run(
            ["psql", "-XAtqw", "-v", "ON_ERROR_STOP=1", "-v", "VERBOSITY=verbose",
             "-h", "127.0.0.1", "-p", port, "-U", "root", "-d", database, "-c", statement],
            text=True, capture_output=True, timeout=240)
        if error:
            assert result.returncode and error in result.stderr, result
        else:
            assert not result.returncode, result.stderr
        return result.stdout.strip()

    try:
        for _ in range(1800):
            assert server.poll() is None
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=1):
                    break
            except OSError:
                time.sleep(0.1)
        count = "SELECT count(*) FROM pg_language WHERE lanname='plpgsql'"
        if standard:
            assert sql(count) == "1"
            sql("CREATE FUNCTION answer() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 42; END $$")
            assert sql("SELECT answer()") == "42"
            sql("CREATE DATABASE with_language")
            assert sql(count, database="with_language") == "1"
            sql("DROP EXTENSION plpgsql CASCADE")
            assert sql(count) == "0"
            assert sql(count, database="with_language") == "1"
            print("standard bootstrap and database isolation passed")
            return
        assert sql(count) == "0"
        assert sql("SELECT 6*7") == "42"
        if (package.parent / "math").is_dir():
            shutil.copytree(package.parent / "math", root / "math")
            for _ in range(2):
                sql("CREATE EXTENSION math")
                assert sql("SELECT wasm_add(2::float8,3::float8), wasm_sub(4::float8,1::float8), "
                           "wasm_in_range(2::float8,1::float8,3::float8), "
                           "wasm_add(NULL::float8,2::float8) IS NULL") == "5|3|t|t"
                sql("DROP EXTENSION math CASCADE")
            print("scalar installation, calls and reinstall passed")
        sql("CREATE EXTENSION plpgsql", "0A000")
        shutil.copytree(package, root / "plpgsql")
        script = root / "plpgsql/plpgsql--1.0.sql"
        body = script.read_text()
        script.write_text(body + "DROP TABLE not_allowed;")
        sql("CREATE EXTENSION plpgsql", "22023")
        assert sql(count) == "0"
        script.write_text("-- language package\n" + body)
        wasm = root / "plpgsql/plpgsql.wasm"
        original = wasm.read_bytes()
        if (root / "math/math.wasm").exists():
            shutil.copyfile(root / "math/math.wasm", wasm)
            sql("CREATE EXTENSION plpgsql", "38000")
            assert sql(count) == "0"
        wasm.write_bytes(b"bad")
        sql("CREATE EXTENSION plpgsql", "38000")
        assert sql(count) == "0"
        wasm.write_bytes(original)
        start = time.monotonic()
        sql("CREATE EXTENSION plpgsql")
        print(f"cold install {time.monotonic()-start:.3f}s", flush=True)
        sql("CREATE FUNCTION answer() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 42; END $$")
        assert sql("SELECT answer()") == "42"
        # This finite scalar loop used to exhaust the per-call fuel allowance.
        sql("""CREATE FUNCTION sum_scalar(n int) RETURNS bigint LANGUAGE plpgsql AS $$
            DECLARE s bigint := 0;
            BEGIN FOR i IN 1..n LOOP s := s+i; END LOOP; RETURN s; END $$""")
        assert sql("SELECT sum_scalar(10000)") == "50005000"
        wasm.unlink()
        sql("SELECT answer()", "42704")
        wasm.write_bytes(original + b"x")
        sql("SELECT answer()", "38000")
        wasm.write_bytes(original)
        samples = []
        for _ in range(5):
            start = time.monotonic()
            assert sql("SELECT answer() FROM generate_series(1,20)") == "\n".join(["42"] * 20)
            samples.append(time.monotonic() - start)
        print(f"20 warm rows with psql startup, median of 5 {statistics.median(samples):.3f}s", flush=True)
        sql("DROP EXTENSION plpgsql CASCADE")
        assert sql(count) == "0"
        sql("CREATE EXTENSION plpgsql")
        assert sql(count) == "1"
        sql("DROP EXTENSION plpgsql CASCADE")
        # A second installation with a different name and OID exercises
        # catalog dispatch even after the default language has disappeared.
        other = root / "testpl"
        other.mkdir()
        for source in package.iterdir():
            dest = other / source.name.replace("plpgsql", "testpl")
            if source.suffix == ".wasm":
                shutil.copyfile(source, dest)
            else:
                dest.write_text(source.read_text().replace("plpgsql", "testpl"))
        sql("CREATE EXTENSION testpl")
        sql("CREATE TABLE log_data(n int)")
        sql("CREATE PROCEDURE add_n(v int) LANGUAGE testpl AS $$ BEGIN INSERT INTO log_data VALUES (v); END $$")
        sql("CALL add_n(7)")
        assert sql("SELECT n FROM log_data") == "7"
        sql("DO LANGUAGE testpl $$ BEGIN NULL; END $$")
        sql("DROP EXTENSION testpl CASCADE")
        print("language package lifecycle passed")
    finally:
        server.terminate()
        server.wait(timeout=15)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        check(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), Path(temp))
    if Path(sys.argv[2]).resolve() == Path(sys.argv[1]).resolve().parent / "plugins/plpgsql":
        with tempfile.TemporaryDirectory() as temp:
            check(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), Path(temp), standard=True)
