"""Use a loopback release mirror and an isolated copy. Never touch a host service."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def address():
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        return '127.0.0.1:' + str(sock.getsockname()[1])


class Mirror(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == '/validator.sha256':
            payload = digest.encode()
        elif self.path == '/validator':
            payload = release
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def api(path, post=False):
    with client.open(base + path, data=b'' if post else None, timeout=30) as res:
        return json.load(res)


def wait_for_boot(previous=None):
    for _ in range(400):
        assert proc.poll() is None, proc.returncode
        try:
            info = api('/admin/service/version-info')
            if info['startedAt'] != previous and api('/healthz')['ok']:
                return info['startedAt']
        except OSError:
            pass
        time.sleep(.1)
    raise AssertionError('process did not restart')


release = Path(sys.argv[1]).read_bytes()
digest = hashlib.sha256(release).hexdigest()
client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
with tempfile.TemporaryDirectory() as temp, ThreadingHTTPServer(('127.0.0.1', 0), Mirror) as mirror:
    threading.Thread(target=mirror.serve_forever, daemon=True).start()
    root = Path(temp)
    exe = root / 'validator'
    shutil.copy2(sys.argv[1], exe)
    grants = root / 'grants'
    grants.write_text('[]')
    grants.chmod(0o600)
    web, ops = address(), address()
    base = 'http://' + web
    env = dict(PATH=temp, HOME=temp, TSV_OFFLINE='1', TSV_OPS_LISTEN=ops,
               TSV_OPS_GRANTS=str(grants), TSV_RELEASE_BINARY_URL=f'http://127.0.0.1:{mirror.server_port}/validator')
    data = root / "data with 'quotes'"
    proc = subprocess.Popen([exe, '--listen', web, '--data-dir', data.name], env=env, cwd=root)
    try:
        start = wait_for_boot()
        old = exe.stat().st_ino
        job = api('/admin/service/upgrade', True)['job']
        for _ in range(600):
            try:
                state = api('/admin/service/upgrade-jobs/' + job)
            except OSError:
                break
            assert not state['error'], state
            if state['done']:
                assert state['restarting'], state
                break
            time.sleep(.1)
        boot = wait_for_boot(start)
        assert exe.stat().st_ino != old
        assert os.stat(f'/proc/{proc.pid}/exe').st_ino == exe.stat().st_ino
        assert api('/admin/api/session')['online']
        outcome = json.loads((data / 'self-upgrade-outcome.json').read_text())
        assert outcome['status'] == 'success' and outcome['targetSha256'] == digest
        assert list(data.glob('validator.db.pre-upgrade.*.bak'))
        # A failed exec must release maintenance and leave the old server usable.
        exe.chmod(0o600)
        assert api('/admin/service/restart', True)['strategy'] == 'exec'
        for _ in range(80):
            info = api('/admin/service/version-info')
            if info['restartError']:
                break
            time.sleep(.1)
        assert info['startedAt'] == boot and info['restartError'], info
        assert not api('/admin/api/session')['maintenance']
        exe.chmod(0o700)
        assert api('/admin/service/restart', True)['ok']
        wait_for_boot(boot)
        assert api('/admin/api/session')['online']
        print('PASS Web upgrade, private listener, executable replacement, restart failure and retry')
    finally:
        if proc.poll() is None:
            proc.terminate()
        proc.wait(timeout=20)
        mirror.shutdown()
