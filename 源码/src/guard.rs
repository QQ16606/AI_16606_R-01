// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 防数据损坏机制（对应 Electron 版 focus-rig 的 export/recovery.js、transaction.js、
// export/index.js、paths.js 与 main.js 的写盘/收尾逻辑）。全部日志以 `[guard]` 开头。
//
// 9 套机制：
//  1. 每约 256MiB 对输出文件 fsync 一次（独立线程轮询文件大小，不阻塞录制）；
//  2. 停止时 fsync + 重新封口/补索引（探测失败时用 ffmpeg -c copy 重封）；
//  3. 成品校验（探测时长/分辨率/像素格式/音频 + 解码头部），失败隔离为 `_校验失败_<ms>`；
//  4. 原子落盘：先写 `<成品主名>.building.<ext>`，校验通过后再原子 rename；
//  5. 原片备份 `_原始` 永不覆盖，冲突时用 `_原始_<unixms>`；
//  6. pending 状态文件（输出目录/任务信息/镜头计划），启动时扫描并恢复；
//  7. 崩溃残留/截断 mp4 抢救（发现临时产物，探测可播则改名 `_中断可播_<秒>s`）；
//  8. 恢复失败重试调度（递增 attempt，上限 5 次；重试在下次启动时由后台渲染进程执行）；
//  9. 单实例锁 + 同进程输出去重，避免并发写同一输出。

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// 每次 fsync 的间隔（输出文件增量）
pub const FSYNC_STEP_BYTES: u64 = 256 * 1024 * 1024;
/// 自动续跑最大尝试次数（原版 EXPORT.maxAttempts）
pub const MAX_ATTEMPTS: u32 = 5;
/// 抢救门槛：≥1MiB 且可探测时长 ≥1000ms
pub const MIN_SALVAGE_BYTES: u64 = 1024 * 1024;
pub const MIN_SALVAGE_DURATION_MS: u64 = 1000;

pub const BACKUP_MARK: &str = "_原始";
pub const PRODUCT_MARK: &str = "_光标追踪";
const OLD_PRODUCT_MARK: &str = "_旧成品_";
const VERIFY_FAIL_MARK: &str = "_校验失败_";
const SALVAGE_MARK: &str = "_中断可播_";

fn log(line: impl AsRef<str>) {
    eprintln!("[guard] {}", line.as_ref());
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn state_lock() -> &'static Mutex<()> {
    static LOCK: once_cell::sync::Lazy<Mutex<()>> = once_cell::sync::Lazy::new(|| Mutex::new(()));
    &LOCK
}

/// 状态目录：%LOCALAPPDATA%\ProStream-Rust（与原版 userData 对应）
pub fn state_dir() -> PathBuf {
    if let Ok(p) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(p).join("ProStream-Rust");
    }
    std::env::temp_dir().join("ProStream-Rust")
}

fn ensure_state_dir() -> PathBuf {
    let dir = state_dir();
    let _ = fs::create_dir_all(&dir);
    dir
}

/* ============================ 命名规则（paths.js） ============================ */

