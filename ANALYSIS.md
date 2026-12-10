# 三款下载器认真分析 + Rust 自研下载器设计

> 来源核对（2026-12-02 实测）：
> - 第 1 个链接不是一款下载器，是一篇百家号文章，标题《为什么 Internet Download Manager 那么多人用？有没有替代品？》，作者简鹿办公，2024-06-13。主角是 IDM，另提 Motrix、Xdown、NDM、BitComet。文章没有给任何实测速度数值，也没有下载链接和版本号。
> - 第 2 个是 TDM Fast 官网 tdmfast.com，Windows 高速多线程下载器。
> - 第 3 个是迅雷官网 xunlei.com，页面本身只有公司信息，正文靠搜索到的产品介绍补齐；注意网上有个 a-xunlei.com.cn 自称迅雷官网，域名不是 xunlei.com，不要当成官方。

## 1. 结论先说

三款的共同点就一个：**别用单连接从头下到尾**。区别在加速的来源不同：

- **IDM / TDM Fast：单源多连接**。靠 HTTP Range 把一个文件切成多段并行拉，拼的是直链服务器的带宽。服务器不支持 Range、或者本来就满速，加线程也没用。
- **迅雷：多源 + P2P**。除了 HTTP，还从别的用户、CDN 节点、云端同时拿分片，拼的是“有多少人有这个文件”。热门资源快，冷门种子没人做种就慢，会员卖的是优先节点和云加速。
- **TDM Fast 多出来的两点是这个时代的新痛点**：视频嗅探（yt-dlp，1800+ 站点，HLS/DASH 自动合并）和 HuggingFace 大模型下载（GGUF / safetensors，上百 GB，CDN 分段签名）。

自研 Rust 下载器要抄的不是界面，是这三条引擎路线：**多线程分段是底座，BT/磁力是第二源，视频解析是获客入口**。先做底座，再做 BT，再做视频，最后再考虑云盘/会员那套——那套不是技术，是运营。

## 2. 三款对比表

| 维度 | IDM（百家号文章主角） | TDM Fast（tdmfast.com） | 迅雷（xunlei.com） |
|---|---|---|---|
| 定位 | Windows 闭源商业下载加速器，1998 立项，20+ 年 | Windows 免费新下载器，2026-08-25 才首次被观测到 | 20+ 年 P2P 下载平台，累计用户超 4 亿（官方口径） |
| 核心加速 | 动态文件分段 + 连接复用，默认最多 32 并发；下载中对半切最大段，连接下完直接接管别的段，不重新 connect | 静态分段，最多 64 线程；先 HEAD 探测大小和 Accept-Ranges，再切段并行，慢段补线程 | 自研 P2P 引擎，多源并行：HTTP / P2P / CDN 同时拿分片，智能调度选最优节点 |
| 协议 | HTTP / HTTPS / FTP / MMS 直链；**不直接支持磁力/BT**，要靠第三方转换 | HTTP / HTTPS 为主；视频靠 yt-dlp + HLS/DASH；HuggingFace 专门优化 | HTTP / FTP / BT / 磁力 / 电驴，全协议 |
| 断点续传 | 有，下载中每分钟多次保存断点 | 有，中断从断点继续 | 有，分片保留，中断重连不用重下 |
| 视频嗅探 | 有，自动检测网页视频流，深度集成 Chrome/Firefox/Edge 等 | 有，浏览器插件悬浮下载按钮，yt-dlp 1800+ 站点，YouTube 4K 音画分离轨自动合并，m3u8/mpd 并发下载 + ffmpeg 合并，AES-128 HLS 也能处理 | 有边下边播（迅雷影音），但主卖点不是嗅探 |
| 大文件/模型 | 大文件和多任务快，无专门模型优化 | **专门优化 HuggingFace**：破解 CDN 分段签名限制，上百 GB GGUF/safetensors 也能跑满 | 大文件靠 P2P + 云加速，冷门资源靠离线下载（云端先下好再回传） |
| 平台 | Windows 为主 | **只有 Windows 10/11 64-bit**，安装版 + 免安装便携版 | Windows / macOS / Android / iOS / NAS / TV，全平台，账号同步任务和云盘 |
| 收费 | 付费，试用后要买授权（约 $24.95 终身，文章未给价，另查） | 官网称免费、无广告、无捆绑；未标开源，长期维护待观察 | 免费基础功能，会员解锁全速加速、云加速、离线下载空间 |
| 信任/风险 | 20+ 年老牌，更新频繁，但浏览器更新后有时集成出问题 | 闭源新软件，有网络和文件权限，建议只从官网拿，先杀毒扫一遍 | 老牌但广告/会员体系重；P2P 会上传分片做种，传播侵权内容有风险 |
| 文章/官网原话的速度 | 文章没给任何 MB/s、倍数、实测数据，只有“显著提升”这种定性词 | 官网没给实测数据，只讲原理：64 段并行、慢段补线程 | 官网演示写 42.8 MB/s、38.5 MB/s，那是演示数字，不是保证 |

