// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 摄像头：复用内嵌 ffmpeg 的 DirectShow 采集能力，录制时同步录一路摄像头视频。
// 不引入任何原生摄像头依赖；无设备时调用方应优雅降级。

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// 不弹控制台窗口
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 枚举 DirectShow 视频设备名（取 ffmpeg stderr 里的 `"设备名" (video)` 行）
pub fn list_video_devices(ffmpeg: &Path) -> Vec<String> {
    let out = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    let Ok(o) = out else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&o.stderr);
    let mut devices = Vec::new();
    for line in text.lines() {
        if !line.contains("(video)") {
            continue;
        }
        if let Some(start) = line.find('"') {
            if let Some(len) = line[start + 1..].find('"') {
                let name = line[start + 1..start + 1 + len].to_string();
                if !name.is_empty() && !devices.contains(&name) {
                    devices.push(name);
                }
            }
        }
    }
    devices
}

/// 启动摄像头录制（编码为 H.264 MP4）
pub fn start(ffmpeg: &Path, device: &str, out: &Path) -> std::io::Result<Child> {
    Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "dshow",
            "-rtbufsize",
            "256M",
            "-i",
            &format!("video={device}"),
        ])
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(out)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
}

/// 结束摄像头录制：优先让它自己收尾（写入 q），超时再强杀，保证 MP4 索引完整
pub fn stop(mut child: Child) {
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(b"q\n");
        let _ = stdin.flush();
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
