//! 音声出力。エミュレータ側の 62.5kHz を、出力デバイスのレートへ変換して流す。

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

pub struct AudioShared {
    /// 出力デバイスのレートでのステレオ（L, R の順）
    pub buf: Mutex<VecDeque<f32>>,
    /// 出力デバイスのレート。0 ならデバイスなし。
    pub rate: AtomicU32,
    /// 全体の音量（f32 のビット列）
    pub volume: AtomicU32,
}

impl AudioShared {
    pub fn new() -> Arc<AudioShared> {
        Arc::new(AudioShared {
            buf: Mutex::new(VecDeque::new()),
            rate: AtomicU32::new(0),
            volume: AtomicU32::new(0.8f32.to_bits()),
        })
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.to_bits(), Ordering::Relaxed);
    }
}

/// ためておく量の目安（秒）
const TARGET_SEC: f64 = 0.06;

pub struct AudioOut {
    _stream: cpal::Stream,
}

struct Player {
    shared: Arc<AudioShared>,
    channels: usize,
    primed: bool,
    last: [f32; 2],
    target: usize,
}

impl Player {
    fn next(&mut self, q: &mut VecDeque<f32>) -> [f32; 2] {
        if !self.primed {
            if q.len() / 2 >= self.target {
                self.primed = true;
            } else {
                // たまるまでは無音（直前の値からなめらかに 0 へ）
                self.last[0] *= 0.99;
                self.last[1] *= 0.99;
                return self.last;
            }
        }
        match (q.pop_front(), q.pop_front()) {
            (Some(l), Some(r)) => {
                self.last = [l, r];
            }
            _ => {
                self.primed = false;
            }
        }
        self.last
    }

    fn fill<T: Copy>(&mut self, data: &mut [T], conv: impl Fn(f32) -> T) {
        let vol = f32::from_bits(self.shared.volume.load(Ordering::Relaxed));
        let shared = self.shared.clone();
        let mut q = match shared.buf.lock() {
            Ok(q) => q,
            Err(e) => e.into_inner(),
        };
        let ch = self.channels.max(1);
        for frame in data.chunks_mut(ch) {
            let s = self.next(&mut q);
            let l = (s[0] * vol).clamp(-1.0, 1.0);
            let r = (s[1] * vol).clamp(-1.0, 1.0);
            if ch == 1 {
                frame[0] = conv((l + r) * 0.5);
            } else {
                frame[0] = conv(l);
                frame[1] = conv(r);
                for x in frame.iter_mut().skip(2) {
                    *x = conv(0.0);
                }
            }
        }
    }
}

pub fn start(shared: Arc<AudioShared>) -> Option<AudioOut> {
    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let supported = device.default_output_config().ok()?;
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    let rate = config.sample_rate.0;
    let mut player = Player {
        shared: shared.clone(),
        channels: config.channels as usize,
        primed: false,
        last: [0.0; 2],
        target: (rate as f64 * TARGET_SEC) as usize,
    };
    let err = |_e: cpal::StreamError| {};
    let stream = match format {
        cpal::SampleFormat::F32 => device.build_output_stream(&config, move |d: &mut [f32], _: &cpal::OutputCallbackInfo| player.fill(d, |v| v), err, None),
        cpal::SampleFormat::I16 => {
            device.build_output_stream(&config, move |d: &mut [i16], _: &cpal::OutputCallbackInfo| player.fill(d, |v| (v * 32767.0) as i16), err, None)
        }
        cpal::SampleFormat::U16 => device.build_output_stream(
            &config,
            move |d: &mut [u16], _: &cpal::OutputCallbackInfo| player.fill(d, |v| ((v * 32767.0) as i32 + 32768) as u16),
            err,
            None,
        ),
        _ => return None,
    }
    .ok()?;
    stream.play().ok()?;
    shared.rate.store(rate, Ordering::Relaxed);
    Some(AudioOut { _stream: stream })
}

/// 62.5kHz → 出力レートの変換。たまり具合を見て、ごくわずかに速さを変える。
pub struct Resampler {
    conv: x68k::resample::Resampler,
}

impl Resampler {
    pub fn new() -> Self {
        Resampler { conv: x68k::resample::Resampler::new() }
    }

    /// `speed` は鳴らす速さ（1.0 が等速。2.0 なら半分の長さにして、高い音で鳴らす）。`hq` は高品質の変換を使うか
    pub fn push(&mut self, input: &[i16], shared: &AudioShared, speed: f64, hq: bool) {
        let rate = shared.rate.load(Ordering::Relaxed);
        if rate == 0 || input.is_empty() {
            return;
        }
        let out_rate = rate as f64;
        let mut q = match shared.buf.lock() {
            Ok(q) => q,
            Err(e) => e.into_inner(),
        };
        let target = out_rate * TARGET_SEC;
        let fill = (q.len() / 2) as f64;
        let adj = 1.0 + ((fill - target) / target).clamp(-1.0, 1.0) * 0.005;
        self.conv.push(input, out_rate, speed.clamp(0.1, 16.0), adj, hq, |v| {
            q.push_back(v[0] / 32768.0);
            q.push_back(v[1] / 32768.0);
        });
        // たまりすぎたら古いほうを捨てる
        let max = (target * 4.0) as usize * 2;
        if q.len() > max {
            let drop = (q.len() - (target * 2.0) as usize * 2) & !1;
            q.drain(..drop);
        }
    }

    pub fn clear(&mut self, shared: &AudioShared) {
        if let Ok(mut q) = shared.buf.lock() {
            q.clear();
        }
    }
}
