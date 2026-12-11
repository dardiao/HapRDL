//! 在线更新（照 hapcli 的更新做的，hapcli 是公开仓库 + Releases，haprdl 也是公开仓库，
//! 但 haprdl 发版就是往 main 推代码，不单独做 Release，所以检查和下载都走 main 分支）：
//! - 检查：读 main 分支的 Cargo.toml 拿版本号（raw.githubusercontent.com），再读最近 5 条
//!   commit 当“更新了什么”；比本地新就提示。
//! - 下载：GitHub 的 main.zip（codeload），带进度 + 速度 + 取消，下完校验字节数。
//! - 编译：解压后在临时目录 `cargo build --release`（Mac 上 GUI 双击启动时 PATH 里
//!   常常没有 cargo，所以按 yt-dlp 的做法多找几个位置：~/.cargo/bin、/opt/homebrew/bin 等），
//!   编好先跑 `--version` 验一下确实是新版本。
//! - 安装：写一个 detached 的 sh 脚本（hapcli 那套），等本进程退出后把新二进制
//!   拷过去替换、把 extension/、assets/ 和源码同步过去、版本号文件夹改名、再把 GUI 重开。
//!   命令行 `haprdl update` 不走脚本——命令行退了就是退了，直接原地替换就行。
//! - GUI：启动 4 秒后自动查一次（设置里能关），之后每 6 小时查一次；任务行里也有“检查更新”按钮。
//! - 测试用的环境变量（只在测试里用，正常不用设）：
//!   HAPRDL_UPDATE_CHECK_URL / HAPRDL_UPDATE_COMMITS_URL / HAPRDL_UPDATE_DOWNLOAD_URL。

use std::cmp::Ordering;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};

/// 检查：main 分支的 Cargo.toml（公开仓库，匿名能读）。
const CHECK_URL: &str = "https://raw.githubusercontent.com/dardiao/HapRDL/main/Cargo.toml";
/// 更新说明：最近 5 条 commit（公开仓库，匿名能读）。
const COMMITS_URL: &str =
    "https://api.github.com/repos/dardiao/HapRDL/commits?per_page=5";
/// 下载：GitHub 自动打包的 main.zip（公开仓库，匿名能下；解压后顶层是 HapRDL-main/）。
const DOWNLOAD_URL: &str =
    "https://github.com/dardiao/HapRDL/archive/refs/heads/main.zip";

/// 自动检查间隔（hapcli 同款：6 小时）。
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// 启动后的首次检查延迟（等窗口先显示出来）。
const INITIAL_DELAY: Duration = Duration::from_secs(4);
/// 检查超时。
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
/// 下载分块大小（用于刷新进度条）。
const DOWNLOAD_CHUNK: usize = 256 * 1024;
/// 下载总体超时。
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// 编译超时（全新编译一般 2–4 分钟，留足余量）。
const BUILD_TIMEOUT: Duration = Duration::from_secs(900);

/// 当前版本（编译时写死）。
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn check_url() -> String {
    std::env::var("HAPRDL_UPDATE_CHECK_URL").unwrap_or_else(|_| CHECK_URL.to_string())
}

fn commits_url() -> String {
    std::env::var("HAPRDL_UPDATE_COMMITS_URL").unwrap_or_else(|_| COMMITS_URL.to_string())
}

fn download_url() -> String {
    std::env::var("HAPRDL_UPDATE_DOWNLOAD_URL").unwrap_or_else(|_| DOWNLOAD_URL.to_string())
}

/// 比较两个版本号（忽略前导 v；预发布版本小于正式版；hapcli 同款逻辑）。
pub fn compare_versions(candidate: &str, current: &str) -> Ordering {
    let numeric = |version: &str| -> Vec<u64> {
        version
            .trim_start_matches('v')
            .split(['-', '+'])
            .next()
            .unwrap_or("")
            .split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    let candidate_parts = numeric(candidate);
    let current_parts = numeric(current);
    for index in 0..candidate_parts.len().max(current_parts.len()) {
        let left = candidate_parts.get(index).copied().unwrap_or(0);
        let right = current_parts.get(index).copied().unwrap_or(0);
        if left != right {
            return left.cmp(&right);
        }
    }
    let candidate_prerelease = candidate.contains('-');
    let current_prerelease = current.contains('-');
    match (candidate_prerelease, current_prerelease) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => Ordering::Equal,
    }
}

pub fn is_update_newer(candidate: &str, current: &str) -> bool {
    compare_versions(candidate, current) == Ordering::Greater
}

/// 从 Cargo.toml 文本里读 [package] 的 version（依赖的 version 行不在 [package] 段里，不会误读）。
pub fn parse_version_from_cargo_toml(text: &str) -> Option<String> {
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if in_package && line.starts_with("version") {
            let value = line.split('=').nth(1)?.trim().trim_matches('"');
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// 查到的新版本信息。
#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub version: String,
    /// 最近 commit 的第一行（当更新说明）。
    pub notes: String,
}

fn http_client(timeout: Duration) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(format!("haprdl-updater/{}", current_version()))
        .timeout(timeout)
        .build()
        .map_err(|e| anyhow!("HTTP 客户端创建失败：{e}"))
}

