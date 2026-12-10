// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 录制会话：启动双路 ffmpeg + 采集 + 指针采样 + 输出流水线，停止时同步收尾。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows_capture::capture::{CaptureControl, GraphicsCaptureApiHandler};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

use crate::analysis::MotionAnalyzer;
use crate::audio;
use crate::camera::Camera;
use crate::capture::{BoxError, CaptureHandler};
use crate::config::{AUDIO_RATE_FALLBACK, DEPTH};
use crate::cursor::{self, ScreenRect};
use crate::encoder::{self, EncoderProc, EncoderSpec};
use crate::ffmpeg;
use crate::guard;
use crate::pipeline::{self, FrameJob, Stats};

pub struct Inner {
    pub camera: Mutex<Camera>,
    pub motion: Mutex<MotionAnalyzer>,
    pub cursor: Mutex<(f32, f32)>,
    pub stop: AtomicBool,
    /// 第一帧视频的采集时刻（相对录制起点，毫秒；存值 +1，0 表示未到）
    pub first_frame_ms: AtomicU64,
    pub tx_full: Sender<FrameJob>,
    pub tx_crop: Option<Sender<FrameJob>>,
    pub stats: Arc<Stats>,
    pub started: Instant,
    pub logs: Mutex<Vec<String>>,
    /// 供停止后离线渲染光标追踪版使用的镜头事件（原版 focus-rig 逻辑）
    pub trace: Mutex<Vec<crate::render::TraceShot>>,
    /// 镜头事件 sidecar 路径（`<base>.trace.jsonl`，位于输出目录）
    pub trace_path: PathBuf,
    /// 事件持续落盘的句柄（每来一个事件 append + flush，进程被杀后可恢复）
    pub trace_file: Mutex<Option<std::fs::File>>,
    /// 目标帧率：采集端按此节流，避免 144Hz 屏幕空转和队列丢帧造成抖动
    pub fps: u32,
    pub next_due: Mutex<f64>,
}

impl Inner {
    pub fn elapsed_ms(&self) -> f64 {
        self.started.elapsed().as_secs_f64() * 1000.0
    }

    /// 记录一个镜头事件：内存 + 立即 append/flush 到 `.trace.jsonl`
    pub fn push_trace(&self, shot: crate::render::TraceShot) {
        self.trace.lock().push(shot);
        let mut file = self.trace_file.lock();
        if let Some(f) = file.as_mut() {
            if let Ok(line) = serde_json::to_string(&shot) {
                use std::io::Write;
                let _ = f.write_all(line.as_bytes());
                let _ = f.write_all(b"\n");
                let _ = f.flush();
            }
        }
    }

    /// 记录第一帧视频时间（作为音视频共同的时间原点）
    pub fn mark_first_frame(&self, t_ms: f64) {
        let v = (t_ms.max(0.0) as u64) + 1;
        let _ = self
            .first_frame_ms
            .compare_exchange(0, v, Ordering::Relaxed, Ordering::Relaxed);
    }

    pub fn video_origin_ms(&self) -> Option<f64> {
        let v = self.first_frame_ms.load(Ordering::Relaxed);
        if v == 0 {
            None
        } else {
            Some((v - 1) as f64)
        }
    }

