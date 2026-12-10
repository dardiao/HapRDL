//! yt-dlp 解析（V3）：`rdl yt <页面链接>`
//!
//! 视频站点的真实地址藏在播放器 JS 里，自己解析不现实，
//! 交给 yt-dlp（它支持 1800+ 站点，和 TDM Fast 一个路子）：
//! 1. `yt-dlp -J` 拿 formats 列表；
//! 2. 有 m3u8 主播放列表 → 走我们自己的 stream 引擎下；
//! 3. 有音画合一的 mp4 直链 → 走 engine 下；
//! 4. 只有分离音视频轨 → 直接让 yt-dlp 自己下并合并（它调 ffmpeg），
//!    不在我们这里重写合并逻辑。
//!
//! yt-dlp 没装会明确报错，不会自动装（brew install yt-dlp / pip install yt-dlp）。

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
struct YtInfo {
    title: Option<String>,
    formats: Option<Vec<YtFormat>>,
}

#[derive(Debug, Deserialize)]
struct YtFormat {
    url: Option<String>,
    ext: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    vcodec: Option<String>,
    acodec: Option<String>,
    protocol: Option<String>,
    format_id: Option<String>,
    tbr: Option<f64>,
    abr: Option<f64>,
}

/// 清晰度的“p”按短边算：横屏 1920x1080 是 1080p，竖屏 1080x1920 也是 1080p。
/// 一边没给就按另一边算，两边都没给按 0（算满足上限）。
fn short_side(f: &YtFormat) -> u32 {
    match (f.width.unwrap_or(0), f.height.unwrap_or(0)) {
        (0, 0) => 0,
        (0, h) => h,
        (w, 0) => w,
        (w, h) => w.min(h),
    }
}

fn check_ytdlp() -> Result<()> {
    let out = std::process::Command::new("yt-dlp")
        .arg("--version")
        .output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        _ => Err(anyhow!(
            "没找到 yt-dlp：Mac 上 `brew install yt-dlp`，或 `pip install yt-dlp`，装好再试"
        )),
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        "video".to_string()
    } else {
        clean.to_string()
    }
}

/// 在上限内挑格式：先取满足 0 < dim <= quality 的最高者；
/// 都不满足（比如只有 2160p）就退回最低清晰度，不让下载直接失败。
/// quality == 0 为不设限；dim == 0（没给尺寸）按满足上限算。
/// 调用方传的是短边（见 short_side），不是高。
fn pick_under_cap(cands: &[(u32, String)], quality: u32) -> Option<(u32, String)> {
    if cands.is_empty() {
        return None;
    }
    let mut under: Vec<&(u32, String)> = cands
        .iter()
        .filter(|(h, _)| quality == 0 || *h == 0 || *h <= quality)
        .collect();
    under.sort_by_key(|(h, _)| *h);
    if let Some(best) = under.last() {
        return Some((*best).clone());
    }
    // 全都高于上限：退回最低清晰度
    let mut sorted: Vec<&(u32, String)> = cands.iter().collect();
    sorted.sort_by_key(|(h, _)| *h);
    sorted.first().map(|c| (*c).clone())
}

/// 从 yt-dlp 的 formats 里挑 m3u8：返回（视频那档（高，地址，是否纯视频），纯音频 m3u8 地址）。
/// video_only 为真时，调用方还要再下音频那档并合并，不然下到的是没声音的文件。
/// 音画合一的 m3u8（vcodec/acodec 都有，或没给）不用另下音频；纯音频按 abr/tbr 挑最高的。
fn pick_m3u8_video_audio(formats: &[YtFormat], quality: u32) -> (Option<(u32, String, bool)>, Option<String>) {
    let mut video_cands: Vec<(u32, String, bool)> = Vec::new(); // (height, url, video_only)
    let mut audio_cands: Vec<(f64, String)> = Vec::new(); // (abr/tbr, url) 纯音频
    for f in formats {
        let proto = f.protocol.as_deref().unwrap_or("");
        let url = match &f.url {
            Some(u) => u.clone(),
            None => continue,
        };
        if !proto.contains("m3u8") && !url.contains(".m3u8") {
            continue;
        }
        let v = f.vcodec.as_deref().unwrap_or("unknown");
        let a = f.acodec.as_deref().unwrap_or("unknown");
        if v == "none" && a != "none" {
            audio_cands.push((f.abr.or(f.tbr).unwrap_or(0.0), url));
        } else {
            // 纯视频（a == "none"）或音画合一（a 有值或没给）；清晰度按短边算
            video_cands.push((short_side(f), url, a == "none"));
        }
    }
    let pairs: Vec<(u32, String)> = video_cands.iter().map(|(h, u, _)| (*h, u.clone())).collect();
    let picked = pick_under_cap(&pairs, quality).and_then(|(h, u)| {
        video_cands
            .iter()
            .find(|(_, uu, _)| *uu == u)
            .map(|(_, _, vo)| (h, u, *vo))
    });
    let audio = audio_cands
        .iter()
        .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, u)| u.clone());
    (picked, audio)
}

