// SPDX-License-Identifier: GPL-3.0-or-later
// ReBar 风格界面（对齐 ReBar 源码的配色、圆角、行高与动效）：
// 无边框 / 透明 / 置顶 / 可拖拽的悬浮工具条 + 设置面板 + 下拉浮层。
//
// 与原 ReBar 的差异仅在「功能接线」：这里的开始/停止是真实录制，
// 设置项映射到 SessionConfig，ffmpeg 来自内嵌资源。

use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{
    vec2, Align, Align2, Color32, Context, FontData, FontDefinitions, FontFamily, FontId, Frame,
    Label, Pos2, Rect, RichText, Sense, Stroke, Ui, ViewportBuilder, ViewportCommand,
};

use crate::ffmpeg;
use crate::guard;
use crate::recorder::{self, Session, SessionConfig};
use crate::{shot, webcam};

// ---------------- 与 ReBar 一致的样式常量 ----------------
const WIN_W: f32 = 600.0;
const WIN_H: f32 = 860.0;

const BAR_BG: Color32 = Color32::from_rgba_premultiplied(25, 25, 29, 230);
const PANEL_BG: Color32 = Color32::from_rgba_premultiplied(23, 23, 28, 246);
const BORDER: Color32 = Color32::from_rgba_premultiplied(30, 30, 30, 30);
const TEXT: Color32 = Color32::from_gray(255);
const MUTED: Color32 = Color32::from_rgb(150, 150, 155);
const RED: Color32 = Color32::from_rgb(255, 69, 58);
const BLUE: Color32 = Color32::from_rgb(10, 132, 255);
const ROW_LINE: Color32 = Color32::from_rgba_premultiplied(20, 20, 20, 20);
/// 告警红：上次被强制结束时整条工具栏用这个颜色
const ALERT_RED: Color32 = Color32::from_rgb(0xC0, 0x22, 0x1E);

pub fn run(alert: Option<String>) -> anyhow::Result<()> {
    // 测试/演示钩子：PROSTREAM_ALERT_FORCE=1 强制显示告警样式
    let alert = if std::env::var_os("PROSTREAM_ALERT_FORCE").is_some() {
        Some("上次进程被强制结束：1 个待封装任务 / 2 个临时文件，正在自动恢复封装".to_string())
    } else {
        alert
    };
    // 窗口/任务栏图标：直接读内嵌 PNG（否则 Windows 会显示占位图标）
    let icon = eframe::icon_data::from_png_bytes(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/resources/app_icon.png"
    )))
    .ok();
    let mut viewport = ViewportBuilder::default()
            .with_inner_size([WIN_W, WIN_H])
            .with_position([360.0, 120.0])
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_resizable(true) // 允许程序化放大成全屏遮罩
            .with_taskbar(true); // 保留任务栏项，便于最小化/还原
    if let Some(ic) = icon {
        viewport = viewport.with_icon(ic);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Flawless Screen Capture-AI_16606",
        options,
        Box::new(move |cc| {
            install_fonts(&cc.egui_ctx);
            let mut app = App::default();
            app.alert = alert;
            app.alert_next_check = Some(Instant::now() + Duration::from_secs(1));
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!(e.to_string()))
}

fn install_fonts(ctx: &Context) {
    let mut fonts = FontDefinitions::default();

    // Segoe UI Symbol 提供 ▶ ✂ ⌄ 等符号字形，作为 CJK 之后的回退
    if let Ok(bytes) = std::fs::read(r"C:/Windows/Fonts/seguisym.ttf") {
        fonts
            .font_data
            .insert("SYM".to_owned(), Arc::new(FontData::from_owned(bytes)));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .insert(0, "SYM".to_owned());
        }
    }

    for path in [
        r"C:/Windows/Fonts/msyh.ttc",
        r"C:/Windows/Fonts/msyhbd.ttc",
        r"C:/Windows/Fonts/simhei.ttf",
        r"C:/Windows/Fonts/simsun.ttc",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("CJK".to_owned(), Arc::new(FontData::from_owned(bytes)));
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                fonts
                    .families
                    .entry(family)
                    .or_default()
                    .insert(0, "CJK".to_owned());
            }
            break;
        }
    }
    ctx.set_fonts(fonts);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DropKey {
    None,
    Screen,
    Res,
    Bitrate,
    Codec,
    Container,
}

/// 框选截图的阶段
#[derive(Clone, Copy)]
enum SnipPhase {
    /// 已发出隐藏命令，等待其生效后再抓图
    Hiding(Instant),
    /// 正在框选
    Selecting,
}

/// 光标版后台渲染的进度跟踪（停止录制后，或启动恢复封装时一直显示，直到出片或失败）
struct RenderWatch {
    out: PathBuf,
    start: Instant,
    /// 预计成品字节数，用于估算百分比（恢复场景用原片大小近似）
    expect_bytes: u64,
    /// true = 启动时的自动恢复封装（进度以 pending 是否清空为准）
    from_recovery: bool,
}

/// 框选截图用的冻结整屏画面
struct Snip {
    buf: Vec<u8>,
    w: u32,
    h: u32,
    origin: (i32, i32),
    /// 冻结画面贴图（作为遮罩背景，避免透明窗口显示成黑块）
    tex: egui::TextureHandle,
    /// 拖拽起点 / 当前点（窗口本地坐标）
    start: Option<egui::Pos2>,
    cur: Option<egui::Pos2>,
    /// 截图前的窗口位置与尺寸，结束后恢复
    restore: (egui::Pos2, egui::Vec2),
}

struct App {
    // 设置
    monitors: Vec<(usize, String, u32, u32)>,
    monitor_index: usize,
    res_index: usize,
    codec: recorder::VideoCodec,
    container: recorder::Container,
    /// 0 = 自动（按分辨率），否则固定 kbps
    bitrate_kbps: u32,
    fps: u32,
    audio: bool,
    cursor_track: bool,
    /// ~ 键（Esc 下方）放大
    w_zoom: bool,
    /// BBEE 音效增强
    bbe: bool,
    audio_gain: u32, // 0..=200 (%)
    save_path: String,
    base_name: String,

    // 录制
    session: Option<Session>,
    start_time: Option<Instant>,
    seconds: u64,
    status: String,

    // ffmpeg
    ffmpeg: PathBuf,
    ffmpeg_info: String,

