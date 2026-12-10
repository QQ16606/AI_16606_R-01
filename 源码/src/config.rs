// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 运镜参数：与 Electron 版 focus-rig/config.js 保持一致

/// 录制帧率固定为 60fps（强制，UI/CLI 均不可改）
pub const FPS: u32 = 60;

pub const GRID_MS: f64 = 40.0;
pub const SMOOTHING: f32 = 0.4;
pub const SETTLE_TICKS: u32 = 3;
pub const STILL_ENTER_SPEED: f32 = 0.06;
pub const STILL_EXIT_SPEED: f32 = 0.18;

pub const QUIET_MIN_MS: f64 = 500.0;
pub const QUIET_MAX_MS: f64 = 3000.0;

pub const TAP_MAX_HOLD_MS: f64 = 450.0;
pub const TAP_PAIR_GAP_MS: f64 = 450.0;
pub const TAP_PAIR_RADIUS: f32 = 0.055;
pub const MARK_DEBOUNCE_MS: f64 = 200.0;
pub const BUTTON_DEBOUNCE_MS: f64 = 200.0;
pub const DRAG_CANCEL_RADIUS: f32 = 0.04;

pub const QUIET_MIN_SCORE: f32 = 0.55;
pub const QUIET_MAX_SCORE: f32 = 1.0;
pub const QUIET_HOLD_FACTOR: f64 = 0.8;
pub const QUIET_HOLD_MIN_MS: f64 = 850.0;
pub const QUIET_HOLD_MAX_MS: f64 = 1800.0;

pub const PRE_HOLD_MS: f64 = 350.0;
pub const ENTER_MS: f64 = 650.0;
pub const EXIT_MS: f64 = 750.0;
pub const SHOT_GAP_MS: f64 = 300.0;
pub const MIN_HOLD_MS: f64 = 600.0;

pub const DEPTH: f32 = 2.2;
pub const PARK: (f32, f32) = (0.5, 0.5);

pub const SCORE_TAP: f32 = 1.0;
pub const SCORE_DOUBLE: f32 = 1.7;
pub const SCORE_SECONDARY: f32 = 0.85;
pub const SCORE_MIDDLE: f32 = 0.75;
pub const SCORE_PRESS: f32 = 0.55;
pub const SCORE_MARK: f32 = 1.1;

pub const HOLD_TAP: f64 = 1150.0;
pub const HOLD_DOUBLE: f64 = 1600.0;
pub const HOLD_SECONDARY: f64 = 1000.0;
pub const HOLD_MIDDLE: f64 = 1000.0;
pub const HOLD_PRESS: f64 = 900.0;
pub const HOLD_MARK: f64 = 1100.0;

pub const AUDIO_RATE_FALLBACK: u32 = 48000;
pub const CURSOR_POLL_MS: u64 = 20;

// 音频处理（与原版 index.html 的 BBEE + Limiter 一致）
pub const BBE_LOW_HZ: f32 = 80.0;
pub const BBE_LOW_GAIN_DB: f32 = 2.0;
pub const BBE_MID_HZ: f32 = 3000.0;
pub const BBE_MID_GAIN_DB: f32 = 2.0;
pub const BBE_MID_Q: f32 = 1.0;
pub const BBE_HIGH_HZ: f32 = 5000.0;
pub const BBE_HIGH_GAIN_DB: f32 = 4.0;
pub const AUDIO_GAIN_DEFAULT: f32 = 1.2;
pub const LIMITER_THRESHOLD_DB: f32 = -2.0;
pub const LIMITER_RATIO: f32 = 20.0;
pub const LIMITER_ATTACK_S: f32 = 0.001;
pub const LIMITER_RELEASE_S: f32 = 0.1;
/// 音频整体延后量：补偿 WGC 采集/合成延迟，使声音与画面同步
pub const AUDIO_SYNC_DELAY_MS: f64 = 190.0;
