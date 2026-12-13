# 第三方组件许可声明

Third-Party Notices for AI_16606（Rust 版）

本程序在编译期与运行期使用了下列第三方组件。各组件的版权归其各自作者所有，
本声明不改变、也不替代其原有许可条款。

---

## 一、内嵌二进制组件

### FFmpeg — GPL v3

| 项目 | 内容 |
|---|---|
| 组件 | FFmpeg |
| 版本 | `9.1-essentials_build-www.gyan.dev`（构建日期 2026-11-20） |
| 构建者 | gyan.dev（https://www.gyan.dev/ffmpeg/builds/） |
| 构建参数 | 见下方「编译配置」，`libavcodec 63.24.100` |
| 构建工具链 | gcc 16.2.0 (Rev6, Built by MSYS2 project)，静态链接 |
| 版权 | Copyright (c) 2000-2026 the FFmpeg developers |
| 许可 | **GNU General Public License v3.0 or later（GPL-3.0-or-later）** |
| 项目主页 | https://ffmpeg.org/ |
| 对应源码（上游） | https://github.com/FFmpeg/FFmpeg/commit/74e4393595 |
| 对应源码包 | 本仓库 Release `v1.1.0` 附件 `ffmpeg-9.1-source.tar.xz` |

**内嵌方式**：本程序的 `build.rs` 调用 Windows 自带的 `makecab`，把 `resources\ffmpeg.exe`
压缩为 LZX/21 的 cabinet，再以 `include_bytes!` 编入 `AI_16606.exe`。首次运行时用系统
自带的 `expand` 释放到 `%LOCALAPPDATA%\ProStream\bin\ffmpeg.exe`，之后复用。

本程序**不链接** ffmpeg 的 libav* 库，而是以独立进程方式调用该 `ffmpeg.exe`
（通过 stdin 管道喂帧、读取 stderr 进度）。由于该 ffmpeg 构建启用了 `--enable-gpl`，
这个 ffmpeg 二进制整体受 **GPL-3.0-or-later** 约束；按 GPL-3.0 第 6 条，分发含该二进制的
本程序时已同时提供其对应源码，即上述 `ffmpeg-9.1-source.tar.xz`。

该源码包内含 FFmpeg 9.1 完整源码树、`COPYING.GPLv3`（GPL-3.0 全文，与本仓库
[LICENSE](LICENSE) 一致）、`COPYING.GPLv2`、`COPYING.LGPLv3` 等许可证全文，以及
`GYAN_BUILD_INFO/` 目录（实测 configure 参数、可复现构建脚本、外部库版本清单）。

### 编译配置（从发布二进制实测，逐字）

```
configuration: --enable-gpl --enable-version3 --enable-static --disable-w32threads
--disable-autodetect --enable-cairo --enable-fontconfig --enable-iconv --enable-gnutls
--enable-libxml2 --enable-gmp --enable-bzlib --enable-lzma --enable-zlib --enable-libcurl
--enable-libsrt --enable-libssh --enable-libzmq --enable-avisynth --enable-sdl2
--enable-vapoursynth --enable-libwebp --enable-libx264 --enable-libx265 --enable-libxvid
--enable-libaom --enable-libopenjpeg --enable-libvpx --enable-mediafoundation
--enable-libass --enable-libfreetype --enable-libfribidi --enable-libharfbuzz
--enable-libvidstab --enable-libvmaf --enable-libzimg --enable-amf --enable-cuda-llvm
--enable-cuvid --enable-dxva2 --enable-d3d11va --enable-d3d12va --enable-ffnvcodec
--enable-libvpl --enable-nvdec --enable-nvenc --enable-vaapi --enable-openal
--enable-libgme --enable-libopenmpt --enable-libopencore-amrwb --enable-libmp3lame
--enable-libtheora --enable-libvo-amrwbenc --enable-libgsm --enable-libopencore-amrnb
--enable-libopus --enable-libspeex --enable-libvorbis --enable-librubberband
```

（版本与库号实测：`libavcodec 63.24.100` / `libavformat 63.16.100` /
`libavfilter 12.8.100` / `libavutil 61.19.100`）

### 该 ffmpeg 构建内含的 GPL 组件

以下库被**静态编译进**上述 ffmpeg 二进制，其源码不在 FFmpeg 源码树内，
需从各自项目获取（版本为 gyan.dev 官方清单所列，并与二进制实测交叉核对）：

