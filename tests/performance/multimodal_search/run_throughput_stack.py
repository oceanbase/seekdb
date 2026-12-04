"""Run the local single-round benchmark and stop its foreground processes."""
import argparse
from contextlib import ExitStack
import fcntl
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=45)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def ready(label, probe, children, timeout):
    started = time.monotonic()
    deadline = started + timeout
    next_notice = started + 10
    print(f"Waiting for {label}...", flush=True)
    while True:
        for name, process in children.items():
            if process.poll() is not None:
                raise RuntimeError(f'{name} exited ({process.returncode}); see {name}.log')
        try:
            if probe():
                print(f"{label} ready ({time.monotonic() - started:.0f}s)", flush=True)
                return
        except (OSError, ValueError) as exc:
            detail = str(exc)
        else:
            detail = 'waiting for readiness'
        if time.monotonic() >= deadline:
            raise RuntimeError(f'{label} startup timeout: {detail}')
        if time.monotonic() >= next_notice:
            print(f"Waiting for {label}... {time.monotonic() - started:.0f}s", flush=True)
            next_notice = time.monotonic() + 10
        time.sleep(1)


def monitor(test, children, path):
    stage = 'Starting benchmark'
    started = time.monotonic()
    next_notice = started + 10
    with path.open(encoding='utf-8', errors='replace') as log:
        while True:
            finished = test.poll() is not None
            for line in log:
                print(line.rstrip(), flush=True)
                if line.startswith('['):
                    stage = line.rstrip()
                    started = time.monotonic()
                    next_notice = started + 10
            if finished:
                return
            for name in ('seekdb', 'mock', 'adapter'):
                if children[name].poll() is not None:
                    raise RuntimeError(f'{name} stopped during benchmark; see {name}.log')
            now = time.monotonic()
            if now >= next_notice:
                print(f'{stage} ... {now - started:.0f}s elapsed', flush=True)
                next_notice = now + 10
            time.sleep(0.5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--performance-dir', type=Path, default=HERE/'benchmark', help='directory containing throughput.py and mock_ai.py')
    parser.add_argument('--base-dir', type=Path, default=ROOT/'build/mm-regression-instance')
    parser.add_argument('--binary', type=Path, default=ROOT/'build/bin/src/observer/seekdb')
    args = parser.parse_args()
    import pymysql

    out = Path(tempfile.mkdtemp(prefix='mm-stack-'))
    print(f'Logs and results: {out}', flush=True)
    config = json.loads((HERE/'config/database.local.json').read_text())
    config['dataset'] = str((HERE/'config'/config['dataset']).resolve(strict=True))
    config['evidence'] = str(out/'evidence')
    server_config = out/'database.json'
    server_config.write_text(json.dumps(config))
    dataset = Path(config['dataset'])
    manifest = json.loads((dataset/'manifest.json').read_text())
    driver = args.performance_dir.resolve()/'throughput.py'
    mock = driver.with_name('mock_ai.py')
    binary = args.binary.resolve(strict=True)
    base = args.base_dir.resolve()
    base.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env.pop('MM_MOCK_API_KEY', None)
    dsn = dict(host='127.0.0.1', port=2881, user='root')
    env[config['dsn_env']] = json.dumps(dsn)
    py = [sys.executable, '-u', '-B']
    children = {}

    def interrupted(signum, frame):
        raise SystemExit(128 + signum)

    def sql_ready():
        with pymysql.connect(**dsn, connect_timeout=2, read_timeout=2) as conn:
            with conn.cursor() as cur:
                cur.execute('SELECT 1')
                return cur.fetchone() == (1,)

    def probe_sql():
        try:
            return sql_ready()
        except pymysql.OperationalError:
            return False

    def http_json(req):
        with urllib.request.urlopen(req, timeout=3) as response:
            return json.load(response)

    with ExitStack() as stack:
        lock = stack.enter_context((base/'.throughput-stack.lock').open('a'))
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        pidfile = base/'run/seekdb.pid'
        if pidfile.exists() and Path('/proc', pidfile.read_text().strip(), 'exe').exists():
            raise RuntimeError(f'Instance already running: {pidfile}')
        for port in (2881, 19130, 18080):
            with socket.socket() as sock:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                sock.bind(('127.0.0.1', port))

        def start(name, command):
            log = stack.enter_context((out/f'{name}.log').open('w'))
            process = subprocess.Popen(command, env=env, stdout=log, stderr=subprocess.STDOUT,
                                       start_new_session=True)
            stack.callback(stop, process)
            children[name] = process
            print(f'Started {name} (PID {process.pid})', flush=True)
            return process

        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            signal.signal(sig, interrupted)
        db = start('seekdb', [binary, '--nodaemon', f'--base-dir={base}', '--port=2881'])
        env[config['database_pid_env']] = str(db.pid)
        start('mock', py + [mock, '--host', '127.0.0.1', '--port', '19130',
              '--fixture', dataset/manifest['mock_fixture'], '--dimension', str(manifest['model_dimension']),
              '--audit', out/'mock-requests.jsonl'])
        ready('Mock AI', lambda: http_json(config['mock_url']+'/health')['status']=='ok', children, 120)
        ready('seekdb SQL', probe_sql, children, 300)
        start('adapter', py + [HERE/'database_adapter.py', '--config', server_config])
        req = urllib.request.Request('http://127.0.0.1:18080/capabilities', data=b'{}',
              headers={'Authorization': 'Bearer '+config['identity_tokens']['admin'], 'Content-Type':'application/json'})
        ready('adapter', lambda: http_json(req).get('database_ai_columns') is True, children, 600)
        test = start('throughput', py + [driver, '--manifest', dataset/'manifest.json',
                     '--adapter', HERE/'config/adapter.local.json', '--output', out/'benchmark'])
        monitor(test, children, out/'throughput.log')
        print(f'Benchmark exit {test.returncode}; results in {out}/benchmark', flush=True)
        return test.returncode


if __name__ == '__main__':
    sys.exit(main())
