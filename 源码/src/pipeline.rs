// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 输出流水线：两路各自独立线程，互不阻塞。
// 采集线程把 BGRA 转成 NV12（yuv420p，Y 全分辨率 + UV 2x2 块均值交错），
// 原片线程直接写 NV12，光标版线程裁剪 + 缩放 Y/UV 平面后再写 NV12。

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crossbeam_channel::Receiver;
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};

pub struct FrameJob {
    /// BGRA 转出的 NV12（Y 平面 W*H + 交错 UV 平面 W*H/2）；None 表示停止哨兵
    pub data: Option<Arc<Vec<u8>>>,
    pub crop: (u32, u32, u32, u32),
    pub t_ms: f64,
}

impl FrameJob {
    pub fn stop() -> Self {
        Self {
            data: None,
            crop: (0, 0, 0, 0),
            t_ms: 0.0,
        }
    }
}

pub struct Stats {
    pub frames: AtomicU64,
    pub dropped: AtomicU64,
    pub bytes_a: AtomicU64,
    pub bytes_b: AtomicU64,
}

impl Stats {
    pub fn new() -> Self {
        Self {
            frames: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            bytes_a: AtomicU64::new(0),
            bytes_b: AtomicU64::new(0),
        }
    }
}

impl Default for Stats {
    fn default() -> Self {
        Self::new()
    }
}

struct ColorTables {
    yb: [u32; 256],
    yg: [u32; 256],
    yr: [u32; 256],
    ub: [i32; 256],
    ug: [i32; 256],
    ur: [i32; 256],
    vb: [i32; 256],
    vg: [i32; 256],
    vr: [i32; 256],
}

static TABLES: once_cell::sync::Lazy<ColorTables> = once_cell::sync::Lazy::new(|| ColorTables {
    // BT.709 limited range（与原版 Chromium/WebCodecs 的 H.264 色彩一致）：
    // Y  = 16 + 0.1826R + 0.6141G + 0.0620B
    // Cb = 128 - 0.1006R - 0.3385G + 0.4392B
    // Cr = 128 + 0.4392R - 0.3989G - 0.0402B
    yb: std::array::from_fn(|i| 4096 + 16 * i as u32),
    yg: std::array::from_fn(|i| 157 * i as u32),
    yr: std::array::from_fn(|i| 47 * i as u32),
    // Cb 以蓝为正、Cr 以红为正（注意不能把 B/R 系数弄反，否则红蓝互换）
    ub: std::array::from_fn(|i| 112 * i as i32),
    ug: std::array::from_fn(|i| -87 * i as i32),
    ur: std::array::from_fn(|i| -26 * i as i32),
    vb: std::array::from_fn(|i| -10 * i as i32),
    vg: std::array::from_fn(|i| -102 * i as i32),
    vr: std::array::from_fn(|i| 112 * i as i32),
});

/// BGRA -> NV12（yuv420p，BT.709 limited range）。Y 全分辨率 W*H，
/// UV 为 2x2 块均值按 U、V 交错存放（W*H/2），总长 W*H*3/2。
/// 多线程按 2 行为一带转换，1440p 大约 3~5ms。
pub fn bgra_to_nv12(bgra: &[u8], w: usize, h: usize, out: &mut Vec<u8>) {
    let y_size = w * h;
    let chroma_w = (w + 1) / 2;
    let chroma_h = (h + 1) / 2;
    let uv_stride = chroma_w * 2;
    let uv_size = uv_stride * chroma_h;
    out.clear();
    out.reserve(y_size + uv_size);
    // 两块随后会被完整写入，跳过清零以省掉每帧的内存写带宽
    unsafe { out.set_len(y_size + uv_size) };
    let (y_plane, uv_plane) = out.split_at_mut(y_size);

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4);
    let band = ((chroma_h + threads - 1) / threads).max(1);

    std::thread::scope(|scope| {
        let mut rest_y: &mut [u8] = y_plane;
        let mut rest_uv: &mut [u8] = uv_plane;
        let mut c0 = 0usize;
        while c0 < chroma_h {
            let c1 = (c0 + band).min(chroma_h);
            let rows = (c1 * 2).min(h) - c0 * 2;
            let (y_chunk, y_rest) = rest_y.split_at_mut(rows * w);
            rest_y = y_rest;
            let (uv_chunk, uv_rest) = rest_uv.split_at_mut((c1 - c0) * uv_stride);
            rest_uv = uv_rest;
            let src = &bgra[c0 * 2 * w * 4..(c0 * 2 + rows) * w * 4];
            scope.spawn(move || {
                convert_nv12_band(src, w, chroma_w, rows, y_chunk, uv_chunk)
            });
            c0 = c1;
        }
    });
}

