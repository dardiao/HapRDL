# HapRDL（图形界面 + 视频嗅探）

HapRDL，当前版本 0.8.0：图形界面 + 浏览器视频嗅探 + yt-dlp 解析（V2.1 的 HF、V2 的流媒体、V1.2 的限速 + 任务队列 + 分类归档都在）。

V3 改动：
- GUI：`haprdl gui` 打开 egui 下载管理器（填链接、线程、限速、任务列表、进度、日志），直链、流媒体、HF 链接都支持；轮询嗅探服务，扩展抓到的视频出现在同一个列表。中文显示：内嵌了思源黑体 SC 子集（`assets/NotoSansSC-subset.ttf`，7.4MB，生成方法见 `assets/README.md`）——egui 不认系统字体，它用的 ab_glyph 只读 TTF 读不了 .ttc/.otf，不内嵌中文全是方框
- GUI 0.6.1：任务上点右键可以“复制文件路径”；完成时的日志也写绝对路径，不用再猜文件在哪。保存位置规则没变：“保存到”留空就存在启动 GUI 的那个目录（终端当前目录），用链接里的文件名。0.7.2 起定位改成行里的小文件夹图标直接点（macOS 用 `open -R` 选中文件），不用再右键找
- GUI 0.6.2：任务列表改成以文件为主——标题行显示状态 + 文件名（比如“完成 1109824”），链接放到下面灰色小字；下完一眼看到的就是文件，不是一长串链接
- 扩展 0.6.2：浏览器里任意链接点右键 → “用 haprdl 下载这个链接”，直接发给本机服务开始下载（文件存 `~/Downloads`，`haprdl gui` 里也能看到）；服务没跑会弹通知提醒先跑 `haprdl serve`。扩展还多了个 haprdl 图标（`icon.png`）
- GUI 0.6.3：“保存到”旁边加了“浏览…”按钮，点开访达的选框挑个文件夹就行；也可以直接在框里填文件夹路径或完整文件路径，空着还是存当前目录
- GUI 0.6.6：加了“视频页面（yt-dlp 解析）”勾选框——YouTube、Shorts 这类页面地址（嗅探抓不到的，因为地址里没有 .mp4 后缀）勾上再点开始下载，就是命令行 `haprdl yt` 的路子，上限默认 1080p；m3u8 / 直链两档进度条照常刷，yt-dlp 原生合并那档没有进度条，只显示下载中/完成
- 0.6.6 修了 `haprdl yt` 下 YouTube 没声音的 bug：YouTube 的 HLS 是音视频分离的，视频 m3u8 只有画面，音频是另一个 m3u8，0.6.5 只下了视频那档。现在视频那档是纯视频时，会再下最好的纯音频 m3u8，ffmpeg 合在一起（-c copy，不重编码）；音画合一的 m3u8 不用另下音频。合失败、没装 ffmpeg 都只警告，视频文件本身还在
- 0.6.7：清晰度上限改按短边算——横屏 1920x1080 和竖屏 1080x1920 都是 1080p。之前按高算，竖屏 1080p 那档（高 1920）超上限，Shorts 只能退到 854p。三条路都改了：m3u8 档、直链档、yt-dlp 原生合并档（这档 yt-dlp 的选择器写不出“短边 ≤ 上限”，所以直接在 Rust 里按短边挑好 format_id，用 `-f <视频>+<音频>` 传进去）；`haprdl stream` 的 HLS 主播放列表和 DASH 选档也按短边算
- 0.6.8：YouTube 弹“Sign in to confirm you're not a bot”时自动换安卓客户端再试（`--extractor-args youtube:player_client=android`），原生下载合并那档也带同一个客户端参数。安卓客户端常能绕过验证，但 SABR 实验可能只剩低清晰度（实测某视频安卓只剩 360p）。iOS 客户端实测不可用（同一视频直接报无格式），web_embedded 需要装 deno 才能解 n 挑战，都没接。两边都失败时报错里会提示：浏览器登录 YouTube 后再试，或换个网络再试
- 0.6.9：GUI 任务行加了“启动嗅探服务”按钮，点一下就在窗口里把 `haprdl serve` 跑起来（127.0.0.1:8472，关窗口即停）；端口已被占用就直接用现成的。加了“浏览器扩展”行：选浏览器 + 点“安装扩展”，自动打开 extension 文件夹和浏览器的扩展页，并把要点的三步写进日志——浏览器不允许程序静默装扩展，所以这一步要点一下鼠标，装好一次就行；Firefox 是临时载入，重启后要重装。还加了 Cookie：命令行 `haprdl yt --cookies-from-browser firefox|chromium|edge|chrome`，GUI 视频页面模式下有个 Cookie 下拉框。注意：浏览器里登录了 YouTube 不等于 yt-dlp 能用，yt-dlp 是独立进程，必须显式传 Cookie 才行；Chrome/Edge/Chromium 的 Cookie 要过系统钥匙串，可能会弹一次授权框
- 0.6.10：Cookie 回退 + cookies.txt 文件。选的浏览器根本没有 Cookie 库（比如 Edge 没存过 Cookie 文件，yt-dlp 报 could not find ... cookies database）时，不再直接失败，而是去掉 Cookie 再试一次，没登录也可能靠安卓客户端绕过去。还加了最稳的一档：从登录了 YouTube 的浏览器里用“Get cookies.txt LOCALLY”这类扩展导出 cookies.txt，命令行 `haprdl yt --cookies cookies.txt`，GUI 的 Cookie 下拉框里选“cookies.txt 文件…”再选文件；和 --cookies-from-browser 同时给时用文件。不挑浏览器、不走钥匙串
- 0.7.0：目标是“打开程序，设置一次，之后只管粘贴链接或打开油管页面”。结合了韬侠（dardiao/taoxia）的解锁设计：解锁策略存在 `~/.haprdl/settings.json`（GUI、serve、命令行共用），默认**自动**——先无 Cookie 直连，被拦截时依次试 Safari → Chrome → Edge → Firefox → Chromium → Brave → Arc，错误先分类（站点拦截 / Cookie 没读到这两类才换下一档，视频不存在这类直接报错），链条走完还被拦就换安卓客户端；也可以指定浏览器、不用 Cookie、或用 cookies.txt 文件。yt-dlp 按韬侠的做法找（PATH + /opt/homebrew/bin + /usr/local/bin + ~/.local/bin + ~/bin，GUI 双击启动时 PATH 里常常没有 Homebrew）。嗅探也接上了油管页面：扩展打开 YouTube 视频页（watch/shorts/live）就自动把页面地址发给 serve 走 yt-dlp 解析下载（油管的 videoplayback 链接没有 .mp4 后缀，原来的流嗅探抓不到），popup 里也有“下载当前页面视频”按钮；serve 按链接去重，同一个视频打开多次不重复建任务。GUI 加了“打开就启动嗅探”勾选（也存在设置里），解锁方式、保存位置、线程数、视频页面勾选都跟着设置走
- 0.7.1：扩展加了页面内下载按钮（content.js）：页面上最大的可见视频右上角出现一个“HapRDL 下载”小按钮，点一下就发给本机 HapRDL。YouTube 发页面地址走 yt-dlp 解析（视频的 src 是 blob 链接，下不了）；其它站发视频直链（只有 http(s) 直链才显示，blob 的不显示，那种站靠后台流嗅探）。按钮是 fixed 定位，跟着视频走，YouTube 切视频不刷新页面也能跟上（0.5 秒定时器 + 滚动/尺寸/结构变化都重算位置）。太小的预览视频不显示按钮
- 0.7.2：下载列表按下载软件的样子补齐了（照着 telegram-downloader-app 的下载列表做的）：每行都有实时速度和剩余时间，下完那列显示完成时间（几点几分）+ 平均速度；行里直接点小文件夹图标就能定位到文件（不用再右键点“在访达中显示”，右键菜单只剩复制文件路径）；每行有暂停 / 继续 / 重试 / 取消 / 删除，暂停和重试都断点续传（直链靠 .part/.json，yt-dlp 原生那档靠它自己的 .part；流媒体没有断点续传，继续 = 从头重下，临时分片目录会清掉），取消会删掉部分文件；顶上有“全部暂停 / 全部继续”和汇总（共几个 · 下载中几个 · 已完成几个 · 总速度）；嗅探来的任务只显示定位（serve 在下，GUI 不碰它）。还顺手修了一个老问题：分段下载时进度回调传 total=0 会把已知的总量盖掉，进度条和剩余时间全程出不来，现在只有总量 > 0 才更新
- 0.7.3：在线更新（照 hapcli 的更新做的，hapcli 是公开仓库 + Releases，haprdl 也是公开仓库，但发版就是往 main 推代码，不单独做 Release）：GUI 启动 4 秒后自动查一次，之后每 6 小时查一次（“更新”行里的“启动时检查更新”能关）；发现新版本弹提示，点“立即更新”就下载 main.zip、解压、`cargo build --release` 编译、验 `--version`、写替换脚本、退出旧版、替换二进制 + extension + assets + 源码、文件夹改名（HapRDL-0.7.2 → HapRDL-0.7.3）、重开 GUI。检查读的是 main 分支的 Cargo.toml 版本号，更新说明是最近 5 条 commit。命令行也能更新：`haprdl update`（`haprdl update --check` 只检查不更新）。注意：这套只在仓库公开时能用（私有仓库匿名读不到，会报 404）；编译要 2–4 分钟，界面会显示 cargo 的进度行；安装目录没写权限时会提前报错，不会悄悄失败
- 0.7.4：全改名 rdl → HapRDL（命令行改成 `haprdl`，GUI、版本信息、README、扩展都叫 HapRDL，仓库也改名 dardiao/HapRDL；数据目录 ~/.rdl → ~/.haprdl，第一次运行时自动把老设置和任务搬过来，老目录不动；在线更新的地址、替换脚本和文件夹改名都跟着新名字走，老名字 rust-downloader-* 的文件夹也能认出来改成 HapRDL-*）。标题栏和“版本信息”弹窗里直接显示版本号（照 hapcli 设置里的版本信息页：程序名、版本、更新通道、更新状态、数据目录 + 打开、GitHub 链接）。程序图标：白底 H + 下载箭头，深蓝渐变（assets/icon.png；Windows 用 icon.ico；扩展图标也换成它了）。Release：照 hapcli 的做法，推 v* tag 就由 GitHub Actions 编 macOS Apple Silicon 和 Windows x64 两个包，挂到 GitHub Release 上（.github/workflows/release.yml），不用手动在网页上建
- 0.7.5：macOS 版做成真正的 .app：Release 的 macOS 包里现在是 HapRDL.app（双击直接打开，不弹终端窗口，Dock 里有图标；图标是白 H + 下载箭头，assets/HapRDL.icns，Info.plist 在 assets/Info.plist），文件夹里还有 extension、README.md 和 run-serve.command。第一次打开如果系统提示无法验证开发者，右键点 HapRDL.app → 打开，点一次就行；也可以把 HapRDL.app 拖进“应用程序”文件夹。配套改动：从 .app 启动时“保存到”没填过默认放 ~/Downloads（.app 启动时工作目录是 /，写不进去；命令行启动还是空 = 当前目录）；在线更新也认 .app 的布局了（安装根目录按放 HapRDL.app 的文件夹算，更新时替换包里的二进制，文件夹改名照常）；run-serve.command 现在三种布局都能跑（先找 HapRDL.app，再找同文件夹的 haprdl，最后找源码编译出来的）
- 0.7.6：修 0.7.5 的 .app 双击没反应：haprdl 不带参数只打印用法就退出，.app 的主程序直接是 haprdl 时双击就是这结果。现在 .app 的主程序改成启动器脚本 assets/launch-gui.sh（拷进包里叫 HapRDL，Info.plist 的 CFBundleExecutable 也改成它），双击时它带 `gui` 参数启动界面；exec 之后进程就是 haprdl 本身，更新器认到的路径不变。顺带修了 Dock 图标四周带白底：图标 PNG 四角本来是不透明白色，改成透明圆角（assets/icon.png、icon-256.png、icon.ico、extension/icon.png、HapRDL.icns 一起重生成）
- 0.7.7：修 0.7.6 的 macOS 包是空壳：启动器在包里叫 HapRDL，但 macOS 默认大小写不敏感，HapRDL 和二进制 haprdl 是同一个文件，CI 打包时启动器把 16MB 的二进制盖成了 361 字节的脚本，包里只剩脚本、没有程序（Linux 上两个名字能共存，本地验证没发现）。现在启动器在包里改叫 HapRDL-launcher（Info.plist 的 CFBundleExecutable 跟着改），打包步骤里加了校验——二进制不存在或小于 1MB 就直接失败，不再悄悄发空壳包。这版也带上了 0.7.6 的透明圆角图标（v0.7.6 的 Release 里 macOS 包用的还是旧图标）
- 0.7.8：和 0.7.7 的程序一模一样，只换了 CI 编 macOS 用的机器：macos-latest 的 arm64 池子挤爆了，v0.7.7 两次都 15 分钟抢不到机器（一次没分到，一次分到了又取消），改成 macos-15（另一个池子）。编出来的程序一样，只是换个系统版本编译
- 0.8.0（第一批：主界面 + 创建任务）：GUI 界面照 Gopeed 2.0.0 的样子重做——主窗口三栏：左边 78px rail（logo + 任务/扩展/设置入口，激活态左侧竖线），中间 192px 筛选栏（下载中/已完成/失败带数量角标，底部速度汇总卡：上半圆弧 + 当前总速度 + 下载中/已完成数），右侧内容区（48px 顶栏：搜索框按文件名过滤 + “创建任务”主按钮 + 全部暂停/继续 + 批量选择；任务列表）。任务卡片 72px 一行：文件类型图标（按后缀上色 + 后缀文字）、文件名（单行省略）、2px 进度条、meta 行（已下载/总量、速度、剩余时间/完成时间/平均速度），悬停变色、选中描边、右键菜单（详情/打开文件/打开目录/暂停/继续/重试/取消/删除）、批量选择（复选框列 + 删除所选）、双击已完成在文件管理器里定位。创建任务改成主窗口内模态弹窗：下载链接多行框、重命名、连接数默认 16、目录 + 音乐/视频/文档/程序分类快捷按钮、“保存为默认下载目录”、直接下载开关（跳过解析立即创建）、视频页面开关 + 解锁策略、高级折叠（限速、User-Agent、自动解压、SHA-256 校验和）。深色主题按 Gopeed 的 token（bg #09090B、rail #000000、side #111111、card #0F0F11、border #1B1B1D、主文字 #FFFFFF、次要 #A1A1AA），主题色 8 色可选默认绿，亮/暗/跟随系统可切（设置页里先放最小切换，第二批按新风格重做）。新行为：最大同时下载数默认 5（排队按空位自动开跑）、失败任务隔 10 秒自动重试（无限重试/最大重试次数）、任务列表持久化到 ~/.haprdl/gui_tasks.json（关了再开，未完成的还在；“启动时自动开始未完成的任务”开着才接着下）、按文件类型自动分类（音乐/视频/文档/程序）、下完自动解压 .zip、桌面通知。设置页和扩展页这批不动（保留原有控件和设置项，第二批等用户定风格再重做）
- 0.7.9：换图标：原来的白 H 太普通，换成落日橙渐变 + 圆润白色 H，右竖直接流成下载箭头（assets/icon.png、icon-256.png、icon.ico、extension/icon.png、HapRDL.icns 一起重生成，四角透明圆角不变）
- 0.6.3：下载站的链接本身没文件名时（比如 `/1109824?module=download…`），改用服务器响应头 `Content-Disposition` 里的真名（比如 `xxx.exe`），支持 `filename=` 和中文的 `filename*=UTF-8''…` 两种写法；GUI、命令行直接下载、`haprdl serve` 三条路都用。用户自己填了完整文件路径时不改动，以用户为准
- 0.6.4：服务器连文件名也不给时，下完按文件头魔数自动补后缀——没后缀的文件才补，认得出才补：MZ→exe、%PDF→pdf、PK→zip、PNG/JPG/GIF/WEBP、ftyp→mp4、gz/7z/rar/tar；已有后缀的不动，认不出的也不动（比如纯文本）。GUI 任务列表和日志、命令行完成行都会显示补完后的名字
- 嗅探：`haprdl serve` 起本地服务（只绑 127.0.0.1:8472），`extension/` 是 Chrome 扩展：抓 `.m3u8`/`.mpd`/`.mp4` 链接，点下载发给本机服务，文件存 `~/Downloads`
- yt-dlp：`haprdl yt <页面链接>` 解析后下载（m3u8 走流媒体引擎，直链走下载引擎，分离音视频轨让 yt-dlp 自己下合并；没装 yt-dlp 会提示安装）

