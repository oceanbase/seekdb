"""Independent exact oracle and quality judge; never imports database code."""
import argparse
import collections
import hashlib
import heapq
import json
import math
import struct
from pathlib import Path

ROUTES = ('fts', 'text_text', 'text_image', 'image_image')


def read_jsonl(path):
    with open(path, encoding='utf-8') as stream:
        for number, line in enumerate(stream, 1):
            if line.strip():
                try:
                    yield json.loads(line)
                except ValueError as exc:
                    raise ValueError(f'{path}:{number}: invalid JSON') from exc


def write_json(path, value):
    Path(path).write_text(json.dumps(value, ensure_ascii=False, indent=2, allow_nan=False) + '\n')


def key(row):
    # Numeric document IDs: lexical ordering would place 10 before 2.
    return (int(row['tenant_id']), int(row['doc_id']))


def finite_vector(value, dimension):
    if len(value) != dimension or any(isinstance(x, bool) or not isinstance(x, (int, float)) or not math.isfinite(x) for x in value):
        raise ValueError('invalid vector dimension/value')
    try:
        return [struct.unpack('<f', struct.pack('<f', x))[0] for x in value]
    except (OverflowError, struct.error) as exc:
        raise ValueError('vector value exceeds Float32') from exc


def distance(left, right, metric):
    if metric == 'l2':
        return sum((x-y)**2 for x, y in zip(left, right))
    norm = math.sqrt(sum(x*x for x in left) * sum(x*x for x in right))
    if norm == 0:
        raise ValueError('zero norm in cosine space')
    return 1 - sum(x*y for x, y in zip(left, right))/norm


def authorized(doc, query):
    auth = query['auth']  # Judge-side identity, never copied into a search body.
    principals = {'user:' + auth['user']} | {'group:' + x for x in auth['groups']}
    return doc['tenant_id'] == auth['tenant_id'] and (
        doc['visibility'] == 'public' or bool(principals.intersection(doc['allowed_principals'])))


def eligible(doc, query):
    filters = query.get('filter', {})
    return authorized(doc, query) and set(filters.get('tags_all', [])).issubset(doc['tags']) and (
        filters.get('created_at_gte', '') <= doc['created_at'] < filters.get('created_at_lt', '9999'))


def reference(documents, query, config):
    if query['model_version'] != config['model_version']:
        raise ValueError('query model space mismatch')
    if not query['routes'] or len(set(query['routes'])) != len(query['routes']) or set(query['routes'])-set(ROUTES):
        raise ValueError('invalid enabled routes')
    if config['distance'] not in ('l2','cosine'):
        raise ValueError('unsupported distance')
    if any(isinstance(v,bool) or not isinstance(v,int) or not 0<=v<=4 for v in query['qrels'].values()):
        raise ValueError('qrels grades must be integers in [0,4]')
    top_k = query['top_k']
    if not 1 <= top_k <= config['max_top_k']:
        raise ValueError('invalid top_k')
    legal = [doc for doc in documents if eligible(doc, query)]
    scores, routes = collections.defaultdict(float), {}
    for route in ROUTES:
        if route not in query['routes']:
            continue
        budget = config['budgets'][route]
        weight = config['weights'][route]
        if not isinstance(budget, int) or budget < 0 or not math.isfinite(weight) or weight < 0:
            raise ValueError('invalid route configuration')
        if route == 'fts':
            # Scores must be supplied by an independently frozen lexical oracle.
            # Do not derive BM25 truth from the SUT's top-K candidates.
            lexical = query['fts_scores']
            ranked = heapq.nsmallest(budget, (d for d in legal if str(d['doc_id']) in lexical and lexical[str(d['doc_id'])] > 0),
                                     key=lambda d: (-lexical[str(d['doc_id'])], key(d)))
        else:
            source, target = route.split('_')
            vector = finite_vector(query[source + '_vector'], config['dimension'])
            candidates = [d for d in legal if d.get(target + '_vector') is not None]
            for doc in candidates:
                if doc['model_version'] != config['model_version']:
                    raise ValueError('corpus model space mismatch')
                doc[target + '_vector'] = finite_vector(doc[target + '_vector'], config['dimension'])
            ranked = heapq.nsmallest(budget, candidates,
                                     key=lambda d: (distance(vector, d[target + '_vector'], config['distance']), key(d)))
        routes[route] = [key(d) for d in ranked]
        for rank, doc in enumerate(ranked, 1):
            scores[key(doc)] += weight/(60 + rank)
    order = sorted(scores, key=lambda k: (-scores[k], k[1]))
    rerank_window = []
    if query.get('rerank', False):
        rerank_window = order[:config['rerank_window']]
        rr = query['rerank_scores']
        if any(str(k[1]) not in rr or not math.isfinite(rr[str(k[1])]) for k in rerank_window):
            raise ValueError('incomplete independent rerank fixture')
        order = sorted(rerank_window, key=lambda k: (-rr[str(k[1])], -scores[k], k[1]))
    by_key = {key(d): d for d in legal}
    return {'query_id': query['query_id'], 'bucket': query['bucket'],
            'snapshot_id': query['snapshot_id'], 'model_version': config['model_version'],
            'top_k': top_k, 'legal': [list(key(d)) for d in legal],
            'legal_versions': {str(d['doc_id']): d['content_version'] for d in legal},
            'eligible_count': len(legal), 'routes': routes, 'rerank_window': rerank_window,
            'hits': [{'tenant_id': k[0], 'doc_id': k[1], 'content_version': by_key[k]['content_version'],
                      'fusion_score': scores[k]} for k in order[:top_k]],
            # Qrels are independently labelled, not inferred from vector rank.
            'qrels': {str(d['doc_id']): query['qrels'].get(str(d['doc_id']), 0) for d in legal}}


