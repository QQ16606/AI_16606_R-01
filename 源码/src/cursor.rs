// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 指针/按键采样：20ms 轮询 GetCursorPos + GetAsyncKeyState，
// 按 Electron 版 evidence.js 的规则（拖动取消 / 单击 / 长按 / 双击合并 / 右键 / 中键 / W 标记）产生镜头。

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

use crate::camera::ShotClass;
use crate::config::*;
use crate::recorder::Inner;

struct Pending {
    at: f64,
    aim: (f32, f32),
    max_drag: f32,
}

pub struct ScreenRect {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

fn key_down(vk: i32) -> bool {
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

fn point_norm(rect: &ScreenRect) -> (f32, f32) {
    let mut p = POINT::default();
    let ok = unsafe { GetCursorPos(&mut p).is_ok() };
    if !ok {
        return (0.5, 0.5);
    }
    let x = ((p.x as f32 - rect.left) / rect.width.max(1.0)).clamp(0.0, 1.0);
    let y = ((p.y as f32 - rect.top) / rect.height.max(1.0)).clamp(0.0, 1.0);
    (x, y)
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// 记录镜头事件：内存 + 立即 append/flush 到 `.trace.jsonl`（供停止后离线渲染/崩溃恢复）
fn trace(inner: &Inner, t: f64, aim: (f32, f32), post: f64, score: f32) {
    inner.push_trace(crate::render::TraceShot {
        t,
        pre: PRE_HOLD_MS,
        post,
        aim,
        score,
    });
}

/// 启动采样线程；返回 join handle。
pub fn spawn(inner: Arc<Inner>, rect: ScreenRect, w_zoom: bool) -> JoinHandle<()> {
    thread::Builder::new()
        .name("cursor-tracker".into())
        .spawn(move || {
            let mut pending: Option<Pending> = None;
            let mut last_tap: Option<(f64, (f32, f32))> = None;
            let mut last_secondary: Option<f64> = None;
            let mut last_middle: Option<f64> = None;
            let mut last_mark: Option<f64> = None;

            let mut prev_primary = false;
            let mut prev_secondary = false;
            let mut prev_middle = false;
            let mut prev_mark = false;

            while !inner.stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(CURSOR_POLL_MS));
                let t = inner.elapsed_ms();
                let pos = point_norm(&rect);
                *inner.cursor.lock() = pos;

                let primary = key_down(VK_LBUTTON.0 as i32);
                let secondary = key_down(VK_RBUTTON.0 as i32);
                let middle = key_down(VK_MBUTTON.0 as i32);
                // 放大热键：Esc 下面那个键（`~` 键，VK_OEM_3 = 0xC0），原为 W(0x57)
                let mark = w_zoom && key_down(0xC0);

                if primary && !prev_primary {
                    pending = Some(Pending {
                        at: t,
                        aim: pos,
                        max_drag: 0.0,
                    });
                }
                if primary {
                    if let Some(p) = pending.as_mut() {
                        let d = dist(pos, p.aim);
                        if d > p.max_drag {
                            p.max_drag = d;
                        }
                    }
                }
                if !primary && prev_primary {
                    if let Some(p) = pending.take() {
                        let hold = t - p.at;
                        let mut cam = inner.camera.lock();
                        if p.max_drag > DRAG_CANCEL_RADIUS {
                            // 拖动：不产生镜头
                        } else if hold <= TAP_MAX_HOLD_MS {
                            let mut merged = false;
                            if let Some((first_at, first_aim)) = last_tap {
                                if t - first_at <= TAP_PAIR_GAP_MS
                                    && dist(p.aim, first_aim) <= TAP_PAIR_RADIUS
                                    && cam.convert_last_to_double(t, p.aim)
                                {
                                    merged = true;
                                    last_tap = None;
                                }
                            }
                            if !merged {
                                let post = (HOLD_TAP - PRE_HOLD_MS).max(MIN_HOLD_MS);
                                cam.push(ShotClass::Tap, p.at, p.aim, post, SCORE_TAP);
                                trace(&inner, p.at, p.aim, post, SCORE_TAP);
                                last_tap = Some((p.at, p.aim));
                            }
                        } else {
                            let post = (HOLD_PRESS - PRE_HOLD_MS).max(MIN_HOLD_MS);
                            cam.push(ShotClass::Press, p.at, p.aim, post, SCORE_PRESS);
                            trace(&inner, p.at, p.aim, post, SCORE_PRESS);
                        }
                    }
                }

                if secondary && !prev_secondary {
                    if last_secondary.map_or(true, |last| t - last >= BUTTON_DEBOUNCE_MS) {
                        last_secondary = Some(t);
                        let post = (HOLD_SECONDARY - PRE_HOLD_MS).max(MIN_HOLD_MS);
                        inner.camera.lock().push(ShotClass::Secondary, t, pos, post, SCORE_SECONDARY);
                        trace(&inner, t, pos, post, SCORE_SECONDARY);
                    }
                }
                if middle && !prev_middle {
                    if last_middle.map_or(true, |last| t - last >= BUTTON_DEBOUNCE_MS) {
                        last_middle = Some(t);
                        let post = (HOLD_MIDDLE - PRE_HOLD_MS).max(MIN_HOLD_MS);
                        inner.camera.lock().push(ShotClass::Middle, t, pos, post, SCORE_MIDDLE);
                        trace(&inner, t, pos, post, SCORE_MIDDLE);
                    }
                }
                if mark && !prev_mark {
                    if last_mark.map_or(true, |last| t - last >= MARK_DEBOUNCE_MS) {
                        last_mark = Some(t);
                        let post = (HOLD_MARK - PRE_HOLD_MS).max(MIN_HOLD_MS);
                        inner.camera.lock().push(ShotClass::Mark, t, pos, post, SCORE_MARK);
                        trace(&inner, t, pos, post, SCORE_MARK);
                    }
                }

                prev_primary = primary;
                prev_secondary = secondary;
                prev_middle = middle;
                prev_mark = mark;
            }
        })
        .expect("spawn cursor-tracker")
}
