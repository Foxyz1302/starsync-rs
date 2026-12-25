// Toolbar popup: read the active tab, then hand its URL to Starsync.
// Navigation happens in this click-handler chain (the async tab read
// is allowed here; the context-menu path stays fully synchronous).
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

document.getElementById("open").addEventListener("click", () => {
  chrome.tabs.query({ active: true, currentWindow: true }, (tabs) => {
    const tab = tabs && tabs[0];
    const note = document.getElementById("note");
    if (!tab || !isBiliPage(tab.url)) {
      note.textContent = "Open a Bilibili video page first.";
      return;
    }
    chrome.tabs.update(tab.id, {
      url: OPEN_PREFIX + encodeURIComponent(tab.url),
    });
  });
});