/// 视频主名：去掉最后一个扩展名
pub fn video_main_name(p: &Path) -> String {
    p.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn source_ext(p: &Path) -> String {
    p.extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default()
}

/// 原片备份：`<主名>_原始<ext>`
pub fn backup_path(p: &Path) -> PathBuf {
    p.with_file_name(format!("{}{}{}", video_main_name(p), BACKUP_MARK, source_ext(p)))
}

/// 原片备份备选：`<主名>_原始_<unixms><ext>`
pub fn backup_alt_path(p: &Path, ms: u64) -> PathBuf {
    p.with_file_name(format!(
        "{}{}_{}{}",
        video_main_name(p),
        BACKUP_MARK,
        ms,
        source_ext(p)
    ))
}

/// 旧成品退让：`<成品主名>_旧成品_<unixms>.<ext>`
pub fn old_product_path(p: &Path, ms: u64) -> PathBuf {
    p.with_file_name(format!(
        "{}{}{}{}",
        video_main_name(p),
        OLD_PRODUCT_MARK,
        ms,
        source_ext(p)
    ))
}

/// 校验失败隔离：`<成品主名>_校验失败_<unixms>.<ext>`
pub fn verify_fail_path(p: &Path, ms: u64) -> PathBuf {
    p.with_file_name(format!(
        "{}{}{}{}",
        video_main_name(p),
        VERIFY_FAIL_MARK,
        ms,
        source_ext(p)
    ))
}

/// 失败抢救：`<成品主名>_中断可播_<秒>s.<ext>`
pub fn salvage_video_path(p: &Path, secs: u64) -> PathBuf {
    p.with_file_name(format!(
        "{}{}{}s{}",
        video_main_name(p),
        SALVAGE_MARK,
        secs.max(1),
        source_ext(p)
    ))
}

/// 临时出片：`<成品主名>.building.<ext>`
pub fn staging_path(output: &Path) -> PathBuf {
    output.with_file_name(format!(
        "{}.building{}",
        video_main_name(output),
        source_ext(output)
    ))
}

/// 取第一个不存在的候选路径
pub fn unique_path<F: Fn(u64) -> PathBuf>(factory: F, limit: u64) -> PathBuf {
    for i in 0..limit.max(1) {
        let c = factory(i);
        if !c.exists() {
            return c;
        }
    }
    factory(limit)
}

/* ============================ 文件事务（transaction.js） ============================ */

/// rename，遇到杀软/占用短暂失败时重试；跨设备退化为 copy + unlink
pub fn move_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut last: Option<std::io::Error> = None;
    for attempt in 0..3 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let code = e.raw_os_error().unwrap_or(0);
                let retryable = code == 32 || code == 5 || code == 33; // SHARING/ACCESS/LOCK
                last = Some(e);
                if !retryable || attempt == 2 {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
    let _ = last;
    fs::copy(src, dst).with_context(|| format!("复制失败：{}", src.display()))?;
    let _ = fs::remove_file(src);
    Ok(())
}

pub fn delete_safe(p: &Path) {
    let _ = fs::remove_file(p);
}

/// 打开文件句柄并 FlushFileBuffers（std::fs::File::sync_all）
pub fn fsync_file(p: &Path) -> bool {
    match OpenOptions::new().write(true).open(p) {
        Ok(f) => f.sync_all().is_ok(),
        Err(_) => false,
    }
}

/// 原子写 JSON：同目录临时文件 + rename
fn atomic_write(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let _ = fs::create_dir_all(dir);
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default(),
        now_ms()
    ));
    {
        let mut f = File::create(&tmp).context("创建临时文件失败")?;
        f.write_all(text.as_bytes())?;
        let _ = f.sync_all();
    }
    move_file(&tmp, path)
}

/* ============================ 媒体探测（render/probe.js） ============================ */

#[derive(Clone, Debug, Default)]
pub struct MediaInfo {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub pix_fmt: String,
    pub fps: f64,
    pub has_video: bool,
    pub has_audio: bool,
    pub audio_codec: String,
}

fn parse_hms(s: &str) -> u64 {
    let mut parts = s.trim().split(':');
    let h: f64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let m: f64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let sec: f64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    ((h * 3600.0 + m * 60.0 + sec) * 1000.0) as u64
}

