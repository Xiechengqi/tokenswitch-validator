#!/usr/bin/env python3
"""Run with a validator binary. All users, machines, credentials and upstreams are fixtures."""
import html
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import socket
import sqlite3
import subprocess
import sys
import tempfile
from threading import Thread
import time
import urllib.error
import urllib.request


class Upstream(BaseHTTPRequestHandler):
    code = 200

    def do_GET(self):
        assert self.path == "/v1/messages"
        self.send_response(self.code)
        if self.code == 429:
            self.send_header("Retry-After", "60")
        self.end_headers()
        self.wfile.write(b"{}")

    def log_message(self, *_):
        pass


def http(path, data=None, status=200):
    try:
        with client.open(base + path, data=data, timeout=8) as response:
            actual, body = response.status, response.read().decode()
    except urllib.error.HTTPError as err:
        actual, body = err.code, err.read().decode()
    assert status == actual, (path, actual, body[:900])
    return body


def until(check):
    for _ in range(240):
        if check():
            return
        time.sleep(.05)
    raise AssertionError("timeout waiting for " + str(check))


def start_url():
    return html.unescape(re.search(r'hx-post="([^"]+/run\?[^"]+)"', http(cell))[1])


def execute(n):
    http(start_url(), b"")
    until(lambda: db.execute("SELECT 1 FROM runs WHERE id=? AND status!='running'", (n,)).fetchone())