### 2.1 IDM 值得抄的细节（文章 + 另查的原理）

- **动态分段，不是静态分段**：下载开始前不一次性切死；下载中哪个段最大就对半切，让新连接从中间开始；连接下完直接接管别的段，不重新握手。传统工具静态切段，慢的段会拖尾。
- **断点保存很勤**：每分钟多次保存各段位置，断电/断网后恢复不丢。
- **浏览器集成是护城河**：扩展把链接、Cookie、Referer 一起传给主程序，很多站不带 Cookie 根本下不了。

### 2.2 TDM Fast 值得抄的细节（官网原文）

- “先问服务器要文件大小、确认支持分段，然后把文件切成最多 64 段，每段分配一根独立线程”；“所有线程同时从不同偏移量下载。慢的段自动补线程，快的段先完成”；“全部段下载完，按顺序拼回完整文件。视频流则用 ffmpeg 合并音视频轨”。
- “浏览器插件自动发现页面里的视频，鼠标移上去就有下载按钮。整页视频交给 yt-dlp 解析，自动选最高清晰度”，1800+ 站点。
- “专门优化了 HuggingFace 的下载链路，破解 CDN 分段签名限制，上百 GB 的 GGUF、safetensors 稳稳拉满速”。
- “m3u8、mpd 分片流自动嗅探、多线程并发下载，自动合并成完整 MP4，AES-128 加密的 HLS 流也能处理”。
- “安装包仅几 MB，视频解析内核首次使用时自动下载。安装版、免安装便携版任选，全程无广告、无捆绑、无套路”。
- 冷思考：64 线程是上限不是建议值；服务器不支持 Range 等于 1 个；线程太多可能被服务器当攻击封掉；Windows only，Mac/Linux 用户与它无关；闭源新软件，信任要自己判断。

### 2.3 迅雷值得抄的细节

- P2P 不是“多线程”的升级版，是另一个维度：单源直链再快也受限于那个服务器的带宽；P2P 是把文件切片分散到多个来源并行拿，热门资源能突破单服务器瓶颈。
- 智能调度：根据网络实时选最优节点，不是固定连几个 peer。
- 离线下载是冷门资源的解法：云端先帮你下好，你再从云端拉回来，死种也有机会取回，但要会员和云空间。
- 全平台 + 账号同步是留存手段：任务和云盘多端同步，换设备不断。
- 要避的坑：免费版限速、会员体系重；P2P 默认上传做种，不想分享要关；只从官网拿安装包，非官方渠道容易带广告插件。

## 3. 自研 Rust 下载器：架构设计

### 3.1 目标

做一个 **Rust、开源、跨平台、无广告** 的下载器，第一版先在 Mac mini（你现在这台 M4）和 Windows 上都能跑，命令行先行，图形界面后加。

不做的：不做云盘、不做会员、不做自己的 P2P 私有网络、不破解任何站点的付费/签名限制——只做公开协议和公开视频解析。

### 3.2 总架构

```
┌─────────────┐ ┌──────────────┐ ┌──────────────────┐
│ CLI / GUI │──▶│ 任务管理器 │──▶│ 下载引擎 │
│ haprdl / egui │ │ 队列/暂停/恢复│ │ HTTP / BT / HLS │
│ │ │ 持久化 tasks │ │ 分段 / 校验 / 合并│
└─────────────┘ └──────────────┘ └──────────────────┘
│ │
▼ ▼
SQLite / JSON 磁盘.part +.json
任务状态、断点 按偏移写，不合并小文件
```

分层：

