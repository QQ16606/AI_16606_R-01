// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 原版光标追踪逻辑：停止录制后，按原版 focus-rig 的镜头计划离屏渲染。
// 镜头窗口：start = 锚点 - preHold，end = start + hold；推入发生在 start 之前
// （因此点击瞬间正好处于最大倍率），随后保持、再拉出。全部用 ffmpeg 表达式逐帧裁剪+缩放。

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::os::windows::process::CommandExt;

use anyhow::{Context, Result};

use crate::config::{ENTER_MS, EXIT_MS, SHOT_GAP_MS};
use crate::guard;
use crate::recorder::Container;

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct TraceShot {
    pub t: f64,
    /// 锚点之前的时间（动作镜头 = preHold；静止镜头 = hold/2）
    pub pre: f64,
    /// 锚点之后保持的时间
    pub post: f64,
    pub aim: (f32, f32),
    pub score: f32,
}

pub struct RenderSpec {
    pub ffmpeg: PathBuf,
    pub input: PathBuf,
    pub output: PathBuf,
    pub out_w: u32,
    pub out_h: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub nvenc: bool,
    pub depth: f64,
    pub shots: Vec<TraceShot>,
    /// 轨迹时间到视频时间的时间轴平移（视频从第一帧开始，轨迹从会话开始计时）
    pub time_shift_ms: f64,
    pub container: Container,
    /// 目标编码器（h264 / vp9 / av1 / vp8）；None 视为 h264
    pub codec: Option<String>,
}

fn smoothstep(u: &str) -> String {
    format!("({u}*{u}*(3-2*{u}))")
}

/// 数值格式化：负数必须带括号，否则 `time-{-0.49}` 会拼成 `time--0.49`，
/// ffmpeg 的表达式解析器会直接报 "Missing ')'" 导致整条渲染失败。
fn num(x: f64) -> String {
    if x < 0.0 {
        format!("({x:.4})")
    } else {
        format!("{x:.4}")
    }
}

/// 单个镜头的 y(t)（0..1，表示推镜程度）
fn shot_curve(s: &TraceShot, tv: &str) -> String {
    let enter = ENTER_MS / 1000.0;
    let exit = EXIT_MS / 1000.0;
    let a = s.t - s.pre - enter; // 开始推入
    let hs = s.t - s.pre; // 到达最大倍率
    let he = s.t + s.post; // 开始拉出
    let b = he + exit; // 完全还原
    let u1 = format!("clip(({tv}-{})/{enter:.4},0,1)", num(a));
    let u2 = format!("clip(({tv}-{})/{exit:.4},0,1)", num(he));
    format!(
        "if(lt({tv},{}),0,if(lt({tv},{}),{},if(lt({tv},{}),1,if(lt({tv},{}),1-{},0))))",
        num(a),
        num(hs),
        smoothstep(&u1),
        num(he),
        num(b),
        smoothstep(&u2)
    )
}

fn plan(events: &[TraceShot]) -> Vec<TraceShot> {
    let enter = ENTER_MS / 1000.0;
    let exit = EXIT_MS / 1000.0;
    let gap = SHOT_GAP_MS / 1000.0;
    let mut sorted: Vec<TraceShot> = events.to_vec();
    sorted.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut accepted: Vec<TraceShot> = Vec::new();
    for s in sorted {
        let a = s.t - s.pre - enter;
        let b = s.t + s.post + exit;
        let clash = accepted.iter().any(|o| {
            let oa = o.t - o.pre - enter;
            let ob = o.t + o.post + exit;
            a < ob + gap && oa < b + gap
        });
        if !clash {
            accepted.push(s);
        }
    }
    accepted.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
    accepted
}