    // 摄像头（用内嵌 ffmpeg 的 dshow 采集，录制时同步录一路）
    cam: bool,
    cam_devices: Vec<String>,
    cam_device: Option<String>,
    cam_child: Option<Child>,
    cam_out: Option<PathBuf>,
    shots: u32,

    // 框选截图：冻结的整屏像素 + 虚拟桌面原点
    snip: Option<Snip>,
    /// 截图阶段：先隐藏窗口，等一帧后再抓图，避免把自己拍进去
    snip_phase: Option<SnipPhase>,
    /// 截图前的窗口位置/尺寸
    snip_restore: Option<(egui::Pos2, egui::Vec2)>,
    /// 光标版后台渲染进度
    render_watch: Option<RenderWatch>,
    /// 启动即进入截图态（测试用：设置环境变量 PROSTREAM_AUTOSNIP=1）
    autosnip: bool,
    /// 上次异常中断的告警（有待恢复任务时整条工具栏变红）
    alert: Option<String>,
    /// 下次重新检查恢复状态的时间
    alert_next_check: Option<Instant>,

    // 界面状态
    has_config: bool,
    panel_open: bool,
    collapsed: bool,
    drop: DropKey,
    toast: String,
    toast_until: Option<Instant>,
    drop_anchor: Option<Pos2>,
}

const RES_LIST: [(u32, u32, &str); 4] = [
    (3840, 2160, "4K"),
    (2560, 1440, "2K"),
    (1920, 1080, "1080P"),
    (1280, 720, "720P"),
];

/// 码率档位（0 = 自动，按分辨率套原版策略）
const BITRATE_LIST: [(&str, u32); 5] = [
    ("自动（按分辨率）", 0),
    ("30 Mbps", 30_000),
    ("50 Mbps", 50_000),
    ("80 Mbps", 80_000),
    ("120 Mbps", 120_000),
];

/// 原版 index.html 的码率阶梯：4K 120M / 2K 80M / 1080p 50M / 720p 30M
pub fn auto_bitrate(w: u32, h: u32) -> u32 {
    let px = w as u64 * h as u64;
    if px >= (3840 * 2160) * 9 / 10 {
        120_000
    } else if px >= (2560 * 1440) * 9 / 10 {
        80_000
    } else if px >= (1920 * 1080) * 9 / 10 {
        50_000
    } else {
        30_000
    }
}

impl Default for App {
    fn default() -> Self {
        let monitors = recorder::list_monitors();
        let (ffmpeg, ffmpeg_info) = match recorder::ffmpeg_path() {
            Ok(p) => {
                let info = ffmpeg::version(&p);
                (p, info)
            }
            Err(e) => (PathBuf::new(), format!("{e:#}")),
        };
        let save_path = std::env::var("USERPROFILE")
            .map(|p| format!("{p}\\Videos"))
            .unwrap_or_else(|_| "~/Videos".into());

        Self {
            monitors,
            monitor_index: 0,
            res_index: 2,
            codec: recorder::VideoCodec::H264,
            container: recorder::Container::Mp4,
            bitrate_kbps: 0,
            fps: crate::config::FPS,
            audio: true,
            cursor_track: true,
            w_zoom: true,
            bbe: true,
            audio_gain: 120,
            save_path,
            base_name: recorder::default_base_name(),
            session: None,
            start_time: None,
            seconds: 0,
            status: String::new(),
            ffmpeg,
            ffmpeg_info,
            cam: false,
            cam_devices: Vec::new(),
            cam_device: None,
            cam_child: None,
            cam_out: None,
            shots: 0,
            snip: None,
            snip_phase: None,
            snip_restore: None,
            render_watch: crate::guard::read_pending()
                .into_iter()
                .next()
                .map(|(key, entry)| RenderWatch {
                    expect_bytes: std::fs::metadata(&entry.video_path)
                        .map(|m| m.len())
                        .unwrap_or(0),
                    out: PathBuf::from(key),
                    start: Instant::now(),
                    from_recovery: true,
                }),
            autosnip: std::env::var_os("PROSTREAM_AUTOSNIP").is_some(),
            alert: None,
            alert_next_check: None,
            has_config: false,
            panel_open: true,
            collapsed: false,
            drop: DropKey::None,
            toast: String::new(),
            toast_until: None,
            drop_anchor: None,
        }
    }
}