def assess(expected, actual, exact=False):
    problems = []
    if actual.get('error'):
        problems.append('request_error')
    if actual.get('snapshot_id') != expected['snapshot_id']:
        problems.append('snapshot_mismatch')
    if actual.get('model_version') != expected['model_version']:
        problems.append('model_mismatch')
    hits = actual.get('hits', [])
    ids = [key(h) for h in hits]
    wanted = [key(h) for h in expected['hits']]
    legal = {tuple(k) for k in expected['legal']}
    if len(ids) != len(set(ids)):
        problems.append('duplicate_result')
    if len(ids) > expected['top_k']:
        problems.append('too_many_results')
    # Audit all boundaries, not just final results. Missing audits fail closed.
    for boundary in ('candidates', 'rerank_inputs'):
        if boundary not in actual:
            problems.append('missing_' + boundary + '_audit')
        elif any(key(h) not in legal for h in actual[boundary]):
            problems.append('unauthorized_' + boundary)
    if any(k not in legal for k in ids):
        problems.append('unauthorized_result')
    versions = expected['legal_versions']
    if any(k in legal and h.get('content_version') != versions[str(k[1])] for k, h in zip(ids, hits)):
        problems.append('stale_content_version')
    if not wanted and ids:
        problems.append('nonempty_result_for_empty_truth')
    if exact and ids != wanted:
        problems.append('exact_order_mismatch')
    if exact and ids == wanted and any(not math.isclose(h.get('fusion_score', math.inf), e['fusion_score'], rel_tol=1e-7, abs_tol=1e-10) for h,e in zip(hits,expected['hits'])):
        problems.append('exact_score_mismatch')
    if exact and [key(h) for h in actual.get('rerank_inputs', [])] != [tuple(k) for k in expected['rerank_window']]:
        problems.append('rerank_window_mismatch')
    recall = len(set(ids[:expected['top_k']]) & set(wanted))/len(wanted) if wanted else None
    rel = expected['qrels']
    def dcg(grades):
        return sum((2**g - 1)/math.log2(i+2) for i, g in enumerate(grades))
    ideal = dcg(sorted(rel.values(), reverse=True)[:10])
    seen = set()
    grades = []
    for k in ids[:10]:
        grades.append(rel.get(str(k[1]), 0) if k in legal and k not in seen else 0)
        seen.add(k)
    ndcg = dcg(grades)/ideal if ideal else None
    return {'query_id': expected['query_id'], 'bucket': expected['bucket'],
            'recall': recall, 'ndcg': ndcg, 'problems': problems}


def judge(truth, actual, config, exact=False):
    indexed = {}
    for row in actual:
        qid = row['query_id']
        if qid in indexed:
            raise ValueError('duplicate response query_id: ' + qid)
        indexed[qid] = row
    expected_ids = {r['query_id'] for r in truth}
    if len(expected_ids) != len(truth) or set(indexed) - expected_ids:
        raise ValueError('duplicate truth or unknown response query_id')
    rows = [assess(t, indexed.get(t['query_id'], {'error': 'missing_response'}), exact) for t in truth]
    buckets = {}
    for bucket in sorted({r['bucket'] for r in rows} | set(config['required_buckets'])):
        group = [r for r in rows if r['bucket'] == bucket]
        recalls = [r['recall'] for r in group if r['recall'] is not None]
        ndcgs = [r['ndcg'] for r in group if r['ndcg'] is not None]
        recall = sum(recalls)/len(recalls) if recalls else None
        ndcg = sum(ndcgs)/len(ndcgs) if ndcgs else None
        passed = (len(group) >= config['min_queries_per_bucket'] and
                  not any(r['problems'] for r in group) and recall is not None and ndcg is not None and
                  recall >= config['recall_min'] and ndcg >= config['ndcg_min'])
        buckets[bucket] = {'queries': len(group), 'recall_samples': len(recalls), 'ndcg_samples': len(ndcgs),
                           'recall': recall, 'ndcg': ndcg, 'passed': passed}
    return {'passed': bool(buckets) and all(b['passed'] for b in buckets.values()), 'buckets': buckets, 'queries': rows}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    ref = sub.add_parser('reference')
    ref.add_argument('--documents', required=True)
    ref.add_argument('--queries', required=True)
    check = sub.add_parser('judge')
    check.add_argument('--truth', required=True)
    check.add_argument('--responses', required=True)
    check.add_argument('--exact', action='store_true')
    for child in (ref, check):
        child.add_argument('--config', required=True)
        child.add_argument('--output', required=True)
    args = parser.parse_args()
    config = json.loads(Path(args.config).read_text())
    if args.command == 'reference':
        documents = list(read_jsonl(args.documents))
        if len({key(d) for d in documents}) != len(documents):
            raise ValueError('duplicate corpus key')
        with open(args.output, 'w') as stream:
            for query in read_jsonl(args.queries):
                stream.write(json.dumps(reference(documents, query, config), allow_nan=False) + '\n')
    else:
        result = judge(list(read_jsonl(args.truth)), read_jsonl(args.responses), config, args.exact)
        result['inputs_sha256'] = {name: hashlib.sha256(Path(path).read_bytes()).hexdigest()
                                   for name, path in [('truth', args.truth), ('responses', args.responses), ('config', args.config)]}
        write_json(args.output, result)
        print(json.dumps({'passed': result['passed'], 'buckets': result['buckets']}))
        raise SystemExit(0 if result['passed'] else 1)


if __name__ == '__main__':
    main()
