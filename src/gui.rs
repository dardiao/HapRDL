//! 图形界面（V3）：egui 下载管理器
//!
//! `haprdl gui` 打开一个窗口：填链接 → 开始下载 → 看进度/速度。
//! 下载跑在后台线程（每个任务一个 tokio runtime），进度通过共享状态
//! 回写到界面。直链、.m3u8/.mpd 流媒体、HF 链接都支持，和命令行走同一套引擎。
//! 勾上“视频页面”就是 `haprdl yt`：用 yt-dlp 解析 YouTube 之类的视频页面再下，
//! 上限默认 1080p（和命令行一样）；m3u8 / 直链两档有进度条，yt-dlp 原生合并那档没有。
//! 另外每 2 秒轮询一次本地嗅探服务（`haprdl serve`，127.0.0.1:8472），
//! 浏览器扩展抓到的视频会出现在同一个列表里。

use crate::engine;
use crate::hf;
use crate::limiter::make_limiter;
use crate::progress::{fmt_speed, human_size};
use crate::queue::filename_from_url;
use crate::stream;
use crate::update::{self, UpdateStatus};
use crate::yt;
use eframe::egui;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct GuiTask {
    pub id: usize,
    pub url: String,
    pub out: String,
    pub status: String, // 排队 / 下载中 / 完成 / 失败 / 已暂停 / 已取消
    pub downloaded: u64,
    pub total: u64,
    pub speed: String, // 显示用（"5.60 MB/s"）
    pub speed_bps: f64, // 原始速度，算剩余时间用
    pub avg_bps: f64,   // 平均速度，下完显示用
    pub started_at: Option<Instant>, // 这次开始下的时间（算平均速度）
    pub finished_at: Option<u64>, // 下完的本地时间戳（秒），显示“完成 14:32”
    pub error: String,
    pub sniffed: bool, // 嗅探来的（serve 在下，GUI 只显示，不能暂停/取消）
    pub yt_page: bool, // 视频页面（走 yt-dlp 解析），重试时要原样传回去
    pub threads: usize,
    pub limit: String,
    pub paused: bool,    // 用户点了暂停（ worker 看到就停，状态变“已暂停”）
    pub cancelled: bool, // 用户点了取消（ worker 看到就停，状态变“已取消”，部分文件删掉）
    pub cancel: Arc<std::sync::atomic::AtomicBool>, // 传给引擎/流媒体/yt-dlp 的取消标志
}

#[derive(Debug, Deserialize, Clone)]
struct ServeTaskJson {
    id: u64,
    url: String,
    #[allow(dead_code)]
    title: Option<String>,
    output: String,
    status: String,
    downloaded: u64,
    total: u64,
    #[allow(dead_code)]
    error: String,
}

/// 扩展安装可选的浏览器
const EXT_BROWSERS: [&str; 4] = ["Chrome", "Edge", "Chromium", "Firefox"];
/// 解锁方式下拉框（韬侠的 Cookie 策略）：自动 = 先直连，被拦截时依次试浏览器；
/// 指定浏览器 = 只试那一个，失败回落直连；不用 = 跳过 Cookie；cookies.txt = 用导出的文件
const STRATEGIES: [(&str, &str); 4] = [
    ("自动（推荐）", "auto"),
    ("指定浏览器", "browser"),
    ("不用 Cookie", "none"),
    ("cookies.txt 文件…", "file"),
];
/// 指定浏览器时可选的浏览器（Safari 在 macOS 上最稳，放最前）
const AUTH_BROWSERS: [&str; 5] = ["Safari", "Chrome", "Edge", "Chromium", "Firefox"];

pub struct DownloaderApp {
    url_input: String,
    out_input: String,
    threads: usize,
    limit_input: String,
    yt_page: bool, // 勾上 = 视频页面，走 yt-dlp 解析（haprdl yt），不勾 = 直链/流媒体
    auth: yt::AppSettings, // 持久化设置（~/.haprdl/settings.json），改了就存
    settings_dirty: bool,
    last_strategy: String, // 上一帧的解锁方式，用来发现“刚切到 cookies.txt”并弹文件框
    serve_autostart: bool, // 打开就启动嗅探（存在设置里）
    ext_browser: usize,    // 装扩展时选的浏览器：下标对应 EXT_BROWSERS
    tasks: Arc<Mutex<Vec<GuiTask>>>,
    log: Arc<Mutex<Vec<String>>>,
    next_id: usize,
    serve_ok: Arc<Mutex<bool>>,
    serve_local: Arc<Mutex<bool>>, // 本窗口已经点了“启动嗅探服务”
    update_state: update::UpdateCheckState, // 在线更新：启动自动查 + 手动查 + 下载编译替换
    show_version_info: bool, // 点了“版本信息”就弹版本窗口（照 hapcli 设置里的版本信息页）
}

impl DownloaderApp {
    /// 设置改了就存回 ~/.haprdl/settings.json（界面偏好也一起写回去）
    fn save_settings_if_dirty(&mut self) {
        if !self.settings_dirty {
            return;
        }
        self.auth.yt_page = self.yt_page;
        self.auth.threads = self.threads;
        self.auth.out_dir = self.out_input.trim().to_string();
        self.auth.serve_autostart = self.serve_autostart;
        yt::save_settings(&self.auth);
        self.settings_dirty = false;
    }
}

