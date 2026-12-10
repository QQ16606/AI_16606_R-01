// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 ZCQ_12088016606
// 系统声音（WASAPI loopback）实时采集，输出 s16le 立体声 PCM，
// 同时灌进两个 ffmpeg 的音频输入；没有声音时补静音，保证音轨时长与录制时长一致。

use std::io::Write;
use std::net::{Shutdown, TcpStream};
use std::ptr::null_mut;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::recorder::Inner;

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const BUFFERFLAGS_SILENT: u32 = 0x2;

struct Capture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    rate: u32,
    channels: u16,
    bits: u16,
    is_float: bool,
}

unsafe impl Send for Capture {}

use crate::config::{
    AUDIO_GAIN_DEFAULT, BBE_HIGH_GAIN_DB, BBE_HIGH_HZ, BBE_LOW_GAIN_DB, BBE_LOW_HZ,
    BBE_MID_GAIN_DB, BBE_MID_HZ, BBE_MID_Q, LIMITER_ATTACK_S, LIMITER_RATIO, LIMITER_RELEASE_S,
    LIMITER_THRESHOLD_DB,
};

/// RBJ 双二阶滤波器（转置直接 II 型），每声道独立状态。
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: [f32; 2],
    z2: [f32; 2],
}

impl Biquad {
    fn shelf(low: bool, hz: f32, gain_db: f32, rate: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w = std::f32::consts::TAU * hz / rate;
        let (sn, cs) = w.sin_cos();
        let alpha = sn * 0.5 * (2.0f32).sqrt(); // S = 1
        let (b0, b1, b2, a0, a1, a2) = if low {
            let sa = 2.0 * a.sqrt() * alpha;
            (
                a * ((a + 1.0) - (a - 1.0) * cs + sa),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cs),
                a * ((a + 1.0) - (a - 1.0) * cs - sa),
                (a + 1.0) + (a - 1.0) * cs + sa,
                -2.0 * ((a - 1.0) + (a + 1.0) * cs),
                (a + 1.0) + (a - 1.0) * cs - sa,
            )
        } else {
            let sa = 2.0 * a.sqrt() * alpha;
            (
                a * ((a + 1.0) + (a - 1.0) * cs + sa),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cs),
                a * ((a + 1.0) + (a - 1.0) * cs - sa),
                (a + 1.0) - (a - 1.0) * cs + sa,
                2.0 * ((a - 1.0) - (a + 1.0) * cs),
                (a + 1.0) - (a - 1.0) * cs - sa,
            )
        };
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            z1: [0.0; 2],
            z2: [0.0; 2],
        }
    }

    fn peak(hz: f32, gain_db: f32, q: f32, rate: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let w = std::f32::consts::TAU * hz / rate;
        let (sn, cs) = w.sin_cos();
        let alpha = sn / (2.0 * q);
        let a0 = 1.0 + alpha / a;
        Self {
            b0: (1.0 + alpha * a) / a0,
            b1: (-2.0 * cs) / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: (-2.0 * cs) / a0,
            a2: (1.0 - alpha / a) / a0,
            z1: [0.0; 2],
            z2: [0.0; 2],
        }
    }

    #[inline]
    fn process(&mut self, ch: usize, x: f32) -> f32 {
        let y = self.b0 * x + self.z1[ch];
        self.z1[ch] = self.b1 * x - self.a1 * y + self.z2[ch];
        self.z2[ch] = self.b2 * x - self.a2 * y;
        y
    }
}

/// 原版音频链：BBEE（低架 80Hz +2dB → 峰值 3kHz +2dB → 高架 5kHz +4dB）→ 增益 → 限幅器。
struct AudioDsp {
    bbe: bool,
    low: Biquad,
    mid: Biquad,
    high: Biquad,
    gain: f32,
    env: f32,
    attack: f32,
    release: f32,
    threshold: f32,
    ratio_exp: f32,
}

impl AudioDsp {
    fn new(rate: f32, bbe: bool, gain: f32) -> Self {
        Self {
            bbe,
            low: Biquad::shelf(true, BBE_LOW_HZ, BBE_LOW_GAIN_DB, rate),
            mid: Biquad::peak(BBE_MID_HZ, BBE_MID_GAIN_DB, BBE_MID_Q, rate),
            high: Biquad::shelf(false, BBE_HIGH_HZ, BBE_HIGH_GAIN_DB, rate),
            gain: if gain > 0.0 { gain } else { AUDIO_GAIN_DEFAULT },
            env: 1.0,
            attack: (-1.0 / (LIMITER_ATTACK_S * rate)).exp(),
            release: (-1.0 / (LIMITER_RELEASE_S * rate)).exp(),
            threshold: 10f32.powf(LIMITER_THRESHOLD_DB / 20.0),
            ratio_exp: 1.0 - 1.0 / LIMITER_RATIO,
        }
    }

