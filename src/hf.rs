//! HuggingFace 大模型下载（V2.1）
//!
//! 痛点就三个，逐个解：
//! 1. 签名过期：HF 的 resolve 链接 302 到 CDN（xet-bridge），签名有有效期，
//!    大文件下几个小时会过期。解法是不预解析直链，每次分片请求都走
//!    resolve 链接，让 HF 每次重定向给一个新签名（实测 Range 透过重定向
//!    依然返回 206）。engine 不用改。
//! 2. 线程数：大模型单文件几百 MB 起，默认 8 线程偏少，HF 链接默认 16 线程。
//! 3. 验文件：API 的 tree 接口给 LFS 文件的 sha256（lfs.oid），下完自动校验，
//!    对不上就报错，不留坏文件。
//!
//! 私有/受限模型：设环境变量 HF_TOKEN（和 huggingface_hub 同名），
//! API 和下载都会带 Authorization: Bearer。
//! 不做的：xet 去重下载（hf_xet 那套）、数据集、Spaces，只做模型文件。

use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct HfFile {
    pub path: String,
    pub size: u64,
    /// LFS 文件才有：内容 SHA256；普通小文件没有
    pub sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TreeEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    size: Option<u64>,
    lfs: Option<LfsInfo>,
}

#[derive(Debug, Deserialize)]
struct LfsInfo {
    oid: String,
}

pub fn is_hf_url(url: &str) -> bool {
    url.contains("huggingface.co")
}

/// 和 huggingface_hub 同名的环境变量，私有/受限模型用
pub fn token() -> Option<String> {
    std::env::var("HF_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

fn api_client(token: Option<&str>) -> Result<Client> {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(t) = token {
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", t).parse().context("HF_TOKEN 格式不对")?,
        );
    }
    Client::builder()
        .user_agent(crate::engine::DEFAULT_UA)
        .default_headers(headers)
        .build()
        .map_err(|e| anyhow!("{}", e))
}

/// 查仓库文件列表（tree 接口，带大小和 LFS sha256）
pub async fn list_files(repo: &str, revision: &str) -> Result<Vec<HfFile>> {
    let token = token();
    let client = api_client(token.as_deref())?;
    let url = format!(
        "https://huggingface.co/api/models/{}/tree/{}",
        repo, revision
    );
    let resp = client.get(&url).send().await?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(anyhow!("仓库不存在：{}（或 revision {} 不对）", repo, revision));
    }
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(anyhow!("这个仓库要登录：设 HF_TOKEN 环境变量再试"));
    }
    if !status.is_success() {
        return Err(anyhow!("HF API 失败，HTTP {}", status));
    }
    let entries: Vec<TreeEntry> = resp.json().await?;
    let mut files: Vec<HfFile> = entries
        .into_iter()
        .filter(|e| e.kind == "file")
        .map(|e| HfFile {
            path: e.path,
            size: e.size.unwrap_or(0),
            sha256: e.lfs.map(|l| l.oid),
        })
        .collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// resolve 链接：每次请求 HF 都会 302 到带新签名的 CDN 链接
pub fn resolve_url(repo: &str, file: &str, revision: &str) -> String {
    format!(
        "https://huggingface.co/{}/resolve/{}/{}?download=true",
        repo, revision, file
    )
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// 下完校验 SHA256（只有 LFS 文件有官方值；对不上就报错）
pub fn verify_sha256(path: &std::path::Path, expected: &str) -> Result<()> {
    use sha2::Digest;
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = sha2::Sha256::new();
    // 8MB 缓冲必须放堆上：放栈上会栈溢出（实测崩过一次）
    let mut buf = vec![0u8; 8 * 1024 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let got = hex(&h.finalize());
    if got.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(anyhow!(
            "SHA256 对不上：算出来 {}，官方 {}，文件可能坏了，已保留在原地，请重下",
            got,
            expected
        ))
    }
}
