//! 图形界面（V4，0.8.0）：照 Gopeed 2.0.0 的样子重做的下载管理器。
//!
//! 三栏布局：左边 78px rail（任务/扩展/设置）+ 192px 筛选栏（下载中/已完成/失败，
//! 底部速度表）+ 内容区（搜索 + 创建任务 + 任务卡片）。创建任务是主窗口内模态弹窗，
//! 设置分基础/下载/高级三段。深色/明亮两套主题 + 8 个主题色，可换肤。
//!
//! 下载跑在后台线程（每个任务一个 tokio runtime），进度通过共享状态回写到界面。
//! 直链、.m3u8/.mpd 流媒体、HF 链接都支持，和命令行走同一套引擎。
//! 勾上“视频页面”就是 `haprdl yt`：用 yt-dlp 解析 YouTube 之类的视频页面再下，
//! 上限默认 1080p（和命令行一样）；m3u8 / 直链两档有进度条，yt-dlp 原生合并那档没有。
//! 每 2 秒轮询一次本地嗅探服务（`haprdl serve`，127.0.0.1:8472），
//! 浏览器扩展抓到的视频会出现在同一个列表里。
//! GUI 任务持久化到 ~/.haprdl/gui_tasks.json：关了再开，未完成的任务还在，
//! “启动时自动开始未完成的任务”开着就接着下。

use crate::engine;
use crate::hf;
use crate::limiter::make_limiter;
use crate::progress::{fmt_speed, human_size};
use crate::queue::filename_from_url;
use crate::stream;
use crate::update::{self, UpdateStatus};
use crate::yt;
use crate::yt::CategorySetting;
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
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
    pub name_derived: bool, // 文件名是程序拼的（重试时要不要再问服务器要真名）
    pub yt_out: Option<PathBuf>, // 视频页面的保存目标（文件夹或文件）
    pub skip_probe: bool, // 直接下载：跳过 Content-Disposition 真名探测
    pub checksum: String, // 期望的 SHA-256（空 = 不校验）
    pub auto_retries: usize, // 还剩几次自动重试
    pub failed_at: Option<Instant>, // 这次失败的时间（自动重试要隔 10 秒再试）
}

impl GuiTask {
    fn new(id: usize, url: String, out: String, yt_page: bool, threads: usize, limit: String) -> Self {
        Self {
            id,
            url,
            out,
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
            threads,
            limit,
            paused: false,
            cancelled: false,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            name_derived: true,
            yt_out: None,
            skip_probe: false,
            checksum: String::new(),
            auto_retries: 0,
            failed_at: None,
        }
    }
}

/// GUI 任务持久化（~/.haprdl/gui_tasks.json）：只存重建任务要的字段，
/// 速度/计时这些运行时状态不存；下着的下次打开变“排队”。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct GuiTaskSave {
    id: usize,
    url: String,
    out: String,
    status: String,
    downloaded: u64,
    total: u64,
    threads: usize,
    limit: String,
    yt_page: bool,
    finished_at: Option<u64>,
    error: String,
    checksum: String,
}

fn gui_tasks_path() -> PathBuf {
    yt::home_dir().join(".haprdl").join("gui_tasks.json")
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

/// 主题色 8 个（照 Gopeed）：名字 + 亮色版 + 暗色版
const THEME_COLORS: [(&str, (u8, u8, u8), (u8, u8, u8)); 8] = [
    ("绿", (0x79, 0xC4, 0x76), (0xA7, 0xF5, 0xA2)),
    ("红", (0xE5, 0x48, 0x4D), (0xFF, 0x8A, 0x8E)),
    ("玫红", (0xE9, 0x3D, 0x82), (0xFF, 0x8A, 0xB7)),
    ("橙", (0xF7, 0x6B, 0x15), (0xFF, 0xA4, 0x5B)),
    ("青", (0x0C, 0xA6, 0x78), (0x5E, 0xE0, 0xB5)),
    ("蓝", (0x25, 0x63, 0xEB), (0x73, 0xA7, 0xFF)),
    ("琥珀", (0xD9, 0x9A, 0x00), (0xFF, 0xD1, 0x66)),
    ("紫", (0x8B, 0x5C, 0xF6), (0xB7, 0x94, 0xF6)),
];

/// 一套主题的全部颜色（照 Gopeed 的 design token）
#[derive(Clone, Copy)]
struct Palette {
    dark: bool,
    bg: egui::Color32,
    rail: egui::Color32,
    side: egui::Color32,
    card: egui::Color32,
    card_hover: egui::Color32,
    surface: egui::Color32,
    input: egui::Color32,
    border: egui::Color32,
    text: egui::Color32,
    secondary: egui::Color32,
    muted: egui::Color32,
    accent: egui::Color32,
    accent_text: egui::Color32,
    error: egui::Color32,
    track: egui::Color32,
    primary_btn: egui::Color32,
    primary_btn_text: egui::Color32,
    item_active: egui::Color32, // 侧边栏选中项背景（白 8% 透明 / 黑 8%）
}

fn palette(dark: bool, color_idx: usize) -> Palette {
    let (_, light, dark_c) = THEME_COLORS[color_idx.min(THEME_COLORS.len() - 1)];
    let (ar, ag, ab) = if dark { dark_c } else { light };
    let accent = egui::Color32::from_rgb(ar, ag, ab);
    if dark {
        Palette {
            dark: true,
            bg: egui::Color32::from_rgb(0x09, 0x09, 0x0B),
            rail: egui::Color32::BLACK,
            side: egui::Color32::from_rgb(0x11, 0x11, 0x11),
            card: egui::Color32::from_rgb(0x0F, 0x0F, 0x11),
            card_hover: egui::Color32::from_rgb(0x12, 0x12, 0x15),
            surface: egui::Color32::from_rgb(0x1F, 0x1F, 0x24),
            input: egui::Color32::from_rgb(0x11, 0x11, 0x11),
            border: egui::Color32::from_rgb(0x1B, 0x1B, 0x1D),
            text: egui::Color32::WHITE,
            secondary: egui::Color32::from_rgb(0xA1, 0xA1, 0xAA),
            muted: egui::Color32::from_rgb(0x71, 0x71, 0x7A),
            accent,
            accent_text: egui::Color32::from_rgb(0x07, 0x31, 0x0B),
            error: egui::Color32::from_rgb(0xFF, 0xB4, 0xAB),
            track: egui::Color32::from_rgb(0x27, 0x27, 0x29),
            primary_btn: egui::Color32::from_rgb(0xFA, 0xFA, 0xFA),
            primary_btn_text: egui::Color32::BLACK,
            item_active: egui::Color32::from_rgba_unmultiplied(255, 255, 255, 20),
        }
    } else {
        Palette {
            dark: false,
            bg: egui::Color32::from_rgb(0xF6, 0xF8, 0xF7),
            rail: egui::Color32::from_rgb(0xE8, 0xEE, 0xEA),
            side: egui::Color32::from_rgb(0xF0, 0xF4, 0xF1),
            card: egui::Color32::WHITE,
            card_hover: egui::Color32::from_rgb(0xF4, 0xF6, 0xF5),
            surface: egui::Color32::from_rgb(0xE9, 0xED, 0xEA),
            input: egui::Color32::WHITE,
            border: egui::Color32::from_rgb(0xDC, 0xE2, 0xDD),
            text: egui::Color32::from_rgb(0x19, 0x1C, 0x1D),
            secondary: egui::Color32::from_rgb(0x5A, 0x60, 0x5C),
            muted: egui::Color32::from_rgb(0x8A, 0x90, 0x8C),
            accent,
            accent_text: egui::Color32::WHITE,
            error: egui::Color32::from_rgb(0xC0, 0x1E, 0x1E),
            track: egui::Color32::from_rgb(0xE2, 0xE6, 0xE3),
            primary_btn: egui::Color32::from_rgb(0x19, 0x1C, 0x1D),
            primary_btn_text: egui::Color32::WHITE,
            item_active: egui::Color32::from_rgba_unmultiplied(0, 0, 0, 20),
        }
    }
}

/// 系统是不是暗色（macOS 读 AppleInterfaceStyle；其它系统默认暗色）
fn system_is_dark() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "Dark")
            .unwrap_or(true)
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Tasks,
    Extensions,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    Downloading,
    Done,
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    Basic,
    Download,
    Advanced,
}

/// 创建任务弹窗的表单状态
#[derive(Clone)]
struct CreateForm {
    urls: String,
    rename: String,
    threads: usize,
    limit: String,
    dir: String,
    save_as_default: bool,
    direct: bool,
    yt_page: bool,
    show_advanced: bool,
    checksum: String,
    picked_category: Option<usize>,
}

impl CreateForm {
    fn fresh(auth: &yt::AppSettings) -> Self {
        Self {
            urls: String::new(),
            rename: String::new(),
            threads: auth.threads,
            limit: String::new(),
            dir: auth.out_dir.clone(),
            save_as_default: false,
            direct: auth.default_direct,
            yt_page: auth.yt_page,
            show_advanced: false,
            checksum: String::new(),
            picked_category: None,
        }
    }
}

pub struct DownloaderApp {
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
    // --- 0.8.0 新界面状态 ---
    page: Page,
    filter: Filter,
    search: String,
    show_create: bool,
    create_form: CreateForm,
    settings_section: SettingsSection,
    batch_mode: bool,
    selected: HashSet<usize>, // 批量选择的任务 id
    detail_task: Option<usize>, // 详情弹窗里的任务 id
    logo: Option<egui::TextureHandle>, // 左 rail 顶上的 logo（assets/icon-256.png）
    applied_theme: Option<(bool, usize)>, // 上次应用的主题（暗/亮，主题色下标）
    tasks_fingerprint: Vec<(usize, String, u64, u64)>, // 任务持久化：上次保存时的快照
    last_tasks_save: Instant,
    progress_popup_hidden: bool, // 用户点了进度弹窗的关闭，本轮下载不再弹
    editing_category: Option<usize>, // 设置里正在编辑的分类行
    edit_cat_name: String,
    edit_cat_dir: String,
    edit_cat_suffixes: String,
}

impl DownloaderApp {
    /// 设置改了就存回 ~/.haprdl/settings.json（界面偏好也一起写回去）
    fn save_settings_if_dirty(&mut self) {
        if !self.settings_dirty {
            return;
        }
        self.auth.serve_autostart = self.serve_autostart;
        yt::save_settings(&self.auth);
        self.settings_dirty = false;
    }