| 组件 | 构建版本 | 用途 | 许可 | 源码 |
|---|---|---|---|---|
| libx264 | `0.165.3223`（core 165 r3223） | H.264 视频编码 | GPL-2.0-or-later | https://code.videolan.org/videolan/x264 |
| libx265 | `4.3-107-g0aa41217` | H.265 / HEVC 编码 | GPL-2.0 | https://bitbucket.org/multicoreware/x265_git |
| libxvid | `xvidcore 1.3.7-5` | MPEG-4 ASP 编码 | GPL-2.0-or-later | https://labs.xvid.com/ · https://github.com/arthenica/xvidcore |
| libvidstab | `vid.stab v1.1.0-291-ge2445c4` | 视频稳定 | GPL-2.0-or-later | https://github.com/georgmartius/vid.stab |
| librubberband | `v4.0.0-2-ge4296ac` | 变速/变调（音频） | GPL-2.0-or-later | https://github.com/breakfastquay/rubberband |

同构建中其余外部库为非 GPL 系（BSD / LGPL / Apache 等），不影响 GPL 义务，仅备查：
libaom `v3.15.3-196`、libvpx `v1.17.0-100`、libvmaf `v3.2.1-71`、libtheora
`v1.2.0alpha1-224`、libvorbis `v1.3.7-37`、libopus `v1.6.1-101`、libspeex
`Speex-1.2.1-58`、libwebp `v1.6.0-398`、lame `4.0-1`、opencore-amr `0.1.6-1`、
vo-amrwbenc `v0.1.3-7`、gsm `1.0.24-1`、zimg `3.0.6`。

---

## 二、Rust 依赖（crate）

以下为本程序 `源码/src` 中直接引用的 crate。完整依赖树（含间接依赖）以
`Cargo.toml` / `Cargo.lock` 为准。

| crate | 用途 | 许可 |
|---|---|---|
| anyhow | 错误处理 | MIT OR Apache-2.0 |
| serde | 序列化框架 | MIT OR Apache-2.0 |
| serde_json | JSON 读写（渲染任务、轨迹文件） | MIT OR Apache-2.0 |
| once_cell | 惰性静态初始化 | MIT OR Apache-2.0 |
| chrono | 日期时间 | MIT OR Apache-2.0 |
| parking_lot | 同步原语 | MIT OR Apache-2.0 |
| crossbeam-channel | 多线程通道 | MIT OR Apache-2.0 |
| bytemuck | 零拷贝类型转换（BGRA→NV12 管线） | Zlib OR Apache-2.0 OR MIT |
| windows | Win32 API 绑定（WASAPI、GDI、DirectShow） | MIT OR Apache-2.0 |
| windows-capture | Windows Graphics Capture 屏幕采集 | MIT |
| fast_image_resize | 图像缩放 | MIT OR Apache-2.0 |
| image | PNG 编解码（截图） | MIT OR Apache-2.0 |
| eframe | GUI 框架 | MIT OR Apache-2.0 |
| egui | 即时模式 GUI | MIT OR Apache-2.0 |
| rfd | 原生文件对话框 | MIT |

各 crate 的许可全文见其官方仓库或 crates.io 页面。MIT 与 Apache-2.0 的完整文本见：

- MIT: https://opensource.org/licenses/MIT
- Apache-2.0: https://www.apache.org/licenses/LICENSE-2.0

---

## 三、本程序自身

AI_16606（Rust 版）以 **GPL-3.0-or-later** 发布，
Copyright (C) 2026 ZCQ_12088016606，完整条款见 [LICENSE](LICENSE)。

如需在闭源产品中集成或免除源码公开义务，须事先取得作者书面商业授权，
详见 [COMMERCIAL.md](COMMERCIAL.md)。

---

## 四、如何获取源码

| 内容 | 位置 |
|---|---|
| AI_16606 自身源码 | 本仓库（main 分支）`源码/` |
| FFmpeg 9.1 源码（含构建信息） | Release `v1.1.0` 附件 `ffmpeg-9.1-source.tar.xz`；或 https://github.com/FFmpeg/FFmpeg/commit/74e4393595 |
| 上述 GPL 编码库 | 见上文各组件「源码」列 |
| Rust crates | crates.io 对应版本，或 `cargo vendor` 导出 |
