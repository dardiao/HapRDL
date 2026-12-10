//! 流媒体下载（V2）：HLS (.m3u8) + DASH (.mpd)
//!
//! 只做公开的、没 DRM 的流：
//! - HLS：主播放列表按 BANDWIDTH 选清晰度（或 --quality 限高），
//!   分片并发下，AES-128 加密的用 KEY 解密（CBC，IV 来自标签或片序号），
//!   最后 ffmpeg 合并，没 ffmpeg 时 TS 直接二进制拼接。
//! - DASH：MPD 里按 bandwidth 选视频 + 音频 Representation，
//!   SegmentTemplate ($RepresentationID$ / $Number$) 拉分片，ffmpeg 合并音视频。
//!
//! 不做的：DRM（Widevine/FairPlay）、直播（只有 VOD 的 .m3u8/.mpd，
//! 有 #EXT-X-ENDLIST 或 MPD type=static 才下）、需要登录 Cookie 的站。
//! 那些站走 yt-dlp（V3 的视频嗅探），不在这里重写。

use crate::limiter::RateLimiter;
use anyhow::{anyhow, Context, Result};
use aes::Aes128;
use aes::cipher::KeyIvInit;
use cbc::Decryptor;
use reqwest::Client;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

// 取消标志复用 engine 的：GUI 点了暂停/取消时置位，分片循环里查，立刻停；
// 流媒体没有断点续传，停了就是放弃这次进度，继续 = 从头重下，临时分片目录会清掉。
type CancelFlag = Option<Arc<AtomicBool>>;

type Aes128Cbc = Decryptor<Aes128>;

/// 分片临时目录：输出文件旁边，`.<文件名>.rdl-tmp-<随机>`，成功后删掉
fn tmp_dir_for(out: &Path) -> PathBuf {
    let stem = out
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "stream".to_string());
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty());
    let dir = format!(".{}-rdl-tmp-{}", stem, random_suffix());
    match parent {
        Some(p) => p.join(dir),
        None => PathBuf::from(dir),
    }
}

fn random_suffix() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}", n % 0xffffff)
}

pub fn is_stream_url(url: &str) -> bool {
    let base = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    base.ends_with(".m3u8") || base.ends_with(".mpd")
}

fn resolve(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    match url::Url::parse(base).and_then(|b| b.join(rel)) {
        Ok(u) => u.to_string(),
        Err(_) => rel.to_string(),
    }
}

async fn fetch_text(client: &Client, url: &str) -> Result<String> {
    let resp = client
        .get(url)
        .header("User-Agent", "rust-downloader/0.6.5")
        .send()
        .await
        .with_context(|| format!("拉播放列表失败：{}", url))?;
    if !resp.status().is_success() {
        return Err(anyhow!("拉播放列表失败，HTTP {}：{}", resp.status(), url));
    }
    Ok(resp.text().await?)
}

async fn fetch_bytes(client: &Client, url: &str, limiter: &Option<Arc<RateLimiter>>) -> Result<Vec<u8>> {
    let mut last_err = None;
    for _ in 0..3 {
        match client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => {
                let mut out = Vec::new();
                let mut stream = resp.bytes_stream();
                use futures_util::StreamExt;
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk?;
                    if let Some(l) = limiter {
                        l.acquire(chunk.len() as u64).await;
                    }
                    out.extend_from_slice(&chunk);
                }
                return Ok(out);
            }
            Ok(resp) => last_err = Some(anyhow!("HTTP {}", resp.status())),
            Err(e) => last_err = Some(anyhow!("{}", e)),
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    Err(last_err.unwrap_or_else(|| anyhow!("下载失败：{}", url)))
}

pub(crate) fn ffmpeg_available() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn parse_attr(line: &str, key: &str) -> Option<String> {
    // 在 #EXT-X-XXX:KEY="v",BANDWIDTH=123 这种逗号分隔里找 KEY=...
    // 注意第一段前面带标签（如 #EXT-X-KEY:METHOD=AES-128），不能用 strip_prefix
    let needle = format!("{}=", key);
    for part in line.split(',') {
        let part = part.trim();
        if let Some(idx) = part.find(&needle) {
            let v = &part[idx + needle.len()..];
            return Some(v.trim_matches('"').to_string());
        }
    }
    None
}

