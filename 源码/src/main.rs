// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// ProStream Recorder — Rust 原生实现
// 实时双路录制：<name>.mp4（原片） + <name>_光标追踪.mp4（实时运镜）

mod analysis;
mod audio;
mod camera;
mod capture;
mod config;
mod cursor;
mod encoder;
mod ffmpeg;
mod guard;
mod pipeline;
mod recorder;
mod render;
mod shot;
mod ui;
mod webcam;

use std::path::PathBuf;
use std::time::Duration;

use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

use crate::recorder::{Session, SessionConfig};

fn enable_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn default_output_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile).join("Videos");
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn arg_value(args: &[String], key: &str) -> Option<String> {
    args.iter()
        .position(|a| a == key)
        .and_then(|i| args.get(i + 1).cloned())
}

fn run_cli(args: &[String]) -> anyhow::Result<()> {
    let out_dir = arg_value(args, "--out")
        .map(PathBuf::from)
        .unwrap_or_else(default_output_dir);
    let seconds: u64 = arg_value(args, "--seconds")
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let monitor_index: usize = arg_value(args, "--monitor")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let fps = crate::config::FPS;
    // 0 = 自动（按输出分辨率套原版码率阶梯），与原版 index.html 一致
    let bitrate_arg: u32 = arg_value(args, "--bitrate")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let base_name = arg_value(args, "--name").unwrap_or_else(recorder::default_base_name);
    let cursor_track = !args.iter().any(|a| a == "--no-cursor");
    let audio = !args.iter().any(|a| a == "--no-audio");
    let bbe = !args.iter().any(|a| a == "--no-bbe");
    let audio_gain: f32 = arg_value(args, "--gain")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1.2);
    let out_width: u32 = arg_value(args, "--width")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1920);
    let out_height: u32 = arg_value(args, "--height")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1080);
    let bitrate = if bitrate_arg == 0 {
        crate::ui::auto_bitrate(out_width, out_height)
    } else {
        bitrate_arg
    };
    let codec = match arg_value(args, "--codec").as_deref() {
        Some("av1") => recorder::VideoCodec::Av1,
        Some("vp9") => recorder::VideoCodec::Vp9,
        Some("vp8") => recorder::VideoCodec::Vp8,
        _ => recorder::VideoCodec::H264,
    };
    let container = match arg_value(args, "--container").as_deref() {
        Some("webm") => recorder::Container::WebM,
        _ => recorder::Container::Mp4,
    };
    let w_zoom = !args.iter().any(|a| a == "--no-w-zoom");

    let ffmpeg = recorder::ffmpeg_path()?;
    println!("ffmpeg: {} ({})", ffmpeg.display(), ffmpeg::version(&ffmpeg));

    let session = Session::start(SessionConfig {
        ffmpeg,
        monitor_index,
        output_dir: out_dir,
        base_name,
        fps,
        bitrate_kbps: bitrate,
        out_width,
        out_height,
        codec,
        container,
        cursor_track,
        w_zoom,
        audio,
        bbe,
        audio_gain,
        duration_limit: Some(Duration::from_secs(seconds)),
    })?;

    println!("录制中，{seconds} 秒后自动停止…");
    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
    }

    let stats = session.inner.stats.clone();
    let mut result = session.stop();
    println!(
        "统计：帧 {}，丢帧 {}，原片 {:.1} MB，光标版 {:.1} MB",
        stats.frames.load(std::sync::atomic::Ordering::Relaxed),
        stats.dropped.load(std::sync::atomic::Ordering::Relaxed),
        stats.bytes_a.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1048576.0,
        stats.bytes_b.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1048576.0,
    );
    println!("已保存：{}", result.original.display());
    // 追踪版已在独立后台进程里渲染：CLI 等待它结束，便于脚本化验证
    if let Some(mut child) = result.render_child.take() {
        let pid = child.id();
        println!("光标追踪版后台渲染中（pid={pid}），等待完成…");
        let t0 = std::time::Instant::now();
        let _ = child.wait();
        println!("后台渲染进程退出，用时 {:.1}s", t0.elapsed().as_secs_f64());
    }
    if let Some(tracked) = &result.tracked {
        if tracked.exists() {
            println!("已保存：{}", tracked.display());
        } else {
            println!("光标追踪版未生成：{}", tracked.display());
        }
    }
    if let Some(log_path) = &result.render_log {
        if let Ok(text) = std::fs::read_to_string(log_path) {
            if !text.trim().is_empty() {
                println!("--- 后台渲染 ---\n{text}");
            }
        }
    }
    if !result.log.is_empty() {
        println!("--- ffmpeg ---\n{}", result.log);
    }
    Ok(())
}