    /// 当前主题（暗/亮）+ 主题色下标
    fn theme_key(&self) -> (bool, usize) {
        let dark = match self.auth.theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => system_is_dark(),
        };
        (dark, self.auth.theme_color)
    }

    /// 主题或主题色变了就重建整套 egui Visuals（换肤）
    fn apply_theme_if_needed(&mut self, ctx: &egui::Context) {
        let key = self.theme_key();
        if self.applied_theme == Some(key) {
            return;
        }
        self.applied_theme = Some(key);
        let pal = palette(key.0, key.1);
        let mut visuals = if key.0 { egui::Visuals::dark() } else { egui::Visuals::light() };
        visuals.override_text_color = Some(pal.text);
        visuals.window_fill = pal.card;
        visuals.panel_fill = pal.bg;
        visuals.faint_bg_color = pal.side;
        visuals.extreme_bg_color = pal.input;
        visuals.code_bg_color = pal.surface;
        visuals.window_stroke = egui::Stroke::new(1.0, pal.border);
        visuals.widgets.noninteractive.bg_fill = pal.card;
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, pal.border);
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, pal.secondary);
        visuals.widgets.inactive.bg_fill = pal.surface;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, pal.border);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, pal.text);
        visuals.widgets.hovered.bg_fill = pal.card_hover;
        // 悬停不画边框：之前悬停会冒一条黑色边框（搜索框、创建任务、批量选择都这样）。
        visuals.widgets.hovered.bg_stroke = egui::Stroke::NONE;
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, pal.text);
        visuals.widgets.active.bg_fill = pal.surface;
        // 按下也不画边框。
        visuals.widgets.active.bg_stroke = egui::Stroke::NONE;
        visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, pal.text);
        visuals.widgets.open.bg_fill = pal.surface;
        visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0, pal.border);
        visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0, pal.text);
        visuals.selection.bg_fill = egui::Color32::from_rgba_unmultiplied(
            pal.accent.r(),
            pal.accent.g(),
            pal.accent.b(),
            70,
        );
        // 焦点描边也去掉：点进搜索框会冒一圈边框，和悬停边框是同一种情况。
        visuals.selection.stroke = egui::Stroke::NONE;
        visuals.hyperlink_color = pal.accent;
        ctx.set_visuals(visuals);
        // 字号层级（照 Gopeed）：大标题 22、正文 14、按钮 14、小字 12
        let mut style = (*ctx.style()).clone();
        style.text_styles = [
            (egui::TextStyle::Heading, egui::FontId::new(22.0, egui::FontFamily::Proportional)),
            (egui::TextStyle::Body, egui::FontId::new(14.0, egui::FontFamily::Proportional)),
            (egui::TextStyle::Monospace, egui::FontId::new(12.0, egui::FontFamily::Monospace)),
            (egui::TextStyle::Button, egui::FontId::new(14.0, egui::FontFamily::Proportional)),
            (egui::TextStyle::Small, egui::FontId::new(12.0, egui::FontFamily::Proportional)),
        ]
        .into();
        ctx.set_style(style);
    }

    fn palette(&self) -> Palette {
        let (dark, color) = self.theme_key();
        palette(dark, color)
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
                                let mut t = GuiTask::new(
                                    s.id as usize,
                                    s.url,
                                    s.output,
                                    false,
                                    8,
                                    String::new(),
                                );
                                t.sniffed = true;
                                t.status = s.status.clone();
                                t.downloaded = s.downloaded;
                                t.total = s.total;
                                t.finished_at = if s.status == "完成" { Some(now_unix()) } else { None };
                                tasks.push(t);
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
        // 恢复上次的 GUI 任务（下着的变“排队”，等下按 auto_resume 决定要不要接着下）
        let mut next_id = 1usize;
        if let Ok(data) = std::fs::read(gui_tasks_path()) {
            if let Ok(saved) = serde_json::from_slice::<Vec<GuiTaskSave>>(&data) {
                let mut tasks = tasks.lock().unwrap();
                for s in saved {
                    next_id = next_id.max(s.id + 1);
                    // 下着的下次打开变“排队”（自动开始开着才接着下；关着就变“已暂停”，手动再续）
                    let status = match s.status.as_str() {
                        "下载中" | "排队" if auth.auto_resume => "排队".to_string(),
                        "下载中" | "排队" => "已暂停".to_string(),
                        other => other.to_string(),
                    };
                    let mut t = GuiTask::new(s.id, s.url, s.out, s.yt_page, s.threads, s.limit);
                    t.status = status;
                    t.downloaded = s.downloaded;
                    t.total = s.total;
                    t.finished_at = s.finished_at;
                    t.error = s.error;
                    t.checksum = s.checksum;
                    tasks.push(t);
                }
            }
        }
        // 左 rail 的 logo：解 assets/icon-256.png 当纹理
        let logo = load_logo_texture(&ctx);
        let mut app = Self {
            auth: auth.clone(),
            settings_dirty: false,
            last_strategy: auth.strategy.clone(),
            serve_autostart: auth.serve_autostart,
            ext_browser: 0,
            tasks,
            log: Arc::new(Mutex::new(vec!["就绪：点“创建任务”开始下载。".to_string()])),
            next_id,
            serve_ok,
            serve_local: Arc::new(Mutex::new(false)),
            update_state: update::UpdateCheckState::default(),
            show_version_info: false,
            page: Page::Tasks,
            filter: Filter::Downloading,
            search: String::new(),
            show_create: false,
            create_form: CreateForm::fresh(&auth),
            settings_section: SettingsSection::Basic,
            batch_mode: false,
            selected: HashSet::new(),
            detail_task: None,
            logo,
            applied_theme: None,
            tasks_fingerprint: Vec::new(),
            last_tasks_save: Instant::now(),
            progress_popup_hidden: false,
            editing_category: None,
            edit_cat_name: String::new(),
            edit_cat_dir: String::new(),
            edit_cat_suffixes: String::new(),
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

    /// 任务列表变了就存回 ~/.haprdl/gui_tasks.json（最多 2 秒写一次）
    fn maybe_save_gui_tasks(&mut self) {
        let fp: Vec<(usize, String, u64, u64)> = {
            let tasks = self.tasks.lock().unwrap();
            tasks
                .iter()
                .filter(|t| !t.sniffed)
                .map(|t| (t.id, t.status.clone(), t.downloaded, t.total))
                .collect()
        };
        if fp == self.tasks_fingerprint {
            return;
        }
        if self.last_tasks_save.elapsed() < Duration::from_secs(2) && !self.tasks_fingerprint.is_empty() {
            return;
        }
        self.tasks_fingerprint = fp;
        self.last_tasks_save = Instant::now();
        let saved: Vec<GuiTaskSave> = {
            let tasks = self.tasks.lock().unwrap();
            tasks
                .iter()
                .filter(|t| !t.sniffed)
                .map(|t| GuiTaskSave {
                    id: t.id,
                    url: t.url.clone(),
                    out: t.out.clone(),
                    status: t.status.clone(),
                    downloaded: t.downloaded,
                    total: t.total,
                    threads: t.threads,
                    limit: t.limit.clone(),
                    yt_page: t.yt_page,
                    finished_at: t.finished_at,
                    error: t.error.clone(),
                    checksum: t.checksum.clone(),
                })
                .collect()
        };
        if let Some(parent) = gui_tasks_path().parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(&saved) {
            let _ = std::fs::write(gui_tasks_path(), text);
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
}

/// 桌面通知：macOS 用 osascript，Linux 用 notify-send；失败就静默跳过
fn notify(title: &str, body: &str) {
    #[cfg(target_os = "macos")]
    {
        let clean = |s: &str| s.replace('"', "").replace('\n', " ");
        let _ = std::process::Command::new("osascript")
            .args([
                "-e",
                &format!(
                    "display notification \"{}\" with title \"{}\"",
                    clean(body),
                    clean(title)
                ),
            ])
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("notify-send")
            .args([title, body])
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = (title, body);
    }
}

/// 下完自动解压 .zip：解到同名文件夹里（只解 .zip，别的不动）
fn unzip_file(zip_path: &std::path::Path) -> Result<usize, String> {
    let file = std::fs::File::open(zip_path).map_err(|e| format!("打不开：{}", e))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("不是 zip：{}", e))?;
    let stem = zip_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unzipped".to_string());
    let dest = zip_path.parent().unwrap_or(std::path::Path::new(".")).join(stem);
    let mut n = 0;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| format!("{}", e))?;
        let Some(name) = entry.enclosed_name() else { continue };
        let out_path = dest.join(name);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path).map_err(|e| format!("{}", e))?;
        } else {
            if let Some(p) = out_path.parent() {
                std::fs::create_dir_all(p).map_err(|e| format!("{}", e))?;
            }
            let mut out_file = std::fs::File::create(&out_path).map_err(|e| format!("{}", e))?;
            std::io::copy(&mut entry, &mut out_file).map_err(|e| format!("{}", e))?;
            n += 1;
        }
    }
    Ok(n)
}

/// 校验 SHA-256：算文件的哈希，和期望的比（忽略大小写）
fn verify_sha256(path: &std::path::Path, expected: &str) -> Result<bool, String> {
    use sha2::Digest;
    let mut file = std::fs::File::open(path).map_err(|e| format!("打不开：{}", e))?;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut file, &mut hasher).map_err(|e| format!("读文件失败：{}", e))?;
    let got = format!("{:x}", hasher.finalize());
    Ok(got.eq_ignore_ascii_case(expected.trim()))
}


impl DownloaderApp {
    /// 创建一个任务：链接去空格、去重（列表里已有的不再建），按重命名/视频页面/直链
    /// 算出保存路径，状态先是“排队”，有空位就马上开始下，没空位就等着。
    fn create_gui_task(&mut self, url: String, rename: String, threads: usize, limit: String, dir: String, yt_page: bool, checksum: String, direct: bool) {
        let url = url.trim().to_string();
        if url.is_empty() {
            self.log("链接是空的。".to_string());
            return;
        }
        {
            let tasks = self.tasks.lock().unwrap();
            if tasks.iter().any(|t| t.url == url) {
                self.log(format!("已在列表里，不重复添加：{}", url));
                return;
            }
        }
        let dir = if dir.trim().is_empty() {
            self.auth.out_dir.clone()
        } else {
            dir
        };
        let id = self.next_id;
        self.next_id += 1;
        // out 存完整文件路径；视频页面先放个占位名（链接尾巴），下完按 yt-dlp 给的真名更新
        let (out, name_derived, yt_out) = if yt_page {
            let name = filename_from_url(&url);
            (
                PathBuf::from(&dir).join(name).to_string_lossy().to_string(),
                false,
                Some(PathBuf::from(&dir)),
            )
        } else if !rename.trim().is_empty() {
            let mut name = rename.trim().to_string();
            // 文件名里不能有 /，不然会写到别的文件夹去
            name.retain(|c| c != '/' && c != '\\');
            (
                PathBuf::from(&dir).join(&name).to_string_lossy().to_string(),
                false,
                None,
            )
        } else {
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
            (
                PathBuf::from(&dir).join(name).to_string_lossy().to_string(),
                true,
                None,
            )
        };
        let mut t = GuiTask::new(id, url.clone(), out, yt_page, threads, limit);
        t.name_derived = name_derived;
        t.yt_out = yt_out;
        t.checksum = checksum;
        t.skip_probe = direct;
        self.tasks.lock().unwrap().push(t);
        self.log(format!("开始：{} -> {}", url, dir));
        self.maybe_start(id, true);
    }

    /// 有空位就让这个排队的任务开始下；空位 = 最大下载数 - 正在下的任务数
    fn maybe_start(&mut self, id: usize, first: bool) {
        let max = self.auth.max_concurrent.max(1);
        let active = {
            let tasks = self.tasks.lock().unwrap();
            tasks.iter().filter(|t| t.status == "下载中").count()
        };
        if active >= max {
            return;
        }
        let queued = {
            let tasks = self.tasks.lock().unwrap();
            tasks.iter().any(|t| t.id == id && t.status == "排队")
        };
        if queued {
            self.spawn_download(id, first);
        }
    }

    /// 排队的任务一个一个拉起来下（新任务、恢复任务、重试都走这里；空位不够就停，等下次）
    fn pump_queued(&mut self) {
        let max = self.auth.max_concurrent.max(1);
        let ids: Vec<usize> = {
            let tasks = self.tasks.lock().unwrap();
            let active = tasks.iter().filter(|t| t.status == "下载中").count();
            if active >= max {
                return;
            }
            let n = max - active;
            tasks
                .iter()
                .filter(|t| t.status == "排队")
                .take(n)
                .map(|t| t.id)
                .collect()
        };
        for id in ids {
            self.spawn_download(id, false);
        }
    }

