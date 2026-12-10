//! 下载引擎 V1.1：HTTP/HTTPS 多线程分段 + 断点续传 + 动态负载均衡
//!
//! 借鉴：
//! - IDM：动态分段 + 连接复用 —— V1.1 用“小分片 + 工作队列”实现等效：
//!   文件先切成很多小片（目标约 2MB/片），N 个 worker 从队列里循环取片，
//!   快的 worker 多拿片，慢的片只有 2MB 不会拖尾；worker 下完一片直接取下一片，
//!   不重新建连接（reqwest 连接池复用），就是 IDM 的“连接复用 + 对半切最大段”
//!   在小分片下的等价做法，比运行中切段简单，且不易出错。
//! - TDM Fast：64 线程上限、HEAD 探测 Content-Length / Accept-Ranges、慢段补线程
//! - 迅雷：多源思想先留接口，V1 只做单源多连接；断点状态落盘，.part + .json
//!
//! 关键规则（别踩坑）：
//! 1. 服务器必须回 Accept-Ranges: bytes 且 HEAD/GET 回 206，才分段；否则单线程
//! 2. 206 才写指定偏移；200 说明服务器忽略 Range，必须从头重下，不能追加
//! 3. 在途文件永远是 .part，校验通过才 rename 成最终名；中断不留坏文件
//! 4. 每片独立重试 3 次，失败不丢整个任务（.json 已落盘，重跑续传）
//! 5. 分片状态每秒落盘一次，Ctrl+C 中断后重跑从片内进度续传，不是从片头重下

use crate::limiter::RateLimiter;
use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use reqwest::header::{CONTENT_LENGTH, RANGE};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// 取消标志：GUI 点了暂停 / 取消时置位，下载循环每块数据都查一次，立刻停。
/// None = 没人能取消（命令行、serve），行为和原来一样。
/// 停了之后返回的错只是个信号——调用方看任务上 paused / cancelled 两个标志来定状态是“已暂停”还是“已取消”，
/// 真的下载失败才按失败处理。
pub fn is_cancelled(cancel: &Option<Arc<AtomicBool>>) -> bool {
    cancel.as_ref().map(|c| c.load(Ordering::Relaxed)).unwrap_or(false)
}

pub fn stopped_err() -> anyhow::Error {
    anyhow!("下载已停止")
}
use tokio::fs::OpenOptions;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Segment {
    pub start: u64,
    pub end: u64, // 含 end
    pub done: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskState {
    pub url: String,
    pub total: u64,
    pub segments: Vec<Segment>,
}

impl TaskState {
    pub fn state_path(out: &Path) -> PathBuf {
        let mut p = out.as_os_str().to_owned();
        p.push(".json");
        PathBuf::from(p)
    }
    pub fn part_path(out: &Path) -> PathBuf {
        let mut p = out.as_os_str().to_owned();
        p.push(".part");
        PathBuf::from(p)
    }
    pub fn load(out: &Path) -> Option<Self> {
        let data = std::fs::read(Self::state_path(out)).ok()?;
        serde_json::from_slice(&data).ok()
    }
    pub fn save(&self, out: &Path) -> Result<()> {
        let data = serde_json::to_vec_pretty(self)?;
        std::fs::write(Self::state_path(out), data)?;
        Ok(())
    }
    pub fn downloaded(&self) -> u64 {
        self.segments.iter().map(|s| s.done).sum()
    }
}

pub async fn probe(client: &Client, url: &str) -> Result<(u64, bool, String)> {
    // HEAD 拿大小和是否支持 Range；有些 CDN 不回 HEAD，就退化成 GET Range bytes=0-0
    let resp = client.head(url).send().await;
    let (total, range_ok) = match resp {
        Ok(r) => {
            let total = r
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let range_ok = r
                .headers()
                .get("accept-ranges")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.contains("bytes"))
                .unwrap_or(false);
            (total, range_ok)
        }
        Err(_) => (0, false),
    };
    let filename = url
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("download.bin")
        .split('?')
        .next()
        .unwrap_or("download.bin")
        .to_string();
    if total > 0 {
        return Ok((total, range_ok, filename));
    }
    // HEAD 没给大小：用 Range 0-0 试探，服务器回 206 且带 Content-Range 就能解析总量
    let resp = client
        .get(url)
        .header(RANGE, "bytes=0-0")
        .send()
        .await
        .context("探测文件大小失败")?;
    if resp.status().as_u16() == 206 {
        if let Some(cr) = resp.headers().get("content-range") {
            if let Ok(s) = cr.to_str() {
                // bytes 0-0/12345
                if let Some(total_str) = s.rsplit('/').next() {
                    if let Ok(total) = total_str.parse::<u64>() {
                        return Ok((total, true, filename));
                    }
                }
            }
        }
    }
    // 还是不知道大小：走单线程流式下载，边下边定名
    Ok((0, false, filename))
}