    pub fn log(&self, line: impl Into<String>) {
        let mut logs = self.logs.lock();
        if logs.len() >= 300 {
            logs.remove(0);
        }
        logs.push(line.into());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    Av1,
    Vp9,
    H264,
    Vp8,
}

impl VideoCodec {
    pub fn label(self) -> &'static str {
        match self {
            VideoCodec::Av1 => "AV1 (High Efficiency)",
            VideoCodec::Vp9 => "VP9 (Google Standard)",
            VideoCodec::H264 => "H.264 (High Profile)",
            VideoCodec::Vp8 => "VP8 (Legacy)",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Container {
    WebM,
    Mp4,
}

impl Container {
    pub fn label(self) -> &'static str {
        match self {
            Container::WebM => "WebM (Recommended)",
            Container::Mp4 => "MP4 (Experimental)",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Container::WebM => "webm",
            Container::Mp4 => "mp4",
        }
    }
}

pub struct SessionConfig {
    pub ffmpeg: PathBuf,
    pub monitor_index: usize,
    pub output_dir: PathBuf,
    pub base_name: String,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// 输出分辨率（0 表示跟随显示器原生分辨率）
    pub out_width: u32,
    pub out_height: u32,
    pub codec: VideoCodec,
    pub container: Container,
    pub cursor_track: bool,
    /// 按 W 键放大
    pub w_zoom: bool,
    pub audio: bool,
    /// BBEE 音效增强（默认开）
    pub bbe: bool,
    /// 音频增益（原版默认 1.2）
    pub audio_gain: f32,
    pub duration_limit: Option<Duration>,
}

pub struct Session {
    pub inner: Arc<Inner>,
    pub original_path: PathBuf,
    pub tracked_path: Option<PathBuf>,
    meta: RenderMeta,
    control: Option<CaptureControl<CaptureHandler, BoxError>>,
    pumps: Vec<JoinHandle<()>>,
    tracker: Option<JoinHandle<()>>,
    audio: Option<JoinHandle<()>>,
    encoders: Vec<EncoderProc>,
    /// fsync 看护线程（每约 256MiB 落盘一次）
    fsync_stop: Arc<AtomicBool>,
    fsync_thread: Option<JoinHandle<()>>,
    /// pending 状态心跳线程（崩溃后可续跑）
    heartbeat: Option<JoinHandle<()>>,
    /// 输出去重占位（Drop 时释放）
    claim: Option<guard::OutputClaim>,
}

pub struct RenderMeta {
    pub ffmpeg: PathBuf,
    pub out_w: u32,
    pub out_h: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub container: Container,
}

pub struct SessionResult {
    pub original: PathBuf,
    /// 追踪版期望路径（可能仍在后台渲染中）
    pub tracked: Option<PathBuf>,
    /// 追踪版是否已交给后台进程渲染
    pub background_render: bool,
    /// 后台渲染子进程（GUI 直接丢弃，进程继续运行；CLI 可 wait 以等待完成）
    pub render_child: Option<std::process::Child>,
    /// 后台渲染进程的日志文件（stderr）
    pub render_log: Option<PathBuf>,
    pub log: String,
}

pub fn list_monitors() -> Vec<(usize, String, u32, u32)> {
    let mut out = Vec::new();
    if let Ok(list) = Monitor::enumerate() {
        for (i, m) in list.iter().enumerate() {
            let name = m.name().unwrap_or_else(|_| format!("显示器 {}", i + 1));
            let w = m.width().unwrap_or(0);
            let h = m.height().unwrap_or(0);
            out.push((i + 1, name, w, h));
        }
    }
    out
}

fn screen_rect(monitor: &Monitor) -> ScreenRect {
    unsafe {
        let mut info = MONITORINFO::default();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let ok = GetMonitorInfoW(HMONITOR(monitor.as_raw_hmonitor()), &mut info).as_bool();
        if ok {
            let RECT {
                left,
                top,
                right,
                bottom,
            } = info.rcMonitor;
            return ScreenRect {
                left: left as f32,
                top: top as f32,
                width: (right - left).max(1) as f32,
                height: (bottom - top).max(1) as f32,
            };
        }
    }
    ScreenRect {
        left: 0.0,
        top: 0.0,
        width: 1920.0,
        height: 1080.0,
    }
}

impl Session {
    pub fn start(cfg: SessionConfig) -> Result<Session> {
        // 帧率强制固定为 90fps（不再允许 UI/CLI 指定其他值）
        let cfg = SessionConfig {
            fps: crate::config::FPS,
            ..cfg
        };
        std::fs::create_dir_all(&cfg.output_dir)
            .with_context(|| format!("创建输出目录失败：{}", cfg.output_dir.display()))?;
        // [guard] 7) 记住输出目录，启动时扫描崩溃残留临时产物
        guard::remember_output_dir(&cfg.output_dir);

        let monitor = Monitor::from_index(cfg.monitor_index)
            .map_err(|e| anyhow!("选择显示器失败：{e}"))?;
        let width = monitor.width().map_err(|e| anyhow!("读取分辨率失败：{e}"))?;
        let height = monitor.height().map_err(|e| anyhow!("读取分辨率失败：{e}"))?;
        let rect = screen_rect(&monitor);

        // 输出分辨率（偶数对齐；0 表示原生）
        let mut out_w = if cfg.out_width > 0 { cfg.out_width } else { width };
        let mut out_h = if cfg.out_height > 0 { cfg.out_height } else { height };
        out_w = (out_w / 2 * 2).max(2);
        out_h = (out_h / 2 * 2).max(2);

        // 容器与编码器兼容性：原版 UI 允许任意组合，这里自动纠正成可编码组合
        let container = cfg.container;
        let mut codec = cfg.codec;
        match container {
            Container::WebM => {
                if codec == VideoCodec::H264 {
                    codec = VideoCodec::Vp9;
                }
            }
            Container::Mp4 => {
                if matches!(codec, VideoCodec::Vp8 | VideoCodec::Vp9) {
                    codec = VideoCodec::H264;
                }
            }
        }
        let ext = container.extension();

        let audio_fmt = if cfg.audio {
            audio::probe().or(Some((AUDIO_RATE_FALLBACK, 2)))
        } else {
            None
        };
        let nvenc = ffmpeg::has_nvenc(&cfg.ffmpeg);

        let original_path = cfg
            .output_dir
            .join(format!("{}.{}", cfg.base_name, ext));
        let tracked_path = if cfg.cursor_track {
            Some(
                cfg.output_dir
                    .join(format!("{}_光标追踪.{}", cfg.base_name, ext)),
            )
        } else {
            None
        };

        // [guard] 5) 原片备份：目标已存在时先挪成 `_原始`（永不覆盖，冲突用时间戳）
        guard::backup_existing_original(&original_path);
        // [guard] 5) 旧成品退让：同名追踪版已存在时挪成 `_旧成品_<ms>`，新版本另起
        if let Some(tp) = &tracked_path {
            if tp.exists() {
                let retreat = guard::unique_path(
                    |i| guard::old_product_path(tp, guard::now_ms() + i),
                    500,
                );
                let _ = guard::move_file(tp, &retreat);
            }
        }
        // [guard] 9) 同进程输出去重：同一路径只允许一个活动任务
        let claim = guard::claim_output(&original_path)?;

        let mut enc_a = encoder::spawn(&EncoderSpec {
            ffmpeg: &cfg.ffmpeg,
            out: &original_path,
            width: out_w,
            height: out_h,
            fps: cfg.fps,
            bitrate_kbps: cfg.bitrate_kbps,
            audio: audio_fmt,
            nvenc,
            codec,
            container,
        })
        .context("启动原片编码器失败")?;

        // 光标追踪版不再实时写盘：停止后按原版 focus-rig 逻辑离线渲染（效果与原版一致）
        let mut enc_b: Option<EncoderProc> = None;

        let (tx_full, rx_full) = crossbeam_channel::bounded(6);
        let (tx_crop, rx_crop) = if false {
            let (t, r) = crossbeam_channel::bounded(6);
            (Some(t), Some(r))
        } else {
            (None, None)
        };
        let stats = Arc::new(Stats::new());
        // 镜头事件 sidecar：录制过程中每个事件都 append + flush，进程被杀后可据此补渲染
        let trace_path = cfg
            .output_dir
            .join(format!("{}.trace.jsonl", cfg.base_name));
        let trace_file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&trace_path)
            .ok();
        let inner = Arc::new(Inner {
            camera: Mutex::new(Camera::new()),
            motion: Mutex::new(MotionAnalyzer::new()),
            cursor: Mutex::new((0.5, 0.5)),
            stop: AtomicBool::new(false),
            first_frame_ms: AtomicU64::new(0),
            tx_full: tx_full.clone(),
            tx_crop: tx_crop.clone(),
            stats: stats.clone(),
            started: Instant::now(),
            logs: Mutex::new(Vec::new()),
            trace: Mutex::new(Vec::new()),
            trace_path: trace_path.clone(),
            trace_file: Mutex::new(trace_file),
            fps: cfg.fps,
            next_due: Mutex::new(-1.0e9),
        });
        drop(tx_full);
        drop(tx_crop);

