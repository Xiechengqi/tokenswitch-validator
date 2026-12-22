"""Exercise a real validator process, isolated fake OpenCode, Router and Share."""
import concurrent.futures
import hashlib
import io
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import zipfile

ROOT_KEY = 'dummy-fixture-only-123456789'
LEASE = 'tsdiag_' + 'f' * 64
TOKENS = ['operator-fixture-' + str(i) * 32 for i in range(3)]
CELL = ['demo', 'opencode', 'opencode-zen', 'share-demo']
CLI = r'''#!/usr/bin/python3
import json,sys,os,re,urllib.request,urllib.error
from pathlib import Path
if '--version' in sys.argv:
    print('2.3.4')
    sys.exit()
opts=json.loads((Path.home()/'.config/opencode/opencode.json').read_text())['provider']['tokenswitch']['options']
assert opts['apiKey']=='{env:TOKENSWITCH_API_KEY}'
key=os.environ['TOKENSWITCH_API_KEY']
print(key,file=sys.stderr)
req=urllib.request.Request(opts['baseURL']+'/chat/completions',b'{"model":"actual"}',{'Authorization':'Bearer '+key})
try:
    urllib.request.urlopen(req,timeout=4).read()
except urllib.error.HTTPError as e:
    print("API Error:",e.code,file=sys.stderr)
    sys.exit(1)
prompt=sys.argv[-1]
if prompt.startswith('Compute'):
    answer=str(sum(map(int,re.findall(r'[0-9]+',prompt))))
elif prompt.startswith('Remember'):
    Path('code').write_text(prompt.split()[4].rstrip('.'))
    answer='OK'
elif '--continue' in sys.argv:
    answer=Path('code').read_text()
else:
    answer=Path('validator-secret.txt').read_text()
    print(json.dumps({'type':'tool_call','name':'read','id':'read1'}))
print(json.dumps({'type':'text','part':{'text':answer}}))
'''


class Router(BaseHTTPRequestHandler):
    code = 200
    revoked = False
    requests = []

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers['content-length'])))
        auth = self.headers.get('authorization')
        if self.path == '/v1/shares/share-demo/diagnostic-leases':
            assert auth == 'Bearer ' + ROOT_KEY and data['protocol'] == 'chat'
            self.send_response(200)
            self.end_headers()
            self.wfile.write(json.dumps({'token': LEASE}).encode())
            return
        assert self.path == '/v1/chat/completions', self.path
        assert data['model'] == 'actual'
        Router.requests.append(auth)
        self.send_response(self.code)
        self.send_header('X-TokenSwitch-Request-Id', 'test-' + str(len(self.requests)))
        self.send_header('X-TokenSwitch-Ingress-Request-Id', 'ingress')
        self.send_header('X-TokenSwitch-Error-Code', ROOT_KEY)
        self.end_headers()
        self.wfile.write(b'{}')

    def do_DELETE(self):
        assert self.headers['Authorization'] == 'Bearer ' + LEASE
        Router.revoked = True
        self.send_response(204)
        self.end_headers()

    def log_message(self, *_):
        pass


def addr():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return '127.0.0.1:' + str(sock.getsockname()[1])


def call(path, data=None, key='', status=200, actor=0, public=False):
    base = 'http://' + (web if public else ops + '/api/ops/v1')
    headers = {'Content-Type': 'application/json', 'Idempotency-Key': key}
    if actor is not None:
        headers['Authorization'] = 'Bearer ' + TOKENS[actor]
    req = urllib.request.Request(base + path, None if data is None else json.dumps(data).encode(), headers)
    try:
        resp = client.open(req, timeout=25)
    except urllib.error.HTTPError as exc:
        resp = exc
    raw = resp.read()
    assert resp.status == status, (path, resp.status, raw[:250])
    if not public:
        assert 'no-store' in resp.headers['Cache-Control']
    assert all(x.encode() not in raw for x in [ROOT_KEY, LEASE] + TOKENS)
    return json.loads(raw) if 'application/json' in resp.headers.get('Content-Type', '') else raw