/// 直链音画合一格式里挑：按短边上限取最高分（短边*10 + mp4 加 1）；
/// 都不满足上限就退回短边最小的，不让下载直接失败。
fn pick_direct_combined(formats: &[YtFormat], quality: u32) -> Option<String> {
    let mut combined: Vec<(u32, u32, String)> = Vec::new(); // (score, short_side, url)
    for f in formats {
        let url = match &f.url {
            Some(u) => u,
            None => continue,
        };
        // vcodec/acodec 没给（None）一般是直链文件，按音画合一算；
        // 明确标 "none" 的才是纯视频轨/纯音频轨
        let v = f.vcodec.as_deref().unwrap_or("unknown");
        let a = f.acodec.as_deref().unwrap_or("unknown");
        if v != "none" && a != "none" {
            let d = short_side(f);
            let is_mp4 = f.ext.as_deref() == Some("mp4");
            let score = d * 10 + if is_mp4 { 1 } else { 0 };
            combined.push((score, d, url.clone()));
        }
    }
    let mut under: Vec<&(u32, u32, String)> = combined
        .iter()
        .filter(|(_, d, _)| quality == 0 || *d == 0 || *d <= quality)
        .collect();
    under.sort_by_key(|(s, _, _)| *s);
    match under.last() {
        Some((_, _, u)) => Some((*u).clone()),
        None => {
            let mut sorted: Vec<&(u32, u32, String)> = combined.iter().collect();
            sorted.sort_by_key(|(_, d, _)| *d);
            sorted.first().map(|(_, _, u)| (*u).clone())
        }
    }
}

/// 只有分离音视频轨时用：按短边上限挑最好的纯视频轨（format_id）和最好的纯音频轨（format_id），
/// 调用方拿 `-f <视频>+<音频>` 让 yt-dlp 自己下合并。
fn pick_split_tracks(formats: &[YtFormat], quality: u32) -> (Option<String>, Option<String>) {
    let mut video_cands: Vec<(u32, u32, String)> = Vec::new(); // (short_side, score, format_id)
    let mut audio_cands: Vec<(f64, String)> = Vec::new(); // (abr/tbr, format_id)
    for f in formats {
        let Some(fid) = &f.format_id else {
            continue;
        };
        let v = f.vcodec.as_deref().unwrap_or("unknown");
        let a = f.acodec.as_deref().unwrap_or("unknown");
        if v != "none" && a == "none" {
            let d = short_side(f);
            let score = d * 10 + if f.ext.as_deref() == Some("mp4") { 1 } else { 0 };
            video_cands.push((d, score, fid.clone()));
        } else if v == "none" && a != "none" {
            audio_cands.push((f.abr.or(f.tbr).unwrap_or(0.0), fid.clone()));
        }
    }
    // 视频：上限内短边最大的；都不满足退回短边最小的
    let video = {
        let mut under: Vec<&(u32, u32, String)> = video_cands
            .iter()
            .filter(|(d, _, _)| quality == 0 || *d == 0 || *d <= quality)
            .collect();
        under.sort_by_key(|(_, s, _)| *s);
        under
            .last()
            .map(|(_, _, id)| (*id).clone())
            .or_else(|| {
                let mut sorted: Vec<&(u32, u32, String)> = video_cands.iter().collect();
                sorted.sort_by_key(|(d, _, _)| *d);
                sorted.first().map(|(_, _, id)| (*id).clone())
            })
    };
    let audio = audio_cands
        .iter()
        .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(_, id)| id.clone());
    (video, audio)
}

