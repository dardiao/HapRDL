//! 共享进度条：命令行、yt-dlp 解析下载共用
//!
//! 模板和 main.rs 原来的 run_download 一致：百分比 + 已下/总量 + 实时/平均速度 + ETA。
//! 流媒体不知道总量，用只有字节数的版本。

use indicatif::{ProgressBar, ProgressStyle};
use std::sync::Arc;
use std::time::Instant;

pub fn fmt_speed(bps: f64) -> String {
    if bps >= 1024.0 * 1024.0 {
        format!("{:.2} MB/s", bps / 1024.0 / 1024.0)
    } else if bps >= 1024.0 {
        format!("{:.1} KB/s", bps / 1024.0)
    } else if bps >= 1.0 {
        format!("{:.0} B/s", bps)
    } else {
        "0 B/s".to_string()
    }
}

pub fn human_size(n: u64) -> String {
    if n >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", n as f64 / 1024.0 / 1024.0 / 1024.0)
    } else if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / 1024.0 / 1024.0)
    } else if n >= 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{} B", n)
    }
}

/// 已知总量的进度条（普通文件下载）
pub fn new_progress_bar() -> (ProgressBar, Arc<dyn Fn(u64, u64) + Send + Sync>) {
    let pb = ProgressBar::new(0);
    pb.set_style(
        ProgressStyle::with_template("[{bar:40.cyan/blue}] {percent}% {bytes}/{total_bytes} {msg}")
            .unwrap()
            .progress_chars("##-"),
    );
    let start = Instant::now();
    let last = std::sync::Mutex::new((Instant::now(), 0u64));
    let pb_cb = pb.clone();
    let cb: Arc<dyn Fn(u64, u64) + Send + Sync> = Arc::new(move |cur, total| {
        if total > 0 {
            pb_cb.set_length(total);
        }
        pb_cb.set_position(cur);
        let mut g = last.lock().unwrap();
        let now = Instant::now();
        let dt = now.duration_since(g.0).as_secs_f64();
        let db = cur.saturating_sub(g.1) as f64;
        if dt >= 0.5 {
            let speed = if dt > 0.0 { db / dt } else { 0.0 };
            let avg = if start.elapsed().as_secs_f64() > 0.0 {
                cur as f64 / start.elapsed().as_secs_f64()
            } else {
                0.0
            };
            let eta = if speed > 0.0 && total > cur {
                let s = (total - cur) as f64 / speed;
                if s < 60.0 {
                    format!("剩余 {}秒", s as u64)
                } else {
                    format!("剩余 {}分{}秒", s as u64 / 60, s as u64 % 60)
                }
            } else {
                "--".to_string()
            };
            pb_cb.set_message(format!(
                "实时 {} 平均 {} {}",
                fmt_speed(speed),
                fmt_speed(avg),
                eta
            ));
            *g = (now, cur);
        }
    });
    (pb, cb)
}

/// 不知道总量的进度条（流媒体分片）
pub fn new_stream_bar() -> (ProgressBar, Arc<dyn Fn(u64, u64) + Send + Sync>) {
    let pb = ProgressBar::new(0);
    pb.set_style(
        ProgressStyle::with_template("[{bar:40.cyan/blue}] {bytes} {msg}")
            .unwrap()
            .progress_chars("##-"),
    );
    let start = Instant::now();
    let last = std::sync::Mutex::new((Instant::now(), 0u64));
    let pb_cb = pb.clone();
    let cb: Arc<dyn Fn(u64, u64) + Send + Sync> = Arc::new(move |cur, _total| {
        pb_cb.set_position(cur);
        let mut g = last.lock().unwrap();
        let now = Instant::now();
        let dt = now.duration_since(g.0).as_secs_f64();
        let db = cur.saturating_sub(g.1) as f64;
        if dt >= 0.5 {
            let speed = if dt > 0.0 { db / dt } else { 0.0 };
            let avg = if start.elapsed().as_secs_f64() > 0.0 {
                cur as f64 / start.elapsed().as_secs_f64()
            } else {
                0.0
            };
            pb_cb.set_message(format!("实时 {} 平均 {}", fmt_speed(speed), fmt_speed(avg)));
            *g = (now, cur);
        }
    });
    (pb, cb)
}
