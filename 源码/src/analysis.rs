// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 静止场检测：40ms 网格降采样做帧差，滞回判定「仍在动 / 已静止」，
// 静止 500ms 后按原版规则产生 quiet 镜头（分数随时长上升）。

use crate::camera::{Camera, ShotClass};
use crate::config::*;

const GW: usize = 64;
const GH: usize = 36;

pub struct MotionAnalyzer {
    prev: Vec<u8>,
    gray: Vec<u8>,
    ema: f32,
    still_run: u32,
    still: bool,
    still_start: f64,
    last_t: f64,
    sum_x: f64,
    sum_y: f64,
    samples: u32,
    quiet_at: Option<f64>,
    primed: bool,
}

impl MotionAnalyzer {
    pub fn new() -> Self {
        Self {
            prev: vec![0u8; GW * GH],
            gray: vec![0u8; GW * GH],
            ema: 0.0,
            still_run: 0,
            still: false,
            still_start: 0.0,
            last_t: f64::NEG_INFINITY,
            sum_x: 0.0,
            sum_y: 0.0,
            samples: 0,
            quiet_at: None,
            primed: false,
        }
    }

    pub fn reset(&mut self) {
        self.prev.fill(0);
        self.ema = 0.0;
        self.still_run = 0;
        self.still = false;
        self.still_start = 0.0;
        self.last_t = f64::NEG_INFINITY;
        self.sum_x = 0.0;
        self.sum_y = 0.0;
        self.samples = 0;
        self.quiet_at = None;
        self.primed = false;
    }

    fn downsample(&mut self, bgra: &[u8], w: u32, h: u32) {
        let w = w as usize;
        let h = h as usize;
        let stride = w * 4;
        for gy in 0..GH {
            let sy = (gy * h / GH).min(h.saturating_sub(1));
            for gx in 0..GW {
                let sx = (gx * w / GW).min(w.saturating_sub(1));
                let i = sy * stride + sx * 4;
                let b = bgra[i] as u32;
                let g = bgra[i + 1] as u32;
                let r = bgra[i + 2] as u32;
                self.gray[gy * GW + gx] = ((b * 29 + g * 150 + r * 77) >> 8) as u8;
            }
        }
    }

    /// 每 40ms 调用一次；内部自行节流。
    pub fn feed(
        &mut self,
        bgra: &[u8],
        w: u32,
        h: u32,
        t_ms: f64,
        cam: &mut Camera,
        trace: &mut Vec<crate::render::TraceShot>,
        cursor: (f32, f32),
    ) {
        if t_ms - self.last_t < GRID_MS {
            return;
        }
        self.last_t = t_ms;
        self.downsample(bgra, w, h);

        if !self.primed {
            self.prev.copy_from_slice(&self.gray);
            self.primed = true;
            return;
        }

        let mut diff = 0u64;
        for i in 0..GW * GH {
            diff += (self.gray[i] as i32 - self.prev[i] as i32).unsigned_abs() as u64;
        }
        self.prev.copy_from_slice(&self.gray);
        let speed = (diff as f64 / (GW * GH) as f64 / 255.0) as f32;
        self.ema = SMOOTHING * speed + (1.0 - SMOOTHING) * self.ema;

        if self.ema <= STILL_ENTER_SPEED {
            self.still_run += 1;
        } else {
            self.still_run = 0;
        }

        if !self.still {
            if self.still_run >= SETTLE_TICKS {
                self.still = true;
                self.still_start = (t_ms - SETTLE_TICKS as f64 * GRID_MS).max(0.0);
                self.sum_x = 0.0;
                self.sum_y = 0.0;
                self.samples = 0;
                self.quiet_at = None;
            }
            return;
        }

        // 仍然静止：累积指针采样，作为静止场的取景中心
        self.sum_x += cursor.0 as f64;
        self.sum_y += cursor.1 as f64;
        self.samples += 1;

        if self.ema >= STILL_EXIT_SPEED {
            self.still = false;
            if self.quiet_at.take().is_some() {
                cam.set_last_end(t_ms);
            }
            return;
        }

        let len = t_ms - self.still_start;
        if len < QUIET_MIN_MS {
            return;
        }

        if let Some(qs) = self.quiet_at {
            // 上一段 quiet 已到上限并退出后，允许开启新的一段
            if t_ms > qs + QUIET_MAX_MS + EXIT_MS {
                self.quiet_at = None;
            }
        }

        let aim = if self.samples > 0 {
            (
                (self.sum_x / self.samples as f64) as f32,
                (self.sum_y / self.samples as f64) as f32,
            )
        } else {
            cursor
        };

        match self.quiet_at {
            None => {
                let hold = (len * QUIET_HOLD_FACTOR)
                    .round()
                    .clamp(QUIET_HOLD_MIN_MS, QUIET_HOLD_MAX_MS);
                let ratio = ((len - QUIET_MIN_MS) / (QUIET_MAX_MS - QUIET_MIN_MS)).clamp(0.0, 1.0);
                let score = QUIET_MIN_SCORE + (QUIET_MAX_SCORE - QUIET_MIN_SCORE) * ratio as f32;
                // 原版静止镜头：以锚点为中心，锚点之后只保留 hold/2
                cam.push(ShotClass::Quiet, t_ms, aim, hold * 0.5, score);
                trace.push(crate::render::TraceShot {
                    t: t_ms,
                    pre: hold * 0.5,
                    post: hold * 0.5,
                    aim,
                    score,
                });
                self.quiet_at = Some(t_ms);
            }
            Some(qs) => {
                if t_ms - qs < QUIET_MAX_MS {
                    let hold = (len * QUIET_HOLD_FACTOR)
                        .round()
                        .clamp(QUIET_HOLD_MIN_MS, QUIET_HOLD_MAX_MS);
                    let target = (t_ms + hold * 0.5).min(qs + QUIET_MAX_MS * 0.5);
                    cam.extend_last_end(target);
                }
            }
        }
    }
}

impl Default for MotionAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}
