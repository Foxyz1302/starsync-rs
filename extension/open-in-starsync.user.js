// ==UserScript==
// @name         Open in Starsync
// @namespace    https://github.com/Foxyz1302/starsync-rs
// @version      1.1.0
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

  function openInStarsync(url) {
    window.location.href = OPEN_PREFIX + encodeURIComponent(url);
  }

  // Tampermonkey toolbar-menu entry (fallback when the button is
  // not visible).
  GM_registerMenuCommand("Open in Starsync", () => {
    openInStarsync(window.location.href);
  });

  // A real on-page button: its click is a genuine user gesture in
  // the page, which browsers require before launching an external
  // protocol handler. The button is appended to <body> (which
  // survives Bilibili's SPA navigation) and reads the URL at click
  // time; a 1 s watchdog re-appends it if the page removes it.
  const BUTTON_ID = "starsync-open-button";

  function installButton() {
    if (document.getElementById(BUTTON_ID)) return;
    const btn = document.createElement("button");
    btn.id = BUTTON_ID;
    btn.type = "button";
    btn.textContent = "Open in Starsync";
    btn.style.cssText = [
      "position:fixed",
      "right:16px",
      "bottom:16px",
      "z-index:2147483647",
      "padding:8px 14px",
      "border:none",
      "border-radius:20px",
      "background:#00aeec",
      "color:#fff",
      "font-size:14px",
      "font-weight:600",
      "cursor:pointer",
      "box-shadow:0 2px 10px rgba(0,0,0,.35)",
    ].join(";");
    btn.addEventListener("click", () => {
      openInStarsync(window.location.href);
    });
    document.body.appendChild(btn);
  }

  installButton();
  setInterval(installButton, 1000);
})();
