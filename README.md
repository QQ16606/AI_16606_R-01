# Flawless Screen Capture-AI_16606（RUST 开源版）

Windows 屏幕录制工具，Rust 原生实现。一次录制同时产出两份视频：

- **原片**：所见即所得的高画质录制
- **光标追踪版**：自动在鼠标操作处做推拉运镜（放大到鼠标位置），成片观感接近"自动运镜"

程序是**单个 AI_16606.exe（约 40 MB）**，ffmpeg 编译期以 cabinet 形式内嵌在二进制里。
首次运行会用系统自带的 `expand` 把 ffmpeg 释放到 `%LOCALAPPDATA%\ProStream\bin\ffmpeg.exe`
（约 3~4 秒，之后复用，不再解压），因此下载单个 exe 即可直接使用，无需另装 ffmpeg。

## 功能特性

- **采集**：Windows Graphics Capture（WGC），支持多显示器、指定显示器录制
- **编码**：H.264（优先 NVENC 硬编，回退 libx264）/ VP9 / AV1 / VP8
- **封装**：MP4（H.264）/ WebM（VP9、AV1、VP8）
- **码率**：自动按分辨率给档（1080p 50 Mbps / 2K 80 Mbps / 4K 120 Mbps），可在面板手动覆盖
- **音频**：WASAPI 环路采集 + BBEE 音效增强 + 限幅，AAC 192 kbps / Opus 160 kbps
- **摄像头**：ffmpeg DirectShow 采集，录制时额外输出 `<文件名>_摄像头.mp4`
- **截图**：自由框选，冻结整屏后拖框，保存为 PNG
- **光标追踪**：静止/点击事件自动生成运镜镜头，推拉与取景中心由同一个 zoom 驱动
- **断线恢复**：进程被杀后重新启动，自动续跑并补封装（详情见下）
- **防数据损坏**：`src/guard.rs` 的 9 项防护（原子改名、成品校验、隔离抢救、staging 登记、fsync 看护、单实例锁等）

## 系统要求

- Windows 10 1809 及以上（WGC 依赖）
- 构建：Rust stable（`rustup`）+ `x86_64-pc-windows-gnu` 目标 + MinGW-w64（需 `gcc`/`ar`/`windres`）
- 运行：无需安装 ffmpeg（已内嵌）；如使用摄像头需系统有 DirectShow 设备

## 构建

仓库 `源码\` 目录已是**可完整编译**的对应源码，含 `Cargo.toml`、`Cargo.lock`（354 个包锁定）、
`build.rs`、`app.rc`、`build.ps1` 与内嵌资源。

```powershell
# 前置：rustup target add x86_64-pc-windows-gnu
#       MinGW-w64（默认找 %USERPROFILE%\.mingw64\bin，或设 MINGW_WINDRES）

# 一条命令：校验/生成 ffmpeg.cab → 编译 → 输出 dist\AI_16606.exe + .sha256
powershell -ExecutionPolicy Bypass -File .\源码\build.ps1

