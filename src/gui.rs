//! 图形界面（V3）：egui 下载管理器
//!
//! `rdl gui` 打开一个窗口：填链接 → 开始下载 → 看进度/速度。
//! 下载跑在后台线程（每个任务一个 tokio runtime），进度通过共享状态
//! 回写到界面。直链、.m3u8/.mpd 流媒体、HF 链接都支持，和命令行走同一套引擎。
//! 勾上“视频页面”就是 `rdl yt`：用 yt-dlp 解析 YouTube 之类的视频页面再下，
//! 上限默认 1080p（和命令行一样）；m3u8 / 直链两档有进度条，yt-dlp 原生合并那档没有。
//! 另外每 2 秒轮询一次本地嗅探服务（`rdl serve`，127.0.0.1:8472），
//! 浏览器扩展抓到的视频会出现在同一个列表里。

use crate::engine;
use crate::hf;
use crate::limiter::make_limiter;
use crate::progress::{fmt_speed, human_size};
use crate::queue::filename_from_url;
use crate::stream;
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
    pub status: String, // 排队 / 下载中 / 完成 / 失败
    pub downloaded: u64,
    pub total: u64,
    pub speed: String,
    pub error: String,
    pub sniffed: bool,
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

pub struct DownloaderApp {
    url_input: String,
    out_input: String,
    threads: usize,
    limit_input: String,
    yt_page: bool, // 勾上 = 视频页面，走 yt-dlp 解析（rdl yt），不勾 = 直链/流媒体
    tasks: Arc<Mutex<Vec<GuiTask>>>,
    log: Arc<Mutex<Vec<String>>>,
    next_id: usize,
    serve_ok: Arc<Mutex<bool>>,
}

impl DownloaderApp {
    pub fn new() -> Self {
        let tasks: Arc<Mutex<Vec<GuiTask>>> = Arc::new(Mutex::new(Vec::new()));
        let serve_ok = Arc::new(Mutex::new(false));
        // 后台轮询嗅探服务：把扩展抓到的任务合并进列表
        let tasks_poll = tasks.clone();
        let ok_poll = serve_ok.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let rt = match rt {
                Ok(r) => r,
                Err(_) => return,
            };
            let client = reqwest::Client::new();
            loop {
                let res: Result<Vec<ServeTaskJson>, _> = rt.block_on(async {
                    let resp = client
                        .get("http://127.0.0.1:8472/tasks")
                        .timeout(Duration::from_secs(2))
                        .send()
                        .await?;
                    resp.json::<Vec<ServeTaskJson>>().await
                });
                match res {
                    Ok(list) => {
                        *ok_poll.lock().unwrap() = true;
                        let mut tasks = tasks_poll.lock().unwrap();
                        for s in list {
                            if let Some(t) = tasks.iter_mut().find(|t| t.sniffed && t.id == s.id as usize) {
                                t.status = s.status.clone();
                                t.downloaded = s.downloaded;
                                t.total = s.total;
                            } else {
                                tasks.push(GuiTask {
                                    id: s.id as usize,
                                    url: s.url,
                                    out: s.output,
                                    status: s.status,
                                    downloaded: s.downloaded,
                                    total: s.total,
                                    speed: String::new(),
                                    error: String::new(),
                                    sniffed: true,
                                });
                            }
                        }
                    }
                    Err(_) => {
                        *ok_poll.lock().unwrap() = false;
                    }
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        });
        Self {
            url_input: String::new(),
            out_input: String::new(),
            threads: 8,
            limit_input: String::new(),
            yt_page: false,
            tasks,
            log: Arc::new(Mutex::new(vec!["就绪：填链接，点开始下载。".to_string()])),
            next_id: 1,
            serve_ok,
        }
    }

    fn log(&self, line: String) {
        let mut log = self.log.lock().unwrap();
        log.push(line);
        if log.len() > 100 {
            log.remove(0);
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
        let threads = self.threads;
        let limit_str = self.limit_input.trim().to_string();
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
                error: String::new(),
                sniffed: false,
            });
        }
        self.log(format!("开始：{} → {}", url, out));
        let tasks = self.tasks.clone();
        let log = self.log.clone();
        std::thread::spawn(move || {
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
                // 视频页面不问这个，文件名由 yt-dlp 按视频标题定
                if !yt_page && !is_stream && name_derived {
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
                        let dt = now.duration_since(g.0).as_secs_f64();
                        let db = cur.saturating_sub(g.1) as f64;
                        if dt >= 0.5 {
                            let speed = if dt > 0.0 { db / dt } else { 0.0 };
                            task.speed = fmt_speed(speed);
                            *g = (now, cur);
                        }
                    }
                    let _ = start;
                });
                let res = if yt_page {
                    // 视频页面：yt-dlp 解析，默认上限 1080p（和命令行 rdl yt 一样）；
                    // 进度回写到任务行（m3u8 / 直链两档有，yt-dlp 原生合并那档没有）
                    yt::download_yt(&url, &yt_out, threads, &lim_opt, 1080, Some(cb.clone())).await
                } else if is_stream {
                    stream::download_stream(&url, &out_path, threads, None, lim.clone(), cb)
                        .await
                        .map(|_| out_path.clone())
                } else {
                    engine::download(&url, &out_path, threads, cb, lim.clone(), auth.as_deref()).await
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
                        set_status(&tasks, id, "完成", "");
                        // 日志里写绝对路径，省得再找文件在哪
                        let abs = std::path::absolute(&p).unwrap_or(p);
                        let mut log = log.lock().unwrap();
                        log.push(format!("完成：{}", abs.display()));
                    }
                    Err(e) => {
                        set_status(&tasks, id, "失败", &format!("{}", e));
                    }
                }
            });
        });
    }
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

