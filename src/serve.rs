//! 本地嗅探服务（V3）：`haprdl serve`
//!
//! 只绑 127.0.0.1:8472，本机浏览器扩展才能连，外网连不进来。
//! - POST /sniff {"url": "...", "title": "...", "kind": "yt"}：扩展把抓到的视频链接发过来，
//!   服务端立刻开下（YouTube 页面走 yt-dlp 解析，按 ~/.haprdl/settings.json 里的解锁策略；
//!   直链走 engine，.m3u8/.mpd 走 stream，HF 链接走 HF 模式），存在 ~/Downloads（没有就存在当前目录）。
//!   同一个链接正在下就不重复建任务，直接返回已有的任务 id。
//! - GET /tasks：任务列表（GUI 轮询这个接口，把嗅探任务显示出来）。
//! - GET /：健康检查。
//!
//! 不做的：鉴权（本机回环就够了）、队列持久化（重启就没了，嗅探任务本来就是一次性的）。

use crate::engine;
use crate::hf;
use crate::queue::filename_from_url;
use crate::stream;
use axum::{extract::State, routing::{get, post}, Json, Router};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone, Serialize)]
pub struct ServeTask {
    pub id: u64,
    pub url: String,
    pub title: Option<String>,
    pub output: String,
    pub status: String, // 排队 / 下载中 / 完成 / 失败
    pub downloaded: u64,
    pub total: u64,
    pub error: String,
}

#[derive(Debug, Deserialize)]
pub struct SniffReq {
    pub url: String,
    pub title: Option<String>,
    /// "yt" = 视频页面（YouTube 等），走 yt-dlp 解析；不填按链接类型自动判断
    pub kind: Option<String>,
}

/// YouTube 视频页面（watch / shorts / live / youtu.be 短链）：扩展嗅探到打开的
/// 油管页面就按这个判断，走 yt-dlp 解析而不是当直链下。
pub fn is_yt_page(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    (low.contains("youtube.com/watch")
        || low.contains("youtube.com/shorts")
        || low.contains("youtube.com/live")
        || low.contains("youtu.be/"))
        && (low.starts_with("http://") || low.starts_with("https://"))
}

#[derive(Debug, Serialize)]
struct SniffResp {
    id: u64,
    status: String,
}

#[derive(Clone)]
struct AppState {
    tasks: Arc<Mutex<Vec<ServeTask>>>,
    next_id: Arc<AtomicU64>,
}

fn downloads_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let d = PathBuf::from(home).join("Downloads");
        if d.is_dir() {
            return d;
        }
    }
    PathBuf::from(".")
}

