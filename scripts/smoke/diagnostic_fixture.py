"""Local-only fixtures shared by diagnostic API and browser smoke tests."""
from http.server import BaseHTTPRequestHandler
import json
import socket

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
