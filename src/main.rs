//! haprdl — HapRDL 下载器 CLI（V1.2）
//!
//! 直接下载（兼容 V1/V1.1）：
//!   haprdl <URL> [-o 输出文件] [-t 线程数] [--limit 限速]
//!   haprdl https://example.com/file.zip -o file.zip -t 16 --limit 5M
//!
//! 任务队列：
//!   haprdl add <URL> [-o 输出] [-t 线程] [--limit 限速]   # 只加队，不下载
//!   haprdl list                                            # 看队列
//!   haprdl start [--dest-dir 目录] [--limit 限速]          # 按顺序下完，失败不堵队
//!   haprdl remove <id>                                     # 删任务（不删已下好的文件）
//!   haprdl clear                                           # 清空队列
//!
//! 暂停 = Ctrl+C：当前任务的 .part/.json 还在，下次 `haprdl start` 从断点续传。
//! 分类：add 时按扩展名分类（video/music/program/archive/document/image/other），
//! 没有显式 -o 的任务，`start` 时会存进 <dest-dir>/<分类>/ 文件名。

mod engine;
mod gui;
mod hf;
mod limiter;
mod progress;
mod queue;
mod serve;
mod stream;
mod update;
mod yt;

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use queue::{classify, filename_from_url, resolve_output, Task, TaskStatus};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Parser, Debug)]
#[command(name = "haprdl", version, about = "HapRDL：限速 + 任务队列 + 分类归档")]
#[command(args_conflicts_with_subcommands = true)]
struct Args {
    /// 直接下载的链接（和子命令二选一）
    url: Option<String>,
    /// 输出文件，不填则用链接最后一段文件名
    #[arg(short, long)]
    output: Option<PathBuf>,
    /// 线程数，默认 8，上限 64（服务器不支持 Range 时自动退化成 1）
    #[arg(short, long, default_value_t = 8)]
    threads: usize,
    /// 限速，例：500K、1M、5MB（全局，多线程加起来不超过这个数）
    #[arg(long)]
    limit: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum HfCommand {
    /// 列仓库文件（大小 + LFS SHA256）
    List {
        /// 仓库，例 Qwen/Qwen2.5-0.5B
        repo: String,
        #[arg(long, default_value = "main")]
        revision: String,
    },
    /// 下一个文件，下完自动验 SHA256
    Get {
        repo: String,
        /// 仓库里的路径，例 model.safetensors
        file: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(short, long, default_value_t = 8)]
        threads: usize,
        #[arg(long)]
        limit: Option<String>,
        #[arg(long, default_value = "main")]
        revision: String,
    },
    /// 批量下（--include 过滤，例 safetensors；不填全下）
    All {
        repo: String,
        /// 输出目录，不填用仓库名
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        include: Option<String>,
        #[arg(long, default_value = "main")]
        revision: String,
        #[arg(short, long, default_value_t = 8)]
        threads: usize,
        #[arg(long)]
        limit: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum Command {
    /// 加进队列，只加不下载
    Add {
        url: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(short, long, default_value_t = 8)]
        threads: usize,
        #[arg(long)]
        limit: Option<String>,
    },
    /// 列出队列里的任务
    List,
    /// 按顺序下载队列里的任务，失败不堵队，中断后重跑从断点续传
    Start {
        /// 没有显式 -o 的任务存到哪里，默认当前目录；下面按分类建子目录
        #[arg(long, default_value = ".")]
        dest_dir: PathBuf,
        /// 覆盖所有任务的限速（不填就用各任务自己的限速）
        #[arg(long)]
        limit: Option<String>,
    },
    /// 从队列删一个任务（不删已下好的文件）
    Remove {
        id: String,
    },
    /// 清空队列（不删已下好的文件）
    Clear,
    /// HuggingFace 大模型：查文件、下单个文件、批量下
    Hf {
        #[command(subcommand)]
        cmd: HfCommand,
    },
    /// 打开图形界面（egui 下载管理器）
    Gui,
    /// 启动本地嗅探服务（127.0.0.1:8472，浏览器扩展用）
    Serve {
        #[arg(long, default_value_t = 8472)]
        port: u16,
    },
    /// 用 yt-dlp 解析页面后下载视频
    Yt {
        url: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(short, long, default_value_t = 8)]
        threads: usize,
        #[arg(long)]
        limit: Option<String>,
        /// 最高清晰度（短边），默认 1080；0 为不设限，拿最高
        #[arg(long, default_value_t = 1080)]
        quality: u32,
        /// 用指定浏览器的登录 Cookie 解析：firefox / chromium / edge / chrome（浏览器要先登录 YouTube）
        #[arg(long, value_name = "BROWSER")]
        cookies_from_browser: Option<String>,
        /// 用导出的 cookies.txt 文件解析（从登录了 YouTube 的浏览器里导出；和 --cookies-from-browser 同时给时用这个）
        #[arg(long, value_name = "FILE")]
        cookies: Option<PathBuf>,
    },
    /// 检查并安装新版本（在线更新：查 main 分支版本 → 下 main.zip → 编译 → 替换 → 重启）
    Update {
        /// 只检查不更新
        #[arg(long)]
        check: bool,
    },
    /// 下载流媒体：HLS (.m3u8) 或 DASH (.mpd)，并发拉分片后合并成 MP4
    Stream {
        url: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(short, long, default_value_t = 8)]
        threads: usize,
        #[arg(long)]
        limit: Option<String>,
        /// 最高清晰度（短边），例 720；不填选最高
        #[arg(long)]
        quality: Option<u32>,
    },
}

