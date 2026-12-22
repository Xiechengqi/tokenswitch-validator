/* TokenSwitch Validator — admin UI helpers. No build step, no frameworks.
   CSP-safe: everything is wired with addEventListener, no inline handlers. */
(function () {
  "use strict";

  /* ---- theme: applies before first paint when loaded in <head> ---- */
  var THEME_KEY = "tsv-theme";
  function applyTheme(theme) {
    if (theme !== "light" && theme !== "dark") {
      theme = window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches
        ? "dark"
        : "light";
    }
    document.documentElement.setAttribute("data-theme", theme);
  }
  var stored = null;
  try { stored = window.localStorage.getItem(THEME_KEY); } catch (e) {}
  applyTheme(stored);

  function toggleTheme() {
    var current = document.documentElement.getAttribute("data-theme") === "dark" ? "light" : "dark";
    try { window.localStorage.setItem(THEME_KEY, current); } catch (e) {}
    applyTheme(current);
  }

  /* ---- toast ---- */
  function toast(message, kind) {
    var box = document.getElementById("toasts");
    if (!box) return;
    var el = document.createElement("div");
    el.className = "toast";
    el.setAttribute("role", "status");
    var dot = document.createElement("span");
    dot.className = "dot " + (kind === "error" ? "dot-fail" : "dot-pass");
    el.appendChild(dot);
    el.appendChild(document.createTextNode(message));
    box.appendChild(el);
    window.setTimeout(function () {
      el.classList.add("out");
      window.setTimeout(function () { el.remove(); }, 350);
    }, 4000);
  }

  /* ---- drawer ---- */
  var drawerTrigger, drawerPath, drawerVersion = 0;
  async function refreshDrawer() {
    var drawer=document.querySelector("#drawer.open");
    if (!drawer || !drawerPath || drawerPath.includes("review") || drawerPath.includes("run=")) return;
    var version=++drawerVersion;
    try {
      var response=await fetch(drawerPath,{headers:{"HX-Request":"true"}});
      if (response.redirected || !response.ok || response.headers.get("HX-Redirect")) return;
      var doc=new DOMParser().parseFromString(await response.text(),"text/html");
      if (version!==drawerVersion || !drawer.classList.contains("open") || !doc.querySelector(".drawer-head")) return;
      var top=drawer.scrollTop;
      var active=document.activeElement;
      var post=active.getAttribute("hx-post");
      var get=active.getAttribute("hx-get");
      var focusInside=drawer.contains(active);
      drawer.replaceChildren(...doc.body.childNodes);
      if(window.htmx) window.htmx.process(drawer);
      var close=drawer.querySelector("[data-drawer-close]");
      close.addEventListener("click",closeDrawer);
      if (focusInside) (Array.from(drawer.querySelectorAll("button")).find(function(b){
        return (post && post===b.getAttribute("hx-post")) || (get && get===b.getAttribute("hx-get"));
      }) || close).focus({preventScroll:true});
      drawer.scrollTop=top;
    } catch (_) { toast("详情刷新失败，请重新打开","error"); }
  }
  function openDrawer() {
    var drawer = document.getElementById("drawer");
    var mask = document.getElementById("drawer-mask");
    if (!drawer || !mask) return;
    drawer.inert = false;
    document.querySelectorAll(".shell,.topbar").forEach(function(el){el.inert=true;});
    drawer.classList.add("open");
    mask.classList.add("open");
    var close = drawer.querySelector("[data-drawer-close]");
    if (close) close.focus();
  }
  function closeDrawer() {
    var drawer = document.getElementById("drawer");
    var mask = document.getElementById("drawer-mask");
    if (!drawer || !mask) return;
    if (!drawer.classList.contains("open")) return;
    document.querySelectorAll(".shell,.topbar").forEach(function(el){el.inert=false;});
    drawer.inert=true;
    drawer.classList.remove("open");
    var trigger = drawerTrigger && drawerTrigger.isConnected ? drawerTrigger :
      Array.from(document.querySelectorAll(".cell-btn")).find(function(el){return el.getAttribute("hx-get")===(drawerTrigger?.getAttribute("hx-get") || drawerPath);});
    if (trigger) trigger.focus({preventScroll:true});
    mask.classList.remove("open");
  }

  // Older builds return the shared HTML error page. Only display its message.
  async function actionResponse(response) {
    var type = response.headers.get("content-type") || "";
    var status = response.status;
    var message;
    if (response.redirected && new URL(response.url).pathname === "/login") {
      status = 401;
    } else if (type.includes("application/json")) {
      var data = await response.json().catch(function () { return null; });
      if (response.ok && data && typeof data === "object") return data;
      if (data && typeof data.error === "string") message = data.error;
    } else if (type.includes("text/html")) {
      var doc = new DOMParser().parseFromString(await response.text(), "text/html");
      var node = doc.querySelector("[data-error-message]");
      if (node) message = node.textContent.trim();
    }
    if (status === 401) message = "登录已失效，请刷新页面重新登录。";
    if (!message && status === 403) message = "请求被拒绝，请检查登录状态和反向代理的同源配置。";
    var err = new Error(message || "服务响应异常（HTTP " + status + "），请检查服务状态。");
    err.status = status;
    throw err;
  }

  /* ---- agent view / upgrade modals ---- */
  function agentModal() {
    return {
      dlg: document.getElementById("agent-modal"),
      title: document.getElementById("agent-modal-title"),
      body: document.getElementById("agent-modal-body"),
      output: document.getElementById("agent-modal-output"),
      status: document.getElementById("agent-modal-status"),
    };
  }
  function openAgentModal(parts) {
    if (!parts.dlg) return;
    if (typeof parts.dlg.showModal === "function") parts.dlg.showModal();
    else parts.dlg.setAttribute("open", "open");
  }
  function wireAgentModals() {
    var parts = agentModal();
    if (!parts.dlg) return;
    parts.dlg.querySelectorAll("[data-agent-modal-close]").forEach(function (btn) {
      btn.addEventListener("click", function () {
        if (typeof parts.dlg.close === "function") parts.dlg.close();
        else parts.dlg.removeAttribute("open");
      });
    });
    document.addEventListener("click", function (ev) {
      var t = ev.target;
      if (!(t instanceof HTMLElement)) return;

      var viewBtn = t.closest("[data-agent-view]");
      if (viewBtn) {
        var p = agentModal();
        p.title.textContent = viewBtn.getAttribute("data-agent-name") + " · 只读配置";
        p.body.innerHTML = "<p class=\"small muted\">加载中…</p>";
        p.body.hidden = false;
        p.output.hidden = true;
        p.status.hidden = true;
        openAgentModal(p);
        fetch(viewBtn.getAttribute("data-agent-view"), { credentials: "same-origin" })
          .then(function (r) { return r.text(); })
          .then(function (html) { p.body.innerHTML = html; })
          .catch(function () { p.body.innerHTML = "<p class=\"small muted\">加载失败</p>"; });
        return;
      }

      var upBtn = t.closest("[data-agent-upgrade]");
      if (upBtn && !upBtn.disabled) {
        var p2 = agentModal();
        var name = upBtn.getAttribute("data-agent-name");
        p2.title.textContent = name + " · 升级";
        p2.body.hidden = true;
        p2.output.hidden = false;
        p2.output.textContent = "";
        p2.status.hidden = false;
        p2.status.textContent = "正在启动升级…";
        openAgentModal(p2);
        fetch(upBtn.getAttribute("data-agent-upgrade"), { method: "POST", credentials: "same-origin" })
          .then(actionResponse)
          .then(function (data) {
            var job = data.job;
            var timer = window.setInterval(function () {
              fetch("/admin/upgrade-jobs/" + encodeURIComponent(job), { credentials: "same-origin" })
                .then(function (r) { return r.json(); })
                .then(function (st) {
                  if (typeof st.outputHtml === "string") {
                    // Server-rendered ANSI: SGR highlight/color sequences arrive
                    // as styled spans, html-escaped and safe for innerHTML.
                    p2.output.innerHTML = st.outputHtml;
                    p2.output.scrollTop = p2.output.scrollHeight;
                  }
                  if (st.done) {
                    window.clearInterval(timer);
                    var ok = st.exitCode === 0 && !st.error;
                    p2.status.textContent = ok
                      ? "升级完成（退出码 0）"
                      : "升级失败：" + (st.error || ("退出码 " + st.exitCode));
                    p2.status.className = ok ? "small mt6 aview-ok" : "small mt6 aview-fail";
                  } else {
                    p2.status.textContent = "升级执行中…（" + st.machine + "）";
                  }
                })
                .catch(function () {});
            }, 900);
          })
          .catch(function (err) {
            p2.status.textContent = "无法启动升级：" + (err && err.message ? err.message : "请求失败");
          });
      }
    });
  }

  /* ---- async Router re-sync: spinner on the button, toast on completion ---- */
  /* ---- sidebar password modal: lazy fragment + JSON submit ---- */
  function wirePasswordModal() {
    var dlg = document.getElementById("password-modal");
    if (!dlg) return;
    var body = document.getElementById("password-modal-body");
    function openDlg() {
      if (typeof dlg.showModal === "function") dlg.showModal();
      else dlg.setAttribute("open", "open");
    }
    function closeDlg() {
      if (typeof dlg.close === "function") dlg.close();
      else dlg.removeAttribute("open");
    }
    dlg.querySelectorAll("[data-password-modal-close]").forEach(function (btn) {
      btn.addEventListener("click", closeDlg);
    });
    document.addEventListener("click", function (ev) {
      var t = ev.target;
      if (!(t instanceof HTMLElement)) return;
      if (!t.closest("[data-password-modal-open]")) return;
      body.innerHTML = '<p class="small muted">加载中…</p>';
      openDlg();
      fetch("/admin/password/modal", { credentials: "same-origin" })
        .then(function (r) { return r.text(); })
        .then(function (html) { body.innerHTML = html; })
        .catch(function () { body.innerHTML = '<p class="small muted">加载失败</p>'; });
    });
    dlg.addEventListener("submit", function (ev) {
      var form = ev.target;
      if (!(form instanceof HTMLFormElement) || form.id !== "pw-modal-form") return;
      ev.preventDefault();
      var errBox = body.querySelector("#pw-modal-error");
      var submitBtn = form.querySelector('button[type="submit"]');
      if (submitBtn) submitBtn.disabled = true;
      fetch(form.action, { method: "POST", body: new URLSearchParams(new FormData(form)), credentials: "same-origin" })
        .then(function (r) { if(r.redirected){location.assign(r.url);throw Error();} return r.json(); })
        .then(function (data) {
          if (data && data.ok) {
            closeDlg();
            toast("密码已修改，其他会话已失效 / Password changed", "ok");
            return;
          }
          if (submitBtn) submitBtn.disabled = false;
          if (errBox) {
            errBox.textContent = (data && data.error) || "修改失败，请重试";
            errBox.hidden = false;
          }
        })
        .catch(function () {
          if (submitBtn) submitBtn.disabled = false;
          if (errBox) {
            errBox.textContent = "请求失败，请重试";
            errBox.hidden = false;
          }
        });
    });
  }

  /* ---- confirm dialog: forms carrying data-confirm are held until confirmed ---- */
  var pendingForm = null;
  function wireConfirm() {
    var dlg = document.getElementById("confirm-dialog");
    if (!dlg) return;
    var msg = document.getElementById("confirm-message");
    var okBtn = document.getElementById("confirm-ok");
    var cancelBtn = document.getElementById("confirm-cancel");
    document.addEventListener("submit", function (ev) {
      var form = ev.target;
      if (!(form instanceof HTMLFormElement)) return;
      var text = form.getAttribute("data-confirm");
      if (!text || form.dataset.confirmed === "1") return;
      ev.preventDefault();
      pendingForm = form;
      if (msg) msg.textContent = text;
      if (typeof dlg.showModal === "function") {
        dlg.showModal();
      } else if (window.confirm(text)) {
        form.dataset.confirmed = "1";
        form.submit();
      }
    }, true);
    if (okBtn) okBtn.addEventListener("click", function () {
      dlg.close();
      if (pendingForm) {
        pendingForm.dataset.confirmed = "1";
        if (pendingForm.requestSubmit) pendingForm.requestSubmit();
        else pendingForm.submit();
        pendingForm = null;
      }
    });
    if (cancelBtn) cancelBtn.addEventListener("click", function () {
      pendingForm = null;
      dlg.close();
    });
  }

  /* ---- mobile nav ---- */
  function wireNav() {
    var btn = document.getElementById("nav-toggle");
    if (btn) {
      btn.addEventListener("click", function () {
        document.body.classList.toggle("nav-open");
      });
    }
    document.addEventListener("click", function (ev) {
      if (!document.body.classList.contains("nav-open")) return;
      var sidebar = document.querySelector(".sidebar");
      var toggle = document.getElementById("nav-toggle");
      var t = ev.target;
      if (sidebar && t instanceof Node && !sidebar.contains(t) && !(toggle && toggle.contains(t))) {
        document.body.classList.remove("nav-open");
      }
    });
  }


  /* ---- live matrix: server-sent events trigger a partial HTML refresh ---- */
  var matrixRefreshInFlight = false;
  var refreshPending = false;
  function filterMatrix() {
    var input = document.getElementById("matrix-search");
    if (!input) return;
    var q = input.value.trim().toLowerCase();
    var hits = document.getElementById("only-hits").checked;
    var columns = Array.from(document.querySelectorAll(".matrix thead th"));
    var visible = new Set();
    document.querySelectorAll(".matrix tbody tr").forEach(function (row) {
      var any = false;
      Array.from(row.cells).slice(1).forEach(function (cell,i) {
        var name = row.cells[0].textContent+" "+columns[i+1].textContent;
        cell.hidden = !name.toLowerCase().includes(q) || (hits && !!cell.querySelector(".cell-dim"));
        if (!cell.hidden) { any = true; visible.add(i+1); }
      });
      row.hidden = !any;
    });
    document.querySelectorAll(".list-view .matrix tbody tr").forEach(function(row){
      row.querySelectorAll("td").forEach(function(td){td.classList.toggle("muted-hit",!!td.querySelector(".cell-dim"));});
    });
    document.getElementById("matrix-empty")?.remove();
    if (!visible.size) {
      var hint=document.createElement("p");
      hint.id="matrix-empty";
      hint.className="empty";
      hint.textContent="暂无匹配。请清除筛选，或在 Agents 接入 CLI 并选择供应商目标。";
      document.getElementById("matrix-grid").prepend(hint);
    }
    columns.forEach(function (col,i) { col.hidden = i > 0 && !visible.has(i); });
  }
  function refreshMatrix() {
    var root = document.getElementById("matrix-live");
    if (!root) return;
    if (matrixRefreshInFlight || document.hidden) { refreshPending = true; return; }
    refreshPending = false;
    matrixRefreshInFlight = true;
    var status = document.getElementById("live-status");
    fetch(location.pathname + location.search, {headers: {"X-TSV-Live":"1"}})
    .then(function (response) {
      if (response.redirected) { location.assign(response.url); throw Error(); }
      if (!response.ok) throw Error();
      return response.text();
    }).then(function (html) {
      var doc = new DOMParser().parseFromString(html,"text/html");
      var scroller = root.querySelector(".matrix-scroll");
      var focus = document.activeElement.closest(".cell-wrap");
      var key = focus && focus.querySelector(".cell-btn").getAttribute("hx-get");
      var next = doc.getElementById("matrix-grid");
      if (!next || !doc.getElementById("matrix-head")) throw Error();
      ["matrix-head","matrix-grid"].forEach(function (id) {
        var region = document.getElementById(id);
        region.replaceChildren(...doc.getElementById(id).childNodes);
        if (window.htmx) window.htmx.process(region);
      });
      filterMatrix();
      refreshDrawer();
      var table = root.querySelector(".matrix-scroll");
      table.scrollTo(scroller.scrollLeft,scroller.scrollTop);
      if (key) root.querySelector('[hx-get="'+CSS.escape(key)+'"]')?.focus({preventScroll:true});
      status.textContent = "更新于 "+new Date().toLocaleTimeString();
    }).catch(function () { status.textContent = "刷新失败，等待重连"; })
    .finally(function () {
      matrixRefreshInFlight = false;
      if (refreshPending && !document.hidden) refreshMatrix();
    });
  }

  function wireMatrixLive() {
    if (!document.getElementById("matrix-live")) return;
    var root=document.getElementById("matrix-live");
    root.classList.toggle("list-view",matchMedia("(max-width: 640px)").matches);
    document.getElementById("matrix-view").addEventListener("click",function(){
      root.classList.toggle("list-view");
    });
    document.getElementById("matrix-search").addEventListener("input",filterMatrix);
    document.getElementById("only-hits").addEventListener("change",filterMatrix);
    document.addEventListener("visibilitychange",function(){ if (!document.hidden) refreshMatrix(); });
    filterMatrix();
    var refreshSoon = function (force) {
      window.setTimeout(function () { refreshMatrix(force); }, 120);
    };
    document.addEventListener("matrix-refresh", function () { refreshSoon(true); });
    document.addEventListener("htmx:afterRequest", function (ev) {
      var elt = ev.detail && ev.detail.elt;
      if (elt && elt.closest && elt.closest("#matrix-live")) refreshSoon(true);
    });
    window.setInterval(function () {
      var root = document.getElementById("matrix-live");
      if (root && root.querySelector(".cell-stop")) refreshMatrix(false);
    }, 4000);
    if (window.EventSource) {
      var source = new EventSource("/admin/events");
      source.onopen = refreshMatrix;
      source.onerror = function(){ document.getElementById("live-status").textContent="连接中断，正在重连"; };
      source.onmessage = function (ev) {
        try {
          var payload = JSON.parse(ev.data || "{}");
          if (typeof payload.type === "string" && payload.type.indexOf("run_") === 0) {
            refreshSoon();
          }
        } catch (_) {
          refreshSoon();
        }
      };
    }
  }

  /* ---- service version management: restart/upgrade/rollback with polling ----
     Every one of these actions ends the process answering them, so the UI
     flow is: fire the POST, then poll version-info until the uptime proof
     shows a younger process, then reload. */
  function wireServiceActions() {
    var panel = document.getElementById("service-progress");
    if (!panel) return;
    var statusEl = document.getElementById("service-progress-status");
    var logEl = document.getElementById("service-progress-log");

    function setStatus(text, bad) {
      statusEl.textContent = text;
      statusEl.className = bad ? "small aview-fail" : "small muted";
    }
    function logLine(text) {
      logEl.textContent += text + "\n";
      logEl.scrollTop = logEl.scrollHeight;
    }
    var locked = null;
    function lockButtons() {
      locked = document.querySelectorAll("[data-service-action] button[type=submit]:enabled");
      locked.forEach(function (b) { b.disabled = true; });
    }
    function fail(message) {
      setStatus(message, true);
      if (locked) locked.forEach(function (b) { b.disabled = false; });
      locked = null;
    }

    function versionInfo() {
      return fetch("/admin/service/version-info", { credentials: "same-origin", cache: "no-store" })
        .then(actionResponse);
    }

    function watchRestartAndReload(baseline) {
      setStatus("服务重启中，等待恢复…");
      logLine("等待服务重新上线…");
      var until = Date.now() + 180000;
      async function check() {
        if (Date.now() >= until) {
          fail("等待超时（3 分钟）。请检查服务器状态后再操作。");
          return;
        }
        try {
          var info = await versionInfo();
          if (info.restartError && info.startedAt === baseline.startedAt) {
            fail("服务重启失败：" + info.restartError);
            return;
          }
          var restarted = info.startedAt != null && baseline.startedAt != null
            ? info.startedAt !== baseline.startedAt : info.uptimeSecs < baseline.uptimeSecs;
          if (restarted) {
            setStatus("服务已恢复，正在刷新页面…");
            window.setTimeout(function () { window.location.reload(); }, 700);
            return;
          }
        } catch (err) {
          // A new process has no access to the old in-memory login session.
          if (err.status === 401) {
            window.location.reload();
            return;
          }
        }
        window.setTimeout(check, 2000);
      }
      window.setTimeout(check, 2000);
    }

    function pollUpgradeJob(job, baseline) {
      var failures = 0;
      async function poll() {
        try {
          var response = await fetch("/admin/service/upgrade-jobs/" + encodeURIComponent(job),
            { credentials: "same-origin", cache: "no-store" });
          var st = await actionResponse(response);
          failures = 0;
          if (typeof st.log === "string") {
            logEl.textContent = st.log;
            logEl.scrollTop = logEl.scrollHeight;
          }
          if (st.done) {
            if (st.error) fail("升级失败：" + st.error);
            else if (st.restarting) watchRestartAndReload(baseline);
            else fail("升级任务已结束，请刷新页面核对版本。");
            return;
          }
          var names = { downloading: "下载中", verifying: "校验中", installing: "安装中", starting: "启动中" };
          setStatus("升级" + (names[st.phase] || "进行中") + "…");
        } catch (err) {
          if (err.status === 401) {
            window.location.reload();
            return;
          }
          if (err.status === 404) {
            // A successful restart discards the in-memory job registry.
            try {
              var current = await versionInfo();
              if (current.startedAt != null && current.startedAt !== baseline.startedAt) {
                window.location.reload();
                return;
              }
            } catch (_) { /* report the original job error */ }
          }
          if (err.status >= 400 && err.status < 500) {
            fail("无法查询升级进度：" + err.message);
            return;
          }
          if (++failures >= 3) {
            logLine("升级进度连接中断，正在核对服务状态。");
            watchRestartAndReload(baseline);
            return;
          }
        }
        window.setTimeout(poll, 1000);
      }
      window.setTimeout(poll, 1000);
    }

    document.addEventListener("submit", async function (ev) {
      var form = ev.target;
      if (!(form instanceof HTMLFormElement)) return;
      var action = form.getAttribute("data-service-action");
      if (!action) return;
      if (form.getAttribute("data-confirm") && form.dataset.confirmed !== "1") return;
      ev.preventDefault();
      ev.stopPropagation();
      delete form.dataset.confirmed;
      if (locked) return;

      panel.hidden = false;
      logEl.textContent = "";
      lockButtons();
      setStatus("正在执行…");
      var baseline;
      try {
        baseline = await versionInfo();
        var response = await fetch(form.action, { method: "POST", credentials: "same-origin" });
        var data = await actionResponse(response);
        if (action === "upgrade") {
          if (!data.job) return fail("未收到升级任务编号，请刷新页面核对服务状态。");
          logLine("升级任务已启动");
          pollUpgradeJob(data.job, baseline);
        } else {
          logLine((action === "rollback" ? "回滚" : "重启") + "已调度");
          watchRestartAndReload(baseline);
        }
      } catch (err) {
        // A transport reset after dispatch may mean the process already exited.
        if (baseline && !err.status && action !== "upgrade") {
          watchRestartAndReload(baseline);
          return;
        }
        fail("操作失败：" + (err.message || "请求失败"));
      }
    });
  }

  document.addEventListener("DOMContentLoaded", function () {
    wireNav();
    document.querySelectorAll("[data-summary]").forEach(button=>button.onclick=async()=>{
      try { await navigator.clipboard.writeText(button.dataset.summary); button.textContent="已复制摘要"; }
      catch { button.textContent="复制失败，请检查剪贴板权限"; }
    });
    document.querySelectorAll("[data-diagnostic]").forEach(function(form){
      form.addEventListener("submit",async function(ev){
        ev.preventDefault();
        if(form.dataset.busy || !ev.submitter)return;
        if(ev.submitter.value==="live" && !confirm("将发起真实路由测试，可能调用主备多个 Share 并产生费用。按 Router 限额计，不计入 CLI 预算。继续？"))return;
        var body=new URLSearchParams(new FormData(form));
        body.set("action",ev.submitter.value);
        var out=form.querySelector("output");
        form.dataset.busy="1";out.textContent="正在核对…";
        try{
          var r=await fetch(form.action,{method:"POST",body:body});
          if(r.redirected){location.assign(r.url);return;}
          out.textContent=r.ok?await r.text():"验证未完成，请确认授权与推理设置";
        }catch(e){out.textContent="连接中断，结果未知，请先查看审计记录";}
        finally{delete form.dataset.busy;}
      });
    });
    document.querySelectorAll(".agent-tables table").forEach(function(table){
      var labels=Array.from(table.querySelectorAll("thead th"),function(n){return n.textContent;});
      table.querySelectorAll("tbody tr").forEach(function(row){
        Array.from(row.cells).forEach(function(cell,i){cell.dataset.label=labels[i]||"";});
      });
    });
    wireConfirm();
    wireServiceActions();

  wireAgentModals();
  wirePasswordModal();
    wireMatrixLive();

    /* toggle switches submit their enclosing form immediately */
    document.querySelectorAll("[data-autosubmit]").forEach(function (input) {
      input.addEventListener("change", function () {
        var form = input.closest("form");
        if (form) form.submit();
      });
    });

    document.querySelectorAll("[data-theme-toggle]").forEach(function (btn) {
      btn.addEventListener("click", toggleTheme);
    });
    document.querySelectorAll("[data-drawer-close]").forEach(function (btn) {
      btn.addEventListener("click", closeDrawer);
    });
    var mask = document.getElementById("drawer-mask");
    if (mask) mask.addEventListener("click", closeDrawer);
    document.addEventListener("keydown", function (ev) {
      if (ev.key === "Escape") closeDrawer();
      var drawer=document.querySelector("#drawer.open");
      if(drawer && ev.key==="Tab"){
        var items=drawer.querySelectorAll("button:not([disabled]),a[href],input:not([disabled])");
        var first=items[0], last=items[items.length-1];
        if(ev.shiftKey && document.activeElement===first){ev.preventDefault();last.focus();}
        else if(!ev.shiftKey && document.activeElement===last){ev.preventDefault();first.focus();}
      }
    });

    /* server-rendered toast, emitted once at paint time */
    document.querySelectorAll("[data-toast]").forEach(function (el) {
      toast(el.getAttribute("data-toast") || "", el.getAttribute("data-toast-kind") || "ok");
      el.remove();
    });
  });

  /* htmx hooks: open the drawer when a fragment lands in it; rewire close buttons */
  document.addEventListener("htmx:beforeRequest",function(ev){
    var el=ev.detail.elt;
    if (ev.detail.target.id==="drawer" && el.hasAttribute("hx-get")) {
      if (!el.closest("#drawer")) drawerTrigger=el;
      drawerVersion++;
      drawerPath=el.getAttribute("hx-get");
    }
  });
  document.addEventListener("htmx:afterRequest",function(ev){
    if(ev.detail.successful && ev.detail.elt.closest("#drawer") && ev.detail.elt.hasAttribute("hx-post")){
      closeDrawer();
      toast(ev.detail.xhr.responseText || "已提交","ok");
    }
  });
  document.addEventListener("htmx:afterSwap", function (ev) {
    var t = ev.target;
    if (t && t.id === "drawer") {
      openDrawer();
      t.querySelectorAll("[data-drawer-close]").forEach(function (btn) {
        btn.addEventListener("click", closeDrawer);
      });
    }
  });
  document.addEventListener("htmx:responseError", function (ev) {
    var doc=new DOMParser().parseFromString(ev.detail.xhr.responseText,"text/html");
    toast(doc.querySelector(".alert,[data-error-message]")?.textContent || "请求失败，请检查配置和预算", "error");
  });
})();