async fn handle_sniff(State(state): State<AppState>, Json(req): Json<SniffReq>) -> Json<SniffResp> {
    let url = req.url.trim().to_string();
    // 同一个链接正在排队/下载就不重复建任务（打开油管页面会触发多次上报）
    {
        let tasks = state.tasks.lock().unwrap();
        if let Some(t) = tasks
            .iter()
            .find(|t| t.url == url && (t.status == "排队" || t.status == "下载中"))
        {
            return Json(SniffResp { id: t.id, status: t.status.clone() });
        }
    }
    let is_yt = req.kind.as_deref() == Some("yt") || is_yt_page(&url);
    let id = state.next_id.fetch_add(1, Ordering::Relaxed);
    let mut name = filename_from_url(&url);
    if stream::is_stream_url(&url) {
        for ext in [".m3u8", ".mpd"] {
            if name.to_ascii_lowercase().ends_with(ext) {
                name.truncate(name.len() - ext.len());
                break;
            }
        }
        name = format!("{}.mp4", name);
    }
    // 没标题且不是流媒体：问服务器要 Content-Disposition 里的真名（比如 xxx.exe）
    if req.title.is_none() && !stream::is_stream_url(&url) {
        let auth = if crate::hf::is_hf_url(&url) { crate::hf::token() } else { None };
        if let Some(suggested) = crate::engine::suggested_filename(&url, auth.as_deref(), None).await {
            if suggested != name {
                name = suggested;
            }
        }
    }
    // 标题优先：扩展有时能拿到页面标题，比链接文件名可读
    if let Some(title) = &req.title {
        let clean: String = title
            .chars()
            .map(|c| match c {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                c => c,
            })
            .collect();
        let clean = clean.trim();
        if !clean.is_empty() {
            let ext = if stream::is_stream_url(&url) {
                ".mp4".to_string()
            } else {
                PathBuf::from(&name)
                    .extension()
                    .map(|e| format!(".{}", e.to_string_lossy()))
                    .unwrap_or_default()
            };
            name = format!("{}{}", clean, ext);
        }
    }
    let out = downloads_dir().join(&name);
    {
        let mut tasks = state.tasks.lock().unwrap();
        tasks.push(ServeTask {
            id,
            url: url.clone(),
            title: req.title.clone(),
            output: out.display().to_string(),
            status: "排队".to_string(),
            downloaded: 0,
            total: 0,
            error: String::new(),
        });
    }
    let tasks = state.tasks.clone();
    tokio::spawn(async move {
        set_status(&tasks, id, "下载中", "");
        let start = Instant::now();
        let last = Arc::new(Mutex::new((Instant::now(), 0u64)));
        let tasks_cb = tasks.clone();
        let cb: Arc<dyn Fn(u64, u64) + Send + Sync> = Arc::new(move |cur, total| {
            let mut t = tasks_cb.lock().unwrap();
            if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                task.downloaded = cur;
                task.total = total;
                let mut g = last.lock().unwrap();
                let now = Instant::now();
                if now.duration_since(g.0).as_secs_f64() >= 0.5 {
                    *g = (now, cur);
                }
            }
            let _ = start;
        });
        let is_stream = stream::is_stream_url(&url);
        let is_hf = hf::is_hf_url(&url);
        let threads = if is_hf { 16 } else { 8 };
        let auth = if is_hf { hf::token() } else { None };
        // 视频页面（YouTube 等）：走 yt-dlp 解析，解锁策略读 ~/.haprdl/settings.json
        // （GUI 里设一次，serve 和命令行都跟着用）；文件名按视频标题定，下完回写任务行
        let res = if is_yt {
            let attempts = crate::yt::cookie_attempts(&crate::yt::load_settings());
            crate::yt::download_yt(&url, &Some(downloads_dir()), 8, &None, 1080, attempts, Some(cb.clone()), None).await
        } else if is_stream {
            stream::download_stream(&url, &out, threads, None, None, cb, None, None)
                .await
                .map(|_| out.clone())
        } else {
            engine::download(&url, &out, threads, cb, None, auth.as_deref(), None, None).await
        };
        match res {
            Ok(p) => {
                // 下完补了后缀：任务列表里显示的保存路径跟着改
                {
                    let mut t = tasks.lock().unwrap();
                    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                        task.output = p.display().to_string();
                    }
                }
                set_status(&tasks, id, "完成", "");
            }
            Err(e) => set_status(&tasks, id, "失败", &format!("{}", e)),
        }
    });
    Json(SniffResp { id, status: "排队".to_string() })
}

fn set_status(tasks: &Arc<Mutex<Vec<ServeTask>>>, id: u64, status: &str, error: &str) {
    let mut t = tasks.lock().unwrap();
    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
        task.status = status.to_string();
        if !error.is_empty() {
            task.error = error.to_string();
        }
    }
}

async fn handle_tasks(State(state): State<AppState>) -> Json<Vec<ServeTask>> {
    Json(state.tasks.lock().unwrap().clone())
}

async fn handle_root() -> Json<serde_json::Value> {
    Json(serde_json::json!({"ok": true, "service": "haprdl-sniff"}))
}

pub async fn run_serve(port: u16) -> anyhow::Result<()> {
    let state = AppState {
        tasks: Arc::new(Mutex::new(Vec::new())),
        next_id: Arc::new(AtomicU64::new(1)),
    };
    let app = Router::new()
        .route("/", get(handle_root))
        .route("/sniff", post(handle_sniff))
        .route("/tasks", get(handle_tasks))
        .with_state(state);
    let addr = format!("127.0.0.1:{}", port);
    println!("嗅探服务：http://{}（只绑本机，浏览器扩展用）", addr);
    println!("文件存到：{}", downloads_dir().display());
    println!("按 Ctrl+C 停止。");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