/// 解析 Content-Disposition 里服务器建议的文件名。
/// 优先 RFC 5987 的 filename*=UTF-8''%E4%B8%AD%E6%96%87.exe，其次 filename="xxx.exe" / filename=xxx.exe。
/// 返回清理过的纯文件名（去掉路径分隔符），拿不到返回 None。
pub fn parse_disposition_filename(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let v = headers.get("content-disposition")?.to_str().ok()?;
    // filename*=UTF-8''xxx（百分号编码，先解码）
    if let Some(rest) = v.split("filename*=").nth(1) {
        let val = rest.split(';').next().unwrap_or("").trim().trim_matches('"');
        let enc = val
            .strip_prefix("UTF-8''")
            .or_else(|| val.strip_prefix("utf-8''"))
            .unwrap_or(val);
        let clean = sanitize_filename(&percent_decode(enc));
        if !clean.is_empty() {
            return Some(clean);
        }
    }
    if let Some(rest) = v.split("filename=").nth(1) {
        let val = rest.split(';').next().unwrap_or("").trim().trim_matches('"').trim();
        let clean = sanitize_filename(val);
        if !clean.is_empty() {
            return Some(clean);
        }
    }
    None
}

fn sanitize_filename(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 32 => '_',
            c => c,
        })
        .collect::<String>()
        .trim()
        .trim_matches('.')
        .to_string()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 默认 User-Agent（GUI 设置里可以改）
pub const DEFAULT_UA: &str = "HapRDL/0.8.0";

/// 向服务器要 Content-Disposition 里的文件名：先 HEAD，拿不到再 GET Range 0-0。
/// 很多下载站的链接本身没文件名（比如 /1109824?module=download…），真名只在响应头里。
pub async fn suggested_filename(url: &str, auth: Option<&str>, ua: Option<&str>) -> Option<String> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(token) = auth {
        if let Ok(v) = format!("Bearer {}", token).parse() {
            headers.insert(reqwest::header::AUTHORIZATION, v);
        }
    }
    let client = Client::builder()
        .user_agent(ua.unwrap_or(DEFAULT_UA))
        .default_headers(headers)
        .build()
        .ok()?;
    if let Ok(r) = client.head(url).send().await {
        if let Some(name) = parse_disposition_filename(r.headers()) {
            return Some(name);
        }
    }
    // HEAD 没给：GET 前 1 个字节试试（有些站只在 GET 响应里带这个头）
    if let Ok(r) = client.get(url).header(RANGE, "bytes=0-0").send().await {
        if let Some(name) = parse_disposition_filename(r.headers()) {
            return Some(name);
        }
    }
    None
}

