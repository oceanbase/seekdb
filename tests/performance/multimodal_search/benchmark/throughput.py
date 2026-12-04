"""Static/dynamic, single-round throughput benchmark through the real SUT adapter.

Never derives stored vectors or performs candidate fusion on behalf of the SUT.
No adapter implementation or SQL feature is silently emulated.
"""
import argparse
import concurrent.futures as futures
import copy
import hashlib
import itertools
import json
import math
from pathlib import Path
import statistics
import sys
import threading
import time
import uuid

from lib.adapter import Adapter, search_body
from lib.oracle import judge, read_jsonl


def digest(path):
    with Path(path).open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def save(path, value):
    Path(path).write_text(json.dumps(value, indent=2, ensure_ascii=False, allow_nan=False)+'\n')


def percentile(values, fraction=.99):
    return sorted(values)[max(0, math.ceil(len(values)*fraction)-1)] if values else None


def checked(response):
    if not isinstance(response, dict) or response.get('error'):
        raise ValueError('adapter returned an error or invalid response')
    return response


def run_window(adapter, searches, writes, cfg, out, run_id, *, ranked=False):
    """Independent query/write clocks; bounded admission; no automatic request retries."""
    out.mkdir()
    duration = cfg['duration_seconds']
    expected_writes = math.ceil(cfg['write_rate']*duration)
    if len(writes) != expected_writes:
        raise ValueError('write plan length must equal ceil(write_rate*duration); no cycling writes')
    records, samples, tokens = [], [], []
    lock = threading.Lock()
    stop = threading.Event()
    start = time.monotonic()+.05
    end = start+duration
    # Future count is bounded separately from the number of model/DB requests.
    slots = {kind: threading.BoundedSemaphore(cfg[kind+'_concurrency']) for kind in ('query','write')}
    pools = {kind: futures.ThreadPoolExecutor(max_workers=cfg[kind+'_concurrency']) for kind in slots}
    pending = set()
    pending_lock = threading.Lock()
    def sample():
        while not stop.is_set():
            try:
                resource = checked(adapter.call('stats', {}, cfg['admin_identity']))
            except Exception as exc:
                resource = {'error': type(exc).__name__}
            resource['at_seconds'] = time.monotonic()-start
            with lock:
                samples.append(resource)
            stop.wait(cfg['stats_interval_seconds'])
    def execute(kind, task, index, scheduled):
        began = time.monotonic()
        row = dict(kind=kind, index=index, scheduled_seconds=scheduled-start,
                   queue_ms=(began-scheduled)*1000, status='error')
        if kind=='query':row['bucket']=task['bucket']
        try:
            body = copy.deepcopy(task['body'])
            body['request_id'] = f'{run_id}-{kind}-{index}'
            if kind == 'query':
                body['request_id']=uuid.uuid4().hex
                body['query_id'] = body['request_id']
            row['request_id']=body['request_id']
            response = checked(adapter.call(task['operation'],body,task['identity']))
            received = time.monotonic()
            row['response_seconds'] = received-start
            row['latency_ms'] = (received-scheduled)*1000
            if kind == 'query':
                hits = response.get('hits')
                if not isinstance(hits,list) or response.get('query_id') != body['query_id']:
                    raise ValueError('invalid search envelope')
                # Full legality/version auditing is separately required at checkpoints.
                keys = [(h['tenant_id'],h['doc_id']) for h in hits]
                if len(keys)!=len(set(keys)) or len(hits)>body['top_k']:
                    raise ValueError('duplicate or oversized TopK')
                if response.get('model_version') != body['model_version'] or not response.get('snapshot_id'):
                    raise ValueError('missing model/snapshot identity')
                row['bucket'] = task['bucket']
                row['status'] = 'ok'
            else:
                if not response.get('commit_token'):
                    raise ValueError('missing commit ack')
                row['committed'] = True
                row['commit_latency_ms'] = row['latency_ms']
                with lock:
                    tokens.append(response['commit_token'])
                row['status'] = 'ok'
                if task.get('ready_probe'):
                    # Probe IDs are validated to be untouched by all later events.
                    ready = checked(adapter.call('wait_ready', {'commit_token':response['commit_token'],
                        'timeout_seconds':cfg['ready_timeout_seconds']},task['identity'],
                        timeout=cfg['ready_timeout_seconds']+1))
                    row['ready_ms'] = (time.monotonic()-received)*1000
                    row['ready_status'] = ready.get('status')
                    if ready.get('status') != 'READY':
                        row['status'] = 'not_ready'
        except Exception as exc:
            row['status'] = type(exc).__name__
        finally:
            row['finished_seconds'] = time.monotonic()-start
            if kind == 'query':
                row.setdefault('latency_ms',(time.monotonic()-scheduled)*1000)
                row.setdefault('response_seconds',row['finished_seconds'])
            with lock:
                records.append(row)
            if kind != 'query' or not ranked:
                slots[kind].release()
    def arrive(kind, count, rate):
        for index in range(count):
            scheduled = start+index/rate
            remaining = scheduled-time.monotonic()
            if remaining>0:
                time.sleep(remaining)
            task = searches[index % len(searches)] if kind=='query' else writes[index]
            # Never send new work after the load window or move arrivals to hide overload.
            if time.monotonic() >= end or not slots[kind].acquire(blocking=False):
                row = dict(kind=kind,index=index,scheduled_seconds=scheduled-start,status='overload_rejected')
                if kind=='query': row['bucket']=task['bucket']
                with lock: records.append(row)
                continue
            future=pools[kind].submit(execute,kind,task,index,scheduled)
            with pending_lock: pending.add(future)
            def done(f):
                with pending_lock: pending.discard(f)
            future.add_done_callback(done)
    sampler=threading.Thread(target=sample)
    sampler.start()
    threads = []
    query_workers = []
    if ranked:
        indices = itertools.count()
        def query_loop():
            time.sleep(max(0, start-time.monotonic()))
            while (scheduled := time.monotonic()) < end:
                index = next(indices)
                execute('query', searches[index % len(searches)], index, scheduled)
        query_workers = [pools['query'].submit(query_loop) for _ in range(cfg['query_concurrency'])]
    else:
        rate = cfg['query_rate']
        threads.append(threading.Thread(target=arrive, args=('query', math.ceil(rate*duration), rate)))
    if expected_writes:
        threads.append(threading.Thread(target=arrive,args=('write',expected_writes,cfg['write_rate'])))
    try:
        for t in threads:t.start()
        for t in threads:t.join()
        for worker in query_workers:worker.result()
        time.sleep(max(0,end-time.monotonic()))
        # Client transport timeouts bound outstanding requests. Drain is outside QPS window.
        for pool in pools.values():pool.shutdown(wait=True)
    finally:
        stop.set(); sampler.join()
    records.sort(key=lambda r:(r['scheduled_seconds'],r['kind']))
    (out/'requests.jsonl').write_text(''.join(json.dumps(r)+'\n' for r in records))
    save(out/'resources.json',samples)
    queries=[r for r in records if r['kind']=='query']
    write_rows=[r for r in records if r['kind']=='write']
    def metrics(group):
        completed=[r for r in group if 'latency_ms' in r]
        return dict(offered=len(group),successful_in_window=sum(r['status']=='ok' and r.get('response_seconds',math.inf)<=duration for r in group),
                    failures=sum(r['status']!='ok' for r in group),
                    unfinished_at_window_end=sum(r.get('response_seconds',math.inf)>duration and r['status']!='overload_rejected' for r in group),
                    overload_rejected=sum(r['status']=='overload_rejected' for r in group),
                    p99_ms=percentile([r['latency_ms'] for r in completed]))
    q=metrics(queries)
    report=dict(duration_seconds=duration,query_qps=q['successful_in_window']/duration,queries=q,
                query_buckets={b:metrics([r for r in queries if r.get('bucket')==b]) for b in sorted({t['bucket'] for t in searches})},
                writes_offered=len(write_rows),commits=sum(bool(r.get('committed')) for r in write_rows),
                write_errors=sum(r['status']!='ok' for r in write_rows),
                commit_p99_ms=percentile([r['commit_latency_ms'] for r in write_rows if 'commit_latency_ms' in r]),
                ready_probes_offered=sum(bool(t.get('ready_probe')) for t in writes),
                ready_probes_completed=sum(r.get('ready_status')=='READY' for r in write_rows),
                ready_p99_ms=percentile([r['ready_ms'] for r in write_rows if 'ready_ms' in r]),
                elapsed_with_drain_seconds=time.monotonic()-start)
    save(out/'summary.json',report)
    return report,tokens,samples


