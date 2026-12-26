<p align="center">
  <img src="assets/logo_512.png" width="128" height="128" alt="FastView Logo" />
</p>

<h1 align="center">FastView 极速看图</h1>

<p align="center">
  <strong>纯 Rust + GPU 硬件加速的极速纯净 Windows 原生看图 &amp; PDF 浏览工具</strong><br/>
  零后台驻留 · 零内核驱动 · 零联网广告 · 单文件秒开图片与 PDF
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

传统的国产免费看图软件虽然打开快，但往往捆绑“安全中心”与多个常驻内核过滤驱动，不仅广告弹窗不断，还可能引发严重的内核句柄/内存泄漏；而许多跨平台 Electron 看图器又启动太慢。

**FastView** 用纯 Rust 从零打造，保留最顺手的极速看图体验，同时把体积、内存和纯净度做到极致：

- **毫秒级秒开**：原生单文件 `.exe`（约 **8 MB**），无 Electron / WebView，热启动窗口弹出仅 **~30–60 ms**；关闭窗口即完全退出，后台零残留。
- **丝滑无感切图**：内置 SIMD 极速 JPEG 解码（`zune-jpeg`），后台 4 线程**高优先级异步预加载前后各 4 张图片** + 智能 LRU 内存缓存（自动作废过期队列，狂按方向键绝不堆积卡死）。
- **GPU 硬件加速画质**：OpenGL 纹理直渲染 + Mipmap 抗锯齿缩小 + GPU Mesh **0 毫秒零拷贝实时旋转/翻转**。
- **全格式 + 动图 + 矢量 + PDF 多页浏览 + EXIF 自动纠偏**：
  - 图片支持 `JPG` / `JPEG` / `JFIF` / `PNG` / `WebP`（含**动态 WebP**） / `GIF`（**完整动图播放**） / `BMP` / `TIFF` / `ICO` / `TGA` / `QOI` / `HDR` / `PNM` / `SVG`（矢量高清光栅化）。
  - **原生 PDF 极速浏览（v1.1 新增）**：直连 Windows 原生 `Windows.Data.Pdf` Direct2D 引擎，**零外部 DLL、保持单文件**；原生支持中文字体与加密 PDF 密码解锁、后台预渲染相邻页、**高倍放大自动动态高 DPI 矢量重渲**、页码直达（`G`）、适合宽度（`W`）、页面缩略图栏（`T`）与 `F5` 原位刷新。
  - 自动解析 EXIF `Orientation`，手机竖拍照片绝不横躺。
- **经典顺手交互**：
  - 滚轮默认以鼠标指针为中心无级平滑缩放（支持底栏一键切换“滚轮切图 / Ctrl+滚轮缩放”）。
  - 放大超屏时右下角自动显示**鸟瞰导航小地图**（支持点击/拖拽瞬移大图任意区域）。
  - 顶部信息条与底部磨砂工具栏鼠标静止 2.5 秒自动淡出，纯净沉浸看图。

---

## 下载与安装（Windows）

### 方式一：直接下载成品（推荐）
前往 [Releases 页面](https://github.com/lijian616c-coder/fastview/releases) 下载：
- **`fastview.exe`**：绿色单文件，双击或把图片拖进去即可直接看图。
- **`fastview-windows-x64.zip`**：包含 `fastview.exe` 以及一键注册 Windows 右键菜单与默认打开方式的脚本。

### 一键关联 Windows 打开方式与右键菜单
解压后，右键以 PowerShell 运行（纯当前用户级 `HKCU` 注册，绿色无系统污染）：
- 注册打开方式与右键菜单：[register-default-viewer.ps1](register-default-viewer.ps1)
- 一键彻底清除所有关联：[unregister-default-viewer.ps1](unregister-default-viewer.ps1)

注册后，可在 **Windows 设置 → 应用 → 默认应用 → 搜索“FastView 极速看图”** 将常用图片格式设为默认双击打开。

---

## 快捷键一览

| 快捷键 / 操作 | 功能 |
| --- | --- |
| `←` / `→`、`A` / `D`、`PageUp` / `PageDown`、鼠标侧键 | 上一张/上一页 · 下一张/下一页 |
| `↑` / `↓` / `Shift+滚轮` | 上下滚动长图或放大后的 PDF 页面（到页尾自动翻页） |
| `Home` / `End` | 跳到首张/首页 · 末张/末页 |
| `G`（或点击底栏页码） | PDF 快速输入页码跳转 |
| 鼠标滚轮 / `+` / `-` | 以鼠标为中心无级缩放（可切换滚轮切图/翻页） |
| 左键拖拽 | 平移画布 |
| 双击画布 / `1` / `0` / `W` | `1:1 原图` / `适应窗口` / `适合宽度` |
| `R` / `L`（或 `Ctrl+→` / `Ctrl+←`） | 顺 / 逆时针旋转 90°（GPU 零拷贝瞬转） |
| `H` / `V` | 水平 / 垂直翻转 |
| `F` / `F11` | 无边框全屏切换 |
| `T` | 开关底部懒加载缩略图预览栏（图片与 PDF 页面通用） |
| `I` | 开关右侧图片 EXIF / PDF 文档与 DPI 信息面板 |
| `B` | 切换深色 / 透明棋盘格 / 浅色背景 |
| `Space` | 动图暂停与播放（静态图与 PDF 则切下一张/下一页） |
| `Ctrl+C` | 复制当前图片或当前 PDF 高清页面图像到系统剪贴板 |
| `Ctrl+O` | 打开图片或 PDF 文件 |
| `E` | 在 Windows 资源管理器中定位当前文件 |
| `Del` | 安全移入回收站（PDF 删除带二次确认防误触） |
| `F5` | 刷新当前目录缓存，或原位重新加载更新后的 PDF 文档 |
| `Esc` | 全屏时先退出全屏；非全屏直接秒退 |

---

## 从源码编译

需要安装 [Rust](https://rustup.rs/)（Windows 推荐默认 `x86_64-pc-windows-msvc` 工具链，或自包含 `x86_64-pc-windows-gnullvm`）：

```powershell
git clone https://github.com/lijian616c-coder/fastview.git
cd fastview
cargo build --release
```

编译产物位于 `target/release/fastview.exe`，`build.rs` 会在编译时零外部依赖地自动把 `assets/fastview.ico` 嵌入为 Windows PE 原生图标资源。

### 修改并重新生成 LOGO 图标
编辑矢量源文件 [`assets/logo.svg`](assets/logo.svg) 后运行：

```powershell
cargo run --release --example gen_icon
```

即可自动矢量原生光栅化并更新 `assets/logo_512.png`、`assets/logo_64.png` 及全 7 档尺寸（16–256px）的 `assets/fastview.ico`。

---

## 开源协议

本项目基于 [MIT License](LICENSE) 开源，欢迎 Star、Issue 与 PR！