impl DownloaderApp {
    pub fn new(ctx: egui::Context) -> Self {
        let tasks: Arc<Mutex<Vec<GuiTask>>> = Arc::new(Mutex::new(Vec::new()));
        let serve_ok = Arc::new(Mutex::new(false));
        // 后台轮询嗅探服务：把扩展抓到的任务合并进列表
        let tasks_poll = tasks.clone();
        let ok_poll = serve_ok.clone();
        // 轮询线程改了状态要主动叫界面重画，不然 egui 只在有鼠标/键盘事件时才刷新，
        // 点了“启动嗅探服务”后任务行会一直停在“启动中…”
        let ctx_poll = ctx.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let rt = match rt {
                Ok(r) => r,
                Err(_) => return,
            };
            let client = reqwest::Client::new();
            // 嗅探任务的速度是两次轮询的已下字节数之差算出来的（serve 只给总量）
            let mut last: std::collections::HashMap<usize, (Instant, u64)> = std::collections::HashMap::new();
            loop {
                let res: Result<Vec<ServeTaskJson>, _> = rt.block_on(async {
                    let resp = client
                        .get("http://127.0.0.1:8472/tasks")
                        .timeout(Duration::from_secs(2))
                        .send()
                        .await?;
                    resp.json::<Vec<ServeTaskJson>>().await
                });
                let was_ok = *ok_poll.lock().unwrap();
                match res {
                    Ok(list) => {
                        *ok_poll.lock().unwrap() = true;
                        if !was_ok {
                            ctx_poll.request_repaint();
                        }
                        let mut tasks = tasks_poll.lock().unwrap();
                        for s in list {
                            if let Some(t) = tasks.iter_mut().find(|t| t.sniffed && t.id == s.id as usize) {
                                let was_done = t.status == "完成";
                                // 速度：两次轮询之间多下了多少字节
                                if s.status == "下载中" {
                                    let now = Instant::now();
                                    if let Some((t0, b0)) = last.get(&t.id) {
                                        let dt = now.duration_since(*t0).as_secs_f64();
                                        let db = s.downloaded.saturating_sub(*b0) as f64;
                                        if dt > 0.0 {
                                            t.speed_bps = db / dt;
                                            t.speed = fmt_speed(t.speed_bps);
                                        }
                                    }
                                    last.insert(t.id, (now, s.downloaded));
                                } else {
                                    t.speed_bps = 0.0;
                                    t.speed = String::new();
                                }
                                if !was_done && s.status == "完成" {
                                    t.finished_at = Some(now_unix());
                                }
                                t.status = s.status.clone();
                                t.downloaded = s.downloaded;
                                t.total = s.total;
                            } else {
                                tasks.push(GuiTask {
                                    id: s.id as usize,
                                    url: s.url,
                                    out: s.output,
                                    status: s.status.clone(),
                                    downloaded: s.downloaded,
                                    total: s.total,
                                    speed: String::new(),
                                    speed_bps: 0.0,
                                    avg_bps: 0.0,
                                    started_at: None,
                                    finished_at: if s.status == "完成" { Some(now_unix()) } else { None },
                                    error: String::new(),
                                    sniffed: true,
                                    yt_page: false,
                                    threads: 8,
                                    limit: String::new(),
                                    paused: false,
                                    cancelled: false,
                                    cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                                });
                            }
                        }
                    }
                    Err(_) => {
                        *ok_poll.lock().unwrap() = false;
                        if was_ok {
                            ctx_poll.request_repaint();
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        });
        let mut auth = yt::load_settings();
        // 从 .app 包里启动时，工作目录是 /（写不进去），保存到又没填过的话默认放 ~/Downloads，
        // 不然第一次下载会因为写 / 失败；命令行/源码启动保持原来的行为（空 = 当前目录）
        if auth.out_dir.trim().is_empty()
            && std::env::current_exe()
                .map(|e| update::app_bundle_root(&e).is_some())
                .unwrap_or(false)
        {
            if let Ok(home) = std::env::var("HOME") {
                auth.out_dir = format!("{home}/Downloads");
            }
        }
        let mut app = Self {
            url_input: String::new(),
            out_input: auth.out_dir.clone(),
            threads: auth.threads,
            limit_input: String::new(),
            yt_page: auth.yt_page,
            last_strategy: auth.strategy.clone(),
            serve_autostart: auth.serve_autostart,
            auth,
            settings_dirty: false,
            ext_browser: 0,
            tasks,
            log: Arc::new(Mutex::new(vec!["就绪：填链接，点开始下载。".to_string()])),
            next_id: 1,
            serve_ok,
            serve_local: Arc::new(Mutex::new(false)),
            update_state: update::UpdateCheckState::default(),
            show_version_info: false,
        };
        // 上次关的时候开着“打开就启动嗅探”，这次打开就直接跑起来，不用再点
        if app.serve_autostart {
            app.start_serve();
        }
        app
    }

    /// 点一下就在本窗口里把嗅探服务跑起来（127.0.0.1:8472），关窗口即停；
    /// 端口已被占用（已经跑了一个 haprdl serve）就直接用现成的。
    fn start_serve(&mut self) {
        {
            let mut started = self.serve_local.lock().unwrap();
            if *started {
                return;
            }
            *started = true;
        }
        self.log("正在启动嗅探服务（127.0.0.1:8472）…".to_string());
        let local = self.serve_local.clone();
        let log = self.log.clone();
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(r) => r,
                Err(e) => {
                    log.lock().unwrap().push(format!("嗅探服务启动失败：{}", e));
                    *local.lock().unwrap() = false;
                    return;
                }
            };
            rt.block_on(async {
                match crate::serve::run_serve(8472).await {
                    Ok(()) => {}
                    Err(e) => {
                        let msg = e.to_string();
                        let mut log = log.lock().unwrap();
                        if msg.contains("Address already in use") {
                            log.push("8472 端口已被占用：可能已经跑了一个 haprdl serve，直接用现成的就行。".to_string());
                        } else {
                            log.push(format!("嗅探服务启动失败：{}", e));
                        }
                        *local.lock().unwrap() = false;
                    }
                }
            });
        });
    }

    /// 浏览器不允许程序静默装扩展（防恶意软件），所以这里能做的是：
    /// 打开 extension 文件夹 + 打开浏览器的扩展页，并把要点的三步写进日志，装好一次就行。
    fn install_extension(&mut self) {
        let browser = EXT_BROWSERS[self.ext_browser];
        // extension 文件夹：可执行文件在 <项目>/target/release/haprdl，扩展在 <项目>/extension
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()));
        let mut ext_dir = exe_dir
            .as_ref()
            .and_then(|d| d.parent().and_then(|t| t.parent()).map(|root| root.join("extension")));
        if ext_dir.as_ref().map(|d| !d.join("manifest.json").exists()).unwrap_or(true) {
            let cwd = std::env::current_dir().unwrap_or_default().join("extension");
            if cwd.join("manifest.json").exists() {
                ext_dir = Some(cwd);
            }
        }
        let ext_dir = match ext_dir {
            Some(d) if d.join("manifest.json").exists() => d,
            _ => {
                self.log("找不到 extension 文件夹：在解压出来的 HapRDL 文件夹里才有，先确认解压位置。".to_string());
                return;
            }
        };
        // 1. 打开文件夹（访达），等下安装时要选它
        open_path(&ext_dir);
        // 2. 打开浏览器的扩展页
        let (app, page) = match browser {
            "Edge" => ("Microsoft Edge", "edge://extensions"),
            "Chromium" => ("Chromium", "chrome://extensions"),
            "Firefox" => ("Firefox", "about:debugging#/runtime/this-firefox"),
            _ => ("Google Chrome", "chrome://extensions"),
        };
        let opened = open_app_url(app, page);
        if !opened {
            self.log(format!("没找到 {}（没装？），先装浏览器再点安装扩展。", browser));
            return;
        }
        self.log(format!("已打开 {} 的扩展页和 extension 文件夹。", browser));
        if browser == "Firefox" {
            self.log("Firefox：点“临时载入附加组件”，选文件夹里的 manifest.json；注意 Firefox 重启后临时扩展会消失，要重装一次。".to_string());
        } else {
            self.log("三步：1. 扩展页右上角打开“开发者模式”；2. 点“加载已解压的扩展程序”，选刚才打开的 extension 文件夹；3. 扩展装好后，打开视频页面播一下，抓到的视频会出现在任务列表里。".to_string());
        }
    }

    fn log(&self, line: String) {
        let mut log = self.log.lock().unwrap();
        log.push(line);
        if log.len() > 100 {
            log.remove(0);
        }
    }

    /// 在线更新的弹窗 / 进度：有新版本、下载中、编译中、失败时才显示；
    /// Idle / 已是最新时不占地方（“已是最新”只在刚手动查完时显示一行）。
    /// 版本信息弹窗：照 hapcli 设置 → 版本信息页（应用程序、版本、更新通道、更新状态、数据目录）。
    fn show_version_info_window(&mut self, ctx: &egui::Context) {
        if !self.show_version_info {
            return;
        }
        let status_text = match &self.update_state.status {
            UpdateStatus::Idle => "未检查".to_string(),
            UpdateStatus::Checking => "正在检查…".to_string(),
            UpdateStatus::UpToDate => "已是最新版本".to_string(),
            UpdateStatus::UpdateAvailable { version, .. } => format!("发现新版本 {}", version),
            UpdateStatus::Downloading { version, .. } => format!("正在下载新版本 {}…", version),
            UpdateStatus::Building { version, .. } => format!("正在编译新版本 {}…", version),
            UpdateStatus::DownloadFailed { version, message } => {
                format!("更新到 {} 失败：{}", version, message)
            }
            UpdateStatus::ReadyToInstall => "新版本已就位，正在重启…".to_string(),
            UpdateStatus::Error(message) => format!("检查更新失败：{}", message),
        };
        let data_dir = yt::settings_path()
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut open = self.show_version_info;
        // 关闭按钮在弹窗里也要改 open，但 open 已被 .open() 可变借用，
        // 所以用 Cell 传个关闭信号，画完再统一改
        let close = std::cell::Cell::new(false);
        egui::Window::new("版本信息")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                egui::Grid::new("version_info_grid")
                    .num_columns(2)
                    .spacing([10.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("应用程序");
                        ui.label("HapRDL");
                        ui.end_row();
                        ui.label("版本");
                        ui.label(update::current_version());
                        ui.end_row();
                        ui.label("更新通道");
                        ui.weak("稳定版（main 分支）");
                        ui.end_row();
                        ui.label("更新状态");
                        ui.label(&status_text);
                        ui.end_row();
                        ui.label("数据目录");
                        ui.horizontal(|ui| {
                            ui.weak(&data_dir);
                            if ui.button("打开").clicked() {
                                open_path(std::path::Path::new(&data_dir));
                            }
                        });
                        ui.end_row();
                        ui.label("GitHub");
                        ui.hyperlink_to(
                            "github.com/dardiao/HapRDL",
                            "https://github.com/dardiao/HapRDL",
                        );
                        ui.end_row();
                    });
                ui.add_space(8.0);
                if ui.button("关闭").clicked() {
                    close.set(true);
                }
            });
        if close.get() {
            open = false;
        }
        self.show_version_info = open;
    }

    fn show_update_panel(&mut self, ui: &mut egui::Ui) {
        // 先把要显示的东西克隆出来，免得画的时候借用冲突
        let status = self.update_state.status.clone();
        match status {
            UpdateStatus::Idle => {}
            UpdateStatus::Checking => {
                ui.label("正在检查更新…");
            }
            UpdateStatus::UpToDate => {
                ui.label("已是最新版本。");
            }
            UpdateStatus::UpdateAvailable { version, notes } => {
                if self.update_state.dismissed {
                    return;
                }
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(format!(
                            "发现新版本 {}（当前 {}）",
                            version,
                            update::current_version()
                        )).strong());
                        if ui.button("立即更新").clicked() {
                            self.log(format!("开始更新到 {}…", version));
                            self.update_state.start_download(&version);
                        }
                        if ui.button("稍后再说").clicked() {
                            self.update_state.dismissed = true;
                            self.update_state.status = UpdateStatus::Idle;
                        }
                    });
                    if !notes.is_empty() {
                        if self.update_state.show_notes {
                            ui.label(&notes);
                            if ui.button("收起更新内容").clicked() {
                                self.update_state.show_notes = false;
                            }
                        } else if ui.button("看更新了什么").clicked() {
                            self.update_state.show_notes = true;
                        }
                    }
                });
            }
            UpdateStatus::Downloading { version, transferred, total, speed_bps } => {
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(format!("正在下载新版本 {}…", version));
                        if ui.button("取消").clicked() {
                            self.update_state.cancel_download_now();
                            self.log("已取消更新下载。".to_string());
                        }
                    });
                    if total > 0 {
                        ui.add(egui::ProgressBar::new(transferred as f32 / total as f32).show_percentage());
                        ui.label(format!(
                            "{}/{}  {}",
                            human_size(transferred),
                            human_size(total),
                            fmt_speed(speed_bps)
                        ));
                    } else {
                        ui.label(format!("已下载 {}", human_size(transferred)));
                    }
                });
            }
            UpdateStatus::Building { version, line } => {
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(format!("正在编译新版本 {}（全新编译，一般 2–4 分钟）…", version));
                        if ui.button("取消").clicked() {
                            self.update_state.cancel_download_now();
                            self.log("已取消更新编译。".to_string());
                        }
                    });
                    ui.label(&line);
                });
            }
            UpdateStatus::DownloadFailed { version, message } => {
                ui.group(|ui| {
                    ui.label(egui::RichText::new(format!("更新到 {} 失败：{}", version, message)).strong());
                    ui.horizontal(|ui| {
                        if ui.button("重试").clicked() {
                            self.update_state.retry_download();
                        }
                        if ui.button("关闭").clicked() {
                            self.update_state.status = UpdateStatus::Idle;
                        }
                    });
                });
            }
            UpdateStatus::ReadyToInstall => {
                ui.group(|ui| {
                    ui.label("新版本已就位，正在重启到新版本…");
                });
            }
            UpdateStatus::Error(message) => {
                ui.group(|ui| {
                    ui.label(format!("检查更新失败：{}", message));
                    if ui.button("关闭").clicked() {
                        self.update_state.status = UpdateStatus::Idle;
                    }
                });
            }
        }
    }

    fn start_download(&mut self) {
        let url = self.url_input.trim().to_string();
        if url.is_empty() {
            self.log("先填下载链接。".to_string());
            return;
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            self.log("链接要以 http:// 或 https:// 开头。".to_string());
            return;
        }
        // 保存到三种写法：空 = 链接文件名存当前目录；已存在的文件夹（或以 / 结尾）
        // = 文件名拼进这个文件夹；别的 = 当成完整文件路径
        let out_trimmed = self.out_input.trim().to_string();
        let out_is_dir = !out_trimmed.is_empty()
            && (PathBuf::from(&out_trimmed).is_dir()
                || out_trimmed.ends_with('/') || out_trimmed.ends_with('\\'));
        let name_derived = out_trimmed.is_empty() || out_is_dir;
        // 视频页面：文件名由 yt-dlp 按视频标题定，不按链接拼。
        // 没填保存到 → 标题.mp4 存当前目录；填了文件夹 → 标题.mp4 存进去；
        // 填了完整文件路径 → 就用那个名字。
        let yt_page = self.yt_page;
        // 解锁按设置里的策略来（默认自动：先直连，被拦截时依次试浏览器），
        // 真正下的时候才按当前设置算；只在视频页面模式下用。
        // 注意：浏览器里登录了不等于 yt-dlp 能用——必须显式传 Cookie 才行。
        if yt_page
            && self.auth.strategy == "browser"
            && ["chrome", "edge", "chromium"].contains(&self.auth.browser.as_str())
        {
            self.log("提示：Chrome/Edge/Chromium 的 Cookie 要过系统钥匙串，可能会弹一次授权框，点“允许”。".to_string());
        }
        let yt_out: Option<PathBuf> = if yt_page && !out_trimmed.is_empty() {
            Some(PathBuf::from(&out_trimmed))
        } else {
            None
        };
        let out = if name_derived {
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
            if out_is_dir {
                PathBuf::from(&out_trimmed).join(name).to_string_lossy().to_string()
            } else {
                name
            }
        } else {
            out_trimmed
        };
        let id = self.next_id;
        self.next_id += 1;
        {
            let mut tasks = self.tasks.lock().unwrap();
            tasks.push(GuiTask {
                id,
                url: url.clone(),
                out: out.clone(),
                status: "排队".to_string(),
                downloaded: 0,
                total: 0,
                speed: String::new(),
                speed_bps: 0.0,
                avg_bps: 0.0,
                started_at: None,
                finished_at: None,
                error: String::new(),
                sniffed: false,
                yt_page,
                threads: self.threads,
                limit: self.limit_input.trim().to_string(),
                paused: false,
                cancelled: false,
                cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            });
        }
        self.log(format!("开始：{} -> {}", url, out));
        self.spawn_download(id, true, name_derived, yt_out);
    }

    /// 真正跑一个任务的后台线程（新建和重试 / 继续都走这里）。
    /// first = 第一次下：问服务器要 Content-Disposition 真名；
    /// 重试 / 继续：直接用任务里已有的保存路径（直链靠 .part/.json 断点续传，
    /// yt-dlp 靠它自己的 .part；流媒体没有断点续传，继续 = 从头重下）。
    fn spawn_download(&self, id: usize, first: bool, name_derived: bool, yt_out: Option<PathBuf>) {
        let tasks = self.tasks.clone();
        let log = self.log.clone();
        let (url, out, yt_page, threads, limit_str, cancel) = {
            let t = tasks.lock().unwrap();
            match t.iter().find(|t| t.id == id) {
                Some(task) => (
                    task.url.clone(),
                    task.out.clone(),
                    task.yt_page,
                    task.threads,
                    task.limit.clone(),
                    task.cancel.clone(),
                ),
                None => return,
            }
        };
        let attempts = if yt_page {
            yt::cookie_attempts(&self.auth)
        } else {
            vec![None]
        };
        std::thread::spawn(move || {
            // 刚被点了暂停（比如“全部暂停”抢在线程启动前）：不下，保持“已暂停”
            {
                let t = tasks.lock().unwrap();
                if let Some(task) = t.iter().find(|t| t.id == id) {
                    if task.paused {
                        return;
                    }
                }
            }
            // 开跑：状态、速度、计时都归零，取消标志也归零（上次暂停时置过位）
            {
                let mut t = tasks.lock().unwrap();
                if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                    task.status = "下载中".to_string();
                    task.error = String::new();
                    task.speed = String::new();
                    task.speed_bps = 0.0;
                    task.started_at = Some(Instant::now());
                    task.finished_at = None;
                    task.paused = false;
                    task.cancelled = false;
                    task.cancel.store(false, std::sync::atomic::Ordering::Relaxed);
                }
            }
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    set_status(&tasks, id, "失败", &format!("建运行环境失败：{}", e));
                    return;
                }
            };
            rt.block_on(async {
                let mut out_path = PathBuf::from(&out);
                // 限速
                let lim_opt: Option<String> = if limit_str.is_empty() { None } else { Some(limit_str) };
                let (lim, refill) = match make_limiter(&lim_opt) {
                    Ok(v) => v,
                    Err(e) => {
                        set_status(&tasks, id, "失败", &format!("限速写错了：{}", e));
                        return;
                    }
                };
                let is_stream = stream::is_stream_url(&url);
                let is_hf = hf::is_hf_url(&url);
                let threads = if is_hf && threads == 8 { 16 } else { threads };
                let auth = if is_hf { hf::token() } else { None };
                // 文件名是程序自己拼的（没填保存到，或填的是文件夹）：
                // 问服务器要 Content-Disposition 里的真名，比如链接 /1109824?… 实际是 xxx.exe
                // 视频页面不问这个，文件名由 yt-dlp 按视频标题定；重试也不问，路径已经定了
                if first && !yt_page && !is_stream && name_derived {
                    if let Some(suggested) = engine::suggested_filename(&url, auth.as_deref()).await {
                        let cur = out_path
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        if suggested != cur {
                            out_path.set_file_name(&suggested);
                            set_out(&tasks, id, &out_path.to_string_lossy());
                            let mut log = log.lock().unwrap();
                            log.push(format!("文件名改用服务器给的：{}", suggested));
                        }
                    }
                }
                if !first && is_stream {
                    log.lock().unwrap().push(
                        "流媒体没有断点续传，这次从头开始下。".to_string(),
                    );
                }
                let start = Instant::now();
                let last = Arc::new(Mutex::new((Instant::now(), 0u64)));
                let tasks_cb = tasks.clone();
                let cb: Arc<dyn Fn(u64, u64) + Send + Sync> = Arc::new(move |cur, total| {
                    let mut t = tasks_cb.lock().unwrap();
                    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                        task.downloaded = cur;
                        // 分段下载的 worker 回调传 total=0（只有开头的探测给真总量）：
                        // 0 不能覆盖掉已知的总量，不然进度条和剩余时间全程出不来
                        if total > 0 {
                            task.total = total;
                        }
                        let mut g = last.lock().unwrap();
                        let now = Instant::now();
                        let dt = now.duration_since(g.0).as_secs_f64();
                        let db = cur.saturating_sub(g.1) as f64;
                        if dt >= 0.5 {
                            let speed = if dt > 0.0 { db / dt } else { 0.0 };
                            task.speed = fmt_speed(speed);
                            task.speed_bps = speed;
                            *g = (now, cur);
                        }
                    }
                    let _ = start;
                });
                let res = if yt_page {
                    // 视频页面：yt-dlp 解析，默认上限 1080p（和命令行 haprdl yt 一样）；
                    // 进度回写到任务行（m3u8 / 直链两档有，yt-dlp 原生合并那档没有）
                    yt::download_yt(&url, &yt_out, threads, &lim_opt, 1080, attempts, Some(cb.clone()), Some(cancel.clone())).await
                } else if is_stream {
                    stream::download_stream(&url, &out_path, threads, None, lim.clone(), cb, Some(cancel.clone()))
                        .await
                        .map(|_| out_path.clone())
                } else {
                    engine::download(&url, &out_path, threads, cb, lim.clone(), auth.as_deref(), Some(cancel.clone())).await
                };
                if let Some(h) = refill {
                    h.abort();
                }
                match res {
                    Ok(p) => {
                        // 下完补了后缀（比如 1109824 → 1109824.exe）：列表里显示的名字跟着改
                        if p != out_path {
                            set_out(&tasks, id, &p.to_string_lossy());
                            let mut log = log.lock().unwrap();
                            log.push(format!(
                                "按文件类型补了后缀：{}",
                                p.file_name().unwrap_or_default().to_string_lossy()
                            ));
                        }
                        // 平均速度 = 总量 / 用时（yt-dlp 原生那档没进度，总量是 0，就不显示平均）
                        let avg = {
                            let t = tasks.lock().unwrap();
                            match t.iter().find(|t| t.id == id) {
                                Some(task) => {
                                    let el = task.started_at.map(|s| s.elapsed().as_secs_f64()).unwrap_or(0.0);
                                    if el > 0.0 && task.total > 0 {
                                        task.total as f64 / el
                                    } else {
                                        0.0
                                    }
                                }
                                None => 0.0,
                            }
                        };
                        set_done(&tasks, id, avg);
                        // 日志里写绝对路径，省得再找文件在哪
                        let abs = std::path::absolute(&p).unwrap_or(p);
                        let mut log = log.lock().unwrap();
                        log.push(format!("完成：{}", abs.display()));
                    }
                    Err(e) => {
                        // 停下来的原因看任务上的标志：暂停 / 取消 / 真失败
                        let mut t = tasks.lock().unwrap();
                        if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                            if task.cancelled {
                                task.status = "已取消".to_string();
                                task.error = String::new();
                                // 部分文件删掉（直链的 .part/.json、yt-dlp 的 .part）
                                let _ = std::fs::remove_file(engine::TaskState::part_path(&out_path));
                                let _ = std::fs::remove_file(engine::TaskState::state_path(&out_path));
                                let _ = std::fs::remove_file(format!("{}.part", out_path.display()));
                            } else if task.paused {
                                task.status = "已暂停".to_string();
                                task.error = String::new();
                            } else {
                                task.status = "失败".to_string();
                                task.error = format!("{}", e);
                            }
                            task.speed_bps = 0.0;
                            task.speed = String::new();
                        }
                    }
                }
            });
        });
    }

    /// 失败 / 已取消的任务重试：状态回“排队”，保存路径不变，断点续传接着下
    fn retry_task(&self, id: usize) {
        let (yt_page, out) = {
            let t = self.tasks.lock().unwrap();
            match t.iter().find(|t| t.id == id) {
                Some(task) => (task.yt_page, task.out.clone()),
                None => return,
            }
        };
        {
            let mut t = self.tasks.lock().unwrap();
            if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                task.status = "排队".to_string();
                task.error = String::new();
                task.paused = false;
                task.cancelled = false;
            }
        }
        let yt_out = if yt_page { Some(PathBuf::from(&out)) } else { None };
        self.spawn_download(id, false, false, yt_out);
    }

    /// 已暂停的任务继续：和重试一样，断点续传接着下
    fn resume_task(&self, id: usize) {
        self.retry_task(id);
    }

    /// 正在下载的任务暂停：置标志，引擎 / 流媒体 / yt-dlp 在下一个检查点停下
    fn pause_task(&self, id: usize) {
        let mut t = self.tasks.lock().unwrap();
        if let Some(task) = t.iter_mut().find(|t| t.id == id) {
            if task.status == "下载中" {
                task.paused = true;
                task.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            if task.status == "排队" {
                // 线程还没起来：直接标已暂停，线程起来看到标志就不会下
                task.paused = true;
                task.status = "已暂停".to_string();
                task.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// 取消：正在下的停掉并删部分文件；已暂停的没有线程在跑，直接标已取消并删部分文件
    fn cancel_task(&self, id: usize) {
        let (out, was_downloading) = {
            let mut t = self.tasks.lock().unwrap();
            match t.iter_mut().find(|t| t.id == id) {
                Some(task) if task.status == "下载中" => {
                    task.cancelled = true;
                    task.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    (task.out.clone(), true)
                }
                Some(task) if task.status == "已暂停" => {
                    task.status = "已取消".to_string();
                    task.error = String::new();
                    (task.out.clone(), false)
                }
                _ => return,
            }
        };
        if !was_downloading {
            let out_path = PathBuf::from(&out);
            let _ = std::fs::remove_file(engine::TaskState::part_path(&out_path));
            let _ = std::fs::remove_file(engine::TaskState::state_path(&out_path));
            let _ = std::fs::remove_file(format!("{}.part", out_path.display()));
        }
    }

    /// 从列表里删掉一行：正在下的先停（部分文件留着，下次加回来还能断点续传）
    fn delete_task(&self, id: usize) {
        {
            let mut t = self.tasks.lock().unwrap();
            if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                task.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            t.retain(|t| t.id != id);
        }
        self.log(format!("已删除任务 #{}", id));
    }

    fn pause_all(&self) {
        let mut n = 0;
        let mut t = self.tasks.lock().unwrap();
        for task in t.iter_mut() {
            if task.sniffed {
                continue;
            }
            if task.status == "下载中" {
                task.paused = true;
                task.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                n += 1;
            } else if task.status == "排队" {
                task.paused = true;
                task.status = "已暂停".to_string();
                task.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                n += 1;
            }
        }
        drop(t);
        if n > 0 {
            self.log(format!("已暂停 {} 个", n));
        }
    }

    fn resume_all(&self) {
        let ids: Vec<usize> = {
            let t = self.tasks.lock().unwrap();
            t.iter()
                .filter(|t| !t.sniffed && t.status == "已暂停")
                .map(|t| t.id)
                .collect()
        };
        for id in ids {
            self.resume_task(id);
        }
    }

}

/// 当前本地时间戳（秒），记“完成 14:32”用
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 时间戳 → "14:32"（下载完成时间那列用，本地时区）
fn fmt_clock(ts: u64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_else(|| "--".to_string())
}

/// 剩余秒数 → "剩余 45秒" / "剩余 3分20秒" / "剩余 1小时5分"
fn fmt_eta_secs(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "剩余 --".to_string();
    }
    let s = secs as u64;
    if s < 60 {
        format!("剩余 {}秒", s)
    } else if s < 3600 {
        format!("剩余 {}分{}秒", s / 60, s % 60)
    } else {
        format!("剩余 {}小时{}分", s / 3600, (s % 3600) / 60)
    }
}

/// 任务行的剩余时间 / 完成时间那段文字：下着显示剩余，停了显示状态，下完显示完成几点
fn eta_text(t: &GuiTask) -> String {
    match t.status.as_str() {
        "下载中" => {
            if t.total > t.downloaded && t.speed_bps > 0.0 {
                fmt_eta_secs((t.total - t.downloaded) as f64 / t.speed_bps)
            } else {
                "剩余 --".to_string()
            }
        }
        "完成" => match t.finished_at {
            Some(ts) => format!("完成 {}", fmt_clock(ts)),
            None => "已完成".to_string(),
        },
        "已暂停" => "已暂停".to_string(),
        "已取消" => "已取消".to_string(),
        "失败" => "失败".to_string(),
        _ => "--".to_string(),
    }
}

/// 下完：状态变“完成”，记下完成时间和平均速度
fn set_done(tasks: &Arc<Mutex<Vec<GuiTask>>>, id: usize, avg_bps: f64) {
    let mut t = tasks.lock().unwrap();
    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
        task.status = "完成".to_string();
        task.avg_bps = avg_bps;
        task.finished_at = Some(now_unix());
        task.speed_bps = 0.0;
        task.speed = String::new();
    }
}

/// 小图标按钮：在按钮里画一个文件夹（内嵌字体没有 📂 这个符号，画出来最稳）。
/// 点一下在文件管理器里定位到文件；文件不存在就灰掉。
fn folder_icon_button(ui: &mut egui::Ui, enabled: bool, tip: &str) -> egui::Response {
    let resp = ui.add_enabled(enabled, egui::Button::new("").min_size(egui::vec2(24.0, 18.0)));
    let rect = resp.rect.shrink(5.0);
    let color = if enabled {
        ui.visuals().text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    let painter = ui.painter();
    // 文件夹：左上一个小翻边 + 下面一个框
    let tab_w = rect.width() * 0.45;
    let tab = egui::Rect::from_min_size(rect.min, egui::vec2(tab_w, 4.0));
    let body = egui::Rect::from_min_size(
        egui::pos2(rect.min.x, rect.min.y + 3.0),
        egui::vec2(rect.width(), rect.height() - 3.0),
    );
    painter.rect_filled(tab, 1.0, color);
    painter.rect_stroke(body, 1.0, egui::Stroke::new(1.2, color), egui::StrokeKind::Middle);
    resp.on_hover_text(tip)
}

/// 任务的保存路径（可能是相对路径）转绝对路径：相对路径按 GUI 自己的当前目录算
fn absolute_out(out: &str) -> PathBuf {
    let p = PathBuf::from(out);
    if p.is_absolute() {
        p
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(p)
    }
}

/// 在系统文件管理器里定位文件：macOS 访达选中、Windows 资源管理器选中、Linux 打开所在文件夹
fn reveal_in_file_manager(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg("/select,").arg(path).spawn();
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let dir = path.parent().unwrap_or(std::path::Path::new("."));
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

/// 在文件管理器里打开一个文件夹（macOS 访达 / Windows 资源管理器 / Linux xdg-open）
fn open_path(dir: &std::path::Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(dir).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(dir).spawn();
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

/// 用指定浏览器打开一个网址；返回浏览器是否找到了（macOS 用 open -a，其它系统用默认浏览器）
fn open_app_url(app: &str, url: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-a", app, url])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        std::process::Command::new("xdg-open")
            .arg(url)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

fn set_status(tasks: &Arc<Mutex<Vec<GuiTask>>>, id: usize, status: &str, error: &str) {
    let mut t = tasks.lock().unwrap();
    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
        task.status = status.to_string();
        if !error.is_empty() {
            task.error = error.to_string();
        }
    }
}

/// 服务器给了真名后，更新列表里这条任务的保存路径（标题行显示的文件名跟着变）
fn set_out(tasks: &Arc<Mutex<Vec<GuiTask>>>, id: usize, out: &str) {
    let mut t = tasks.lock().unwrap();
    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
        task.out = out.to_string();
    }
}

/// 任务行里点的按钮：画的时候先记下来，画完再统一处理
enum RowAction {
    Locate(usize),
    Pause(usize),
    Resume(usize),
    Retry(usize),
    Cancel(usize),
    Delete(usize),
}

impl eframe::App for DownloaderApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let downloading = {
            let tasks = self.tasks.lock().unwrap();
            tasks.iter().any(|t| t.status == "下载中" || t.status == "排队")
        };
        if downloading {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        // 在线更新：轮询后台检查/下载/编译的结果；启动 4 秒后自动查一次，之后每 6 小时查一次
        self.update_state.poll();
        self.update_state.maybe_periodic_check(self.auth.auto_check_update);
        let update_busy = matches!(
            self.update_state.status,
            UpdateStatus::Downloading { .. } | UpdateStatus::Building { .. } | UpdateStatus::Checking
        );
        if update_busy {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        // 新版本已就位、替换脚本已启动：让用户看清提示 1.5 秒再退出，脚本等本进程退出后替换并重开
        if let Some(at) = self.update_state.ready_at {
            if at.elapsed() > Duration::from_millis(1500) {
                std::process::exit(0);
            }
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        // 版本信息弹窗（照 hapcli 设置里的版本信息页：程序名、版本、更新通道、更新状态、数据目录）
        self.show_version_info_window(ctx);
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading(format!("HapRDL {}", update::current_version()));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("下载链接：");
                ui.add(
                    egui::TextEdit::singleline(&mut self.url_input)
                        .hint_text("直链、m3u8，或 YouTube 等视频页面（视频页面要勾下面的选项）")
                        .desired_width(f32::INFINITY),
                );
            });
            ui.horizontal(|ui| {
                ui.label("保存到：");
                // 输入框不能占满整行，否则后面的“浏览…”按钮会被挤出界面看不见
                let w = (ui.available_width() - 70.0).max(200.0);
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.out_input)
                            .hint_text("不填存当前目录；填文件夹或文件路径，也可点浏览选文件夹")
                            .desired_width(w),
                    )
                    .changed()
                {
                    self.settings_dirty = true;
                }
                // 原生文件夹选择框（macOS 是访达的选框）；取消返回 None，不动原值
                if ui.button("浏览…").clicked() {
                    if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                        self.out_input = dir.to_string_lossy().to_string();
                        self.settings_dirty = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("线程：");
                if ui.add(egui::Slider::new(&mut self.threads, 1..=32)).changed() {
                    self.settings_dirty = true;
                }
                ui.label("限速：");
                ui.add(
                    egui::TextEdit::singleline(&mut self.limit_input)
                        .hint_text("例 2M，不填不限速")
                        .desired_width(80.0),
                );
                // 视频页面（YouTube、Shorts 等）勾这个走 yt-dlp 解析，不勾按直链下
                if ui.checkbox(&mut self.yt_page, "视频页面（yt-dlp 解析）").changed() {
                    self.settings_dirty = true;
                }
                if ui.button("开始下载").clicked() {
                    self.start_download();
                }
                if ui.button("清空已完成").clicked() {
                    let mut tasks = self.tasks.lock().unwrap();
                    tasks.retain(|t| t.status != "完成");
                }
            });
            // 解锁方式（韬侠的 Cookie 策略）：设一次就存下来，下次打开不用再选。
            // 只有勾了视频页面才有用；浏览器要先登录 YouTube。
            ui.horizontal(|ui| {
                ui.label("解锁：");
                let mut strat = self.auth.strategy.clone();
                ui.add_enabled_ui(self.yt_page, |ui| {
                    egui::ComboBox::from_id_salt("cookie_strategy")
                        .selected_text(
                            STRATEGIES
                                .iter()
                                .find(|(_, v)| *v == strat)
                                .map(|(l, _)| *l)
                                .unwrap_or("自动（推荐）"),
                        )
                        .width(110.0)
                        .show_ui(ui, |ui| {
                            for (label, value) in STRATEGIES {
                                ui.selectable_value(&mut strat, value.to_string(), label);
                            }
                        });
                });
                if strat != self.auth.strategy {
                    self.auth.strategy = strat;
                    self.settings_dirty = true;
                }
                if self.auth.strategy == "browser" {
                    let mut b = self.auth.browser.clone();
                    ui.add_enabled_ui(self.yt_page, |ui| {
                        egui::ComboBox::from_id_salt("auth_browser")
                            .selected_text(
                                AUTH_BROWSERS
                                    .iter()
                                    .find(|n| n.to_lowercase() == b)
                                    .copied()
                                    .unwrap_or("Safari"),
                            )
                            .width(90.0)
                            .show_ui(ui, |ui| {
                                for name in AUTH_BROWSERS {
                                    ui.selectable_value(&mut b, name.to_lowercase(), name);
                                }
                            });
                    });
                    if b != self.auth.browser {
                        self.auth.browser = b;
                        self.settings_dirty = true;
                    }
                    ui.label("只试这个浏览器，失败回落直连。");
                } else if self.auth.strategy == "file" {
                    let label = self
                        .auth
                        .cookie_file
                        .as_ref()
                        .and_then(|p| PathBuf::from(p).file_name().map(|s| s.to_string_lossy().to_string()))
                        .unwrap_or_else(|| "选 cookies.txt…".to_string());
                    if ui.add_enabled(self.yt_page, egui::Button::new(label)).clicked() {
                        if let Some(p) = rfd::FileDialog::new().add_filter("cookies.txt", &["txt"]).pick_file() {
                            self.log(format!(
                                "已选 cookies.txt：{}（从登录了 YouTube 的浏览器导出）",
                                p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
                            ));
                            self.auth.cookie_file = Some(p.to_string_lossy().to_string());
                            self.settings_dirty = true;
                        }
                    }
                    ui.label("从登录了 YouTube 的浏览器导出，失败回落直连。");
                } else if self.auth.strategy == "none" {
                    ui.label("跳过 Cookie，撞上验证就换安卓客户端再试。");
                } else {
                    ui.label("先直连，被拦时依次试 Safari -> Chrome -> Edge -> Firefox -> Chromium -> Brave -> Arc。");
                }
                // 刚切到“cookies.txt 文件…”且还没选过文件：直接弹文件框；取消就退回自动
                if self.auth.strategy == "file" && self.last_strategy != "file" && self.auth.cookie_file.is_none() {
                    match rfd::FileDialog::new().add_filter("cookies.txt", &["txt"]).pick_file() {
                        Some(p) => {
                            self.log(format!(
                                "已选 cookies.txt：{}（从登录了 YouTube 的浏览器导出）",
                                p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
                            ));
                            self.auth.cookie_file = Some(p.to_string_lossy().to_string());
                            self.settings_dirty = true;
                        }
                        None => {
                            self.auth.strategy = "auto".to_string();
                            self.settings_dirty = true;
                        }
                    }
                }
                self.last_strategy = self.auth.strategy.clone();
            });
            ui.separator();
            let serve_ok = *self.serve_ok.lock().unwrap();
            let serve_local = *self.serve_local.lock().unwrap();
            ui.horizontal(|ui| {
                ui.label("任务：");
                if serve_ok {
                    ui.label("嗅探服务已连接（浏览器扩展抓到的视频会出现在这里）");
                } else {
                    if ui.add_enabled(!serve_local, egui::Button::new("启动嗅探服务")).clicked() {
                        self.start_serve();
                    }
                    if serve_local {
                        ui.label("嗅探服务启动中…（端口 8472，关窗口即停）");
                    } else {
                        ui.label("嗅探服务未启动（要抓浏览器视频，先点启动）");
                    }
                }
                // 勾上：下次打开 GUI 就自动启动嗅探，不用再点（也存在设置里）
                if ui.checkbox(&mut self.serve_autostart, "打开就启动嗅探").changed() {
                    self.settings_dirty = true;
                }
                if ui.button("全部暂停").clicked() {
                    self.pause_all();
                }
                if ui.button("全部继续").clicked() {
                    self.resume_all();
                }

                // 汇总：共几个、下着几个、下完几个、总速度
                let (n, down, done, total_speed) = {
                    let tasks = self.tasks.lock().unwrap();
                    let n = tasks.len();
                    let down = tasks.iter().filter(|t| t.status == "下载中").count();
                    let done = tasks.iter().filter(|t| t.status == "完成").count();
                    let total_speed: f64 = tasks.iter().filter(|t| t.status == "下载中").map(|t| t.speed_bps).sum();
                    (n, down, done, total_speed)
                };
                ui.label(format!(
                    "共 {} 个 · 下载中 {} · 已完成 {} · 总速度 {}",
                    n,
                    down,
                    done,
                    fmt_speed(total_speed)
                ));
            });
            // 在线更新单独一行（放任务行里会把后面的汇总挤出窗口）
            ui.horizontal(|ui| {
                ui.label("更新：");
                if ui.button("检查更新").clicked() {
                    self.update_state.check_now(Duration::ZERO);
                    self.log("正在检查更新…".to_string());
                }
                // 勾上：启动 GUI 4 秒后自动查一次，之后每 6 小时查一次（存在设置里）
                if ui.checkbox(&mut self.auth.auto_check_update, "启动时检查更新").changed() {
                    self.settings_dirty = true;
                }
                ui.label(format!("当前版本 {}", update::current_version()));
                if ui.button("版本信息").clicked() {
                    self.show_version_info = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label("浏览器扩展：");
                egui::ComboBox::from_id_salt("ext_browser")
                    .selected_text(EXT_BROWSERS[self.ext_browser])
                    .show_ui(ui, |ui| {
                        for (i, b) in EXT_BROWSERS.iter().enumerate() {
                            ui.selectable_value(&mut self.ext_browser, i, *b);
                        }
                    });
                if ui.button("安装扩展").clicked() {
                    self.install_extension();
                }
                ui.label("点一下打开扩展页和文件夹，浏览器不让程序静默装扩展，装好一次就行。");
            });
            // 在线更新的弹窗 / 进度（有新版本、下载中、编译中、失败时才显示）
            self.show_update_panel(ui);
            egui::ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                let tasks = self.tasks.lock().unwrap().clone();
                if tasks.is_empty() {
                    ui.label("还没有任务。");
                }
                // 行里点的按钮先记下来，画完再统一处理（画的时候不能改 self）
                let mut actions: Vec<RowAction> = Vec::new();
                for t in &tasks {
                    let abs = absolute_out(&t.out);
                    let resp = ui.group(|ui| {
                        // 第一行：状态 + 文件名——列表里列的是文件，不是链接
                        ui.horizontal(|ui| {
                            if t.sniffed {
                                ui.label("[嗅探]");
                            }
                            ui.label(&t.status);
                            let name = std::path::Path::new(&t.out)
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_else(|| t.out.clone());
                            ui.label(egui::RichText::new(name).strong());
                        });
                        // 第二行：进度 + 速度 + 剩余/完成时间；右边是这一行的操作按钮
                        ui.horizontal(|ui| {
                            if t.total > 0 {
                                let mut line = format!(
                                    "{:.1}%  {}/{}",
                                    t.downloaded as f64 / t.total as f64 * 100.0,
                                    human_size(t.downloaded),
                                    human_size(t.total),
                                );
                                if t.status == "下载中" {
                                    line.push_str(&format!("  {}  {}", t.speed, eta_text(t)));
                                } else if t.status == "完成" {
                                    line.push_str(&format!("  {}", eta_text(t)));
                                    if t.avg_bps > 0.0 {
                                        line.push_str(&format!("  平均 {}", fmt_speed(t.avg_bps)));
                                    }
                                } else if t.status == "已暂停" || t.status == "已取消" {
                                    line.push_str(&format!("  {}", eta_text(t)));
                                }
                                ui.label(line);
                            } else if t.downloaded > 0 {
                                ui.label(format!("{}  {}", human_size(t.downloaded), t.speed));
                            }
                            // 右边按钮（right_to_left 里先加的在最右，倒着加才是想要的顺序）
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if t.sniffed {
                                    // 嗅探来的任务是 serve 在下，GUI 只给定位
                                    if folder_icon_button(ui, true, "在文件管理器里定位到文件（文件还没下好就打开所在文件夹）").clicked() {
                                        actions.push(RowAction::Locate(t.id));
                                    }
                                } else {
                                    match t.status.as_str() {
                                        "排队" => {
                                            if ui.button("删除").clicked() {
                                                actions.push(RowAction::Delete(t.id));
                                            }
                                        }
                                        "下载中" => {
                                            if ui.button("取消").clicked() {
                                                actions.push(RowAction::Cancel(t.id));
                                            }
                                            if ui.button("暂停").clicked() {
                                                actions.push(RowAction::Pause(t.id));
                                            }
                                            if folder_icon_button(ui, true, "在文件管理器里定位到文件（文件还没下好就打开所在文件夹）").clicked() {
                                                actions.push(RowAction::Locate(t.id));
                                            }
                                        }
                                        "已暂停" => {
                                            if ui.button("删除").clicked() {
                                                actions.push(RowAction::Delete(t.id));
                                            }
                                            if ui.button("取消").clicked() {
                                                actions.push(RowAction::Cancel(t.id));
                                            }
                                            if ui.button("继续").clicked() {
                                                actions.push(RowAction::Resume(t.id));
                                            }
                                            if folder_icon_button(ui, true, "在文件管理器里定位到文件").clicked() {
                                                actions.push(RowAction::Locate(t.id));
                                            }
                                        }
                                        "完成" => {
                                            if ui.button("删除").clicked() {
                                                actions.push(RowAction::Delete(t.id));
                                            }
                                            if folder_icon_button(ui, true, "在文件管理器里定位到文件").clicked() {
                                                actions.push(RowAction::Locate(t.id));
                                            }
                                        }
                                        "失败" | "已取消" => {
                                            if ui.button("删除").clicked() {
                                                actions.push(RowAction::Delete(t.id));
                                            }
                                            if ui.button("重试").clicked() {
                                                actions.push(RowAction::Retry(t.id));
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            });
                        });
                        if t.total > 0 {
                            ui.add(egui::ProgressBar::new(t.downloaded as f32 / t.total as f32).show_percentage());
                        }
                        if !t.error.is_empty() {
                            ui.colored_label(egui::Color32::RED, &t.error);
                        }
                        // 链接放下面，灰色小字：还在，但不再是主角
                        ui.label(egui::RichText::new(&t.url).small().weak());
                    });
                    // 右键菜单：只剩复制文件路径（定位已经是行里的图标按钮了，不用右键找）
                    resp.response.context_menu(|ui| {
                        ui.label(format!("位置：{}", abs.display()));
                        if ui.button("复制文件路径").clicked() {
                            ui.ctx().copy_text(abs.display().to_string());
                            ui.close_menu();
                        }
                    });
                }
                // 处理行里点的按钮
                for a in actions {
                    match a {
                        RowAction::Locate(id) => {
                            let abs = self
                                .tasks
                                .lock()
                                .unwrap()
                                .iter()
                                .find(|t| t.id == id)
                                .map(|t| absolute_out(&t.out));
                            if let Some(abs) = abs {
                                if abs.exists() {
                                    reveal_in_file_manager(&abs);
                                } else if let Some(parent) = abs.parent() {
                                    open_path(parent);
                                }
                            }
                        }
                        RowAction::Pause(id) => self.pause_task(id),
                        RowAction::Resume(id) => self.resume_task(id),
                        RowAction::Retry(id) => self.retry_task(id),
                        RowAction::Cancel(id) => self.cancel_task(id),
                        RowAction::Delete(id) => self.delete_task(id),
                    }
                }
            });

            ui.separator();
            ui.label("日志：");
            egui::ScrollArea::vertical().max_height(120.0).stick_to_bottom(true).show(ui, |ui| {
                let log = self.log.lock().unwrap().clone();
                for line in log.iter().rev().take(50).rev() {
                    ui.label(line);
                }
            });
            // 设置改了就存回 ~/.haprdl/settings.json（只在改了的那帧写一次）
            self.save_settings_if_dirty();
        });
    }
}