        // [guard] 1) fsync 看护线程：每约 256MiB 对输出文件落盘一次（不阻塞录制）
        let fsync_stop = Arc::new(AtomicBool::new(false));
        let fsync_thread = Some(guard::spawn_fsync_watcher(
            original_path.clone(),
            fsync_stop.clone(),
        ));

        // [guard] 6) pending 状态心跳：每 1s 记录当前镜头计划/time_shift，进程被杀后启动时可续跑
        let heartbeat = if let Some(tp) = &tracked_path {
            let hb_inner = inner.clone();
            let hb_orig = original_path.clone();
            let hb_out = tp.clone();
            let hb_w = out_w;
            let hb_h = out_h;
            let hb_fps = cfg.fps;
            let hb_bitrate = cfg.bitrate_kbps;
            let hb_container = ext.to_string();
            thread::Builder::new()
                .name("guard-pending".into())
                .spawn(move || loop {
                    if hb_inner.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    // 250ms 粒度等待，停止时可快速退出
                    let mut waited = 0u32;
                    while waited < 1000 && !hb_inner.stop.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(250));
                        waited += 250;
                    }
                    if hb_inner.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let shots = hb_inner.trace.lock().clone();
                    let entry = guard::PendingEntry {
                        video_path: hb_orig.to_string_lossy().to_string(),
                        output_path: hb_out.to_string_lossy().to_string(),
                        shots,
                        time_shift_ms: hb_inner.video_origin_ms().unwrap_or(0.0),
                        out_w: hb_w,
                        out_h: hb_h,
                        fps: hb_fps,
                        bitrate_kbps: hb_bitrate,
                        depth: DEPTH as f64,
                        container: hb_container.clone(),
                        phase: "recording".into(),
                        attempt: 0,
                        created_at: String::new(),
                        updated_at: guard::now_iso(),
                    };
                    let _ = guard::upsert_pending(&entry);
                })
                .ok()
        } else {
            None
        };