# 也可手工编译（需先准备好 resources\ffmpeg.cab）
cargo build --release --target x86_64-pc-windows-gnu
# 产物：target\x86_64-pc-windows-gnu\release\AI_16606.exe
```

`build.rs` 的两项契约（缺一项都编不过，错误信息会指路）：

1. **内嵌 ffmpeg**：读 `resources\ffmpeg.cab`，注入
   `PROSTREAM_FFMPEG_CAB`（绝对路径）与 `PROSTREAM_FFMPEG_LEN`（解压后 110,590,976 字节），
   供 `src/ffmpeg.rs` 的 `include_bytes!(env!(...))` 使用。
2. **资源**：用 `windres` 把 `app.rc`（图标 + 版本信息）编成 `app.res` 注入链接参数。

### 可复现性核对（实测）

| 项目 | 官方 v1.1.0 | 本仓库源码重建 |
|---|---|---|
| 内嵌 ffmpeg cab | 33,105,679 B | 逐字节相同（cab SHA256 见 `resources\ffmpeg.cab.sha256`） |
| RT_ICON / RT_GROUP_ICON / RT_VERSION | 69,393 / 20 / 804 B | **逐字节相同** |
| 依赖版本 | eframe·egui 0.32.3、fast_image_resize 5.5.0、windows 0.61.3、windows-capture 1.5.0 | `Cargo.lock` 锁定同一组版本 |
| 产物大小 | 41,482,752 B | 41,542,656 B（+59,904 B，其中 599 B 为 GNU ld 自动附加的默认 manifest） |

差异仅来自编译器/链接器版本与 ld 附加的那 599 字节 manifest，**功能与 GPL 对应源码完整性不受影响**
（GPL-3.0 第 6 条要求"修改所需的首选形式源码 + 控制编译的脚本"，不要求产物逐字节一致）。


## 目录结构

```
源码\
├─ src\
│  ├─ main.rs        入口（GUI / CLI / --render-job 子进程）
│  ├─ ui.rs          egui 界面（工具栏、设置面板、截图遮罩、恢复进度）
│  ├─ capture.rs     WGC 采集与出帧节拍
│  ├─ cursor.rs      指针/按键采样与轨迹落盘
│  ├─ analysis.rs    静止场检测 → 运镜候选
│  ├─ camera.rs      运镜计划与曲线
│  ├─ pipeline.rs    BGRA→NV12、缩放、按节拍写管道
│  ├─ encoder.rs     ffmpeg 参数组装与编码进程
│  ├─ recorder.rs    会话编排（双路输出、音频、摄像头）
│  ├─ render.rs      光标追踪版后台渲染（zoompan 表达式、互斥锁）
│  ├─ guard.rs       防数据损坏与启动恢复（9 项防护）
│  ├─ audio.rs       WASAPI 采集 + BBEE + 限幅
│  ├─ config.rs      全部可调参数（对齐原 Electron 项目）
│  ├─ shot.rs        截图（GDI BitBlt）
│  └─ webcam.rs      摄像头（DirectShow）
├─ resources\        编译期资源（ffmpeg.cab、ffmpeg.len、app.ico、app_icon.png）
├─ app.rc            图标 + 版本信息
├─ build.rs          资源编译 + 内嵌 ffmpeg 注入
├─ build.ps1         一键构建（cab 生成/校验 → 编译 → dist + sha256）
├─ Cargo.lock        354 个依赖包锁定
└─ Cargo.toml
```

## 命令行

```
AI_16606.exe                           GUI
AI_16606.exe --cli [--seconds N]       命令行录制
AI_16606.exe --snapshot --out a.png    截屏到 PNG
AI_16606.exe --list-cameras            列出摄像头
AI_16606.exe --render-job <job.json>   后台渲染子进程（内部使用）
```

CLI 常用参数：`--out`、`--name`、`--bitrate`、`--width`、`--height`、`--codec`、`--container`、`--monitor`、`--no-audio`、`--no-cursor`、`--no-w-be-zoom`。

## 光标追踪的实现要点

- 镜头数上限 **64**（对应原 Electron 项目 `config.js` 的 `maxShots`）。录多久都只保留得分最高的 64 个运镜点，运镜表达式长度恒定——这是支持超长录制（72 小时级）的关键。
- 取景中心与缩放由**同一个 zoom** 驱动：`ratio = (zoom-1)/(depth-1)`，`center = park + (aim - park) * ratio`；缩回 1 倍时中心回到画面中央。
- 推入 650 ms / 停留按事件时长 / 拉出 750 ms，最大放大 2.2 倍。

## 断线恢复与落盘

- 原片边录边写，并有人守护 fsync；进程被杀时已写数据仍可播放。
- 光标追踪版是停止后的后台后处理；录制过程中会持续把镜头事件 append 到 `<文件名>.trace.jsonl`，因此被杀后仍能补渲染。
- 启动时读取状态目录（`%LOCALAPPDATA%\ProStream-Rust`）里的 `prostream-pending.json` / `prostream-staging.json`，自动补封装；界面上会显示红色提示与渲染进度。
- 同一成品的渲染有互斥锁（锁创建失败时放行），避免两个进程同时写同一文件产生损坏。

## 已知限制

- **AV1** 只有软件编码器，2K/60 下会占满 CPU 导致界面卡顿，建议 VP9 或 H.264。
- 光标追踪版的运镜是一条 ffmpeg 表达式，镜头数已限制为 64；如需更多，可调整 `src/render.rs` 的 `MAX_ZOOM_SHOTS`，但过长会触发 ffmpeg `Cannot allocate memory`。
- 仓库不再缺构建原件：`Cargo.toml`/`Cargo.lock`/`build.rs`/`app.rc`/`build.ps1` 均已入库，
  `build.ps1` 可一条命令从源码编出与发布版功能一致的 exe。
- `resources\ffmpeg.cab`（33 MB 二进制输入）不放在 git 里，而是以 3 个分片挂在 Release `v1.1.0`
  （`ffmpeg.cab.part1~3`，11,035,227 / 11,035,227 / 11,035,225 B）；`build.ps1` 会自动下载、
  拼接并按 `resources\ffmpeg.cab.sha256` 校验（`26819e0b…a921fae`），然后复算 `ffmpeg.len`。
  若分片不可达但有 `resources\ffmpeg.exe`（gyan 官方），脚本会现场 `makecab` 生成。
- 发布出去的 exe 已内嵌 ffmpeg，使用者无需关心。
- 首次运行时若 `%LOCALAPPDATA%` 不可写，程序会退回到「exe 同目录放 ffmpeg.exe」的侧载方式。

## 授权与闭源限制（重要）

本项目采用 **双许可**：

1. **开源使用（默认）**：遵循 GPL-3.0-or-later。你可以自由使用、修改、分发，
   但只要你把修改版或衍生作品**对外分发**，就必须同样以 GPL-3.0 **公开完整源码**、
   保留原作者版权声明并标明修改。
   也就是说：**任何人都不能拿本项目的代码做闭源产品对外发布**，否则即违反 GPL。
2. **闭源使用（需商业授权）**：如需在闭源产品中集成、或免除源码公开义务，
   必须事先取得作者的书面商业授权。详见 [COMMERCIAL.md](COMMERCIAL.md)。

GPL 允许商业使用（可以收费），但**不允许闭源分发**——这是 GPL 提供的保护，
也是本项目选择 GPL 而非 MIT/Apache 的原因。
## 发布到 GitHub

```powershell
git init
git add .
git commit -m "Flawless Screen Capture-AI_16606 (RUST) v1.1"
git branch -M main
git remote add origin https://github.com/<用户名>/AI_16606_R-1.1.git
git push -u origin main
```

注意事项：

- `resources\ffmpeg.exe`（105 MB）超过 GitHub 单文件 100 MB 上限，`.gitignore` 已排除，**不要强行提交**；
- 编译出的 `AI_16606.exe` 约 39.6 MB，可直接作为 Release 附件上传（GitHub 网页端"Attach binaries"）；
- Release 说明里请附上源码仓库地址（GPL-3.0 要求二进制分发时可获取对应源码）。
## 许可证

本项目以 **GNU General Public License v3.0 or later** 发布，全文见 [LICENSE](LICENSE)。

```
Copyright (C) 2026 ZCQ_12088016606
```

本 Rust 版是同一产品的原生重写，界面与运镜参数对齐原 Electron 实现；原始项目的版权与许可（GPL-3.0-or-later）由原作者保留。

## 第三方组件

完整的第三方组件许可声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

| 组件 | 用途 | 许可 |
|---|---|---|
| ffmpeg（gyan.dev essentials build） | 编码/封装/摄像头采集 | GPL v3（含 libx264 等 GPL 组件） |
| windows-capture | WGC 屏幕采集 | MIT |
| egui / eframe | 界面 | MIT / Apache-2.0 |
| windows（crate） | Win32 调用 | MIT / Apache-2.0 |
| image | PNG 编码 | MIT / Apache-2.0 |
| rfd | 文件对话框 | MIT |
| fast_image_resize | 缩放 | MIT / Apache-2.0 |

### ffmpeg 明细

| 项目 | 内容 |
|---|---|
| 版本 | `9.1-essentials_build-www.gyan.dev`（构建日期 2026-11-20，`libavcodec 63.24.100`） |
| 许可 | GPL-3.0-or-later（该构建启用 `--enable-gpl --enable-version3`） |
| 上游源码 | https://github.com/FFmpeg/FFmpeg/commit/74e4393595 |
| 对应源码包 | Release `v1.1.0` 附件 `ffmpeg-9.1-source.tar.xz`（含完整源码、实测 configure、可复现构建脚本、外部库版本清单） |

编译配置（从发布二进制 `ffmpeg -version` 实测，逐字）：

```
--enable-gpl --enable-version3 --enable-static --disable-w32threads --disable-autodetect
--enable-cairo --enable-fontconfig --enable-iconv --enable-gnutls --enable-libxml2 --enable-gmp
--enable-bzlib --enable-lzma --enable-zlib --enable-libcurl --enable-libsrt --enable-libssh
--enable-libzmq --enable-avisynth --enable-sdl2 --enable-vapoursynth --enable-libwebp
--enable-libx264 --enable-libx265 --enable-libxvid --enable-libaom --enable-libopenjpeg
--enable-libvpx --enable-mediafoundation --enable-libass --enable-libfreetype --enable-libfribidi
--enable-libharfbuzz --enable-libvidstab --enable-libvmaf --enable-libzimg --enable-amf
--enable-cuda-llvm --enable-cuvid --enable-dxva2 --enable-d3d11va --enable-d3d12va
--enable-ffnvcodec --enable-libvpl --enable-nvdec --enable-nvenc --enable-vaapi --enable-openal
--enable-libgme --enable-libopenmpt --enable-libopencore-amrwb --enable-libmp3lame
--enable-libtheora --enable-libvo-amrwbenc --enable-libgsm --enable-libopencore-amrnb
--enable-libopus --enable-libspeex --enable-libvorbis --enable-librubberband
```

静态链接进该 ffmpeg 二进制的 GPL 系库（源码不在 FFmpeg 源码树内，需从各自项目获取）：

| 库 | 构建版本 | 用途 | 许可 | 源码地址 |
|---|---|---|---|---|
| libx264 | `0.165.3223`（core 165 r3223） | H.264 编码 | GPL-2.0-or-later | https://code.videolan.org/videolan/x264 |
| libx265 | `4.3-107-g0aa41217` | HEVC 编码 | GPL-2.0 | https://bitbucket.org/multicoreware/x265_git |
| libxvid | `xvidcore 1.3.7-5` | MPEG-4 ASP 编码 | GPL-2.0-or-later | https://labs.xvid.com/ · https://github.com/arthenica/xvidcore |
| libvidstab | `vid.stab v1.1.0-291-ge2445c4` | 视频稳定 | GPL-2.0-or-later | https://github.com/georgmartius/vid.stab |
| librubberband | `v4.0.0-2-ge4296ac` | 变速/变调 | GPL-2.0-or-later | https://github.com/breakfastquay/rubberband |

### 关于「对应源码」

本程序自身的 Rust 源码**不是** ffmpeg 二进制的对应源码。按 GPL-3.0 第 6 条，
分发本程序二进制时提供的对应源码是 Release `v1.1.0` 附带的
`ffmpeg-9.1-source.tar.xz`（FFmpeg 9.1 完整源码 + 该构建的编译参数与构建脚本），
以及上文各 GPL 库的源码地址。