def verify_rows(adapter, point, root, token, identity, deadline, previous):
    expected={(r['tenant_id'],r['doc_id']):r for r in read_jsonl(root/point['expected_rows'])}
    versions={};cursor=None;seen_cursors=set();current={}
    while True:
        remaining=deadline-time.monotonic()
        if remaining<=0:raise TimeoutError('row verification deadline')
        response=checked(adapter.call('read_rows',{'checkpoint_token':token,'cursor':cursor,'limit':256},identity,timeout=min(getattr(adapter,'timeout',10),remaining)))
        if response.get('snapshot_id')!=token:raise ValueError('row audit snapshot mismatch')
        for row in response['rows']:
            key=(row['tenant_id'],row['doc_id'])
            if key in current or key not in expected:raise ValueError('unexpected/duplicate committed row')
            wanted=expected[key]
            if any(row.get(k)!=v for k,v in wanted.items()):raise ValueError('committed business row differs from fixed write plan')
            version=row.get('content_version')
            if isinstance(version,bool) or not isinstance(version,int) or version<1:raise ValueError('invalid database content version')
            if key in previous:
                old,old_version=previous[key]
                if version<old_version or (old!=wanted and version<=old_version):raise ValueError('non-monotonic version after business change')
            current[key]=(wanted,version);versions[key]=version
        cursor=response.get('next_cursor')
        if cursor is None:break
        encoded=json.dumps(cursor,sort_keys=True)
        if encoded in seen_cursors:raise ValueError('repeated row audit cursor')
        seen_cursors.add(encoded)
    if set(current)!=set(expected):raise ValueError('missing committed rows at checkpoint')
    previous.clear();previous.update(current)
    return versions


