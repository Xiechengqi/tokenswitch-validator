"""End-to-end Web console, using only loopback and synthetic CLI output."""
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from http.server import ThreadingHTTPServer
from playwright.sync_api import sync_playwright
sys.dont_write_bytecode = True
from diagnostic_fixture import ROOT_KEY, TOKENS, CELL, CLI, Router, addr


binary = str(Path(sys.argv[1]).resolve())
mode = sys.argv[2]
with tempfile.TemporaryDirectory() as temp, ThreadingHTTPServer(('127.0.0.1', 0), Router) as router:
    root = Path(temp)
    threading.Thread(target=router.serve_forever, daemon=True).start()
    web, ops = addr(), addr()
    base = 'http://' + web
    grants = root / 'grants'
    entries = [dict(principal='test'+str(i), sha256=hashlib.sha256(t.encode()).hexdigest(),
                    expires_ms=int(time.time()*1000)+900000, per_minute=300, cells=[CELL],
                    scopes=['read'] if i else ['read','execute','publish','cancel','artifacts','temporary'])
               for i,t in enumerate(TOKENS)]
    grants.write_text(json.dumps(entries))
    grants.chmod(0o600)
    env = dict(HOME=temp, PATH='/usr/bin:/bin', TSV_OFFLINE='1', TSV_OPS_LISTEN=ops,
               TSV_OPS_GRANTS=str(grants), TSV_ADMIN_PASSWORD='Local-test-123!')
    cli = root / 'opencode'
    cli.write_text(CLI)
    cli.chmod(0o700)
    proc = subprocess.Popen([binary,'--listen',web,'--data-dir',str(root/'data')],cwd=root,env=env)
    try:
        for _ in range(120):
            if proc.poll() is not None:
                raise AssertionError('startup failed')
            try:
                urllib.request.urlopen(base+'/healthz',timeout=1).close()
                break
            except OSError:
                time.sleep(.1)
        db = sqlite3.connect(root/'data/validator.db', isolation_level=None)
        host = 'http://127.0.0.1:' + str(router.server_port)
        db.execute("""INSERT INTO environments(slug,name,router_url,default_api_key,public,allow_inference,created_at,updated_at)
                      VALUES('demo','demo',?,?,1,1,1,1)""",(host,ROOT_KEY))
        db.execute("""INSERT INTO targets(environment_id,provider_id,base_url,protocols,share_id,model_chat,updated_at)
                      SELECT 1,id,?,'chat','share-demo','actual',1 FROM providers WHERE key='opencode-zen'""",(host+'/v1',))
        db.execute("UPDATE providers SET enabled=1 WHERE key='opencode-zen'")
        db.execute("UPDATE agents SET enabled=1,binary_path=?,use_tap=0 WHERE key='opencode'",(str(cli),))
        with sync_playwright() as w:
            browser=getattr(w,mode).launch(executable_path=os.getenv('BROWSER_BIN') or None)
            p=browser.new_page(viewport={'width':1366,'height':900}, reduced_motion='reduce')
            errors=[]
            p.on('pageerror',lambda e: errors.append(str(e)))
            p.set_default_timeout(9000)
            def check_width():
                for width in (375,768,1366,1920):
                    p.set_viewport_size({'width':width,'height':900})
                    assert p.evaluate('document.documentElement.scrollWidth<=innerWidth'),width
            def auth(i):
                p.click('#ac-auth')
                p.fill('#ac-token',TOKENS[i])
                p.click('#ac-login button')
                p.locator('#ac-dialog').wait_for(state='hidden')
                p.locator('#ac-state',has_text='test'+str(i)).wait_for()
            def check():
                p.goto(base+'/admin/api')
                p.fill('#password',env['TSV_ADMIN_PASSWORD'])
                p.click('button[type=submit]')
                p.click('a[href="/admin/api"]')
                p.wait_for_selector('#ac-list .ac-op')
                assert p.locator('.ac-op').count()==18
                p.click('#health summary')
                p.click('#health button[type=submit]')
                p.locator('#health .ac-response',has_text='200').wait_for()
                for endpoint in ('publicStatus','matrix','matrixSvg','matrixMarkdown','failures'):
                    p.goto(base+'/admin/api?env=demo#'+endpoint)
                    p.click('#'+endpoint+' button[type=submit]')
                    p.locator('#'+endpoint+' .ac-response',has_text='200').wait_for()
                    if endpoint=='matrixSvg':
                        p.wait_for_function("document.querySelector('#matrixSvg img')?.naturalWidth>0")
                p.click('#ac-quick')
                p.click('#ac-close')
                assert p.locator('#submit button[type=submit]').is_disabled()
                auth(1)
                p.locator('#submit',has_text='预检通过').wait_for()
                assert p.locator('#submit button[type=submit]').is_disabled()
                auth(0)
                p.locator('#submit',has_text='预检通过').wait_for()
                api=base+'/admin/api'
                sess=p.request.get(api+'/session').json()
                csrf={'X-Console-CSRF':sess['csrf']}
                assert p.request.get(api+'/ops/v1/cells').status==403
                assert p.request.post(api+'/ops/v1/jobs',headers={**csrf,'Origin':'https://example.invalid'},data={}).status==403
                assert p.request.get(api+'/ops/v1/cells',headers=csrf).status==200
                assert p.request.get(api+'/openapi.json').headers['cache-control']=='private, no-store'
                assert p.request.get(api+'/openapi.yaml').ok
                p.goto(api+'?agent=missing#submit')
                p.locator('#submit',has_text='指定目标不可用').wait_for()
                assert p.locator('#submit button[type=submit]').is_disabled()
                p.goto(api+'?env=demo&agent=opencode&provider=opencode-zen#submit')
                p.locator('#submit',has_text='预检通过').wait_for()
                p.select_option('#submit [name=purpose]','matrix')
                p.once('dialog',lambda d:d.dismiss())
                p.click('#submit button[type=submit]')
                p.select_option('#submit [name=purpose]','diagnostic')
                assert not db.execute('SELECT count(*) FROM ops_jobs').fetchone()[0]
                assert not Router.requests
                check_width()
                p.locator('#submit').get_by_text('JSON Body',exact=True).click()
                payload=json.loads(p.locator('#submit textarea').input_value())
                assert payload['provider']=='opencode-zen'
                p.locator('#submit').get_by_text('返回表单',exact=True).click()
                p.click('#submit button[type=submit]')
                p.locator('#ac-job',has_text='执行完成').wait_for()
                p.locator('#ac-job').get_by_text('场景',exact=True).click()
                assert len(Router.requests)==4,Router.requests
                assert not p.evaluate("document.body.innerText.includes("+json.dumps(ROOT_KEY)+")")
                assert TOKENS[0] not in p.content()
                assert TOKENS[0] not in p.evaluate('JSON.stringify([localStorage,sessionStorage])')
                p.locator('#ac-job').get_by_text('HTTP',exact=True).click()
                check_width()
                p.locator('#ac-job').get_by_text('产物',exact=True).click()
                p.locator('#ac-job').get_by_text('分段查看').first.click()
                p.locator('#artifact .ac-response',has_text='200').wait_for()
                with p.expect_download() as download:
                    p.locator('#ac-job').get_by_text('下载 ZIP',exact=True).click()
                assert download.value.suggested_filename.endswith('.zip')
                p.click('#ac-tabs button:last-child')
                p.locator('#ac-history',has_text='创建测试任务').wait_for()
                assert db.execute("SELECT count(*) FROM ops_audit WHERE source='web_console' AND operation_id='submit' AND job_id IS NOT NULL AND status=202").fetchone()==(1,)
                job, run=db.execute('SELECT id,run_id FROM ops_jobs').fetchone()
                p.goto(api+'?id='+job+'#status')
                p.locator('#ac-job',has_text='执行完成').wait_for()
                p.locator('#ac-job').get_by_text('重新执行',exact=True).click()
                p.once('dialog',lambda d:d.accept())
                p.click('#replay button[type=submit]')
                p.locator('#replay .ac-response',has_text='202').wait_for()
                p.locator('#ac-job',has_text='执行完成').wait_for()
                assert len(Router.requests)==8
                other=db.execute('SELECT id FROM ops_jobs WHERE source=?',(job,)).fetchone()[0]
                p.goto(api+'?id='+job+'#compare')
                p.fill('#compare [name=other]',other)
                p.click('#compare button[type=submit]')
                p.locator('#compare .ac-response',has_text='200').wait_for()
                p.goto(api+'?run='+str(run)+'#history')
                p.click('#history button[type=submit]')
                p.locator('#history .ac-response',has_text='200').wait_for()
                p.click('[data-theme-toggle]')
                check_width()
                p.click('#ac-auth')
                p.locator('#ac-grant').get_by_text('解除授权').click()
                p.wait_for_selector('#ac-dialog',state='hidden')
                assert p.request.get(api+'/ops/v1/cells',headers=csrf).status==403
                auth(1)
                assert p.request.get(api+'/ops/v1/cells',headers=csrf).status==403
                csrf={'X-Console-CSRF':p.request.get(api+'/session').json()['csrf']}
                assert job not in p.request.get(api+'/history',headers=csrf).text()
                auth(0)
                csrf={'X-Console-CSRF':p.request.get(api+'/session').json()['csrf']}
                grants.write_text('[]')
                assert p.request.get(api+'/ops/v1/cells',headers=csrf).status==401
                assert not errors,errors
            try:
                check()
            except Exception:
                print('Errors',errors,p.url,p.locator('#ac-notice,#ac-auth-error').all_text_contents())
                raise
            browser.close()
            print('PASS',mode,'API console auth, scope, CSRF, jobs, reports, ZIP, history, mobile, revocation')
    finally:
        proc.terminate()
        proc.wait(timeout=16)
        router.shutdown()
