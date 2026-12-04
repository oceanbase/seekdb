"""Local deterministic model service; generates embeddings, never database results."""
import argparse
import hashlib
import json
import math
import os
import sqlite3
import tempfile
from pathlib import Path
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def inputs(body):
    if 'items' in body:
        return [(item['input_id'], {'type':item['input']['type'],
                 'value':item['input'][item['input']['type']]}) for item in body['items']]
    value = body.get('input')
    if isinstance(value, (str, dict)):
        value = [value]
    if not isinstance(value, list) or not value:
        raise ValueError('input must be a non-empty string, object or batch')
    normalized = []
    for item in value:
        if isinstance(item, str):
            normalized.append((None, {'type': 'text', 'value': item}))
        elif isinstance(item, dict):
            kind = item.get('type')
            content = item.get('value', item.get('text', item.get('image_uri')))
            if kind not in ('text', 'image_uri') or not isinstance(content, str):
                raise ValueError('typed input requires text/image_uri type and string value')
            normalized.append((item.get('input_id', item.get('id')), {'type': kind, 'value': content}))
        else:
            raise ValueError('unsupported input')
    return normalized


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--host', default='127.0.0.1')
    p.add_argument('--port', type=int, default=19130)
    p.add_argument('--dimension', type=int, default=32)
    p.add_argument('--latency-ms', type=float, default=0)
    p.add_argument('--max-inflight', type=int, default=64)
    p.add_argument('--audit', type=Path, required=True)
    p.add_argument('--fixture', type=Path, required=True, help='Frozen typed input/vector mapping; unknown inputs fail')
    args = p.parse_args()
    if not 1 <= args.dimension <= 4096 or args.latency_ms < 0 or args.max_inflight < 1:
        p.error('invalid dimension, latency or concurrency')
    args.audit.parent.mkdir(parents=True, exist_ok=True)
    audit = args.audit.open('x', buffering=1)
    lock = threading.Lock()
    capacity = threading.BoundedSemaphore(args.max_inflight)
    stats = dict(requests=0, completed=0, errors=0, rejected=0, inputs=0, inflight=0)
    token = os.environ.get('MM_MOCK_API_KEY')
    storage = tempfile.TemporaryDirectory(prefix='mm-model-fixture-')
    dbpath = str(Path(storage.name)/'mapping.sqlite')
    database = sqlite3.connect(dbpath)
    database.execute('CREATE TABLE mapping(model TEXT, kind TEXT, value TEXT, vector TEXT, PRIMARY KEY(model,kind,value))')
    with args.fixture.open() as stream:
        for line in stream:
            row = json.loads(line)
            vec = row['vector']
            if row['type'] not in ('text','image_uri') or len(vec)!=args.dimension or any(isinstance(x,bool) or not isinstance(x,(int,float)) or not math.isfinite(x) for x in vec) or sum(x*x for x in vec)==0:
                raise ValueError('invalid frozen vector')
            database.execute('INSERT INTO mapping VALUES(?,?,?,?)',
                (row['model'],row['type'],row['value'],json.dumps(vec)))
    database.commit(); database.close()
    def lookup(model,value):
        with sqlite3.connect('file:'+dbpath+'?mode=ro',uri=True) as db:
            result = db.execute('SELECT vector FROM mapping WHERE model=? AND kind=? AND value=?',
                                (model,value['type'],value['value'])).fetchone()
        if result is None:
            raise ValueError('unknown model or typed input; fixture must be frozen before load')
        return json.loads(result[0])

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def reply(self, status, data):
            payload = json.dumps(data, ensure_ascii=False, allow_nan=False).encode()
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def do_GET(self):
            if self.path not in ('/health', '/stats'):
                return self.reply(404, {'error': 'unknown path'})
            with lock:
                data = dict(stats)
            self.reply(200, dict(status='ok', dimension=args.dimension, **data))

        def do_POST(self):
            if token and self.headers.get('Authorization') != 'Bearer '+token:
                return self.reply(401, {'error': 'unauthorized'})
            if self.path not in ('/v1/embeddings', '/v1/chat/completions'):
                return self.reply(404, {'error': 'unknown path'})
            if not capacity.acquire(blocking=False):
                with lock:
                    stats['rejected'] += 1
                return self.reply(503, {'error': 'model capacity exceeded'})
            started = time.monotonic()
            event = dict(path=self.path, success=False, input_count=0)
            with lock:
                stats['requests'] += 1
                stats['inflight'] += 1
            try:
                self.connection.settimeout(15)
                size = int(self.headers.get('Content-Length', '0'))
                if not 0 < size <= 4*1024*1024:
                    raise ValueError('body size must be 1..4194304 bytes')
                raw = self.rfile.read(size)
                if len(raw) != size:
                    raise ValueError('incomplete body')
                body = json.loads(raw)
                if not isinstance(body,dict):raise ValueError('JSON object required')
                event['payload_sha256'] = hashlib.sha256(raw).hexdigest()
                if args.latency_ms:
                    time.sleep(args.latency_ms/1000)
                if self.path == '/v1/embeddings':
                    if body.get('dimensions', args.dimension) != args.dimension:
                        raise ValueError('dimensions does not match configured model')
                    batch = inputs(body)
                    if not batch or len(batch)>256:
                        raise ValueError('input batch must contain 1..256 items')
                    data = []
                    for index, (identifier, value) in enumerate(batch):
                        record = dict(object='embedding', index=index, embedding=lookup(body.get('model'),value))
                        if identifier is not None:
                            record['input_id'] = identifier
                        data.append(record)
                    event['input_count'] = len(batch)
                    response = dict(object='list', model=body.get('model','local-mock'),data=data,
                                    usage=dict(prompt_tokens=0,total_tokens=0))
                else:
                    messages = body.get('messages')
                    if not isinstance(messages,list) or not messages:
                        raise ValueError('messages must be a non-empty list')
                    content = messages[-1].get('content')
                    if not isinstance(content,str):
                        raise ValueError('completion content must be a string')
                    event['input_count'] = 1
                    response = dict(choices=[dict(index=0,message=dict(role='assistant',content='mock:'+content),
                                                  finish_reason='stop')])
                if 'items' in body and self.path == '/v1/embeddings':
                    response['items'] = [dict(input_id=r.get('input_id'),embedding=r['embedding'],status='ok') for r in data]
                self.reply(200,response)
                event['success'] = True
            except (ValueError, TypeError, KeyError) as error:
                self.reply(400,{'error':str(error)})
            except (OSError, TimeoutError):
                event['transport_error'] = True
            finally:
                event['elapsed_ms'] = (time.monotonic()-started)*1000
                with lock:
                    stats['inflight'] -= 1
                    stats['completed' if event['success'] else 'errors'] += 1
                    stats['inputs'] += event['input_count']
                    audit.write(json.dumps(event)+'\n')
                capacity.release()

    server = ThreadingHTTPServer((args.host,args.port),Handler)
    server.daemon_threads = False
    server.block_on_close = True
    print(json.dumps({'url': 'http://%s:%d' % server.server_address, 'dimension':args.dimension}),flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
        audit.close()
        storage.cleanup()


if __name__ == '__main__':
    main()
