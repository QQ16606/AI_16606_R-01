// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 单个 ffmpeg 编码进程：视频/音频分别走本地 TCP 输入（等价原版 pipe:0 / pipe:3），
// 边录边写 fMP4；视频用 h264_nvenc 硬编（不可用时回退 libx264）。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::os::windows::process::CommandExt;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::recorder::{Container, VideoCodec};

pub struct EncoderProc {
    pub child: Child,
    pub video: Option<std::process::ChildStdin>,
    pub audio_rx: Option<std::sync::mpsc::Receiver<TcpStream>>,
    pub log: Arc<Mutex<VecDeque<String>>>,
    pub path: PathBuf,
}

pub struct EncoderSpec<'a> {
    pub ffmpeg: &'a Path,
    pub out: &'a Path,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub audio: Option<(u32, u16)>,
    pub nvenc: bool,
    pub codec: VideoCodec,
    pub container: Container,
}

fn accept_stream(listener: &TcpListener, seconds: u64) -> Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        match listener.accept() {
            Ok((s, _)) => {
                s.set_nonblocking(false)?;
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() > deadline {
                    bail!("等待 ffmpeg 连接超时");
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

pub fn spawn(spec: &EncoderSpec<'_>) -> Result<EncoderProc> {
    let audio_listener = if spec.audio.is_some() {
        Some(TcpListener::bind("127.0.0.1:0").context("绑定音频端口失败")?)
    } else {
        None
    };
    let aport = audio_listener
        .as_ref()
        .map(|l| l.local_addr().map(|a| a.port()))
        .transpose()?;

    let mut args: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| {
        for it in items {
            args.push((*it).to_string());
        }
    };

    push(&["-hide_banner", "-loglevel", "warning", "-y"]);
    // 视频按固定帧率（1/fps）打时间戳：上层已按采集时刻补帧/对齐槽位，
    // 不用 wallclock 读时间，避免管道缓冲把画面整体拖后造成音画不同步。
    push(&["-f", "rawvideo", "-pix_fmt", "nv12"]);
    push(&["-s", &format!("{}x{}", spec.width, spec.height)]);
    push(&["-r", &spec.fps.to_string()]);
    push(&["-i", "pipe:0"]);

    if let Some((rate, _ch)) = spec.audio {
        push(&["-f", "s16le", "-ar", &rate.to_string(), "-ac", "2"]);
        let port = aport.ok_or_else(|| anyhow::anyhow!("缺少音频端口"))?;
        push(&["-i", &format!("tcp://127.0.0.1:{port}")]);
    }

    let gop = (spec.fps * 2).to_string();
    push(&["-map", "0:v"]);
    match spec.codec {
        VideoCodec::H264 => {
            let br = format!("{}k", spec.bitrate_kbps);
            if spec.nvenc {
                let buf = format!("{}k", spec.bitrate_kbps * 2);
                // 输入已是 NV12（yuv420p），nvenc 默认 profile 即可，无需 swscale
                push(&[
                    "-c:v", "h264_nvenc", "-preset", "p4", "-tune", "ll", "-rc", "vbr",
                ]);
                push(&["-cq", "20", "-b:v", &br, "-maxrate", &br, "-bufsize", &buf]);
                push(&["-g", &gop, "-bf", "0"]);
            } else {
                push(&[
                    "-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-pix_fmt",
                    "yuv420p",
                ]);
                push(&["-g", &gop]);
            }
        }
        VideoCodec::Av1 => {
            // 该 ffmpeg 构建只带 libaom-av1；realtime 档在 1080p 以下可用。
            push(&[
                "-c:v", "libaom-av1", "-usage", "realtime", "-cpu-used", "8", "-row-mt", "1",
                "-crf", "32", "-b:v", "0", "-g", &gop, "-pix_fmt", "yuv420p",
            ]);
        }
        VideoCodec::Vp9 => {
            let br = format!("{}k", spec.bitrate_kbps);
            // VP9 profile 0 = 4:2:0
            push(&[
                "-c:v", "libvpx-vp9", "-deadline", "realtime", "-cpu-used", "8", "-row-mt",
                "1", "-b:v", &br, "-g", &gop, "-pix_fmt", "yuv420p",
            ]);
        }
        VideoCodec::Vp8 => {
            let br = format!("{}k", spec.bitrate_kbps);
            // VP8 只支持 4:2:0，保持 yuv420p（ffmpeg 会自动做一次色度下采样）
            push(&[
                "-c:v", "libvpx", "-deadline", "realtime", "-cpu-used", "8", "-b:v", &br,
                "-g", &gop, "-pix_fmt", "yuv420p",
            ]);
        }
    }

    // 只改写码流 VUI 标注（BT.709 limited），不经过 swscale，不会改动像素。
    // 不能直接用 -colorspace/-color_range：那会触发 swscale 再转换一次，导致颜色变暗。
    if spec.codec == VideoCodec::H264 {
        push(&[
            "-bsf:v",
            "h264_metadata=video_full_range_flag=0:colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1",
        ]);
    }

    if spec.audio.is_some() {
        match spec.container {
            Container::Mp4 => push(&["-map", "1:a", "-c:a", "aac", "-b:a", "192k"]),
            Container::WebM => push(&["-map", "1:a", "-c:a", "libopus", "-b:a", "160k"]),
        }
    } else {
        push(&["-an"]);
    }

    push(&["-fps_mode", "passthrough"]);
    match spec.container {
        Container::Mp4 => {
            push(&["-movflags", "+frag_keyframe+empty_moov+default_base_moof"]);
            push(&["-f", "mp4"]);
        }
        Container::WebM => {
            // WebM 需要可流式解析：用 live 模式写 Cluster
            push(&["-f", "webm", "-cluster_time_limit", "1000"]);
        }
    }
    args.push(spec.out.to_string_lossy().to_string());

    let mut child = Command::new(spec.ffmpeg)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW：不弹出 ffmpeg 控制台黑框
        .spawn()
        .with_context(|| format!("启动 ffmpeg 失败：{}", spec.ffmpeg.display()))?;

    if std::env::var_os("PROSTREAM_DEBUG").is_some() {
        eprintln!("[ffmpeg pid={}] {}", child.id(), args.join(" "));
    }

    let log: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));

    if let Some(stderr) = child.stderr.take() {
        let log2 = log.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let mut guard = log2.lock().unwrap();
                if guard.len() >= 200 {
                    guard.pop_front();
                }
                guard.push_back(line);
            }
        });
    }

    // 视频走 stdin（等价原版 pipe:0）；音频连接由 ffmpeg 稍后发起，
    // 交给后台线程接收，不能在这里串行等待（否则 find_stream_info 会互锁）。
    let video = child.stdin.take();

    let audio_rx = audio_listener.map(|listener| {
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            if let Ok(s) = accept_stream(&listener, 20) {
                let _ = tx.send(s);
            }
        });
        rx
    });

    Ok(EncoderProc {
        child,
        video,
        audio_rx,
        log,
        path: spec.out.to_path_buf(),
    })
}

impl EncoderProc {
    pub fn take_streams(
        &mut self,
    ) -> (
        Option<std::process::ChildStdin>,
        Option<std::sync::mpsc::Receiver<TcpStream>>,
    ) {
        (self.video.take(), self.audio_rx.take())
    }

    pub fn wait(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status.code().unwrap_or(-1)),
                Ok(None) => {
                    if Instant::now() > deadline {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        return None;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => return None,
            }
        }
    }

    pub fn log_tail(&self, n: usize) -> String {
        let guard = self.log.lock().unwrap();
        let start = guard.len().saturating_sub(n);
        guard.iter().skip(start).cloned().collect::<Vec<_>>().join("\n")
    }
}