/// 内嵌思源黑体 SC 子集（assets/NotoSansSC-subset.ttf）：egui 不认系统字体，
/// ab_glyph 只读 TTF 读不了 .ttc/.otf，不内嵌中文全是方框。
/// 挂在默认字体后面当 fallback：拉丁文还是默认字体渲染，中文才走思源黑体。
fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "noto_sc".to_owned(),
        std::sync::Arc::new(egui::FontData::from_static(include_bytes!(
            "../assets/NotoSansSC-subset.ttf"
        ))),
    );
    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
        family.push("noto_sc".to_owned());
    }
    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
        family.push("noto_sc".to_owned());
    }
    ctx.set_fonts(fonts);
}

/// 启动时解 assets/icon-256.png 当窗口图标；解不开就用默认图标，不影响启动。
fn load_window_icon() -> egui::IconData {
    let bytes = include_bytes!("../assets/icon-256.png");
    let decoder = png::Decoder::new(&bytes[..]);
    let mut reader = match decoder.read_info() {
        Ok(r) => r,
        Err(_) => return egui::IconData::default(),
    };
    let mut buf = vec![0; reader.output_buffer_size()];
    if reader.next_frame(&mut buf).is_err() {
        return egui::IconData::default();
    }
    let info = reader.info();
    let (w, h) = (info.width, info.height);
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for px in buf.chunks_exact(3) {
                out.extend_from_slice(px);
                out.push(255);
            }
            out
        }
        _ => return egui::IconData::default(),
    };
    egui::IconData {
        rgba,
        width: w,
        height: h,
    }
}

pub fn run_gui() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([900.0, 640.0])
            .with_title("HapRDL")
            .with_icon(load_window_icon()),
        ..Default::default()
    };
    eframe::run_native(
        "haprdl",
        options,
        Box::new(|cc| {
            setup_fonts(&cc.egui_ctx);
            Ok(Box::new(DownloaderApp::new(cc.egui_ctx.clone())))
        }),
    )
    .map_err(|e| anyhow::anyhow!("GUI 启动失败：{}", e))
}