        let (video_a, audio_a) = enc_a.take_streams();
        let (video_b, audio_b) = match enc_b.as_mut() {
            Some(e) => e.take_streams(),
            None => (None, None),
        };
        let video_a = video_a.ok_or_else(|| anyhow!("原片视频流缺失"))?;

        let debug = std::env::var_os("PROSTREAM_DEBUG").is_some();
        let fps = cfg.fps;
        let mut pumps = Vec::new();
        {
            let stats = stats.clone();
            let writer_a: Box<dyn std::io::Write + Send> = Box::new(video_a);
            pumps.push(
                thread::Builder::new()
                    .name("encode-original".into())
                    .spawn(move || {
                        pipeline::run_full(
                            rx_full, writer_a, width, height, out_w, out_h, fps, stats, debug,
                        );
                    })
                    .context("启动原片输出线程失败")?,
            );
        }
        if let (Some(rx), Some(video_b)) = (rx_crop, video_b) {
            let stats = stats.clone();
            let writer_b: Box<dyn std::io::Write + Send> = Box::new(video_b);
            pumps.push(
                thread::Builder::new()
                    .name("encode-cursor".into())
                    .spawn(move || {
                        pipeline::run_crop(
                            rx, writer_b, width, height, out_w, out_h, fps, stats, debug,
                        );
                    })
                    .context("启动光标版输出线程失败")?,
            );
        }

        let audio_handle = audio_a.map(|a| audio::spawn(inner.clone(), a, audio_b, cfg.bbe, cfg.audio_gain));

        let tracker = cursor::spawn(inner.clone(), rect, cfg.w_zoom);

        let settings = Settings::new(
            monitor,
            CursorCaptureSettings::WithCursor,
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            inner.clone(),
        );

        let control = match CaptureHandler::start_free_threaded(settings) {
            Ok(c) => c,
            Err(e) => {
                inner.stop.store(true, Ordering::SeqCst);
                if let Some(t) = &inner.tx_crop {
                    let _ = t.send_timeout(FrameJob::stop(), Duration::from_secs(3));
                }
                let _ = inner
                    .tx_full
                    .send_timeout(FrameJob::stop(), Duration::from_secs(3));
                for p in pumps {
                    let _ = p.join();
                }
                if let Some(h) = audio_handle {
                    let _ = h.join();
                }
                let _ = tracker.join();
                for enc in [Some(&mut enc_a), enc_b.as_mut()].into_iter().flatten() {
                    let _ = enc.child.kill();
                    let _ = enc.child.wait();
                }
                return Err(anyhow!("采集启动失败：{e}"));
            }
        };

