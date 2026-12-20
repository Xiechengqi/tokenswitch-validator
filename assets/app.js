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
  function openDrawer() {
    var drawer = document.getElementById("drawer");
    var mask = document.getElementById("drawer-mask");
    if (!drawer || !mask) return;
    drawer.classList.add("open");
    mask.classList.add("open");
    var close = drawer.querySelector("[data-drawer-close]");
    if (close) close.focus();
  }
  function closeDrawer() {
    var drawer = document.getElementById("drawer");
    var mask = document.getElementById("drawer-mask");
    if (!drawer || !mask) return;
    drawer.classList.remove("open");
    mask.classList.remove("open");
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
  function refreshMatrix(force) {
    var root = document.getElementById("matrix-live");
    if (!root || matrixRefreshInFlight || document.hidden) return;
    if (!force && root.querySelector(".cell-wrap:hover")) return;
    matrixRefreshInFlight = true;
    var scroller = root.querySelector(".matrix-scroll");
    var left = scroller ? scroller.scrollLeft : 0;
    var top = scroller ? scroller.scrollTop : 0;
    fetch(window.location.pathname + window.location.search, {
      credentials: "same-origin",
      headers: { "X-TSV-Live": "1" }
    }).then(function (response) {
      if (!response.ok) throw new Error("matrix refresh failed");
      return response.text();
    }).then(function (html) {
      var doc = new DOMParser().parseFromString(html, "text/html");
      var next = doc.getElementById("matrix-live");
      if (!next) return;
      root.innerHTML = next.innerHTML;
      if (window.htmx) window.htmx.process(root);
      scroller = root.querySelector(".matrix-scroll");
      if (scroller) {
        scroller.scrollLeft = left;
        scroller.scrollTop = top;
      }
    }).catch(function () {
      /* The next SSE event or reconnect will retry; live refresh must not spam. */
    }).finally(function () {
      matrixRefreshInFlight = false;
    });
  }

  function wireMatrixLive() {
    if (!document.getElementById("matrix-live")) return;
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

  document.addEventListener("DOMContentLoaded", function () {
    wireNav();
    wireConfirm();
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
    });

    /* server-rendered toast, emitted once at paint time */
    document.querySelectorAll("[data-toast]").forEach(function (el) {
      toast(el.getAttribute("data-toast") || "", el.getAttribute("data-toast-kind") || "ok");
      el.remove();
    });
  });

  /* htmx hooks: open the drawer when a fragment lands in it; rewire close buttons */
  document.addEventListener("htmx:afterSwap", function (ev) {
    var t = ev.target;
    if (t && t.id === "drawer") {
      openDrawer();
      t.querySelectorAll("[data-drawer-close]").forEach(function (btn) {
        btn.addEventListener("click", closeDrawer);
      });
    }
  });
  document.addEventListener("htmx:responseError", function () {
    toast("请求失败，请重试 / Request failed", "error");
  });
})();