/// 读文件头魔数认类型：MZ→exe、%PDF→pdf、PK→zip、PNG/JPG/GIF/WEBP、ftyp→mp4、gz/7z/rar/tar。
/// 认不出返回 None；ELF（Linux 可执行文件）故意不认——它本来就没后缀。
async fn sniff_extension(out: &Path) -> Option<&'static str> {
    use tokio::io::AsyncReadExt;
    let mut f = tokio::fs::File::open(out).await.ok()?;
    let mut buf = [0u8; 512];
    let n = f.read(&mut buf).await.ok()?;
    let b = &buf[..n];
    if b.starts_with(b"MZ") {
        return Some("exe");
    }
    if b.starts_with(b"%PDF") {
        return Some("pdf");
    }
    if b.starts_with(b"\x89PNG") {
        return Some("png");
    }
    if b.starts_with(b"\xFF\xD8\xFF") {
        return Some("jpg");
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if b.starts_with(b"PK\x03\x04") || b.starts_with(b"PK\x05\x06") {
        return Some("zip");
    }
    if b.starts_with(b"\x1F\x8B") {
        return Some("gz");
    }
    if b.starts_with(b"7z\xBC\xAF\x27\x1C") {
        return Some("7z");
    }
    if b.starts_with(b"Rar!\x1A\x07\x00") {
        return Some("rar");
    }
    if n >= 262 && &b[257..262] == b"ustar" {
        return Some("tar");
    }
    // RIFF....WEBP
    if b.starts_with(b"RIFF") && n >= 12 && &b[8..12] == b"WEBP" {
        return Some("webp");
    }
    // ....ftyp....（MP4/MOV，第 5~8 字节是 ftyp）
    if n >= 8 && &b[4..8] == b"ftyp" {
        return Some("mp4");
    }
    None
}

/// 下完后补后缀：文件名没后缀时，按文件头魔数认类型并改名（比如 1109824 → 1109824.exe）。
/// 已有后缀、认不出类型、文件不存在时，原样返回。
pub async fn complete_extension(out: &Path) -> Result<PathBuf> {
    if out.extension().is_some() {
        return Ok(out.to_path_buf());
    }
    let ext = match sniff_extension(out).await {
        Some(e) => e,
        None => return Ok(out.to_path_buf()),
    };
    let mut new = out.as_os_str().to_os_string();
    new.push(format!(".{}", ext));
    let new_path = PathBuf::from(new);
    tokio::fs::rename(out, &new_path).await?;
    Ok(new_path)
}

async fn download_segment(
    client: Client,
    url: String,
    seg: Segment,
    part: PathBuf,
    downloaded: Arc<AtomicU64>,
    progress_cb: Arc<dyn Fn(u64, u64) + Send + Sync>,
    shared: Arc<std::sync::Mutex<Vec<Segment>>>,
    seg_idx: usize,
    limiter: Option<Arc<RateLimiter>>,
    cancel: &Option<Arc<AtomicBool>>,
) -> Result<Segment> {
    let mut seg = seg;
    let mut attempt = 0;
    loop {
        attempt += 1;
        // 重试时从共享状态读最新 done，不丢已下的块
        if let Ok(g) = shared.lock() {
            if let Some(cur) = g.get(seg_idx) {
                seg.done = cur.done;
            }
        }
        let start = seg.start + seg.done;
        if start > seg.end {
            return Ok(seg);
        }
        let range = format!("bytes={}-{}", start, seg.end);
        let resp = client
            .get(&url)
            .header(RANGE, range)
            .send()
            .await
            .with_context(|| format!("段 {}-{} 请求失败（第 {} 次）", seg.start, seg.end, attempt))?;
        if resp.status().as_u16() != 206 {
            return Err(anyhow!(
                "服务器对 Range 请求回了 {}，不是 206，分段下载不可用",
                resp.status()
            ));
        }
        let mut file = OpenOptions::new()
            .write(true)
            .open(&part)
            .await
            .context("打开 .part 文件失败")?;
        file.seek(std::io::SeekFrom::Start(start)).await?;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            if is_cancelled(cancel) {
                return Err(stopped_err());
            }
            let chunk = chunk.context("读取分段数据失败")?;
            // 限速：在写盘前拿令牌，拿不到就等；下一块数据也会被拖住，
            // 所以实际速度就是限速（全局共享，多线程加起来不超过限速）
            if let Some(l) = &limiter {
                l.acquire(chunk.len() as u64).await;
            }
            file.write_all(&chunk).await?;
            seg.done += chunk.len() as u64;
            // 每块都同步到共享状态，后台保存任务每秒落盘，Ctrl+C 也不丢段内进度
            if let Ok(mut g) = shared.lock() {
                if let Some(cur) = g.get_mut(seg_idx) {
                    cur.done = seg.done;
                }
            }
            downloaded.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            progress_cb(downloaded.load(Ordering::Relaxed), 0);
        }
        file.flush().await?;
        return Ok(seg);
    }
}