V2.1 改动：
- HF：`haprdl hf list <仓库>` 列文件（大小 + LFS SHA256）；`haprdl hf get <仓库> <文件>` 下一个，下完自动验 SHA256；`haprdl hf all <仓库> --include safetensors` 批量下
- 签名过期问题：不预解析 CDN 直链，每次分片请求都走 HF resolve 链接，HF 每次 302 给一个新签名（实测 Range 透过重定向依然返回 206）
- HF 链接默认 16 线程（普通链接默认 8）；私有/受限模型设 `HF_TOKEN` 环境变量
- 直接 `haprdl https://huggingface.co/.../resolve/...` 也行，会自动走 HF 模式

V2.1 改动：
- HF：`haprdl hf list <仓库>` 列文件（大小 + LFS SHA256）；`haprdl hf get <仓库> <文件>` 下一个，下完自动验 SHA256；`haprdl hf all <仓库> --include safetensors` 批量下
- 签名过期问题：不预解析 CDN 直链，每次分片请求都走 HF resolve 链接，HF 每次 302 给一个新签名（实测 Range 透过重定向依然返回 206）
- HF 链接默认 16 线程（普通链接默认 8）；私有/受限模型设 `HF_TOKEN` 环境变量
- 直接 `haprdl https://huggingface.co/.../resolve/...` 也行，会自动走 HF 模式

