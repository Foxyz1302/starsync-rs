// ==UserScript==
// @name         Open in Starsync
// @namespace    https://github.com/Foxyz1302/starsync-rs
// @version      1.2.0
// @description  Send a Bilibili video page to the Starsync desktop app.
// @author       Foxyz1302
// @match        *://bilibili.com/*
// @match        *://*.bilibili.com/*
// @match        *://b23.tv/*
// @grant        GM_registerMenuCommand
// @run-at       document-idle
// @license      MIT
// ==/UserScript==

(function () {
  "use strict";

  const OPEN_PREFIX = "starsync://open?url=";
  const BUTTON_ID = "starsync-open-button";
  const HOVER_ID = "starsync-hover-button";
  const MENU_ID = "starsync-context-menu";

  function openInStarsync(url) {
    window.location.href = OPEN_PREFIX + encodeURIComponent(url);
  }

  // Bilibili video page/link shapes the app resolves (the app-side
  // allowlist is the real gate; this only decides where UI appears).
  function isBiliVideoUrl(raw) {
    if (!raw) return false;
    try {
      const url = new URL(raw, window.location.href);
      if (url.protocol !== "http:" && url.protocol !== "https:") return false;
      const host = url.hostname;
      const isBili =
        host === "bilibili.com" ||
        host === "b23.tv" ||
        host.endsWith(".bilibili.com");
      if (!isBili) return false;
      return (
        /^\/(video|bangumi\/play|cheese\/play)\//.test(url.pathname) ||
        host === "b23.tv"
      );
    } catch {
      return false;
    }
  }

  // Tampermonkey toolbar-menu entry (fallback; the page-integrated
  // surfaces below are the primary paths).
  GM_registerMenuCommand("Open in Starsync", () => {
    openInStarsync(window.location.href);
  });

  const BTN_STYLE = [
    "display:inline-flex",
    "align-items:center",
    "gap:5px",
    "padding:4px 10px",
    "border:none",
    "border-radius:16px",
    "background:rgba(0,174,236,.12)",
    "color:#00aeec",
    "font-size:13px",
    "font-weight:600",
    "line-height:1.4",
    "cursor:pointer",
    "white-space:nowrap",
  ].join(";");

  function makeButton(id, label, style) {
    const btn = document.createElement("button");
    btn.id = id;
    btn.type = "button";
    btn.textContent = label;
    btn.style.cssText = style;
    return btn;
  }

  // --- Watch page: a button inside Bilibili's own action toolbar --
  // (like / coin / collect / share row). Insertion points, most
  // specific first; the floating pill is only the last resort when
  // none of them exists (page layouts differ: watch vs article).
  function toolbarButton() {
    const btn = makeButton(BUTTON_ID, "Open in Starsync", BTN_STYLE);
    btn.style.marginLeft = "8px";
    btn.addEventListener("click", () => {
      openInStarsync(window.location.href);
    });

    const items = document.querySelectorAll(".video-toolbar-item");
    for (const item of items) {
      if (item.textContent && item.textContent.includes("\u5206\u4eab")) {
        item.parentNode.insertBefore(btn, item);
        return true;
      }
    }
    const left =
      document.querySelector(".video-toolbar-container .toolbar-left") ||
      document.querySelector(".video-toolbar-container");
    if (left) {
      left.appendChild(btn);
      return true;
    }
    const pill = makeButton(
      BUTTON_ID,
      "Open in Starsync",
      BTN_STYLE +
        ";position:fixed;right:16px;bottom:16px;z-index:2147483647;" +
        "padding:8px 14px;border-radius:20px;background:#00aeec;color:#fff;" +
        "box-shadow:0 2px 10px rgba(0,0,0,.35)"
    );
    pill.addEventListener("click", () => {
      openInStarsync(window.location.href);
    });
    document.body.appendChild(pill);
    return true;
  }

  let lastPath = "";
  function ensureToolbarButton() {
    const existing = document.getElementById(BUTTON_ID);
    if (existing) {
      // A fallback pill upgrades to the real toolbar slot once the
      // toolbar renders.
      const pillOnly = existing.style.position === "fixed";
      if (
        !pillOnly ||
        !document.querySelector(".video-toolbar-container")
      ) {
        return;
      }
      existing.remove();
    }
    if (!isBiliVideoUrl(window.location.href)) return;
    try {
      toolbarButton();
    } catch {
      /* page mid-navigation; the watchdog retries */
    }
  }

  // --- Video cards/links everywhere: one reusable hover button ----
  // positioned over the hovered link's corner. A single fixed
  // element (no per-card DOM writes) survives the SPA's constant
  // list re-renders.
  const hoverBtn = makeButton(
    HOVER_ID,
    "Open in Starsync",
    BTN_STYLE +
      ";position:fixed;z-index:2147483647;display:none;" +
      "background:#00aeec;color:#fff;box-shadow:0 2px 10px rgba(0,0,0,.35)"
  );
  let hoverHref = null;

  function hideHover() {
    hoverHref = null;
    hoverBtn.style.display = "none";
  }

  function showHover(anchor) {
    const href = anchor.href;
    if (!isBiliVideoUrl(href)) return;
    const r = anchor.getBoundingClientRect();
    if (r.width < 60 || r.height < 30) return;
    hoverHref = href;
    hoverBtn.style.display = "inline-flex";
    hoverBtn.style.left = Math.round(r.right - hoverBtn.offsetWidth - 8) + "px";
    hoverBtn.style.top = Math.round(r.top + 8) + "px";
  }

  hoverBtn.addEventListener("click", (e) => {
    e.preventDefault();
    e.stopPropagation();
    if (hoverHref) openInStarsync(hoverHref);
    hideHover();
  });
  hoverBtn.addEventListener("mouseleave", hideHover);

  document.addEventListener(
    "mouseover",
    (e) => {
      if (e.target === hoverBtn) return;
      const anchor =
        e.target instanceof Element ? e.target.closest("a[href]") : null;
      if (anchor && isBiliVideoUrl(anchor.href)) {
        showHover(anchor);
      } else if (hoverHref && !(e.relatedTarget === hoverBtn)) {
        hideHover();
      }
    },
    true
  );
  window.addEventListener("scroll", hideHover, true);
  window.addEventListener("resize", hideHover);

  // --- Right-click on a Bilibili video link: our own mini menu ----
  // (Bilibili's player surface keeps its own menu; this only claims
  // right-clicks on anchors, where the browser menu would appear.)
  const ctxMenu = document.createElement("div");
  ctxMenu.id = MENU_ID;
  ctxMenu.style.cssText = [
    "position:fixed",
    "z-index:2147483647",
    "display:none",
    "min-width:180px",
    "padding:6px",
    "border-radius:10px",
    "background:rgba(24,24,28,.96)",
    "box-shadow:0 6px 24px rgba(0,0,0,.45)",
    "font-size:13px",
    "color:#e8e8ea",
  ].join(";");
  const ctxItem = document.createElement("button");
  ctxItem.type = "button";
  ctxItem.textContent = "Open in Starsync";
  ctxItem.style.cssText = [
    "display:block",
    "width:100%",
    "padding:7px 10px",
    "border:none",
    "border-radius:6px",
    "background:transparent",
    "color:inherit",
    "font-size:inherit",
    "text-align:left",
    "cursor:pointer",
  ].join(";");
  ctxItem.addEventListener("mouseenter", () => {
    ctxItem.style.background = "rgba(0,174,236,.25)";
  });
  ctxItem.addEventListener("mouseleave", () => {
    ctxItem.style.background = "transparent";
  });
  let ctxHref = null;
  ctxItem.addEventListener("click", () => {
    // Capture first: the document-level closer runs (capture phase)
    // before this handler and clears ctxHref.
    const href = ctxHref;
    hideCtxMenu();
    if (href) openInStarsync(href);
  });
  ctxMenu.appendChild(ctxItem);
  document.body.appendChild(ctxMenu);
  document.body.appendChild(hoverBtn);

  function hideCtxMenu() {
    ctxMenu.style.display = "none";
    ctxHref = null;
  }

  document.addEventListener(
    "contextmenu",
    (e) => {
      const anchor =
        e.target instanceof Element ? e.target.closest("a[href]") : null;
      if (!anchor || !isBiliVideoUrl(anchor.href)) return;
      e.preventDefault();
      ctxHref = anchor.href;
      ctxMenu.style.display = "block";
      const w = ctxMenu.offsetWidth;
      const h = ctxMenu.offsetHeight;
      ctxMenu.style.left =
        Math.min(e.clientX, window.innerWidth - w - 8) + "px";
      ctxMenu.style.top =
        Math.min(e.clientY, window.innerHeight - h - 8) + "px";
    },
    true
  );
  document.addEventListener("click", hideCtxMenu, true);
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") hideCtxMenu();
  });
  window.addEventListener("scroll", hideCtxMenu, true);
  window.addEventListener("resize", hideCtxMenu);

  // --- Keep the watch-page button present across SPA navigation ---
  ensureToolbarButton();
  lastPath = window.location.pathname;
  setInterval(() => {
    if (window.location.pathname !== lastPath) {
      lastPath = window.location.pathname;
      hideHover();
      hideCtxMenu();
    }
    ensureToolbarButton();
  }, 1000);
})();