- **CLI 层（`src/main.rs`，已写好 V1）**：`clap` 解析参数，`indicatif` 显示进度条、实时速度、平均速度、ETA。
- **任务层（V1.2）**：任务队列、暂停/继续/删除、分类归档、限速、定时任务；状态存 SQLite（`sqlx` + `rusqlite` 二选一，先用 JSON 顶着）。
- **引擎层（`src/engine.rs`，已写好 V1）**：探测、切段、并发、重试、校验、合并。
- **协议层（分阶段加）**：
- V1：HTTP/HTTPS（`reqwest` + `tokio`）
- V2：BitTorrent / 磁力（`librqbit`，feature 门控，默认不开）
- V2：HLS/DASH（`m3u8` 分片并发 + `ffmpeg` 合并，AES-128 解密走 ffmpeg）
- V3：视频嗅探（浏览器扩展 + 本地 `127.0.0.1` 通信，像 TDM Fast 的 Firefox 扩展那样，扩展不收集个人信息；解析走 `yt-dlp` 子进程，不自己重写 1800 个站）
- V3：HuggingFace 优化（`hf-xet` 思路：自适应并发 1→64、断线重连、签名刷新后重试，不是“破解”）
- **校验层**：总量校验必做；可选 SHA-256 / SHA-1；BT 靠 piece hash 天然校验。
- **界面层（V3）**：先 CLI，再 `egui`（纯 Rust，跨平台，单二进制）或 Tauri（Web 前端 + Rust 后端，二选一，先定 egui，轻）。

### 3.3 核心算法：多线程分段（抄 IDM + TDM，避开它们的坑）

1. **探测**：HEAD 拿 `Content-Length` 和 `Accept-Ranges: bytes`；HEAD 不回就用 `Range: bytes=0-0` 试探 206 + `Content-Range` 解析总量。
2. **决策**：
- 不支持 Range / 未知大小 / 小于 8 MB → 单线程流式下，`Range: bytes=已下-` 续传。
- 支持 Range 且大文件 → 分段。默认 8 线程，可配到 64，**上限不是建议值**：先按带宽自适应，4/8/16 档试，慢了再加。
3. **写盘**：预分配 `.part` 文件到总量，按偏移 `seek + write`，不用先下 N 个小文件再合并（合并多一次磁盘 IO，还容易丢）。
4. **动态分段（V1.1，IDM 的核心）**：静态切完后，监控每段速度；最慢的段剩得多时，对半切，让空闲连接去帮它；快的段下完直接接管别的段，不重新握手。
5. **断点**：每段 `done` 写 `.json`，每完成一段就落盘一次；中断后重跑同一条命令自动续传。`200` 回包说明服务器忽略 Range，必须从头重下，不能追加——这是最常见的坏文件来源。
6. **收尾**：总量对上才 `rename.part → 最终名`，删 `.json`；对不上不 rename，留着续传。

### 3.4 协议清单

| 协议 | V1 | V2 | V3 | Rust 方案 |
|---|---|---|---|---|
| HTTP/HTTPS Range 分段 | ✅ 已做 | — | — | `reqwest` + `tokio` |
| 断点续传 | ✅ 已做 | — | — | `.part` + `.json` |
| FTP | — | 可选 | — | `suppaftp`，优先级低 |
| BT / 磁力 /.torrent | — | ✅ | — | `librqbit`（feature `torrent`） |
| DHT / Peer 发现 | — | ✅ | — | `librqbit` 自带 |
| HLS m3u8 / DASH mpd | — | ✅ | — | 分片并发 + `ffmpeg` 合并 |
| 视频嗅探 / yt-dlp | — | — | ✅ | 浏览器扩展 + `yt-dlp` 子进程 |
| HuggingFace 大模型 | — | ✅ | — | 自适应并发 + 签名刷新重试，参考 `hf-xet` |
| 校验 | 总量 | SHA-256 可选 | BT piece hash | `sha2` |

### 3.5 Rust 选型（为什么是这些 crate）

