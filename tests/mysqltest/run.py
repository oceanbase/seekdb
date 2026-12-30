#!/usr/bin/env python3
"""Run product mysqltests with a local embedding fixture when selected."""
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread
import base64
import json
import os
import struct
import subprocess
import sys

ROOT = Path(__file__).resolve().parent
MODEL = 'Qwen/Qwen3-Embedding-0.6B@97b0c614be4d77ee51c0cef4e5f07c00f9eb65b3'


class Embeddings(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, status, value):
        body = json.dumps(value, ensure_ascii=False).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.path != '/v1/embeddings':
            return self.reply(404, {'error': 'unknown fixture endpoint'})
        if self.headers.get('Authorization') != 'Bearer abcdefghijklmnopqrstuvwxyz':
            return self.reply(401, {'error': 'invalid fixture key'})
        try:
            body = json.loads(self.rfile.read(int(self.headers.get('Content-Length', '0'))))
            model = body['model']
            inputs = body['input']
            inputs = [inputs] if isinstance(inputs, str) else inputs
            dimensions = body.get('dimensions', 1024)
            if (model not in (MODEL, 'Qwen/Qwen3-Embedding-0.6B') or
                    type(dimensions) is not int or not 1 <= dimensions <= 4096 or
                    not isinstance(inputs, list) or not inputs or
                    not all(isinstance(text, str) for text in inputs)):
                raise ValueError('invalid embedding request')
            if model == MODEL:
                if dimensions != 1024:
                    raise ValueError('pinned fixture requires 1024 dimensions')
                vectors = [self.server.vectors[text] for text in inputs]
            else:
                # DDL/DML fixture only: not a semantic ranking oracle.
                vectors = [[round((i + 1) * .02, 2) for i in range(dimensions)] for _ in inputs]
            if body.get('encoding_format') == 'base64':
                vectors = [base64.b64encode(struct.pack('<' + 'f' * dimensions, *v)).decode('ascii') for v in vectors]
        except (KeyError, ValueError, TypeError, AttributeError) as error:
            return self.reply(400, {'error': {'message': str(error)}})
        self.reply(200, {'data': [{'index': i, 'embedding': vector} for i, vector in enumerate(vectors)]})


@contextmanager
def provider():
    fixture = ROOT / 'cases/vector_index/data/qwen3_embedding_97b0c614.json'
    with ThreadingHTTPServer(('127.0.0.1', 0), Embeddings) as server:
        server.vectors = json.loads(fixture.read_text(encoding='utf-8'))['vectors']
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield f'http://127.0.0.1:{server.server_port}'
        finally:
            server.shutdown()
            worker.join()


def needs_provider(name):
    suite, dot, case = name.rpartition('.')
    path = ROOT / 'cases' / suite / 't' / f'{case}.test' if dot else ROOT / 'cases/t' / f'{name}.test'
    return b'--source include/ai_mock.inc' in path.read_bytes().splitlines()


def main():
    runner, *args = sys.argv[1:]
    if '--list-cases' in args or '-list-cases' in args:
        return subprocess.call([runner, *args])
    names = subprocess.check_output([runner, *args, '--list-cases'], text=True).splitlines()
    if not any(needs_provider(name) for name in names):
        return subprocess.call([runner, *args])
    with provider() as url:
        env = os.environ.copy()
        env['SQLTEST_VAR_AI_MOCK_URL'] = url
        env['NO_PROXY'] = env['no_proxy'] = ','.join(filter(None, (env.get('no_proxy', env.get('NO_PROXY', '')), '127.0.0.1')))
        return subprocess.call([runner, *args], env=env)


if __name__ == '__main__':
    sys.exit(main())