// ---------------- HLS ----------------

#[derive(Debug, Clone)]
struct HlsSegment {
    url: String,
    seq: u64,
    key_uri: Option<String>,
    iv: Option<[u8; 16]>,
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let hex = s.strip_prefix("0x").or(Some(s))?;
    if hex.len() != 32 {
        return None;
    }
    let mut iv = [0u8; 16];
    for i in 0..16 {
        iv[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(iv)
}

fn decrypt_aes128(data: &[u8], key: &[u8], iv: &[u8; 16]) -> Result<Vec<u8>> {
    use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut};
    let pt = Aes128Cbc::new_from_slices(key, iv)
        .map_err(|e| anyhow!("AES 初始化失败：{}", e))?
        .decrypt_padded_vec_mut::<Pkcs7>(data)
        .map_err(|e| anyhow!("AES 解密失败：{}", e))?;
    Ok(pt)
}

async fn download_hls(
    client: &Client,
    url: &str,
    out: &Path,
    threads: usize,
    quality: Option<u32>,
    limiter: &Option<Arc<RateLimiter>>,
    progress_cb: Arc<dyn Fn(u64, u64) + Send + Sync>,
    cancel: CancelFlag,
) -> Result<PathBuf> {
    let mut playlist_url = url.to_string();
    let mut text = fetch_text(client, &playlist_url).await?;
    // 主播放列表：选清晰度（按短边算：竖屏 1080x1920 也是 1080p）
    if text.contains("#EXT-X-STREAM-INF") {
        let mut best: Option<(u64, u32, String)> = None; // (bandwidth, short_side, uri)
        let mut lines = text.lines().peekable();
        while let Some(line) = lines.next() {
            if line.starts_with("#EXT-X-STREAM-INF") {
                let bw: u64 = parse_attr(line, "BANDWIDTH").and_then(|s| s.parse().ok()).unwrap_or(0);
                let dim = parse_resolution_dim(line);
                if let Some(uri) = lines.next() {
                    let uri = uri.trim().to_string();
                    let ok = match quality {
                        Some(q) => dim <= q,
                        None => true,
                    };
                    if ok && best.as_ref().map(|(b, _, _)| bw > *b).unwrap_or(true) {
                        best = Some((bw, dim, uri));
                    }
                }
            }
        }
        let (_, dim, uri) = best
            .or_else(|| {
                // --quality 太低，谁都不满足：退回最低清晰度
                let mut lowest: Option<(u64, u32, String)> = None;
                let mut lines = text.lines().peekable();
                while let Some(line) = lines.next() {
                    if line.starts_with("#EXT-X-STREAM-INF") {
                        let bw: u64 = parse_attr(line, "BANDWIDTH").and_then(|s| s.parse().ok()).unwrap_or(0);
                        let d = parse_resolution_dim(line);
                        if let Some(u) = lines.next() {
                            if lowest.as_ref().map(|(b, _, _)| bw < *b).unwrap_or(true) {
                                lowest = Some((bw, d, u.trim().to_string()));
                            }
                        }
                    }
                }
                lowest
            })
            .ok_or_else(|| anyhow!("主播放列表里没有找到视频流"))?;
        println!("HLS 清晰度：{}p", dim);
        playlist_url = resolve(&playlist_url, &uri);
        text = fetch_text(client, &playlist_url).await?;
    }
    // 媒体播放列表：分片 + KEY
    let mut segments: Vec<HlsSegment> = Vec::new();
    let mut cur_key: Option<String> = None;
    let mut cur_iv: Option<[u8; 16]> = None;
    let mut seq: u64 = 0;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            // 起始序号：IV 没给时默认用片序号，所以要从这里开始数
            seq = v.trim().parse().unwrap_or(0);
        } else if line.starts_with("#EXT-X-KEY:") {
            let method = parse_attr(line, "METHOD").unwrap_or_default();
            if method == "AES-128" {
                cur_key = parse_attr(line, "URI").map(|u| resolve(&playlist_url, &u));
                cur_iv = parse_attr(line, "IV").and_then(|s| parse_iv(&s));
            } else if method == "NONE" {
                cur_key = None;
                cur_iv = None;
            } else {
                return Err(anyhow!("不支持的 HLS 加密方式：{}（只支持 AES-128，DRM 的下不了）", method));
            }
        } else if line.starts_with("#EXT-X-MAP:") {
            // fMP4 初始化段：V2 先不支持，明确报错，不出坏文件
            return Err(anyhow!("这个 HLS 是 fMP4（#EXT-X-MAP），流媒体引擎只支持 TS 分片；可改用 rdl yt <链接>（yt-dlp 原生下载）"));
        } else if !line.is_empty() && !line.starts_with('#') {
            segments.push(HlsSegment {
                url: resolve(&playlist_url, line),
                seq,
                key_uri: cur_key.clone(),
                iv: cur_iv,
            });
            seq += 1;
        }
    }
    if segments.is_empty() {
        return Err(anyhow!("播放列表里没有分片（可能是直播流，只支持 VOD）"));
    }
    println!("HLS 分片：{} 个", segments.len());
    download_segments(client, &segments, out, threads, limiter, progress_cb, true, cancel).await
}

