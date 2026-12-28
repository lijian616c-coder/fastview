<p align="center">
  <img src="assets/logo_512.png" width="128" height="128" alt="FastView Logo" />
</p>

<h1 align="center">FastView 极速浏览</h1>

<p align="center">
  <strong>纯 Rust + GPU 硬件加速的极速纯净 Windows 原生全能查看器</strong><br/>
  零后台驻留 · 零内核驱动 · 零联网广告 · 一站式秒开图片 / 视频 / PDF / CAD
</p>

<p align="center">
  <a href="https://github.com/lijian616c-coder/fastview/releases">
    <img src="https://img.shields.io/github/v/release/lijian616c-coder/fastview?style=flat-square&color=0A84FF" alt="Release" />
  </a>
  <a href="https://github.com/lijian616c-coder/fastview/actions">
    <img src="https://img.shields.io/github/actions/workflow/status/lijian616c-coder/fastview/release.yml?style=flat-square&label=CI%20Build" alt="CI Build" />
  </a>
  <a href="LICENSE">
    <img src="https://img.shields.io/badge/license-MIT-00D2D3?style=flat-square" alt="License: MIT" />
  </a>
  <img src="https://img.shields.io/badge/platform-Windows%20x64-1E4BFF?style=flat-square" alt="Platform: Windows x64" />
</p>

---

## 为什么做 FastView？

传统的国产免费看图、视频与 CAD 看图软件往往捆绑“安全中心”与多个常驻内核过滤驱动，不仅广告弹窗不断，还可能引发严重的内核句柄与内存泄漏；而许多跨平台 Electron 工具又启动太慢。

**FastView 极速浏览** 用纯 Rust 从零打造，一站式覆盖日常最高频的**全格式图片、全格式视频、PDF 文档与 2D CAD 图纸**浏览需求，同时把启动速度、内存占用与系统纯净度做到极致：

- **毫秒级秒开与零后台驻留**：原生独立 `.exe`（无 Electron / WebView），热启动窗口弹出仅 **~30–60 ms**；关闭窗口即完全退出，后台进程与驱动零残留。
- **多核并发 GPU 网格图库墙（v1.6 新增，按 `G` 或右键文件夹直进）**：彻底绕开 Windows 单线程资源管理器逐张蹦图的限制！FastView 直接启用 **4–12 核并发解码池**（JPG `<0.5 ms` 秒抽 EXIF 缩略图、HEIC 多核真并行、SVG/WebP/PNG 极速区域降采样、视频/PDF/CAD 自动提帧）+ **视口优先 LIFO 调度** + **虚拟滚动 120 FPS GPU 渲染**，几百张混合图片/视频/PDF/CAD 瞬间整屏铺满；支持类型筛选、文件名搜索、排序、`Ctrl+滚轮` 缩放卡片、二维方向键选图与双击/回车秒开原图。
- **Windows 11 原生第一层右键菜单（v1.6.1 新增，`IExplorerCommand` + Sparse Package）**：右键文件夹/空白处直接显示 **「使用 FastView 极速图库打开」**，右键支持的图片/视频/PDF/CAD 文件直接显示 **「使用 FastView 极速浏览打开 / 极速播放」**（自动置顶在 Win11 现代毛玻璃菜单第一层，无需点开“显示更多选项”，对无关文件自动隐藏不污染右键菜单）。
- **Windows 资源管理器极速缩略图扩展（v1.4，`fastview_thumb.dll`）**：纯 Rust 编译原生 COM `IThumbnailProvider` 扩展，运行在 Windows 官方隔离沙盒 `dllhost.exe` 中（零内核驱动、零后台驻留）：
  - **`.HEIC` / `.HEIF` / `.HIF` 文件夹缩略图大幅提速**（纯 Rust 多线程 `heic-rs` + 2×2 区域降采样，绕开微软单线程慢速 WIC 解码器，实测热态单张仅 **~26–40 ms**，无内嵌缩略图的高像素手机照提速最高达 **15 倍**）。
  - **一键补齐 Windows 原生缺失的缩略图**：为 **`.SVG`**（矢量透明，~9 ms）、**`.WebP` / `.QOI` / `.TGA`**、**`.PDF`**（Direct2D 首页高清预览）与 **`.DWG` / `.DXF`**（抗锯齿深色 CAD 矢量蓝图，~5 ms）直接在文件夹里生成清晰缩略图。
