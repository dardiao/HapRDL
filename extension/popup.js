// popup：列出当前标签页抓到的视频链接，点下载就发给本机 HapRDL。
// 当前页是 YouTube 视频页时，上面多一个“下载当前页面视频”按钮
// （油管的流地址没有 .mp4 后缀，抓不到，直接把页面地址发过去走 yt-dlp 解析）。
const statusEl = document.getElementById("status");
const listEl = document.getElementById("list");
const ytBtn = document.getElementById("yt");

const YT_PAGE_RE = /^(?:https?:\/\/)?(?:www\.|m\.)?(?:youtube\.com\/(?:watch|shorts|live)|youtu\.be\/)/i;

function isYouTubePage(url) {
  return YT_PAGE_RE.test(url || "");
}

function kindOf(url) {
  const u = url.split("?")[0].toLowerCase();
  if (u.endsWith(".m3u8")) return "HLS";
  if (u.endsWith(".mpd")) return "DASH";
  if (u.endsWith(".mp4")) return "MP4";
  if (u.endsWith(".ts")) return "TS 分片";
  return "媒体";
}

async function refresh() {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  const ping = await chrome.runtime.sendMessage({ action: "ping" });
  if (!ping.ok) {
    statusEl.textContent = "没连上本地服务：先在终端跑 haprdl serve，再刷新这个页面。";
    statusEl.className = "bad";
  } else {
    statusEl.textContent = "本地服务已连接。";
    statusEl.className = "";
  }
  // YouTube 视频页：显示“下载当前页面视频”按钮
  if (isYouTubePage(tab.url)) {
    ytBtn.style.display = "";
    ytBtn.disabled = false;
    ytBtn.textContent = "下载当前页面视频";
    ytBtn.onclick = async () => {
      ytBtn.disabled = true;
      ytBtn.textContent = "已发送…";
      const r = await chrome.runtime.sendMessage({
        action: "send",
        url: tab.url,
        title: tab.title || null,
        kind: "yt",
      });
      ytBtn.textContent = r.ok ? `已发送 #${r.id}` : `失败：${r.error || "未知"}`;
    };
  } else {
    ytBtn.style.display = "none";
  }
  const key = `tab_${tab.id}`;
  const data = await chrome.storage.local.get(key);
  const items = (data[key] || []).slice().reverse();
  listEl.innerHTML = "";
  if (items.length === 0) {
    listEl.textContent = "这个页面还没抓到视频。播一下视频再打开。";
    return;
  }
  for (const it of items) {
    const div = document.createElement("div");
    div.className = "item";
    const url = document.createElement("div");
    url.className = "url";
    url.textContent = it.url;
    const row = document.createElement("div");
    row.className = "row";
    const kind = document.createElement("span");
    kind.className = "kind";
    kind.textContent = `${kindOf(it.url)} · ${new Date(it.time).toLocaleTimeString()}`;
    const btn = document.createElement("button");
    btn.textContent = "下载";
    btn.onclick = async () => {
      btn.disabled = true;
      btn.textContent = "已发送…";
      const r = await chrome.runtime.sendMessage({
        action: "send",
        url: it.url,
        title: tab.title || null,
      });
      btn.textContent = r.ok ? `已发送 #${r.id}` : `失败：${r.error || "未知"}`;
    };
    row.appendChild(kind);
    row.appendChild(btn);
    div.appendChild(url);
    div.appendChild(row);
    listEl.appendChild(div);
  }
}

document.getElementById("all").onclick = async () => {
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  const data = await chrome.storage.local.get(`tab_${tab.id}`);
  const items = data[`tab_${tab.id}`] || [];
  for (const it of items) {
    await chrome.runtime.sendMessage({ action: "send", url: it.url, title: tab.title || null });
  }
  refresh();
};

refresh();