pub async fn download(
    url: &str,
    out: &Path,
    threads: usize,
    progress_cb: Arc<dyn Fn(u64, u64) + Send + Sync>,
    limiter: Option<Arc<RateLimiter>>,
    auth: Option<&str>,
    ua: Option<&str>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<PathBuf> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(token) = auth {
        // HuggingFace 私有/受限模型：HF_TOKEN
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", token).parse().context("HF_TOKEN 格式不对")?,
        );
    }
    let client = Client::builder()
        .user_agent(ua.unwrap_or(DEFAULT_UA))
        .default_headers(headers)
        .build()?;
    let (total, range_ok, _name) = probe(&client, url).await?;
    let part = TaskState::part_path(out);

    // 小文件 / 不支持 Range / 未知大小：单线程 + Range 续传
    if total == 0 || !range_ok || total < 8 * 1024 * 1024 || threads <= 1 {
        let p = download_single(&client, url, out, &part, total, progress_cb, limiter, &cancel).await?;
        return complete_extension(&p).await;
    }

    // 多线程分段（V1.1：小分片 + 工作队列，不是 V1 的一线程一片）
    let threads = threads.clamp(1, 64); // 跟 TDM Fast 一样，上限 64，不是建议值
    let mut state = match TaskState::load(out) {
        Some(s) if s.url == url && s.total == total => s,
        _ => {
            // 新任务：预分配文件，避免边下边扩
            let f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&part)
                .await?;
            f.set_len(total).await?;
            drop(f);
            // V1.1 分片：目标 threads*8 片，片大小 clamp 到 256KB~4MB。
            // 70MB + 8 线程 → 约 1MB/片，64 片；1GB → 4MB/片，256 片。
            // 片小，慢片拖尾最多 4MB；快的 worker 会多拿片，天然负载均衡。
            let target_pieces = (threads * 8) as u64;
            let piece_size = (total / target_pieces).clamp(256 * 1024, 4 * 1024 * 1024);
            let num_pieces = (total + piece_size - 1) / piece_size;
            let mut segs = Vec::new();
            for i in 0..num_pieces {
                let start = i * piece_size;
                let end = ((i + 1) * piece_size - 1).min(total - 1);
                segs.push(Segment { start, end, done: 0 });
            }
            TaskState { url: url.to_string(), total, segments: segs }
        }
    };
    state.save(out)?;
    let downloaded0 = state.downloaded();
    let downloaded = Arc::new(AtomicU64::new(downloaded0));
    progress_cb(downloaded0, total);

    // 共享段状态 + 每秒落盘：Ctrl+C 中断后，重跑能从段内进度续传，不是从段头重下
    let shared: Arc<std::sync::Mutex<Vec<Segment>>> =
        Arc::new(std::sync::Mutex::new(state.segments.clone()));
    let saver_shared = shared.clone();
    let saver_out = out.to_path_buf();
    let saver_url = url.to_string();
    let saver = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let segs = saver_shared.lock().map(|g| g.clone()).unwrap_or_default();
            let s = TaskState { url: saver_url.clone(), total, segments: segs };
            let _ = s.save(&saver_out);
        }
    });

    // V1.1 工作队列：未完成片的下标先进先出，N 个 worker 循环取片。
    // 快的 worker 下完一片立刻取下一片（连接复用，不重建连接）；
    // 慢的片只有 2~4MB，不会像 V1 那样一整个大段拖尾。
    let queue: Arc<std::sync::Mutex<std::collections::VecDeque<usize>>> =
        Arc::new(std::sync::Mutex::new(
            state
                .segments
                .iter()
                .enumerate()
                .filter(|(_, s)| s.done < s.end - s.start + 1)
                .map(|(i, _)| i)
                .collect(),
        ));
    let mut handles = Vec::new();
    for _ in 0..threads {
        let c = client.clone();
        let u = url.to_string();
        let p = part.clone();
        let d = downloaded.clone();
        let cb = progress_cb.clone();
        let sh = shared.clone();
        let q = queue.clone();
        let lim = limiter.clone();
        let cancel = cancel.clone();
        handles.push(tokio::spawn(async move {
            loop {
                let idx = {
                    let mut g = match q.lock() {
                        Ok(g) => g,
                        Err(_) => return Err(anyhow!("工作队列锁中毒")),
                    };
                    match g.pop_front() {
                        Some(i) => i,
                        None => return Ok::<(), anyhow::Error>(()),
                    }
                };
                let seg = {
                    let g = sh.lock().map_err(|_| anyhow!("段状态锁中毒"))?;
                    g[idx].clone()
                };
                // 每片最多重试 3 次，重试从共享状态的最新 done 开始；
                // 点了暂停/取消不重试，直接停（不然每片还要白等 3 次）
                let mut last_err = None;
                let mut ok = false;
                for _ in 0..3 {
                    if is_cancelled(&cancel) {
                        return Err(stopped_err());
                    }
                    match download_segment(c.clone(), u.clone(), seg.clone(), p.clone(), d.clone(), cb.clone(), sh.clone(), idx, lim.clone(), &cancel).await {
                        Ok(_) => {
                            ok = true;
                            break;
                        }
                        Err(e) => {
                            last_err = Some(e);
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        }
                    }
                }
                if !ok {
                    return Err(last_err.unwrap_or_else(|| anyhow!("片 {} 下载失败", idx)));
                }
            }
        }));
    }
    // 等所有 worker：一个失败（或点了暂停/取消）就让其余的也停下，
    // 别让它们在后台继续写 .part；最后不管成败都落盘一次，
    // 不然暂停 1 秒内重跑会丢进度（平时是 saver 每秒才落盘）。
    let mut first_err: Option<anyhow::Error> = None;
    for h in handles {
        if first_err.is_none() {
            match h.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => first_err = Some(e),
                Err(e) => first_err = Some(anyhow!("worker 任务异常：{}", e)),
            }
        } else {
            h.abort();
            let _ = h.await;
        }
    }
    saver.abort();
    // 最终状态以共享状态为准（段内进度也已同步进来）
    if let Ok(g) = shared.lock() {
        state.segments = g.clone();
    }
    let _ = state.save(out);
    if let Some(e) = first_err {
        return Err(e);
    }
    // 校验总量
    let got = state.downloaded();
    if got != total {
        return Err(anyhow!("下载不完整：已下 {} / 总 {}，请重新运行续传", got, total));
    }
    tokio::fs::rename(&part, out).await?;
    let _ = std::fs::remove_file(TaskState::state_path(out));
    complete_extension(out).await
}