pub fn render(spec: &RenderSpec) -> Result<()> {
    // 原版 timelineShift：把轨迹时间映射到视频时间轴。
    // 注意单位换算：trace 里的 t/pre/post 是毫秒，而 zoompan 表达式里的
    // `time` 变量是秒——不换算会导致 lt(time, 毫秒值) 恒为真，曲线永远为 0（不放大）。
    let shift = spec.time_shift_ms;
    let shifted: Vec<TraceShot> = spec
        .shots
        .iter()
        .filter_map(|s| {
            let t = (s.t - shift) / 1000.0;
            let pre = s.pre / 1000.0;
            let post = s.post / 1000.0;
            if t + post < 0.0 {
                return None;
            }
            Some(TraceShot { t: t.max(0.0), pre, post, ..*s })
        })
        .collect();
    // 镜头数上限：整条运镜曲线是一条 ffmpeg 表达式，镜头过多会超出其解析内存
    // 上限（实测 210 可、515 必失败），按得分保留最明显的部分，保证一定能出片。
    const MAX_ZOOM_SHOTS: usize = 64;
    let mut shots = plan(&shifted);
    if shots.len() > MAX_ZOOM_SHOTS {
        let total = shots.len();
        shots.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        shots.truncate(MAX_ZOOM_SHOTS);
        shots.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
        eprintln!(
            "[render] 镜头过多（{total} 个），按得分保留 {MAX_ZOOM_SHOTS} 个（丢弃 {} 个）",
            total - MAX_ZOOM_SHOTS
        );
    }
    let park = 0.5f64;
    let d = spec.depth.max(1.001);

    // y(t) -> z / center
    // zoompan 的 z/x/y 表达式里时间变量是 `time`（秒）；`t` 不是合法变量。
    // 关键：各镜头窗口互不重叠，因此用「求和」而不是嵌套 if——
    // 嵌套写法会把尾部表达式逐层复制，长度随镜头数平方增长（130 个镜头约 600KB），
    // 超出 ffmpeg 表达式解析上限后报 "Missing ')'"，这是长录制渲染失败的根因。
    let tv = "time".to_string();
    let curve_sum = |mk: &dyn Fn(&TraceShot) -> String| -> String {
        if shots.is_empty() {
            return "0".to_string();
        }
        let parts: Vec<String> = shots.iter().map(|s| format!("({})", mk(s))).collect();
        parts.join("+")
    };

    let y_expr = curve_sum(&|s| shot_curve(s, &tv));
    let z_expr = format!("(1+{:.4}*({y_expr}))", d - 1.0);

    let mut cx_parts: Vec<String> = Vec::new();
    let mut cy_parts: Vec<String> = Vec::new();
    for s in &shots {
        let c = shot_curve(s, &tv);
        cx_parts.push(format!("({:.4}*({c}))", s.aim.0 as f64 - park));
        cy_parts.push(format!("({:.4}*({c}))", s.aim.1 as f64 - park));
    }
    // 取景中心 = 停靠点 + (目标点 - 停靠点) × ratio，其中 ratio=(zoom-1)/(depth-1)。
    // 与原版 focus-rig/camera/index.js:299-302 完全一致：推拉与位移由同一个 zoom 驱动，
    // 缩放到 1 时中心必然回到停靠点，不会出现「画面还在推、中心已经不动」的错位感。
    let ratio_expr = format!("(({z_expr}-1)/{:.4})", d - 1.0);
    let aim_x = if cx_parts.is_empty() {
        format!("{park:.4}")
    } else {
        format!("({park:.4}+{})", cx_parts.join("+"))
    };
    let aim_y = if cy_parts.is_empty() {
        format!("{park:.4}")
    } else {
        format!("({park:.4}+{})", cy_parts.join("+"))
    };
    let cx_expr = format!("({park:.4}+(({aim_x})-{park:.4})*{ratio_expr})");
    let cy_expr = format!("({park:.4}+(({aim_y})-{park:.4})*{ratio_expr})");

    let filter = format!(
        "zoompan=z='{z}':x='max(0,min(in_w-in_w/zoom,{cx}*in_w-in_w/zoom/2))':\
         y='max(0,min(in_h-in_h/zoom,{cy}*in_h-in_h/zoom/2))':\
         d=1:s={ow}x{oh}:fps={fps},format=yuv420p",
        z = z_expr,
        cx = cx_expr,
        cy = cy_expr,
        ow = spec.out_w,
        oh = spec.out_h,
        fps = spec.fps
    );

    // 长录制会产生很长的表达式，直接放在命令行会超过 Windows 32k 限制，
    // 因此写成滤镜脚本文件再传入。
    // 注意：ffmpeg 7.0 起 `-filter_script(:v)` 已被移除，改用「从文件读取 per-file 选项」
    // 语法 `-/filter:v <file>`（ffmpeg 9.1 实测可用）。
    let script = spec.output.with_extension("filter.txt");
    std::fs::write(&script, &filter).context("写入滤镜脚本失败")?;

    let mut cmd = Command::new(&spec.ffmpeg);
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd.arg("-y")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(&spec.input)
        .arg("-/filter:v")
        .arg(&script)
        .args(["-c:a", "copy"])
        .args(["-r", &spec.fps.to_string()]);
    match spec.container {
        Container::Mp4 => {
            if spec.nvenc {
                cmd.args([
                    "-c:v", "h264_nvenc", "-preset", "p4", "-rc", "vbr", "-cq", "20",
                ]);
                cmd.args(["-b:v", &format!("{}k", spec.bitrate_kbps)]);
            } else {
                cmd.args([
                    "-c:v", "libx264", "-preset", "veryfast", "-crf", "21", "-pix_fmt",
                    "yuv420p",
                ]);
            }
            cmd.args([
                "-bsf:v",
                "h264_metadata=video_full_range_flag=0:colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1",
            ]);
            cmd.args(["-movflags", "+faststart"]);
        }
        Container::WebM => {
            // WebM 只支持 VP8/VP9/AV1；与录制端保持同一套码率策略（目标码率+maxrate+bufsize）
            let br = format!("{}k", spec.bitrate_kbps);
            let buf = format!("{}k", spec.bitrate_kbps * 2);
            let g = (spec.fps * 2).to_string();
            match spec.codec.as_deref() {
                Some("av1") => {
                    cmd.args([
                        "-c:v", "libaom-av1", "-usage", "realtime", "-cpu-used", "8",
                        "-row-mt", "1", "-tiles", "2x2",
                    ]);
                    cmd.args([
                        "-b:v", &br, "-maxrate", &br, "-bufsize", &buf, "-g", &g,
                        "-pix_fmt", "yuv420p",
                    ]);
                }
                Some("vp8") => {
                    cmd.args(["-c:v", "libvpx", "-deadline", "realtime", "-cpu-used", "5"]);
                    cmd.args([
                        "-b:v", &br, "-maxrate", &br, "-bufsize", &buf, "-g", &g,
                        "-pix_fmt", "yuv420p",
                    ]);
                }
                _ => {
                    // VP9（默认，profile 0 = 4:2:0）
                    cmd.args([
                        "-c:v", "libvpx-vp9", "-deadline", "realtime", "-cpu-used", "5",
                        "-row-mt", "1", "-tile-columns", "2",
                    ]);
                    cmd.args([
                        "-b:v", &br, "-maxrate", &br, "-bufsize", &buf, "-g", &g,
                        "-pix_fmt", "yuv420p",
                    ]);
                }
            }
            cmd.args(["-f", "webm"]);
        }
    }
    cmd.arg(&spec.output);

    let out = cmd.output().context("启动光标追踪渲染失败")?;
    let _ = std::fs::remove_file(&script);
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        // 把完整报错留档，便于排查
        let log_path = spec.output.with_extension("log");
        let _ = std::fs::write(&log_path, &err);
        anyhow::bail!("光标追踪渲染失败（详见 {}）：{}", log_path.display(), err);
    }
    Ok(())
}

