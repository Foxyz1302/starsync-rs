// ==UserScript==
// @name         Open in Starsync
// @namespace    https://github.com/Foxyz1302/starsync-rs
// @version      1.0.0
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

  GM_registerMenuCommand("Open in Starsync", () => {
    window.location.href =
      "starsync://open?url=" + encodeURIComponent(window.location.href);
  });
})();