- **丝滑无感切图与极速缩略图栏**：内置 SIMD 极速 JPEG 解码（`zune-jpeg`），后台多核异步预加载前后相邻图片 + 内存缓存直出缩略图 + JPEG `<0.5 ms` 秒抽 EXIF 内嵌缩略图 + 智能 LRU 内存缓存（狂按方向键绝不堆积卡死）。
- **GPU 硬件加速画质**：OpenGL 纹理直渲染 + Mipmap 抗锯齿缩小 + GPU Mesh **0 毫秒零拷贝实时旋转/翻转**。
- **全格式图片 + 全格式视频 + PDF 多页 + 2D CAD (DWG/DXF) 四合一**：
  - **全格式图片**：支持 `JPG` / `JPEG` / `JFIF` / `PNG` / `WebP`（含**动态 WebP**） / `GIF`（**完整动图播放**） / **`HEIC` / `HEIF` / `HIF` / `AVIF`** / `BMP` / `TIFF` / `ICO` / `TGA` / `QOI` / `HDR` / `PNM` / `SVG`，自动解析 EXIF `Orientation` 纠偏。其中 **`HEIC`/`HEIF`/`HIF` 采用双引擎解码**（默认优先使用纯 Rust 多线程 `heic-rs` 极速解码——实测 3200 万像素照片仅 **~40 ms** 且无需购买微软商店 HEVC 插件，遇特殊编码或 `AVIF` 时自动无缝切换至 Windows 原生 WIC 兜底；同时兼容被误改名为 `.jpg` 的 HEIC 文件）。
  - **全格式视频播放与未下完残片零拷贝抢救预览（v1.3 / v1.5 / v1.6.2，基于 `libmpv`）**：动态加载官方 `libmpv-2.dll`（FFmpeg + mpv 内核）+ **OpenGL GPU 零拷贝 FBO 渲染**（无 OpenGL 环境自动软件回退），通吃 **`MP4` / `MPEG` (`MPG`/`M2TS`/`TS`/`VOB`) / `MKV` / `MOV` / `AVI` / `WMV` / `FLV` / `WebM` / `RMVB` / `3GP`** 与 H.264 / H.265(HEVC) / AV1 / VP9 硬件解码；内置 **16-bit 浮点高精度着色 + `fruit` 防断层抖动 + 4 档 GPU 暗场去色块/去色带（`D` 键：关 / 轻度 / 标准 / 强力，暂停可实时 A/B 对比，抹平低码率流媒体暗场方格断层）**；支持进度条悬停预览拖动、音量/静音、倍速（`0.25x–4x`）、单曲循环、**逐帧前后步进（`,` / `.`）**、多音轨与内嵌/外挂字幕切换（`A` / `S`）、**视频画面 0 毫秒旋转/缩放**及 **`Ctrl+C` 一键高清截帧**。
    - **未下载完 / 残缺视频兼容（v1.5 新增，不改原文件、零磁盘大副本）**：直接拖入或打开 **`.!qb`（qBittorrent）/ `.!ut` / `.part` / `.crdownload` / `.xltd` / `.td` / `.bc!` / `.fdmdownload`** 等下载中临时文件（支持文件头魔数嗅探）；自动分级切换**软解容错 + 索引重建（`index=recreate`）**；并通过 `libmpv` 原生自定义虚拟流协议（`mpv_stream_cb`）支持**自动跳过 BT 乱序头部全零空洞**、**缺末尾 `moov` 的 99% MP4 自动匹配同目录/手动指定同源参考视频内存合成 FastStart 虚拟索引（含内联 SPS/PPS 免参考盲扫）**、未知时长百分比拖动及 **`F5` / `⟳ 续载` 保持播放进度续播增长中的下载文件**。
  - **原生 PDF 极速浏览（v1.1）**：直连 Windows 原生 `Windows.Data.Pdf` Direct2D 引擎，支持中文字体、加密 PDF 密码解锁、后台预渲染相邻页、**放大自动动态高 DPI 矢量重渲**、页码直达（`G`）、适合宽度（`W`）、页面缩略图栏（`T`）与 `F5` 原位刷新。
  - **原生 2D CAD 矢量浏览（v1.2）**：纯 Rust 原生解析 **`.dwg`（R12–R2018+）与 `.dxf`（ASCII/二进制）**，GPU 实时矢量渲染**无限倍率锐利缩放**；支持**图层管理面板（`L`，搜索/开关/颜色/冻结与锁定标识）**、**模型/布局空间切换**、**两点自动端点捕捉测距（`M`，显示距离/ΔX/ΔY/倾角）**、实时坐标栏、经典黑底/白纸自动反色（`B`）、GBK 旧图纸与 `MTEXT` 控制符解析、同目录 CAD 图纸快捷切换。
    > 注：天正建筑（TArch）等专有自定义代理实体建议先在 CAD 中转为 T3 标准格式；`.shx` 工程字体会自动回退至 Windows 系统字体清晰显示。