/// 受保护出片：先写 `<成品>.building.<ext>` 临时产物 → ffmpeg 探测/解码校验 →
/// 原子 rename 为正式文件；校验失败隔离为 `_校验失败_<ms>`，渲染失败尽量抢救 `_中断可播`。
/// 对应原版 export/index.js 的「登记并出片 → 校验 → 提交」事务。
pub fn render_protected(spec: &RenderSpec) -> Result<PathBuf> {
    let ffmpeg = spec.ffmpeg.clone();
    let stage = guard::staging_path(&spec.output);
    guard::delete_safe(&stage);
    guard::register_staging(&stage, &spec.output, &spec.input);

    let staged = RenderSpec {
        ffmpeg: spec.ffmpeg.clone(),
        input: spec.input.clone(),
        output: stage.clone(),
        out_w: spec.out_w,
        out_h: spec.out_h,
        fps: spec.fps,
        bitrate_kbps: spec.bitrate_kbps,
        nvenc: spec.nvenc,
        depth: spec.depth,
        shots: spec.shots.clone(),
        time_shift_ms: spec.time_shift_ms,
        container: spec.container,
        codec: spec.codec.clone(),
    };

    if let Err(e) = render(&staged) {
        // 出片失败：尽量抢救临时产物，不覆盖任何已有文件
        guard::salvage_staging(&ffmpeg, &stage, &spec.output);
        guard::unregister_staging(&stage);
        return Err(e);
    }

    // 成品校验：以原片为基准比较时长/分辨率，并要求 yuv420p、音频存在、头部可解码
    let source = guard::probe(&ffmpeg, &spec.input).unwrap_or_default();
    let expect_audio = source.has_audio;
    let verify = guard::verify_product(&ffmpeg, &stage, &source, expect_audio);
    if !verify.ok {
        eprintln!("[guard] 成品校验失败 problems={:?}", verify.problems);
        guard::isolate_verify_fail(&stage, &spec.output);
        guard::unregister_staging(&stage);
        anyhow::bail!("成品校验未通过：{:?}", verify.problems);
    }
    eprintln!(
        "[guard] 成品校验通过 dur={}ms pix_fmt={} bytes={}",
        verify.info.as_ref().map(|i| i.duration_ms).unwrap_or(0),
        verify.info.as_ref().map(|i| i.pix_fmt.clone()).unwrap_or_default(),
        verify.bytes
    );

    // 原子落盘：fsync 临时产物后 rename
    guard::fsync_file(&stage);
    guard::commit_staging(&stage, &spec.output)?;
    guard::unregister_staging(&stage);
    guard::fsync_file(&spec.output);
    Ok(spec.output.clone())
}