fn convert_nv12_band(
    src: &[u8],
    w: usize,
    chroma_w: usize,
    rows: usize,
    y_out: &mut [u8],
    uv_out: &mut [u8],
) {
    let t = &*TABLES;
    let mut acc_u = vec![0i32; w];
    let mut acc_v = vec![0i32; w];
    let chroma_rows = (rows + 1) / 2;
    let uv_stride = chroma_w * 2;
    for cj in 0..chroma_rows {
        let r0 = cj * 2;
        let r1 = (r0 + 1).min(rows - 1);
        let paired = r1 != r0;
        let s0 = &src[r0 * w * 4..(r0 + 1) * w * 4];
        let dy0 = &mut y_out[r0 * w..(r0 + 1) * w];
        for x in 0..w {
            let p = x * 4;
            let b = s0[p] as usize;
            let g = s0[p + 1] as usize;
            let r = s0[p + 2] as usize;
            dy0[x] = ((t.yb[b] + t.yg[g] + t.yr[r]) >> 8) as u8;
            acc_u[x] = (t.ub[b] + t.ug[g] + t.ur[r]) >> 8;
            acc_v[x] = (t.vb[b] + t.vg[g] + t.vr[r]) >> 8;
        }
        if paired {
            let s1 = &src[r1 * w * 4..(r1 + 1) * w * 4];
            let dy1 = &mut y_out[r1 * w..(r1 + 1) * w];
            for x in 0..w {
                let p = x * 4;
                let b = s1[p] as usize;
                let g = s1[p + 1] as usize;
                let r = s1[p + 2] as usize;
                dy1[x] = ((t.yb[b] + t.yg[g] + t.yr[r]) >> 8) as u8;
                acc_u[x] += (t.ub[b] + t.ug[g] + t.ur[r]) >> 8;
                acc_v[x] += (t.vb[b] + t.vg[g] + t.vr[r]) >> 8;
            }
        }
        let uv = &mut uv_out[cj * uv_stride..(cj + 1) * uv_stride];
        // paired 时 4 个像素求均值，最后一行落单时 2 个像素求均值
        let denom = if paired { 4 } else { 2 };
        for ci in 0..chroma_w {
            let x0 = ci * 2;
            let x1 = (x0 + 1).min(w - 1);
            let u = ((acc_u[x0] + acc_u[x1]) / denom + 128).clamp(0, 255) as u8;
            let v = ((acc_v[x0] + acc_v[x1]) / denom + 128).clamp(0, 255) as u8;
            uv[ci * 2] = u;
            uv[ci * 2 + 1] = v;
        }
    }
}

/// 固定帧率节拍器：按采集时刻把帧放进最近的 1/fps 槽位。
/// 采集缺帧时用上一帧补齐，保证视频时间轴严格等于真实时间（音画不漂移）。
struct Pacer {
    interval: f64,
    t0: Option<f64>,
    n: i64,
}

impl Pacer {
    fn new(fps: u32) -> Self {
        Self {
            interval: 1000.0 / fps.max(1) as f64,
            t0: None,
            n: 0,
        }
    }

    /// 返回需要先补写的上一帧数量；None 表示这一帧迟到（丢弃，避免时间轴多帧）。
    fn advance(&mut self, t: f64) -> Option<usize> {
        let t0 = *self.t0.get_or_insert(t);
        // 用 floor 落槽：帧属于"已经到达的那个槽"，不会因四舍五入抖动而前后跳槽。
        // +0.001 槽容差：抵消浮点误差，避免正好压在边界上的帧被判成迟到。
        let slot = (((t - t0) / self.interval) + 0.001).floor().max(0.0) as i64;
        if slot < self.n {
            return None;
        }
        let dup = (slot - self.n) as usize;
        self.n = slot + 1;
        Some(dup)
    }
}

