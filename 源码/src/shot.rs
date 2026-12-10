// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 截图：屏幕抓取 + 框选裁剪 + PNG 保存。
// 框选流程：先把整块屏幕冻结到内存 → 遮罩层让用户拉框 → 只保存框内区域，
// 这样遮罩本身不会进图，也不存在时序竞态。

use std::path::Path;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    GetMonitorInfoW, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
    HMONITOR, MONITORINFO, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

/// 取第 index 个显示器的屏幕矩形（index 为 0 基，与 UI 列表一致）
pub fn monitor_rect(index: usize) -> Option<(i32, i32, i32, i32)> {
    // windows-capture 的 from_index 是 1 基
    let monitor = windows_capture::monitor::Monitor::from_index(index + 1).ok()?;
    let hmon = HMONITOR(monitor.as_raw_hmonitor());
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if !GetMonitorInfoW(hmon, &mut info).as_bool() {
            return None;
        }
    }
    let r: RECT = info.rcMonitor;
    Some((r.left, r.top, r.right - r.left, r.bottom - r.top))
}

/// 所有显示器合成的虚拟桌面矩形（多屏时可能含负坐标）
pub fn virtual_screen_rect() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// 抓取一块屏幕区域，返回 RGBA 像素缓冲与尺寸
pub fn capture_rgba(rect: (i32, i32, i32, i32)) -> anyhow::Result<(Vec<u8>, u32, u32)> {
    let (x, y, w, h) = rect;
    if w <= 0 || h <= 0 {
        anyhow::bail!("截图区域无效（{w}x{h}）");
    }

    let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];

    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            anyhow::bail!("GetDC 失败");
        }
        let mem = CreateCompatibleDC(Some(screen));
        if mem.is_invalid() {
            ReleaseDC(None, screen);
            anyhow::bail!("CreateCompatibleDC 失败");
        }
        let bmp = CreateCompatibleBitmap(screen, w, h);
        if bmp.is_invalid() {
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            anyhow::bail!("CreateCompatibleBitmap 失败");
        }
        let old = SelectObject(mem, bmp.into());

        let blt = BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY);

        let mut bi = BITMAPINFO::default();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w;
        bi.bmiHeader.biHeight = -h; // 负值 = 自上而下
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = 0; // BI_RGB

        let lines = GetDIBits(
            mem,
            bmp,
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            &mut bi,
            DIB_RGB_COLORS,
        );

        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);

        if blt.is_err() {
            anyhow::bail!("BitBlt 失败");
        }
        if lines == 0 {
            anyhow::bail!("GetDIBits 未取到像素");
        }
    }

    // BGRA -> RGBA
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Ok((buf, w as u32, h as u32))
}

/// 从整屏缓冲里裁出选中区域并保存 PNG
pub fn save_crop(
    buf: &[u8],
    buf_w: u32,
    buf_h: u32,
    sel: (i32, i32, i32, i32),
    path: &Path,
) -> anyhow::Result<()> {
    let (sx, sy, sw, sh) = sel;
    if sw <= 0 || sh <= 0 {
        anyhow::bail!("选区太小（{sw}x{sh}）");
    }
    if sx < 0 || sy < 0 || (sx + sw) as u32 > buf_w || (sy + sh) as u32 > buf_h {
        anyhow::bail!("选区超出屏幕范围");
    }

    let mut out = Vec::with_capacity((sw as usize) * (sh as usize) * 4);
    for row in 0..sh {
        let src_start = (((sy + row) as usize) * buf_w as usize + sx as usize) * 4;
        out.extend_from_slice(&buf[src_start..src_start + (sw as usize) * 4]);
    }

    let img = image::RgbaImage::from_raw(sw as u32, sh as u32, out)
        .ok_or_else(|| anyhow::anyhow!("像素缓冲尺寸不匹配"))?;
    img.save(path)
        .map_err(|e| anyhow::anyhow!("保存 PNG 失败：{e}"))?;
    Ok(())
}

/// 抓指定显示器整屏并保存（命令行 `--snapshot` 用）
pub fn capture_to_png(rect: (i32, i32, i32, i32), path: &Path) -> anyhow::Result<()> {
    let (buf, w, h) = capture_rgba(rect)?;
    let img = image::RgbaImage::from_raw(w, h, buf)
        .ok_or_else(|| anyhow::anyhow!("像素缓冲尺寸不匹配"))?;
    img.save(path)
        .map_err(|e| anyhow::anyhow!("保存 PNG 失败：{e}"))?;
    Ok(())
}

/// 是否有有效的窗口句柄（保留工具函数）
#[allow(dead_code)]
pub fn hwnd_is_valid(h: HWND) -> bool {
    !h.is_invalid()
}