use progress::{fmt_speed, human_size};
use limiter::make_limiter;
use limiter::parse_limit;

async fn run_download(url: &str, out: &PathBuf, threads: usize, limit: &Option<String>) -> Result<PathBuf> {
    // HF 链接：默认线程 8→16（大模型文件大）；有 HF_TOKEN 就带上（私有/受限模型）
    let threads = if hf::is_hf_url(url) && threads == 8 {
        println!("HF 模式：线程 8→16（大文件默认多线程）");
        16
    } else {
        threads
    };
    let auth = if hf::is_hf_url(url) { hf::token() } else { None };
    println!("下载：{}", url);
    println!("保存：{}  线程：{}", out.display(), threads);
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let (lim, refill) = make_limiter(limit)?;
    let (pb, cb) = progress::new_progress_bar();
    let start = Instant::now();

    let res = engine::download(url, out, threads, cb, lim, auth.as_deref(), None, None).await;
    if let Some(h) = refill {
        h.abort();
    }
    match res {
        Ok(p) => {
            if p != *out {
                println!("按文件类型补了后缀：{} → {}", out.display(), p.display());
            }
            pb.finish_with_message("完成");
            let elapsed = start.elapsed();
            let size = std::fs::metadata(&p)
                .with_context(|| format!("读不到输出文件 {}", p.display()))?
                .len();
            println!(
                "完成：{}  {}  用时 {:?}  平均 {}",
                p.display(),
                human_size(size),
                elapsed,
                fmt_speed(size as f64 / elapsed.as_secs_f64().max(0.01))
            );
            Ok(p)
        }
        Err(e) => {
            pb.abandon_with_message(format!("失败：{}", e));
            eprintln!("下载失败：{:?}", e);
            eprintln!("提示：.part 和 .json 状态还在，重跑同一条命令会自动断点续传。");
            Err(e)
        }
    }
}

async fn run_stream(url: &str, out: &PathBuf, threads: usize, limit: &Option<String>, quality: Option<u32>) -> Result<PathBuf> {
    println!("流媒体：{}", url);
    println!("保存：{}  线程：{}  清晰度：{}", out.display(), threads, quality.map(|q| format!("≤{}p（短边）", q)).unwrap_or_else(|| "最高".to_string()));
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let (lim, refill) = make_limiter(limit)?;
    let (pb, cb) = progress::new_stream_bar();
    let start = Instant::now();
    let res = stream::download_stream(url, out, threads, quality, lim, cb, None, None).await;
    if let Some(h) = refill {
        h.abort();
    }
    match res {
        Ok(p) => {
            pb.finish_with_message("完成");
            let elapsed = start.elapsed();
            let size = std::fs::metadata(&p)
                .with_context(|| format!("读不到输出文件 {}", p.display()))?
                .len();
            println!(
                "完成：{}  {}  用时 {:?}  平均 {}",
                p.display(),
                human_size(size),
                elapsed,
                fmt_speed(size as f64 / elapsed.as_secs_f64().max(0.01))
            );
            Ok(p)
        }
        Err(e) => {
            pb.abandon_with_message(format!("失败：{}", e));
            eprintln!("下载失败：{:?}", e);
            eprintln!("提示：流媒体没有断点续传，分片在临时目录里（见上方路径），重跑会重新下。");
            Err(e)
        }
    }
}