fn find_res(s: &str) -> Option<(u32, u32)> {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i < chars.len() && chars[i] == 'x' {
                let hs = i + 1;
                let mut j = hs;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                if j > hs {
                    let w: u32 = chars[start..i].iter().collect::<String>().parse().unwrap_or(0);
                    let h: u32 = chars[hs..j].iter().collect::<String>().parse().unwrap_or(0);
                    if w >= 16 && h >= 16 {
                        return Some((w, h));
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

fn parse_probe(text: &str) -> Option<MediaInfo> {
    let mut info = MediaInfo::default();
    let mut saw_input = false;
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with("Input #") {
            saw_input = true;
        }
        if let Some(rest) = l.strip_prefix("Duration:") {
            let d = rest.trim().split(',').next().unwrap_or("").trim();
            if d != "N/A" {
                info.duration_ms = parse_hms(d);
            }
        } else if l.contains("Video:") {
            info.has_video = true;
            let seg = &l[l.find("Video:").unwrap()..];
            if let Some((w, h)) = find_res(seg) {
                info.width = w;
                info.height = h;
            }
            // 先匹配更长的 10bit 名称，避免前缀误判
            for pf in [
                "yuv420p10le",
                "yuv420p",
                "nv12",
                "yuv422p10le",
                "yuv422p",
                "p010le",
                "gbrp",
            ] {
                if seg.contains(pf) {
                    info.pix_fmt = pf.to_string();
                    break;
                }
            }
            if let Some(idx) = seg.find(" fps") {
                if let Some(tok) = seg[..idx].split_whitespace().last() {
                    info.fps = tok.parse().unwrap_or(0.0);
                }
            }
        } else if l.contains("Audio:") {
            info.has_audio = true;
            if let Some(pos) = l.find("Audio:") {
                let seg = l[pos + 6..].trim();
                info.audio_codec = seg
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_string();
            }
        }
    }
    if !saw_input {
        return None;
    }
    Some(info)
}

/// 用 `ffmpeg -i` 探测媒体信息（本工程不带 ffprobe）
pub fn probe(ffmpeg: &Path, path: &Path) -> Option<MediaInfo> {
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-i"])
        .arg(path)
        .output()
        .ok()?;
    parse_probe(&String::from_utf8_lossy(&out.stderr))
}

/// 解码头部若干秒，返回是否无错误
pub fn decode_head(ffmpeg: &Path, path: &Path, seconds: u32) -> bool {
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-v", "error", "-xerror", "-i"])
        .arg(path)
        .args([
            "-t",
            &seconds.to_string(),
            "-f",
            "null",
            "-",
        ])
        .output();
    match out {
        Ok(o) => {
            o.status.success() && String::from_utf8_lossy(&o.stderr).trim().is_empty()
        }
        Err(_) => false,
    }
}

pub struct VerifyOutcome {
    pub ok: bool,
    pub problems: Vec<String>,
    pub info: Option<MediaInfo>,
    pub bytes: u64,
}

/// 成品校验：时长漂移 / 分辨率 / 像素格式（必须 yuv420p）/ 音频 / 头部解码
pub fn verify_product(
    ffmpeg: &Path,
    product: &Path,
    source: &MediaInfo,
    expect_audio: bool,
) -> VerifyOutcome {
    let mut problems: Vec<String> = Vec::new();
    let bytes = fs::metadata(product).map(|m| m.len()).unwrap_or(0);
    if bytes == 0 {
        problems.push("empty-file".into());
    }
    let info = probe(ffmpeg, product);
    let dur = info.as_ref().map(|i| i.duration_ms).unwrap_or(0);
    if dur == 0 {
        problems.push("duration-0".into());
    } else if source.duration_ms > 0 {
        let allow = 1500.0 + source.duration_ms as f64 * 0.01;
        let drift = dur as f64 - source.duration_ms as f64;
        if drift.abs() > allow {
            problems.push(format!("drift-{}", drift as i64));
        }
    }
    if let Some(i) = &info {
        if !i.has_video {
            problems.push("video-missing".into());
        }
        if source.width > 0 && i.width > 0 && (i.width != source.width || i.height != source.height) {
            problems.push(format!("size-{}x{}", i.width, i.height));
        }
        if i.pix_fmt != "yuv420p" {
            problems.push(format!("pixfmt-{}", i.pix_fmt));
        }
    } else {
        problems.push("probe-failed".into());
    }
    if expect_audio && !info.as_ref().map(|i| i.has_audio).unwrap_or(false) {
        problems.push("audio-missing".into());
    }
    if !decode_head(ffmpeg, product, 1) {
        problems.push("head-undecodable".into());
    }
    let ok = problems.is_empty();
    VerifyOutcome {
        ok,
        problems,
        info,
        bytes,
    }
}

/* ============================ 状态文件（recovery.js §3.5） ============================ */

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PendingEntry {
    pub video_path: String,
    pub output_path: String,
    pub shots: Vec<crate::render::TraceShot>,
    pub time_shift_ms: f64,
    pub out_w: u32,
    pub out_h: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub depth: f64,
    pub container: String,
    /// recording / rendering / retry
    pub phase: String,
    pub attempt: u32,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct StagingEntry {
    pub output_path: String,
    pub video_path: String,
    pub created_at: String,
}

fn pending_path() -> PathBuf {
    ensure_state_dir().join("prostream-pending.json")
}

fn staging_state_path() -> PathBuf {
    ensure_state_dir().join("prostream-staging.json")
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            log(format!("状态文件损坏，按空处理：{} ({e})", path.display()));
            T::default()
        }),
        Err(_) => T::default(),
    }
}

pub fn read_pending() -> BTreeMap<String, PendingEntry> {
    let _g = state_lock().lock();
    read_json(&pending_path())
}

fn write_pending(map: &BTreeMap<String, PendingEntry>) -> Result<()> {
    let _g = state_lock().lock();
    let text = serde_json::to_string_pretty(map)?;
    atomic_write(&pending_path(), &text)
}

pub fn upsert_pending(entry: &PendingEntry) -> Result<()> {
    let _g = state_lock().lock();
    let mut map: BTreeMap<String, PendingEntry> = read_json(&pending_path());
    let mut entry = entry.clone();
    if let Some(prev) = map.get(&entry.output_path) {
        if entry.created_at.is_empty() {
            entry.created_at = prev.created_at.clone();
        }
    }
    map.insert(entry.output_path.clone(), entry);
    let text = serde_json::to_string_pretty(&map)?;
    atomic_write(&pending_path(), &text)
}

pub fn remove_pending(output_path: &str) {
    let _g = state_lock().lock();
    let mut map: BTreeMap<String, PendingEntry> = read_json(&pending_path());
    if map.remove(output_path).is_some() {
        if let Ok(text) = serde_json::to_string_pretty(&map) {
            let _ = atomic_write(&pending_path(), &text);
        }
    }
}

pub fn read_staging() -> BTreeMap<String, StagingEntry> {
    let _g = state_lock().lock();
    read_json(&staging_state_path())
}

fn write_staging(map: &BTreeMap<String, StagingEntry>) -> Result<()> {
    let _g = state_lock().lock();
    let text = serde_json::to_string_pretty(map)?;
    atomic_write(&staging_state_path(), &text)
}

pub fn register_staging(staging: &Path, output: &Path, video: &Path) {
    let _g = state_lock().lock();
    let mut map: BTreeMap<String, StagingEntry> = read_json(&staging_state_path());
    map.insert(
        staging.to_string_lossy().to_string(),
        StagingEntry {
            output_path: output.to_string_lossy().to_string(),
            video_path: video.to_string_lossy().to_string(),
            created_at: now_iso(),
        },
    );
    if let Ok(text) = serde_json::to_string_pretty(&map) {
        let _ = atomic_write(&staging_state_path(), &text);
    }
}

pub fn unregister_staging(staging: &Path) {
    let _g = state_lock().lock();
    let mut map: BTreeMap<String, StagingEntry> = read_json(&staging_state_path());
    if map.remove(&staging.to_string_lossy().to_string()).is_some() {
        if let Ok(text) = serde_json::to_string_pretty(&map) {
            let _ = atomic_write(&staging_state_path(), &text);
        }
    }
}

fn dirs_state_path() -> PathBuf {
    ensure_state_dir().join("prostream-dirs.json")
}

/// 记住最近的输出目录，供启动时扫描崩溃残留（原版 searchDirs 的等价物）
pub fn remember_output_dir(dir: &Path) {
    let _g = state_lock().lock();
    let mut list: Vec<String> = read_json(&dirs_state_path());
    let key = dir.to_string_lossy().to_string();
    if !list.iter().any(|d| d.eq_ignore_ascii_case(&key)) {
        list.push(key);
        while list.len() > 8 {
            list.remove(0);
        }
        if let Ok(text) = serde_json::to_string_pretty(&list) {
            let _ = atomic_write(&dirs_state_path(), &text);
        }
    }
}

pub fn known_dirs() -> Vec<PathBuf> {
    let _g = state_lock().lock();
    let list: Vec<String> = read_json(&dirs_state_path());
    list.into_iter().map(PathBuf::from).collect()
}

/* ============================ 单实例锁 + 输出去重 ============================ */

pub struct SingleInstance {
    _file: File,
}

/// 单实例锁：独占方式打开锁文件（share_mode(0)）。进程退出/崩溃时句柄自动释放。
pub fn acquire_single_instance() -> Option<SingleInstance> {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = ensure_state_dir();
    let lock = dir.join("prostream.lock");
    match OpenOptions::new()
        .create(true)
        .write(true)
        .share_mode(0)
        .open(&lock)
    {
        Ok(file) => Some(SingleInstance { _file: file }),
        Err(_) => None,
    }
}

fn claims() -> &'static Mutex<HashSet<PathBuf>> {
    static CLAIMS: once_cell::sync::Lazy<Mutex<HashSet<PathBuf>>> =
        once_cell::sync::Lazy::new(|| Mutex::new(HashSet::new()));
    &CLAIMS
}