impl App {
    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = msg.into();
        self.toast_until = Some(Instant::now() + Duration::from_secs(2));
    }

    fn recording(&self) -> bool {
        self.session.is_some()
    }

    fn screen_label(&self) -> String {
        // 与 ReBar 一致：显示「显示器 N」，而不是设备型号名
        format!("显示器 {}", self.monitor_index + 1)
    }

    fn res_label(&self) -> &'static str {
        RES_LIST.get(self.res_index).map(|r| r.2).unwrap_or("1080P")
    }

    fn start_recording(&mut self) {
        if self.ffmpeg.as_os_str().is_empty() {
            let msg = self.ffmpeg_info.clone();
            self.show_toast(msg);
            return;
        }
        let (w, h, _) = RES_LIST[self.res_index];
        let monitor_index = self.monitors.get(self.monitor_index).map(|m| m.0).unwrap_or(1);
        // 0 = 自动：按分辨率套原版码率阶梯（1080p → 50 Mbps）
        let bitrate = if self.bitrate_kbps == 0 {
            auto_bitrate(w, h)
        } else {
            self.bitrate_kbps
        };
        let cfg = SessionConfig {
            ffmpeg: self.ffmpeg.clone(),
            monitor_index,
            output_dir: PathBuf::from(&self.save_path),
            base_name: self.base_name.clone(),
            fps: self.fps,
            bitrate_kbps: bitrate,
            out_width: w,
            out_height: h,
            codec: self.codec,
            container: self.container,
            cursor_track: self.cursor_track,
            w_zoom: self.w_zoom,
            audio: self.audio,
            bbe: self.bbe,
            audio_gain: self.audio_gain as f32 / 100.0,
            duration_limit: None,
        };
        match Session::start(cfg) {
            Ok(session) => {
                self.session = Some(session);
                self.start_time = Some(Instant::now());
                self.seconds = 0;
                self.start_cam_if_needed();
                self.show_toast("开始录制");
            }
            Err(e) => {
                let msg = format!("启动失败：{e:#}");
                self.show_toast(msg);
            }
        }
    }

    /// 摄像头开关：用内嵌 ffmpeg 的 dshow 采集，无设备时优雅提示
    fn toggle_cam(&mut self) {
        if self.recording() {
            self.show_toast("录制中不能切换摄像头");
            return;
        }
        if self.cam {
            self.cam = false;
            self.show_toast("摄像头已关闭");
            return;
        }
        if self.ffmpeg.as_os_str().is_empty() {
            let msg = self.ffmpeg_info.clone();
            self.show_toast(msg);
            return;
        }
        if self.cam_devices.is_empty() {
            self.cam_devices = webcam::list_video_devices(&self.ffmpeg);
        }
        if self.cam_devices.is_empty() {
            self.show_toast("未检测到摄像头设备");
            return;
        }
        let dev = self.cam_devices[0].clone();
        self.cam_device = Some(dev.clone());
        self.cam = true;
        self.show_toast(format!("摄像头已开启：{dev}"));
    }

    fn start_cam_if_needed(&mut self) {
        if !self.cam {
            return;
        }
        let Some(dev) = self.cam_device.clone() else {
            return;
        };
        let out = PathBuf::from(&self.save_path).join(format!("{}_摄像头.mp4", self.base_name));
        if let Some(dir) = out.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match webcam::start(&self.ffmpeg, &dev, &out) {
            Ok(child) => {
                self.cam_child = Some(child);
                self.cam_out = Some(out);
            }
            Err(e) => {
                let msg = format!("摄像头启动失败：{e}");
                self.show_toast(msg);
            }
        }
    }

    fn stop_cam(&mut self) {
        // 收尾可能等待数秒，放到后台线程，避免卡住界面
        if let Some(child) = self.cam_child.take() {
            std::thread::spawn(move || webcam::stop(child));
        }
        self.cam_out = None;
    }

    /// 第一步：记录窗口几何并隐藏自己（命令在本帧结束后生效）
    fn start_snip(&mut self, ctx: &Context) {
        let (pos, size) = ctx.input(|i| {
            let vp = i.viewport();
            (
                vp.outer_rect
                    .map(|r| r.min)
                    .unwrap_or(egui::pos2(360.0, 120.0)),
                vp.inner_rect
                    .map(|r| r.size())
                    .unwrap_or(egui::vec2(600.0, 700.0)),
            )
        });
        self.snip_restore = Some((pos, size));
        self.snip_phase = Some(SnipPhase::Hiding(Instant::now()));
        // 关键：不要隐藏窗口（隐藏后不再重绘，状态机会卡死、看起来像闪退）。
        // 把窗口挪到屏幕外，既不影响抓图，也保持渲染循环转动。
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(egui::pos2(-20000.0, -20000.0)));
        ctx.request_repaint_after(Duration::from_millis(30));
    }

    /// 第二步：窗口已隐藏，抓整屏 → 做成贴图 → 撑成全屏遮罩
    fn capture_and_begin(&mut self, ctx: &Context) {
        let rect = shot::virtual_screen_rect();
        let captured = shot::capture_rgba(rect);
        let ppp = ctx.pixels_per_point().max(0.1);
        let restore = self
            .snip_restore
            .unwrap_or((egui::pos2(360.0, 120.0), egui::vec2(600.0, 700.0)));

        // 铺成全屏遮罩
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(egui::pos2(
            rect.0 as f32 / ppp,
            rect.1 as f32 / ppp,
        )));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(
            rect.2 as f32 / ppp,
            rect.3 as f32 / ppp,
        )));
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        self.snip_phase = Some(SnipPhase::Selecting);

        match captured {
            Ok((buf, w, h)) => {
                let color_image =
                    egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &buf);
                let tex = ctx.load_texture("snip-bg", color_image, egui::TextureOptions::LINEAR);
                self.snip = Some(Snip {
                    buf,
                    w,
                    h,
                    origin: (rect.0, rect.1),
                    tex,
                    start: None,
                    cur: None,
                    restore,
                });
            }
            Err(e) => {
                self.snip_phase = None;
                self.snip_restore = None;
                self.show_toast(format!("截图失败：{e:#}"));
            }
        }
    }

    /// 遮罩态：自由框选，松开鼠标只保存框内区域；Esc 取消
    fn draw_snip(&mut self, ctx: &Context) {
        let ppp = ctx.pixels_per_point().max(0.1);
        let full = ctx.screen_rect();

        let (pressed, down, released, pos, esc) = ctx.input(|i| {
            (
                i.pointer.button_pressed(egui::PointerButton::Primary),
                i.pointer.button_down(egui::PointerButton::Primary),
                i.pointer.button_released(egui::PointerButton::Primary),
                i.pointer.hover_pos(),
                i.key_pressed(egui::Key::Escape),
            )
        });

        let mut done: Option<(f32, f32, f32, f32)> = None;
        let mut cancel = esc;

        if std::env::var_os("PROSTREAM_DEBUG").is_some() {
            let st = self
                .snip
                .as_ref()
                .map(|s| format!("start={:?} cur={:?}", s.start, s.cur))
                .unwrap_or_default();
            eprintln!(
                "[snip] pressed={pressed} down={down} released={released} pos={pos:?} {st}"
            );
        }

        {
            let snip = self.snip.as_mut().unwrap();
            if pressed {
                snip.start = pos;
                snip.cur = pos;
            } else if down {
                if let (Some(p), Some(_)) = (pos, snip.start) {
                    snip.cur = Some(p);
                }
            } else if released {
                if let (Some(a), Some(b)) = (snip.start, snip.cur) {
                    let r = egui::Rect::from_two_pos(a, b);
                    if r.width() >= 4.0 && r.height() >= 4.0 {
                        // 逻辑点 -> 物理像素
                        done = Some((
                            (r.left() * ppp).round(),
                            (r.top() * ppp).round(),
                            (r.width() * ppp).round(),
                            (r.height() * ppp).round(),
                        ));
                    } else {
                        cancel = true;
                    }
                }
            }
        }

        // 绘制遮罩：只压暗选区外部，框内保持原亮度
        {
            let (start, cur) = {
                let s = self.snip.as_ref().unwrap();
                (s.start, s.cur)
            };
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("prostream-snip"),
            ));
            // 先铺冻结画面，再压暗选区外部：这样不依赖窗口透明合成
            let tex_id = self.snip.as_ref().unwrap().tex.id();
            painter.image(
                tex_id,
                full,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            let dim = Color32::from_black_alpha(120);
            match (start, cur) {
                (Some(a), Some(b)) => {
                    let r = egui::Rect::from_two_pos(a, b);
                    painter.rect_filled(
                        egui::Rect::from_min_max(full.min, egui::pos2(full.right(), r.top())),
                        0,
                        dim,
                    );
                    painter.rect_filled(
                        egui::Rect::from_min_max(egui::pos2(full.left(), r.bottom()), full.max),
                        0,
                        dim,
                    );
                    painter.rect_filled(
                        egui::Rect::from_min_max(
                            egui::pos2(full.left(), r.top()),
                            egui::pos2(r.left(), r.bottom()),
                        ),
                        0,
                        dim,
                    );
                    painter.rect_filled(
                        egui::Rect::from_min_max(
                            egui::pos2(r.right(), r.top()),
                            egui::pos2(full.right(), r.bottom()),
                        ),
                        0,
                        dim,
                    );
                    painter.rect_stroke(r, 0, Stroke::new(1.5, BLUE), egui::StrokeKind::Inside);
                    painter.text(
                        egui::pos2(r.left() + 6.0, (r.top() - 16.0).max(full.top() + 4.0)),
                        Align2::LEFT_CENTER,
                        format!("{} × {}", r.width() as i32, r.height() as i32),
                        FontId::new(13.0, FontFamily::Proportional),
                        Color32::WHITE,
                    );
                }
                _ => {
                    painter.rect_filled(full, 0, dim);
                    painter.text(
                        full.center() - egui::vec2(0.0, 20.0),
                        Align2::CENTER_CENTER,
                        "拖动鼠标框选截图区域，Esc 取消",
                        FontId::new(15.0, FontFamily::Proportional),
                        Color32::from_gray(230),
                    );
                }
            }
        }

        if let Some((x, y, w, h)) = done {
            let snip = self.snip.take().unwrap();
            self.snip_phase = None;
            self.snip_restore = None;
            // 恢复窗口位置与尺寸
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(snip.restore.0));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(snip.restore.1));

            let name = format!(
                "{}_截图_{}.png",
                self.base_name,
                chrono::Local::now().format("%H%M%S")
            );
            let path = PathBuf::from(&self.save_path).join(name);
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let sel = (x as i32, y as i32, w as i32, h as i32);
            match shot::save_crop(&snip.buf, snip.w, snip.h, sel, &path) {
                Ok(_) => {
                    self.shots += 1;
                    self.show_toast(format!(
                        "已截图 {}×{}：{}",
                        w as i32,
                        h as i32,
                        path.display()
                    ));
                }
                Err(e) => self.show_toast(format!("截图失败：{e:#}")),
            }
        } else if cancel {
            self.snip_phase = None;
            self.snip_restore = None;
            if let Some(snip) = self.snip.take() {
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(snip.restore.0));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(snip.restore.1));
            }
            self.show_toast("已取消截图");
        }
        ctx.request_repaint();
    }
    fn stop_recording(&mut self) {
        self.stop_cam();
        if let Some(session) = self.session.take() {
            let result = session.stop();
            self.start_time = None;
            let mut text = format!("已保存：{}", result.original.display());
            if let Some(t) = &result.tracked {
                if result.background_render {
                    text = format!("已保存原片；光标版后台渲染中");
                    // 预计成品大小 = 码率(kbps) × 时长(s) / 8，用于进度百分比
                    let (rw, rh, _) = RES_LIST[self.res_index];
                    let kbps = if self.bitrate_kbps == 0 {
                        auto_bitrate(rw, rh)
                    } else {
                        self.bitrate_kbps
                    };
                    let secs = self.seconds.max(1) as u64;
                    self.render_watch = Some(RenderWatch {
                        out: t.clone(),
                        start: Instant::now(),
                        expect_bytes: kbps as u64 * 1000 / 8 * secs,
                        from_recovery: false,
                    });
                } else {
                    text = format!("已保存：{}", t.display());
                }
            }
            self.status = text.clone();
            self.show_toast(text);
        }
    }

    fn set_res(&mut self, name: &str) {
        if let Some(i) = RES_LIST.iter().position(|r| r.2 == name) {
            self.res_index = i;
        }
    }
}