/// 下纯音频 m3u8，ffmpeg 合到视频文件里（-c copy，不重编码）。
/// 合失败、音频下失败、没装 ffmpeg 都只警告，不让整个下载失败——视频文件本身还在。
async fn merge_m3u8_audio(audio_url: &str, out_file: &std::path::Path, threads: usize, limit: &Option<String>) {
    println!("这个 m3u8 只有画面，正在下音频再合并…");
    if !crate::stream::ffmpeg_available() {
        println!("没装 ffmpeg，合不了音视频：视频文件已在 {}（只有画面）", out_file.display());
        return;
    }
    let stem = out_file
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "video".to_string());
    let audio_tmp = out_file.with_file_name(format!(".{}-audio-tmp.mp4", stem));
    let merged_tmp = out_file.with_file_name(format!(".{}-merged-tmp.mp4", stem));
    let noop: Arc<dyn Fn(u64, u64) + Send + Sync> = Arc::new(|_, _| {});
    let res = (|| async {
        let (lim, refill) = crate::limiter::make_limiter(limit)?;
        let r = crate::stream::download_stream(audio_url, &audio_tmp, threads, None, lim.clone(), noop).await;
        if let Some(h) = refill {
            h.abort();
        }
        r
    })()
    .await;
    if let Err(e) = res {
        println!("音频下载失败（{}），留下的只有画面：{}", e, out_file.display());
        let _ = std::fs::remove_file(&audio_tmp);
        return;
    }
    let status = std::process::Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-i"])
        .arg(out_file)
        .arg("-i")
        .arg(&audio_tmp)
        .args(["-c", "copy", "-map", "0:v:0", "-map", "1:a:0"])
        .arg(&merged_tmp)
        .status();
    match status {
        Ok(s) if s.success() => {
            if std::fs::rename(&merged_tmp, out_file).is_ok() {
                println!("音视频已合并");
            } else {
                println!("合并好了但改不回原名，合并后的文件在 {}", merged_tmp.display());
            }
            let _ = std::fs::remove_file(&audio_tmp);
        }
        _ => {
            println!("ffmpeg 合并失败，留下的只有画面：{}（音频临时文件在 {}）", out_file.display(), audio_tmp.display());
            let _ = std::fs::remove_file(&merged_tmp);
        }
    }
}

/// Cookie 的两种给法：浏览器名（--cookies-from-browser）或导出的 cookies.txt 文件（--cookies）。
/// 文件那档最稳：从登录了 YouTube 的浏览器里用“Get cookies.txt LOCALLY”这类扩展导出，
/// 不挑浏览器、不走钥匙串、不依赖浏览器有没有把 Cookie 存到磁盘上。
#[derive(Clone, Debug)]
pub enum CookieSpec {
    Browser(String),
    File(PathBuf),
}

fn cookie_args(spec: &Option<CookieSpec>) -> Vec<String> {
    match spec {
        Some(CookieSpec::Browser(b)) => vec!["--cookies-from-browser".to_string(), b.clone()],
        Some(CookieSpec::File(p)) => vec!["--cookies".to_string(), p.to_string_lossy().to_string()],
        None => vec![],
    }
}

async fn ytdlp_json(args: &[String]) -> Result<std::process::Output> {
    tokio::process::Command::new("yt-dlp")
        .args(args)
        .output()
        .await
        .context("调 yt-dlp 失败")
}