pub struct OutputClaim {
    key: PathBuf,
}

impl Drop for OutputClaim {
    fn drop(&mut self) {
        claims().lock().remove(&self.key);
    }
}

/// 同进程输出去重：同一路径只允许一个活动录制任务
pub fn claim_output(path: &Path) -> Result<OutputClaim> {
    let key: PathBuf = path.to_string_lossy().to_lowercase().into();
    let mut set = claims().lock();
    if !set.insert(key.clone()) {
        anyhow::bail!("该输出文件正在被另一个录制任务使用：{}", path.display());
    }
    Ok(OutputClaim { key })
}

/* ============================ fsync 看护线程 ============================ */

/// 轮询输出文件大小，每增长约 256MiB 做一次 fsync（独立线程，不阻塞录制）
pub fn spawn_fsync_watcher(path: PathBuf, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::Builder::new()
        .name("guard-fsync".into())
        .spawn(move || {
            let mut synced: u64 = 0;
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_millis(400));
                let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if size >= synced + FSYNC_STEP_BYTES {
                    if fsync_file(&path) {
                        synced = size;
                        log(format!(
                            "fsync path={} size={}MiB",
                            path.display(),
                            size / 1048576
                        ));
                    }
                } else if size < synced {
                    synced = size; // 文件被重建/截断
                }
            }
        })
        .expect("spawn guard-fsync")
}

