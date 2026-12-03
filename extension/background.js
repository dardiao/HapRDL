// rdl 视频嗅探 — background service worker
// 只监听，不拦截、不改请求：看到 .m3u8/.mpd/.mp4/.m4s/.ts 就记下来，
// 等用户在 popup 里点下载，才 POST 到本机 rdl serve（127.0.0.1:8472）。

const MEDIA_RE = /\.(m3u8|mpd|mp4|m4s|m4v|m4a|ts)(\?|#|$)/i;
const SERVER = "http://127.0.0.1:8472";

async function remember(tabId, url) {
  if (!tabId || tabId < 0) return;
  const key = `tab_${tabId}`;
  const data = await chrome.storage.local.get(key);
  const list = data[key] || [];
  if (!list.some((e) => e.url === url)) {
    list.push({ url, time: Date.now() });
    // 一个标签页最多留 50 条
    await chrome.storage.local.set({ [key]: list.slice(-50) });
  }
}

chrome.webRequest.onBeforeRequest.addListener(
  (details) => {
    if (MEDIA_RE.test(details.url)) {
      remember(details.tabId, details.url);
    }
  },
  { urls: ["http://*/*", "https://*/*"] }
);

// 标签页关掉就清掉它的记录
chrome.tabs.onRemoved.addListener((tabId) => {
  chrome.storage.local.remove(`tab_${tabId}`);
});

// 发给本机 rdl serve 下载：popup 和右键菜单共用
async function sendToRdl(url, title) {
  const res = await fetch(`${SERVER}/sniff`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ url, title: title || null }),
  });
  return res.json();
}

// 右键点任意链接 → 用 rdl 下载这个链接（不用先打开 popup）
chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.create({
    id: "rdl-download-link",
    title: "用 rdl 下载这个链接",
    contexts: ["link"],
  });
});

chrome.contextMenus.onClicked.addListener(async (info) => {
  if (info.menuItemId !== "rdl-download-link" || !info.linkUrl) return;
  try {
    await sendToRdl(info.linkUrl, null);
    chrome.notifications.create({
      type: "basic",
      iconUrl: "icon.png",
      title: "rdl",
      message: "已发给 rdl 开始下载（文件存 ~/Downloads）",
    });
  } catch (e) {
    chrome.notifications.create({
      type: "basic",
      iconUrl: "icon.png",
      title: "rdl 没连上",
      message: "先在终端跑 rdl serve，再点右键下载",
    });
  }
});

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (msg.action === "send") {
    sendToRdl(msg.url, msg.title || null)
      .then((j) => sendResponse({ ok: true, id: j.id }))
      .catch((e) => sendResponse({ ok: false, error: String(e) }));
    return true; // 异步回
  }
  if (msg.action === "ping") {
    fetch(`${SERVER}/`)
      .then((r) => r.json())
      .then(() => sendResponse({ ok: true }))
      .catch(() => sendResponse({ ok: false }));
    return true;
  }
});
