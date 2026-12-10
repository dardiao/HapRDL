// HapRDL 视频嗅探 — background service worker
// 只监听，不拦截、不改请求：看到 .m3u8/.mpd/.mp4/.m4s/.ts 就记下来，
// 等用户在 popup 里点下载，才 POST 到本机 haprdl serve（127.0.0.1:8472）。
// YouTube 视频页面例外：油管的 videoplayback 链接没有 .mp4 这类后缀，抓不到流，
// 所以打开 watch/shorts/live 页面就直接把页面地址发过去，让 haprdl 走 yt-dlp 解析下载。

const MEDIA_RE = /\.(m3u8|mpd|mp4|m4s|m4v|m4a|ts)(\?|#|$)/i;
const YT_PAGE_RE = /^(?:https?:\/\/)?(?:www\.|m\.)?(?:youtube\.com\/(?:watch|shorts|live)|youtu\.be\/)/i;
const SERVER = "http://127.0.0.1:8472";

function isYouTubePage(url) {
  return YT_PAGE_RE.test(url || "");
}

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

// 打开油管视频页面就自动发给 haprdl（和嗅探其它视频一个路子：看到就下）。
// serve 那边会按链接去重，同一个视频打开多次也不会重复建任务；
// 本地服务没开就静静失败，等用户在 haprdl 里点启动嗅探服务。
chrome.tabs.onUpdated.addListener(async (_tabId, changeInfo, tab) => {
  if (changeInfo.status !== "complete" || !tab.url || !isYouTubePage(tab.url)) return;
  try {
    await sendToRdl(tab.url, tab.title || null, "yt");
  } catch (e) {
    // ignore：服务没开
  }
});

// 发给本机 HapRDL serve 下载：popup 和右键菜单共用；kind "yt" = 视频页面，走 yt-dlp 解析
async function sendToRdl(url, title, kind) {
  const body = { url, title: title || null };
  if (kind) body.kind = kind;
  const res = await fetch(`${SERVER}/sniff`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  return res.json();
}

// 右键点任意链接 → 用 HapRDL 下载这个链接（不用先打开 popup）
chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.create({
    id: "haprdl-download-link",
    title: "用 HapRDL 下载这个链接",
    contexts: ["link"],
  });
});

chrome.contextMenus.onClicked.addListener(async (info) => {
  if (info.menuItemId !== "haprdl-download-link" || !info.linkUrl) return;
  try {
    await sendToRdl(info.linkUrl, null);
    chrome.notifications.create({
      type: "basic",
      iconUrl: "icon.png",
      title: "HapRDL",
      message: "已发给 HapRDL 开始下载（文件存 ~/Downloads）",
    });
  } catch (e) {
    chrome.notifications.create({
      type: "basic",
      iconUrl: "icon.png",
      title: "HapRDL 没连上",
      message: "先在终端跑 haprdl serve，再点右键下载",
    });
  }
});

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (msg.action === "send") {
    sendToRdl(msg.url, msg.title || null, msg.kind || null)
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
