#!/usr/bin/env python3
"""Isolated acceptance checks. Pass the binary, then chromium, webkit, auth or capacity."""
import os, sys, tempfile, subprocess, time, socket, sqlite3, urllib.request, urllib.error
from pathlib import Path
from concurrent.futures import ThreadPoolExecutor

def fetch(path):
    try:
        with urllib.request.urlopen(base+path, timeout=15) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()

def credentials(restart):
    from playwright.sync_api import sync_playwright
    with sync_playwright() as w:
        browser=w.chromium.launch(executable_path=os.getenv("BROWSER_BIN"))
        def login(secret):
            page=browser.new_page()
            page.set_default_timeout(8000)
            page.goto(base+"/admin")
            page.locator("#password").fill(secret)
            page.locator('button[type=submit]').click()
            page.locator("[data-password-modal-open]").wait_for()
            return page
        if restart:
            login("Local-new-456!")
        else:
            first=login("Local-test-123!")
            second=login("Local-test-123!")
            first.locator("[data-password-modal-open]").click()
            first.locator("#pw_modal_new").fill("Local-new-456!")
            first.locator("#pw_modal_confirm").fill("Local-different")
            first.locator("#pw-modal-form button").click()
            first.locator("#pw-modal-error").wait_for()
            first.locator("#pw_modal_confirm").fill("Local-new-456!")
            first.locator("#pw-modal-form button").click()
            first.locator("#password-modal").wait_for(state="hidden")
            second.goto(base+"/admin")
            second.locator("#password").wait_for()
            first.goto(base+"/admin")
            first.locator("[data-password-modal-open]").wait_for()
        browser.close()
        print("password modal and sessions OK", "after restart" if restart else "before restart")

def service_errors(page):
    # Intercept every service write. Never upgrade the test runner or fetch a release.
    calls=[]
    def intercept(route):
        if route.request.url.endswith('/version-info'):
            return route.continue_()
        calls.append(route.request.url)
        if len(calls)==1:
            return route.fulfill(status=400,content_type='text/html; charset=utf-8',
                body='<!DOCTYPE html><html><head>'+(' '*400)+'</head><body><p data-error-message>等待任务结束</p></body></html>')
        if len(calls)==2:
            return route.fulfill(status=400,json={'error':'正在同步资源'})
        if len(calls)==3:
            return route.fulfill(status=502,content_type='text/html',body='<html>proxy error</html>')
        if route.request.method=='POST':
            return route.fulfill(json={'job':'fake'})
        return route.fulfill(json={'done':True,'error':'校验失败'})
    page.route('**/admin/service/**',intercept)
    upgrade=page.locator('[data-service-action=upgrade] button')
    restart=page.locator('[data-service-action=restart] button')
    for button,expected in [(upgrade,'等待任务结束'),(restart,'正在同步资源'),(upgrade,'HTTP 502'),(upgrade,'校验失败')]:
        button.click()
        page.click('#confirm-ok')
        status=page.locator('#service-progress-status',has_text=expected)
        status.wait_for()
        assert '<' not in status.inner_text()
        assert upgrade.is_enabled() and restart.is_enabled()
    assert len(calls)==5,calls