def quality(adapter, checkpoint, root, config, out, token, deadline, versions):
    queries=list(read_jsonl(root/checkpoint['queries']))
    truth=list(read_jsonl(root/checkpoint['truth']))
    if {q['query_id'] for q in queries}!={t['query_id'] for t in truth}:
        raise ValueError('quality query/truth mismatch')
    responses=[]
    for q in queries:
        body=search_body(q); body.update(mode='ann',rerank=False,checkpoint_token=token)
        protocol_id=uuid.uuid4().hex
        body.update(query_id=protocol_id,request_id=protocol_id)
        try:
            remaining=deadline-time.monotonic()
            if remaining<=0:raise TimeoutError('quality checkpoint deadline')
            response=checked(adapter.call('search',body,q['identity'],timeout=min(getattr(adapter,'timeout',10),remaining)))
            if response.get('query_id')!=protocol_id:raise ValueError('query id mismatch')
            response['protocol_query_id']=protocol_id
            response['query_id']=q['query_id']
        except Exception as exc:
            response={'query_id':q['query_id'],'error':type(exc).__name__}
        responses.append(response)
    for t in truth:
        t['snapshot_id']=token
        t['legal_versions']={str(k[1]):versions[tuple(k)] for k in t['legal']}
    try:
        report=judge(truth,responses,config)
    except (KeyError,TypeError,ValueError) as exc:
        report={'passed':False,'error':'invalid adapter quality response: '+type(exc).__name__}
    out.mkdir()
    (out/'responses.jsonl').write_text(''.join(json.dumps(r)+'\n' for r in responses))
    save(out/'quality.json',report)
    return report


def gates(windows,samples,quality_reports,limits):
    reasons=[]
    total=sum(w['duration_seconds'] for w in windows)
    success=sum(w['queries']['successful_in_window'] for w in windows)
    query_rows=sum(w['queries']['offered'] for w in windows)
    failures=sum(w['queries']['failures'] for w in windows)
    # Recompute percentiles from ALL response records, not averages of window P99s.
    if not all(q.get('passed') for q in quality_reports):reasons.append('quality')
    if any(w['write_errors'] or w['commits']!=w['writes_offered'] for w in windows):reasons.append('write_failed_or_rejected')
    if any(w['ready_probes_completed']!=w['ready_probes_offered'] for w in windows):reasons.append('ready_probe_failed_or_unfinished')
    required=('rss_bytes','backlog','oldest_task_age_seconds','read_bytes','write_bytes')
    if not samples or any(any(k not in s or isinstance(s[k],bool) or not isinstance(s[k],(int,float)) or not math.isfinite(s[k]) or s[k]<0 for k in required) for s in samples):
        reasons.append('missing_or_invalid_resource_samples')
    if limits.get('error_rate_max') is None:reasons.append('unfrozen_error_rate_max')
    elif failures/max(1,query_rows)>limits['error_rate_max']:reasons.append('query_error_rate')
    late=sum(w['queries']['unfinished_at_window_end'] for w in windows)
    # Window-boundary carryover is diagnostic only; QPS still counts
    # successful responses inside each load window, excluding drain time.
    return dict(query_qps=success/total,query_error_rate=failures/max(1,query_rows),
                unfinished_query_rate=late/max(1,query_rows),
                resource_peaks={field:max((s[field] for s in samples if isinstance(s.get(field),(int,float))
                    and not isinstance(s[field],bool) and math.isfinite(s[field]) and s[field]>=0),default=None)
                    for field in ('rss_bytes','backlog','oldest_task_age_seconds')},reasons=reasons)