/* ============================ 收尾 / 校验 / 提交 ============================ */

/// 停止录制后的收尾：fsync；若探测不可读则用 ffmpeg -c copy 重新封口/补索引
pub fn finalize_recording(ffmpeg: &Path, path: &Path) {
    let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        log(format!("警告：输出为空 path={}", path.display()));
        return;
    }
    if fsync_file(path) {
        log(format!("收尾 fsync path={} size={}MiB", path.display(), size / 1048576));
    }
    let info = probe(ffmpeg, path);
    let playable = info.as_ref().map(|i| i.has_video && i.duration_ms > 0).unwrap_or(false);
    if playable {
        log(format!("收尾完成（索引完好）path={}", path.display()));
        return;
    }
    // 尝试重封：ffmpeg -c copy 写临时文件，成功后原子替换
    let tmp = path.with_extension(format!(
        "remux.{}",
        path.extension().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
    ));
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-v", "error", "-y", "-i"])
        .arg(path)
        .args(["-map", "0", "-c", "copy"])
        .arg(&tmp)
        .output();
    let ok = out.map(|o| o.status.success()).unwrap_or(false)
        && probe(ffmpeg, &tmp)
            .map(|i| i.has_video && i.duration_ms > 0)
            .unwrap_or(false);
    if ok {
        let _ = fs::remove_file(path);
        match fs::rename(&tmp, path) {
            Ok(()) => log(format!("重新封口成功 path={}", path.display())),
            Err(e) => log(format!("重新封口改名失败：{e}")),
        }
    } else {
        delete_safe(&tmp);
        log(format!("重新封口失败（保留原文件）path={}", path.display()));
    }
}

/// 抢救临时产物：≥1MiB 且可播 ≥1000ms 改名 `_中断可播_<秒>s`，否则删除
pub fn salvage_staging(ffmpeg: &Path, staging: &Path, final_hint: &Path) -> Option<PathBuf> {
    let size = fs::metadata(staging).map(|m| m.len()).unwrap_or(0);
    if size < MIN_SALVAGE_BYTES {
        delete_safe(staging);
        log(format!("残留过小已清理 path={}", staging.display()));
        return None;
    }
    let dur = probe(ffmpeg, staging)
        .map(|i| i.duration_ms)
        .unwrap_or(0);
    if dur < MIN_SALVAGE_DURATION_MS {
        delete_safe(staging);
        log(format!("残留不可播已清理 path={} dur={dur}ms", staging.display()));
        return None;
    }
    let secs = ((dur + 500) / 1000).max(1);
    let target = unique_path(|i| salvage_video_path(final_hint, secs + i), 500);
    match move_file(staging, &target) {
        Ok(()) => {
            log(format!("残留抢救成功 -> {} ({}s)", target.display(), secs));
            Some(target)
        }
        Err(e) => {
            log(format!("残留抢救改名失败：{e}"));
            None
        }
    }
}