/// 原片输出线程（输出分辨率与采集分辨率不同时整帧缩放）
pub fn run_full(
    rx: Receiver<FrameJob>,
    mut stream: Box<dyn Write + Send>,
    width: u32,
    height: u32,
    out_w: u32,
    out_h: u32,
    fps: u32,
    stats: Arc<Stats>,
    debug: bool,
) {
    let mut pacer = Pacer::new(fps);
    let same = out_w == width && out_h == height;
    let mut resizer_y = Resizer::new();
    let mut resizer_uv = Resizer::new();
    let mut dst_y: Option<Image<'static>> = None;
    let mut dst_uv: Option<Image<'static>> = None;
    let mut last: Option<Arc<Vec<u8>>> = None;
    // 缩放后的 Y / UV 两块直接写管道，省掉整帧拼接拷贝；
    // 重复帧直接复用上一轮仍留在 Image 缓冲里的平面数据
    let mut has_prev_scaled = false;

    while let Ok(job) = rx.recv() {
        let Some(data) = job.data else {
            break;
        };
        let t0 = std::time::Instant::now();
        let mut t_resize = std::time::Duration::ZERO;
        let Some(dup) = pacer.advance(job.t_ms) else {
            stats.dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if same {
            if let Some(prev) = &last {
                for _ in 0..dup {
                    if stream.write_all(prev.as_slice()).is_err() {
                        return;
                    }
                    stats.bytes_a.fetch_add(prev.len() as u64, Ordering::Relaxed);
                }
            }
        } else if has_prev_scaled {
            if let (Some(iy), Some(iuv)) = (dst_y.as_ref(), dst_uv.as_ref()) {
                for _ in 0..dup {
                    for buf in [iy.buffer(), iuv.buffer()] {
                        if stream.write_all(buf).is_err() {
                            return;
                        }
                        stats.bytes_a.fetch_add(buf.len() as u64, Ordering::Relaxed);
                    }
                }
            }
        }

        if same {
            if stream.write_all(data.as_slice()).is_err() {
                break;
            }
            stats.bytes_a.fetch_add(data.len() as u64, Ordering::Relaxed);
            last = Some(data);
        } else {
            let t_conv0 = std::time::Instant::now();
            // Y 全分辨率、UV 半分辨率两通道交错，分别整帧缩放
            let y_size = (width * height) as usize;
            let chroma_w = width / 2;
            let chroma_h = height / 2;
            let uv_size = (chroma_w * chroma_h * 2) as usize;
            let Ok(src_y) = ImageRef::new(width, height, &data[..y_size], PixelType::U8) else {
                continue;
            };
            let Ok(src_uv) = ImageRef::new(
                chroma_w,
                chroma_h,
                &data[y_size..y_size + uv_size],
                PixelType::U8x2,
            ) else {
                continue;
            };
            let image_y = dst_y.get_or_insert_with(|| Image::new(out_w, out_h, PixelType::U8));
            let image_uv =
                dst_uv.get_or_insert_with(|| Image::new(out_w / 2, out_h / 2, PixelType::U8x2));
            let opts_y = ResizeOptions::new()
                .use_alpha(false)
                .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
            let opts_uv = ResizeOptions::new()
                .use_alpha(false)
                .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
            let ok = std::thread::scope(|scope| {
                let h_y = scope.spawn(|| resizer_y.resize(&src_y, image_y, Some(&opts_y)).is_ok());
                let h_uv =
                    scope.spawn(|| resizer_uv.resize(&src_uv, image_uv, Some(&opts_uv)).is_ok());
                h_y.join().unwrap_or(false) && h_uv.join().unwrap_or(false)
            });
            if !ok {
                continue;
            }
            t_resize = t_conv0.elapsed();
            let mut ok = true;
            for buf in [image_y.buffer(), image_uv.buffer()] {
                if stream.write_all(buf).is_err() {
                    ok = false;
                    break;
                }
                stats.bytes_a.fetch_add(buf.len() as u64, Ordering::Relaxed);
            }
            if !ok {
                break;
            }
            has_prev_scaled = true;
        }
        stats.frames.fetch_add(1, Ordering::Relaxed);
        if debug {
            eprintln!(
                "[A] t={:.0}ms dup={} write={}ms resize={}ms",
                job.t_ms,
                dup,
                t0.elapsed().as_millis(),
                t_resize.as_millis()
            );
        }
    }
    let _ = stream.flush();
    drop(stream);
}

/// 光标追踪输出线程：Y 按原生坐标裁剪缩放，UV 按半分辨率坐标裁剪缩放
pub fn run_crop(
    rx: Receiver<FrameJob>,
    mut stream: Box<dyn Write + Send>,
    width: u32,
    height: u32,
    out_w: u32,
    out_h: u32,
    fps: u32,
    stats: Arc<Stats>,
    debug: bool,
) {
    let mut resizer_y = Resizer::new();
    let mut resizer_uv = Resizer::new();
    let mut dst_y: Option<Image<'static>> = None;
    let mut dst_uv: Option<Image<'static>> = None;
    let mut pacer = Pacer::new(fps);
    let mut frame_buf: Vec<u8> = Vec::with_capacity((out_w * out_h * 3 / 2) as usize);
    let mut last_frame: Vec<u8> = Vec::new();

    while let Ok(job) = rx.recv() {
        let Some(data) = job.data else {
            break;
        };
        let (cx, cy, cw, ch) = job.crop;
        if cw < 2 || ch < 2 || cw > width || ch > height {
            continue;
        }
        let t0 = std::time::Instant::now();

        // 裁剪矩形按偶数对齐：Y 用原生像素坐标，UV 用半分辨率坐标
        let (cx, cy, cw, ch) = (cx & !1, cy & !1, cw & !1, ch & !1);
        if cw < 2 || ch < 2 {
            continue;
        }
        let y_size = (width * height) as usize;
        let chroma_w = width / 2;
        let chroma_h = height / 2;
        let uv_size = (chroma_w * chroma_h * 2) as usize;
        let Ok(src_y) = ImageRef::new(width, height, &data[..y_size], PixelType::U8) else {
            continue;
        };
        let Ok(src_uv) = ImageRef::new(
            chroma_w,
            chroma_h,
            &data[y_size..y_size + uv_size],
            PixelType::U8x2,
        ) else {
            continue;
        };
        let image_y = dst_y.get_or_insert_with(|| Image::new(out_w, out_h, PixelType::U8));
        let image_uv =
            dst_uv.get_or_insert_with(|| Image::new(out_w / 2, out_h / 2, PixelType::U8x2));

        let opts_y = ResizeOptions::new()
            .use_alpha(false)
            .crop(cx as f64, cy as f64, cw as f64, ch as f64)
            .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
        let opts_uv = ResizeOptions::new()
            .use_alpha(false)
            .crop(
                (cx / 2) as f64,
                (cy / 2) as f64,
                (cw / 2) as f64,
                (ch / 2) as f64,
            )
            .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));

        let t_resize = std::time::Instant::now();
        let ok = std::thread::scope(|scope| {
            let h_y = scope.spawn(|| resizer_y.resize(&src_y, image_y, Some(&opts_y)).is_ok());
            let h_uv = scope.spawn(|| resizer_uv.resize(&src_uv, image_uv, Some(&opts_uv)).is_ok());
            h_y.join().unwrap_or(false) && h_uv.join().unwrap_or(false)
        });
        if !ok {
            continue;
        }
        frame_buf.clear();
        frame_buf.extend_from_slice(image_y.buffer());
        frame_buf.extend_from_slice(image_uv.buffer());
        let Some(dup) = pacer.advance(job.t_ms) else {
            stats.dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        if dup > 0 && !last_frame.is_empty() {
            for _ in 0..dup {
                if stream.write_all(&last_frame).is_err() {
                    return;
                }
                stats
                    .bytes_b
                    .fetch_add(last_frame.len() as u64, Ordering::Relaxed);
            }
        }
        if stream.write_all(&frame_buf).is_err() {
            break;
        }
        stats
            .bytes_b
            .fetch_add(frame_buf.len() as u64, Ordering::Relaxed);
        std::mem::swap(&mut frame_buf, &mut last_frame);
        if debug {
            eprintln!(
                "[B] t={:.0}ms total={}ms resize={}ms",
                job.t_ms,
                t0.elapsed().as_millis(),
                t_resize.elapsed().as_millis()
            );
        }
    }
    let _ = stream.flush();
    drop(stream);
}

