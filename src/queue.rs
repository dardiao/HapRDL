//! 任务队列（V1.2）：add / list / start / remove / clear
//!
//! 存储：~/.haprdl/tasks.json（JSON，一眼能看懂，坏了删掉重建就行）。
//! 状态只有四种：queued / downloading / done / failed。
//! 没有后台守护进程，所以“暂停”就是 Ctrl+C：当前任务的 .part/.json 还在，
//! 下次 `haprdl start` 会从断点续传；load 时把上次残留的 downloading 视为 queued。
//! 失败的任务不堵队，`start` 会跳过它继续下一个，最后汇总告诉你哪个失败了。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Queued,
    Downloading,
    Done,
    Failed,
}

impl TaskStatus {
    pub fn label(&self) -> &'static str {
        match self {
            TaskStatus::Queued => "排队中",
            TaskStatus::Downloading => "下载中",
            TaskStatus::Done => "已完成",
            TaskStatus::Failed => "失败",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub url: String,
    pub output: Option<PathBuf>, // 显式指定的输出文件；None = 自动命名 + 分类归档
    pub threads: usize,
    pub limit: Option<String>, // 原样存限速字符串，执行时再解析
    pub category: String,
    pub status: TaskStatus,
    pub error: Option<String>,
    pub added_at: u64, // unix 秒
}

/// 按扩展名分类：video / music / program / archive / document / image / other
pub fn classify(url_or_name: &str) -> String {
    let name = url_or_name
        .rsplit('/')
        .next()
        .unwrap_or(url_or_name)
        .split('?')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let ext = name.rsplit('.').next().unwrap_or("");
    let video = ["mp4", "mkv", "avi", "mov", "webm", "flv", "wmv", "m3u8"];
    let music = ["mp3", "flac", "wav", "aac", "ogg", "m4a"];
    let program = ["exe", "dmg", "pkg", "apk", "msi", "iso", "img", "appimage"];
    let archive = ["zip", "tar", "gz", "bz2", "xz", "7z", "rar"];
    let document = ["pdf", "doc", "docx", "txt", "md", "epub", "xls", "xlsx", "ppt", "pptx"];
    let image = ["jpg", "jpeg", "png", "gif", "webp", "bmp", "svg"];
    if video.contains(&ext) {
        "video".into()
    } else if music.contains(&ext) {
        "music".into()
    } else if program.contains(&ext) {
        "program".into()
    } else if archive.contains(&ext) {
        "archive".into()
    } else if document.contains(&ext) {
        "document".into()
    } else if image.contains(&ext) {
        "image".into()
    } else {
        "other".into()
    }
}

pub fn filename_from_url(url: &str) -> String {
    url.rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("download.bin")
        .split('?')
        .next()
        .unwrap_or("download.bin")
        .to_string()
}

pub fn store_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".haprdl").join("tasks.json")
}

pub fn load() -> Vec<Task> {
    let p = store_path();
    let data = match std::fs::read(&p) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let mut tasks: Vec<Task> = serde_json::from_slice(&data).unwrap_or_default();
    // 没有守护进程，残留的 downloading 一定是上次 Ctrl+C 留下的，视为排队中
    for t in tasks.iter_mut() {
        if t.status == TaskStatus::Downloading {
            t.status = TaskStatus::Queued;
        }
    }
    tasks
}

pub fn save(tasks: &[Task]) -> Result<()> {
    let p = store_path();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(tasks)?;
    std::fs::write(&p, data).context("写任务队列失败")?;
    Ok(())
}

pub fn new_id() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // 取纳秒时间戳的后 8 位十六进制，够短也不会撞（同一秒内连加也不同纳秒）
    format!("{:08x}", (n % 0xffff_ffff) as u32)
}

/// 任务的实际输出路径：显式 -o 优先；否则 dest_dir/<分类>/<文件名>
pub fn resolve_output(task: &Task, dest_dir: &PathBuf) -> PathBuf {
    if let Some(o) = &task.output {
        return o.clone();
    }
    dest_dir
        .join(&task.category)
        .join(filename_from_url(&task.url))
}