impl eframe::App for DownloaderApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let downloading = {
            let tasks = self.tasks.lock().unwrap();
            tasks.iter().any(|t| t.status == "下载中" || t.status == "排队")
        };
        if downloading {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Rust 下载器 rdl");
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
                ui.add(
                    egui::TextEdit::singleline(&mut self.out_input)
                        .hint_text("不填存当前目录；填文件夹或文件路径，也可点浏览选文件夹")
                        .desired_width(w),
                );
                // 原生文件夹选择框（macOS 是访达的选框）；取消返回 None，不动原值
                if ui.button("浏览…").clicked() {
                    if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                        self.out_input = dir.to_string_lossy().to_string();
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("线程：");
                ui.add(egui::Slider::new(&mut self.threads, 1..=32));
                ui.label("限速：");
                ui.add(
                    egui::TextEdit::singleline(&mut self.limit_input)
                        .hint_text("例 2M，不填不限速")
                        .desired_width(80.0),
                );
                // 视频页面（YouTube、Shorts 等）勾这个走 yt-dlp 解析，不勾按直链下
                ui.checkbox(&mut self.yt_page, "视频页面（yt-dlp 解析）");
                if ui.button("开始下载").clicked() {
                    self.start_download();
                }
                if ui.button("清空已完成").clicked() {
                    let mut tasks = self.tasks.lock().unwrap();
                    tasks.retain(|t| t.status != "完成");
                }
            });
            ui.separator();
            let serve_ok = *self.serve_ok.lock().unwrap();
            ui.horizontal(|ui| {
                ui.label("任务：");
                if serve_ok {
                    ui.label("嗅探服务已连接（浏览器扩展抓到的视频会出现在这里）");
                } else {
                    ui.label("嗅探服务未启动（要抓浏览器视频，先跑 rdl serve）");
                }
            });
            egui::ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                let tasks = self.tasks.lock().unwrap().clone();
                if tasks.is_empty() {
                    ui.label("还没有任务。");
                }
                for t in &tasks {
                    // 右键菜单：在访达中显示 / 复制文件路径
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
                        ui.horizontal(|ui| {
                            if t.total > 0 {
                                ui.label(format!(
                                    "{:.1}%  {}/{}  {}",
                                    t.downloaded as f64 / t.total as f64 * 100.0,
                                    human_size(t.downloaded),
                                    human_size(t.total),
                                    t.speed
                                ));
                            } else if t.downloaded > 0 {
                                ui.label(format!("{}  {}", human_size(t.downloaded), t.speed));
                            }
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
                    resp.response.context_menu(|ui| {
                        let abs = absolute_out(&t.out);
                        ui.label(format!("位置：{}", abs.display()));
                        let exists = abs.exists();
                        let reveal_label = if cfg!(target_os = "macos") {
                            "在访达中显示"
                        } else if cfg!(target_os = "windows") {
                            "在资源管理器中显示"
                        } else {
                            "打开所在文件夹"
                        };
                        if ui.add_enabled(exists, egui::Button::new(reveal_label)).clicked() {
                            reveal_in_file_manager(&abs);
                            ui.close_menu();
                        }
                        if ui.button("复制文件路径").clicked() {
                            ui.ctx().copy_text(abs.display().to_string());
                            ui.close_menu();
                        }
                        if !exists {
                            ui.label("文件还不存在（可能还在下载，或保存在别处）");
                        }
                    });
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

pub fn run_gui() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([900.0, 640.0])
            .with_title("Rust 下载器 rdl"),
        ..Default::default()
    };
    eframe::run_native(
        "rdl",
        options,
        Box::new(|cc| {
            setup_fonts(&cc.egui_ctx);
            Ok(Box::new(DownloaderApp::new()))
        }),
    )
    .map_err(|e| anyhow::anyhow!("GUI 启动失败：{}", e))
}