fn cmd_add(url: String, output: Option<PathBuf>, threads: usize, limit: Option<String>) -> Result<()> {
    if let Some(l) = &limit {
        parse_limit(l)?; // 先校验格式，别等 start 才报错
    }
    let mut tasks = queue::load();
    let task = Task {
        id: queue::new_id(),
        category: classify(&url),
        url,
        output,
        threads,
        limit,
        status: TaskStatus::Queued,
        error: None,
        added_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    println!(
        "已加入队列：[{}] {}（{}）{}",
        task.id,
        task.url,
        task.category,
        task.output
            .as_ref()
            .map(|o| format!(" → {}", o.display()))
            .unwrap_or_default()
    );
    tasks.push(task);
    queue::save(&tasks)?;
    println!("队列现在有 {} 个任务，跑 `haprdl start` 开始下载。", tasks.len());
    Ok(())
}

fn cmd_list() -> Result<()> {
    let tasks = queue::load();
    if tasks.is_empty() {
        println!("队列是空的。`haprdl add <URL>` 加一个。");
        return Ok(());
    }
    println!("队列（{} 个，存在 {}）：", tasks.len(), queue::store_path().display());
    for t in &tasks {
        // 进度：先读同名 .json 断点状态；已完成的任务 .json 已删，改读成品文件大小
        let out = resolve_output(t, &PathBuf::from("."));
        let progress = engine::TaskState::load(&out)
            .map(|s| {
                if s.total > 0 {
                    format!("{}/{}（{:.0}%）", human_size(s.downloaded()), human_size(s.total), s.downloaded() as f64 / s.total as f64 * 100.0)
                } else {
                    "未知大小".to_string()
                }
            })
            .or_else(|| {
                std::fs::metadata(&out)
                    .ok()
                    .map(|m| human_size(m.len()))
            })
            .unwrap_or_else(|| "—".to_string());
        println!(
            "[{}] {:<6} {:<9} {:<20} {}  → {}",
            t.id,
            t.status.label(),
            t.category,
            progress,
            t.url,
            out.display()
        );
        if let Some(e) = &t.error {
            println!("      上次失败原因：{}", e);
        }
    }
    Ok(())
}

async fn cmd_start(dest_dir: PathBuf, limit_override: Option<String>) -> Result<()> {
    if let Some(l) = &limit_override {
        parse_limit(l)?;
    }
    let mut tasks = queue::load();
    let queued: Vec<usize> = tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.status == TaskStatus::Queued)
        .map(|(i, _)| i)
        .collect();
    if queued.is_empty() {
        println!("没有排队中的任务。`haprdl add <URL>` 先加一个，或 `haprdl list` 看看。");
        return Ok(());
    }
    let total_queued = queued.len();
    println!("开始下载队列：{} 个任务。", total_queued);
    let mut done = 0;
    let mut failed = 0;
    for idx in queued {
        let task = tasks[idx].clone();
        tasks[idx].status = TaskStatus::Downloading;
        tasks[idx].error = None;
        queue::save(&tasks)?;
        let out = resolve_output(&task, &dest_dir);
        // 把实际落盘路径写回任务，下次 `haprdl list` 才能找到文件、显示大小；
        // 显式 -o 的任务解析出来就是原路径，不变。
        tasks[idx].output = Some(out.clone());
        queue::save(&tasks)?;
        let limit = limit_override.clone().or(task.limit.clone());
        println!("\n[{}/{}] [{}] {}", done + failed + 1, total_queued, task.id, task.url);
        match run_download(&task.url, &out, task.threads, &limit).await {
            Ok(_) => {
                tasks[idx].status = TaskStatus::Done;
                done += 1;
            }
            Err(e) => {
                tasks[idx].status = TaskStatus::Failed;
                tasks[idx].error = Some(format!("{}", e));
                failed += 1;
                eprintln!("[{}] 失败，已跳过，继续下一个：{}", task.id, e);
            }
        }
        queue::save(&tasks)?;
    }
    println!("\n队列完成：成功 {} 个，失败 {} 个。", done, failed);
    if failed > 0 {
        println!("失败的任务还在队列里，修好后跑 `haprdl start` 会只重下失败的（已完成的不会重下）。");
    }
    Ok(())
}