- **经典顺手交互**：
  - 滚轮默认以鼠标指针为中心无级平滑缩放（支持底栏一键切换“滚轮切图 / Ctrl+滚轮缩放”）。
  - 放大超屏时右下角自动显示**鸟瞰导航小地图**（支持点击/拖拽瞬移大图任意区域）。
  - 顶部信息条与底部磨砂工具栏鼠标静止 2.5 秒自动淡出，纯净沉浸看图。

---

## 下载与安装（Windows）

### 方式一：直接下载成品（推荐）
前往 [Releases 页面](https://github.com/lijian616c-coder/fastview/releases) 下载：
- **`fastview-windows-x64.zip`（推荐完整版）**：包含 `fastview.exe`、**`fastview_thumb.dll`（Windows 资源管理器极速缩略图扩展）**、**`libmpv-2.dll`（全格式视频硬解内核）** 以及一键注册/卸载脚本，解压即全功能开箱即用。
- **`fastview.exe`（轻量单文件版）**：绿色单文件直接看图片 / PDF / CAD（若需播放视频或开启资源管理器缩略图加速，下载上方完整 zip 包即可）。

### 一键关联 Windows 打开方式、右键菜单与资源管理器极速缩略图
解压后，运行脚本即可完成注册（如需启用资源管理器 `fastview_thumb.dll` 缩略图加速，请以**管理员身份**运行一次以写入微软 `dllhost.exe` 沙盒白名单；普通权限运行则仅注册用户级 `HKCU` 打开方式与右键菜单）：
- 一键注册：[register-default-viewer.ps1](register-default-viewer.ps1)
- 一键彻底卸载清理：[unregister-default-viewer.ps1](unregister-default-viewer.ps1)

注册后，可在 **Windows 设置 → 应用 → 默认应用 → 搜索“FastView 极速浏览”** 按需将常用图片、视频、PDF 或 CAD 格式设为默认双击打开。

---

## 快捷键一览

| 快捷键 / 操作 | 功能 |
| --- | --- |
| `←` / `→`、`PageUp` / `PageDown`、鼠标侧键 | 图片/PDF/CAD 切换上一张/下一张；**视频模式下 `←`/`→` 快退/快进 5 秒（`Shift` 30 秒），`PgUp`/`PgDn`/侧键切上下个视频** |
| `↑` / `↓` | PDF 长页上下滚动；**视频模式调节音量（±5%）** |
| `,` / `.` | **视频模式逐帧后退 / 前进 1 帧** |
| `[` / `]` / `\` | **视频模式减速 / 加速（0.25x–4x）/ 恢复 1.0x** |
| `S` / `A` / `D` | **视频模式切换字幕轨 / 切换音轨 / 切换 4 档 GPU 暗场去色块 (Deband)** |
| `Home` / `End` | 跳到首张/首页 · 末张/末页 |
| `G`（或点击底栏页码 / 图库按钮） | **图片/视频/CAD 模式下瞬切「多核并发网格图库墙」**；PDF 模式下快速输入页码跳转 |
| `L` | CAD 模式下开关**图层管理面板**；图片/PDF/视频模式下逆时针旋转 90° |
| `M` | CAD 模式下开关**两点测距**；**视频模式下静音切换** |
| 鼠标滚轮 / `+` / `-` | 图片/PDF/CAD 以鼠标为中心无级缩放；**视频模式滚轮调音量、`Ctrl+滚轮` 缩放画面** |
| 左键单击 / 双击 | **视频模式单击播放/暂停、双击全屏**；图片/PDF 双击切换 `1:1` / 适应窗口；CAD 双击适应全图 |
| `R` / `Ctrl+→` / `Ctrl+←` | 图片/PDF/视频 顺/逆时针旋转 90°（GPU 零拷贝瞬转） |
| `H` / `V` | 图片/PDF/视频 水平 / 垂直翻转 |
| `F` / `F11` | 无边框全屏切换 |
| `T` | 开关底部懒加载缩略图预览栏（图片与 PDF 页面通用） |
| `I` | 开关右侧图片 EXIF / 视频编码 / PDF 文档 / CAD 图纸详情面板 |
| `B` | 切换背景色（CAD 自动在黑底/白纸模式间反色适配） |
| `Space` | **视频/动图播放与暂停**（静态图/PDF 切下一张；CAD 适应全图） |
| `Ctrl+C` | 复制当前图片、PDF 高清页或**当前视频高清帧**到系统剪贴板 |
| `Ctrl+O` | 打开图片、视频、PDF 或 CAD (DWG/DXF) 文件 |
| `E` | 在 Windows 资源管理器中定位当前文件 |
| `Del` | 安全移入回收站（视频 / PDF / CAD 删除带二次确认防误触） |
| `F5` | 刷新当前目录缓存，或重新加载当前 PDF / CAD；**视频模式支持续载增长中的下载文件并保持当前播放进度** |
| `Esc` | 依次取消测距 / 关闭图层抽屉 / 退出全屏；最终直接秒退 |

---

## 从源码编译

需要安装 [Rust](https://rustup.rs/)（Windows 推荐默认 `x86_64-pc-windows-msvc` 工具链，或自包含 `x86_64-pc-windows-gnullvm`）：

```powershell
git clone https://github.com/lijian616c-coder/fastview.git
cd fastview
cargo build --release --workspace
```

编译产物位于 `target/release/fastview.exe`（主程序，编译时零外部依赖自动嵌入 PE 图标资源）与 `target/release/fastview_thumb.dll`（Windows 资源管理器缩略图扩展）。

### 修改并重新生成 LOGO 图标
编辑矢量源文件 [`assets/logo.svg`](assets/logo.svg) 后运行：

```powershell
cargo run --release --example gen_icon
```

即可自动矢量原生光栅化并更新 `assets/logo_512.png`、`assets/logo_64.png` 及全 7 档尺寸（16–256px）的 `assets/fastview.ico`。

---

## 开源协议与致谢

本项目自身源码基于 [MIT License](LICENSE) 开源，欢迎 Star、Issue 与 PR！
- HEIC / HEIF 纯 Rust 多线程解码使用了 [`heic-rs`](https://crates.io/crates/heic-rs)（MIT / Apache-2.0 License）。
- CAD (DWG/DXF) 解析使用了纯 Rust 开源库 [`acadrust`](https://crates.io/crates/acadrust)（MPL-2.0 License，作为未修改独立依赖库）。
- 全格式视频播放通过在运行时动态加载官方预编译 [`libmpv-2.dll`](https://github.com/shinchiro/mpv-winbuild-cmake)（mpv / FFmpeg，LGPLv2.1+ / GPLv2+）实现；完整便携包 `fastview-windows-x64.zip` 随附该动态库。