impl eframe::App for App {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        // 关闭请求：录制中先收尾
        if ctx.input(|i| i.viewport().close_requested()) && self.recording() {
            self.stop_recording();
        }

        // 测试入口：PROSTREAM_AUTOSNIP=1 时启动即进入截图态
        if self.autosnip {
            self.autosnip = false;
            self.start_snip(ctx);
        }

        // 恢复告警：pending/staging 清空后自动解除（测试钩子强制显示时不自动解除）
        if self.alert.is_some() && std::env::var_os("PROSTREAM_ALERT_FORCE").is_none() {
            let due = self.alert_next_check.map(|t| Instant::now() >= t).unwrap_or(true);
            if due {
                let left = guard::read_pending().len() + guard::read_staging().len();
                if left == 0 {
                    self.alert = None;
                    self.alert_next_check = None;
                    self.show_toast("上次中断的录制已自动封装完成");
                } else {
                    self.alert_next_check = Some(Instant::now() + Duration::from_secs(1));
                }
            }
            ctx.request_repaint_after(Duration::from_millis(500));
        }

        // 截图状态机：先隐藏等命令生效，再抓图并铺满遮罩
        if let Some(phase) = self.snip_phase {
            match phase {
                SnipPhase::Hiding(t) => {
                    if t.elapsed() >= Duration::from_millis(120) {
                        self.capture_and_begin(ctx);
                    } else if t.elapsed() >= Duration::from_millis(2000) {
                        // 兜底：命令没生效时不要把窗口留在屏幕外
                        self.snip_phase = None;
                        if let Some((pos, size)) = self.snip_restore.take() {
                            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
                            ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
                        }
                        self.show_toast("截图启动超时");
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(20));
                    }
                    return;
                }
                SnipPhase::Selecting => {}
            }
        }

        // 框选遮罩态：窗口铺满屏幕，只画遮罩与选区，不画常规界面
        if self.snip.is_some() {
            egui::CentralPanel::default()
                .frame(Frame::default().fill(Color32::TRANSPARENT))
                .show(ctx, |_ui| {});
            self.draw_snip(ctx);
            return;
        }

        if self.recording() {
            if let Some(t) = self.start_time {
                self.seconds = t.elapsed().as_secs();
            }
            ctx.request_repaint_after(Duration::from_millis(200));
        }

        let mut to_drag = false;

        egui::CentralPanel::default()
            .frame(Frame::default().inner_margin(egui::Margin::same(10)))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);

                // 顶部拖拽条
                ui.horizontal(|ui| {
                    let (id, rect) = ui.allocate_space(vec2(WIN_W - 20.0, 14.0));
                    if ui.interact(rect, id, Sense::drag()).drag_started() {
                        to_drag = true;
                    }
                });

                if self.collapsed {
                    collapse_view(ui, self, &mut to_drag);
                } else {
                    bar_view(ui, self, &mut to_drag);

                    // 光标版后台渲染进度：常驻显示，直到出片或失败
                    if self.render_watch.is_some() {
                        let demo = std::env::var_os("PROSTREAM_PROGRESS_DEMO").is_some();
                        let (done, cur, expect, elapsed) = {
                            let w = self.render_watch.as_ref().unwrap();
                            let stage = crate::guard::staging_path(&w.out);
                            let cur = std::fs::metadata(&stage).map(|m| m.len()).unwrap_or(0);
                            (w.out.exists(), cur, w.expect_bytes.max(1), w.start.elapsed())
                        };
                        if done {
                            let path = self.render_watch.take().unwrap().out;
                            self.status = format!("光标版已完成：{}", path.display());
                            self.show_toast(format!("光标版已完成：{}", path.display()));
                        } else if cur == 0 && elapsed.as_secs() > 60 {
                            self.render_watch = None;
                            self.show_toast("光标版渲染失败（未产生文件）");
                        } else {
                            let pct = if demo {
                                ((elapsed.as_millis() / 40) % 100) as f32
                            } else {
                                (cur as f64 / expect as f64 * 100.0).clamp(0.0, 99.0) as f32
                            };
                            ui.add_space(8.0);
                            let strip = Frame::default()
                                .fill(PANEL_BG)
                                .stroke(Stroke::new(1.0_f32, BORDER))
                                .corner_radius(egui::CornerRadius::same(10))
                                .inner_margin(egui::Margin::symmetric(14, 10));
                            strip.show(ui, |ui| {
                                ui.set_width(500.0);
                                ui.horizontal(|ui| {
                                    ui.add(egui::Spinner::new().size(14.0).color(BLUE));
                                    ui.label(
                                        RichText::new("光标版渲染中")
                                            .color(TEXT)
                                            .size(13.0)
                                            .strong(),
                                    );
                                    ui.label(
                                        RichText::new(format!("{pct:.0}%"))
                                            .color(BLUE)
                                            .size(13.0),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{:.0} MB",
                                            cur as f64 / 1048576.0
                                        ))
                                        .color(MUTED)
                                        .size(12.0),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{:02}:{:02}",
                                            elapsed.as_secs() / 60,
                                            elapsed.as_secs() % 60
                                        ))
                                        .color(MUTED)
                                        .size(12.0),
                                    );
                                });
                            });
                            ctx.request_repaint_after(Duration::from_millis(300));
                        }
                    }
                    // 上次异常中断的红色提示条
                    if let Some(msg) = self.alert.clone() {
                        ui.add_space(8.0);
                        let f = Frame::default()
                            .fill(ALERT_RED)
                            .corner_radius(egui::CornerRadius::same(10))
                            .inner_margin(egui::Margin::symmetric(14, 10));
                        f.show(ui, |ui| {
                            ui.set_width(500.0);
                            ui.label(
                                RichText::new(msg)
                                    .color(Color32::WHITE)
                                    .size(13.0)
                                    .strong(),
                            );
                        });
                    }
                    if self.panel_open {
                        ui.add_space(14.0);
                        panel_view(ui, self);
                    }
                }

                if let Some(until) = self.toast_until {
                    if Instant::now() < until {
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.add_space(20.0);
                            let f = Frame::default()
                                .fill(Color32::from_black_alpha(220))
                                .corner_radius(egui::CornerRadius::same(12))
                                .inner_margin(egui::Margin::symmetric(14, 7));
                            f.show(ui, |ui| {
                                ui.label(RichText::new(&self.toast).color(TEXT).size(12.0));
                            });
                        });
                    }
                }
            });

        if self.drop != DropKey::None {
            dropdown_view(ctx, self);
        }

        if to_drag {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
    }
}