/// yt-dlp 解析页面：先用默认客户端；YouTube 弹“Sign in to confirm you're not a bot”
/// 时换安卓客户端再试（安卓客户端常能绕过，但 SABR 实验可能只剩低清晰度）。
/// 注意：浏览器里登录了不等于 yt-dlp 能用——yt-dlp 是独立进程，读不到浏览器的登录状态，
/// 必须显式传 Cookie 才行。
/// cookies 是 &mut：选的浏览器根本没有 Cookie 库（比如 Edge 没存过 Cookie 文件，
/// yt-dlp 报 could not find ... cookies database）时，不会直接死掉——去掉 Cookie 再试一次，
/// 没登录也可能靠安卓客户端绕过去；回退后调用方拿到的就是更新后的值，
/// 后面原生下载那档也要带同一个 Cookie（或不带），不然又会撞上验证。
/// 返回（JSON 文本，用的客户端：None=默认，Some("android")=安卓）。
async fn fetch_yt_json(page_url: &str, cookies: &mut Option<CookieSpec>) -> Result<(Vec<u8>, Option<&'static str>)> {
    let core: Vec<String> = vec!["-J".to_string(), "--no-playlist".to_string(), "--no-warnings".to_string()];
    let mut attempt: Vec<String> = core.clone();
    attempt.extend(cookie_args(cookies));
    attempt.push(page_url.to_string());
    let out = ytdlp_json(&attempt).await?;
    if out.status.success() {
        return Ok((out.stdout, None));
    }
    let mut err = String::from_utf8_lossy(&out.stderr).into_owned();
    // Cookie 库找不到：去掉 Cookie 再试一次，不要因为这个直接失败
    if cookies.is_some() && err.contains("could not find") && err.contains("cookies") {
        println!("找不到这个浏览器的 Cookie 库（可能没在这个浏览器登录过 YouTube），改用无 Cookie 方式继续…");
        *cookies = None;
        let mut plain: Vec<String> = core.clone();
        plain.push(page_url.to_string());
        let out_b = ytdlp_json(&plain).await?;
        if out_b.status.success() {
            return Ok((out_b.stdout, None));
        }
        err = String::from_utf8_lossy(&out_b.stderr).into_owned();
    }
    if !err.contains("not a bot") {
        return Err(anyhow!("yt-dlp 解析失败：{}", err.trim()));
    }
    println!("YouTube 要求验证登录，换安卓客户端再试（清晰度可能低一些）…");
    let mut retry: Vec<String> = vec!["--extractor-args".to_string(), "youtube:player_client=android".to_string()];
    retry.extend(core.iter().cloned());
    retry.extend(cookie_args(cookies));
    retry.push(page_url.to_string());
    let out2 = ytdlp_json(&retry).await?;
    if out2.status.success() {
        return Ok((out2.stdout, Some("android")));
    }
    let err2 = String::from_utf8_lossy(&out2.stderr).into_owned();
    let hint = if cookies.is_some() {
        "（这个视频 YouTube 要求登录验证，安卓客户端也没绕过；可以换个浏览器，或从登录了 YouTube 的浏览器导出 cookies.txt 再试）"
    } else {
        "（这个视频 YouTube 要求登录验证，安卓客户端也没绕过；可以从登录了 YouTube 的浏览器导出 cookies.txt 再试，或换个网络再试）"
    };
    Err(anyhow!("yt-dlp 解析失败：{}{}", err2.trim(), hint))
}