async fn download_segments(
    client: &Client,
    segments: &[HlsSegment],
    out: &Path,
    threads: usize,
    limiter: &Option<Arc<RateLimiter>>,
    progress_cb: Arc<dyn Fn(u64, u64) + Send + Sync>,
    is_ts: bool,
    cancel: CancelFlag,
) -> Result<PathBuf> {
    // 临时分片放输出文件旁边，不放 /tmp：/tmp 经常是小 tmpfs，大视频会写满
    let tmp = tmp_dir_for(out);
    std::fs::create_dir_all(&tmp)?;
    // 先拉所有 KEY（一般只有一个）
    let mut keys: HashMap<String, Vec<u8>> = HashMap::new();
    for seg in segments {
        if let Some(uri) = &seg.key_uri {
            if !keys.contains_key(uri) {
                let k = fetch_bytes(client, uri, limiter).await?;
                if k.len() != 16 {
                    return Err(anyhow!("HLS KEY 长度不对：{} 字节（应为 16）", k.len()));
                }
                keys.insert(uri.clone(), k);
            }
        }
    }
    let downloaded = Arc::new(AtomicU64::new(0));
    let sem = Arc::new(tokio::sync::Semaphore::new(threads.clamp(1, 32)));
    let mut handles = Vec::new();
    for (i, seg) in segments.iter().enumerate() {
        // 点了暂停/取消就不再起新分片；在途的几个分片下完就停
        if crate::engine::is_cancelled(&cancel) {
            break;
        }
        let c = client.clone();
        let seg = seg.clone();
        let key = seg.key_uri.as_ref().and_then(|u| keys.get(u).cloned());
        let tmp = tmp.clone();
        let d = downloaded.clone();
        let cb = progress_cb.clone();
        let lim = limiter.clone();
        let permit = sem.clone().acquire_owned().await?;
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let data = fetch_bytes(&c, &seg.url, &lim).await?;
            let data = match (&key, seg.key_uri.as_ref()) {
                (Some(k), _) => {
                    let iv = seg.iv.unwrap_or_else(|| {
                        // IV 没给时默认用片序号（16 字节大端）
                        let mut iv = [0u8; 16];
                        iv[8..].copy_from_slice(&seg.seq.to_be_bytes());
                        iv
                    });
                    decrypt_aes128(&data, k, &iv)?
                }
                _ => data,
            };
            let path = tmp.join(format!("seg_{:06}.ts", i));
            tokio::fs::write(&path, &data).await?;
            d.fetch_add(data.len() as u64, Ordering::Relaxed);
            cb(d.load(Ordering::Relaxed), 0);
            Ok::<(), anyhow::Error>(())
        }));
    }
    for h in handles {
        h.await??;
    }
    // 在途分片下完了，合并之前再查一次：点了停就不合并，临时目录清掉
    if crate::engine::is_cancelled(&cancel) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(crate::engine::stopped_err());
    }
    // 合并
    if ffmpeg_available() {
        let list_path = tmp.join("list.txt");
        let mut list = String::new();
        for i in 0..segments.len() {
            list.push_str(&format!("file 'seg_{:06}.ts'\n", i));
        }
        std::fs::write(&list_path, list)?;
        let status = std::process::Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "concat", "-safe", "0", "-i"])
            .arg(&list_path)
            .args(["-c", "copy"])
            .arg(out)
            .status()?;
        if !status.success() {
            return Err(anyhow!("ffmpeg 合并失败，分片留在 {}，可手动用 ffmpeg 拼", tmp.display()));
        }
    } else if is_ts {
        // 没 ffmpeg：TS 直接二进制拼接（同一编码参数下能播）
        let mut f = std::fs::File::create(out)?;
        for i in 0..segments.len() {
            let data = std::fs::read(tmp.join(format!("seg_{:06}.ts", i)))?;
            use std::io::Write;
            f.write_all(&data)?;
        }
    } else {
        return Err(anyhow!("没有 ffmpeg，无法合并分片；请安装 ffmpeg 后重试"));
    }
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(out.to_path_buf())
}