fn bar_view(ui: &mut Ui, app: &mut App, to_drag: &mut bool) {
    let alarming = app.alert.is_some();
    let frame = Frame::default()
        .fill(if alarming { ALERT_RED } else { BAR_BG })
        .stroke(Stroke::new(
            1.0_f32,
            if alarming {
                Color32::from_rgb(0xFF, 0x8A, 0x80)
            } else {
                BORDER
            },
        ))
        .corner_radius(egui::CornerRadius::same(28))
        .shadow(egui::epaint::Shadow {
            offset: [0, 12],
            blur: 32,
            spread: 0,
            color: Color32::from_black_alpha(150),
        })
        .inner_margin(egui::Margin::symmetric(14, 10));

    // 收集所有按钮区域：拖动只在空白处生效，避免抢按钮点击
    let mut btn_rects: Vec<egui::Rect> = Vec::new();

    let inner = frame.show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 0.0);

            let txt = if app.has_config {
                format!("{} · {}", app.screen_label(), app.res_label())
            } else {
                "选择屏幕".to_string()
            };
            let attention = !app.has_config;
            let btn_fill = if attention {
                Color32::from_rgba_premultiplied(2, 28, 55, 55)
            } else {
                Color32::from_rgba_premultiplied(22, 22, 22, 22)
            };
            let b = ui.add(
                egui::Button::new(
                    RichText::new(&txt)
                        .color(if attention {
                            Color32::from_rgb(116, 185, 255)
                        } else {
                            TEXT
                        })
                        .size(15.0),
                )
                .fill(btn_fill)
                .corner_radius(egui::CornerRadius::same(20))
                .min_size(vec2(108.0, 42.0)),
            );
            btn_rects.push(b.rect);
            if b.clicked() {
                app.panel_open = !app.panel_open;
                app.drop = DropKey::None;
            }

            sep(ui);
            btn_rects.push(
                icon_toggle(ui, "🎤", app.audio, || {
                    if !app.recording() {
                        app.audio = !app.audio;
                    }
                })
                .rect,
            );
            btn_rects.push(icon_toggle(ui, "📷", app.cam, || app.toggle_cam()).rect);
            let shot_ctx = ui.ctx().clone();
            btn_rects.push(icon_toggle(ui, "✂", false, || app.start_snip(&shot_ctx)).rect);

            if app.recording() {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("● {:02}:{:02}", app.seconds / 60, app.seconds % 60))
                        .color(RED)
                        .size(16.0)
                        .strong(),
                );
                ui.add_space(8.0);
            }

            let is_rec = app.recording();
            let rec = ui.add(
                egui::Button::new(
                    RichText::new(if is_rec { "■" } else { "▶" })
                        .size(17.0)
                        .color(if is_rec { TEXT } else { Color32::BLACK }),
                )
                .fill(if is_rec { RED } else { Color32::WHITE })
                .corner_radius(egui::CornerRadius::same(24))
                .min_size(vec2(48.0, 48.0)),
            );
            btn_rects.push(rec.rect);
            if rec.clicked() {
                if is_rec {
                    app.stop_recording();
                } else {
                    app.start_recording();
                }
            }

            sep(ui);

            // 收起成小条
            let more = ui.add(
                egui::Button::new(RichText::new("⌄").size(18.0).color(MUTED))
                    .fill(Color32::TRANSPARENT)
                    .corner_radius(egui::CornerRadius::same(17))
                    .min_size(vec2(34.0, 34.0)),
            );
            btn_rects.push(more.rect);
            if more.clicked() {
                app.collapsed = true;
                app.panel_open = false;
                app.drop = DropKey::None;
            }

            // 最小化
            let min = ui.add(
                egui::Button::new(RichText::new("—").size(15.0).color(MUTED))
                    .fill(Color32::TRANSPARENT)
                    .frame(false)
                    .min_size(vec2(28.0, 34.0)),
            );
            btn_rects.push(min.rect);
            if min.clicked() {
                ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
            }

            // 关闭
            let close = ui.add(
                egui::Button::new(RichText::new("✕").size(15.0).color(MUTED))
                    .fill(Color32::TRANSPARENT)
                    .frame(false)
                    .min_size(vec2(28.0, 34.0)),
            );
            btn_rects.push(close.rect);
            if close.clicked() {
                ui.ctx().send_viewport_cmd(ViewportCommand::Close);
            }
        });
    });

    // 拖动：在工具栏空白处按住即可移动窗口（避开按钮区域）
    let bar_rect = inner.response.rect;
    let (pressed, ptr) = ui.input(|i| {
        (
            i.pointer.button_pressed(egui::PointerButton::Primary),
            i.pointer.hover_pos(),
        )
    });
    if pressed {
        if let Some(p) = ptr {
            if bar_rect.contains(p) && !btn_rects.iter().any(|r| r.contains(p)) {
                *to_drag = true;
            }
        }
    }
}

