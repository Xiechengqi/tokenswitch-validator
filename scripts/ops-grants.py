#!/usr/bin/env python3
"""Issue or revoke a private Validator service grant on the Validator host."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import tempfile
import time

scopes = ['read', 'execute', 'cancel', 'artifacts', 'history', 'publish', 'temporary']
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('file', type=Path)
parser.add_argument('action', choices=['issue', 'revoke'])
parser.add_argument('principal')
parser.add_argument('--cell', action='append', nargs=4, metavar=('ENV', 'AGENT', 'PROVIDER', 'SHARE'))
parser.add_argument('--scope', nargs='+', choices=scopes, default=['read'])
parser.add_argument('--minutes', type=int, default=60)
parser.add_argument('--rpm', type=int, default=90)
args = parser.parse_args()
if not re.fullmatch('[a-zA-Z0-9_.-]{1,80}', args.principal):
    parser.error('invalid principal')
if args.action == 'issue' and (not args.cell or min(args.minutes, args.rpm) <= 0):
    parser.error('provide at least one cell, positive minutes and rpm')
os.umask(0o077)
path = args.file.absolute()
with open(str(path) + '.lock', 'a') as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    if path.is_symlink():
        parser.error('symlinks are not supported')
    grants = json.loads(path.read_text()) if path.exists() else []
    grants = [g for g in grants if g['principal'] != args.principal]
    if args.action == 'issue':
        token = 'tsvops_' + secrets.token_urlsafe(32)
        grants.append(dict(principal=args.principal, cells=args.cell, scopes=args.scope,
                           expires_ms=int(time.time()*1000) + args.minutes*60000,
                           sha256=hashlib.sha256(token.encode()).hexdigest(), per_minute=args.rpm))
    with tempfile.NamedTemporaryFile(mode='w', dir=path.parent, delete=False) as tmp:
        json.dump(grants, tmp, indent=2)
        tmp.flush()
        os.fsync(tmp.fileno())
    os.replace(tmp.name, path)
    if args.action == 'issue':
        print(token)
