# resources 目录

## ffmpeg.exe（必须自行准备，未入库）

程序在编译期用 `include_bytes!` 把 `resources\ffmpeg.exe` 内嵌进 exe，
因此**构建前必须先放好这个文件**，否则编译会报错提示。

请下载 Windows 64 位构建（推荐 gyan.dev 的 essentials 版，含 libx264 / libvpx / libaom / NVENC）：

  https://www.gyan.dev/ffmpeg/builds/  → `ffmpeg release essentials.zip`
  解压后把 `bin\ffmpeg.exe` 复制到本目录，重命名为 `ffmpeg.exe`

要求：单个 exe 即可（静态构建），版本需包含：

```
h264_nvenc  libx264  libvpx  libvpx vp9  libaom av1  aac  libopus
```

可用下面的命令自检：

```powershell
.\ffmpeg.exe  hide_banner  encoders | findstr /i "h264_nvenc libx264 libvpx libaom"
```

## app.ico / app_icon.png

程序图标：`app.ico` 供 `app.rc` 编译进 exe 资源；`app_icon.png` 用于设置窗口/任务栏图标。

## 为什么 ffmpeg 不入库

  iitee 单文件上限 100 MB，而 essentials 版 `ffmpeg.exe` 约 105 MB；
  ffmpeg 为第三方 iPL 组件，单独分发更清晰。