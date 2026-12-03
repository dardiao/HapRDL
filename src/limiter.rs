//! 限速：令牌桶（V1.2）
//!
//! 做法：桶里最多存 1 秒的量（burst 上限 = 限速值），
//! 每 100ms 补一次（限速/10）。worker 每写一块数据前先拿令牌，
//! 拿不到就睡 20ms 再试。令牌是全局共享的，多线程加起来不超过限速，
//! 不是每线程各限一份。
//!
//! 为什么不用 governor crate：就这点逻辑，自己写 60 行，少一个依赖，
//! 行为也完全可控；精度要求是“平均速度约等于限速”，不是精确到字节。

use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub struct RateLimiter {
    tokens: AtomicU64,
    capacity: u64,
    rate_per_sec: u64,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Arc<Self> {
        Arc::new(Self {
            // 初始给满一桶，刚开始不至于等 100ms 才有第一块
            tokens: AtomicU64::new(bytes_per_sec.min(1024 * 1024)),
            capacity: bytes_per_sec,
            rate_per_sec: bytes_per_sec,
        })
    }

    /// 后台补令牌任务，调用方在下载结束时 abort 掉
    pub fn spawn_refill(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let l = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));
            loop {
                tick.tick().await;
                let add = l.rate_per_sec / 10;
                l.tokens
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                        Some((t + add).min(l.capacity))
                    })
                    .ok();
            }
        })
    }

    /// 拿 n 字节令牌，拿不到就等。n 大于桶容量时按桶容量拿（不会死等）。
    pub async fn acquire(&self, n: u64) {
        let need = n.min(self.capacity).max(1);
        loop {
            let cur = self.tokens.load(Ordering::Relaxed);
            if cur >= need {
                if self
                    .tokens
                    .compare_exchange(cur, cur - need, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    return;
                }
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    }
}

/// 限速字符串 → Option<Arc<RateLimiter>>，并启动补令牌任务；返回 (limiter, refill_handle)
pub fn make_limiter(limit: &Option<String>) -> Result<(Option<Arc<RateLimiter>>, Option<tokio::task::JoinHandle<()>>)> {
    match limit {
        None => Ok((None, None)),
        Some(s) => {
            let bps = parse_limit(s)?;
            let l = RateLimiter::new(bps);
            let h = l.spawn_refill();
            println!("限速：{}（{} 字节/秒）", s, bps);
            Ok((Some(l), Some(h)))
        }
    }
}

/// 解析限速字符串：500、500K、500KB、1M、1MB、2.5M、1MB/s（不分大小写）
/// 返回每秒字节数，最小 1KB/s
pub fn parse_limit(s: &str) -> Result<u64> {
    let t = s.trim().trim_end_matches("/s").trim().to_ascii_uppercase();
    let (num_part, mult) = if let Some(x) = t.strip_suffix("KB") {
        (x, 1024u64)
    } else if let Some(x) = t.strip_suffix("MB") {
        (x, 1024u64 * 1024)
    } else if let Some(x) = t.strip_suffix("GB") {
        (x, 1024u64 * 1024 * 1024)
    } else if let Some(x) = t.strip_suffix('K') {
        (x, 1024u64)
    } else if let Some(x) = t.strip_suffix('M') {
        (x, 1024u64 * 1024)
    } else if let Some(x) = t.strip_suffix('G') {
        (x, 1024u64 * 1024 * 1024)
    } else if let Some(x) = t.strip_suffix('B') {
        (x, 1u64)
    } else {
        (t.as_str(), 1u64)
    };
    let v: f64 = num_part
        .parse()
        .map_err(|_| anyhow!("限速格式不对：{}（例：500K、1M、5MB）", s))?;
    if v <= 0.0 {
        return Err(anyhow!("限速必须大于 0"));
    }
    Ok(((v * mult as f64) as u64).max(1024))
}
