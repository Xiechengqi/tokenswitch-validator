#!/usr/bin/env python3
"""Exercise startup, interrupted jobs and binary rollback entirely in a throwaway directory."""
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request


def ready():
    for _ in range(160):
        try:
            with request.open(url + "/healthz", timeout=1) as response:
                if json.load(response)["ok"]:
                    return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError("service did not become ready")


def rollback():
    req = urllib.request.Request(url + "/admin/service/rollback", data=b"")
    with request.open(req, timeout=25) as response:
        return json.load(response)


with tempfile.TemporaryDirectory() as temp:
    root = Path(temp)
    # Only allow the local-process restart strategy in this test.
    for program in ("bash", "setsid", "seq", "sleep", "nohup"):
        (root / program).symlink_to(shutil.which(program))
    exe = root / "validator"
    backup = root / "validator.bak"
    data = root / ".tokenswitch-validator"
    shutil.copy2(sys.argv[1], exe)
    with socket.socket() as bind:
        bind.bind(("127.0.0.1", 0))
        address = f"127.0.0.1:{bind.getsockname()[1]}"
    url = "http://" + address
    request = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    env = dict(PATH=temp, TSV_OFFLINE="1", HOME=temp, RUST_LOG="warn")
    args = [exe, "--listen", address]
    original = subprocess.Popen(args, env=env, cwd=root)
    try:
        ready()
        assert (data / "validator.db").is_file()
        assert not (root / "data").exists()
        # Use the lock held by the first process to verify both overrides.
        other = root / "other home"
        for extra, configured in [([], data), (["--data-dir", data], other)]:
            duplicate = subprocess.run(
                [exe, "--listen", "127.0.0.1:0", *extra],
                cwd=root, env=dict(env, HOME=str(other), TSV_DATA_DIR=str(configured)),
                timeout=8, capture_output=True,
            )
            assert duplicate.returncode and b"cannot lock" in duplicate.stderr
            assert not other.exists()
        # Invalid candidate must fail before replacing the running executable.
        backup.write_bytes(b"broken package")
        try:
            rollback()
        except urllib.error.HTTPError as exc:
            assert exc.code == 400
        else:
            raise AssertionError("invalid candidate accepted")
        ready()
        with sqlite3.connect(data / "validator.db") as db:
            db.executescript("""
                INSERT INTO environments(slug,name,created_at,updated_at) VALUES('demo','demo',1,1);
                INSERT INTO runs(environment_id,scope,scenarios,trigger,status,created_at)
                    VALUES(1,'cell','basic','manual','running',1);
                INSERT INTO cell_results(run_id,environment_id,agent_id,provider_id,status,created_at)
                    VALUES(1,1,1,1,'running',1);
                INSERT INTO scenario_results(cell_result_id,scenario,status,created_at)
                    VALUES(1,'basic','running',1);
            """)
        shutil.copy2(sys.argv[1], backup)
        response = rollback()
        assert response["ok"] and response["strategy"] == "nohup", response
        original.wait(timeout=20)
        ready()
        with sqlite3.connect(data / "validator.db") as db:
            assert db.execute("SELECT status FROM runs").fetchone() == ("cancelled",)
            assert db.execute("SELECT status FROM cell_results").fetchone() == ("cancelled",)
            assert db.execute("SELECT reason_code FROM scenario_results").fetchone() == ("interrupted",)
            assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)
            assert not db.execute("PRAGMA foreign_key_check").fetchall()
        print("OK: directory lock, invalid candidate, isolated preflight, nohup rollback, interrupted run and database checks")
    finally:
        if original.poll() is None:
            original.terminate()
            original.wait(timeout=20)
        # Restrict cleanup to a process using this test's temporary executable.
        for proc in Path("/proc").glob("[0-9]*/exe"):
            try:
                if proc.readlink() == exe:
                    os.kill(int(proc.parent.name), signal.SIGTERM)
            except (FileNotFoundError, PermissionError, ProcessLookupError):
                pass