/* ======================= 后台渲染进程（隐藏 CLI --render-job） ======================= */
//
// GUI/CLI 停止录制后只负责收尾原片，然后把渲染任务写成 job 文件，
// 用 CREATE_NO_WINDOW 启动「自身 exe --render-job <jobfile>」在独立进程里渲染，
// 主窗口关闭不会杀掉它；后台进程继续复用 render_protected 的校验/原子改名/隔离逻辑。

/// 后台渲染任务（写入临时 job 文件，由子进程读取）
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RenderJob {
    pub input: String,
    pub output: String,
    /// 镜头事件 JSON 路径（`<base>.trace.jsonl`，录制过程中持续 append）
    pub shots_path: String,
    /// 兜底镜头计划（job 文件内嵌一份，trace 文件丢失时仍可渲染）
    pub shots: Vec<TraceShot>,
    pub out_w: u32,
    pub out_h: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub container: String,

    pub depth: f64,
    pub time_shift_ms: f64,
    /// pending 状态里对应的键（成品路径）；成功/放弃时由子进程清理
    pub pending_key: Option<String>,
    /// 本次是第几次尝试（0 表示首次）
    pub attempt: u32,
}

pub struct RenderHandle {
    pub child: Child,
    pub job_path: PathBuf,
    pub log_path: PathBuf,
}

