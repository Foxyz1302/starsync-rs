// "Open in Starsync" — context menu entry. The click handler navigates
// synchronously (no async work first) so the browser's user-gesture
// requirement for external protocols stays satisfied.
const MENU_ID = "open-in-starsync";
const OPEN_PREFIX = "starsync://open?url=";

function isBiliPage(rawUrl) {
  if (!rawUrl) return false;
  try {
    const url = new URL(rawUrl);
    if (url.protocol !== "http:" && url.protocol !== "https:") return false;
    const host = url.hostname;
    return (
      host === "bilibili.com" ||
      host === "b23.tv" ||
      host.endsWith(".bilibili.com")
    );
  } catch {
    return false;
  }
}

function openInStarsync(tabId, pageUrl) {
  if (!tabId || !isBiliPage(pageUrl)) return;
  chrome.tabs.update(tabId, { url: OPEN_PREFIX + encodeURIComponent(pageUrl) });
}

chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.create({
    id: MENU_ID,
    title: "Open in Starsync",
    contexts: ["page"],
    documentUrlPatterns: ["*://*.bilibili.com/*", "*://b23.tv/*"],
  });
});

chrome.contextMenus.onClicked.addListener((info, tab) => {
  if (info.menuItemId === MENU_ID) {
    openInStarsync(tab && tab.id, info.pageUrl);
  }
});
