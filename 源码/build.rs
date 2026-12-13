// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
//
// 构建脚本做两件事：
//  1) 把内嵌 ffmpeg 的 cab 路径与解压后大小传给 rustc（src/ffmpeg.rs 用
//     include_bytes!(env!("PROSTREAM_FFMPEG_CAB")) 与 env!("PROSTREAM_FFMPEG_LEN")）。
//  2) 在 Windows 目标上用 windres 编译 app.rc（图标 / 版本信息 / 清单）。

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));

    emit_ffmpeg_inputs(&manifest);

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // 注：GNU 目标下 ld 会额外塞一个 599 字节的默认 manifest（minGW default-manifest.o，
        // 与 RT_MANIFEST 同 id）。官方 1.1.0 exe 里没有这一项，但 ld 的 --disable-auto-manifest
        // 只有 lld 支持，binutils ld 不认；这 599 字节只影响资源条目数量，不影响功能与
        // GPL 对应源码的完整性。DPI 感知由 src/main.rs 运行期 SetProcessDpiAwarenessContext 负责。
        compile_rc(&manifest);
    }
}

/// 1) ffmpeg cab：默认 resources/ffmpeg.cab，可用环境变量 PROSTREAM_FFMPEG_CAB 覆盖
fn emit_ffmpeg_inputs(manifest: &Path) {
    let cab = env::var_os("PROSTREAM_FFMPEG_CAB")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("resources").join("ffmpeg.cab"));

    println!("cargo:rerun-if-env-changed=PROSTREAM_FFMPEG_CAB");
    println!("cargo:rerun-if-changed={}", cab.display());

    let meta = std::fs::metadata(&cab).unwrap_or_else(|e| {
        panic!(
            "找不到内嵌 ffmpeg 压缩包：{}\n  {e}\n\
             请把 gyan.dev 9.1 essentials 的 bin\\ffmpeg.exe 放到 resources\\ffmpeg.exe，\n\
             再运行 build.ps1 生成 resources\\ffmpeg.cab（或直接用 -Cab 指定现成的 cab）。",
            cab.display()
        )
    });

    // cab 里只有一个 ffmpeg.exe，解压后大小取自 build.ps1 写入的 ffmpeg.exe.sha256 同目录元数据；
    // 没有旁路信息时退回 cab 大小（仅用于首次释放的完整性判断，不影响功能）。
    let exe_len = script_sidecar_len(&cab).unwrap_or_else(|| meta.len());

    println!("cargo:rustc-env=PROSTREAM_FFMPEG_CAB={}", cab.display());
    println!("cargo:rustc-env=PROSTREAM_FFMPEG_LEN={exe_len}");
}

/// resources/ffmpeg.len 里记录解压后 ffmpeg.exe 的字节数（build.ps1 生成）
fn script_sidecar_len(cab: &Path) -> Option<u64> {
    let len_file = cab.with_file_name("ffmpeg.len");
    std::fs::read_to_string(len_file).ok()?.trim().parse().ok()
}

/// 2) 编译 app.rc：优先 embed-resource 风格的 windres 直接调用，避免额外构建依赖
fn compile_rc(manifest: &Path) {
    let rc = manifest.join("app.rc");
    println!("cargo:rerun-if-changed={}", rc.display());
    println!("cargo:rerun-if-changed={}", manifest.join("resources").join("app.ico").display());
    println!("cargo:rerun-if-changed={}", manifest.join("app.manifest").display());
    if !rc.is_file() {
        println!("cargo:warning=未找到 app.rc，跳过资源编译（exe 将没有图标/版本信息）");
        return;
    }

    let windres = match find_windres() {
        Some(p) => p,
        None => {
            println!(
                "cargo:warning=未找到 windres（MinGW-w64 binutils），跳过 app.rc；\
                 需要图标/版本信息请把 MinGW 的 bin 目录加入 PATH 或设置 MINGW_WINDRES"
            );
            return;
        }
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let res = out_dir.join("app.res");
    let target = env::var("TARGET").unwrap_or_default();
    let format = if target.starts_with("x86_64") {
        "pe-x86-64"
    } else if target.starts_with("i686") {
        "pe-i386"
    } else {
        "pe-x86-64"
    };

    let status = Command::new(&windres)
        .arg("--include-dir")
        .arg(manifest.join("resources"))
        .arg("-F")
        .arg(format)
        .arg("-O")
        .arg("coff")
        .arg("-o")
        .arg(&res)
        .arg(&rc)
        .status()
        .unwrap_or_else(|e| panic!("调用 windres 失败（{}）：{e}", windres.display()));

    if !status.success() {
        panic!("windres 编译 app.rc 失败，退出码 {status}");
    }
    println!("cargo:rustc-link-arg-bins={}", res.display());
}

/// 依次尝试：MINGW_WINDRES 环境变量 → PATH → 常见 MinGW 安装位置
fn find_windres() -> Option<PathBuf> {
    if let Some(p) = env::var_os("MINGW_WINDRES").map(PathBuf::from) {
        if p.is_file() {
            return Some(p);
        }
    }
    if Command::new("windres").arg("--version").output().is_ok() {
        return Some(PathBuf::from("windres"));
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    for key in ["USERPROFILE", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = env::var_os(key) {
            let base = PathBuf::from(base);
            candidates.push(base.join(".mingw64").join("bin").join("windres.exe"));
            candidates.push(base.join("mingw64").join("bin").join("windres.exe"));
            candidates.push(base.join("msys64").join("mingw64").join("bin").join("windres.exe"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}
