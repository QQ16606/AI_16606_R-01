// SPDX-License-Identifier: GPL-3.0-or-later
// ffmpeg 定位与能力探测
//
// 打包策略：编译期把 resources/ffmpeg.exe 整块嵌进二进制（include_bytes!），
// 首次运行时释放到 %LOCALAPPDATA%\ProStream\bin\ffmpeg.exe 并复用。
// 这样分发只有一个 exe，不再依赖外部 resources 目录。
// 优先级：环境变量 PROSTREAM_FFMPEG > 内嵌释放 > 侧载文件（兼容旧布局）。

use std::path::{Path, PathBuf};
use std::process::Command;

/// 编译期嵌入的 ffmpeg 可执行文件
const EMBEDDED_CAB: &[u8] = include_bytes!(env!("PROSTREAM_FFMPEG_CAB"));

/// 内嵌 ffmpeg 的大小（用于判断已释放的文件是否完整）
pub fn embedded_len() -> u64 {
    env!("PROSTREAM_FFMPEG_LEN").parse::<u64>().unwrap_or(0)
}

/// 内嵌版本的固定释放位置
fn embedded_target() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)?;
    Some(base.join("ProStream").join("bin").join("ffmpeg.exe"))
}

/// 把内嵌的 ffmpeg 释放到本地目录（已存在且大小一致则直接复用）。
/// 先写临时文件再原子改名，避免半截文件被当成可用。
fn ensure_embedded() -> Option<PathBuf> {
    let target = embedded_target()?;

    if let Ok(meta) = std::fs::metadata(&target) {
        if meta.len() == embedded_len() {
            return Some(target);
        }
    }

    let dir = target.parent()?;
    std::fs::create_dir_all(dir).ok()?;

    // 内嵌的是 cabinet：先落盘 cab，再调用系统 expand 解出 ffmpeg.exe
    let tmp_cab = dir.join(format!("ffmpeg-{}.cab", std::process::id()));
    if std::fs::write(&tmp_cab, EMBEDDED_CAB).is_err() {
        let _ = std::fs::remove_file(&tmp_cab);
        return None;
    }
    // expand 必须显式给出目标文件全路径，否则会按 cab 名解成 ffmpeg.cab
    let tmp_exe = dir.join(format!("ffmpeg-{}.tmp", std::process::id()));
    let expanded = Command::new("expand")
        .arg(&tmp_cab)
        .arg(&tmp_exe)
        .output();
    let _ = std::fs::remove_file(&tmp_cab);
    match expanded {
        Ok(o) if o.status.success() => {}
        _ => {
            let _ = std::fs::remove_file(&tmp_exe);
            return None;
        }
    }
    // 校验大小后原子改名，避免半截文件被当成可用
    let ok_len = std::fs::metadata(&tmp_exe).map(|m| m.len()).ok() == Some(embedded_len());
    if !ok_len {
        let _ = std::fs::remove_file(&tmp_exe);
        return None;
    }
    let _ = std::fs::remove_file(&target);
    if std::fs::rename(&tmp_exe, &target).is_err() {
        let _ = std::fs::remove_file(&tmp_exe);
        return None;
    }
    return Some(target);
}

/// 侧载候选（兼容用户自行放置 ffmpeg 的旧用法）
fn sidecar_candidates() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("resources").join("ffmpeg.exe"));
            candidates.push(dir.join("ffmpeg.exe"));
        }
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("ffmpeg.exe"),
    );
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("resources").join("ffmpeg.exe"));
        candidates.push(cwd.join("ffmpeg.exe"));
    }
    candidates
}

pub fn resolve_ffmpeg() -> PathBuf {
    if let Ok(p) = std::env::var("PROSTREAM_FFMPEG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(p) = ensure_embedded() {
        return p;
    }
    for c in sidecar_candidates() {
        if c.is_file() {
            return c;
        }
    }
    PathBuf::from("ffmpeg.exe")
}

pub fn has_nvenc(ffmpeg: &Path) -> bool {
    let out = Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-encoders"])
        .output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).contains("h264_nvenc"),
        Err(_) => false,
    }
}

pub fn version(ffmpeg: &Path) -> String {
    let out = Command::new(ffmpeg).arg("-version").output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string(),
        Err(_) => "未找到 ffmpeg".to_string(),
    }
}