def check(db):
    db.executescript("""
    INSERT INTO environments(slug,name,public,allow_inference,created_at,updated_at) VALUES('demo','演示环境',1,0,1,1);
    UPDATE agents SET enabled=1;
    INSERT INTO targets(environment_id,provider_id,base_url,api_key,protocols,share_id,model_messages,model_chat,model_responses,updated_at)
      SELECT 1,id,'https://example.invalid','SECRET_TEST','messages,chat,responses','demo','claude','chat','test',1 FROM providers WHERE id>1;
    INSERT INTO runs(environment_id,scope,scenarios,trigger,status,created_at,finished_at) VALUES(1,'cell','basic','manual','completed',1,2);
    """)
    if mode=='capacity':
        db.executescript("""
        WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM seq WHERE x<30)
        INSERT INTO agents(id,key,name,client_family,protocol,binary_path,args_template,output_format,created_at,updated_at,enabled,public)
        SELECT x,'cli'||x,'cli'||x,'codex','responses','/no-cli','',(SELECT output_format FROM agents LIMIT 1),1,1,1,1 FROM seq WHERE x NOT IN (SELECT id FROM agents);
        WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM seq WHERE x<50)
        INSERT INTO providers(id,key,name,created_at,updated_at,enabled,public) SELECT x,'provider'||x,'provider'||x,1,1,1,1 FROM seq WHERE x NOT IN (SELECT id FROM providers);
        INSERT OR IGNORE INTO targets(environment_id,provider_id,base_url,api_key,protocols,share_id,model_responses,updated_at)
          SELECT 1,id,'https://example.invalid','SECRET_TEST','responses','demo','test',1 FROM providers;
        WITH RECURSIVE seq(x) AS (SELECT 0 UNION ALL SELECT x+1 FROM seq WHERE x<99999)
        INSERT INTO cell_results(run_id,environment_id,agent_id,provider_id,status,created_at)
        SELECT 1,1,1+x%30,1+(x/30)%50,'pass',1000+x FROM seq;
        """)
        def measure(path):
            start=time.monotonic()
            status,body=fetch(path)
            assert status==200,(status,body[:200])
            return round(1000*(time.monotonic()-start)),len(body)
        for path in ['/api/v1/matrix?env=demo','/admin/matrix']:
            print(path,'cold',measure(path))
            with ThreadPoolExecutor(2) as pool:
                values=sorted(pool.map(measure,[path]*20))
            print('p95 ms, bytes',values[18])
        return
    db.executescript("""
    UPDATE agents SET public=0,name='SECRET_AGENT' WHERE id=7;
    UPDATE providers SET public=0,name='SECRET_PROVIDER' WHERE id=6;
    INSERT INTO cell_results(run_id,environment_id,agent_id,provider_id,status,created_at,model,summary)
      VALUES(1,1,1,2,'fail',1000,'SECRET_MODEL','SECRET_SUMMARY');
    INSERT INTO scenario_results(cell_result_id,scenario,status,reason_code,detail,created_at) VALUES(1,'basic','fail','SECRET_REASON','SECRET_DETAIL',1000);
    """)
    paths=['/api/v1/matrix','/embed/matrix.svg','/embed/matrix.md','/embed/failures.md']
    for public in [1,0,1]:
        db.execute("UPDATE environments SET public=?",(public,))
        db.commit()
        for path in paths+['/','/api/v1/status']:
            code,body=fetch(path+'?env=demo')
            assert b'SECRET_' not in body,(path,body[:240])
            if path in paths:
                assert code==(200 if public else 404),(code,path,body[:200])
    with urllib.request.urlopen(base+"/api/v1/matrix?env=demo") as first:
        etag=first.headers["ETag"]
    try:
        urllib.request.urlopen(urllib.request.Request(base+"/api/v1/matrix?env=demo",headers={"If-None-Match":etag}))
    except urllib.error.HTTPError as e:
        assert e.code==304,e
    else:
        raise AssertionError("conditional request missed")
    from playwright.sync_api import sync_playwright
    with sync_playwright() as w:
        b=getattr(w,mode).launch(executable_path=os.getenv('BROWSER_BIN'))
        errors=[]
        def new_page(width):
            page=b.new_page(reduced_motion="reduce", viewport={"width":width,"height":800},
                            color_scheme="dark" if width in (320,768,1366) else "light")
            page.on("pageerror",lambda e:errors.append(str(e)))
            page.set_default_timeout(5000)
            return page

        for width in [320,375,768,1024,1366,1440]:
            for path in ['matrix','providers','agents','runs','api','settings','environments/1','../']:
                # Offline emulation affects the whole context, including WebKit's
                # network process. Never reuse that context for later navigation.
                p=new_page(width)
                r=p.goto(base+'/admin/'+path)
                assert r.status==200,(path,r.status)
                if path=='settings' and width==1366:
                    service_errors(p)
                if path=='api':
                    p.wait_for_selector('#ac-list .ac-op')
                    assert p.request.get(base+'/admin/api/session').json()['login'] is False
                    assert p.request.get(base+'/admin/api/ops/v1/cells').status==403
                ow=p.evaluate("document.documentElement.scrollWidth")
                assert ow<=width,(width,path,ow)
                if path=='matrix' and width in [375,1366]:
                    p.wait_for_timeout(400)
                    y=p.locator('.cell-btn').first.bounding_box()['y']
                    print(mode,width,'first result y',y)
                    assert width>375 or y<=300
                    if 'SCREENSHOTS' in os.environ:
                        p.screenshot(path=str(Path(os.environ['SCREENSHOTS'])/f'{mode}-{width}.png'))
                    p.locator('details.schedule-panel summary').click()
                    p.locator('input[name=daily_budget]').fill('333')
                    with p.expect_response(lambda r: 'x-tsv-live' in r.request.headers):
                        p.evaluate('document.dispatchEvent(new CustomEvent("matrix-refresh"))')
                    p.wait_for_timeout(300)
                    assert p.locator('input[name=daily_budget]').input_value()=='333'
                    p.locator('details.schedule-panel summary').click()
                    p.locator('.cell-btn').first.click()
                    p.locator('#drawer.open').wait_for()
                    p.context.set_offline(True)
                    p.evaluate('document.dispatchEvent(new CustomEvent("matrix-refresh"))')
                    p.locator("#live-status").filter(has_text="失败").wait_for()
                    p.context.set_offline(False)
                    p.evaluate('document.dispatchEvent(new Event("visibilitychange"))')
                    p.locator("#live-status").filter(has_text="更新于").wait_for()
                    p.keyboard.press('Escape')
                    assert p.evaluate("document.activeElement.classList.contains('cell-btn')")
                p.close()
        mobile=b.new_page(viewport={"width":375,"height":800},has_touch=True)
        mobile.goto(base+"/admin/matrix")
        mobile.locator(".cell-btn").first.tap()
        mobile.locator("#drawer.open [data-drawer-close]").tap()
        mobile.locator("#drawer.open").wait_for(state="hidden")
        mobile.close()
        p=new_page(1440)
        p.goto(base+"/admin/matrix")
        p.evaluate("document.documentElement.style.zoom='2'")
        assert p.evaluate("document.documentElement.scrollWidth<=innerWidth")
        assert not errors,errors
        b.close()

mode=sys.argv[2]
with tempfile.TemporaryDirectory() as root:
    with socket.socket() as sock:
        sock.bind(('127.0.0.1',0))
        addr='127.0.0.1:'+str(sock.getsockname()[1])
    base='http://'+addr
    env={k:v for k,v in os.environ.items() if not k.startswith('TSV_')}
    if mode=="auth":
        env["TSV_ADMIN_PASSWORD"]="Local-test-123!"
    for restart in ([False,True] if mode=="auth" else [False]):
      if restart:
        del env["TSV_ADMIN_PASSWORD"]
      with subprocess.Popen([sys.argv[1],'--data-dir',root,'--listen',addr],env=dict(env,TSV_OFFLINE='1',RUST_LOG='warn')) as proc:
        try:
            for _ in range(100):
                try:
                    if fetch('/healthz')[0]==200:
                        break
                except OSError:
                    time.sleep(.1)
            else:
                raise RuntimeError("temporary service not ready")
            if mode=="auth":
                credentials(restart)
                continue
            with sqlite3.connect(Path(root)/'validator.db') as db:
                check(db)
        finally:
            proc.terminate()
