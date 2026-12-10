// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// WGC（Windows Graphics Capture）采集回调：取一帧 BGRA，
// 做静止场分析 + 计算当前裁剪框，然后投递到输出流水线。

use std::sync::atomic::Ordering;
use std::sync::Arc;

use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;

use crate::pipeline::FrameJob;
use crate::recorder::Inner;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

pub struct CaptureHandler {
    inner: Arc<Inner>,
    count: u64,
}

impl GraphicsCaptureApiHandler for CaptureHandler {
    type Flags = Arc<Inner>;
    type Error = BoxError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            inner: ctx.flags,
            count: 0,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.inner.stop.load(Ordering::Relaxed) {
            capture_control.stop();
            return Ok(());
        }

        // 按目标帧率节流：高刷屏（144Hz）下只处理需要的帧，
        // 避免把 CPU 耗在会被丢弃的帧上，也避免队列突发丢帧造成画面抖动。
        let t_now = self.inner.elapsed_ms();
        {
            let gap = 1000.0 / self.inner.fps.max(1) as f64;
            let mut next = self.inner.next_due.lock();
            if *next <= 0.0 {
                *next = t_now;
            }
            // 严格按槽位出帧：未到点直接丢弃这一帧（不提前出，避免帧间隔忽长忽短）
            if t_now < *next {
                return Ok(());
            }
            *next += gap;
            if *next <= t_now {
                // 落后太多（卡顿/掉帧）：对齐到当前，避免连发补帧造成突兀
                *next = t_now + gap;
            }
        }

        let width = frame.width();
        let height = frame.height();
        let debug = std::env::var_os("PROSTREAM_DEBUG").is_some();
        let t0 = std::time::Instant::now();
        let mut buffer = frame.buffer()?;
        let data = buffer.as_nopadding_buffer()?;
        let t_read = t0.elapsed();
        let t = self.inner.elapsed_ms();

        {
            let mut motion = self.inner.motion.lock();
            let mut cam = self.inner.camera.lock();
            let cursor = *self.inner.cursor.lock();
            // 本帧新产生的镜头事件先收集到局部表，释放锁后再落盘（避免重复加锁/死锁）
            let mut fresh: Vec<crate::render::TraceShot> = Vec::new();
            motion.feed(data, width, height, t, &mut cam, &mut fresh, cursor);
            drop(cam);
            drop(motion);
            for shot in fresh {
                self.inner.push_trace(shot);
            }
        }

        let crop = self.inner.camera.lock().crop_rect(t, width, height);
        let mut nv12 = Vec::new();
        crate::pipeline::bgra_to_nv12(data, width as usize, height as usize, &mut nv12);
        let copy: Arc<Vec<u8>> = Arc::new(nv12);
        let t_copy = t0.elapsed();
        self.count += 1;
        if debug && self.count % 30 == 0 {
            eprintln!(
                "[capture] {}x{} read={}ms copy={}ms total={}ms crop={:?}",
                width,
                height,
                t_read.as_millis(),
                t_copy.saturating_sub(t_read).as_millis(),
                t_copy.as_millis(),
                crop
            );
        }
        let mut dropped = false;
        self.inner.mark_first_frame(t);
        let job = FrameJob {
            data: Some(copy.clone()),
            crop,
            t_ms: t,
        };
        if self.inner.tx_full.try_send(job).is_err() {
            dropped = true;
        }
        if let Some(tx) = &self.inner.tx_crop {
            let job = FrameJob {
                data: Some(copy),
                crop,
                t_ms: t,
            };
            if tx.try_send(job).is_err() {
                dropped = true;
            }
        }
        if dropped {
            self.inner.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}