/// 不带参数时打开 GUI：双击 haprdl.exe 就进图形界面，不用再敲 `haprdl.exe gui`。
/// Windows 上它是控制台程序，双击会留一个黑框：改成脱离控制台另起一个
/// `haprdl gui` 子进程，自己马上退出，黑框一闪就没了；其它平台直接在
/// 当前进程里开 GUI。子进程起不来就退回当前进程开 GUI。
fn launch_gui_no_console() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：子进程不建控制台窗口。
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        if let Ok(exe) = std::env::current_exe() {
            if std::process::Command::new(exe)
                .arg("gui")
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .is_ok()
            {
                return;
            }
        }
        // 起子进程失败：退回当前进程开 GUI（会留黑框，但至少能用）。
    }
    if let Err(e) = gui::run_gui() {
        eprintln!("打开图形界面失败：{:?}", e);
        std::process::exit(1);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // 数据目录改名：老 ~/.rdl 第一次运行时搬到 ~/.haprdl（设置和任务都在里面）
    yt::migrate_legacy_data_dir();
    let args = Args::parse();
    match args.command {
        Some(Command::Add { url, output, threads, limit }) => cmd_add(url, output, threads, limit),
        Some(Command::List) => cmd_list(),
        Some(Command::Start { dest_dir, limit }) => cmd_start(dest_dir, limit).await,
        Some(Command::Remove { id }) => {
            let mut tasks = queue::load();
            let before = tasks.len();
            tasks.retain(|t| t.id != id);
            if tasks.len() == before {
                println!("队列里没有 id 为 {} 的任务，`haprdl list` 看看。", id);
            } else {
                queue::save(&tasks)?;
                println!("已删除任务 {}（已下好的文件没动）。", id);
            }
            Ok(())
        }
        Some(Command::Clear) => {
            let tasks = queue::load();
            queue::save(&[])?;
            println!("已清空队列，共删了 {} 个任务（已下好的文件没动）。", tasks.len());
            Ok(())
        }
        Some(Command::Hf { cmd }) => match cmd {
            HfCommand::List { repo, revision } => {
                let files = hf::list_files(&repo, &revision).await?;
                println!("{} @ {}：{} 个文件", repo, revision, files.len());
                let mut total = 0u64;
                for f in &files {
                    total += f.size;
                    println!(
                        "  {:>10}  {}{}",
                        human_size(f.size),
                        f.path,
                        f.sha256.as_ref().map(|s| format!("  sha256:{}", &s[..12])).unwrap_or_default()
                    );
                }
                println!("合计：{}", human_size(total));
                Ok(())
            }
            HfCommand::Get { repo, file, output, threads, limit, revision } => {
                // 先查 API：确认文件存在，顺便拿官方 SHA256，边下边验
                let files = hf::list_files(&repo, &revision).await?;
                let target = files.iter().find(|f| f.path == file)
                    .ok_or_else(|| anyhow!("仓库里没有这个文件：{}（`haprdl hf list {}` 看看）", file, repo))?;
                let out: PathBuf = match &output {
                    Some(p) => p.clone(),
                    None => PathBuf::from(file.rsplit('/').next().unwrap_or(&file)),
                };
                let url = hf::resolve_url(&repo, &file, &revision);
                let p = run_download(&url, &out, threads, &limit).await?;
                if let Some(sha) = &target.sha256 {
                    match hf::verify_sha256(&p, sha) {
                        Ok(_) => println!("SHA256 校验通过：{}", &sha[..16]),
                        Err(e) => {
                            eprintln!("{}", e);
                            std::process::exit(1);
                        }
                    }
                }
                Ok(())
            }
            HfCommand::All { repo, output, include, revision, threads, limit } => {
                let files = hf::list_files(&repo, &revision).await?;
                let picked: Vec<_> = files.into_iter().filter(|f| {
                    match &include {
                        Some(pat) => {
                            // *.safetensors 按扩展名，别的按子串
                            if let Some(ext) = pat.strip_prefix("*.") {
                                f.path.ends_with(&format!(".{}", ext))
                            } else {
                                f.path.contains(pat.as_str())
                            }
                        }
                        None => true,
                    }
                }).collect();
                if picked.is_empty() {
                    println!("没有匹配的文件（--include {}）。", include.as_deref().unwrap_or(""));
                    return Ok(());
                }
                let dir: PathBuf = match &output {
                    Some(p) => p.clone(),
                    None => PathBuf::from(repo.rsplit('/').next().unwrap_or(&repo)),
                };
                std::fs::create_dir_all(&dir)?;
                println!("批量下：{} 个文件 → {}", picked.len(), dir.display());
                let mut ok = 0;
                let mut fail = 0;
                for f in picked {
                    let out = dir.join(&f.path);
                    if let Some(parent) = out.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    let url = hf::resolve_url(&repo, &f.path, &revision);
                    println!("--- {} ({})", f.path, human_size(f.size));
                    match run_download(&url, &out, threads, &limit).await {
                        Ok(p) => {
                            if let Some(sha) = &f.sha256 {
                                if let Err(e) = hf::verify_sha256(&p, sha) {
                                    eprintln!("{}", e);
                                    fail += 1;
                                    continue;
                                }
                            }
                            ok += 1;
                        }
                        Err(e) => {
                            eprintln!("{} 失败：{}（继续下一个）", f.path, e);
                            fail += 1;
                        }
                    }
                }
                println!("完成：成功 {} 个，失败 {} 个。", ok, fail);
                if fail > 0 {
                    std::process::exit(1);
                }
                Ok(())
            }
        },
        Some(Command::Gui) => {
            gui::run_gui()?;
            Ok(())
        }
        Some(Command::Update { check }) => update::run_cli_update(check),
        Some(Command::Serve { port }) => serve::run_serve(port).await,
        Some(Command::Yt { url, output, threads, limit, quality, cookies_from_browser, cookies }) => {
            // 命令行给了 Cookie 就只按给的来（浏览器那档失败再回落直连）；
            // 没给就用 GUI 里设好存在 ~/.haprdl/settings.json 的解锁策略（默认自动：
            // 先直连，被拦截时依次试 Safari → Chrome → Edge → Firefox → Chromium → Brave → Arc）
            let attempts = match (cookies, cookies_from_browser) {
                (Some(f), Some(_)) => {
                    println!("同时给了浏览器 Cookie 和 cookies.txt，用 cookies.txt");
                    vec![Some(yt::CookieSpec::File(f)), None]
                }
                (Some(f), None) => vec![Some(yt::CookieSpec::File(f)), None],
                (None, Some(b)) => vec![Some(yt::CookieSpec::Browser(b)), None],
                (None, None) => yt::cookie_attempts(&yt::load_settings()),
            };
            match yt::download_yt(&url, &output, threads, &limit, quality, attempts, None, None).await {
                Ok(p) => {
                    println!("完成：{}", p.display());
                    Ok(())
                }
                Err(e) => {
                    eprintln!("下载失败：{:?}", e);
                    std::process::exit(1);
                }
            }
        }
        Some(Command::Stream { url, output, threads, limit, quality }) => {
            let out: PathBuf = match &output {
                Some(p) => p.clone(),
                None => {
                    let mut name = filename_from_url(&url);
                    for ext in [".m3u8", ".mpd"] {
                        if name.to_ascii_lowercase().ends_with(ext) {
                            name.truncate(name.len() - ext.len());
                            break;
                        }
                    }
                    PathBuf::from(format!("{}.mp4", name))
                }
            };
            match run_stream(&url, &out, threads, &limit, quality).await {
                Ok(_) => Ok(()),
                Err(_) => std::process::exit(1),
            }
        }
        None => {
            let url = match args.url {
                Some(u) => u,
                None => {
                    // 不带参数：直接打开图形界面（双击 haprdl.exe 就进 GUI）。
                    launch_gui_no_console();
                    return Ok(());
                }
            };
            let mut out: PathBuf = match &args.output {
                Some(p) => p.clone(),
                None => PathBuf::from(filename_from_url(&url)),
            };
            // 没指定 -o 且不是流媒体：问服务器要 Content-Disposition 里的真名
            // （比如链接 /1109824?… 实际是 xxx.exe），有就改用它
            if args.output.is_none() && !stream::is_stream_url(&url) {
                let auth = if hf::is_hf_url(&url) { hf::token() } else { None };
                if let Some(name) = engine::suggested_filename(&url, auth.as_deref(), None).await {
                    if out.file_name().map(|s| s.to_string_lossy().to_string()) != Some(name.clone()) {
                        out.set_file_name(&name);
                        println!("文件名改用服务器给的：{}", name);
                    }
                }
            }
            let res = if stream::is_stream_url(&url) {
                // .m3u8/.mpd 直接下流媒体，不用加 stream 子命令
                let out = match &args.output {
                    Some(p) => p.clone(),
                    None => {
                        let mut name = filename_from_url(&url);
                        for ext in [".m3u8", ".mpd"] {
                            if name.to_ascii_lowercase().ends_with(ext) {
                                name.truncate(name.len() - ext.len());
                                break;
                            }
                        }
                        PathBuf::from(format!("{}.mp4", name))
                    }
                };
                run_stream(&url, &out, args.threads, &args.limit, None).await
            } else {
                run_download(&url, &out, args.threads, &args.limit).await
            };
            match res {
                Ok(_) => Ok(()),
                Err(_) => std::process::exit(1),
            }
        }
    }
}
