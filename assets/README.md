# assets/NotoSansSC-subset.ttf（7.4MB）

思源黑体 SC 子集，供 GUI 显示中文用。

为什么要内嵌：egui 只认自带字体，不认系统字体；它用的 ab_glyph 只读 TTF（glyf 轮廓），
读不了 .ttc/.otf（CFF），所以 Mac 的苹方、Linux 的 NotoSansCJK.ttc 都指望不上。
不内嵌，中文全是方框。

生成方法（已做过一次，留档备查）：
```bash
# 1. 下思源黑体 SC 可变 TTF（glyf 轮廓，31036 字形）
curl -sL -o NotoSansSC.ttf "https://github.com/google/fonts/raw/main/ofl/notosanssc/NotoSansSC%5Bwght%5D.ttf"
# 2. 定到 wght=400，再按字符集子集化（ASCII + 拉丁 + 标点 + 全角 + U+4E00-9FFF 全部汉字）
python3 -m fontTools.varLib.instancer NotoSansSC.ttf wght=400 -o NotoSansSC-400.ttf
python3 -m fontTools.subset NotoSansSC-400.ttf \
  --unicodes="U+0020-007E,U+00A0-00FF,U+2000-206F,U+3000-303F,U+FF00-FFEF,U+4E00-9FFF" \
  --layout-features='kern' --no-hinting --desubroutinize \
  --output-file=NotoSansSC-subset.ttf --name-IDs='*'
```
