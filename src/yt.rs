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

pub async fn download_yt(
    page_url: &str,
    output: &Option<PathBuf>,
    threads: usize,
    limit: &Option<String>,
    quality: u32,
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
    let out_dir = match output {
        Some(p) if p.is_dir() => p.clone(),
        _ => PathBuf::from("."),
    };
    let out_file = match output {
        Some(p) if !p.is_dir() => p.clone(),
        _ => out_dir.join(format!("{}.mp4", title)),
    };

    // 1. m3u8 主播放列表 → 自己的 stream 引擎（按上限挑清晰度）
    let mut m3u8_cands: Vec<(u32, String)> = Vec::new();
    for f in &formats {
        let proto = f.protocol.as_deref().unwrap_or("");
        let url = match &f.url {
            Some(u) => u,
            None => continue,
        };
        if proto.contains("m3u8") || url.contains(".m3u8") {
            m3u8_cands.push((f.height.unwrap_or(0), url.clone()));
        }
    }
    if let Some((h, url)) = pick_under_cap(&m3u8_cands, quality) {
        println!("解析到 m3u8（{}p），走流媒体引擎", h);
        let (lim, refill) = crate::limiter::make_limiter(limit)?;
        let (pb, cb) = crate::progress::new_stream_bar();
        let cap = if quality == 0 { None } else { Some(quality) };
        let res = crate::stream::download_stream(&url, &out_file, threads, cap, lim.clone(), cb).await;
        if res.is_ok() { pb.finish_with_message("完成"); } else { pb.abandon_with_message("失败"); }
        if let Some(handle) = refill {
            handle.abort();
        }
        match res {
            Ok(_) => return Ok(out_file),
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
        let (pb, cb) = crate::progress::new_progress_bar();
        let auth = if crate::hf::is_hf_url(&url) { crate::hf::token() } else { None };
        let res = crate::engine::download(&url, &out_file, threads, cb, lim.clone(), auth.as_deref()).await;
        if res.is_ok() { pb.finish_with_message("完成"); } else { pb.abandon_with_message("失败"); }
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
    use super::pick_under_cap;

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