#[cfg(test)]
mod pacer_tests {
    use super::Pacer;

    const GAP: f64 = 1000.0 / 60.0; // 16.667ms

    /// 均匀到达的帧：不应产生补帧，也不应被丢弃
    #[test]
    fn even_arrival_no_dup() {
        let mut p = Pacer::new(60);
        for i in 0..120 {
            // 模拟采集网格：略晚于槽位边界（真实采集就是这样）
            let t = i as f64 * GAP + 0.3;
            assert_eq!(p.advance(t), Some(0), "第 {i} 帧被误判");
        }
    }

    /// 中间漏掉两槽：应补 2 帧，保证时间轴不缩水
    #[test]
    fn missing_slots_are_filled() {
        let mut p = Pacer::new(60);
        assert_eq!(p.advance(0.0), Some(0));
        assert_eq!(p.advance(3.0 * GAP + 0.3), Some(2));
    }

    /// 同一槽来了两帧：第二帧必须被丢弃，否则时间轴会跑快
    #[test]
    fn late_frame_is_dropped() {
        let mut p = Pacer::new(60);
        assert_eq!(p.advance(0.0), Some(0));
        assert_eq!(p.advance(1.2 * GAP), Some(0));
        assert_eq!(p.advance(1.3 * GAP), None);
    }

    /// 抖动（±3ms）不应改变落槽数量：总帧数应严格等于时长时间×fps
    #[test]
    fn jitter_does_not_drift() {
        let mut p = Pacer::new(60);
        let mut written = 0usize;
        for i in 0..600 {
            let jitter = if i % 2 == 0 { -3.0 } else { 3.0 };
            let t = i as f64 * GAP + jitter + 10.0;
            if let Some(dup) = p.advance(t) {
                written += 1 + dup;
            }
        }
        // 600 帧 ≈ 10 秒，允许 1 帧误差
        assert!((written as i64 - 600).abs() <= 1, "写入帧数漂移: {written}");
    }
}