    /// 失败任务自动重试：超过 10 秒才重试（不然重试又失败又重试，会一直转）。
    /// 无限重试开着就一直重试；没开就按“每连接最大重试次数”算次数。
    fn pump_auto_retry(&mut self) {
        let ids: Vec<usize> = {
            let tasks = self.tasks.lock().unwrap();
            tasks
                .iter()
                .filter(|t| t.status == "失败")
                .filter(|t| {
                    let enough_time = t
                        .failed_at
                        .map(|f| f.elapsed() > Duration::from_secs(10))
                        .unwrap_or(true);
                    let retries_left = self.auth.infinite_retry || t.auto_retries < self.auth.max_retries;
                    enough_time && retries_left
                })
                .map(|t| t.id)
                .collect()
        };
        for id in ids {
            {
                let mut tasks = self.tasks.lock().unwrap();
                if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                    t.auto_retries += 1;
                    t.status = "排队".to_string();
                    t.error.clear();
                    t.failed_at = None;
                }
            }
            self.maybe_start(id, false);
        }
    }

    /// 点“创建任务”确认后：按输入的链接逐个建任务；
    /// 一个链接直接建，多个链接各建一个；重命名只在只有一个链接时才生效；
    /// 没填目录就用默认下载目录；建完就关弹窗、跳回“下载中”那一页。
    fn start_download_from_form(&mut self) {
        let form = self.create_form.clone();
        let urls: Vec<String> = form
            .urls
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if urls.is_empty() {
            self.log("先贴一个链接。".to_string());
            return;
        }
        let single = urls.len() == 1;
        for url in urls.iter() {
            let rename = if single { form.rename.clone() } else { String::new() };
            let dir = if form.dir.trim().is_empty() {
                self.auth.out_dir.clone()
            } else {
                form.dir.clone()
            };
            self.create_gui_task(
                url.clone(),
                rename,
                form.threads,
                form.limit.clone(),
                dir,
                form.yt_page,
                form.checksum.clone(),
                form.direct,
            );
        }
        self.create_form = CreateForm::fresh(&self.auth);
        self.show_create = false;
        self.filter = Filter::Downloading;
        self.page = Page::Tasks;
    }

    /// 真正跑一个任务的后台线程（新建和重试 / 继续都走这里）。
    /// first = 第一次下：问服务器要 Content-Disposition 真名；
    /// 重试 / 继续：直接用任务里已有的保存路径（直链靠 .part/.json 断点续传，
    /// yt-dlp 靠它自己的 .part；流媒体没有断点续传，继续 = 从头重下）。
    fn spawn_download(&mut self, id: usize, first: bool) {
        let (url, out, yt_page, threads, limit_str, name_derived, skip_probe, stored_yt_out, checksum, cancel) = {
            let tasks = self.tasks.lock().unwrap();
            match tasks.iter().find(|t| t.id == id) {
                Some(task) => (
                    task.url.clone(),
                    task.out.clone(),
                    task.yt_page,
                    task.threads,
                    task.limit.clone(),
                    task.name_derived,
                    task.skip_probe,
                    task.yt_out.clone(),
                    task.checksum.clone(),
                    task.cancel.clone(),
                ),
                None => return,
            }
        };
        // 先在界面上把任务改成“下载中”，免得用户看到任务一直停在“排队”；
        // 最大下载数按这个状态算，所以这里就要改，不能等线程起来再改
        {
            let mut tasks = self.tasks.lock().unwrap();
            if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                t.status = "下载中".to_string();
                t.error = String::new();
                t.speed = String::new();
                t.speed_bps = 0.0;
                t.started_at = Some(Instant::now());
                t.finished_at = None;
                t.paused = false;
                t.cancelled = false;
                t.cancel
                    .store(false, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let tasks = self.tasks.clone();
        let log = self.log.clone();
        let auth = self.auth.clone();
        // 直接下载（skip_probe）跳过 yt-dlp 解析，按普通文件直链下
        let use_yt = yt_page && !skip_probe;
        let attempts = if use_yt {
            yt::cookie_attempts(&auth)
        } else {
            Vec::new()
        };
        let ua: Option<String> = if auth.user_agent.trim().is_empty() {
            None
        } else {
            Some(auth.user_agent.clone())
        };
        std::thread::spawn(move || {
            // 刚被点了暂停（比如“全部暂停”抢在线程启动前）：不下，状态改回“已暂停”
            {
                let t = tasks.lock().unwrap();
                if let Some(task) = t.iter().find(|t| t.id == id) {
                    if task.paused {
                        drop(t);
                        let mut t = tasks.lock().unwrap();
                        if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                            task.status = "已暂停".to_string();
                        }
                        return;
                    }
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
                let hf_auth = if is_hf { hf::token() } else { None };
                let ua_ref = ua.as_deref();
                // 文件名是程序自己拼的（没填保存到，或填的是文件夹）：
                // 问服务器要 Content-Disposition 里的真名，比如链接 /1109824?… 实际是 xxx.exe；
                // 视频页面不问这个，文件名由 yt-dlp 按视频标题定；重试也不问，路径已经定了；
                // 直接下载跳过这步
                if first && !yt_page && !is_stream && name_derived && !skip_probe {
                    if let Some(suggested) =
                        engine::suggested_filename(&url, hf_auth.as_deref(), ua_ref).await
                    {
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
                // 自动分类：按后缀把文件分到音乐/视频/文档/程序的文件夹里
                // （视频页面标题要解析完才知道，这里先不动，下完再挪）
                if auth.auto_classify && (!yt_page || skip_probe) {
                    if let Some(fname) = out_path
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                    {
                        if let Some(catdir) = yt::category_dir_for(&fname, &auth.categories) {
                            let new_path = PathBuf::from(&catdir).join(&fname);
                            if new_path != out_path {
                                let _ = std::fs::create_dir_all(&catdir);
                                out_path = new_path;
                                set_out(&tasks, id, &out_path.to_string_lossy());
                            }
                        }
                    }
                }
                if !first && is_stream {
                    log.lock()
                        .unwrap()
                        .push("流媒体没有断点续传，这次从头开始下。".to_string());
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
                let yt_out: Option<PathBuf> = if use_yt {
                    Some(
                        stored_yt_out
                            .clone()
                            .unwrap_or_else(|| PathBuf::from(&out)),
                    )
                } else {
                    None
                };
                let res: Result<PathBuf, anyhow::Error> = if use_yt {
                    // 视频页面：yt-dlp 解析，默认上限 1080p（和命令行 haprdl yt 一样）；
                    // 进度回写到任务行（m3u8 / 直链两档有，yt-dlp 原生合并那档没有）
                    yt::download_yt(
                        &url,
                        &yt_out,
                        threads,
                        &lim_opt,
                        1080,
                        attempts,
                        Some(cb.clone()),
                        Some(cancel.clone()),
                    )
                    .await
                } else if is_stream {
                    stream::download_stream(
                        &url,
                        &out_path,
                        threads,
                        None,
                        lim.clone(),
                        cb,
                        ua_ref,
                        Some(cancel.clone()),
                    )
                    .await
                    .map(|_| out_path.clone())
                } else {
                    // HF 链接也走直链引擎，带 HF_TOKEN（私有/受限模型用）
                    engine::download(
                        &url,
                        &out_path,
                        threads,
                        cb,
                        lim.clone(),
                        hf_auth.as_deref(),
                        ua_ref,
                        Some(cancel.clone()),
                    )
                    .await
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
                        let mut final_path = p.clone();
                        // 视频页面 + 自动分类：标题出来了，按后缀挪到分类目录
                        if use_yt && auth.auto_classify {
                            if let Some(fname) =
                                p.file_name().map(|s| s.to_string_lossy().to_string())
                            {
                                if let Some(catdir) =
                                    yt::category_dir_for(&fname, &auth.categories)
                                {
                                    let dest = PathBuf::from(&catdir).join(&fname);
                                    if dest != p {
                                        let _ = std::fs::create_dir_all(&catdir);
                                        if std::fs::rename(&p, &dest).is_ok() {
                                            final_path = dest.clone();
                                            set_out(&tasks, id, &dest.to_string_lossy());
                                            log.lock().unwrap().push(format!(
                                                "已按类型分到 {}",
                                                catdir
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                        // 校验和：填了 SHA-256 就验，验不过算失败
                        if !checksum.trim().is_empty() {
                            match verify_sha256(&final_path, &checksum) {
                                Ok(true) => {}
                                Ok(false) => {
                                    let mut t = tasks.lock().unwrap();
                                    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                                        task.status = "失败".to_string();
                                        task.error =
                                            "SHA-256 校验不通过，文件可能不完整。".to_string();
                                        task.failed_at = Some(Instant::now());
                                        task.speed_bps = 0.0;
                                        task.speed = String::new();
                                    }
                                    log.lock()
                                        .unwrap()
                                        .push("SHA-256 校验失败，文件可能不完整。".to_string());
                                    return;
                                }
                                Err(e) => {
                                    set_status(
                                        &tasks,
                                        id,
                                        "失败",
                                        &format!("校验失败：{}", e),
                                    );
                                    let mut t = tasks.lock().unwrap();
                                    if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                                        task.failed_at = Some(Instant::now());
                                    }
                                    return;
                                }
                            }
                        }
                        // 平均速度 = 总量 / 用时（yt-dlp 原生那档没进度，总量是 0，就不显示平均）
                        let avg = {
                            let t = tasks.lock().unwrap();
                            match t.iter().find(|t| t.id == id) {
                                Some(task) => {
                                    let el = task
                                        .started_at
                                        .map(|s| s.elapsed().as_secs_f64())
                                        .unwrap_or(0.0);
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
                        let abs = std::path::absolute(&final_path).unwrap_or(final_path.clone());
                        log.lock()
                            .unwrap()
                            .push(format!("完成：{}", abs.display()));
                        // 桌面通知：开着就弹一条（macOS 通知中心 / Linux notify-send）
                        if auth.desktop_notify {
                            let name = final_path
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_else(|| url.clone());
                            notify("HapRDL 下载完成", &name);
                        }
                        // 自动解压：只解 .zip，解到同名文件夹
                        if auth.auto_unzip
                            && final_path
                                .extension()
                                .and_then(|e| e.to_str())
                                .map(|e| e.eq_ignore_ascii_case("zip"))
                                .unwrap_or(false)
                        {
                            match unzip_file(&final_path) {
                                Ok(n) => log.lock().unwrap().push(format!(
                                    "已自动解压（{} 个文件）。",
                                    n
                                )),
                                Err(e) => log
                                    .lock()
                                    .unwrap()
                                    .push(format!("自动解压失败：{}", e)),
                            }
                        }
                    }
                    Err(e) => {
                        // 停下来的原因看任务上的标志：暂停 / 取消 / 真失败
                        let mut t = tasks.lock().unwrap();
                        if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                            if task.cancelled {
                                task.status = "已取消".to_string();
                                task.error = String::new();
                                // 部分文件删掉（直链的 .part/.json、yt-dlp 的 .part）
                                let _ = std::fs::remove_file(engine::TaskState::part_path(
                                    &out_path,
                                ));
                                let _ = std::fs::remove_file(engine::TaskState::state_path(
                                    &out_path,
                                ));
                                let _ = std::fs::remove_file(format!(
                                    "{}.part",
                                    out_path.display()
                                ));
                            } else if task.paused {
                                task.status = "已暂停".to_string();
                                task.error = String::new();
                            } else {
                                task.status = "失败".to_string();
                                task.error = format!("{}", e);
                                task.failed_at = Some(Instant::now());
                                log.lock()
                                    .unwrap()
                                    .push(format!("失败：{}（{}）", task.url, e));
                                if auth.desktop_notify {
                                    let name = out_path
                                        .file_name()
                                        .map(|s| s.to_string_lossy().to_string())
                                        .unwrap_or_else(|| url.clone());
                                    notify("HapRDL 下载失败", &name);
                                }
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
    fn retry_task(&mut self, id: usize) {
        {
            let mut t = self.tasks.lock().unwrap();
            if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                task.status = "排队".to_string();
                task.error = String::new();
                task.auto_retries = 0;
                task.failed_at = None;
                task.paused = false;
                task.cancelled = false;
            }
        }
        self.maybe_start(id, false);
    }

    /// 已暂停的任务继续：和重试一样，断点续传接着下
    fn resume_task(&mut self, id: usize) {
        self.retry_task(id);
    }

    /// 正在下载的任务暂停：置标志，引擎 / 流媒体 / yt-dlp 在下一个检查点停下
    fn pause_task(&mut self, id: usize) {
        let mut t = self.tasks.lock().unwrap();
        if let Some(task) = t.iter_mut().find(|t| t.id == id) {
            if task.status == "下载中" {
                task.paused = true;
                task.cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            if task.status == "排队" {
                // 线程还没起来：直接标已暂停，线程起来看到标志就不会下
                task.paused = true;
                task.status = "已暂停".to_string();
                task.cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// 取消：正在下的停掉并删部分文件；已暂停的没有线程在跑，直接标已取消并删部分文件
    fn cancel_task(&mut self, id: usize) {
        let (out, was_downloading) = {
            let mut t = self.tasks.lock().unwrap();
            match t.iter_mut().find(|t| t.id == id) {
                Some(task) if task.status == "下载中" => {
                    task.cancelled = true;
                    task.cancel
                        .store(true, std::sync::atomic::Ordering::Relaxed);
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
    fn delete_task(&mut self, id: usize) {
        {
            let mut t = self.tasks.lock().unwrap();
            if let Some(task) = t.iter_mut().find(|t| t.id == id) {
                task.cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            t.retain(|t| t.id != id);
        }
        self.selected.remove(&id);
        if self.detail_task == Some(id) {
            self.detail_task = None;
        }
        self.log(format!("已删除任务 #{}", id));
    }

    /// 全部暂停：正在下 + 排队的都停（嗅探来的不动，serve 在下，GUI 管不了）
    fn pause_all(&mut self) {
        let mut n = 0;
        let mut t = self.tasks.lock().unwrap();
        for task in t.iter_mut() {
            if task.sniffed {
                continue;
            }
            if task.status == "下载中" {
                task.paused = true;
                task.cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                n += 1;
            } else if task.status == "排队" {
                task.paused = true;
                task.status = "已暂停".to_string();
                task.cancel
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                n += 1;
            }
        }
        drop(t);
        if n > 0 {
            self.log(format!("已暂停 {} 个", n));
        }
    }

    /// 全部继续：暂停的任务全部改回“排队”，再按最大下载数一个一个拉起来下
    fn resume_all(&mut self) {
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
        self.pump_queued();
    }
}

// ---------- 画图标 / 文件图标 / 速度表（egui 没有这些现成控件，全部用 Painter 手画） ----------

/// 在 rect 里画一个小图标；内嵌字体没有这些符号，画出来最稳。
/// kind：download（下载）/ pause（暂停）/ play（继续）/ retry（重试）/ cancel（取消）
///       delete（删除）/ folder（文件夹）/ search（搜索）/ plus（加号）/ list（任务）
///       gear（设置）/ puzzle（扩展）/ check（对勾）/ chevron（下拉）/ dots（更多）
fn draw_glyph(painter: &egui::Painter, rect: egui::Rect, kind: &str, color: egui::Color32) {
    use egui::pos2;
    let stroke = egui::Stroke::new(1.6, color);
    let cx = rect.center().x;
    let cy = rect.center().y;
    let s = rect.width().min(rect.height()) * 0.5;
    match kind {
        "download" => {
            // 向下的箭头 + 底下一横（托盘）
            painter.line_segment([pos2(cx, cy - s), pos2(cx, cy + s * 0.35)], stroke);
            painter.line_segment(
                [pos2(cx - s * 0.55, cy - s * 0.2), pos2(cx, cy + s * 0.4)],
                stroke,
            );
            painter.line_segment(
                [pos2(cx + s * 0.55, cy - s * 0.2), pos2(cx, cy + s * 0.4)],
                stroke,
            );
            painter.line_segment([pos2(cx - s, cy + s * 0.9), pos2(cx + s, cy + s * 0.9)], stroke);
        }
        "pause" => {
            // 两根竖条
            let w = s * 0.28;
            painter.rect_filled(
                egui::Rect::from_min_size(pos2(cx - s * 0.55, cy - s * 0.8), egui::vec2(w, s * 1.6)),
                1.0,
                color,
            );
            painter.rect_filled(
                egui::Rect::from_min_size(pos2(cx + s * 0.55 - w, cy - s * 0.8), egui::vec2(w, s * 1.6)),
                1.0,
                color,
            );
        }
        "play" => {
            // 朝右的三角形
            let pts = vec![
                pos2(cx - s * 0.45, cy - s * 0.75),
                pos2(cx - s * 0.45, cy + s * 0.75),
                pos2(cx + s * 0.75, cy),
            ];
            painter.add(egui::Shape::convex_polygon(
                pts,
                color,
                egui::Stroke::NONE,
            ));
        }
        "retry" => {
            // 圆弧 + 箭头（一圈没画满，缺口处是箭头）
            let mut pts = Vec::new();
            for i in 0..=24 {
                let a = -0.4 + (i as f32 / 24.0) * std::f32::consts::TAU * 0.85;
                pts.push(pos2(cx + a.cos() * s * 0.8, cy + a.sin() * s * 0.8));
            }
            painter.add(egui::Shape::line(pts, stroke));
            // 箭头：画在弧的起点附近
            let ax = cx + (-0.4f32).cos() * s * 0.8;
            let ay = cy + (-0.4f32).sin() * s * 0.8;
            painter.line_segment([pos2(ax, ay), pos2(ax + s * 0.55, ay - s * 0.1)], stroke);
            painter.line_segment([pos2(ax, ay), pos2(ax + s * 0.1, ay + s * 0.55)], stroke);
        }
        "cancel" | "x" => {
            painter.line_segment([pos2(cx - s * 0.6, cy - s * 0.6), pos2(cx + s * 0.6, cy + s * 0.6)], stroke);
            painter.line_segment([pos2(cx + s * 0.6, cy - s * 0.6), pos2(cx - s * 0.6, cy + s * 0.6)], stroke);
        }
        "delete" => {
            // 垃圾桶：盖子一横 + 桶身
            painter.line_segment([pos2(cx - s * 0.7, cy - s * 0.6), pos2(cx + s * 0.7, cy - s * 0.6)], stroke);
            painter.line_segment([pos2(cx - s * 0.25, cy - s * 0.6), pos2(cx - s * 0.1, cy - s * 0.95)], stroke);
            let body = egui::Rect::from_min_size(
                pos2(cx - s * 0.55, cy - s * 0.45),
                egui::vec2(s * 1.1, s * 1.3),
            );
            painter.rect_stroke(body, 1.5, stroke, egui::StrokeKind::Middle);
            painter.line_segment([pos2(cx, cy - s * 0.15), pos2(cx, cy + s * 0.55)], stroke);
        }
        "folder" => {
            // 文件夹：左上一个小翻边 + 下面一个框
            let tab_w = rect.width() * 0.45;
            let tab = egui::Rect::from_min_size(rect.min, egui::vec2(tab_w, rect.height() * 0.28));
            painter.rect_filled(tab, 1.5, color);
            let body = egui::Rect::from_min_size(
                pos2(rect.min.x, rect.min.y + rect.height() * 0.22),
                egui::vec2(rect.width(), rect.height() * 0.78),
            );
            painter.rect_stroke(body, 1.5, stroke, egui::StrokeKind::Middle);
        }
        "search" => {
            // 圆圈 + 右下斜线
            painter.circle_stroke(pos2(cx - s * 0.15, cy - s * 0.15), s * 0.6, stroke);
            painter.line_segment(
                [pos2(cx + s * 0.3, cy + s * 0.3), pos2(cx + s * 0.8, cy + s * 0.8)],
                stroke,
            );
        }
        "plus" => {
            painter.line_segment([pos2(cx - s * 0.8, cy), pos2(cx + s * 0.8, cy)], stroke);
            painter.line_segment([pos2(cx, cy - s * 0.8), pos2(cx, cy + s * 0.8)], stroke);
        }
        "list" => {
            // 三横线
            for k in [-0.6, 0.0, 0.6] {
                painter.line_segment(
                    [pos2(cx - s * 0.8, cy + s * k), pos2(cx + s * 0.8, cy + s * k)],
                    stroke,
                );
            }
        }
        "gear" => {
            // 圆圈 + 六根辐条（简化的齿轮）
            painter.circle_stroke(pos2(cx, cy), s * 0.45, stroke);
            for i in 0..6 {
                let a = i as f32 * std::f32::consts::TAU / 6.0;
                painter.line_segment(
                    [
                        pos2(cx + a.cos() * s * 0.55, cy + a.sin() * s * 0.55),
                        pos2(cx + a.cos() * s * 0.95, cy + a.sin() * s * 0.95),
                    ],
                    stroke,
                );
            }
        }
        "puzzle" => {
            // 方块 + 一个凸起（简化的拼图块）
            let sq = egui::Rect::from_center_size(pos2(cx, cy + s * 0.1), egui::vec2(s * 1.3, s * 1.3));
            painter.rect_stroke(sq, 2.0, stroke, egui::StrokeKind::Middle);
            painter.circle_filled(pos2(cx, cy - s * 0.65), s * 0.32, color);
        }
        "check" => {
            painter.line_segment([pos2(cx - s * 0.7, cy), pos2(cx - s * 0.15, cy + s * 0.55)], stroke);
            painter.line_segment([pos2(cx - s * 0.15, cy + s * 0.55), pos2(cx + s * 0.75, cy - s * 0.55)], stroke);
        }
        "chevron" => {
            painter.line_segment([pos2(cx - s * 0.6, cy - s * 0.25), pos2(cx, cy + s * 0.35)], stroke);
            painter.line_segment([pos2(cx + s * 0.6, cy - s * 0.25), pos2(cx, cy + s * 0.35)], stroke);
        }
        "dots" => {
            for k in [-0.55, 0.0, 0.55] {
                painter.circle_filled(pos2(cx, cy + s * k), s * 0.16, color);
            }
        }
        _ => {}
    }
}

/// 文件类型图标的底色（按后缀分大类；Gopeed 的卡片也是按类型上色）
fn file_icon_color(ext: &str) -> egui::Color32 {
    match ext {
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "mpg" | "mpeg" | "3gp" => {
            egui::Color32::from_rgb(0x43, 0xA0, 0x47) // 视频：绿
        }
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" | "wma" | "ape" => {
            egui::Color32::from_rgb(0x8E, 0x24, 0xAA) // 音频：紫
        }
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "csv" | "epub" => {
            egui::Color32::from_rgb(0x1E, 0x88, 0xE5) // 文档：蓝
        }
        "exe" | "msi" | "msix" | "apk" | "dmg" | "deb" | "rpm" | "pkg" | "appimage" => {
            egui::Color32::from_rgb(0xFB, 0x8C, 0x00) // 程序：橙
        }
        "zip" | "7z" | "rar" | "tar" | "gz" | "bz2" | "xz" => {
            egui::Color32::from_rgb(0xF9, 0xA8, 0x25) // 压缩包：琥珀
        }
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" => {
            egui::Color32::from_rgb(0x00, 0x89, 0x7B) // 图片：青
        }
        _ => egui::Color32::from_rgb(0x61, 0x61, 0x61), // 其他：灰
    }
}

/// 32×32 圆角方块 + 后缀文字（比如 MP4 / ZIP / PDF）
fn draw_file_icon(ui: &mut egui::Ui, ext: &str, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 8.0, file_icon_color(ext));
    let label: String = ext.chars().take(4).collect::<String>().to_uppercase();
    if !label.is_empty() {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::new(10.0, egui::FontFamily::Proportional),
            egui::Color32::WHITE,
        );
    }
}

/// 速度仪表（简化版）：上半圆弧 + 当前总速度数字 + 下载中/已完成数。
/// 弧的满格按 10 MB/s 算（超过就满格）；不要 Gopeed 的弹簧指针动画。
fn draw_speed_gauge(
    ui: &mut egui::Ui,
    pal: &Palette,
    speed_bps: f64,
    downloading: usize,
    done: usize,
) {
    // 宽度跟卡片走，不要写死：之前写死 168，比卡片里实际能放的 158 宽，
    // 把筛选栏撑宽了 10px，右边就多出一条黑缝（窗口底色透出来了）。
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 118.0), egui::Sense::hover());
    let painter = ui.painter();
    let center = egui::pos2(rect.center().x, rect.bottom() - 30.0);
    let r = 60.0;
    // 轨道弧：上半圆（180°..360°）
    let arc_points = |frac: f64| -> Vec<egui::Pos2> {
        let n = (frac * 40.0).round() as usize;
        (0..=n)
            .map(|i| {
                let a = std::f64::consts::PI + (i as f64 / 40.0) * std::f64::consts::PI;
                center + egui::vec2((a.cos() * r) as f32, (a.sin() * r) as f32)
            })
            .collect()
    };
    let track = arc_points(1.0);
    painter.add(egui::Shape::line(track, egui::Stroke::new(5.0, pal.track)));
    // 填充弧：速度 / 10MB/s 封顶
    let frac = (speed_bps / 10_000_000.0).clamp(0.0, 1.0);
    if frac > 0.02 {
        let fill = arc_points(frac);
        painter.add(egui::Shape::line(fill, egui::Stroke::new(5.0, pal.accent)));
    }
    painter.text(
        center + egui::vec2(0.0, -16.0),
        egui::Align2::CENTER_CENTER,
        fmt_speed(speed_bps),
        egui::FontId::new(18.0, egui::FontFamily::Proportional),
        pal.text,
    );
    painter.text(
        center + egui::vec2(0.0, 4.0),
        egui::Align2::CENTER_CENTER,
        "当前总速度",
        egui::FontId::new(11.0, egui::FontFamily::Proportional),
        pal.secondary,
    );
    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 8.0),
        egui::Align2::CENTER_BOTTOM,
        format!("下载中 {} · 已完成 {}", downloading, done),
        egui::FontId::new(11.0, egui::FontFamily::Proportional),
        pal.secondary,
    );
}

/// 28×28 小图标按钮（悬停变底色，图标是手画的）。
/// enabled=false 时灰掉、点不了（比如没有可暂停的任务时，“全部暂停”就灰掉，
/// 免得点了没反应、看着像坏了）。
fn icon_button(ui: &mut egui::Ui, kind: &str, tip: &str, pal: &Palette, enabled: bool) -> egui::Response {
    let sense = if enabled { egui::Sense::click() } else { egui::Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), sense);
    if enabled && resp.hovered() {
        ui.painter().rect_filled(rect, 6.0, pal.card_hover);
    }
    let inner = rect.shrink(6.0);
    let color = if !enabled {
        pal.muted
    } else if resp.hovered() {
        pal.text
    } else {
        pal.secondary
    };
    draw_glyph(ui.painter(), inner, kind, color);
    resp.on_hover_text(tip)
}

/// 主按钮（创建任务 / 确认）：深色主题白底黑字，亮色主题黑底白字（照 Gopeed）
fn primary_button(ui: &mut egui::Ui, text: &str, pal: &Palette) -> egui::Response {
    ui.add(
        egui::Button::new(
            egui::RichText::new(text)
                .color(pal.primary_btn_text)
                .strong(),
        )
        .fill(pal.primary_btn),
    )
}

/// 任务行显示的文件名：保存路径的文件名；没有就用链接尾巴
fn task_display_name(t: &GuiTask) -> String {
    std::path::Path::new(&t.out)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| filename_from_url(&t.url))
}

// ---------- 任务卡片 / 弹窗 / 三个页面（第一批：任务页全新；扩展/设置页保留原有控件） ----------

/// 卡片或详情窗里点的操作：画的时候先记下来，画完再统一处理（画的时候不能改 self）
enum CardAction {
    LocateFile(usize), // 在文件管理器里定位到文件
    LocateDir(usize),  // 打开所在目录
    OpenFile(usize),   // 用默认程序打开文件
    Pause(usize),
    Resume(usize),
    Retry(usize),
    Cancel(usize),
    Delete(usize),
    Detail(usize),
}

impl DownloaderApp {
    /// 72px 任务卡片：文件图标 + 文件名 + 2px 进度条 + meta 行。
    /// 右边按状态放小图标按钮；悬停变色、选中描边、右键菜单、双击已完成定位文件。
    fn task_card(&mut self, ui: &mut egui::Ui, t: &GuiTask, pal: Palette) -> Vec<CardAction> {
        let mut actions: Vec<CardAction> = Vec::new();
        let selected = self.selected.contains(&t.id);
        let (rect, resp) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 72.0), egui::Sense::click());
        let bg = if resp.hovered() { pal.card_hover } else { pal.card };
        ui.painter().rect_filled(rect, 8.0, bg);
        if selected {
            ui.painter().rect_stroke(
                rect,
                8.0,
                egui::Stroke::new(1.5, pal.accent),
                egui::StrokeKind::Middle,
            );
        }
        let inner = rect.shrink(10.0);
        let mut child = ui.child_ui(inner, egui::Layout::left_to_right(egui::Align::Center), None);
        // 批量选择时最左边一列复选框
        if self.batch_mode {
            let mut sel = selected;
            if child.checkbox(&mut sel, "").changed() {
                if sel {
                    self.selected.insert(t.id);
                } else {
                    self.selected.remove(&t.id);
                }
            }
            child.add_space(4.0);
        }
        // 文件类型图标（40×40）
        let ext = std::path::Path::new(&t.out)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        draw_file_icon(&mut child, &ext, 40.0);
        child.add_space(8.0);
        // 右边图标按钮的个数（先算出来，中间那列才知道剩多宽）
        let right_icons: &[(&str, &str, CardAction)] = match t.status.as_str() {
            "下载中" => &[
                ("folder", "在文件管理器里定位到文件", CardAction::LocateFile(t.id)),
                ("pause", "暂停", CardAction::Pause(t.id)),
                ("cancel", "取消", CardAction::Cancel(t.id)),
            ],
            "已暂停" => &[
                ("folder", "在文件管理器里定位到文件", CardAction::LocateFile(t.id)),
                ("play", "继续", CardAction::Resume(t.id)),
                ("cancel", "取消", CardAction::Cancel(t.id)),
            ],
            "排队" => &[("cancel", "取消", CardAction::Cancel(t.id))],
            "完成" => &[
                ("folder", "在文件管理器里定位到文件", CardAction::LocateFile(t.id)),
                ("delete", "删除记录", CardAction::Delete(t.id)),
            ],
            "失败" | "已取消" => &[
                ("retry", "重试", CardAction::Retry(t.id)),
                ("delete", "删除记录", CardAction::Delete(t.id)),
            ],
            _ => &[],
        };
        let right_w = right_icons.len() as f32 * 30.0;
        let mid_w = (inner.width() - (if self.batch_mode { 32.0 } else { 0.0 }) - 48.0 - right_w - 8.0)
            .max(80.0);
        // 中间列：文件名（单行省略）+ meta 行 + 2px 进度条
        child.allocate_ui(egui::vec2(mid_w, 56.0), |ui| {
            ui.vertical(|ui| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(task_display_name(t)).strong(),
                    )
                    .truncate(),
                );
                let meta = if t.total > 0 {
                    let mut line = format!(
                        "{:.1}%  {}/{}",
                        t.downloaded as f64 / t.total as f64 * 100.0,
                        human_size(t.downloaded),
                        human_size(t.total),
                    );
                    match t.status.as_str() {
                        "下载中" => line.push_str(&format!("  {}  {}", t.speed, eta_text(t))),
                        "完成" => {
                            line.push_str(&format!("  {}", eta_text(t)));
                            if t.avg_bps > 0.0 {
                                line.push_str(&format!("  平均 {}", fmt_speed(t.avg_bps)));
                            }
                        }
                        "已暂停" | "已取消" | "失败" | "排队" => {
                            line.push_str(&format!("  {}", eta_text(t)));
                        }
                        _ => {}
                    }
                    line
                } else if t.downloaded > 0 {
                    format!("{}  {}", human_size(t.downloaded), t.speed)
                } else if t.status == "失败" && !t.error.is_empty() {
                    t.error.clone()
                } else {
                    eta_text(t)
                };
                ui.add(
                    egui::Label::new(egui::RichText::new(meta).small().color(pal.secondary)).truncate(),
                );
                // 2px 进度条（手画，ProgressBar 太粗）
                let (bar_rect, _) =
                    ui.allocate_exact_size(egui::vec2(ui.available_width(), 2.0), egui::Sense::hover());
                let painter = ui.painter();
                painter.rect_filled(bar_rect, 1.0, pal.track);
                if t.total > 0 {
                    let frac = (t.downloaded as f64 / t.total as f64).clamp(0.0, 1.0);
                    if frac > 0.0 {
                        let fill = egui::Rect::from_min_size(
                            bar_rect.min,
                            egui::vec2(bar_rect.width() * frac as f32, 2.0),
                        );
                        let color = if t.status == "失败" { pal.error } else { pal.accent };
                        painter.rect_filled(fill, 1.0, color);
                    }
                }
            });
        });
        // 右边图标按钮（从右往左加，先加的在最右）
        child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            for (kind, tip, action) in right_icons.iter().rev() {
                if icon_button(ui, kind, tip, &pal, true).clicked() {
                    let a = match action {
                        CardAction::LocateFile(id) => CardAction::LocateFile(*id),
                        CardAction::Pause(id) => CardAction::Pause(*id),
                        CardAction::Resume(id) => CardAction::Resume(*id),
                        CardAction::Retry(id) => CardAction::Retry(*id),
                        CardAction::Cancel(id) => CardAction::Cancel(*id),
                        CardAction::Delete(id) => CardAction::Delete(*id),
                        _ => continue,
                    };
                    actions.push(a);
                }
            }
        });
        // 点卡片空白处：批量模式切换选中，平时单选（描边）；点了图标按钮的不算
        if resp.clicked() && actions.is_empty() {
            if self.batch_mode {
                if selected {
                    self.selected.remove(&t.id);
                } else {
                    self.selected.insert(t.id);
                }
            } else {
                self.selected.clear();
                self.selected.insert(t.id);
            }
        }
        // 双击：已完成 → 在文件管理器里定位；否则 → 详情窗
        if resp.double_clicked() {
            if t.status == "完成" {
                actions.push(CardAction::LocateFile(t.id));
            } else {
                actions.push(CardAction::Detail(t.id));
            }
        }
        // 右键菜单
        resp.context_menu(|ui| {
            let abs = absolute_out(&t.out);
            ui.label(format!("位置：{}", abs.display()));
            if ui.button("详情").clicked() {
                actions.push(CardAction::Detail(t.id));
                ui.close_menu();
            }
            if ui.button("打开文件").clicked() {
                actions.push(CardAction::OpenFile(t.id));
                ui.close_menu();
            }
            if ui.button("打开目录").clicked() {
                actions.push(CardAction::LocateDir(t.id));
                ui.close_menu();
            }
            match t.status.as_str() {
                "下载中" => {
                    if ui.button("暂停").clicked() {
                        actions.push(CardAction::Pause(t.id));
                        ui.close_menu();
                    }
                    if ui.button("取消").clicked() {
                        actions.push(CardAction::Cancel(t.id));
                        ui.close_menu();
                    }
                }
                "已暂停" => {
                    if ui.button("继续").clicked() {
                        actions.push(CardAction::Resume(t.id));
                        ui.close_menu();
                    }
                    if ui.button("取消").clicked() {
                        actions.push(CardAction::Cancel(t.id));
                        ui.close_menu();
                    }
                }
                "失败" | "已取消" => {
                    if ui.button("重试").clicked() {
                        actions.push(CardAction::Retry(t.id));
                        ui.close_menu();
                    }
                }
                _ => {}
            }
            if ui.button("删除").clicked() {
                actions.push(CardAction::Delete(t.id));
                ui.close_menu();
            }
        });
        actions
    }

    /// 创建任务弹窗（主窗口内模态，照 Gopeed 820×620 的样子，egui 里做成 600×540）。
    /// 返回 true = 点了确认（调用方再调 start_download_from_form 建任务）。
    fn show_create_modal(&mut self, ctx: &egui::Context) -> bool {
        let mut confirmed = false;
        let mut pending_logs: Vec<String> = Vec::new();
        let mut open = true;
        // 关闭按钮在弹窗里也要改 open，但 open 已被 .open() 可变借用，
        // 所以用 Cell 传个关闭信号，画完再统一改
        let close = std::cell::Cell::new(false);
        let pal = self.palette();
        egui::Window::new("创建任务")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .fixed_size(egui::vec2(600.0, 540.0))
            .show(ctx, |ui| {
                ui.label("下载链接（每行一个）：");
                ui.add(
                    egui::TextEdit::multiline(&mut self.create_form.urls)
                        .hint_text("直链、m3u8，或 YouTube 等视频页面")
                        .desired_rows(5)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("重命名：");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.create_form.rename)
                            .hint_text("只对单个链接生效，不填用原文件名")
                            .desired_width(f32::INFINITY),
                    );
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("连接数：");
                    ui.add(egui::DragValue::new(&mut self.create_form.threads).range(1..=64));
                    ui.label("目录：");
                    let w = (ui.available_width() - 70.0).max(150.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.create_form.dir).desired_width(w),
                    );
                    if ui.button("浏览…").clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            self.create_form.dir = dir.to_string_lossy().to_string();
                            self.create_form.picked_category = None;
                        }
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("分类：");
                    for name in ["音乐", "视频", "文档", "程序"] {
                        if ui.button(name).clicked() {
                            if let Some(cat) =
                                self.auth.categories.iter().find(|c| c.name == name)
                            {
                                self.create_form.dir = cat.dir.clone();
                            } else if let Some(cat) = yt::default_categories()
                                .into_iter()
                                .find(|c| c.name == name)
                            {
                                self.create_form.dir = cat.dir;
                            }
                            self.create_form.picked_category = None;
                        }
                    }
                    ui.checkbox(&mut self.create_form.save_as_default, "保存为默认下载目录");
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.create_form.direct, "直接下载（跳过解析立即创建）");
                    ui.checkbox(&mut self.create_form.yt_page, "视频页面（yt-dlp 解析）");
                });
                // 解锁策略（视频页面时才有用；直接下载跳过解析，不用解锁）
                if self.create_form.yt_page && !self.create_form.direct {
                    ui.horizontal(|ui| {
                        ui.label("解锁：");
                        let mut strat = self.auth.strategy.clone();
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
                        if strat != self.auth.strategy {
                            self.auth.strategy = strat;
                            self.settings_dirty = true;
                        }
                        if self.auth.strategy == "browser" {
                            let mut b = self.auth.browser.clone();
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
                                .and_then(|p| {
                                    PathBuf::from(p)
                                        .file_name()
                                        .map(|s| s.to_string_lossy().to_string())
                                })
                                .unwrap_or_else(|| "选 cookies.txt…".to_string());
                            if ui.add(egui::Button::new(label)).clicked() {
                                if let Some(p) = rfd::FileDialog::new()
                                    .add_filter("cookies.txt", &["txt"])
                                    .pick_file()
                                {
                                    pending_logs.push(format!(
                                        "已选 cookies.txt：{}（从登录了 YouTube 的浏览器导出）",
                                        p.file_name()
                                            .map(|s| s.to_string_lossy().to_string())
                                            .unwrap_or_default()
                                    ));
                                    self.auth.cookie_file =
                                        Some(p.to_string_lossy().to_string());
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
                        if self.auth.strategy == "file"
                            && self.last_strategy != "file"
                            && self.auth.cookie_file.is_none()
                        {
                            match rfd::FileDialog::new()
                                .add_filter("cookies.txt", &["txt"])
                                .pick_file()
                            {
                                Some(p) => {
                                    pending_logs.push(format!(
                                        "已选 cookies.txt：{}（从登录了 YouTube 的浏览器导出）",
                                        p.file_name()
                                            .map(|s| s.to_string_lossy().to_string())
                                            .unwrap_or_default()
                                    ));
                                    self.auth.cookie_file =
                                        Some(p.to_string_lossy().to_string());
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
                    if self.auth.strategy == "browser"
                        && ["chrome", "edge", "chromium"].contains(&self.auth.browser.as_str())
                    {
                        ui.label("提示：Chrome/Edge/Chromium 的 Cookie 要过系统钥匙串，可能会弹一次授权框，点“允许”。");
                    }
                }
                // 高级折叠
                let mut auth_changed = false;
                egui::CollapsingHeader::new("高级设置")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("限速：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.create_form.limit)
                                    .hint_text("例 2M，不填不限速")
                                    .desired_width(90.0),
                            );
                            ui.label("User-Agent：");
                            if ui
                                .add(
                                    egui::TextEdit::singleline(&mut self.auth.user_agent)
                                        .desired_width(f32::INFINITY),
                                )
                                .changed()
                            {
                                auth_changed = true;
                            }
                        });
                        ui.horizontal(|ui| {
                            if ui
                                .checkbox(&mut self.auth.auto_unzip, "下完自动解压 .zip")
                                .changed()
                            {
                                auth_changed = true;
                            }
                            ui.label("校验和 SHA-256：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.create_form.checksum)
                                    .hint_text("可选，填了就验")
                                    .desired_width(200.0),
                            );
                        });
                    });
                if auth_changed {
                    self.settings_dirty = true;
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if primary_button(ui, "确认", &pal).clicked() {
                            confirmed = true;
                        }
                        if ui.button("取消").clicked() {
                            close.set(true);
                        }
                    });
                });
            });
        for line in pending_logs {
            self.log(line);
        }
        if close.get() {
            open = false;
        }
        if !open {
            self.show_create = false;
        }
        if confirmed {
            if self.create_form.save_as_default {
                self.auth.out_dir = self.create_form.dir.clone();
                self.settings_dirty = true;
            }
            true
        } else {
            false
        }
    }

    /// 任务详情弹窗：文件名、链接、状态、进度、速度、时间、保存路径、错误 + 操作按钮。
    /// 返回点的操作（调用方统一处理）；关窗或点了操作就关详情。
    fn show_detail_modal(&mut self, ctx: &egui::Context, id: usize) -> Option<CardAction> {
        let task = {
            self.tasks
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.id == id)
                .cloned()
        };
        let Some(t) = task else {
            self.detail_task = None;
            return None;
        };
        let mut action: Option<CardAction> = None;
        let mut open = true;
        // 关闭按钮在弹窗里也要改 open，但 open 已被 .open() 可变借用，
        // 所以用 Cell 传个关闭信号，画完再统一改
        let close = std::cell::Cell::new(false);
        egui::Window::new("任务详情")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .fixed_size(egui::vec2(520.0, 380.0))
            .show(ctx, |ui| {
                egui::Grid::new("detail_grid")
                    .num_columns(2)
                    .spacing([10.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("文件名");
                        ui.label(task_display_name(&t));
                        ui.end_row();
                        ui.label("链接");
                        ui.label(egui::RichText::new(&t.url).small().weak());
                        ui.end_row();
                        ui.label("状态");
                        ui.label(&t.status);
                        ui.end_row();
                        ui.label("进度");
                        if t.total > 0 {
                            ui.label(format!(
                                "{}/{}（{:.1}%）",
                                human_size(t.downloaded),
                                human_size(t.total),
                                t.downloaded as f64 / t.total as f64 * 100.0
                            ));
                        } else {
                            ui.label(human_size(t.downloaded));
                        }
                        ui.end_row();
                        ui.label("速度");
                        ui.label(if t.status == "下载中" {
                            t.speed.clone()
                        } else if t.avg_bps > 0.0 {
                            format!("平均 {}", fmt_speed(t.avg_bps))
                        } else {
                            "--".to_string()
                        });
                        ui.end_row();
                        ui.label("时间");
                        ui.label(eta_text(&t));
                        ui.end_row();
                        ui.label("保存到");
                        ui.label(&t.out);
                        ui.end_row();
                        if !t.error.is_empty() {
                            ui.label("错误");
                            ui.colored_label(egui::Color32::RED, &t.error);
                            ui.end_row();
                        }
                    });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    match t.status.as_str() {
                        "下载中" => {
                            if ui.button("暂停").clicked() {
                                action = Some(CardAction::Pause(id));
                            }
                            if ui.button("取消").clicked() {
                                action = Some(CardAction::Cancel(id));
                            }
                        }
                        "已暂停" => {
                            if ui.button("继续").clicked() {
                                action = Some(CardAction::Resume(id));
                            }
                            if ui.button("取消").clicked() {
                                action = Some(CardAction::Cancel(id));
                            }
                        }
                        "失败" | "已取消" => {
                            if ui.button("重试").clicked() {
                                action = Some(CardAction::Retry(id));
                            }
                        }
                        _ => {}
                    }
                    if ui.button("打开目录").clicked() {
                        action = Some(CardAction::LocateDir(id));
                    }
                    if ui.button("删除").clicked() {
                        action = Some(CardAction::Delete(id));
                    }
                    if ui.button("关闭").clicked() {
                        close.set(true);
                    }
                });
            });
        if close.get() {
            open = false;
        }
        if !open || action.is_some() {
            self.detail_task = None;
        }
        action
    }

    /// 下载进度小弹窗：右下角浮着，列出正在下的任务（文件名 + 百分比 + 速度）。
    /// 用户点了关闭，本轮下载不再弹（下完了重置）。
    fn show_progress_popup(&mut self, ctx: &egui::Context) {
        if !self.auth.show_progress_popup || self.progress_popup_hidden {
            return;
        }
        let active: Vec<GuiTask> = {
            let tasks = self.tasks.lock().unwrap();
            tasks
                .iter()
                .filter(|t| t.status == "下载中")
                .cloned()
                .collect()
        };
        if active.is_empty() {
            return;
        }
        let mut open = true;
        egui::Window::new("下载进度")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-12.0, -12.0))
            .show(ctx, |ui| {
                for t in &active {
                    ui.horizontal(|ui| {
                        let pct = if t.total > 0 {
                            t.downloaded as f64 / t.total as f64 * 100.0
                        } else {
                            0.0
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(task_display_name(t)).small(),
                            )
                            .truncate(),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.small(format!("{:.0}% {}", pct, t.speed));
                        });
                    });
                }
            });
        if !open {
            self.progress_popup_hidden = true;
        }
    }
}