/// 检查一次：Ok(None) = 已是最新，Ok(Some) = 有新版本。
/// 404 大概率是仓库还没公开（私有仓库匿名读不到）；网络不通也在这里报错。
pub fn check_for_update() -> Result<Option<UpdateInfo>> {
    let client = http_client(CHECK_TIMEOUT)?;
    let resp = client.get(check_url()).send().context("检查更新失败：连不上")?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(anyhow!(
            "检查失败（404）：仓库还没公开，或网络不通；公开仓库后在网页上把 dardiao/HapRDL 设为 Public 再试"
        ));
    }
    if !resp.status().is_success() {
        return Err(anyhow!("检查失败：服务器返回 {}", resp.status()));
    }
    let text = resp.text().context("检查失败：读不到版本信息")?;
    let version = parse_version_from_cargo_toml(&text)
        .ok_or_else(|| anyhow!("检查失败：Cargo.toml 里没读到版本号"))?;
    if !is_update_newer(&version, current_version()) {
        return Ok(None);
    }
    // 更新说明：最近 commit，拿不到也不拦着更新。
    let notes = fetch_commit_notes(&client).unwrap_or_default();
    Ok(Some(UpdateInfo { version, notes }))
}

fn fetch_commit_notes(client: &reqwest::blocking::Client) -> Result<String> {
    let resp = client
        .get(commits_url())
        .header("Accept", "application/vnd.github+json")
        .send()?;
    if !resp.status().is_success() {
        return Ok(String::new());
    }
    let value: serde_json::Value = resp.json()?;
    let mut lines = Vec::new();
    if let Some(list) = value.as_array() {
        for item in list.iter().take(5) {
            if let Some(msg) = item
                .get("commit")
                .and_then(|c| c.get("message"))
                .and_then(|m| m.as_str())
            {
                let first = msg.lines().next().unwrap_or("").trim();
                if !first.is_empty() {
                    lines.push(first.to_string());
                }
            }
        }
    }
    Ok(lines.join("\n"))
}

/// 下载进度回调：已传字节、总量（0 = 未知）、实时速度。
pub type ProgressCb = Arc<dyn Fn(u64, u64, f64) + Send + Sync>;

/// 把安装包下载到指定路径（带进度与取消支持；hapcli 的 download_to 同款）。
pub fn download_to(
    url: &str,
    dest: &Path,
    cancel: &AtomicBool,
    on_progress: &ProgressCb,
) -> Result<()> {
    let client = http_client(DOWNLOAD_TIMEOUT)?;
    let mut response = client.get(url).send().map_err(|e| anyhow!("下载失败：{e}"))?;
    if !response.status().is_success() {
        return Err(anyhow!("下载失败：服务器返回 {}", response.status()));
    }
    let total = response.content_length().unwrap_or(0);
    let mut file =
        std::fs::File::create(dest).with_context(|| format!("无法写入临时文件 {}", dest.display()))?;
    let mut transferred: u64 = 0;
    let mut buffer = vec![0u8; DOWNLOAD_CHUNK];
    let started = Instant::now();
    let mut last_send = Instant::now();
    loop {
        if cancel.load(AtomicOrdering::Relaxed) {
            return Err(anyhow!("下载已取消"));
        }
        let read = response
            .read(&mut buffer)
            .map_err(|e| anyhow!("下载中断：{e}"))?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])
            .map_err(|e| anyhow!("写入临时文件失败：{e}"))?;
        transferred += read as u64;
        if last_send.elapsed() >= Duration::from_millis(80) {
            let speed = transferred as f64 / started.elapsed().as_secs_f64().max(0.001);
            on_progress(transferred, total, speed);
            last_send = Instant::now();
        }
    }
    file.flush().map_err(|e| anyhow!("写入临时文件失败：{e}"))?;
    drop(file);
    if total > 0 && transferred != total {
        return Err(anyhow!("下载不完整（{transferred}/{total} 字节）"));
    }
    if cancel.load(AtomicOrdering::Relaxed) {
        return Err(anyhow!("下载已取消"));
    }
    Ok(())
}

/// 解压 zip 到目标目录，返回解压后的源码根目录（main.zip 顶层是 HapRDL-main/，
/// 只有这一个顶层目录时就进到里面；没有统一顶层时直接用目标目录）。
/// zip 条目里的 `..` 一律拒绝，防止解压到外面去。
pub fn extract_zip(zip_path: &Path, dest: &Path) -> Result<PathBuf> {
    let file = std::fs::File::open(zip_path).context("打不开下载的安装包")?;
    let mut archive = zip::ZipArchive::new(file).context("安装包不是有效的 zip")?;
    std::fs::create_dir_all(dest).context("无法创建临时目录")?;
    let mut top: Option<String> = None;
    let mut single_top = true;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().to_string();
        let first = name.split('/').next().unwrap_or("");
        match &top {
            None => top = Some(first.to_string()),
            Some(t) if t != first => single_top = false,
            _ => {}
        }
        let path = dest.join(&name);
        if !path.starts_with(dest) {
            return Err(anyhow!("安装包里有非法路径：{name}"));
        }
        if entry.is_dir() {
            std::fs::create_dir_all(&path)?;
        } else {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out = std::fs::File::create(&path)?;
            std::io::copy(&mut entry, &mut out)?;
        }
    }
    let root = match (top, single_top) {
        (Some(t), true) if !t.is_empty() => dest.join(t),
        _ => dest.to_path_buf(),
    };
    if !root.join("Cargo.toml").is_file() {
        return Err(anyhow!("解压后没找到 Cargo.toml，安装包结构不对"));
    }
    Ok(root)
}