V2 改动（BT/磁力已跳过，用户决定 2026-12-02：现在很少人用了，不进默认构建）：
- 流媒体：`haprdl stream <m3u8/mpd 链接> [-o out.mp4] [--quality 720] [-t 线程]`，直接 `haprdl <m3u8/mpd 链接>` 也行，会自动识别
- HLS：主播放列表按 BANDWIDTH 选清晰度（或 `--quality` 限高），分片并发下，AES-128 加密的用 KEY 解密，ffmpeg 合并；没 ffmpeg 时 TS 直接拼接
- DASH：MPD 里按 bandwidth 选视频 + 音频，SegmentTemplate 拉分片，ffmpeg 合并音视频（fMP4 必须装 ffmpeg）
- 只做公开无 DRM 的 VOD 流；直播、DRM、fMP4 的 HLS（#EXT-X-MAP）暂不支持，会明确报错，不出坏文件
- 分片临时目录放输出文件旁边（`.<文件名>.haprdl-tmp-<随机>`），成功后删掉；`/tmp` 经常是小 tmpfs，大视频会写满

抄谁的优点，看 `ANALYSIS.md`：IDM 的动态分段思想、TDM Fast 的 64 线程探测流程和视频/HF 方向、迅雷的多源/P2P 方向（BT 已跳过）。