/// GUI 模式隐藏自身控制台窗口，避免双击运行时出现黑框
fn hide_console() {
    use windows::Win32::System::Console::GetConsoleWindow;
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
    unsafe {
        let hwnd = GetConsoleWindow();
        if !hwnd.is_invalid() {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// GUI 模式下控制台被隐藏，单实例冲突时用弹窗提示，避免"双击只闪一下"的困惑
#[allow(dead_code)]
fn show_instance_conflict() {
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONINFORMATION, MB_OK,
    };
    let text: Vec<u16> = "ProStream 已有一个实例在运行。\n\n请先从任务栏还原并关闭它（或结束 ProStream-5/6 等旧版本进程），再启动新版本。\0"
        .encode_utf16()
        .collect();
    let caption: Vec<u16> = "ProStream Recorder\0".encode_utf16().collect();
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // 隐藏 CLI：后台渲染进程模式（由主程序用 CREATE_NO_WINDOW 启动自身 exe）。
    // 必须放在单实例锁之前：主窗口运行时已持有锁，子进程不应因此退出。
    if let Some(job) = arg_value(&args, "--render-job") {
        return render::run_render_job_file(std::path::Path::new(&job));
    }

    enable_dpi_awareness();

    // 命令行截图：prostream --snapshot --out a.png [--monitor 0]
    if args.iter().any(|a| a == "--snapshot") {
        let out = arg_value(&args, "--out").unwrap_or_else(|| "snapshot.png".to_string());
        let monitor: usize = arg_value(&args, "--monitor")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        // 先解析 ffmpeg：顺带触发内嵌释放，确保不依赖外部文件
        let ffmpeg = recorder::ffmpeg_path()?;
        println!("ffmpeg: {} ({})", ffmpeg.display(), ffmpeg::version(&ffmpeg));
        let rect = shot::monitor_rect(monitor)
            .ok_or_else(|| anyhow::anyhow!("取不到显示器区域（monitor={monitor}）"))?;
        shot::capture_to_png(rect, std::path::Path::new(&out))?;
        println!("已截图：{out}（{}x{}）", rect.2, rect.3);
        return Ok(());
    }

    // 命令行枚举摄像头：prostream --list-cameras
    if args.iter().any(|a| a == "--list-cameras") {
        let ffmpeg = recorder::ffmpeg_path()?;
        let devices = webcam::list_video_devices(&ffmpeg);
        if devices.is_empty() {
            println!("未检测到摄像头设备");
        } else {
            for d in devices {
                println!("摄像头：{d}");
            }
        }
        return Ok(());
    }

    // [guard] 9) 单实例锁：双击两次/旧进程还没收尾时，第二个实例直接退出，
    // 避免两个进程同时往同一个输出写 MP4 把索引写坏。
    let _instance = match guard::acquire_single_instance() {
        Some(l) => l,
        None => {
            println!("ProStream 已有实例在运行（避免并发写同一输出），本次退出。");
            return Ok(());
        }
    };

    if args.iter().any(|a| a == "--cli") {
        // [guard] 6/7) 启动恢复：抢救残留临时产物、续跑未完成的追踪版
        if let Ok(ffmpeg) = recorder::ffmpeg_path() {
            guard::recover_on_launch(&ffmpeg);
        }
        return run_cli(&args);
    }
    hide_console();
    // 只读检查：上次是否被强制结束（有 pending/staging 说明还没封装完）
    let alert = {
        let pending = guard::read_pending().len();
        let staging = guard::read_staging().len();
        if pending + staging > 0 {
            Some(format!(
                "上次进程被强制结束：{pending} 个待封装任务 / {staging} 个临时文件，正在自动恢复封装"
            ))
        } else {
            None
        }
    };
    // GUI 模式下后台恢复，避免拖慢窗口启动
    std::thread::spawn(|| {
        if let Ok(ffmpeg) = recorder::ffmpeg_path() {
            guard::recover_on_launch(&ffmpeg);
        }
    });
    ui::run(alert)
}
