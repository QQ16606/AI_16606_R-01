// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 实时运镜相机：把 Electron 版 focus-rig 的「预判式」时间轴改成因果式，
// 镜头从事件发生的这一刻开始推入，其余公式（smoothstep / 相机律 / 裁剪）保持一致。

use crate::config::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShotClass {
    Tap,
    Double,
    Secondary,
    Middle,
    Press,
    Mark,
    Quiet,
}

#[derive(Clone, Debug)]
pub struct Shot {
    pub class: ShotClass,
    pub start: f64,
    pub end: f64,
    pub aim: (f32, f32),
    pub score: f32,
    pub enter: f64,
    pub exit: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct CamState {
    pub scale: f32,
    pub center: (f32, f32),
}

pub struct Camera {
    shots: Vec<Shot>,
    depth: f32,
    park: (f32, f32),
}

impl Camera {
    pub fn new() -> Self {
        Self {
            shots: Vec::new(),
            depth: DEPTH,
            park: PARK,
        }
    }

    pub fn reset(&mut self) {
        self.shots.clear();
    }

    pub fn shots(&self) -> &[Shot] {
        &self.shots
    }

    fn smoothstep(u: f64) -> f64 {
        let u = u.clamp(0.0, 1.0);
        u * u * (3.0 - 2.0 * u)
    }

    fn inv_smoothstep(y: f64) -> f64 {
        let mut lo = 0.0f64;
        let mut hi = 1.0f64;
        for _ in 0..30 {
            let mid = 0.5 * (lo + hi);
            if Self::smoothstep(mid) < y {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        0.5 * (lo + hi)
    }

    /// 当前时刻的缩放与取景中心（多镜头重叠时取分数最高者，同分取较晚者）。
    pub fn state_at(&self, t: f64) -> CamState {
        let mut best: Option<&Shot> = None;
        for s in &self.shots {
            if t >= s.start && t <= s.end + s.exit {
                match best {
                    None => best = Some(s),
                    Some(b) => {
                        if s.score >= b.score {
                            best = Some(s);
                        }
                    }
                }
            }
        }
        let Some(s) = best else {
            return CamState {
                scale: 1.0,
                center: self.park,
            };
        };

        let scale: f64 = if t < s.start {
            1.0
        } else if t < s.start + s.enter {
            let u = Self::smoothstep((t - s.start) / s.enter.max(1.0));
            1.0 + ((self.depth - 1.0) as f64) * u
        } else if t <= s.end {
            self.depth as f64
        } else {
            let u = Self::smoothstep((t - s.end) / s.exit.max(1.0));
            1.0 + ((self.depth - 1.0) as f64) * (1.0 - u)
        };

        let ratio = (((scale as f32) - 1.0) / (self.depth - 1.0)).clamp(0.0, 1.0);
        CamState {
            scale: scale as f32,
            center: (
                self.park.0 + (s.aim.0 - self.park.0) * ratio,
                self.park.1 + (s.aim.1 - self.park.1) * ratio,
            ),
        }
    }

    /// 推入一个镜头。`post_hold_ms` = 原版保持窗口在锚点之后的部分
    /// （原版 start=anchor-preHold，这里因果化后从锚点开始，其余时长保持一致）。
    pub fn push(&mut self, class: ShotClass, at: f64, aim: (f32, f32), post_hold_ms: f64, score: f32) {
        let cur = self.state_at(at);
        let y = (((cur.scale - 1.0) / (self.depth - 1.0)) as f64).clamp(0.0, 1.0);
        let u0 = if y > 0.001 {
            Self::inv_smoothstep(y)
        } else {
            0.0
        };
        let enter = ENTER_MS;
        let exit = EXIT_MS;
        // 连续推镜：从当前缩放倒推推入起点，避免切换时画面跳变
        let start = at - u0 * enter;
        let end = at + post_hold_ms.max(MIN_HOLD_MS);

        // 原版调度中镜头不重叠（busy 区间之间至少 shotGapMs）；
        // 实时版同样处理：窗口内低分镜头直接丢弃，高分镜头替换掉前一个。
        if let Some(last) = self.shots.last() {
            if at < last.end + last.exit + SHOT_GAP_MS {
                if score <= last.score {
                    return;
                }
                self.shots.pop();
            }
        }

        let aim = (aim.0.clamp(0.0, 1.0), aim.1.clamp(0.0, 1.0));
        self.shots.push(Shot {
            class,
            start,
            end: end.max(start + 300.0),
            aim,
            score,
            enter,
            exit,
        });
        self.prune(at);
    }

    pub fn last_class(&self) -> Option<ShotClass> {
        self.shots.last().map(|s| s.class)
    }

    pub fn extend_last_end(&mut self, end: f64) {
        if let Some(s) = self.shots.last_mut() {
            s.end = s.end.max(end);
        }
    }

    pub fn set_last_end(&mut self, end: f64) {
        if let Some(s) = self.shots.last_mut() {
            let floor = s.start + s.enter + 300.0;
            s.end = end.max(floor);
        }
    }

    /// 双击合并：把最近一次 tap 升级为 double，保持画面连续。
    pub fn convert_last_to_double(&mut self, second_at: f64, second_aim: (f32, f32)) -> bool {
        if let Some(s) = self.shots.last_mut() {
            if s.class == ShotClass::Tap {
                s.class = ShotClass::Double;
                s.score = SCORE_DOUBLE;
                s.aim = (
                    (s.aim.0 + second_aim.0) * 0.5,
                    (s.aim.1 + second_aim.1) * 0.5,
                );
                s.end = s.end.max(second_at + (HOLD_DOUBLE - PRE_HOLD_MS).max(MIN_HOLD_MS));
                return true;
            }
        }
        false
    }

    fn prune(&mut self, now: f64) {
        self.shots
            .retain(|s| s.end + s.exit + 5000.0 >= now);
        if self.shots.len() > 64 {
            let excess = self.shots.len() - 64;
            self.shots.drain(0..excess);
        }
    }

    /// 计算当前帧的裁剪矩形（左右/上下均为偶数，方便 4:2:0 编码）。
    pub fn crop_rect(&self, t: f64, w: u32, h: u32) -> (u32, u32, u32, u32) {
        let st = self.state_at(t);
        let z = st.scale.max(1.0);
        let cw = (w as f32 / z).clamp(2.0, w as f32);
        let ch = (h as f32 / z).clamp(2.0, h as f32);

        let x = (st.center.0 * w as f32 - cw * 0.5).clamp(0.0, w as f32 - cw);
        let y = (st.center.1 * h as f32 - ch * 0.5).clamp(0.0, h as f32 - ch);

        let mut wi = (cw.round() as u32).max(2) & !1;
        let mut hi = (ch.round() as u32).max(2) & !1;
        if wi > w {
            wi = w & !1;
        }
        if hi > h {
            hi = h & !1;
        }
        let mut xi = (x.round() as u32) & !1;
        let mut yi = (y.round() as u32) & !1;
        if xi + wi > w {
            xi = (w - wi) & !1;
        }
        if yi + hi > h {
            yi = (h - hi) & !1;
        }
        (xi, yi, wi, hi)
    }
}

impl Default for Camera {
    fn default() -> Self {
        Self::new()
    }
}