binary = str(Path(sys.argv[1]).resolve())
client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
with tempfile.TemporaryDirectory() as temp, ThreadingHTTPServer(("127.0.0.1", 0), Upstream) as server:
    root = Path(temp)
    Thread(target=server.serve_forever, daemon=True).start()
    ssh = root / "ssh"
    ssh.write_text(r"""#!/bin/sh
echo "$@" >> "$HOME/opts"
script=$(/bin/cat)
case "$script" in
    *"timeout -k 10s 300s"*)
        if [ -f "$HOME/fail-upgrade" ]; then exit 7; fi
        /bin/sleep 1
        /usr/bin/python3 -c 'print("测"*190000)'
        exit 0;;
esac
printf 'AGENT\tclaude\t/data/claude/bin/claude\t1.2.3\tstablehash\n'
""")
    ssh.chmod(0o700)
    env = dict(PATH=temp, HOME=temp, TSV_OFFLINE="1", TSV_STRICT_SSH="1")
    old = root / "data" / "validator.db"
    old.parent.mkdir()
    old.write_bytes(b"old fixture")
    blocked = subprocess.run([binary], cwd=temp, env=env, timeout=6, capture_output=True)
    assert blocked.returncode and b"--data-dir" in blocked.stderr
    assert not (root / ".tokenswitch-validator").exists() and old.read_bytes() == b"old fixture"
    old.unlink()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = "127.0.0.1:" + str(sock.getsockname()[1])
    base = "http://" + addr
    proc = subprocess.Popen([binary, "--listen", addr], cwd=temp, env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        for line in proc.stdout:
            if "tap listener started" in line:
                tap = int(re.search(r'port=(\d+)', re.sub(r'\x1b\[[0-9;]*m', '', line))[1])
            if "validator listening" in line:
                break
        http("/healthz")
        with socket.create_connection(("127.0.0.1", tap), 2):
            pass
        db = sqlite3.connect(root / ".tokenswitch-validator/validator.db", isolation_level=None)
        cli = root / "mock-cli"
        cli.write_text(r"""#!/bin/sh
if [ "$1" = --version ]; then echo '1.2.3'; exit 0; fi
case "$ANTHROPIC_MODEL" in
    rate) echo '{"type":"result","is_error":true,"subtype":"success","result":"API Error: 429 rejected"}'; exit 1;;
    slow) /bin/sleep 10;;
    retry)
        if [ -e "$HOME/previous" ]; then exit 2; fi
        touch_marker="$HOME/previous"
        echo "marker" > "$touch_marker"
        echo '{"type":"result","is_error":true,"subtype":"success","result":"API Error: 503 unavailable"}'
        exit 1;;
    *) /usr/bin/curl --max-time 3 -sS "$ANTHROPIC_BASE_URL/v1/messages" >/dev/null || exit 1;;
esac
echo '{"type":"result","subtype":"success","is_error":false,"result":"hello"}'
""")
        cli.chmod(0o700)
        db.execute("INSERT INTO environments(slug,name,public,allow_inference,created_at,updated_at) VALUES('demo','demo',1,1,1,1)")
        db.execute("""INSERT INTO targets(environment_id,provider_id,base_url,api_key,protocols,share_id,model_messages,updated_at)
                      VALUES(1,1,?,'dummy','messages','share-A','test',1)""",
                   ("http://127.0.0.1:" + str(server.server_port),))
        db.execute("UPDATE agents SET enabled=1,binary_path=?,use_tap=1 WHERE id=1", (str(cli),))
        cell = "/admin/cells/demo/claude-code/" + db.execute("SELECT key FROM providers WHERE id=1").fetchone()[0]
        http(cell + "/run", b"", 409)
        execute(1)
        turns = db.execute("SELECT turn,status FROM http_exchanges ORDER BY id").fetchall()
        assert turns == [(1, 200), (1, 200), (1, 200), (2, 200)], turns
        print("PASS legacy guard, startup, forwarding and two-turn evidence")

        stale = start_url()
        db.execute("UPDATE targets SET share_id='share-B',model_messages='rate'")
        history = http(cell + "?run=1")
        assert "share-A" in history and "share-B" not in history and "hx-post" not in history
        http(stale, b"", 409)
        execute(2)
        rows = db.execute("SELECT status,attempts FROM scenario_results WHERE cell_result_id=2 ORDER BY id").fetchall()
        assert rows == [("error", 1), ("skipped", 0), ("skipped", 0)], rows
        db.execute("UPDATE targets SET model_messages='test'")
        Upstream.code = 429
        execute(3)
        assert db.execute("SELECT count(*) FROM share_cooldowns").fetchone() == (1,)
        http(start_url(), b"", 400)
        print("PASS read-only history, stale action, CLI 429 and Tap Retry-After")

        db.execute("UPDATE targets SET share_id='share-C',model_messages='slow'")
        http(start_url(), b"")
        until(lambda: db.execute("SELECT 1 FROM scenario_results WHERE status='running'").fetchone())
        http("/admin/agents/1/upgrade", b"", 400)
        db.execute("UPDATE environments SET allow_inference=0")
        db.execute("UPDATE agents SET enabled=0 WHERE id=1")
        db.execute("DELETE FROM targets")
        assert cell + "/stop" in http("/admin/matrix")
        http(cell + "/stop", b"")
        until(lambda: db.execute("SELECT 1 FROM runs WHERE id=4 AND status='cancelled'").fetchone())
        assert "share-A" in http(cell + "?run=1")
        http(stale, b"", 409)
        print("PASS stop after revocation, disable and target removal")

        def scan(ip):
            http("/admin/machines", ("ip=192.0.2." + str(ip) + "&user=test").encode())

        scan(1)
        db.execute("UPDATE environments SET allow_inference=1")
        db.execute("""INSERT INTO targets(environment_id,provider_id,base_url,api_key,protocols,share_id,model_messages,updated_at)
                      VALUES(1,1,'https://example.invalid','dummy','messages','share-D','test',1)""")
        db.execute("""INSERT INTO cell_results(run_id,environment_id,agent_id,provider_id,status,created_at,agent_version,binary_sha256,share_id,model)
                      VALUES(1,1,1,1,'pass',1,'1.2.3','stablehash','share-D','test')""")
        stale = start_url()
        scan(1)
        assert stale == start_url()
        assert db.execute("SELECT count(*) FROM current_results").fetchone() == (1,)
        http("/admin/machines/1/delete", b"")
        scan(2)
        assert db.execute("SELECT id FROM machines").fetchone() == (1,)
        assert db.execute("SELECT count(*) FROM current_results").fetchone() == (0,)
        http(stale, b"", 409)
        print("PASS machine row reuse, stable rescan and stale placement")

        url = start_url()
        job = json.loads(http("/admin/agents/1/upgrade", b""))["job"]
        http("/admin/agents/1/upgrade", b"", 400)
        http(url, b"", 400)
        http("/admin/machines", b"ip=192.0.2.2", 400)
        poll = "/admin/upgrade-jobs/" + job
        until(lambda: json.loads(http(poll))["done"])
        assert not json.loads(http(poll))["error"]
        (root / "fail-upgrade").touch()
        failed = json.loads(http("/admin/agents/1/upgrade", b""))["job"]
        poll = "/admin/upgrade-jobs/" + failed
        until(lambda: json.loads(http(poll))["done"])
        assert json.loads(http(poll))["exitCode"] == 7
        http("/admin/agents/1/delete", b"")
        scan(2)
        assert db.execute("SELECT enabled,operator_disabled FROM agents WHERE id=1").fetchone() == (0, 1)
        http("/admin/agents/1/toggle-enabled", b"")
        assert db.execute("SELECT enabled FROM agents WHERE id=1").fetchone() == (1,)
        assert db.execute("SELECT count(*) FROM cell_results").fetchone() == (5,)
        preset = db.execute("SELECT key FROM agents WHERE id=2").fetchone()[0]
        db.execute("DELETE FROM agents WHERE id=2")
        http("/admin/agents/restore", b"")
        assert db.execute("SELECT enabled FROM agents WHERE key=?", (preset,)).fetchone() == (0,)
        opts = (root / "opts").read_text().splitlines()
        assert len(opts) >= 6 and all("StrictHostKeyChecking=yes" in line for line in opts)
        print("PASS maintenance, UTF-8 output, preset recovery and strict SSH")
        http("/admin/machines/1/delete", b"")
        db.execute("UPDATE agents SET enabled=1,binary_path=?,use_tap=0 WHERE id=1", (str(cli),))
        db.execute("UPDATE targets SET model_messages='retry'")
        db.executemany("INSERT OR REPLACE INTO settings(key,value) VALUES(?,?)",
                       [("retry_on_error", "1"), ("retry_backoff_secs", "1"), ("keep_sandboxes", "all")])
        execute(5)
        data = root / ".tokenswitch-validator"
        attempts = db.execute("SELECT attempts FROM scenario_results WHERE cell_result_id=6").fetchall()
        assert attempts == [(2,), (2,), (2,)], attempts
        assert len(list((data / "artifacts/raw/5").glob("*.stdout"))) == 6
        assert len(list((data / "sandboxes/5").glob("*/home/previous"))) == 6
        print("PASS retries use independent working state and artifact names")
    finally:
        proc.terminate()
        proc.wait(timeout=15)
        server.shutdown()
    assert proc.returncode == 0