def validate_plan(root,manifest):
    for key,value in manifest['limits'].items():
        if value is not None and (isinstance(value,bool) or not isinstance(value,(int,float)) or not math.isfinite(value) or value<0):
            raise ValueError('invalid limit: '+key)
    if 'exact-feasibility.json' not in manifest['files']:raise ValueError('unhashed feasibility report')
    for name,expected in manifest['files'].items():
        path=(root/name).resolve()
        if not path.is_relative_to(root.resolve()) or digest(path)!=expected:
            raise ValueError('input checksum/path mismatch: '+name)
    if set(manifest['scenarios'])!={'static','update'}:raise ValueError('static and update required')
    for scenario,plan in manifest['scenarios'].items():
        cfg=plan['load']
        if not plan['windows']:raise ValueError('at least one load window required')
        for key in ('query_concurrency','write_concurrency'):
            if isinstance(cfg[key],bool) or not isinstance(cfg[key],int):raise ValueError('integer concurrency required')
        for key in ('duration_seconds','query_rate','query_concurrency','write_concurrency','ready_timeout_seconds','stats_interval_seconds','checkpoint_timeout_seconds'):
            if not isinstance(cfg[key],(int,float)) or isinstance(cfg[key],bool) or not math.isfinite(cfg[key]) or cfg[key]<=0:
                raise ValueError('invalid '+key)
        if not math.isfinite(cfg['write_rate']) or cfg['write_rate']<0 or (scenario=='static') != (cfg['write_rate']==0):raise ValueError('invalid write rate')
        if len(plan['checkpoints'])!=len(plan['windows'])+1:raise ValueError('before/after every window checkpoint required')
        for item in [manifest['quality_config'],manifest['mock_fixture'],manifest['searches']]+plan['windows']:
            if item not in manifest['files']:raise ValueError('unhashed input: '+item)
        seen={}
        for file in plan['windows']:
            for task in read_jsonl(root/file):
                if task['operation'] not in ('upsert','delete','import_batch'):raise ValueError('invalid write operation')
                if any(k in json.dumps(task['body']) for k in ('text_vector','image_vector')):raise ValueError('write vectors forbidden')
                keys=task['affected_keys']
                if task.get('ready_probe') and not keys:raise ValueError('probe needs affected keys')
                for key in keys:
                    key=tuple(key)
                    if seen.get(key):raise ValueError('ready probe is overwritten later')
                    seen[key]=bool(task.get('ready_probe'))
        if scenario=='update' and not any(seen.values()):raise ValueError('dynamic workload needs fixed surviving ready probes')
        for point in plan['checkpoints']:
            for k in ('queries','truth','expected_rows'):
                if point[k] not in manifest['files']:raise ValueError('unhashed quality input')
    if not all(p['passed'] for p in json.loads((root/'exact-feasibility.json').read_text())):
        raise ValueError('exact quality thresholds unreachable for this fixture; fix materials before testing SUT')
    searches=list(read_jsonl(root/manifest['searches']))
    if not searches:raise ValueError('empty search workload')
    for t in searches:
        b=t['body']
        if t['operation']!='search' or b.get('rerank') is not False or b.get('mode')!='ann' or b.get('top_k')!=10 or not any(k in b for k in ('text_vector','image_vector')):
            raise ValueError('main search must be ANN Top10, no rerank, prepared vectors')
    quality_cfg=json.loads((root/manifest['quality_config']).read_text())
    if quality_cfg['recall_min']<.95 or quality_cfg['ndcg_min']<.90:raise ValueError('quality thresholds too low')
    return searches,quality_cfg