/// 校验失败隔离：staging 改名 `_校验失败_<ms>`
pub fn isolate_verify_fail(staging: &Path, final_path: &Path) -> Option<PathBuf> {
    let target = unique_path(|i| verify_fail_path(final_path, now_ms() + i), 500);
    match move_file(staging, &target) {
        Ok(()) => {
            log(format!("校验失败已隔离 -> {}", target.display()));
            Some(target)
        }
        Err(e) => {
            log(format!("校验失败隔离改名失败：{e}"));
            None
        }
    }
}

/// 原子提交：目标已存在时先退让成 `_旧成品_<ms>`，再 rename
pub fn commit_staging(staging: &Path, final_path: &Path) -> Result<()> {
    if final_path.exists() {
        let retreat = unique_path(|i| old_product_path(final_path, now_ms() + i), 500);
        move_file(final_path, &retreat)?;
        log(format!("旧成品退让 -> {}", retreat.display()));
    }
    move_file(staging, final_path)?;
    log(format!("原子改名 -> {}", final_path.display()));
    Ok(())
}

/* ============================ 原片备份 ============================ */

/// 目标原片已存在时备份为 `_原始`（永不覆盖，冲突用时间戳）
pub fn backup_existing_original(path: &Path) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    let target = unique_path(
        |i| {
            if i == 0 {
                backup_path(path)
            } else {
                backup_alt_path(path, now_ms() + i)
            }
        },
        500,
    );
    match move_file(path, &target) {
        Ok(()) => {
            log(format!("原片备份 -> {}", target.display()));
            Some(target)
        }
        Err(e) => {
            log(format!("原片备份失败：{e}"));
            None
        }
    }
}

/* ============================ 启动恢复（recovery.js §8.6） ============================ */

pub struct RecoverReport {
    pub salvaged: usize,
    pub removed: usize,
    pub resumed: usize,
    pub failed: usize,
}

fn dir_of(p: &str) -> Option<PathBuf> {
    Path::new(p).parent().map(|d| d.to_path_buf())
}

