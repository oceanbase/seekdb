"""Run the multimodal mysqltest suite, preserving .result expectations.

Uses an existing isolated local instance; never records expected results.
Connection credentials are read by mysqltest from --defaults-extra-file.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[5]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--source', type=Path, default=Path(os.environ.get('SEEKDB_SOURCE', ROOT)),
                   help='target checkout supplying SQL cases, helpers and dependencies')
    p.add_argument('--mysqltest', required=True, type=Path)
    p.add_argument('--defaults-file', required=True, type=Path)
    p.add_argument('--file-dir', required=True, type=Path, help='fresh writable directory on local database host')
    p.add_argument('--output', required=True, type=Path)
    p.add_argument('--case', action='append', help='default all cases')
    p.add_argument('--timeout', type=float, default=180)
    args = p.parse_args()
    source = args.source.resolve()
    suite = source/'tools/deploy/mysql_test/test_suite/multimodal_search'
    if not args.defaults_file.is_file():
        p.error('defaults-file does not exist: ' + str(args.defaults_file))
    if not args.mysqltest.is_file():
        p.error('mysqltest executable does not exist: ' + str(args.mysqltest))
    if not (source/'src').is_dir() or not (suite/'t').is_dir():
        p.error('--source must point to the target seekdb checkout')
    available = {p.stem:p for p in (suite/'t').glob('*.test')}
    selected = args.case or sorted(available)
    if not selected or set(selected)-available.keys():
        p.error('unknown case')
    if any(c in str(args.file_dir) for c in "'\n\r\\$"):
        p.error('file-dir contains SQL/mysqltest metacharacters')
    args.output.mkdir(parents=True, exist_ok=False)
    args.file_dir.mkdir(parents=True, exist_ok=False)
    env = os.environ.copy()
    env['OBSERVER_DIR'] = str(args.file_dir.resolve())
    mock = source/'tools/deploy/mysql_test/test_suite/ai_function/include/ai_column_mock.py'
    results = []
    needs_mock = bool({'ai_dependency_rollback', 'typed_embedding_input'} & set(selected))
    try:
        for name in selected:
            case_output = args.output/name
            case_output.mkdir()
            with tempfile.TemporaryDirectory(prefix='mm-mysqltest-') as temporary:
                command = [str(args.mysqltest.resolve()), '--defaults-extra-file='+str(args.defaults_file.resolve()),
                           '--silent', '--test-file='+str(available[name]),
                           '--result-file='+str(suite/'r/mysql'/(name+'.result')),
                           '--tmpdir='+temporary, '--logdir='+str(case_output.resolve())]
                with (case_output/'runner.log').open('w') as log:
                    try:
                        result = subprocess.run(command, cwd=source/'tools/deploy', env=env, stdout=log, stderr=subprocess.STDOUT, timeout=args.timeout)
                        status = 'passed' if result.returncode==0 else 'failed'
                    except subprocess.TimeoutExpired:
                        status = 'timeout'
                results.append({'case':name,'status':status})
                print(name+': '+status, flush=True)
    finally:
        if needs_mock:
            subprocess.run([sys.executable,str(mock),'stop','19129'], check=True)
        (args.output/'summary.json').write_text(json.dumps(results,indent=2)+'\n')
    return 0 if len(results)==len(selected) and all(r['status']=='passed' for r in results) else 1


if __name__=='__main__':
    raise SystemExit(main())