        inner.log(format!(
            "开始录制 {width}x{height}@{fps} 编码={} 音频={} 输出={}",
            if nvenc { "h264_nvenc" } else { "libx264" },
            if audio_fmt.is_some() { "开" } else { "关" },
            cfg.output_dir.display(),
            fps = cfg.fps
        ));
        // [guard] 6) 镜头事件持续落盘，进程被杀后可据此补渲染追踪版
        eprintln!(
            "[guard] 镜头事件落盘 path={} （ok={}）",
            trace_path.display(),
            inner.trace_file.lock().is_some()
        );

        // [guard] 6) 任务开始即登记 pending（输出目录/任务信息/时间位移），崩溃后启动可续跑
        if let Some(tp) = &tracked_path {
            let entry = guard::PendingEntry {
                video_path: original_path.to_string_lossy().to_string(),
                output_path: tp.to_string_lossy().to_string(),
                shots: Vec::new(),
                time_shift_ms: 0.0,
                out_w,
                out_h,
                fps,
                bitrate_kbps: cfg.bitrate_kbps,
                depth: DEPTH as f64,
                container: ext.to_string(),
                phase: "recording".into(),
                attempt: 0,
                created_at: guard::now_iso(),
                updated_at: guard::now_iso(),
            };
            let _ = guard::upsert_pending(&entry);
        }

        let mut encoders = vec![enc_a];
        if let Some(b) = enc_b {
            encoders.push(b);
        }