- `tokio`：异步运行时，`reqwest` 的底座；多连接不阻塞。
- `reqwest`（`native-tls`，系统根证书）：走系统证书库，公司代理/自签 CA 也能认；不要 `rustls-tls` + webpki-roots，那套只认 Mozilla 根证书，在带 MITM 代理的环境会报 `UnknownIssuer`（这台验证虚拟机上就实测到了，curl 能通、rustls 不通，换 native-tls 后才通）。
- `clap`：CLI 参数，V1 已经用 derive 模式。
- `indicatif`：进度条、速度、ETA，V1 已用。
- `anyhow` + `serde`/`serde_json`：错误和断点状态序列化。
- `librqbit`：纯 Rust BT 客户端，磁力解析、DHT、并行 piece 下载都有，Ferroload / KGet 都在用它；但编译重，所以放 feature 门后，默认不开。
- `bolt-load`（备选）：高性能多流下载引擎，自动 Range 探测、动态重平衡、多 IO 后端；如果自己写的分段调度不够稳，可以换它当引擎，不用重写。
- GUI：`egui` 优先（纯 Rust、单二进制），备选 Tauri。

### 3.6 分阶段路线

- **V1（已验证）**：HTTP/HTTPS 多线程分段 + 断点续传 + 进度/速度/ETA + 总量校验。命令：`haprdl <URL> -o 文件 -t 16`。
- **V1.1（已验证，当前版本 0.2.0）**：动态分段——不用运行中对半切，改用小分片 + 工作队列实现等效：目标约 2MB/片（256KB~4MB clamp），70MB 切 65 片，8 个 worker 循环取片，快的 worker 多拿片，慢片最多拖 4MB；worker 下完一片直接取下一片，reqwest 连接池复用连接。断点还是每秒落盘，中断重跑从片内进度续传。
- **V2（流媒体，已验证，版本 0.4.0）**：BT/磁力已跳过（用户决定 2026-12-02：现在很少人用了，`librqbit` 又重，不进默认构建；以后真有具体需求再做成可选 feature）。V2 只做 HLS/DASH：HLS 主播放列表选码率 + AES-128 解密 + ffmpeg/TS 拼接合并；DASH SegmentTemplate + 视频/音频双轨 + ffmpeg 合并；只支持公开无 DRM 的 VOD。
- **V2.1（HuggingFace，已验证，版本 0.5.0）**：`haprdl hf list/get/all`，tree API 查文件 + LFS SHA256，下完自动校验；每次分片请求走 resolve 链接拿新签名（Range 透过 302 依然 206，签名过期问题就没了）；HF 链接默认 16 线程；`HF_TOKEN` 支持私有/受限模型。不做 xet 去重下载。
- **V3（图形界面 + 视频嗅探，当前版本 0.6.0）**：`haprdl gui`（egui + glow，OpenGL，不用 GPU 驱动，单二进制）；`haprdl serve`（127.0.0.1:8472，POST /sniff + GET /tasks）+ Chrome 扩展（webRequest 只监听不拦截，popup 点下载才发本机）；`haprdl yt`（yt-dlp -J 解析：m3u8 走 stream 引擎、直链走 engine、分离轨让 yt-dlp 自己下合并）。serve、yt、GUI 全部实测通过（2026-12-03）：GUI 中文需内嵌字体（egui 不认系统字体，ab_glyph 只读 TTF，.ttc/.otf 读不了）——已内嵌思源黑体 SC 子集 7.4MB，二进制从 9.6MB 涨到 17MB；Xvfb 下端到端下完 httpbin 1MB。YouTube：解析拿 53 个格式，Rick Astley 分离轨完整下完合并（av1 + aac，213 秒，244MB）。修过一个真 bug：YouTube 的 HLS 是 fMP4，stream 引擎下不了，之前 `haprdl yt` 直接报错退出，现在自动 fallback 到 yt-dlp 原生下载并清理临时目录。0.6.5 已做：`haprdl yt` 默认清晰度上限 1080p（`--quality` 可改，0 为不设限），m3u8/直链/分离轨三条路都按上限挑；单元测试 5 项 + 本地假 yt-dlp 端到端 4 项通过（360→360p、默认→1080p、0→2160p、分离轨选择器带 height<=1080）。VM 重启会丢 apt 装的包和 /usr/local/bin，系统自带的 os-intent replay 会把 apt 包重装回来（要等它跑完，期间 apt 锁被占着）。
- **V1.2（已验证，版本 0.3.0）**：限速 + 任务队列 + 分类归档。
  - 限速：令牌桶，全局共享（多线程加起来不超过限速，不是每线程各限一份）；桶容量 1 秒，每 100ms 补限速/10；写盘前拿令牌。格式 `500K` / `1M` / `5MB`。
  - 队列：`haprdl add/list/start/remove/clear`，存 `~/.haprdl/tasks.json`；`start` 按顺序下，失败不堵队，最后汇总；没有守护进程，暂停就是 Ctrl+C，`load` 时把残留的 downloading 视为排队中，重跑 `start` 从断点续传。
  - 分类：按扩展名分 video/music/program/archive/document/image/other；没有显式 `-o` 的任务，`start` 时存进 `<dest-dir>/<分类>/文件名`，实际路径写回任务，`list` 能找到文件并显示大小。
