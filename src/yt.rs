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
    height: Option<u32>,
    vcodec: Option<String>,
    acodec: Option<String>,
    protocol: Option<String>,
    tbr: Option<f64>,
    abr: Option<f64>,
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

/// 在上限内挑格式：先取满足 0 < height <= quality 的最高者；
/// 都不满足（比如只有 2160p）就退回最低清晰度，不让下载直接失败。
/// quality == 0 为不设限；height == 0（没给高度）按满足上限算。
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
            // 纯视频（a == "none"）或音画合一（a 有值或没给）
            video_cands.push((f.height.unwrap_or(0), url, a == "none"));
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

/// progress：有就把下载进度回写给调用方（GUI 的任务行就靠它刷进度条）；
/// 不填就用空回调，命令行照常用 indicatif 的进度条。
/// 注意：只有 m3u8 / 直链这两档有进度，yt-dlp 原生下载合并那档没有。
pub async fn download_yt(
    page_url: &str,
    output: &Option<PathBuf>,
    threads: usize,
    limit: &Option<String>,
    quality: u32,
    progress: Option<Arc<dyn Fn(u64, u64) + Send + Sync>>,
) -> Result<PathBuf> {
    check_ytdlp()?;
    println!("解析：{}", page_url);
    if quality == 0 {
        println!("清晰度：不设限（拿最高）");
    } else {
        println!("清晰度上限：{}p（--quality 可改，0 为不设限）", quality);
    }
    let out = tokio::process::Command::new("yt-dlp")
        .args(["-J", "--no-playlist", "--no-warnings", page_url])
        .output()
        .await
        .context("调 yt-dlp 失败")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("yt-dlp 解析失败：{}", err.trim()));
    }
    let info: YtInfo = serde_json::from_slice(&out.stdout).context("yt-dlp 返回的 JSON 解析失败")?;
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

    // 2. 音画合一的直链 → 自己的 engine（按上限挑清晰度）
    let mut combined: Vec<(u32, u32, String)> = Vec::new(); // (score, height, url)
    for f in &formats {
        let url = match &f.url {
            Some(u) => u,
            None => continue,
        };
        // vcodec/acodec 没给（None）一般是直链文件，按音画合一算；
        // 明确标 "none" 的才是纯视频轨/纯音频轨
        let v = f.vcodec.as_deref().unwrap_or("unknown");
        let a = f.acodec.as_deref().unwrap_or("unknown");
        if v != "none" && a != "none" {
            let h = f.height.unwrap_or(0);
            let is_mp4 = f.ext.as_deref() == Some("mp4");
            let score = h * 10 + if is_mp4 { 1 } else { 0 };
            combined.push((score, h, url.clone()));
        }
    }
    // 先按清晰度过滤再取最高分；都不满足上限就退回最低清晰度
    let mut under: Vec<&(u32, u32, String)> = combined
        .iter()
        .filter(|(_, h, _)| quality == 0 || *h == 0 || *h <= quality)
        .collect();
    under.sort_by_key(|(s, _, _)| *s);
    let best: Option<(u32, String)> = match under.last() {
        Some((s, _, u)) => Some((*s, (*u).clone())),
        None => {
            let mut sorted: Vec<&(u32, u32, String)> = combined.iter().collect();
            sorted.sort_by_key(|(_, h, _)| *h);
            sorted.first().map(|(s, _, u)| (*s, (*u).clone()))
        }
    };
    if let Some((_, url)) = best {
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

    // 3. 只有分离音视频轨 → yt-dlp 自己下并合并（格式选择器同样按上限挑）
    println!("只有分离音视频轨，让 yt-dlp 自己下载合并（调 ffmpeg）");
    let format_sel = if quality == 0 {
        "bv*[ext=mp4]+ba[ext=m4a]/b[ext=mp4]/b".to_string()
    } else {
        format!(
            "bv*[height<={}][ext=mp4]+ba[ext=m4a]/b[height<={}][ext=mp4]/b[height<={}]",
            quality, quality, quality
        )
    };
    let status = tokio::process::Command::new("yt-dlp")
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
    use super::{pick_m3u8_video_audio, pick_under_cap, YtFormat};

    fn fmt(url: &str, height: Option<u32>, vcodec: &str, acodec: &str, abr: Option<f64>) -> YtFormat {
        YtFormat {
            url: Some(url.to_string()),
            ext: Some("mp4".to_string()),
            height,
            vcodec: Some(vcodec.to_string()),
            acodec: Some(acodec.to_string()),
            protocol: Some("m3u8_native".to_string()),
            tbr: None,
            abr,
        }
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