/// progress：有就把下载进度回写给调用方（GUI 的任务行就靠它刷进度条）；
/// 不填就用空回调，命令行照常用 indicatif 的进度条。
/// 注意：只有 m3u8 / 直链这两档有进度，yt-dlp 原生下载合并那档没有。
pub async fn download_yt(
    page_url: &str,
    output: &Option<PathBuf>,
    threads: usize,
    limit: &Option<String>,
    quality: u32,
    cookies: Option<CookieSpec>,
    progress: Option<Arc<dyn Fn(u64, u64) + Send + Sync>>,
) -> Result<PathBuf> {
    check_ytdlp()?;
    println!("解析：{}", page_url);
    if quality == 0 {
        println!("清晰度：不设限（拿最高）");
    } else {
        println!("清晰度上限：{}p（短边；--quality 可改，0 为不设限）", quality);
    }
    match &cookies {
        Some(CookieSpec::Browser(b)) => {
            println!("用 {} 的登录 Cookie 解析（浏览器要先登录 YouTube）", b)
        }
        Some(CookieSpec::File(p)) => println!("用 cookies.txt 解析：{}", p.display()),
        None => {}
    }
    let mut cookies = cookies;
    let (json, client) = fetch_yt_json(page_url, &mut cookies).await?;
    let info: YtInfo = serde_json::from_slice(&json).context("yt-dlp 返回的 JSON 解析失败")?;
    let title = sanitize_filename(info.title.as_deref().unwrap_or("video"));
    let formats = info.formats.unwrap_or_default();
    if formats.is_empty() {
        return Err(anyhow!("这个页面没找到可下载的视频格式"));
    }
    // GUI 传了进度回调就用它的；命令行没传，各档里现建 indicatif 进度条自己的回调
    let gui_cb = progress;
    let out_dir = match output {
        Some(p) if p.is_dir() => p.clone(),
        _ => PathBuf::from("."),
    };
    let out_file = match output {
        Some(p) if !p.is_dir() => p.clone(),
        _ => out_dir.join(format!("{}.mp4", title)),
    };

    // 1. m3u8 主播放列表 → 自己的 stream 引擎（按上限挑清晰度）
    // YouTube 的 HLS 是音视频分离的：视频 m3u8 只有画面，音频是另一个 m3u8；
    // 只下视频那档就会没声音——视频那档是纯视频时，再下最好的纯音频 m3u8，ffmpeg 合在一起。
    // 音画合一的 m3u8（比如 Mux 测试流）不用另下音频。
    let (picked_video, audio_url) = pick_m3u8_video_audio(&formats, quality);
    if let Some((h, url, video_only)) = picked_video {
        println!("解析到 m3u8（{}p），走流媒体引擎", h);
        let (lim, refill) = crate::limiter::make_limiter(limit)?;
        let (pb, cb) = match gui_cb.clone() {
            Some(g) => (None, g),
            None => {
                let (pb, c) = crate::progress::new_stream_bar();
                (Some(pb), c)
            }
        };
        let cap = if quality == 0 { None } else { Some(quality) };
        let res = crate::stream::download_stream(&url, &out_file, threads, cap, lim.clone(), cb).await;
        if let Some(pb) = pb {
            if res.is_ok() { pb.finish_with_message("完成"); } else { pb.abandon_with_message("失败"); }
        }
        if let Some(handle) = refill {
            handle.abort();
        }
        match res {
            Ok(_) => {
                // 纯视频 + 有音频 m3u8：下音频并合并；合失败不报错，留视频文件并明说
                if video_only {
                    match audio_url {
                        Some(au) => merge_m3u8_audio(&au, &out_file, threads, limit).await,
                        None => println!("这个视频的 m3u8 没找到音频轨，下到的是只有画面的文件"),
                    }
                }
                return Ok(out_file);
            }
            // YouTube 的 HLS 是 fMP4 分片（#EXT-X-MAP），流媒体引擎下不了：
            // 不报错退出，改走下面的直链 / yt-dlp 原生下载
            Err(e) if e.to_string().contains("fMP4") => {
                println!("这个 HLS 是 fMP4 分片，流媒体引擎下不了，改走 yt-dlp 原生下载");
                // stream 引擎可能留了临时目录（.<文件名>-rdl-tmp-<随机>），清理掉
                if let Some(stem) = out_file.file_stem().and_then(|s| s.to_str()) {
                    let parent = out_file
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| PathBuf::from("."));
                    let prefix = format!(".{}-rdl-tmp-", stem);
                    if let Ok(rd) = std::fs::read_dir(&parent) {
                        for ent in rd.flatten() {
                            if ent.file_name().to_string_lossy().starts_with(&prefix) {
                                let _ = std::fs::remove_dir_all(ent.path());
                            }
                        }
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }

    // 2. 音画合一的直链 → 自己的 engine（按短边上限挑）
    if let Some(url) = pick_direct_combined(&formats, quality) {
        println!("解析到直链，走下载引擎：{}", url);
        let (lim, refill) = crate::limiter::make_limiter(limit)?;
        let (pb, cb) = match gui_cb.clone() {
            Some(g) => (None, g),
            None => {
                let (pb, c) = crate::progress::new_progress_bar();
                (Some(pb), c)
            }
        };
        let auth = if crate::hf::is_hf_url(&url) { crate::hf::token() } else { None };
        let res = crate::engine::download(&url, &out_file, threads, cb, lim.clone(), auth.as_deref()).await;
        if let Some(pb) = pb {
            if res.is_ok() { pb.finish_with_message("完成"); } else { pb.abandon_with_message("失败"); }
        }
        if let Some(handle) = refill {
            handle.abort();
        }
        return res;
    }

    // 3. 只有分离音视频轨 → yt-dlp 自己下并合并
    // 清晰度按短边算：yt-dlp 的选择器写不出“短边 ≤ 上限”（height<=1080 会把竖屏 1080x1920 漏掉，
    // width<=1080 又会把横屏 1080p 漏掉），所以直接在 Rust 里按短边挑好 format_id 传进去。
    println!("只有分离音视频轨，让 yt-dlp 自己下载合并（调 ffmpeg）");
    let (vid, aid) = pick_split_tracks(&formats, quality);
    let format_sel = match (vid, aid) {
        (Some(v), Some(a)) => format!("{}+{}", v, a),
        (Some(v), None) => v,
        (None, Some(a)) => a,
        // 拿不到 format_id（基本不会）：退回老的选择器
        (None, None) => if quality == 0 {
            "bv*[ext=mp4]+ba[ext=m4a]/b[ext=mp4]/b".to_string()
        } else {
            format!(
                "bv*[height<={}][ext=mp4]+ba[ext=m4a]/b[height<={}][ext=mp4]/b[height<={}]",
                quality, quality, quality
            )
        },
    };
    // 解析时换了客户端 / 用了 Cookie，这里也要带同一个（Cookie 回退后按回退后的值），
    // 不然原生下载又会撞上验证
    let mut dl_cmd = tokio::process::Command::new("yt-dlp");
    if let Some(c) = client {
        dl_cmd.args(["--extractor-args", &format!("youtube:player_client={}", c)]);
    }
    dl_cmd.args(cookie_args(&cookies));
    let status = dl_cmd
        .args(["-f", &format_sel, "--merge-output-format", "mp4", "-o"])
        .arg(&out_file)
        .arg(page_url)
        .status()
        .await
        .context("调 yt-dlp 下载失败")?;
    if status.success() {
        Ok(out_file)
    } else {
        Err(anyhow!("yt-dlp 下载失败"))
    }
}


#[cfg(test)]
mod tests {
    use super::{pick_direct_combined, pick_m3u8_video_audio, pick_split_tracks, pick_under_cap, short_side, YtFormat};

    fn fmt(url: &str, height: Option<u32>, vcodec: &str, acodec: &str, abr: Option<f64>) -> YtFormat {
        YtFormat {
            url: Some(url.to_string()),
            ext: Some("mp4".to_string()),
            width: None,
            height,
            vcodec: Some(vcodec.to_string()),
            acodec: Some(acodec.to_string()),
            protocol: Some("m3u8_native".to_string()),
            format_id: None,
            tbr: None,
            abr,
        }
    }

    fn fmt_wh(url: &str, width: Option<u32>, height: Option<u32>, vcodec: &str, acodec: &str, format_id: &str) -> YtFormat {
        YtFormat {
            url: Some(url.to_string()),
            ext: Some("mp4".to_string()),
            width,
            height,
            vcodec: Some(vcodec.to_string()),
            acodec: Some(acodec.to_string()),
            protocol: Some("m3u8_native".to_string()),
            format_id: Some(format_id.to_string()),
            tbr: None,
            abr: None,
        }
    }

    #[test]
    fn short_side_uses_min_dimension() {
        // 横屏 1920x1080 和竖屏 1080x1920 都是 1080p
        assert_eq!(short_side(&fmt_wh("a", Some(1920), Some(1080), "avc1", "mp4a", "1")), 1080);
        assert_eq!(short_side(&fmt_wh("a", Some(1080), Some(1920), "avc1", "mp4a", "1")), 1080);
        assert_eq!(short_side(&fmt_wh("a", Some(720), Some(1280), "avc1", "mp4a", "1")), 720);
        // 一边没给按另一边算
        assert_eq!(short_side(&fmt("a", Some(720), "avc1", "mp4a", None)), 720);
        assert_eq!(short_side(&fmt_wh("a", None, None, "avc1", "mp4a", "1")), 0);
    }

    #[test]
    fn portrait_m3u8_picks_1080_short_side() {
        // 竖屏 Shorts：1080x1920 那档短边是 1080，上限 1080 就该拿它，不退到 854p
        let fs = vec![
            fmt_wh("v1080.m3u8", Some(1080), Some(1920), "avc1", "none", "137"),
            fmt_wh("v720.m3u8", Some(720), Some(1280), "avc1", "none", "136"),
            fmt_wh("a.m3u8", None, None, "none", "mp4a", "140"),
        ];
        let (v, a) = pick_m3u8_video_audio(&fs, 1080);
        assert_eq!(v, Some((1080, "v1080.m3u8".to_string(), true)));
        assert_eq!(a, Some("a.m3u8".to_string()));
    }

    #[test]
    fn portrait_direct_combined_picks_short_side() {
        let fs = vec![
            fmt_wh("d1080.mp4", Some(1080), Some(1920), "avc1", "mp4a", "1"),
            fmt_wh("d720.mp4", Some(720), Some(1280), "avc1", "mp4a", "2"),
        ];
        assert_eq!(pick_direct_combined(&fs, 1080), Some("d1080.mp4".to_string()));
        assert_eq!(pick_direct_combined(&fs, 720), Some("d720.mp4".to_string()));
    }

    #[test]
    fn split_tracks_picks_format_ids_by_short_side() {
        // 分离轨：视频按短边挑 format_id，音频按码率挑
        let mut v137 = fmt_wh("", Some(1080), Some(1920), "avc1", "none", "137");
        v137.url = None;
        let mut v136 = fmt_wh("", Some(720), Some(1280), "avc1", "none", "136");
        v136.url = None;
        let mut a140 = fmt_wh("", None, None, "none", "mp4a", "140");
        a140.url = None;
        a140.abr = Some(128.0);
        let fs = vec![v137, v136, a140];
        assert_eq!(pick_split_tracks(&fs, 1080), (Some("137".to_string()), Some("140".to_string())));
        assert_eq!(pick_split_tracks(&fs, 720), (Some("136".to_string()), Some("140".to_string())));
    }

    #[test]
    fn split_av_picks_video_and_best_audio() {
        // YouTube 式：视频 m3u8 纯画面 + 两档纯音频
        let fs = vec![
            fmt("v854.m3u8", Some(854), "avc1", "none", None),
            fmt("a128.m3u8", None, "none", "mp4a", Some(128.0)),
            fmt("a64.m3u8", None, "none", "mp4a", Some(64.0)),
        ];
        let (v, a) = pick_m3u8_video_audio(&fs, 1080);
        assert_eq!(v, Some((854, "v854.m3u8".to_string(), true)));
        assert_eq!(a, Some("a128.m3u8".to_string()));
    }

    #[test]
    fn combined_m3u8_needs_no_audio() {
        // Mux 式：音画合一的 m3u8，不用另下音频
        let fs = vec![fmt("c720.m3u8", Some(720), "avc1", "mp4a", None)];
        let (v, a) = pick_m3u8_video_audio(&fs, 1080);
        assert_eq!(v, Some((720, "c720.m3u8".to_string(), false)));
        assert_eq!(a, None);
    }

    #[test]
    fn video_only_without_audio_track() {
        let fs = vec![fmt("v480.m3u8", Some(480), "avc1", "none", None)];
        let (v, a) = pick_m3u8_video_audio(&fs, 1080);
        assert_eq!(v, Some((480, "v480.m3u8".to_string(), true)));
        assert_eq!(a, None);
    }

    #[test]
    fn audio_only_alone_is_not_a_video() {
        let fs = vec![fmt("a128.m3u8", None, "none", "mp4a", Some(128.0))];
        let (v, a) = pick_m3u8_video_audio(&fs, 1080);
        assert_eq!(v, None);
        assert_eq!(a, Some("a128.m3u8".to_string()));
    }

    fn cands() -> Vec<(u32, String)> {
        vec![
            (2160, "u2160".into()),
            (1080, "u1080".into()),
            (720, "u720".into()),
            (360, "u360".into()),
        ]
    }

    #[test]
    fn under_cap_picks_highest_within() {
        assert_eq!(
            pick_under_cap(&cands(), 1080),
            Some((1080, "u1080".into()))
        );
        assert_eq!(pick_under_cap(&cands(), 360), Some((360, "u360".into())));
    }

    #[test]
    fn all_above_cap_falls_back_to_lowest() {
        assert_eq!(pick_under_cap(&cands(), 144), Some((360, "u360".into())));
    }

    #[test]
    fn zero_means_no_cap() {
        assert_eq!(pick_under_cap(&cands(), 0), Some((2160, "u2160".into())));
    }

    #[test]
    fn unknown_height_counts_as_within_cap() {
        let c = vec![(0, "u0".into()), (2160, "u2160".into())];
        assert_eq!(pick_under_cap(&c, 1080), Some((0, "u0".into())));
    }

    #[test]
    fn empty_candidates_is_none() {
        assert_eq!(pick_under_cap(&[], 1080), None);
    }
}