/// 找 cargo（GUI 双击启动时 PATH 里常常没有 cargo，按 yt-dlp 的做法多找几个位置）。
pub fn cargo_bin() -> PathBuf {
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            cands.push(dir.join("cargo"));
        }
    }
    cands.push(PathBuf::from("/opt/homebrew/bin/cargo"));
    cands.push(PathBuf::from("/usr/local/bin/cargo"));
    if let Some(home) = std::env::var("HOME").ok().map(PathBuf::from) {
        cands.push(home.join(".cargo/bin/cargo"));
        cands.push(home.join(".local/bin/cargo"));
        cands.push(home.join("bin/cargo"));
    }
    cands
        .into_iter()
        .find(|c| c.is_file())
        .unwrap_or_else(|| PathBuf::from("cargo"))
}

/// 在源码目录编译 release 版；on_line 收到 cargo 的进度行（最新一行就行，界面只显示一行）。
/// 取消标志在每行之间检查，置了就杀掉 cargo 进程。
/// 返回编好的二进制路径（<源码>/target/release/haprdl，Windows 上是 haprdl.exe）。
pub fn build_release(
    src_dir: &Path,
    cancel: &AtomicBool,
    on_line: &dyn Fn(&str),
) -> Result<PathBuf> {
    let cargo = cargo_bin();
    let child = Command::new(&cargo)
        .args(["build", "--release"])
        .current_dir(src_dir)
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .with_context(|| format!("启动 cargo 失败（没找到 {}？Mac 上先装 Rust）", cargo.display()))?;
    let child = Arc::new(std::sync::Mutex::new(child));
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let stderr = child
        .lock()
        .unwrap()
        .stderr
        .take()
        .ok_or_else(|| anyhow!("拿不到 cargo 的输出"))?;
    let tx2 = tx.clone();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let reader = std::io::BufReader::new(stderr);
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    if tx2.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    drop(tx);
    let started = Instant::now();
    let status = loop {
        if cancel.load(AtomicOrdering::Relaxed) {
            let _ = child.lock().unwrap().kill();
            let _ = child.lock().unwrap().wait();
            return Err(anyhow!("编译已取消"));
        }
        if started.elapsed() > BUILD_TIMEOUT {
            let _ = child.lock().unwrap().kill();
            let _ = child.lock().unwrap().wait();
            return Err(anyhow!("编译超时（超过 {} 分钟）", BUILD_TIMEOUT.as_secs() / 60));
        }
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(line) => {
                on_line(line.trim());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // 这一轮没新行：看看 cargo 是不是已经退出了
                match child.lock().unwrap().try_wait() {
                    Ok(Some(s)) => break s,
                    Ok(None) => {}
                    Err(e) => return Err(anyhow!("等 cargo 退出失败：{e}")),
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // 输出流关了：等进程退出
                match child.lock().unwrap().wait() {
                    Ok(s) => break s,
                    Err(e) => return Err(anyhow!("等 cargo 退出失败：{e}")),
                }
            }
        }
    };
    if !status.success() {
        return Err(anyhow!("cargo build --release 失败（退出码 {}）", status));
    }
    let bin_name = format!("haprdl{}", std::env::consts::EXE_SUFFIX);
    let bin = src_dir.join("target").join("release").join(&bin_name);
    if !bin.is_file() {
        return Err(anyhow!("编译完了但没找到 target/release/{bin_name}"));
    }
    Ok(bin)
}