// ---------------- DASH ----------------

struct DashRep {
    id: String,
    bandwidth: u64,
    width: u32,
    height: u32,
}

/// RESOLUTION=WxH 里的短边（竖屏 1080x1920 也是 1080p）；一边没给按另一边算。
fn parse_resolution_dim(line: &str) -> u32 {
    match parse_attr(line, "RESOLUTION") {
        Some(r) => {
            let mut it = r.split('x');
            let w: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let h: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            match (w, h) {
                (0, 0) => 0,
                (0, h) => h,
                (w, 0) => w,
                (w, h) => w.min(h),
            }
        }
        None => 0,
    }
}

fn attr<'a>(node: roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    node.attribute(name)
}

async fn download_dash(
    client: &Client,
    url: &str,
    out: &Path,
    threads: usize,
    quality: Option<u32>,
    limiter: &Option<Arc<RateLimiter>>,
    progress_cb: Arc<dyn Fn(u64, u64) + Send + Sync>,
    cancel: CancelFlag,
) -> Result<PathBuf> {
    let text = fetch_text(client, url).await?;
    let doc = roxmltree::Document::parse(&text).context("MPD 解析失败")?;
    let root = doc.root_element();
    // 总时长（秒），用来算分片数：PT634.566S
    let duration_s: f64 = attr(root, "mediaPresentationDuration")
        .and_then(parse_iso8601_secs)
        .unwrap_or(0.0);
    let base = root
        .descendants()
        .find(|n| n.tag_name().name() == "BaseURL")
        .and_then(|n| n.text())
        .unwrap_or("")
        .to_string();
    let mpd_base = if base.is_empty() { url.to_string() } else { resolve(url, &base) };

    let mut video: Option<(DashRep, String, String, u64, u64, u64)> = None; // rep, media_tpl, init_tpl, duration, timescale, start
    let mut audio: Option<(DashRep, String, String, u64, u64, u64)> = None;
    for set in root.descendants().filter(|n| n.tag_name().name() == "AdaptationSet") {
        let mime = attr(set, "mimeType").unwrap_or("");
        let content = attr(set, "contentType").unwrap_or("");
        let is_video = mime.starts_with("video") || content == "video";
        let is_audio = mime.starts_with("audio") || content == "audio";
        if !is_video && !is_audio {
            continue;
        }
        let tpl = match set.descendants().find(|n| n.tag_name().name() == "SegmentTemplate") {
            Some(t) => t,
            None => continue, // SegmentList / SegmentBase 暂不支持
        };
        let media = attr(tpl, "media").unwrap_or("").to_string();
        let init = attr(tpl, "initialization").unwrap_or("").to_string();
        let duration: u64 = attr(tpl, "duration").and_then(|s| s.parse().ok()).unwrap_or(0);
        let timescale: u64 = attr(tpl, "timescale").and_then(|s| s.parse().ok()).unwrap_or(1);
        let start: u64 = attr(tpl, "startNumber").and_then(|s| s.parse().ok()).unwrap_or(1);
        if media.is_empty() || duration == 0 {
            continue;
        }
        for rep in set.descendants().filter(|n| n.tag_name().name() == "Representation") {
            let r = DashRep {
                id: attr(rep, "id").unwrap_or("").to_string(),
                bandwidth: attr(rep, "bandwidth").and_then(|s| s.parse().ok()).unwrap_or(0),
                width: attr(rep, "width").and_then(|s| s.parse().ok()).unwrap_or(0),
                height: attr(rep, "height").and_then(|s| s.parse().ok()).unwrap_or(0),
            };
            let slot = if is_video { &mut video } else { &mut audio };
            // 视频轨按短边过滤（竖屏 1080x1920 也是 1080p）；音频不过滤
            let ok = match (quality, is_video) {
                (Some(q), true) => {
                    let d = match (r.width, r.height) {
                        (0, 0) => 0,
                        (0, h) => h,
                        (w, 0) => w,
                        (w, h) => w.min(h),
                    };
                    d <= q
                }
                _ => true,
            };
            if ok {
                let better = slot.as_ref().map(|(old, _, _, _, _, _)| r.bandwidth > old.bandwidth).unwrap_or(true);
                if better {
                    *slot = Some((r, media.clone(), init.clone(), duration, timescale, start));
                }
            }
        }
    }
    let (vrep, vmedia, vinit, vdur, vts, vstart) = video.ok_or_else(|| anyhow!("MPD 里没有找到视频流（只支持 SegmentTemplate）"))?;
    let vdim = match (vrep.width, vrep.height) {
        (0, 0) => 0,
        (0, h) => h,
        (w, 0) => w,
        (w, h) => w.min(h),
    };
    println!("DASH 视频：{} {}p（{} bps）", vrep.id, vdim, vrep.bandwidth);
    let num_segs = if duration_s > 0.0 {
        ((duration_s * vts as f64) / vdur as f64).ceil() as u64
    } else {
        0
    };
    if num_segs == 0 || num_segs > 10000 {
        return Err(anyhow!("分片数算不出来或太多（{}），这个 MPD 可能不是静态 VOD", num_segs));
    }
    let tmp = tmp_dir_for(out);
    std::fs::create_dir_all(&tmp)?;
    // 视频：init + 分片
    let vdir = tmp.join("video");
    std::fs::create_dir_all(&vdir)?;
    if let Err(e) = download_dash_track(client, &mpd_base, &vrep, &vmedia, &vinit, vdur, vts, vstart, num_segs, &vdir, threads, limiter, progress_cb.clone(), cancel.clone()).await {
        if crate::engine::is_cancelled(&cancel) {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        return Err(e);
    }
    // 音频（有就下，没有就只留视频）
    let mut audio_file: Option<PathBuf> = None;
    if let Some((arep, amedia, ainit, adur, ats, astart)) = audio {
        println!("DASH 音频：{}（{} bps）", arep.id, arep.bandwidth);
        let adir = tmp.join("audio");
        std::fs::create_dir_all(&adir)?;
        let anum = if duration_s > 0.0 { ((duration_s * ats as f64) / adur as f64).ceil() as u64 } else { 0 };
        if anum > 0 && anum <= 10000 {
            if let Err(e) = download_dash_track(client, &mpd_base, &arep, &amedia, &ainit, adur, ats, astart, anum, &adir, threads, limiter, progress_cb.clone(), cancel.clone()).await {
                if crate::engine::is_cancelled(&cancel) {
                    let _ = std::fs::remove_dir_all(&tmp);
                }
                return Err(e);
            }
            audio_file = Some(adir.join("track.mp4"));
        }
    }
    // 合并之前再查一次：点了停就不合并，临时目录清掉
    if crate::engine::is_cancelled(&cancel) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(crate::engine::stopped_err());
    }
    // 合并：必须有 ffmpeg（fMP4 不能二进制拼接）
    if !ffmpeg_available() {
        return Err(anyhow!("DASH 是 fMP4 分片，必须用 ffmpeg 合并；请安装 ffmpeg 后重试（分片留在 {}）", tmp.display()));
    }
    let video_file = vdir.join("track.mp4");
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-y", "-v", "error", "-i"]).arg(&video_file);
    if let Some(a) = &audio_file {
        cmd.arg("-i").arg(a);
        cmd.args(["-c", "copy", "-map", "0:v:0", "-map", "1:a:0"]);
    } else {
        cmd.args(["-c", "copy"]);
    }
    cmd.arg(out);
    let status = cmd.status()?;
    if !status.success() {
        return Err(anyhow!("ffmpeg 合并失败，分片留在 {}", tmp.display()));
    }
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(out.to_path_buf())
}