fn sep(ui: &mut Ui) {
    ui.add_space(4.0);
    ui.add(egui::Separator::default().shrink(10.0).spacing(1.0));
    ui.add_space(4.0);
}

fn icon_toggle<F: FnOnce()>(ui: &mut Ui, icon: &str, active: bool, on_click: F) -> egui::Response {
    let b = ui.add(
        egui::Button::new(RichText::new(icon).size(20.0).color(if active { TEXT } else { MUTED }))
            .fill(if active {
                Color32::from_rgba_premultiplied(26, 26, 26, 26)
            } else {
                Color32::TRANSPARENT
            })
            .corner_radius(egui::CornerRadius::same(19))
            .min_size(vec2(40.0, 40.0)),
    );
    if b.clicked() {
        on_click();
    }
    b
}

fn panel_view(ui: &mut Ui, app: &mut App) {
    let frame = Frame::default()
        .fill(PANEL_BG)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(egui::CornerRadius::same(16))
        .shadow(egui::epaint::Shadow {
            offset: [0, 20],
            blur: 48,
            spread: 0,
            color: Color32::from_black_alpha(180),
        })
        .inner_margin(egui::Margin::symmetric(14, 12));

    ui.vertical(|ui| {
        ui.set_width(560.0);
        frame.show(ui, |ui| {
            ui.set_width(528.0);
            ui.add_space(2.0);

            let v_screen = app.screen_label();
            let v_fps = format!("{} FPS", app.fps);
            let v_codec = app.codec.label().to_string();
            let v_container = app.container.label().to_string();

            setting_row(ui, "录制屏幕", &v_screen, DropKey::Screen, app);
            setting_row(ui, "分辨率", app.res_label(), DropKey::Res, app);
            setting_row(ui, "帧率", &v_fps, DropKey::None, app);
            setting_row(ui, "编码格式", &v_codec, DropKey::Codec, app);
            setting_row(ui, "容器格式", &v_container, DropKey::Container, app);

            // 码率：默认自动，按分辨率套原版阶梯
            let (rw, rh, _) = RES_LIST[app.res_index];
            let br_label = if app.bitrate_kbps == 0 {
                format!("自动 · {} Mbps", auto_bitrate(rw, rh) / 1000)
            } else {
                format!("{} Mbps", app.bitrate_kbps / 1000)
            };
            setting_row(ui, "码率", &br_label, DropKey::Bitrate, app);

            // 三个开关（原版有、ReBar 版曾漏掉）
            if toggle_row(ui, "光标追踪（录后自动放大）", app.cursor_track) {
                app.cursor_track = !app.cursor_track;
            }
            if toggle_row(ui, "~ 键放大（Esc 下方）", app.w_zoom) {
                app.w_zoom = !app.w_zoom;
            }
            if toggle_row(ui, "BBEE 音效增强", app.bbe) {
                app.bbe = !app.bbe;
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("音效增强").color(Color32::from_gray(221)).size(14.0));
                ui.add_space(12.0);
                ui.add(
                    egui::Slider::new(&mut app.audio_gain, 0..=200)
                        .show_value(false)
                        .handle_shape(egui::style::HandleShape::Circle),
                );
                ui.add_space(12.0);
                ui.label(
                    RichText::new(format!("{}%", app.audio_gain))
                        .color(BLUE)
                        .size(13.0),
                );
            });

            ui.add_space(10.0);
            // 保存位置行：左标签 + 右侧路径（截断）+ 蓝色「更改」
            let (row, _) = ui.allocate_exact_size(vec2(528.0, 38.0), Sense::hover());
            ui.painter().line_segment(
                [row.left_bottom(), row.right_bottom()],
                Stroke::new(1.0_f32, ROW_LINE),
            );
            ui.painter().text(
                row.left_center() + vec2(4.0, 0.0),
                Align2::LEFT_CENTER,
                "保存位置",
                FontId::new(14.0, FontFamily::Proportional),
                Color32::from_gray(221),
            );

            let change_w = 44.0;
            let change_rect = Rect::from_min_size(
                Pos2::new(row.right() - change_w - 4.0, row.center().y - 13.0),
                vec2(change_w, 26.0),
            );
            let change = ui.put(
                change_rect,
                egui::Button::new(RichText::new("更改").color(BLUE).size(13.0))
                    .fill(Color32::TRANSPARENT)
                    .frame(false),
            );
            if change.clicked() {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    app.save_path = dir.to_string_lossy().to_string();
                    app.show_toast("已修改保存路径");
                }
            }

            let path_rect = Rect::from_min_size(
                Pos2::new(change_rect.left() - 8.0 - 190.0, row.center().y - 11.0),
                vec2(190.0, 22.0),
            );
            ui.put(
                path_rect,
                Label::new(RichText::new(&app.save_path).color(MUTED).size(13.0))
                    .truncate()
                    .halign(Align::RIGHT),
            );

            ui.add_space(12.0);
            ui.add(egui::Separator::default().horizontal().spacing(1.0));
            ui.add_space(12.0);

            ui.horizontal(|ui| {
                let cancel = ui.add(
                    egui::Button::new(
                        RichText::new(if app.recording() { "停止" } else { "取消" })
                            .color(Color32::from_gray(204))
                            .size(14.0),
                    )
                    .fill(Color32::from_rgba_premultiplied(16, 16, 16, 16))
                    .corner_radius(egui::CornerRadius::same(8))
                    .min_size(vec2(120.0, 38.0)),
                );
                if cancel.clicked() {
                    if app.recording() {
                        app.stop_recording();
                    } else {
                        app.panel_open = false;
                    }
                    app.drop = DropKey::None;
                }
                ui.add_space(12.0);
                let apply = ui.add(
                    egui::Button::new(RichText::new("完成").color(TEXT).size(14.0).strong())
                        .fill(BLUE)
                        .corner_radius(egui::CornerRadius::same(8))
                        .min_size(vec2(120.0, 38.0)),
                );
                if apply.clicked() {
                    // 只应用设置并收起面板，不自动开始录制（由用户点 ▶ 自己开始）
                    app.has_config = true;
                    app.panel_open = false;
                    app.drop = DropKey::None;
                    app.show_toast("设置已保存");
                }
            });

            // ffmpeg 状态（ReBar 无此项，这里用极轻的灰字提示，不破坏版式）
            ui.add_space(8.0);
            let (status_row, _) = ui.allocate_exact_size(vec2(528.0, 20.0), Sense::hover());
            let ff = if app.ffmpeg.as_os_str().is_empty() {
                format!("ffmpeg 未就绪 · {}", app.ffmpeg_info)
            } else {
                format!("ffmpeg 就绪 · {}", app.ffmpeg_info)
            };
            ui.painter().text(
                status_row.left_center() + vec2(4.0, 0.0),
                Align2::LEFT_CENTER,
                truncate(&ff, 88),
                FontId::new(11.5, FontFamily::Proportional),
                Color32::from_gray(110),
            );

            // GPL 要求的 Appropriate Legal Notices：版权 + 许可证 + 源码出处
            let legal_row = ui
                .allocate_exact_size(vec2(528.0, 16.0), Sense::hover())
                .0;
            ui.painter().text(
                legal_row.left_center() + vec2(4.0, 0.0),
                Align2::LEFT_CENTER,
                "© 2026 ZCQ_12088016606 · GPL-3.0-or-later · 源码见仓库（GitHub / Gitee）",
                FontId::new(10.5, FontFamily::Proportional),
                Color32::from_gray(96),
            );
        });
    });
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{head}…")
}