/// 跑新编好的二进制 --version，确认它确实报新版本号。
pub fn verify_new_binary(bin: &Path, expected_version: &str) -> Result<()> {
    let out = Command::new(bin)
        .arg("--version")
        .output()
        .with_context(|| format!("运行新版本失败：{}", bin.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !text.contains(expected_version) {
        return Err(anyhow!(
            "新版本校验失败：--version 没报 {}（报的是 {}）",
            expected_version,
            text.trim()
        ));
    }
    Ok(())
}

/// 可执行文件在 macOS .app 包里时，返回包所在的安装根目录
///（也就是放 HapRDL.app 的那个文件夹，比如 /Applications 或 ~/Desktop/HapRDL-0.7.5）。
/// 比如 /Applications/HapRDL.app/Contents/MacOS/haprdl → /Applications；
/// 不在 .app 里返回 None。
pub fn app_bundle_root(exe: &Path) -> Option<PathBuf> {
    let comps: Vec<std::path::Component> = exe.components().collect();
    for (i, c) in comps.iter().enumerate() {
        let name = c.as_os_str().to_string_lossy();
        if name.ends_with(".app")
            && comps.get(i + 1).map(|x| x.as_os_str()) == Some(std::ffi::OsStr::new("Contents"))
            && comps.get(i + 2).map(|x| x.as_os_str()) == Some(std::ffi::OsStr::new("MacOS"))
        {
            let mut root = PathBuf::new();
            for c in &comps[..i] {
                root.push(c.as_os_str());
            }
            return Some(root);
        }
    }
    None
}

/// 当前可执行文件所在的安装根目录：正常是 <根>/target/release/haprdl，根就是往上三级；
/// 在 .app 包里时根是放 HapRDL.app 的文件夹；布局不对时退回可执行文件所在目录。
pub fn install_root(exe: &Path) -> PathBuf {
    if let Some(root) = app_bundle_root(exe) {
        return root;
    }
    let mut p = exe.to_path_buf();
    // 不管可执行文件现在叫 haprdl 还是老名字 rdl：只要在 <根>/target/release/ 下，就往上三级到根
    if p.parent()
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        == Some("release")
        && p
            .parent()
            .and_then(|d| d.parent())
            .and_then(|d| d.file_name())
            .and_then(|n| n.to_str())
            == Some("target")
    {
        for _ in 0..3 {
            p.pop();
        }
        return p;
    }
    exe.parent().map(|d| d.to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
}

/// 探测目录是否可写（创建并删除一个临时文件；hapcli 同款）。
fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".haprdl-write-test-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 临时目录：系统临时目录下的固定命名目录（脚本结束后自行清理）。
pub fn staging_dir() -> PathBuf {
    std::env::temp_dir().join(format!("haprdl-update-{}", std::process::id()))
}

/// 把路径转成 shell 单引号形式（hapcli 同款）。
fn sh_quote(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

/// 同步到安装目录的文件和目录（源码 + 扩展 + 字体；target/ 不同步，又大又没用）。
const SYNC_ENTRIES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "README.md",
    "ANALYSIS.md",
    "run-serve.command",
    "src",
    "extension",
    "assets",
];

/// 生成替换脚本并返回脚本路径。脚本等本进程退出后：
/// 新二进制拷过去替换、extension/assets/源码同步、版本号文件夹改名、GUI 重开。
/// macOS 用 ditto（保权限和软链），Linux 用 cp -R。
pub fn write_update_helper(
    staging: &Path,
    exe: &Path,
    root: &Path,
    new_bin: &Path,
    src_root: &Path,
    new_version: &str,
    pid: u32,
    relaunch_gui: bool,
) -> Result<PathBuf> {
    std::fs::create_dir_all(staging).context("无法创建临时目录")?;
    let script_path = staging.join("haprdl-update.sh");
    let exe_q = sh_quote(&exe.to_string_lossy());
    let new_bin_q = sh_quote(&new_bin.to_string_lossy());
    let root_q = sh_quote(&root.to_string_lossy());
    let staging_q = sh_quote(&staging.to_string_lossy());
    let log_q = sh_quote("/tmp/haprdl-update.log");
    let copy_cmd = if cfg!(target_os = "macos") { "ditto" } else { "cp -R" };
    let mut sync_lines = String::new();
    for entry in SYNC_ENTRIES {
        let from = sh_quote(&src_root.join(entry).to_string_lossy());
        let to = sh_quote(&root.join(entry).to_string_lossy());
        sync_lines.push_str(&format!(" rm -rf {to}\n {copy_cmd} {from} {to} || echo \"sync {entry} failed\"\n"));
    }
    let relaunch = if relaunch_gui {
        format!(" nohup {exe_q} gui >/dev/null 2>&1 &\n")
    } else {
        String::new()
    };
    // 文件夹改名：根目录名是 HapRDL-<旧版本> 或老名字 rust-downloader-<旧版本> 时改成新版本；
    // 改了名后面启动要用新路径：EXE = 新根目录 + 原可执行文件相对根目录的路径（过渡期老文件还叫 haprdl）
    let exe_rel = exe
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "target/release/haprdl".to_string());
    let exe_rel_q = sh_quote(&exe_rel);
    let rename_block = format!(
        " BASE=$(basename {root_q})\n EXE_REL={exe_rel_q}\n case \"$BASE\" in\n  HapRDL-*|rust-downloader-*)\n   NEWROOT=$(dirname {root_q})/HapRDL-{new_version}\n   if [ \"$NEWROOT\" != {root_q} ]; then mv {root_q} \"$NEWROOT\" && ROOT=\"$NEWROOT\" && EXE=\"$ROOT/$EXE_REL\"; fi\n   ;;\n esac\n"
    );
    let script = format!(
        "#!/bin/sh\n\
         LOG={log_q}\n\
         {{\n\
         \x20 echo \"== haprdl update $(date) ==\"\n\
         \x20 PID={pid}\n\
         \x20 i=0\n\
         \x20 while kill -0 \"$PID\" 2>/dev/null; do\n\
         \x20\x20 i=$((i+1))\n\
         \x20\x20 [ \"$i\" -ge 120 ] && break\n\
         \x20\x20 sleep 0.3\n\
         \x20 done\n\
         \x20 sleep 1\n\
         \x20 EXE={exe_q}\n\
         \x20 ROOT={root_q}\n\
         {rename_block}\
         \x20 cp {new_bin_q} \"$EXE.new\" || {{ echo \"copy binary failed\"; exit 1; }}\n\
         \x20 chmod +x \"$EXE.new\"\n\
         \x20 mv \"$EXE.new\" \"$EXE\" || {{ echo \"mv binary failed\"; exit 1; }}\n\
         {sync_lines}\
         {relaunch}\
         \x20 rm -rf {staging_q}\n\
         \x20 echo \"done\"\n\
         }} >> \"$LOG\" 2>&1\n",
    );
    std::fs::write(&script_path, script).context("写入更新脚本失败")?;
    Ok(script_path)
}

/// 脱离启动替换脚本（hapcli 同款：nohup sh，输出丢掉）。
pub fn launch_helper(script: &Path) -> Result<()> {
    Command::new("nohup")
        .args(["sh", script.to_str().unwrap_or_default()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("启动更新脚本失败")?;
    Ok(())
}

/// 整套“下载 → 解压 → 编译 → 校验”跑完，返回（新二进制，源码根目录，临时目录）。
/// on_stage 收到阶段文字（下载进度用 on_progress 另报）。
pub fn download_and_build(
    version: &str,
    cancel: &AtomicBool,
    on_progress: &ProgressCb,
    on_stage: &dyn Fn(&str),
) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let staging = staging_dir();
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).context("无法创建临时目录")?;
    on_stage("正在下载新版本…");
    let zip_path = staging.join("HapRDL-main.zip");
    download_to(&download_url(), &zip_path, cancel, on_progress)?;
    on_stage("正在解压…");
    let src_dir = staging.join("src");
    let src_root = extract_zip(&zip_path, &src_dir)?;
    let _ = std::fs::remove_file(&zip_path);
    on_stage("正在编译新版本（全新编译，一般 2–4 分钟）…");
    let new_bin = build_release(&src_root, cancel, &|line| {
        if !line.is_empty() {
            on_stage(&format!("正在编译：{line}"));
        }
    })?;
    on_stage("正在校验新版本…");
    verify_new_binary(&new_bin, version)?;
    Ok((new_bin, src_root, staging))
}

/// 命令行入口：`haprdl update` / `haprdl update --check`。
pub fn run_cli_update(check_only: bool) -> Result<()> {
    println!("正在检查更新（当前版本 {}）…", current_version());
    match check_for_update()? {
        None => {
            println!("已是最新版本。");
            Ok(())
        }
        Some(info) => {
            println!("发现新版本：{}", info.version);
            if !info.notes.is_empty() {
                println!("更新内容：\n{}", info.notes);
            }
            if check_only {
                return Ok(());
            }
            let exe = std::env::current_exe().context("无法定位当前程序")?;
            let root = install_root(&exe);
            if !dir_writable(&root) {
                return Err(anyhow!(
                    "安装目录没有写入权限（{}），请改用手动安装",
                    root.display()
                ));
            }
            let cancel = AtomicBool::new(false);
            let on_progress: ProgressCb = Arc::new(|t, total, speed| {
                if total > 0 {
                    println!(
                        "下载中：{:.1}%  {}/{}  {}",
                        t as f64 / total as f64 * 100.0,
                        crate::progress::human_size(t),
                        crate::progress::human_size(total),
                        crate::progress::fmt_speed(speed)
                    );
                }
            });
            let (new_bin, src_root, staging) = download_and_build(
                &info.version,
                &cancel,
                &on_progress,
                &|stage| println!("{stage}"),
            )?;
            // 命令行是短命进程：直接原地替换当前程序（不管它现在叫 haprdl 还是老名字 rdl），
            // 不用等脚本（Unix 下正在运行的可执行文件也能被替换）。
            let new_exe = exe.clone();
            let tmp_exe = exe.with_extension("new");
            let _ = std::fs::copy(&new_bin, &tmp_exe);
            std::fs::rename(&tmp_exe, &new_exe)
                .or_else(|_| std::fs::copy(&new_bin, &new_exe).map(|_| ()))
                .context("替换二进制失败")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&new_exe, std::fs::Permissions::from_mode(0o755));
            }
            for entry in SYNC_ENTRIES {
                let from = src_root.join(entry);
                let to = root.join(entry);
                if from.exists() {
                    let _ = std::fs::remove_dir_all(&to);
                    let _ = std::fs::remove_file(&to);
                    let _ = copy_recursively(&from, &to);
                }
            }
            // 文件夹改名（和脚本里同一规则；老名字 rust-downloader-* 也改成 HapRDL-*）
            if let Some(name) = root.file_name().and_then(|n| n.to_str()) {
                if name.starts_with("HapRDL-") || name.starts_with("rust-downloader-") {
                    let new_root = root
                        .parent()
                        .map(|p| p.join(format!("HapRDL-{}", info.version)));
                    if let Some(new_root) = new_root {
                        if new_root != root {
                            let _ = std::fs::rename(&root, &new_root);
                        }
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&staging);
            println!("已更新到 {}，下次运行就是新版本。", info.version);
            Ok(())
        }
    }
}

fn copy_recursively(from: &Path, to: &Path) -> Result<()> {
    if from.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_recursively(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(from, to)?;
    }
    Ok(())
}

// ===================== GUI 状态机（hapcli 的 UpdateCheckState 同款） =====================

/// 当前更新状态（GUI 展示与弹窗判断用）。
#[derive(Debug, Clone)]
pub enum UpdateStatus {
    Idle,
    Checking,
    UpToDate,
    UpdateAvailable { version: String, notes: String },
    Downloading { version: String, transferred: u64, total: u64, speed_bps: f64 },
    /// 正在编译新版本，line 是 cargo 最新一行输出。
    Building { version: String, line: String },
    DownloadFailed { version: String, message: String },
    /// 新版本已就位、替换脚本已启动，等待本应用退出并重启。
    ReadyToInstall,
    Error(String),
}

enum UpdateCheckEvent {
    Result(UpdateStatus),
    Progress { transferred: u64, total: u64, speed_bps: f64 },
    Building(String),
    Finished,
    Failed(String),
}

/// 更新检查与下载状态机：持有后台线程的结果通道。
pub struct UpdateCheckState {
    tx: Sender<UpdateCheckEvent>,
    rx: Receiver<UpdateCheckEvent>,
    pub status: UpdateStatus,
    /// 弹窗内“更新了什么”是否展开。
    pub show_notes: bool,
    /// 本次运行内已“稍后再说”，不再重复弹出。
    pub dismissed: bool,
    pub last_check_at: Option<Instant>,
    /// 下载取消标记。
    cancel_download: Arc<AtomicBool>,
    /// 最近一次可更新的版本（下载失败后“重试”用）。
    last_version: Option<String>,
    /// 进入 ReadyToInstall 的时间（GUI 据此延时退出，等用户看清提示）。
    pub ready_at: Option<Instant>,
}

impl Default for UpdateCheckState {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            tx,
            rx,
            status: UpdateStatus::Idle,
            show_notes: false,
            dismissed: false,
            last_check_at: None,
            cancel_download: Arc::new(AtomicBool::new(false)),
            last_version: None,
            ready_at: None,
        }
    }
}