        Ok(Session {
            inner,
            original_path,
            tracked_path,
            meta: RenderMeta {
                ffmpeg: cfg.ffmpeg.clone(),
                out_w,
                out_h,
                fps: cfg.fps,
                bitrate_kbps: cfg.bitrate_kbps,
                container,
            },
            control: Some(control),
            pumps,
            tracker: Some(tracker),
            audio: audio_handle,
            encoders,
            fsync_stop,
            fsync_thread,
            heartbeat,
            claim: Some(claim),
        })
    }

    pub fn stop(mut self) -> SessionResult {
        self.inner.stop.store(true, Ordering::SeqCst);
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
        if let Some(t) = &self.inner.tx_crop {
            let _ = t.send_timeout(FrameJob::stop(), Duration::from_secs(3));
        }
        let _ = self
            .inner
            .tx_full
            .send_timeout(FrameJob::stop(), Duration::from_secs(3));
        for pump in self.pumps.drain(..) {
            let _ = pump.join();
        }
        if let Some(audio) = self.audio.take() {
            let _ = audio.join();
        }
        if let Some(tracker) = self.tracker.take() {
            let _ = tracker.join();
        }

        let mut log = String::new();
        for enc in &mut self.encoders {
            let code = enc.wait(Duration::from_secs(20));
            log.push_str(&format!(
                "{} → {:?}\n",
                enc.path.display(),
                code
            ));
            let tail = enc.log_tail(20);
            if !tail.is_empty() {
                log.push_str(&tail);
                log.push('\n');
            }
            if !enc.path.exists() {
                log.push_str(&format!("警告：{} 未生成\n", enc.path.display()));
            }
        }

        // [guard] 1) 停掉 fsync 看护线程；[guard] 2) 收尾 fsync + 重新封口/补索引
        self.fsync_stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.fsync_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.heartbeat.take() {
            let _ = h.join();
        }
        guard::finalize_recording(&self.meta.ffmpeg, &self.original_path);

        // 原片已封口：把追踪版渲染交给独立后台进程，本进程立即返回（窗口可马上关闭）
        let mut tracked = self.tracked_path.clone();
        let mut background_render = false;
        let mut render_child: Option<std::process::Child> = None;
        let mut render_log: Option<PathBuf> = None;
        if let Some(out_path) = &tracked {
            let shots = self.inner.trace.lock().clone();
            let shift = self.inner.video_origin_ms().unwrap_or(0.0);
            log.push_str(&format!(
                "光标镜头 {} 个，时间平移 {:.0}ms\n",
                shots.len(),
                shift
            ));
            for s in &shots {
                log.push_str(&format!(
                    "  t={:.0}ms pre={:.0} post={:.0} aim=({:.2},{:.2}) score={:.2}\n",
                    s.t, s.pre, s.post, s.aim.0, s.aim.1, s.score
                ));
            }

            let original_bytes = std::fs::metadata(&self.original_path)
                .map(|m| m.len())
                .unwrap_or(0);
            if original_bytes == 0 {
                log.push_str("警告：原片为空，跳过光标追踪版渲染\n");
                guard::remove_pending(&out_path.to_string_lossy());
                tracked = None;
            } else {
                // [guard] 6) 出片前落定 pending（含 time_shift/fps/容器/码率/镜头计划），中断后可续跑
                let entry = guard::PendingEntry {
                    video_path: self.original_path.to_string_lossy().to_string(),
                    output_path: out_path.to_string_lossy().to_string(),
                    shots: shots.clone(),
                    time_shift_ms: shift,
                    out_w: self.meta.out_w,
                    out_h: self.meta.out_h,
                    fps: self.meta.fps,
                    bitrate_kbps: self.meta.bitrate_kbps,
                    depth: DEPTH as f64,
                    container: self.meta.container.extension().to_string(),
                    phase: "rendering".into(),
                    attempt: 0,
                    created_at: String::new(),
                    updated_at: guard::now_iso(),
                };
                let _ = guard::upsert_pending(&entry);

                let job = crate::render::RenderJob {
                    input: self.original_path.to_string_lossy().to_string(),
                    output: out_path.to_string_lossy().to_string(),
                    shots_path: self.inner.trace_path.to_string_lossy().to_string(),
                    shots,
                    out_w: self.meta.out_w,
                    out_h: self.meta.out_h,
                    fps: self.meta.fps,
                    bitrate_kbps: self.meta.bitrate_kbps,
                    container: self.meta.container.extension().to_string(),
                    depth: DEPTH as f64,
                    time_shift_ms: shift,
                    pending_key: Some(out_path.to_string_lossy().to_string()),
                    attempt: 0,
                };
                match crate::render::spawn_render_job(&job) {
                    Ok(handle) => {
                        background_render = true;
                        render_log = Some(handle.log_path.clone());
                        render_child = Some(handle.child);
                        log.push_str(&format!(
                            "[render] 追踪版渲染已转后台进程 job={}\n",
                            handle.job_path.display()
                        ));
                    }
                    Err(e) => {
                        log.push_str(&format!("[render] 后台渲染进程启动失败：{e:#}\n"));
                        tracked = None;
                    }
                }
            }
        } else {
            guard::remove_pending(&self.original_path.to_string_lossy());
        }

        SessionResult {
            original: self.original_path.clone(),
            tracked,
            background_render,
            render_child,
            render_log,
            log,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // 无论走 stop 还是异常丢弃，都要停掉看护线程（pending 保留供启动恢复）
        self.fsync_stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.fsync_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.heartbeat.take() {
            let _ = h.join();
        }
        if self.control.is_some() {
            self.inner.stop.store(true, Ordering::SeqCst);
            if let Some(c) = self.control.take() {
                let _ = c.stop();
            }
            if let Some(t) = &self.inner.tx_crop {
                let _ = t.send_timeout(FrameJob::stop(), Duration::from_millis(500));
            }
            let _ = self
                .inner
                .tx_full
                .send_timeout(FrameJob::stop(), Duration::from_millis(500));
            for p in self.pumps.drain(..) {
                let _ = p.join();
            }
            if let Some(a) = self.audio.take() {
                let _ = a.join();
            }
            if let Some(t) = self.tracker.take() {
                let _ = t.join();
            }
            for enc in self.encoders.iter_mut() {
                let _ = enc.wait(Duration::from_secs(5));
            }
        }
    }
}

// 便于 UI 在非录制状态下生成默认文件名
pub fn default_base_name() -> String {
    chrono::Local::now().format("ProStream_%Y%m%d_%H%M%S").to_string()
}

pub fn ffmpeg_path() -> Result<PathBuf> {
    let path = ffmpeg::resolve_ffmpeg();
    if !path.is_file() {
        bail!(
            "未找到 ffmpeg.exe（可设置环境变量 PROSTREAM_FFMPEG 指向它）。当前查找路径：{}",
            path.display()
        );
    }
    Ok(path)
}