    /// 处理交织立体声 f32 采样（原地）。
    fn process(&mut self, buf: &mut [f32]) {
        for frame in buf.chunks_exact_mut(2) {
            for (ch, sample) in frame.iter_mut().enumerate() {
                let mut x = *sample;
                if self.bbe {
                    x = self.low.process(ch, x);
                    x = self.mid.process(ch, x);
                    x = self.high.process(ch, x);
                }
                *sample = x * self.gain;
            }
            let peak = frame[0].abs().max(frame[1].abs());
            let target = if peak > self.threshold {
                (self.threshold / peak).powf(self.ratio_exp)
            } else {
                1.0
            };
            let coef = if target < self.env {
                self.attack
            } else {
                self.release
            };
            self.env = coef * self.env + (1.0 - coef) * target;
            frame[0] *= self.env;
            frame[1] *= self.env;
        }
    }
}

fn init_com() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn open_capture() -> anyhow::Result<Capture> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let fmt = client.GetMixFormat()?;
        if fmt.is_null() {
            anyhow::bail!("GetMixFormat 返回空指针");
        }
        let rate = (*fmt).nSamplesPerSec;
        let channels = (*fmt).nChannels;
        let bits = (*fmt).wBitsPerSample;
        let tag = (*fmt).wFormatTag;
        let is_float =
            tag == WAVE_FORMAT_IEEE_FLOAT || (tag == WAVE_FORMAT_EXTENSIBLE && bits == 32) || bits == 32;

        let init = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            10_000_000,
            0,
            fmt,
            None,
        );
        CoTaskMemFree(Some(fmt as *const _));
        init?;

        let capture: IAudioCaptureClient = client.GetService()?;
        Ok(Capture {
            client,
            capture,
            rate,
            channels,
            bits,
            is_float,
        })
    }
}

/// 探测系统回环音频是否可用；返回 (采样率, 声道数)。
pub fn probe() -> Option<(u32, u16)> {
    init_com();
    let cap = open_capture().ok()?;
    let info = (cap.rate, cap.channels);
    unsafe {
        let _ = cap.client.Stop();
    }
    Some(info)
}