## 跑起来

```bash
cargo run --release -- <URL> [-o 输出文件] [-t 线程数]

# 例子
cargo run --release -- https://example.com/file.zip -o file.zip -t 16
./target/release/haprdl https://example.com/big.iso -t 32
```

参数：

- `URL`：必填，HTTP/HTTPS
- `-o / --output`：不填就用链接最后一段文件名
- `-t / --threads`：默认 8，上限 64；服务器不支持 Range 时自动退化成 1

## 它是怎么工作的

1. HEAD 探测 `Content-Length` 和 `Accept-Ranges`，不支持 Range / 小于 8MB / 未知大小就单线程
2. 支持 Range 就切成 N 段并行下，每段 `Range: bytes=start-end`，回 206 才写
3. 预分配 `.part` 文件，按偏移写，不用先下小文件再合并
4. 每段 `done` 写 `.json`，中断后重跑同一条命令自动续传
5. 总量对上才 rename 成最终名，对不上不 rename

## 测一下

```bash
# 1. 小文件单线程
cargo run --release -- https://example.com/small.zip

# 2. 大文件分段（Go 安装包，支持 Range；别用 Cloudflare speed test 测多线程，它不支持 Range）
cargo run --release -- https://go.dev/dl/go1.23.0.linux-amd64.tar.gz -o go.tgz -t 8

# 3. 断点：下到一半 Ctrl+C，再跑同一条命令，看是不是从断点继续
#    （.json 每秒落盘，段内进度不丢；重跑应该几秒就续完，不是重下）
cargo run --release -- https://go.dev/dl/go1.23.0.linux-amd64.tar.gz -o go.tgz -t 8

# 4. 校验（官方 SHA256：905a297f19ead44780548933e0ff1a1b86e8327bb459e92f9c0012569f76f5e3）
shasum -a 256 go.tgz
tar tzf go.tgz > /dev/null && echo "tar OK"
```