impl UpdateCheckState {
    /// 启动后台线程检查一次；delay 用于启动时等窗口先出现。
    pub fn check_now(&mut self, delay: Duration) {
        if matches!(self.status, UpdateStatus::Checking) {
            return;
        }
        self.status = UpdateStatus::Checking;
        self.dismissed = false;
        self.show_notes = false;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let status = match check_for_update() {
                Ok(None) => UpdateStatus::UpToDate,
                Ok(Some(info)) => UpdateStatus::UpdateAvailable {
                    version: info.version,
                    notes: info.notes,
                },
                Err(e) => UpdateStatus::Error(e.to_string()),
            };
            let _ = tx.send(UpdateCheckEvent::Result(status));
        });
    }

    /// 开始下载并安装新版本。
    pub fn start_download(&mut self, version: &str) {
        self.last_version = Some(version.to_string());
        self.cancel_download.store(false, AtomicOrdering::Relaxed);
        self.dismissed = false;
        self.status = UpdateStatus::Downloading {
            version: version.to_string(),
            transferred: 0,
            total: 0,
            speed_bps: 0.0,
        };
        let tx = self.tx.clone();
        let cancel = self.cancel_download.clone();
        let version = version.to_string();
        std::thread::spawn(move || {
            let exe = match std::env::current_exe() {
                Ok(e) => e,
                Err(e) => {
                    let _ = tx.send(UpdateCheckEvent::Failed(format!("无法定位当前程序：{e}")));
                    return;
                }
            };
            let root = install_root(&exe);
            if !dir_writable(&root) {
                let _ = tx.send(UpdateCheckEvent::Failed(
                    "安装目录没有写入权限（例如装到了只读位置），请改用手动安装".to_string(),
                ));
                return;
            }
            let tx_progress = tx.clone();
            let on_progress: ProgressCb = Arc::new(move |t, total, speed| {
                let _ = tx_progress.send(UpdateCheckEvent::Progress {
                    transferred: t,
                    total,
                    speed_bps: speed,
                });
            });
            let tx_stage = tx.clone();
            let on_stage = |stage: &str| {
                if stage.starts_with("正在编译") {
                    let _ = tx_stage.send(UpdateCheckEvent::Building(stage.to_string()));
                }
            };
            match download_and_build(&version, &cancel, &on_progress, &on_stage) {
                Ok((new_bin, src_root, staging)) => {
                    match write_update_helper(
                        &staging,
                        &exe,
                        &root,
                        &new_bin,
                        &src_root,
                        &version,
                        std::process::id(),
                        true,
                    ) {
                        Ok(script) => match launch_helper(&script) {
                            Ok(()) => {
                                let _ = tx.send(UpdateCheckEvent::Finished);
                            }
                            Err(e) => {
                                let _ = tx.send(UpdateCheckEvent::Failed(e.to_string()));
                            }
                        },
                        Err(e) => {
                            let _ = tx.send(UpdateCheckEvent::Failed(e.to_string()));
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(UpdateCheckEvent::Failed(e.to_string()));
                }
            }
        });
    }

    /// 取消进行中的下载 / 编译。
    pub fn cancel_download_now(&mut self) {
        self.cancel_download.store(true, AtomicOrdering::Relaxed);
    }

    /// 下载失败后用相同的版本重试。
    pub fn retry_download(&mut self) {
        if let Some(version) = self.last_version.clone() {
            self.start_download(&version);
        }
    }

    /// 每帧轮询后台结果。
    pub fn poll(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UpdateCheckEvent::Result(status) => {
                    self.status = status;
                    self.last_check_at = Some(Instant::now());
                }
                UpdateCheckEvent::Progress {
                    transferred,
                    total,
                    speed_bps,
                } => {
                    if let UpdateStatus::Downloading { version, .. } = &self.status {
                        self.status = UpdateStatus::Downloading {
                            version: version.clone(),
                            transferred,
                            total,
                            speed_bps,
                        };
                    }
                }
                UpdateCheckEvent::Building(line) => {
                    if let UpdateStatus::Downloading { version, .. } = &self.status {
                        self.status = UpdateStatus::Building {
                            version: version.clone(),
                            line,
                        };
                    } else if let UpdateStatus::Building { version, .. } = &self.status {
                        self.status = UpdateStatus::Building {
                            version: version.clone(),
                            line,
                        };
                    }
                }
                UpdateCheckEvent::Finished => {
                    self.status = UpdateStatus::ReadyToInstall;
                    self.ready_at = Some(Instant::now());
                }
                UpdateCheckEvent::Failed(message) => {
                    let version = self.last_version.clone().unwrap_or_default();
                    self.status = UpdateStatus::DownloadFailed { version, message };
                }
            }
        }
    }

    /// 到点（6 小时）且用户开启自动检查时，触发新一轮检查。
    pub fn maybe_periodic_check(&mut self, enabled: bool) {
        if !enabled || matches!(self.status, UpdateStatus::Downloading { .. } | UpdateStatus::Building { .. }) {
            return;
        }
        let due = match self.last_check_at {
            None => true,
            Some(at) => at.elapsed() >= CHECK_INTERVAL,
        };
        if due {
            let delay = if self.last_check_at.is_none() {
                INITIAL_DELAY
            } else {
                Duration::ZERO
            };
            self.check_now(delay);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare_handles_numeric_segments() {
        assert_eq!(compare_versions("2.0.24", "2.0.23"), Ordering::Greater);
        assert_eq!(compare_versions("2.0.9", "2.0.10"), Ordering::Less);
        assert_eq!(compare_versions("2.1.0", "2.0.99"), Ordering::Greater);
        assert_eq!(compare_versions("2.0.23", "2.0.23"), Ordering::Equal);
        assert_eq!(compare_versions("v2.0.24", "2.0.23"), Ordering::Greater);
        assert_eq!(compare_versions("2.0.24-beta", "2.0.24"), Ordering::Less);
        assert_eq!(compare_versions("2.0.24", "2.0.24-beta"), Ordering::Greater);
        assert!(is_update_newer("0.7.3", "0.7.2"));
        assert!(!is_update_newer("0.7.2", "0.7.2"));
        assert!(!is_update_newer("0.7.1", "0.7.2"));
    }

    #[test]
    fn cargo_toml_version_reads_package_section_only() {
        let text = "[package]\nname = \"haprdl\"\nversion = \"0.7.3\"\n\n[dependencies]\nreqwest = { version = \"0.12\" }\n";
        assert_eq!(parse_version_from_cargo_toml(text).as_deref(), Some("0.7.3"));
        let no_pkg = "[dependencies]\nreqwest = { version = \"0.12\" }\n";
        assert_eq!(parse_version_from_cargo_toml(no_pkg), None);
    }

    #[test]
    fn install_root_detects_target_release_layout() {
        assert_eq!(
            install_root(Path::new("/Users/gnotihz/Desktop/HapRDL-0.7.2/target/release/haprdl")),
            PathBuf::from("/Users/gnotihz/Desktop/HapRDL-0.7.2")
        );
        assert_eq!(
            install_root(Path::new("/usr/local/bin/haprdl")),
            PathBuf::from("/usr/local/bin")
        );
        // 过渡期：老名字 rdl 的文件在 target/release 下也要认出来
        assert_eq!(
            install_root(Path::new(
                "/Users/gnotihz/Desktop/rust-downloader-0.7.3/target/release/rdl"
            )),
            PathBuf::from("/Users/gnotihz/Desktop/rust-downloader-0.7.3")
        );
        // .app 包里：根是放 HapRDL.app 的文件夹，版本号文件夹改名和相对路径都按这个根算
        assert_eq!(
            install_root(Path::new(
                "/Users/gnotihz/Desktop/HapRDL-0.7.5/HapRDL.app/Contents/MacOS/haprdl"
            )),
            PathBuf::from("/Users/gnotihz/Desktop/HapRDL-0.7.5")
        );
        assert_eq!(
            install_root(Path::new("/Applications/HapRDL.app/Contents/MacOS/haprdl")),
            PathBuf::from("/Applications")
        );
        // 不是 .app：app_bundle_root 返回 None
        assert_eq!(
            app_bundle_root(Path::new("/Users/gnotihz/Desktop/HapRDL-0.7.5/haprdl")),
            None
        );
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(sh_quote("/a b/c"), "'/a b/c'");
        assert_eq!(sh_quote("/it's"), "'/it'\\''s'");
    }

    #[test]
    fn extract_zip_round_trip_with_top_dir() {
        let dir = std::env::temp_dir().join(format!("haprdl-upd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let zip_path = dir.join("main.zip");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut w = zip::ZipWriter::new(file);
            let opts = zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
            w.start_file("HapRDL-main/Cargo.toml", opts).unwrap();
            w.write_all(b"[package]\nversion = \"9.9.9\"\n").unwrap();
            w.start_file("HapRDL-main/src/main.rs", opts).unwrap();
            w.write_all(b"fn main() {}\n").unwrap();
            w.finish().unwrap();
        }
        let out = dir.join("out");
        let root = extract_zip(&zip_path, &out).unwrap();
        assert_eq!(root, out.join("HapRDL-main"));
        assert!(root.join("Cargo.toml").is_file());
        assert!(root.join("src/main.rs").is_file());
        // 含 .. 的条目必须拒绝
        let bad = dir.join("bad.zip");
        {
            let file = std::fs::File::create(&bad).unwrap();
            let mut w = zip::ZipWriter::new(file);
            let opts = zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
            w.start_file("../evil.txt", opts).unwrap();
            w.write_all(b"x").unwrap();
            w.finish().unwrap();
        }
        assert!(extract_zip(&bad, &dir.join("out2")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本地假 GitHub：按路径回固定内容（check 用 Cargo.toml、commits 用 JSON、下载用 main.zip）。
    /// 每次连接回完就关（带 Connection: close），reqwest 能正常处理。
    fn mock_github(files: std::collections::HashMap<String, Vec<u8>>) -> (u16, std::sync::Arc<AtomicBool>) {
        use std::io::BufRead;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let files = std::sync::Arc::new(files);
        std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop2.load(AtomicOrdering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let files = files.clone();
                        std::thread::spawn(move || {
                            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                            let mut first = String::new();
                            if reader.read_line(&mut first).is_err() {
                                return;
                            }
                            let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
                            // 把剩余请求头读掉
                            let mut line = String::new();
                            loop {
                                line.clear();
                                match reader.read_line(&mut line) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {
                                        if line == "\r\n" {
                                            break;
                                        }
                                    }
                                }
                            }
                            let body = files.get(&path).cloned().unwrap_or_else(|| b"not found".to_vec());
                            let status = if files.contains_key(&path) { "200 OK" } else { "404 Not Found" };
                            let _ = stream.write_all(
                                format!(
                                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                )
                                .as_bytes(),
                            );
                            let _ = stream.write_all(&body);
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop)
    }

    /// 全流程：假 GitHub 报 9.9.9 → 下载假 main.zip → 解压 → 编译 → 验 --version 报 9.9.9。
    /// 假项目是无依赖的最小 cargo 工程，编译十来秒。
    #[test]
    fn full_flow_against_mock_github() {
        let dir = std::env::temp_dir().join(format!("haprdl-upd-flow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("proj/src")).unwrap();
        std::fs::write(
            dir.join("proj/Cargo.toml"),
            "[package]\nname = \"haprdl\"\nversion = \"9.9.9\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("proj/src/main.rs"),
            "fn main() { if std::env::args().any(|a| a == \"--version\") { println!(\"haprdl 9.9.9\"); } }\n",
        )
        .unwrap();
        let zip_path = dir.join("main.zip");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut w = zip::ZipWriter::new(file);
            let opts = zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
            for (name, src) in [
                ("HapRDL-main/Cargo.toml", dir.join("proj/Cargo.toml")),
                ("HapRDL-main/src/main.rs", dir.join("proj/src/main.rs")),
            ] {
                w.start_file(name, opts).unwrap();
                let data = std::fs::read(&src).unwrap();
                w.write_all(&data).unwrap();
            }
            w.finish().unwrap();
        }
        let zip_bytes = std::fs::read(&zip_path).unwrap();
        let mut files = std::collections::HashMap::new();
        files.insert(
            "/Cargo.toml".to_string(),
            b"[package]\nname = \"haprdl\"\nversion = \"9.9.9\"\n".to_vec(),
        );
        files.insert(
            "/commits".to_string(),
            "[{\"commit\":{\"message\":\"fake 9.9.9 更新说明\"}}]".as_bytes().to_vec(),
        );
        files.insert("/main.zip".to_string(), zip_bytes);
        let (port, stop) = mock_github(files);
        std::env::set_var("HAPRDL_UPDATE_CHECK_URL", format!("http://127.0.0.1:{port}/Cargo.toml"));
        std::env::set_var("HAPRDL_UPDATE_COMMITS_URL", format!("http://127.0.0.1:{port}/commits"));
        std::env::set_var("HAPRDL_UPDATE_DOWNLOAD_URL", format!("http://127.0.0.1:{port}/main.zip"));
        let info = check_for_update().unwrap().expect("假服务器应报 9.9.9");
        assert_eq!(info.version, "9.9.9");
        assert!(info.notes.contains("fake 9.9.9"));
        let cancel = AtomicBool::new(false);
        let on_progress: ProgressCb = Arc::new(|_, _, _| {});
        let stages = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let stages2 = stages.clone();
        let (new_bin, _src_root, staging) = download_and_build(
            "9.9.9",
            &cancel,
            &on_progress,
            &|s| stages2.lock().unwrap().push(s.to_string()),
        )
        .unwrap();
        let out = Command::new(&new_bin).arg("--version").output().unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("9.9.9"));
        let got: Vec<String> = stages.lock().unwrap().clone();
        assert!(got.iter().any(|s| s.contains("下载")), "应有下载阶段：{got:?}");
        assert!(got.iter().any(|s| s.contains("编译")), "应有编译阶段：{got:?}");
        stop.store(true, AtomicOrdering::Relaxed);
        std::env::remove_var("HAPRDL_UPDATE_CHECK_URL");
        std::env::remove_var("HAPRDL_UPDATE_COMMITS_URL");
        std::env::remove_var("HAPRDL_UPDATE_DOWNLOAD_URL");
        let _ = std::fs::remove_dir_all(&staging);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn helper_script_waits_for_pid_and_relaunches_gui() {
        let staging = PathBuf::from("/tmp/haprdl-update-1");
        let script = write_update_helper(
            &staging,
            Path::new("/Users/gnotihz/Desktop/HapRDL-0.7.2/target/release/haprdl"),
            Path::new("/Users/gnotihz/Desktop/HapRDL-0.7.2"),
            Path::new("/tmp/haprdl-update-1/src/HapRDL-main/target/release/haprdl"),
            Path::new("/tmp/haprdl-update-1/src/HapRDL-main"),
            "0.7.3",
            1234,
            true,
        )
        .unwrap();
        let text = std::fs::read_to_string(&script).unwrap();
        assert!(text.contains("kill -0 \"$PID\""));
        assert!(text.contains("PID=1234"));
        assert!(text.contains("chmod +x"));
        assert!(text.contains("HapRDL-0.7.3"));
        assert!(text.contains("gui"));
        assert!(text.contains("/tmp/haprdl-update.log"));
        let _ = std::fs::remove_file(&script);
    }
}