/// 开关行：左标签、右状态 + 圆形指示；返回是否被点击
fn toggle_row(ui: &mut Ui, label: &str, on: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(528.0, 46.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            egui::CornerRadius::same(6),
            Color32::from_rgba_premultiplied(10, 10, 10, 10),
        );
    }
    ui.painter().line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0_f32, ROW_LINE),
    );
    let p = ui.painter();
    p.text(
        rect.left_center() + vec2(14.0, 0.0),
        Align2::LEFT_CENTER,
        label,
        FontId::new(14.0, FontFamily::Proportional),
        Color32::from_gray(228),
    );
    p.text(
        rect.right_center() - vec2(34.0, 0.0),
        Align2::RIGHT_CENTER,
        if on { "开" } else { "关" },
        FontId::new(13.0, FontFamily::Proportional),
        MUTED,
    );
    p.circle_filled(
        rect.right_center() - vec2(12.0, 0.0),
        6.0,
        if on { BLUE } else { Color32::from_gray(80) },
    );
    resp.clicked()
}

fn setting_row(ui: &mut Ui, label: &str, value: &str, key: DropKey, app: &mut App) {    let (rect, resp) = ui.allocate_exact_size(vec2(528.0, 46.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            egui::CornerRadius::same(6),
            Color32::from_rgba_premultiplied(10, 10, 10, 10),
        );
    }
    ui.painter().line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0_f32, ROW_LINE),
    );
    let p = ui.painter();
    p.text(
        rect.left_center() + vec2(14.0, 0.0),
        Align2::LEFT_CENTER,
        label,
        FontId::new(14.0, FontFamily::Proportional),
        Color32::from_gray(228),
    );
    let right = rect.right_center() - vec2(20.0, 0.0);
    p.text(
        right,
        Align2::RIGHT_CENTER,
        truncate(value, 28),
        FontId::new(14.0, FontFamily::Proportional),
        MUTED,
    );
    if key != DropKey::None {
        p.text(
            right - vec2(220.0, 0.0),
            Align2::RIGHT_CENTER,
            "›",
            FontId::new(18.0, FontFamily::Proportional),
            MUTED,
        );
    }
    if resp.clicked() && key != DropKey::None {
        app.drop = if app.drop == key { DropKey::None } else { key };
        app.drop_anchor = Some(resp.rect.right_bottom());
    }
}