实测（2026-12-02，Linux 虚拟机）：1 MB 单线程 1.38 秒；Go 70 MB 八线程中断后续传 4.5 秒完成，SHA256 和官方一致。

## 流媒体（V2）

```bash
# HLS：Mux 公开测试流，--quality 720 选 1280x720
haprdl stream https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8 -o mux720.mp4 --quality 720

# DASH：Big Buck Bunny，--quality 480 选 768x432（1500k）+ 音频
haprdl stream https://dash.akamaized.net/akamai/bbb_30fps/bbb_30fps.mpd -o bbb480.mp4 --quality 480

# 直接给链接也行，不用 stream 子命令
haprdl https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8 -o mux.mp4
```

实测（2026-12-02）：HLS 720p 64 个分片，162MB，ffprobe h264 1280x720 + aac；DASH 480p 117MB 19 秒，h264 768x432 + aac，时长 634.6 秒完整；AES-128 加密流用 ffmpeg 自制 3 分片本地验证通过（解密后 h264 + aac，时长 20.15 秒）。注意：流媒体没有断点续传，中断重跑会重新下；DASH 必须装 ffmpeg。

## HuggingFace（V2.1）

```bash
# 列文件
haprdl hf list Qwen/Qwen2.5-0.5B

# 下一个文件（自动验 SHA256）
haprdl hf get distilbert/distilbert-base-uncased pytorch_model.bin

# 批量下 safetensors 分片
haprdl hf all Qwen/Qwen2.5-7B --include safetensors -o Qwen2.5-7B

# 私有/受限模型
export HF_TOKEN=hf_xxxx
haprdl hf get <私有仓库> <文件>
```