def run(adapter,manifest,root,out, *, ranked=True):
    scoring_mode = 'qps_sum' if ranked else 'metrics_only'
    searches,qconfig=validate_plan(root,manifest)
    out.mkdir(parents=True,exist_ok=False)
    save(out/'manifest.json',manifest)
    save(out/'run-config.json',dict(rounds=1,aggregation='single_round',scoring_mode=scoring_mode, query_load='closed_loop' if ranked else 'fixed_rate'))
    reports={}
    try:
        capabilities=checked(adapter.call('capabilities',{},manifest['admin_identity']))
        required=('database_ai_columns','typed_image_input','database_fusion','snapshot_reads','ready_includes_indexes','full_process_resources','concurrent_visibility_audit')
        if any(capabilities.get(k) is not True for k in required):
            raise ValueError('adapter lacks required capabilities: '+','.join(k for k in required if capabilities.get(k) is not True))
        save(out/'capabilities.json',capabilities)
        for scenario,plan in manifest['scenarios'].items():
            rounds=[]; reports[scenario]=rounds
            for number in range(1,2):
                folder=out/f'{scenario}-{number}';folder.mkdir()
                cfg=plan['load']; cfg['admin_identity']=manifest['admin_identity']
                print(f'[{scenario} {number}/1] Resetting dataset and waiting for AI/index readiness',flush=True)
                reset=checked(adapter.call('reset',{'dataset_checksum':manifest['dataset_checksum'],
                    'scenario':scenario,'round':number,'mock_url':manifest['mock_url'],
                    'model_version':qconfig['model_version']},manifest['admin_identity'],timeout=manifest['build_timeout_seconds']))
                if reset.get('status')!='READY' or reset.get('dataset_checksum')!=manifest['dataset_checksum']:
                    raise ValueError('reset did not restore same ready dataset')
                save(folder/'reset.json',reset)
                for warmup in range(plan.get('warmup_queries',10)):
                    task=searches[warmup % len(searches)]
                    body=copy.deepcopy(task['body'])
                    body['query_id']=uuid.uuid4().hex
                    body['request_id']=body['query_id']
                    checked(adapter.call('search',body,task['identity']))
                wr,qr,sr=[],[],[]; tokens=[]; checkpoints=[];previous={}
                for index,point in enumerate(plan['checkpoints']):
                    print(f'[{scenario} {number}/1] Checkpoint {index}/{len(plan["windows"])}: {point["name"]}',flush=True)
                    began=time.monotonic()
                    barrier=checked(adapter.call('checkpoint',{'commit_tokens':tokens,'label':point['name'],
                        'timeout_seconds':cfg['checkpoint_timeout_seconds']},manifest['admin_identity'],timeout=cfg['checkpoint_timeout_seconds']+1))
                    if barrier.get('status')!='READY' or not barrier.get('snapshot_id'):
                        raise ValueError('checkpoint not ready')
                    versions=verify_rows(adapter,point,root,barrier['snapshot_id'],manifest['admin_identity'],began+cfg['checkpoint_timeout_seconds'],previous)
                    save(folder/f'versions-{index}.json',[dict(tenant_id=k[0],doc_id=k[1],content_version=v) for k,v in versions.items()])
                    q=quality(adapter,point,root,qconfig,folder/f'quality-{index}',barrier['snapshot_id'],began+cfg['checkpoint_timeout_seconds'],versions);qr.append(q)
                    elapsed=time.monotonic()-began
                    q['checkpoint_deadline_passed']=elapsed<=cfg['checkpoint_timeout_seconds']
                    q['passed']=q.get('passed',False) and q['checkpoint_deadline_passed']
                    save(folder/f'quality-{index}'/'quality.json',q)
                    checkpoints.append(dict(seconds=elapsed,snapshot_id=barrier['snapshot_id']))
                    sample=checked(adapter.call('stats',{},manifest['admin_identity']));sr.append(sample)
                    if sample.get('backlog')!=0:raise ValueError('checkpoint did not drain backlog')
                    if index<len(plan['windows']):
                        print(f'[{scenario} {number}/1] Load window {index+1}/{len(plan["windows"])}: {cfg["duration_seconds"]}s',flush=True)
                        w,t,s=run_window(adapter,searches,list(read_jsonl(root/plan['windows'][index])),cfg,folder/f'window-{index}',f'{scenario}-{number}-{index}', ranked=ranked)
                        wr.append(w);tokens.extend(t);sr.extend(s)
                        print(f'  QPS={w["query_qps"]:.2f}, query P99={w["queries"]["p99_ms"]}, commits={w["commits"]}/{w["writes_offered"]}',flush=True)
                save(folder/'all-resources.json',sr)
                result=gates(wr,sr,qr,manifest['limits'])
                records=[r for i in range(len(wr)) for r in read_jsonl(folder/f'window-{i}'/'requests.jsonl')]
                result['p99_ms']=percentile([r['latency_ms'] for r in records if r['kind']=='query' and 'latency_ms' in r])
                result['ready_p99_ms']=percentile([r['ready_ms'] for r in records if 'ready_ms' in r])
                result['checkpoints']=checkpoints
                audit=checked(adapter.call('audit',{'scenario':scenario,'round':number},manifest['admin_identity']))
                save(folder/'concurrent-audit.json',audit)
                returned=sum(r['kind']=='query' and r['status']=='ok' for r in records)
                if (audit.get('passed') is not True or audit.get('checked_queries',0)<max(1,returned)
                    or audit.get('violations')!=0 or audit.get('scope')!='candidates_and_results'
                    or audit.get('scenario')!=scenario or audit.get('round')!=number):
                    result['reasons'].append('missing_or_failed_concurrent_visibility_audit')
                for metric,key,mode in ([('ready_p99_ms','ready_p99_max_ms','max')] if scenario=='update' else []):
                    bound=manifest['limits'].get(key);v=result[metric]
                    if bound is None:result['reasons'].append('unfrozen_'+key)
                    elif v is None or (v<bound if mode=='min' else v>bound):result['reasons'].append(key)
                result['passed']=not result['reasons']
                result['score']=result['query_qps'] if ranked and result['passed'] else None
                result['scoring_mode']=scoring_mode
                save(folder/'summary.json',result);rounds.append(result)
                print(f'[{scenario} {number}/1] Round finished: passed={result["passed"]}; reasons={result["reasons"]}',flush=True)
                save(out/'progress.json',reports)
    except Exception as error:
        save(out/'failure.json',{'type':type(error).__name__,'message':str(error) if isinstance(error,ValueError) else 'adapter/transport failure; inspect server logs'})
        raise
    scenarios={}
    for name,rounds in reports.items():
        passed=len(rounds)==1 and rounds[0]['passed']
        scenarios[name]=dict(passed=passed,rounds_completed=len(rounds),
            query_qps=rounds[0]['query_qps'],p99_ms=rounds[0]['p99_ms'],
            ready_p99_ms=rounds[0]['ready_p99_ms'],score=rounds[0]['score'],
            query_error_rate=rounds[0]['query_error_rate'],
            unfinished_query_rate=rounds[0]['unfinished_query_rate'],
            resource_peaks=rounds[0]['resource_peaks'],reasons=rounds[0]['reasons'])
    passed = all(s['passed'] for s in scenarios.values())
    score = sum(s['query_qps'] for s in scenarios.values()) if ranked and passed else None
    result=dict(rounds_requested=1, aggregation='single_round', scoring_mode=scoring_mode, score=score,
                scenarios=scenarios, performance_passed=passed, contest_passed=False,
                note='Performance rank is static QPS + update QPS after both scenarios pass.'
                     if ranked else 'Fixed-rate diagnostic run. No rank score.')
    save(out/'summary.json',result)
    return result


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('--manifest',required=True,type=Path);p.add_argument('--adapter',required=True,type=Path)
    p.add_argument('--output',required=True,type=Path);p.add_argument('--validate-only',action='store_true')
    p.add_argument("--rounds",type=int,choices=(1,),default=1,help="one round per scenario, reporting raw metrics (default: 1)")
    p.add_argument('--fixed-rate', action='store_true', help='use manifest query_rate for diagnostics without a rank score')
    args=p.parse_args();root=args.manifest.resolve().parent
    manifest=json.loads(args.manifest.read_text())
    validate_plan(root,manifest)
    if args.validate_only:
        print('Manifest and file hashes validated; no database calls made');return 0
    result=run(Adapter(args.adapter),manifest,root,args.output,ranked=not args.fixed_rate)
    print(json.dumps(result))
    return 0 if result['performance_passed'] else 1


if __name__=='__main__':
    raise SystemExit(main())