/// 由成品路径推导镜头事件 sidecar：`<主名去掉 _光标追踪>.trace.jsonl`
pub fn trace_sidecar_for(output: &Path) -> PathBuf {
    let stem = output
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let base = stem
        .strip_suffix(guard::PRODUCT_MARK)
        .unwrap_or(&stem)
        .to_string();
    output.with_file_name(format!("{base}.trace.jsonl"))
}

/// 读取镜头事件 jsonl（每行一个 TraceShot，坏行跳过）
pub fn read_trace_file(path: &Path) -> Vec<TraceShot> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut shots = Vec::new();
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(s) = serde_json::from_str::<TraceShot>(line) {
            shots.push(s);
        }
    }
    shots
}

/// 编码器标识放在 container 字符串后缀里（例如 `webm:vp9`），
/// 这样 RenderJob 结构不用新增字段，guard.rs 的初始化代码保持原样。
fn codec_of(s: &str) -> Option<String> {
    s.split_once(':').map(|(_, c)| c.trim().to_string())
}
fn container_of(name: &str) -> Container {
    // 兼容 `webm:vp9` 这种带编码器后缀的写法：只取冒号前的容器名
    let base = name.split(':').next().unwrap_or(name).trim();
    if base.eq_ignore_ascii_case("webm") {
        Container::WebM
    } else {
        Container::Mp4
    }
}

/// 把渲染任务交给独立后台进程（`<自身 exe> --render-job <jobfile>`）。
/// 立即返回，不等待渲染完成。
pub fn spawn_render_job(job: &RenderJob) -> Result<RenderHandle> {
    let dir = guard::state_dir();
    std::fs::create_dir_all(&dir).context("创建状态目录失败")?;
    let job_path = guard::unique_path(
        |i| dir.join(format!("render-{}-{}{}.json", guard::now_ms(), std::process::id(), i)),
        1000,
    );
    std::fs::write(&job_path, serde_json::to_string_pretty(job)?)
        .with_context(|| format!("写入渲染任务失败：{}", job_path.display()))?;
    let log_path = job_path.with_extension("log");
    let log = std::fs::File::create(&log_path).context("创建后台渲染日志失败")?;

    let exe = std::env::current_exe().context("获取当前程序路径失败")?;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // DETACHED_PROCESS：与父进程控制台完全脱离，主窗口关闭后继续渲染
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let child = Command::new(&exe)
        .arg("--render-job")
        .arg(&job_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .with_context(|| format!("启动后台渲染进程失败：{}", exe.display()))?;
    eprintln!(
        "[render] 后台渲染进程已启动 pid={} job={}",
        child.id(),
        job_path.display()
    );
    Ok(RenderHandle {
        child,
        job_path,
        log_path,
    })
}

/// 后台渲染失败：递增 attempt，超过上限则放弃（移除 pending）
fn handle_job_failure(job: &RenderJob, err: &anyhow::Error) {
    let Some(key) = &job.pending_key else { return };
    let mut entry = guard::read_pending().get(key).cloned();
    if let Some(e) = entry.as_mut() {
        e.attempt = job.attempt + 1;
        e.phase = "retry".into();
        e.updated_at = guard::now_iso();
        if e.attempt >= guard::MAX_ATTEMPTS {
            guard::remove_pending(key);
            eprintln!(
                "[render] 已达重试上限（{} 次），放弃：{}（{err:#}）",
                guard::MAX_ATTEMPTS, key
            );
        } else {
            let _ = guard::upsert_pending(e);
            eprintln!("[render] 保留 pending 待下次启动重试（第 {} 次）：{}", e.attempt, key);
        }
    }
}

fn pid_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => {
                let _ = CloseHandle(h);
                true
            }
            Err(_) => false,
        }
    }
}