- **V2**：BT/磁力（`librqbit`）、HLS/DASH、HuggingFace 自适应并发。
- **V3**：浏览器扩展嗅探 + yt-dlp 解析 + egui 图形界面 + 分类归档 + 批量管理。
- **不做**：云盘、会员、云加速、私有 P2P 网络、破解付费站点。

### 3.7 怎么验证（已在本机实测通过，2026-12-02）

- 小文件单线程：`httpbin.org/bytes/1048576`，1.0 MB，1.38 秒，742 KB/s，下完。
- 不支持 Range 的站自动退化：Cloudflare speed test（`speed.cloudflare.com/__down`）HEAD 不回 Content-Length、Range 请求回 200 不回 206，引擎正确走单线程，20 MB，3.9 秒，5.08 MB/s，不出坏文件。**注意：别拿这个地址测多线程，它根本不支持 Range。**
- 大文件多线程 + 断点续传：Go 1.23.0（`go.dev/dl/go1.23.0.linux-amd64.tar.gz`，70.2 MB，73590011 字节），`-t 8`，8 秒时 Ctrl+C 中断，`.json` 里每段 `done` 都已落盘（每秒保存一次，段内进度不丢，3 段已满，5 段部分），`.part` 预分配 71 MB；重跑同一条命令 4.5 秒续完，`sha256sum` = `905a297f19ead44780548933e0ff1a1b86e8327bb459e92f9c0012569f76f5e3`，和 dl.google.com 官方给的完全一致，`tar tzf` 也通过，`.json`/`.part` 已清理。
- 一个实测教训：`reqwest` 一开始用 `rustls-tls`，在这台带 MITM 代理的虚拟机上所有 HTTPS 都报 `UnknownIssuer`，curl 却能通；换成 `native-tls`（系统根证书）后才通。已写进选型里。
- **V1.1 实测（2026-12-02）**：Go 1.23.0，70.2 MB，`-t 8`，5 秒时 Ctrl+C 中断，`.json` 显示 65 片、8 片已满、已下 9198744 字节，`.part` 预分配 71 MB；重跑 16 秒续完，SHA256 `905a297f19ead44780548933e0ff1a1b86e8327bb459e92f9c0012569f76f5e3` 和官方一致，`tar tzf` 通过。注意：V1.1 的收益是慢片不拖尾、负载均衡，不是直链本身更快——CDN 本来就跑满时，单连接和多线程速度差不多。
- **V1.2 实测（2026-12-02）**：限速 10MB @ 2M 用时 5.62 秒，平均 1.78 MB/s（接近限速，略低是令牌桶补给粒度 + 网络波动）；队列 `add` 两个任务（1MB + Go 70MB），`start --dest-dir` 顺序下完，文件分别落在 `other/` 和 `archive/`，`list` 显示已完成；中断续跑：Go 任务 8 秒时杀掉，`.json` 显示已下 13060730/73590011，`list` 把残留的下载中归为排队中，重跑 `start` 续完，SHA256 和官方一致。一次服务重启把 /tmp 清了，测试重做了一遍，结论不变。

## 4. 这个文件夹里有什么

- `Cargo.toml`：V1 依赖，已定好
- `src/main.rs`：CLI 入口，进度条、速度、ETA
- `src/engine.rs`：探测、分段、并发、重试、断点、校验、合并
- `ANALYSIS.md`：就是这份文件
- `README.md`：怎么编译、怎么跑、怎么测（见下）

## 5. 在 Mac mini 上跑 V1

```bash
cd ~/Desktop/HapRDL
cargo run --release -- https://example.com/file.zip -o file.zip -t 16
# 或者先编译再跑
cargo build --release
./target/release/haprdl https://example.com/file.zip -t 16
```

> 注意：本机（这个 Linux 虚拟机）上没有 Rust，我是现装的 1.89.0 测的；你 Mac 上已有 Rust 环境，直接 `cargo run` 就行。
