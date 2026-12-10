// haprdl 页面内下载按钮 — content script
// 在页面上的主视频右上角显示一个小按钮，点一下就发给本机 HapRDL 下载。
// YouTube：发页面地址（走 yt-dlp 解析——油管的 videoplayback 链接没有 .mp4 后缀，
//   抓流没用，而且 <video> 的 src 是 blob 链接，下不了）；
// 其它站：发视频的直链（只有 http(s) 直链才显示按钮，blob 链接不显示，
//   那种站靠后台的流嗅探抓 m3u8/mp4，不用这个按钮）。
// 按钮是 position: fixed 的单个元素，跟着最大的可见视频走，
// 每 0.5 秒 + 滚动/尺寸变化/页面结构变化时重算位置——YouTube 切视频不刷新页面也能跟上。

const YT_PAGE_RE = /^(?:https?:\/\/)?(?:www\.|m\.)?(?:youtube\.com\/(?:watch|shorts|live)|youtu\.be\/)/i;
const BTN_ID = "haprdl-float-download-btn";

let btn = null;
let currentVideo = null;
let placing = false;

function isYouTubePage() {
  return YT_PAGE_RE.test(location.href);
}

// 页面上最大的可见视频（太小的预览、广告视频不要按钮）
function mainVideo() {
  const videos = document.querySelectorAll("video");
  let best = null;
  let bestArea = 0;
  for (const v of videos) {
    const r = v.getBoundingClientRect();
    if (r.width < 320 || r.height < 180) continue;
    if (r.bottom < 0 || r.top > window.innerHeight || r.right < 0 || r.left > window.innerWidth) continue;
    const area = r.width * r.height;
    if (area > bestArea) {
      best = v;
      bestArea = area;
    }
  }
  return best;
}

// 这个视频点按钮要发什么：YouTube 发页面地址（kind yt），其它站发视频直链，
// 直链拿不到（blob 之类）就返回 null，表示不显示按钮
function targetFor(v) {
  if (isYouTubePage()) return { url: location.href, kind: "yt" };
  const src = v.currentSrc || v.src || "";
  if (/^https?:\/\//i.test(src)) return { url: src, kind: null };
  return null;
}

function ensureBtn() {
  if (btn) return btn;
  btn = document.createElement("button");
  btn.id = BTN_ID;
  btn.type = "button";
  btn.textContent = "HapRDL 下载";
  btn.title = "用 HapRDL 下载这个视频";
  btn.style.cssText = [
    "position: fixed",
    "z-index: 2147483647",
    "display: none",
    "padding: 4px 10px",
    "font: 12px/1.5 system-ui, sans-serif",
    "color: #fff",
    "background: rgba(20, 20, 20, 0.85)",
    "border: 1px solid rgba(255, 255, 255, 0.4)",
    "border-radius: 6px",
    "box-shadow: 0 2px 8px rgba(0, 0, 0, 0.4)",
    "cursor: pointer",
  ].join(";");
  btn.addEventListener("mouseenter", () => {
    btn.style.background = "#2563eb";
  });
  btn.addEventListener("mouseleave", () => {
    btn.style.background = "rgba(20, 20, 20, 0.85)";
  });
  btn.addEventListener("click", async () => {
    const v = currentVideo;
    if (!v) return;
    const t = targetFor(v);
    if (!t) return;
    const old = btn.textContent;
    btn.disabled = true;
    btn.textContent = "发送中…";
    try {
      const r = await chrome.runtime.sendMessage({
        action: "send",
        url: t.url,
        title: document.title || null,
        kind: t.kind,
      });
      btn.textContent = r && r.ok ? "已发送 #" + r.id : "发送失败";
    } catch (e) {
      btn.textContent = "HapRDL 没连上";
    }
    setTimeout(() => {
      btn.disabled = false;
      btn.textContent = old;
      place();
    }, 2500);
  });
  document.body.appendChild(btn);
  return btn;
}

function place() {
  if (placing) return;
  placing = true;
  requestAnimationFrame(() => {
    placing = false;
    const b = ensureBtn();
    const v = mainVideo();
    currentVideo = v;
    if (!v || !targetFor(v)) {
      b.style.display = "none";
      return;
    }
    const r = v.getBoundingClientRect();
    // 贴在视频右上角里面；别顶出屏幕
    const left = Math.min(Math.max(8, r.right - 96), window.innerWidth - 100);
    const top = Math.max(8, r.top + 8);
    b.style.left = left + "px";
    b.style.top = top + "px";
    b.style.display = "block";
  });
}

// 滚动、窗口尺寸变化、页面结构变化（播着播着换视频、弹幕加载）都重算位置；
// 再加一个 0.5 秒定时器兜底——YouTube 切视频不刷新页面，靠它跟上
window.addEventListener("scroll", place, true);
window.addEventListener("resize", place);
if (document.body) {
  new MutationObserver(place).observe(document.body, { childList: true, subtree: true });
}
setInterval(place, 500);
place();