/// 左 rail 的入口按钮：78×58，图标 + 小字；激活态有底色 + 左侧竖线
fn rail_button(ui: &mut egui::Ui, pal: &Palette, kind: &str, label: &str, active: bool) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 58.0), egui::Sense::click());
    let painter = ui.painter();
    if active {
        painter.rect_filled(rect, 8.0, pal.item_active);
        painter.rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
            1.5,
            pal.accent,
        );
    } else if resp.hovered() {
        painter.rect_filled(rect, 8.0, pal.card_hover);
    }
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.center().x, rect.min.y + 20.0),
        egui::vec2(22.0, 22.0),
    );
    draw_glyph(
        painter,
        icon_rect,
        kind,
        if active { pal.text } else { pal.secondary },
    );
    painter.text(
        egui::pos2(rect.center().x, rect.min.y + 46.0),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::new(11.0, egui::FontFamily::Proportional),
        if active { pal.text } else { pal.secondary },
    );
    resp.clicked()
}

/// 筛选栏的一行：名字 + 数量角标；激活态有底色 + 左侧竖线
fn filter_row(ui: &mut egui::Ui, pal: &Palette, label: &str, count: usize, active: bool) -> bool {
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 40.0), egui::Sense::click());
    let painter = ui.painter();
    if active {
        painter.rect_filled(rect, 8.0, pal.item_active);
        painter.rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
            1.5,
            pal.accent,
        );
    } else if resp.hovered() {
        painter.rect_filled(rect, 8.0, pal.card_hover);
    }
    painter.text(
        rect.min + egui::vec2(12.0, rect.height() / 2.0),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::new(14.0, egui::FontFamily::Proportional),
        if active { pal.text } else { pal.secondary },
    );
    let count_str = count.to_string();
    let bw = count_str.len() as f32 * 7.0 + 14.0;
    let badge = egui::Rect::from_min_size(
        egui::pos2(rect.max.x - bw - 10.0, rect.center().y - 10.0),
        egui::vec2(bw, 20.0),
    );
    painter.rect_filled(badge, 10.0, pal.surface);
    painter.text(
        badge.center(),
        egui::Align2::CENTER_CENTER,
        count_str,
        egui::FontId::new(12.0, egui::FontFamily::Proportional),
        pal.secondary,
    );
    resp.clicked()
}

