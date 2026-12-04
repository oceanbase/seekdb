"""Judge transport contract. Implement/translate it outside the database kernel.

This is a proposed organizer interface, NOT an existing seekdb HTTP API.
Fixed public test identities come from configuration, never from query JSON.
"""
import json
import urllib.error
import urllib.request
from pathlib import Path


class Adapter:
    def __init__(self, config_file):
        self.config = json.loads(Path(config_file).read_text())
        self.url = self.config['base_url'].rstrip('/')
        self.timeout = float(self.config.get('timeout_seconds', 10))
        if self.timeout <= 0:
            raise ValueError('timeout must be positive')
        # Verify identities at startup; no anonymous fallback.
        self.tokens = dict(self.config['identity_tokens'])
        if (set(self.tokens) != {'alice','bob','other_tenant','admin'}
                or any(not isinstance(v,str) or not v for v in self.tokens.values())
                or len(set(self.tokens.values())) != len(self.tokens)):
            raise ValueError('empty identity credentials')
        self.opener = urllib.request.build_opener(NoRedirect())

    def call(self, operation, body, identity, timeout=None):
        path = self.config['operations'][operation]
        if not path.startswith('/') or '..' in path or '?' in path:
            raise ValueError('invalid configured operation path')
        request = urllib.request.Request(self.url+path, data=json.dumps(body, allow_nan=False).encode(),
                    headers={'Content-Type': 'application/json', 'Authorization': 'Bearer '+self.tokens[identity]}, method='POST')
        # A separate opener avoids shared mutable request state in load workers.
        with urllib.request.build_opener(NoRedirect()).open(request, timeout=timeout or self.timeout) as response:
            payload = response.read(16*1024*1024+1)
            if len(payload) > 16*1024*1024:
                raise ValueError('adapter response exceeds 16 MiB')
            return json.loads(payload)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_args, **_kwargs):
        raise ValueError('adapter redirect rejected; do not forward identity credentials')


def search_body(query):
    keys = ('query_id','top_k','model_version','routes','filter','text_vector','image_vector','rerank','text','image_uri','mode')
    return {k: query[k] for k in keys if k in query}