/// 启动恢复：换名回放（本工程无 swap）→ 残留抢救 → pending 续跑（带重试调度）
pub fn recover_on_launch(ffmpeg: &Path) -> RecoverReport {
    let mut report = RecoverReport {
        salvaged: 0,
        removed: 0,
        resumed: 0,
        failed: 0,
    };

    // 1) staging 登记表清理
    let staging = read_staging();
    let pending = read_pending();
    let mut referenced: HashSet<String> = HashSet::new();
    for (k, e) in &pending {
        referenced.insert(k.to_lowercase());
        referenced.insert(e.output_path.to_lowercase());
    }

    let mut next_staging: BTreeMap<String, StagingEntry> = BTreeMap::new();
    for (path, entry) in staging {
        let p = PathBuf::from(&path);
        if !p.exists() {
            report.removed += 1;
            continue;
        }
        if referenced.contains(&entry.output_path.to_lowercase())
            || referenced.contains(&path.to_lowercase())
        {
            // 仍被 pending 引用：留给续跑使用，保留登记
            next_staging.insert(path, entry);
            continue;
        }
        let hint = if entry.output_path.is_empty() {
            PathBuf::from(&path)
        } else {
            PathBuf::from(&entry.output_path)
        };
        if salvage_staging(ffmpeg, &p, &hint).is_some() {
            report.salvaged += 1;
        } else {
            report.removed += 1;
        }
    }
    if let Err(e) = write_staging(&next_staging) {
        log(format!("写 staging 状态失败：{e}"));
    }

    // 2) 扫描已知输出目录里的未登记临时产物（崩溃残留发现/抢救）
    let mut scan_dirs: HashSet<PathBuf> = HashSet::new();
    for e in pending.values() {
        for key in [&e.output_path, &e.video_path] {
            if let Some(dir) = dir_of(key) {
                scan_dirs.insert(dir);
            }
        }
    }
    for dir in known_dirs() {
        scan_dirs.insert(dir);
    }
    for dir in scan_dirs {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            let is_tmp = name.contains(".building.")
                || (name.contains(PRODUCT_MARK) && name.ends_with(".part.mp4"));
            if !is_tmp {
                continue;
            }
            let p = ent.path();
            if next_staging.contains_key(&p.to_string_lossy().to_string()) {
                continue;
            }
            // 只处理一分钟以前的文件，避免误伤正在写的新任务
            let recent = ent
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|d| d < Duration::from_secs(60))
                .unwrap_or(false);
            if recent {
                continue;
            }
            // 由临时名还原成品名：`x_光标追踪.building.mp4` → `x_光标追踪.mp4`
            let hint = p.with_file_name(
                p.file_name()
                    .map(|n| n.to_string_lossy().replace(".building.", "."))
                    .unwrap_or_default(),
            );
            if salvage_staging(ffmpeg, &p, &hint).is_some() {
                report.salvaged += 1;
            } else {
                report.removed += 1;
            }
        }
    }

    // 3) pending 续跑：交给独立后台渲染进程（不阻塞启动），attempt 记在 pending 里
    let mut queued: HashSet<String> = HashSet::new();
    let mut blocked: HashSet<String> = HashSet::new();
    for (key, entry) in pending {
        let video = PathBuf::from(&entry.video_path);
        let output = PathBuf::from(&entry.output_path);
        if !video.exists() {
            remove_pending(&key);
            log(format!("续跑取消（源视频缺失）: {key}"));
            continue;
        }
        if output.exists() {
            if let Some(info) = probe(ffmpeg, &output) {
                if info.has_video && info.duration_ms > 0 {
                    remove_pending(&key);
                    log(format!("续跑跳过（成品已存在且可播）: {key}"));
                    continue;
                }
            }
        }
        let mut next = entry.clone();
        if next.shots.is_empty() {
            // 心跳可能还没写入镜头计划，用录制时持续落盘的 sidecar 补齐
            next.shots = crate::render::read_trace_file(&crate::render::trace_sidecar_for(&output));
        }
        if next.shots.is_empty() {
            remove_pending(&key);
            blocked.insert(key.to_lowercase());
            log(format!("续跑取消（无镜头计划，无法重建）: {key}"));
            continue;
        }
        if entry.attempt >= MAX_ATTEMPTS {
            remove_pending(&key);
            blocked.insert(key.to_lowercase());
            log(format!("续跑放弃（已达 {MAX_ATTEMPTS} 次）: {key}"));
            continue;
        }
        next.attempt = entry.attempt + 1;
        next.phase = "retry".into();
        next.updated_at = now_iso();
        let _ = upsert_pending(&next);
        log(format!(
            "续跑开始（第 {} 次，后台进程）: {}",
            next.attempt, next.output_path
        ));
        match spawn_render_for_pending(&next) {
            Ok(()) => {
                queued.insert(key.to_lowercase());
                report.resumed += 1;
                log(format!("续跑已转后台渲染: {key}"));
            }
            Err(e) => {
                report.failed += 1;
                log(format!("续跑失败（后台进程启动失败）: {key} ({e:#})"));
            }
        }
    }

    // 4) 按镜头 sidecar 补渲染：原片存在 + `.trace.jsonl` 存在 + 追踪版缺失 → 后台补出
    //    （覆盖「录制中进程被杀、pending 心跳丢失/过期」等场景）
    let mut dirs: HashSet<PathBuf> = HashSet::new();
    for d in known_dirs() {
        dirs.insert(d);
    }
    let snapshot = read_pending();
    for key in snapshot.keys() {
        if let Some(dir) = dir_of(key) {
            dirs.insert(dir);
        }
    }
    for dir in dirs {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        for trace_path in entries {
            let name = match trace_path.file_name() {
                Some(n) => n.to_string_lossy().to_string(),
                None => continue,
            };
            let Some(base) = name.strip_suffix(".trace.jsonl") else {
                continue;
            };
            // 找原片（mp4 优先）；只剩 `.building` 残留时先抢救成正式原片
            let mut orig: Option<(PathBuf, &str)> = None;
            for ext in ["mp4", "webm"] {
                let p = dir.join(format!("{base}.{ext}"));
                if p.exists() {
                    orig = Some((p, ext));
                    break;
                }
            }
            if orig.is_none() {
                for ext in ["mp4", "webm"] {
                    let b = dir.join(format!("{base}.building.{ext}"));
                    if !b.exists() {
                        continue;
                    }
                    finalize_recording(ffmpeg, &b);
                    let playable = probe(ffmpeg, &b)
                        .map(|i| i.has_video && i.duration_ms >= MIN_SALVAGE_DURATION_MS)
                        .unwrap_or(false);
                    let dest = dir.join(format!("{base}.{ext}"));
                    if playable && move_file(&b, &dest).is_ok() {
                        log(format!("原片残留抢救成功 -> {}", dest.display()));
                        report.salvaged += 1;
                        orig = Some((dest, ext));
                    } else {
                        log(format!("原片残留不可播，暂不补渲染: {}", b.display()));
                    }
                    break;
                }
            }
            let Some((video, ext)) = orig else { continue };

            let tracked = dir.join(format!("{base}{}.{}", PRODUCT_MARK, ext));
            if tracked.exists() {
                if let Some(info) = probe(ffmpeg, &tracked) {
                    if info.has_video && info.duration_ms > 0 {
                        continue;
                    }
                }
            }
            let key = tracked.to_string_lossy().to_string();
            let lower = key.to_lowercase();
            if queued.contains(&lower) || blocked.contains(&lower) || snapshot.contains_key(&key) {
                continue;
            }
            let shots = crate::render::read_trace_file(&trace_path);
            if shots.is_empty() {
                continue;
            }
            // 进程被杀后原片可能未正常封口：先 fsync/补索引，尽量抢救成可播原片
            let size = fs::metadata(&video).map(|m| m.len()).unwrap_or(0);
            if size >= MIN_SALVAGE_BYTES {
                finalize_recording(ffmpeg, &video);
            }
            // 复用原片探测结果补齐渲染参数（pending 丢失时的兜底）
            let info = probe(ffmpeg, &video).unwrap_or_default();
            let entry = PendingEntry {
                video_path: video.to_string_lossy().to_string(),
                output_path: key.clone(),
                shots,
                time_shift_ms: 0.0,
                out_w: info.width,
                out_h: info.height,
                fps: crate::config::FPS,
                bitrate_kbps: 16_000,
                depth: crate::config::DEPTH as f64,
                container: ext.to_string(),
                phase: "retry".into(),
                attempt: 1,
                created_at: now_iso(),
                updated_at: now_iso(),
            };
            let _ = upsert_pending(&entry);
            log(format!("发现残留镜头事件，补渲染: {key}"));
            match spawn_render_for_pending(&entry) {
                Ok(()) => {
                    queued.insert(lower);
                    report.resumed += 1;
                    log(format!("补渲染已转后台进程: {key}"));
                }
                Err(e) => {
                    report.failed += 1;
                    log(format!("补渲染失败（后台进程启动失败）: {key} ({e:#})"));
                }
            }
        }
    }

    if report.salvaged + report.removed + report.resumed + report.failed > 0 {
        log(format!(
            "启动恢复完成 salvage={} removed={} resumed={} failed={}",
            report.salvaged, report.removed, report.resumed, report.failed
        ));
    }
    report
}

/// 把 pending 里的渲染任务交给独立后台进程（主/子进程都不阻塞）
fn spawn_render_for_pending(entry: &PendingEntry) -> Result<()> {
    let output = PathBuf::from(&entry.output_path);
    let job = crate::render::RenderJob {
        input: entry.video_path.clone(),
        output: entry.output_path.clone(),
        shots_path: crate::render::trace_sidecar_for(&output)
            .to_string_lossy()
            .to_string(),
        shots: entry.shots.clone(),
        out_w: entry.out_w,
        out_h: entry.out_h,
        fps: entry.fps,
        bitrate_kbps: entry.bitrate_kbps,
        container: entry.container.clone(),
        depth: entry.depth,
        time_shift_ms: entry.time_shift_ms,
        pending_key: Some(entry.output_path.clone()),
        attempt: entry.attempt,
    };
    let handle = crate::render::spawn_render_job(&job)?;
    // 子进程独立运行，这里只丢弃句柄（不会结束进程）
    drop(handle);
    Ok(())
}