/// 启动音频线程：等待 ffmpeg 连上音频端口后，把同一份 PCM 写入 A/B 两路。
pub fn spawn(
    inner: Arc<Inner>,
    rx_a: std::sync::mpsc::Receiver<TcpStream>,
    rx_b: Option<std::sync::mpsc::Receiver<TcpStream>>,
    bbe: bool,
    gain: f32,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("wasapi-loopback".into())
        .spawn(move || {
            let stream_a = match rx_a.recv_timeout(Duration::from_secs(20)) {
                Ok(s) => s,
                Err(_) => {
                    inner.log("等待 ffmpeg 音频连接超时");
                    return;
                }
            };
            let stream_b = rx_b.and_then(|rx| rx.recv_timeout(Duration::from_secs(20)).ok());

            init_com();
            let mut cap = match open_capture() {
                Ok(c) => c,
                Err(e) => {
                    inner.log(format!("音频初始化失败：{e}"));
                    let _ = stream_a.shutdown(Shutdown::Both);
                    if let Some(s) = &stream_b {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                    return;
                }
            };
            if let Err(e) = unsafe { cap.client.Start() } {
                inner.log(format!("音频启动失败：{e}"));
                let _ = stream_a.shutdown(Shutdown::Both);
                if let Some(s) = &stream_b {
                    let _ = s.shutdown(Shutdown::Both);
                }
                return;
            }

            let mut a = stream_a;
            let mut b = stream_b;
            let rate = cap.rate.max(8000);
            let channels = cap.channels.max(1) as usize;
            let mut out: Vec<u8> = Vec::with_capacity(rate as usize * 4);
            let mut fbuf: Vec<f32> = Vec::with_capacity(rate as usize * 2);
            let mut dsp = AudioDsp::new(rate as f32, bbe, gain);
            // 与视频共用同一个时间原点：视频第一帧的采集时刻。
            // 音频输入要等 ffmpeg 连接后才开始消费，连接前的那段空档用静音补齐，
            // 这样两条流的 0 时刻严格对齐。
            let base_ms = {
                let mut waited = 0u32;
                loop {
                    if let Some(v) = inner.video_origin_ms() {
                        break v;
                    }
                    if inner.stop.load(Ordering::Relaxed) || waited >= 3000 {
                        break inner.elapsed_ms();
                    }
                    thread::sleep(Duration::from_millis(5));
                    waited += 5;
                }
            };
            let mut emitted: u64 = 0; // 已写出的帧数（每帧 = 2 声道 s16）
            let mut last_packet = Instant::now();
            let pre_ms = ((inner.elapsed_ms() - base_ms).clamp(0.0, 5000.0))
                + crate::config::AUDIO_SYNC_DELAY_MS;
            if pre_ms > 0.0 {
                let need = (pre_ms / 1000.0 * rate as f64) as usize;
                if need > 0 {
                    out.resize(need * 4, 0);
                    if a.write_all(&out).is_err() {
                        return;
                    }
                    if let Some(s) = b.as_mut() {
                        if s.write_all(&out).is_err() {
                            b = None;
                        }
                    }
                    out.clear();
                    emitted = need as u64;
                }
                inner.log(format!("音频起点对齐：前置静音 {pre_ms:.0}ms"));
            }

            while !inner.stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(10));

                loop {
                    let packet = match unsafe { cap.capture.GetNextPacketSize() } {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    if packet == 0 {
                        break;
                    }
                    let mut data: *mut u8 = null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    let mut devpos = 0u64;
                    let mut qpc = 0u64;
                    let r = unsafe {
                        cap.capture
                            .GetBuffer(&mut data, &mut frames, &mut flags, Some(&mut devpos), Some(&mut qpc))
                    };
                    if r.is_err() || frames == 0 {
                        break;
                    }

                    let silent = flags & BUFFERFLAGS_SILENT != 0 || data.is_null();
                    fbuf.clear();
                    unsafe {
                        for i in 0..frames as usize {
                            for c in 0..2usize {
                                let v: f32 = if silent {
                                    0.0
                                } else {
                                    let sc = c.min(channels - 1);
                                    let idx = i * channels + sc;
                                    if cap.is_float {
                                        let off = idx * 4;
                                        f32::from_le_bytes([
                                            *data.add(off),
                                            *data.add(off + 1),
                                            *data.add(off + 2),
                                            *data.add(off + 3),
                                        ])
                                    } else if cap.bits == 16 {
                                        let off = idx * 2;
                                        i16::from_le_bytes([*data.add(off), *data.add(off + 1)]) as f32
                                            / 32768.0
                                    } else {
                                        0.0
                                    }
                                };
                                fbuf.push(v);
                            }
                        }
                    }
                    // BBEE 音效增强 + 增益 + 限幅（与原版 WebAudio 链路一致）
                    dsp.process(&mut fbuf);
                    out.clear();
                    for &v in &fbuf {
                        let s = (v * 32767.0).clamp(-32768.0, 32767.0) as i16;
                        out.extend_from_slice(&s.to_le_bytes());
                    }

                    unsafe {
                        let _ = cap.capture.ReleaseBuffer(frames);
                    }

                    if a.write_all(&out).is_err() {
                        return;
                    }
                    if let Some(s) = b.as_mut() {
                        if s.write_all(&out).is_err() {
                            b = None;
                        }
                    }
                    emitted += frames as u64;
                    last_packet = Instant::now();
                }

                // 设备暂时没有数据（系统无声）时才补静音；正常有包时严格按样本推进，
                // 避免在声音中间插入静音造成音画漂移。
                if last_packet.elapsed() >= Duration::from_millis(60) {
                    let elapsed_ms = (inner.elapsed_ms() - base_ms).max(0.0);
                    let target = (elapsed_ms / 1000.0 * rate as f64) as u64;
                    if emitted < target {
                        let need = ((target - emitted) as usize).min(rate as usize / 20);
                        if need > 0 {
                            out.clear();
                            out.resize(need * 4, 0);
                            if a.write_all(&out).is_err() {
                                return;
                            }
                            if let Some(s) = b.as_mut() {
                                if s.write_all(&out).is_err() {
                                    b = None;
                                }
                            }
                            emitted += need as u64;
                        }
                    }
                }
            }

            unsafe {
                let _ = cap.client.Stop();
            }
            let _ = a.flush();
            let _ = a.shutdown(Shutdown::Write);
            if let Some(s) = b.as_mut() {
                let _ = s.flush();
                let _ = s.shutdown(Shutdown::Write);
            }
        })
        .expect("spawn wasapi-loopback")
}