实测（2026-12-03）：`distilbert-base-uncased/pytorch_model.bin` 255.6MB，16 线程 51 秒下完，SHA256 和官方一致；中断在 34.7MB 处杀掉，重跑续传完成，校验通过；`--all --include tokenizer` 批量 2 个小文件成功。注意：resolve 链接的顺序是 `/resolve/<revision>/<文件>`，写反了会 404（修过一次）；SHA256 校验的 8MB 缓冲必须放堆上，放栈上会栈溢出（修过一次）。

## 图形界面 + 嗅探（V3）

```bash
# 图形界面
haprdl gui

# 嗅探服务（浏览器扩展用，先跑这个再装扩展）
haprdl serve
# Mac 上也可以双击 run-serve.command 启动：没编译过会自动先编译，
# 服务已经在跑时会提示，不会重复起一个；窗口开着服务就在跑

# 解析页面后下载
haprdl yt https://www.youtube.com/watch?v=aqz-KE-bpKQ
haprdl yt https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8
```

扩展安装见 `extension/README.md`（Chrome → chrome://extensions → 开发者模式 → 加载已解压的扩展程序）。

实测（2026-12-03，Linux 虚拟机）：serve 的 `GET /`、`POST /sniff`、`GET /tasks` 全通，Mux 240p 流 20MB 嗅探下载完成，ffprobe h264 + aac、时长 634.6 秒；`haprdl yt` 走 m3u8 引擎下完 64 个分片，直链 mp4 走下载引擎下完 788KB；扩展的 manifest + JS 用 node 校验通过。GUI 也跑通了：Xvfb 下窗口正常打开，中文正常显示（内嵌字体之后），用 xdotool 点“开始下载”下完 httpbin 1MB，任务显示 完成 100.0% 1.0 MB/1.0 MB 1.82 MB/s，文件 1048576 字节对得上。YouTube 也跑通了：`haprdl yt` 解析 Big Buck Bunny 拿到 53 个格式，Rick Astley（Never Gonna Give You Up）走分离轨完整下完并合并，243,823,847 字节，ffprobe av1 + aac、时长 213.1 秒。注意：yt-dlp 返回的格式里 vcodec/acodec 是空的（不是 "none"）一般是直链文件，按音画合一算（修过一次）；YouTube 的 HLS 是 fMP4 分片，流媒体引擎下不了，`haprdl yt` 会自动改走 yt-dlp 原生下载（修过一次，之前是直接报错退出）；无头机上点 GUI 输入框要先 `xdotool windowfocus`，不然键盘焦点不在窗口上，字打不进去（Mac 真机上没这个问题）。0.6.5 起 `haprdl yt` 默认清晰度上限 1080p（Rick Astley 那次 2160p 下了 244MB，同样视频 1080p 会小很多）；`--quality 720` 可再压，`--quality 0` 为不设限拿最高。

## 任务队列

```bash
haprdl add https://example.com/a.zip
haprdl add https://example.com/b.mp4 -t 16
haprdl list
haprdl start --dest-dir ~/Downloads
# a.zip → ~/Downloads/archive/a.zip，b.mp4 → ~/Downloads/video/b.mp4
haprdl remove <id>   # 只删任务，不删文件
haprdl clear         # 清空队列，不删文件
```

## 限速

```bash
haprdl https://example.com/big.iso --limit 2M
haprdl start --limit 1M   # 覆盖队列里所有任务的限速
```

实测：10MB @ 2M 用时 5.62 秒，平均 1.78 MB/s。

## 文件

- `Cargo.toml` — 依赖：tokio、reqwest(rustls)、clap、indicatif、anyhow、serde、sha2
- `src/main.rs` — CLI、进度条、实时/平均速度、ETA
- `src/engine.rs` — 探测、分段、并发、重试、断点、校验
- `ANALYSIS.md` — 三款下载器对比 + 架构设计 + 路线