async fn download_single(
    client: &Client,
    url: &str,
    out: &Path,
    part: &Path,
    total: u64,
    progress_cb: Arc<dyn Fn(u64, u64) + Send + Sync>,
    limiter: Option<Arc<RateLimiter>>,
    cancel: &Option<Arc<AtomicBool>>,
) -> Result<PathBuf> {
    let already = if part.exists() {
        tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };
    let mut req = client.get(url);
    if already > 0 && total > 0 && already < total {
        req = req.header(RANGE, format!("bytes={}-", already));
    }
    let resp = req.send().await?;
    let status = resp.status().as_u16();
    let (mut file, mut base) = if status == 206 {
        // 续传
        let f = OpenOptions::new().create(true).append(true).open(part).await?;
        (f, already)
    } else if status == 200 {
        // 服务器忽略 Range：从头重下，不能追加
        if already > 0 {
            tokio::fs::remove_file(part).await.ok();
        }
        let f = OpenOptions::new().create(true).write(true).truncate(true).open(part).await?;
        (f, 0)
    } else {
        return Err(anyhow!("下载请求失败，HTTP {}", status));
    };
    let total = if total > 0 { total } else { resp.content_length().unwrap_or(0) };
    progress_cb(base, total);
    let downloaded = Arc::new(AtomicU64::new(base));
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if is_cancelled(cancel) {
            return Err(stopped_err());
        }
        let chunk = chunk?;
        if let Some(l) = &limiter {
            l.acquire(chunk.len() as u64).await;
        }
        file.write_all(&chunk).await?;
        base += chunk.len() as u64;
        downloaded.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        progress_cb(base, total);
    }
    file.flush().await?;
    drop(file);
    tokio::fs::rename(part, out).await?;
    let _ = std::fs::remove_file(TaskState::state_path(out));
    Ok(out.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use std::sync::atomic::AtomicBool;

    /// 本地 Range 服务器：确定性内容，支持 HEAD + Range 206，专门测暂停/续传。
    fn test_data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    async fn serve_range(
        headers: HeaderMap,
        axum::extract::State(data): axum::extract::State<Arc<Vec<u8>>>,
    ) -> Response {
        let total = data.len() as u64;
        let mut hm = HeaderMap::new();
        hm.insert("accept-ranges", "bytes".parse().unwrap());
        hm.insert("content-length", total.to_string().parse().unwrap());
        if let Some(r) = headers.get("range").and_then(|v| v.to_str().ok()) {
            // bytes=start-end
            let spec = r.strip_prefix("bytes=").unwrap_or("");
            let mut it = spec.split('-');
            let start: u64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let end: u64 = it
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(total - 1)
                .min(total - 1);
            hm.insert(
                "content-range",
                format!("bytes {}-{}/{}", start, end, total).parse().unwrap(),
            );
            hm.insert("content-length", (end - start + 1).to_string().parse().unwrap());
            let body = data[start as usize..=end as usize].to_vec();
            return (StatusCode::PARTIAL_CONTENT, hm, Body::from(body)).into_response();
        }
        (StatusCode::OK, hm, Body::from(data.to_vec())).into_response()
    }

    async fn start_server(data: Vec<u8>) -> String {
        let app = axum::Router::new()
            .route("/file.bin", get(serve_range))
            .with_state(Arc::new(data));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{}/file.bin", addr)
    }

    fn noop_cb() -> Arc<dyn Fn(u64, u64) + Send + Sync> {
        Arc::new(|_, _| {})
    }

    #[tokio::test]
    async fn cancel_mid_download_then_resume() {
        // 20MB 走多线程分段：下到 5MB 就取消，再重跑要从断点续上传完，内容和源文件一致
        let data = test_data(20 * 1024 * 1024);
        let url = start_server(data.clone()).await;
        let dir = std::env::temp_dir().join(format!("haprdl-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("file.bin");

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_cb = cancel.clone();
        let cb: Arc<dyn Fn(u64, u64) + Send + Sync> = Arc::new(move |cur, _| {
            if cur > 5 * 1024 * 1024 {
                cancel_cb.store(true, Ordering::Relaxed);
            }
        });
        let r = download(&url, &out, 4, cb, None, None, None, Some(cancel)).await;
        assert!(r.is_err(), "取消后 download 应该返回 Err");
        // .part 是预分配满大小的，看长度没用；断点状态在 .json 里
        let state = TaskState::load(&out).expect("断点 .json 应该还在");
        let got = state.downloaded();
        assert!(got > 0 && got < 20 * 1024 * 1024, "断点状态应该是没下完的部分，实际 {}", got);

        // 不取消重跑：从断点续传，下完内容一致
        let r2 = download(&url, &out, 4, noop_cb(), None, None, None, None).await;
        assert!(r2.is_ok(), "续传应该成功：{:?}", r2.err());
        let got = std::fs::read(&out).unwrap();
        assert_eq!(got, data, "续传后的文件内容必须和源文件一致");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancel_single_thread_path() {
        // 5MB 走单线程：同样能中途取消
        let data = test_data(5 * 1024 * 1024);
        let url = start_server(data).await;
        let dir = std::env::temp_dir().join(format!("haprdl-cancel1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("small.bin");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_cb = cancel.clone();
        let cb: Arc<dyn Fn(u64, u64) + Send + Sync> = Arc::new(move |cur, _| {
            if cur > 1024 * 1024 {
                cancel_cb.store(true, Ordering::Relaxed);
            }
        });
        let r = download(&url, &out, 1, cb, None, None, None, Some(cancel)).await;
        assert!(r.is_err(), "单线程取消后也应该返回 Err");
        assert!(!out.exists(), "单线程取消后成品文件不应该出现");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