def start():
    proc = subprocess.Popen([binary, '--listen', web, '--data-dir', str(root / 'data')],
                            cwd=root, env=env, stdout=log, stderr=log)
    for _ in range(100):
        try:
            with socket.create_connection(('127.0.0.1', int(ops.split(':')[1])), .1):
                return proc
        except OSError:
            time.sleep(.05)
    proc.kill()
    raise RuntimeError('startup')


def ready():
    c = call('/cells/' + '/'.join(CELL[:3]))
    assert not c['blocked'], c
    return {k: c[k] for k in ['environment', 'agent', 'provider', 'expected_context', 'expected_share_id']}


def run(payload, key):
    return '/jobs/' + call('/jobs', payload, key, 202)['job_id']


def wait(job):
    result = call(job + '?wait_seconds=20')
    assert result['state'] == 'completed', result
    return call(job + '/report')


binary = str(Path(sys.argv[1]).resolve())
client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(('127.0.0.1', 0), Router) as router:
    root = Path(tmp)
    threading.Thread(target=router.serve_forever, daemon=True).start()
    web, ops = addr(), addr()
    grants = root / 'grants'
    grants.write_text(json.dumps([dict(principal=str(i), sha256=hashlib.sha256(token.encode()).hexdigest(),
                                       expires_ms=int(time.time()*1000)+900000, per_minute=300,
                                       scopes=['read', 'execute', 'artifacts', 'cancel', 'temporary'] +
                                       (['publish'] if i == 0 else []), cells=[CELL])
                                  for i, token in enumerate(TOKENS)]))
    grants.chmod(0o600)
    env = dict(HOME=tmp, PATH='/usr/bin:/bin', TSV_OFFLINE='1', TSV_OPS_LISTEN=ops, TSV_OPS_GRANTS=str(grants))
    log = open(root / 'log', 'wb')
    cli = root / 'opencode'
    cli.write_text(CLI)
    cli.chmod(0o700)
    proc = start()
    try:
        db = sqlite3.connect(root / 'data/validator.db', isolation_level=None)
        host = 'http://127.0.0.1:' + str(router.server_port)
        db.execute("""INSERT INTO environments(slug,name,router_url,default_api_key,public,allow_inference,created_at,updated_at)
                      VALUES('demo','demo',?,?,1,1,1,1)""", (host, ROOT_KEY))
        db.execute("""INSERT INTO targets(environment_id,provider_id,base_url,protocols,share_id,model_chat,updated_at)
                      SELECT 1,id,?,'chat','share-demo','actual',1 FROM providers WHERE key='opencode-zen'""", (host+'/v1',))
        db.execute("UPDATE providers SET enabled=1 WHERE key='opencode-zen'")
        db.execute("UPDATE agents SET enabled=1,binary_path=?,use_tap=0 WHERE key='opencode'", (str(cli),))
        call('/cells', status=401, actor=None)
        call('/api/ops/v1/cells', status=404, public=True)
        original_grants = grants.read_text()
        grants_data = json.loads(original_grants)
        grants_data[2]['per_minute'] = 1
        grants.write_text(json.dumps(grants_data))
        call('/cells', actor=2)
        call('/cells', actor=2, status=429)
        grants.write_text(json.dumps(grants_data[:2]))
        call('/cells', actor=2, status=401)
        grants.write_text(original_grants)
        db.execute("UPDATE targets SET model_chat=''")
        assert call('/cells')[0]['blocked'] and not Router.requests
        db.execute("UPDATE targets SET model_chat='actual'")
        before = db.execute('SELECT revision FROM environments').fetchone()
        request = ready()
        call('/jobs', request, status=400)
        call('/jobs', dict(request, mode='recommended'), 'bad', 422)
        call('/jobs', dict(request, purpose='matrix'), 'denied', 403, actor=1)
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            a, b = pool.map(lambda _: run(request, 'same'), range(2))
        assert a == b
        call('/jobs', dict(request, scenarios=['tool']), 'same', 409)
        call(a, status=404, actor=1)
        call(a + '/cancel', {}, status=404, actor=1)
        report = wait(a)
        assert report['agent']['version'] == '2.3.4'
        assert [v['state'] for v in report['timeline']] == ['queued', 'starting', 'running', 'completed']
        assert report['scenarios'][0]['attempts'][0]['turns'][0]['config']['models'] == ['actual']
        assert report['debited'] == 4, report
        assert len(Router.requests) == 4, report
        assert report['scenarios'][0]['verdict'] == 'pass', report
        turn = report['scenarios'][2]['attempts'][0]['turns'][1]
        assert '--continue' in turn['argv'] and turn['http'][0]['request_model'] == 'actual'
        assert turn['http'][0]['ingress_id'] == 'ingress'
        assert db.execute('SELECT revision FROM environments').fetchone() == before
        for view in ['current_results', 'latest_display', 'recent_conclusions']:
            assert db.execute('SELECT count(*) FROM ' + view).fetchone()[0] == 0
        call('/api/v1/matrix?env=demo', public=True)
        call('/embed/matrix.svg?env=demo', public=True)
        call(a + '/events')
        call('/runs/1/report')
        aid = turn['stderr']['artifact_id']
        call(a + '/artifacts/' + aid, actor=1, status=404)
        assert b'***' in call(a + '/artifacts/' + aid)
        with zipfile.ZipFile(io.BytesIO(call(a + '/bundle'))) as z:
            assert len(z.namelist()) == 9
        db.execute('UPDATE ops_artifacts SET expires=1')
        call(a + '/artifacts/' + aid, status=410)
        b = '/jobs/' + call(a + '/replay', {}, 'replay', 202)['job_id']
        assert wait(b)['replay_of'] == a.split('/')[-1]
        call(a + '/compare/' + b.split('/')[-1])
        delegated = run(dict(request, scenarios=['basic'], temporary=True), 'lease')
        wait(delegated)
        assert Router.revoked and Router.requests[-1] == 'Bearer ' + LEASE
        cli.write_text(CLI + '\nprint("a"*2200000,file=sys.stderr)\n')
        replay = '/jobs/' + call(a + '/replay', {}, 'changed-cli', 202)['job_id']
        assert call(replay + '?wait_seconds=10')['reason'] == 'binary_changed'
        large = wait(run(dict(request, scenarios=['basic']), 'large'))
        stream = large['scenarios'][0]['attempts'][0]['turns'][0]['stderr']
        assert stream['truncated'] and stream['total_bytes'] > stream['captured_bytes']
        assert len(call('/jobs/' + large['job_id'] + '/artifacts/' + stream['artifact_id'] + '?limit=80')) == 80
        cli.write_text(CLI)
        Router.code = 429
        limited = wait(run(request, 'rate'))
        assert [len(s['attempts']) for s in limited['scenarios']] == [1, 0, 0], limited
        db.execute('DELETE FROM share_cooldowns')
        Router.code = 200
        db.execute("UPDATE environments SET default_api_key='rotated-fixture'")
        call('/jobs', request, 'rotated', 409)
        db.execute("UPDATE environments SET default_api_key=?", (ROOT_KEY,))
        db.execute("UPDATE targets SET model_chat='changed'")
        assert run(request, 'same') == a
        call('/jobs', request, 'stale', 409)
        cli.write_text(CLI.replace('opts=json', 'import time; time.sleep(10)\nopts=json'))
        slow = run(ready(), 'slow')
        time.sleep(.5)
        db.execute("UPDATE environments SET allow_inference=0")
        call(slow + '/cancel', {}, status=204)
        assert call(slow + '?wait_seconds=5')['state'] == 'cancelled'
        db.execute("UPDATE environments SET allow_inference=1")
        restart = run(ready(), 'restart')
        call(slow + '/cancel', {}, status=204)
        time.sleep(.5)
        assert call(restart)['state'] == 'running'
        proc.kill()
        proc.wait()
        proc = start()
        assert call(restart)['state'] == 'interrupted'
        cli.write_text(CLI)
        assert wait(run(dict(ready(), purpose='matrix'), 'publish'))['verdict'] != 'running'
        assert db.execute('SELECT count(*) FROM current_results').fetchone() == (1,)
        print('PASS ops isolation, concurrency, OpenCode Zen, artifacts, leases, replay, 429, cancel, recovery, matrix')
    finally:
        proc.terminate()
        proc.wait(timeout=16)
        log.close()
        assert ROOT_KEY.encode() not in (root / 'log').read_bytes()
        router.shutdown()