fn parse_iso8601_secs(s: &str) -> Option<f64> {
    // 只解析 PT634.566S / PT1H2M3.5S 这种
    let s = s.strip_prefix("PT")?;
    let mut total = 0.0;
    let mut num = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            num.push(ch);
        } else {
            let v: f64 = num.parse().ok()?;
            match ch {
                'H' => total += v * 3600.0,
                'M' => total += v * 60.0,
                'S' => total += v,
                _ => return None,
            }
            num.clear();
        }
    }
    Some(total)
}

async fn download_dash_track(
    client: &Client,
    base: &str,
    rep: &DashRep,
    media_tpl: &str,
    init_tpl: &str,
    _duration: u64,
    _timescale: u64,
    start: u64,
    num_segs: u64,
    dir: &Path,
    threads: usize,
    limiter: &Option<Arc<RateLimiter>>,
    progress_cb: Arc<dyn Fn(u64, u64) + Send + Sync>,
    cancel: CancelFlag,
) -> Result<()> {
    let fill = |tpl: &str, n: u64| {
        tpl.replace("$RepresentationID$", &rep.id)
            .replace("$Number$", &n.to_string())
            .replace("$Number%03d$", &format!("{:03}", n))
            .replace("$Number%05d$", &format!("{:05}", n))
    };
    let init_url = resolve(base, &fill(init_tpl, start));
    let init_data = fetch_bytes(client, &init_url, limiter).await?;
    let downloaded = Arc::new(AtomicU64::new(init_data.len() as u64));
    progress_cb(init_data.len() as u64, 0);
    let sem = Arc::new(tokio::sync::Semaphore::new(threads.clamp(1, 32)));
    let mut handles = Vec::new();
    for i in 0..num_segs {
        // 点了暂停/取消就不再起新分片；在途的几个分片下完就停
        if crate::engine::is_cancelled(&cancel) {
            break;
        }
        let n = start + i;
        let seg_url = resolve(base, &fill(media_tpl, n));
        let c = client.clone();
        let lim = limiter.clone();
        let d = downloaded.clone();
        let cb = progress_cb.clone();
        let dir = dir.to_path_buf();
        let permit = sem.clone().acquire_owned().await?;
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let data = fetch_bytes(&c, &seg_url, &lim).await?;
            tokio::fs::write(dir.join(format!("seg_{:06}.m4s", i)), &data).await?;
            d.fetch_add(data.len() as u64, Ordering::Relaxed);
            cb(d.load(Ordering::Relaxed), 0);
            Ok::<(), anyhow::Error>(())
        }));
    }
    for h in handles {
        h.await??;
    }
    // 在途分片下完了，拼 track 之前再查一次：点了停就不拼
    if crate::engine::is_cancelled(&cancel) {
        return Err(crate::engine::stopped_err());
    }
    // init + 分片拼成一个 track 文件（fMP4：init 在前，分片按序拼）
    let mut f = std::fs::File::create(dir.join("track.mp4"))?;
    use std::io::Write;
    f.write_all(&init_data)?;
    for i in 0..num_segs {
        let data = std::fs::read(dir.join(format!("seg_{:06}.m4s", i)))?;
        f.write_all(&data)?;
    }
    Ok(())
}

pub async fn download_stream(
    url: &str,
    out: &Path,
    threads: usize,
    quality: Option<u32>,
    limiter: Option<Arc<RateLimiter>>,
    progress_cb: Arc<dyn Fn(u64, u64) + Send + Sync>,
    cancel: CancelFlag,
) -> Result<PathBuf> {
    let client = Client::builder()
        .user_agent("rust-downloader/0.7.2")
        .build()?;
    let base = url.split('?').next().unwrap_or(url).to_ascii_lowercase();
    if base.ends_with(".m3u8") {
        download_hls(&client, url, out, threads, quality, &limiter, progress_cb, cancel).await
    } else if base.ends_with(".mpd") {
        download_dash(&client, url, out, threads, quality, &limiter, progress_cb, cancel).await
    } else {
        Err(anyhow!("不是 .m3u8 或 .mpd 链接"))
    }
}