impl DownloaderApp {
    /// 卡片操作统一处理（卡片、详情窗、右键菜单都走这里）
    fn apply_card_action(&mut self, a: CardAction) {
        match a {
            CardAction::LocateFile(id) => {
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
            CardAction::LocateDir(id) => {
                let abs = self
                    .tasks
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| absolute_out(&t.out));
                if let Some(abs) = abs {
                    let dir = abs
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or(abs);
                    open_path(&dir);
                }
            }
            CardAction::OpenFile(id) => {
                let abs = self
                    .tasks
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| absolute_out(&t.out));
                if let Some(abs) = abs {
                    if abs.exists() {
                        open_path(&abs);
                    }
                }
            }
            CardAction::Pause(id) => self.pause_task(id),
            CardAction::Resume(id) => self.resume_task(id),
            CardAction::Retry(id) => self.retry_task(id),
            CardAction::Cancel(id) => self.cancel_task(id),
            CardAction::Delete(id) => self.delete_task(id),
            CardAction::Detail(id) => self.detail_task = Some(id),
        }
    }

    /// 任务页内容区：48px 顶栏（搜索 + 创建任务 + 全部暂停/继续 + 批量选择）+ 任务列表
    fn tasks_page(&mut self, ui: &mut egui::Ui, pal: Palette) {
        // 顶栏
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 48.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                let w = (ui.available_width() - 260.0).max(120.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text("搜索文件名…")
                        .desired_width(w),
                );
                if primary_button(ui, "创建任务", &pal).clicked() {
                    self.create_form = CreateForm::fresh(&self.auth);
                    self.show_create = true;
                }
                // 全部暂停/继续：没东西可停/可续就灰掉（之前一直亮着，点了没反应，看着像坏了）。
                let (can_pause, can_resume) = {
                    let t = self.tasks.lock().unwrap();
                    (
                        t.iter().any(|t| {
                            !t.sniffed
                                && matches!(t.status.as_str(), "下载中" | "排队")
                        }),
                        t.iter()
                            .any(|t| !t.sniffed && t.status == "已暂停"),
                    )
                };
                if icon_button(ui, "pause", "全部暂停", &pal, can_pause).clicked() {
                    self.pause_all();
                }
                if icon_button(ui, "play", "全部继续", &pal, can_resume).clicked() {
                    self.resume_all();
                }
                if ui
                    .button(if self.batch_mode { "完成选择" } else { "批量选择" })
                    .clicked()
                {
                    self.batch_mode = !self.batch_mode;
                    if !self.batch_mode {
                        self.selected.clear();
                    }
                }
            },
        );
        // 在线更新的弹窗 / 进度（有新版本、下载中、编译中、失败时才显示）
        self.show_update_panel(ui);
        // 任务列表先算出来：批量操作条的全选要用同一份筛选结果
        let tasks = self.tasks.lock().unwrap().clone();
        let filtered: Vec<&GuiTask> = tasks
            .iter()
            .filter(|t| {
                let f = match self.filter {
                    Filter::Downloading => {
                        matches!(t.status.as_str(), "排队" | "下载中" | "已暂停")
                    }
                    Filter::Done => t.status == "完成",
                    Filter::Failed => matches!(t.status.as_str(), "失败" | "已取消"),
                };
                if !f {
                    return false;
                }
                if self.search.trim().is_empty() {
                    return true;
                }
                let q = self.search.trim().to_lowercase();
                task_display_name(t).to_lowercase().contains(&q)
                    || t.url.to_lowercase().contains(&q)
            })
            .collect();
        // 批量操作条：批量模式一开就出现（之前要先选一个任务才出现，全选没地方点）
        if self.batch_mode {
            ui.horizontal(|ui| {
                // 全选：当前筛选出的任务全选了就打勾，点一下全选/全不选；没任务时灰掉
                let all = !filtered.is_empty()
                    && filtered.iter().all(|t| self.selected.contains(&t.id));
                let mut checked = all;
                let resp = ui.add_enabled(
                    !filtered.is_empty(),
                    egui::Checkbox::new(&mut checked, "全选"),
                );
                if resp.changed() {
                    if checked {
                        for t in &filtered {
                            self.selected.insert(t.id);
                        }
                    } else {
                        for t in &filtered {
                            self.selected.remove(&t.id);
                        }
                    }
                }
                ui.label(format!("已选 {} 个", self.selected.len()));
                if ui
                    .add_enabled(!self.selected.is_empty(), egui::Button::new("删除所选"))
                    .clicked()
                {
                    let ids: Vec<usize> = self.selected.iter().copied().collect();
                    for id in ids {
                        self.delete_task(id);
                    }
                }
                if ui
                    .add_enabled(!self.selected.is_empty(), egui::Button::new("取消选择"))
                    .clicked()
                {
                    self.selected.clear();
                }
            });
        }
        // 已完成页：清空已完成（原有功能保留）
        if self.filter == Filter::Done {
            let done = {
                let tasks = self.tasks.lock().unwrap();
                tasks.iter().filter(|t| t.status == "完成").count()
            };
            if done > 0 {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("清空已完成").clicked() {
                            let mut tasks = self.tasks.lock().unwrap();
                            tasks.retain(|t| t.status != "完成");
                        }
                    });
                });
            }
        }
        ui.separator();
        // 任务列表（筛选结果上面已经算好了）
        egui::ScrollArea::vertical().show(ui, |ui| {
            if filtered.is_empty() {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    ui.weak(match self.filter {
                        Filter::Downloading => "还没有下载中的任务。点“创建任务”开始下载。",
                        Filter::Done => "还没有已完成的任务。",
                        Filter::Failed => "没有失败的任务。",
                    });
                });
                return;
            }
            let mut actions: Vec<CardAction> = Vec::new();
            for t in &filtered {
                actions.extend(self.task_card(ui, t, pal));
                ui.add_space(6.0);
            }
            for a in actions {
                self.apply_card_action(a);
            }
        });
    }

    /// 扩展页（第一批：保留原有样子，不重建）：嗅探服务状态 + 浏览器安装入口
    fn extensions_page(&mut self, ui: &mut egui::Ui, pal: Palette) {
        ui.heading("扩展");
        ui.add_space(8.0);
        egui::Frame::new()
            .fill(pal.card)
            .stroke(egui::Stroke::new(1.0, pal.border))
            .corner_radius(8.0)
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.label(egui::RichText::new("浏览器扩展嗅探").strong());
                ui.label("扩展抓到正在播放的视频后，会自动出现在任务列表里。");
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let serve_ok = *self.serve_ok.lock().unwrap();
                    let serve_local = *self.serve_local.lock().unwrap();
                    if serve_ok {
                        ui.label("嗅探服务已连接（127.0.0.1:8472）");
                    } else {
                        if ui
                            .add_enabled(!serve_local, egui::Button::new("启动嗅探服务"))
                            .clicked()
                        {
                            self.start_serve();
                        }
                        if serve_local {
                            ui.label("嗅探服务启动中…（端口 8472，关窗口即停）");
                        } else {
                            ui.label("嗅探服务未启动（要抓浏览器视频，先点启动）");
                        }
                    }
                    if ui
                        .checkbox(&mut self.serve_autostart, "打开就启动嗅探")
                        .changed()
                    {
                        self.settings_dirty = true;
                    }
                });
            });
        ui.add_space(8.0);
        egui::Frame::new()
            .fill(pal.card)
            .stroke(egui::Stroke::new(1.0, pal.border))
            .corner_radius(8.0)
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.label(egui::RichText::new("安装浏览器扩展").strong());
                ui.horizontal(|ui| {
                    ui.label("浏览器：");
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
                });
                ui.label("点一下打开扩展页和文件夹，浏览器不让程序静默装扩展，装好一次就行。");
                ui.add_space(4.0);
                ui.label("怎么用：1. 点“安装扩展”按提示装到浏览器；2. 打开视频页面播一下；3. 抓到的视频自动出现在任务列表里。");
            });
    }

    /// 设置页（第一批：保留原有设置项，不做三段式重建；只加两行最小主题切换，
    /// 让亮/暗切换能用——完整重做等第二批用户定风格再做）
    fn settings_page(&mut self, ui: &mut egui::Ui, _pal: Palette) {
        ui.heading("设置");
        ui.add_space(8.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.strong("下载");
            ui.horizontal(|ui| {
                ui.label("保存到：");
                let w = (ui.available_width() - 80.0).max(200.0);
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.auth.out_dir)
                            .hint_text("不填存当前目录")
                            .desired_width(w),
                    )
                    .changed()
                {
                    self.settings_dirty = true;
                }
                if ui.button("浏览…").clicked() {
                    if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                        self.auth.out_dir = dir.to_string_lossy().to_string();
                        self.settings_dirty = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("连接数：");
                if ui
                    .add(egui::Slider::new(&mut self.auth.threads, 1..=32))
                    .changed()
                {
                    self.settings_dirty = true;
                }
                ui.label("新任务默认连接数（创建任务里每任务可改）。");
            });
            if ui
                .checkbox(&mut self.auth.yt_page, "新任务默认按视频页面（yt-dlp 解析）")
                .changed()
            {
                self.settings_dirty = true;
            }
            // 解锁方式（韬侠的 Cookie 策略）：设一次就存下来，下次打开不用再选。
            // 只有新任务默认按视频页面才有用；浏览器要先登录 YouTube。
            ui.horizontal(|ui| {
                ui.label("解锁：");
                let mut strat = self.auth.strategy.clone();
                ui.add_enabled_ui(self.auth.yt_page, |ui| {
                    egui::ComboBox::from_id_salt("cookie_strategy_settings")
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
                    ui.add_enabled_ui(self.auth.yt_page, |ui| {
                        egui::ComboBox::from_id_salt("auth_browser_settings")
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
                        .and_then(|p| {
                            PathBuf::from(p)
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                        })
                        .unwrap_or_else(|| "选 cookies.txt…".to_string());
                    if ui
                        .add_enabled(self.auth.yt_page, egui::Button::new(label))
                        .clicked()
                    {
                        if let Some(p) = rfd::FileDialog::new()
                            .add_filter("cookies.txt", &["txt"])
                            .pick_file()
                        {
                            self.log(format!(
                                "已选 cookies.txt：{}（从登录了 YouTube 的浏览器导出）",
                                p.file_name()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_default()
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
                if self.auth.strategy == "file"
                    && self.last_strategy != "file"
                    && self.auth.cookie_file.is_none()
                {
                    match rfd::FileDialog::new()
                        .add_filter("cookies.txt", &["txt"])
                        .pick_file()
                    {
                        Some(p) => {
                            self.log(format!(
                                "已选 cookies.txt：{}（从登录了 YouTube 的浏览器导出）",
                                p.file_name()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_default()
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
            if ui
                .checkbox(&mut self.serve_autostart, "打开就启动嗅探服务")
                .changed()
            {
                self.settings_dirty = true;
            }
            if ui
                .checkbox(&mut self.auth.auto_check_update, "启动时检查更新")
                .changed()
            {
                self.settings_dirty = true;
            }
            ui.separator();
            // 外观：第一批只放最小的主题切换（完整重做等第二批）
            ui.strong("外观");
            ui.horizontal(|ui| {
                ui.label("主题：");
                let mut theme = self.auth.theme.clone();
                egui::ComboBox::from_id_salt("theme")
                    .selected_text(match theme.as_str() {
                        "light" => "明亮",
                        "dark" => "暗黑",
                        _ => "跟随系统",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut theme, "follow".to_string(), "跟随系统");
                        ui.selectable_value(&mut theme, "light".to_string(), "明亮");
                        ui.selectable_value(&mut theme, "dark".to_string(), "暗黑");
                    });
                if theme != self.auth.theme {
                    self.auth.theme = theme;
                    self.settings_dirty = true;
                }
                ui.label("主题色：");
                let dark_now = self.theme_key().0;
                for (i, (name, light, dark_c)) in THEME_COLORS.iter().enumerate() {
                    let (r, g, b) = if dark_now { *dark_c } else { *light };
                    let (rect, resp) =
                        ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::click());
                    let painter = ui.painter();
                    painter.circle_filled(rect.center(), 9.0, egui::Color32::from_rgb(r, g, b));
                    if self.auth.theme_color == i {
                        painter.circle_stroke(
                            rect.center(),
                            11.0,
                            egui::Stroke::new(2.0, self.palette().text),
                        );
                    }
                    if resp.clicked() {
                        self.auth.theme_color = i;
                        self.settings_dirty = true;
                    }
                    resp.on_hover_text(*name);
                }
            });
            ui.separator();
            ui.strong("关于");
            ui.horizontal(|ui| {
                ui.label(format!("HapRDL {}", update::current_version()));
                if ui.button("检查更新").clicked() {
                    self.update_state.check_now(Duration::ZERO);
                    self.log("正在检查更新…".to_string());
                }
                if ui.button("版本信息").clicked() {
                    self.show_version_info = true;
                }
            });
            ui.hyperlink_to(
                "github.com/dardiao/HapRDL",
                "https://github.com/dardiao/HapRDL",
            );
            self.show_update_panel(ui);
            ui.separator();
            ui.strong("日志");
            egui::ScrollArea::vertical()
                .max_height(160.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    let log = self.log.lock().unwrap().clone();
                    for line in log.iter().rev().take(50).rev() {
                        ui.label(egui::RichText::new(line).small());
                    }
                });
        });
    }
}

impl eframe::App for DownloaderApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 主题（暗/亮 + 主题色）变了就重建整套 Visuals
        self.apply_theme_if_needed(ctx);
        // 排队泵 + 失败自动重试（有空位就拉任务；失败超 10 秒自动重试）
        self.pump_queued();
        self.pump_auto_retry();
        // 有下载在跑就每 200ms 重画一次（进度条/速度要动）
        let busy = {
            let tasks = self.tasks.lock().unwrap();
            tasks
                .iter()
                .any(|t| t.status == "下载中" || t.status == "排队")
        };
        if busy {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        // 在线更新：轮询后台检查/下载/编译的结果；启动 4 秒后自动查一次，之后每 6 小时查一次
        self.update_state.poll();
        self.update_state
            .maybe_periodic_check(self.auth.auto_check_update);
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
        // 版本信息弹窗
        self.show_version_info_window(ctx);
        // 创建任务弹窗
        if self.show_create && self.show_create_modal(ctx) {
            self.start_download_from_form();
        }
        // 任务详情弹窗
        if let Some(id) = self.detail_task {
            if let Some(a) = self.show_detail_modal(ctx, id) {
                self.apply_card_action(a);
            }
        }
        // 下载进度小弹窗（右下角）
        self.show_progress_popup(ctx);
        // 没下载在跑了，进度弹窗的“已关闭”重置，下次下载再弹
        if !busy {
            self.progress_popup_hidden = false;
        }
        let pal = self.palette();
        // 左 rail：78px（logo + 任务/扩展/设置三个入口）
        egui::SidePanel::left("rail")
            .exact_width(78.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(pal.rail))
            .show(ctx, |ui| {
                ui.add_space(10.0);
                // logo（assets/icon-256.png 解出来的纹理；解不开就画个 H）
                if let Some(tex) = &self.logo {
                    ui.vertical_centered(|ui| {
                        ui.add(egui::Image::new((tex.id(), egui::vec2(44.0, 44.0))));
                    });
                } else {
                    ui.vertical_centered(|ui| {
                        ui.label(egui::RichText::new("H").size(28.0).strong());
                    });
                }
                ui.add_space(12.0);
                if rail_button(ui, &pal, "list", "任务", self.page == Page::Tasks) {
                    self.page = Page::Tasks;
                }
                ui.add_space(4.0);
                if rail_button(ui, &pal, "puzzle", "扩展", self.page == Page::Extensions) {
                    self.page = Page::Extensions;
                }
                ui.add_space(4.0);
                if rail_button(ui, &pal, "gear", "设置", self.page == Page::Settings) {
                    self.page = Page::Settings;
                }
                let rest = (ui.available_height() - 20.0).max(0.0);
                ui.add_space(rest);
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new(update::current_version())
                            .small()
                            .color(pal.muted),
                    );
                });
            });
        // 中间筛选栏：192px（只在任务页；“任务”标题 + 三项带数量角标 + 底部速度表）
        if self.page == Page::Tasks {
            egui::SidePanel::left("filters")
                .exact_width(192.0)
                .resizable(false)
                .frame(
                    egui::Frame::new()
                        .fill(pal.side)
                        .inner_margin(egui::Margin::same(10)),
                )
                .show(ctx, |ui| {
                    ui.heading("任务");
                    ui.add_space(8.0);
                    let (n_down, n_done, n_failed, total_speed) = {
                        let tasks = self.tasks.lock().unwrap();
                        let n_down = tasks
                            .iter()
                            .filter(|t| {
                                matches!(t.status.as_str(), "排队" | "下载中" | "已暂停")
                            })
                            .count();
                        let n_done =
                            tasks.iter().filter(|t| t.status == "完成").count();
                        let n_failed = tasks
                            .iter()
                            .filter(|t| matches!(t.status.as_str(), "失败" | "已取消"))
                            .count();
                        let total_speed: f64 = tasks
                            .iter()
                            .filter(|t| t.status == "下载中")
                            .map(|t| t.speed_bps)
                            .sum();
                        (n_down, n_done, n_failed, total_speed)
                    };
                    if filter_row(ui, &pal, "下载中", n_down, self.filter == Filter::Downloading)
                    {
                        self.filter = Filter::Downloading;
                    }
                    ui.add_space(4.0);
                    if filter_row(ui, &pal, "已完成", n_done, self.filter == Filter::Done) {
                        self.filter = Filter::Done;
                    }
                    ui.add_space(4.0);
                    if filter_row(ui, &pal, "失败", n_failed, self.filter == Filter::Failed) {
                        self.filter = Filter::Failed;
                    }
                    // 底部速度汇总卡
                    let rest = (ui.available_height() - 150.0).max(0.0);
                    ui.add_space(rest);
                    egui::Frame::new()
                        .fill(pal.card)
                        .stroke(egui::Stroke::new(1.0, pal.border))
                        .corner_radius(8.0)
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            draw_speed_gauge(ui, &pal, total_speed, n_down, n_done);
                        });
                });
        }
        // 右侧内容区
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(pal.bg)
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ctx, |ui| match self.page {
                Page::Tasks => self.tasks_page(ui, pal),
                Page::Extensions => self.extensions_page(ui, pal),
                Page::Settings => self.settings_page(ui, pal),
            });
        // 设置改了就存回 ~/.haprdl/settings.json（只在改了的那帧写一次）
        self.save_settings_if_dirty();
        // 任务列表变了就存回 ~/.haprdl/gui_tasks.json（最多 2 秒写一次）
        self.maybe_save_gui_tasks();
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

/// 小图标按钮：在按钮里画一个文件夹（内嵌字体没有这个符号，画出来最稳）。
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
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    }
}

/// 在系统文件管理器里定位文件：macOS 访达选中、Windows 资源管理器选中、Linux 打开所在文件夹
fn reveal_in_file_manager(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg("/select,")
            .arg(path)
            .spawn();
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

/// 左 rail 的 logo：解 assets/icon-256.png 当 egui 纹理；解不开就返回 None（界面画个 H 代替）
fn load_logo_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let bytes = include_bytes!("../assets/icon-256.png");
    let decoder = png::Decoder::new(&bytes[..]);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    reader.next_frame(&mut buf).ok()?;
    let info = reader.info();
    let (w, h) = (info.width as usize, info.height as usize);
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(w * h * 4);
            for px in buf.chunks_exact(3) {
                out.extend_from_slice(px);
                out.push(255);
            }
            out
        }
        _ => return None,
    };
    let image = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
    Some(ctx.load_texture("logo", image, egui::TextureOptions::default()))
}

pub fn run_gui() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1024.0, 768.0])
            .with_min_inner_size([900.0, 600.0])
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
