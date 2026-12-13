# resources 目录

## ffmpeg.cab —— 内嵌的 ffmpeg（必需）

`src/ffmpeg.rs` 在**编译期**把 cab 整块嵌进 exe：

```rust
const EMBEDDED_CAB: &[u8] = include_bytes!(env!("PROSTREAM_FFMPEG_CAB"));
```

这两个环境变量由 `build.rs` 注入，不需要手改代码：

| 变量 | 含义 | 来源 |
|---|---|---|
| `PROSTREAM_FFMPEG_CAB` | cab 的绝对路径 | 默认 `resources\ffmpeg.cab`，可用同名环境变量覆盖 |
| `PROSTREAM_FFMPEG_LEN` | cab 解压后 `ffmpeg.exe` 的字节数 | `resources\ffmpeg.len`（`build.ps1` 生成） |

运行时首次启动会把 cab 落到 `%LOCALAPPDATA%\ProStream\bin\`，用系统 `expand` 解出
`ffmpeg.exe`，校验大小后才原子改名复用。

### 本版实际内嵌的版本（实测，非推测）

| 项目 | 值 |
|---|---|
| 来源 | gyan.dev `ffmpeg 9.1 essentials build` |
| cab 大小 | 33,105,679 字节 |
| cab SHA256 | 见同目录 `ffmpeg.cab.sha256` |
| 解压后 ffmpeg.exe | 110,590,976 字节 |
| ffmpeg.exe SHA256 | `ed8f66cb877087a96f5bbb40a2944f0e764f2ad8870d5cb647360d912e62bc07` |
| 配置 | `--enable-gpl --enable-version3 --enable-static` + libx264/libx265/libxvid/libvidstab/librubberband 等 |

### 重建 ffmpeg.cab

如仓库里的 cab 缺失或需要换版本：

1. 下载 gyan.dev 的 `ffmpeg-release-essentials.zip`：<https://www.gyan.dev/ffmpeg/builds/>
2. 把 `bin\ffmpeg.exe` 复制到本目录，重命名为 `ffmpeg.exe`
3. 运行 `build.ps1`，脚本会自动执行：

```powershell
makecab /D CompressionType=LZX /D CompressionMemory=21 /D MaxDiskSize=0 ffmpeg.exe ffmpeg.cab
expand ffmpeg.cab <临时文件>   # 量出解压后大小，写入 ffmpeg.len
```

也可以手工指定现成 cab：`build.ps1 -Cab D:\path\ffmpeg.cab`。

自检（解压后应包含全部所需编码器）：

```powershell
.\ffmpeg.exe -hide_banner -encoders | findstr /i "h264_nvenc libx264 libvpx libaom"
```

## app.ico / app_icon.png

- `app.ico`：由 `app.rc` 用 `1 ICON "app.ico"` 编进 exe（windres 拆成 `RT_ICON(1)` + `RT_GROUP_ICON(1)`）。
- `app_icon.png`：`ui.rs` 用 `include_bytes!` 读它，设置窗口/任务栏图标（避免 Windows 显示占位图标）。

## ffmpeg 的 GPL 义务

ffmpeg 是 GPL 构建，分发含它的二进制时必须同时提供**对应源码**。对应源码包不在本目录、
也不在 git 里，而是挂在 Release 资产上（`ffmpeg-9.1-source.tar.xz`，含 gyan 补丁信息、
configure 串、静态链接 GPL 库清单与构建脚本）。详见仓库根目录 `THIRD_PARTY_NOTICES.md`。