/// 渲染互斥锁：放在状态目录，按成品路径哈希命名（不往用户目录丢锁文件）。
fn render_lock_path(output: &str) -> PathBuf {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in output.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    crate::guard::state_dir().join(format!("render-lock-{h:016x}.lock"))
}

/// 抢锁：已有存活渲染返回 false；建锁遇权限问题则放行（宁可少一层保护也不能卡住出片）。
fn try_lock_render(output: &str) -> bool {
    let lock = render_lock_path(output);
    let now = guard::now_ms();
    if let Ok(text) = std::fs::read_to_string(&lock) {
        let mut it = text.split_whitespace();
        let pid: u32 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let started: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let alive = pid != 0 && pid_alive(pid);
        let fresh = started != 0 && now.saturating_sub(started) < 30 * 60 * 1000;
        if alive && fresh {
            return false;
        }
        let _ = std::fs::remove_file(&lock);
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
    {
        Ok(mut fh) => {
            use std::io::Write;
            let _ = write!(fh, "{} {}", std::process::id(), now);
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e) => {
            eprintln!("[render] 无法创建渲染锁（放行）：{} ({e})", lock.display());
            true
        }
    }
}

fn unlock_render(output: &str) {
    let _ = std::fs::remove_file(render_lock_path(output));
}
/// 隐藏 CLI 入口：执行一个 job 文件的渲染任务，结束后退出
pub fn run_render_job_file(job_path: &Path) -> Result<()> {
    // 渲染进程自己抢锁：同一成品同时只允许一个渲染进程，
    // 否则两个进程写同一 staging 文件会产生双 moov（既拖慢又必然校验失败）。
    let out = std::fs::read_to_string(job_path)
        .ok()
        .and_then(|s| serde_json::from_str::<RenderJob>(&s).ok())
        .map(|j| j.output);
    let Some(out) = out else {
        anyhow::bail!("渲染任务缺少成品路径：{}", job_path.display());
    };
    if !try_lock_render(&out) {
        anyhow::bail!("同一成品的渲染已在进行中：{out}");
    }
    let result = run_render_job_inner(job_path);
    unlock_render(&out);
    result
}

fn run_render_job_inner(job_path: &Path) -> Result<()> {
    let text = std::fs::read_to_string(job_path)
        .with_context(|| format!("读取渲染任务失败：{}", job_path.display()))?;
    let job: RenderJob = serde_json::from_str(&text).context("解析渲染任务失败")?;
    eprintln!(
        "[render] 后台任务开始 pid={} 输入={} 输出={}",
        std::process::id(),
        job.input,
        job.output
    );

    let ffmpeg = crate::recorder::ffmpeg_path()?;
    // 优先用录制时持续落盘的镜头事件；文件缺失/为空则退回 job 内嵌计划
    let mut shots = read_trace_file(Path::new(&job.shots_path));
    if shots.is_empty() {
        shots = job.shots.clone();
        eprintln!("[render] trace 文件为空，使用 job 内嵌镜头 {} 个", shots.len());
    } else {
        eprintln!("[render] 读取镜头事件 {} 个：{}", shots.len(), job.shots_path);
    }

    let spec = RenderSpec {
        ffmpeg: ffmpeg.clone(),
        input: PathBuf::from(&job.input),
        output: PathBuf::from(&job.output),
        out_w: job.out_w,
        out_h: job.out_h,
        fps: job.fps,
        bitrate_kbps: job.bitrate_kbps,
        nvenc: crate::ffmpeg::has_nvenc(&ffmpeg),
        depth: job.depth,
        shots,
        time_shift_ms: job.time_shift_ms,
        container: container_of(&job.container),
        codec: codec_of(&job.container),
    };

    match render_protected(&spec) {
        Ok(path) => {
            if let Some(key) = &job.pending_key {
                guard::remove_pending(key);
            }
            eprintln!("[render] 后台任务完成 -> {}", path.display());
            Ok(())
        }
        Err(e) => {
            handle_job_failure(&job, &e);
            Err(e)
        }
    }
}