fn dropdown_view(ctx: &Context, app: &mut App) {
    let Some(anchor) = app.drop_anchor else {
        app.drop = DropKey::None;
        return;
    };

    let options: Vec<(String, String)> = match app.drop {
        DropKey::Screen => app
            .monitors
            .iter()
            .map(|m| (format!("{} · {}x{}", m.1, m.2, m.3), String::new()))
            .collect(),
        DropKey::Res => RES_LIST
            .iter()
            .map(|(w, h, name)| (name.to_string(), format!("{w} × {h}")))
            .collect(),
        DropKey::Codec => vec![
            ("H.264".into(), "High Profile".into()),
            ("VP9".into(), "Google".into()),
            ("AV1".into(), "高压缩".into()),
            ("VP8".into(), "兼容".into()),
        ],
        DropKey::Bitrate => BITRATE_LIST
            .iter()
            .map(|(name, kbps)| {
                (
                    name.to_string(),
                    if *kbps == 0 {
                        String::new()
                    } else {
                        format!("{} kbps", kbps)
                    },
                )
            })
            .collect(),
        DropKey::Container => vec![
            ("MP4".into(), "通用".into()),
            ("WebM".into(), "开放格式".into()),
        ],
        DropKey::None => vec![],
    };
    if options.is_empty() {
        app.drop = DropKey::None;
        return;
    }

    let popup_w = 230.0;
    let item_h = 40.0;
    let pos = Pos2::new(anchor.x - popup_w - 6.0, anchor.y - 20.0);

    let mut chosen: Option<String> = None;
    egui::Area::new(egui::Id::new("ps_dropdown"))
        .fixed_pos(pos)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            let frame = Frame::default()
                .fill(Color32::from_rgb(52, 52, 58))
                .stroke(Stroke::new(1.0_f32, BORDER))
                .corner_radius(egui::CornerRadius::same(10))
                .shadow(egui::epaint::Shadow {
                    offset: [0, 10],
                    blur: 26,
                    spread: 0,
                    color: Color32::from_black_alpha(160),
                })
                .inner_margin(egui::Margin::same(6));
            frame.show(ui, |ui| {
                ui.set_width(popup_w - 12.0);
                for (label, sub) in &options {
                    let (r, resp) =
                        ui.allocate_exact_size(vec2(popup_w - 12.0, item_h), Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(
                            r,
                            egui::CornerRadius::same(6),
                            Color32::from_rgba_premultiplied(26, 26, 26, 26),
                        );
                    }
                    ui.painter().text(
                        r.left_center() + vec2(12.0, 0.0),
                        Align2::LEFT_CENTER,
                        truncate(label, 24),
                        FontId::new(14.0, FontFamily::Proportional),
                        Color32::from_gray(228),
                    );
                    if !sub.is_empty() {
                        ui.painter().text(
                            r.right_center() - vec2(12.0, 0.0),
                            Align2::RIGHT_CENTER,
                            sub,
                            FontId::new(12.0, FontFamily::Proportional),
                            MUTED,
                        );
                    }
                    if resp.clicked() {
                        chosen = Some(label.clone());
                    }
                }
            });
        });

    if let Some(v) = chosen {
        match app.drop {
            DropKey::Screen => {
                if let Some(i) = app
                    .monitors
                    .iter()
                    .position(|m| format!("{} · {}x{}", m.1, m.2, m.3) == v)
                {
                    app.monitor_index = i;
                }
            }
            DropKey::Res => app.set_res(&v),
            DropKey::Bitrate => {
                if let Some((_, kbps)) = BITRATE_LIST.iter().find(|(n, _)| *n == v) {
                    app.bitrate_kbps = *kbps;
                }
            }
            DropKey::Codec => {
                app.codec = match v.as_str() {
                    "VP9" => recorder::VideoCodec::Vp9,
                    "AV1" => recorder::VideoCodec::Av1,
                    "VP8" => recorder::VideoCodec::Vp8,
                    _ => recorder::VideoCodec::H264,
                }
            }
            DropKey::Container => {
                app.container = if v == "WebM" {
                    recorder::Container::WebM
                } else {
                    recorder::Container::Mp4
                }
            }
            DropKey::None => {}
        }
        app.drop = DropKey::None;
        app.drop_anchor = None;
    }

    if ctx.input(|i| i.pointer.primary_clicked()) {
        if let Some(p) = ctx.input(|i| i.pointer.hover_pos()) {
            let popup_rect = Rect::from_min_size(pos, vec2(popup_w, options.len() as f32 * item_h + 14.0));
            if !popup_rect.contains(p) {
                app.drop = DropKey::None;
                app.drop_anchor = None;
            }
        }
    }
}

fn collapse_view(ui: &mut Ui, app: &mut App, to_drag: &mut bool) {
    let frame = Frame::default()
        .fill(BAR_BG)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(egui::CornerRadius::same(22))
        .inner_margin(egui::Margin::symmetric(16, 10));
    frame.show(ui, |ui| {
        ui.horizontal(|ui| {
            let (id, rect) = ui.allocate_space(vec2(6.0, 24.0));
            if ui.interact(rect, id, Sense::drag()).drag_started() {
                *to_drag = true;
            }
            if app.recording() {
                ui.label(RichText::new("●").color(RED).size(11.0));
                ui.label(
                    RichText::new(format!(
                        "录制中 {:02}:{:02}",
                        app.seconds / 60,
                        app.seconds % 60
                    ))
                    .color(TEXT)
                    .size(14.0),
                );
            } else {
                ui.label(RichText::new("控制台已隐藏").color(TEXT).size(14.0));
            }
            let open = ui.add(
                egui::Button::new(RichText::new("⌃").size(15.0).color(MUTED))
                    .fill(Color32::TRANSPARENT)
                    .frame(false),
            );
            if open.clicked() {
                app.collapsed = false;
            }
        });
    });
}

// 录制字节统计（保留给状态栏/调试用，避免未使用告警）
#[allow(dead_code)]
fn stats_text(session: &Session) -> String {
    let s = &session.inner.stats;
    format!(
        "帧 {} · 丢 {} · {:.1} MB / {:.1} MB",
        s.frames.load(Ordering::Relaxed),
        s.dropped.load(Ordering::Relaxed),
        s.bytes_a.load(Ordering::Relaxed) as f64 / 1048576.0,
        s.bytes_b.load(Ordering::Relaxed) as f64 / 1048576.0,
    )
}
