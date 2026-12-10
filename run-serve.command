#!/bin/bash
# haprdl 嗅探服务 — 双击启动（Mac）
# 跑的是 ./target/release/haprdl serve，只绑 127.0.0.1:8472。
# 浏览器扩展把抓到的视频链接发给它，它再下载到 ~/Downloads，GUI 里也能看到任务。
# 服务已经在跑时会直接提示，不会重复起一个；窗口开着服务就在跑，关掉窗口或按 Ctrl+C 就停了。
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"

# 已经在跑就不用再起一个
if curl -s --max-time 2 http://127.0.0.1:8472/ 2>/dev/null | grep -q '"ok":true'; then
    echo "嗅探服务已经在跑了（127.0.0.1:8472），不用重复启动。"
    echo "按回车关闭窗口。"
    read -r _ 2>/dev/null || true
    exit 0
fi

# 没编译过就先编译一次
if [ ! -x ./target/release/haprdl ]; then
    echo "还没编译过，先编译（要几分钟，中间别关窗口）…"
    cargo build --release || {
        echo ""
        echo "编译失败，把上面这段话发给 Muse。"
        echo "按回车关闭窗口。"
        read -r _ 2>/dev/null || true
        exit 1
    }
    echo "编译完成。"
fi

echo "启动嗅探服务：haprdl serve（127.0.0.1:8472）"
echo "这个窗口开着服务就在跑；关掉窗口或按 Ctrl+C 就停了。"
echo ""
./target/release/haprdl serve

echo ""
echo "嗅探服务已停止。"
echo "按回车关闭窗口。"
read -r _ 2>/dev/null || true
