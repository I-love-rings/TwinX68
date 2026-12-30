//! 本体の音（62.5kHz、ステレオ）を、別の標本化周波数に変える。
//!
//! 標準は、軽いローパスと直線補間。高品質は、カイザー窓を掛けた sinc 関数の補間。

/// 本体の音の標本化周波数
pub const IN_RATE: f64 = 62_500.0;

/// 高品質で、1 つの値を求めるのに使う入力の数
const TAPS: usize = 64;
/// 係数の表の細かさ（入力 1 つの間を分ける数）。間は直線でつなぐ。
const PHASES: usize = 256;
/// 窓の形。大きいほど、折り返しがよく消える（8.0 で約 -80dB）
const BETA: f64 = 8.0;

pub struct Resampler {
    pos: f64,
    // 標準
    prev: [f32; 2],
    lp1: [f32; 2],
    lp2: [f32; 2],
    // 高品質：直前の入力（同じ内容を 2 回並べて、続きで読めるようにする）と、係数の表
    hist: Vec<[f32; 2]>,
    at: usize,
    table: Vec<[f32; TAPS]>,
    table_fc: f64,
}

impl Default for Resampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Resampler {
    pub fn new() -> Self {
        Resampler {
            pos: 0.0,
            prev: [0.0; 2],
            lp1: [0.0; 2],
            lp2: [0.0; 2],
            hist: vec![[0.0; 2]; TAPS * 2],
            at: 0,
            table: Vec::new(),
            table_fc: 0.0,
        }
    }

    /// `input`（左右の順）を変えて、1 組ずつ `out` に渡す。値の大きさは入力と同じ。
    ///
    /// `speed` は鳴らす速さ（2.0 なら半分の長さ）、`adj` はたまり具合に合わせるためのわずかな増減（1.0 の前後）。
    pub fn push(&mut self, input: &[i16], out_rate: f64, speed: f64, adj: f64, hq: bool, mut out: impl FnMut([f32; 2])) {
        let step = IN_RATE / out_rate * adj * speed;
        // 標準：折り返しを抑えるための軽いローパス（出力の 0.42 倍あたり）
        let fc = (out_rate * 0.42).min(20_000.0);
        let a = (1.0 - (-2.0 * std::f64::consts::PI * fc / IN_RATE).exp()) as f32;
        if hq {
            self.prepare((out_rate / speed.max(1.0) * 0.5).min(29_000.0));
        }
        for s in input.chunks_exact(2) {
            let cur = [s[0] as f32, s[1] as f32];
            // どちらの方式の続きも持っておき、途中で切り替えても音が飛ばないようにする
            for c in 0..2 {
                self.lp1[c] += (cur[c] - self.lp1[c]) * a;
                self.lp2[c] += (self.lp1[c] - self.lp2[c]) * a;
            }
            self.hist[self.at] = cur;
            self.hist[self.at + TAPS] = cur;
            self.at = (self.at + 1) % TAPS;
            while self.pos < 1.0 {
                out(if hq {
                    self.sinc()
                } else {
                    let t = self.pos as f32;
                    [self.prev[0] + (self.lp2[0] - self.prev[0]) * t, self.prev[1] + (self.lp2[1] - self.prev[1]) * t]
                });
                self.pos += step;
            }
            self.pos -= 1.0;
            self.prev = self.lp2;
        }
    }

    fn sinc(&self) -> [f32; 2] {
        let p = self.pos * PHASES as f64;
        let i = (p as usize).min(PHASES - 1);
        let t = (p - i as f64) as f32;
        let (k0, k1) = (&self.table[i], &self.table[i + 1]);
        let mut v = [0.0f32; 2];
        for ((x, a), b) in self.hist[self.at..self.at + TAPS].iter().zip(k0).zip(k1) {
            let k = a + (b - a) * t;
            v[0] += x[0] * k;
            v[1] += x[1] * k;
        }
        v
    }

    /// 高いほうを `fc`（Hz）で切る係数の表を作る。前と同じなら何もしない。
    fn prepare(&mut self, fc: f64) {
        if self.table_fc == fc {
            return;
        }
        self.table_fc = fc;
        let w = 2.0 * fc / IN_RATE;
        let half = TAPS as f64 / 2.0;
        self.table = (0..=PHASES)
            .map(|p| {
                let mut k = [0.0f64; TAPS];
                for (j, k) in k.iter_mut().enumerate() {
                    let x = j as f64 - (half - 1.0) - p as f64 / PHASES as f64;
                    let y = std::f64::consts::PI * x * w;
                    let s = if y.abs() < 1e-9 { 1.0 } else { y.sin() / y };
                    *k = s * bessel_i0(BETA * (1.0 - (x / half).powi(2)).max(0.0).sqrt());
                }
                // 一定の値がそのままの大きさで出るようにそろえる
                let sum: f64 = k.iter().sum();
                k.map(|v| (v / sum) as f32)
            })
            .collect();
    }
}

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term) = (1.0, 1.0);
    for n in 1..40 {
        term *= (x / 2.0 / n as f64).powi(2);
        sum += term;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    /// `freq` の音を変換して、出てきた音のうち `look` の高さの大きさを dB で返す（元の大きさが 0dB）
    fn level(freq: f64, look: f64, out_rate: f64, hq: bool) -> f64 {
        let src: Vec<i16> = (0..62_500).flat_map(|i| [((i as f64 * freq * TAU / IN_RATE).sin() * 20000.0).round() as i16; 2]).collect();
        let mut r = Resampler::new();
        let mut o = Vec::new();
        for part in src.chunks(250) {
            r.push(part, out_rate, 1.0, 1.0, hq, |v| o.push(v[0] as f64));
        }
        let o = &o[1000..o.len() - 1000];
        let (mut re, mut im, mut ws) = (0.0, 0.0, 0.0);
        for (i, v) in o.iter().enumerate() {
            let w = 0.5 - 0.5 * (TAU * i as f64 / o.len() as f64).cos();
            let p = TAU * look * i as f64 / out_rate;
            re += v * w * p.cos();
            im += v * w * p.sin();
            ws += w;
        }
        20.0 * ((re * re + im * im).sqrt() * 2.0 / ws / 20000.0).max(1e-9).log10()
    }

    #[test]
    fn hq_is_flat_and_clean() {
        for rate in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
            for f in [100.0, 1_000.0, 10_000.0, 15_000.0, 18_000.0] {
                let l = level(f, f, rate, true);
                assert!(l.abs() < 0.1, "{} {} {}", rate, f, l);
            }
        }
        // 折り返し：30kHz の音は、48kHz では 18kHz に、44.1kHz では 14.1kHz に化ける
        for rate in [44_100.0, 48_000.0] {
            let l = level(30_000.0, rate - 30_000.0, rate, true);
            assert!(l < -70.0, "{} {}", rate, l);
        }
    }

    /// 出てくる数と、早送りのとき・途中で切り替えたときに値が飛ばないこと
    #[test]
    fn count_and_switch() {
        for (rate, speed) in [(48_000.0, 1.0), (44_100.0, 2.0), (48_000.0, 16.0), (48_000.0, 0.5)] {
            for hq in [false, true] {
                let mut n = 0;
                Resampler::new().push(&vec![1000; 125_000], rate, speed, 1.0, hq, |_| n += 1);
                assert!((n as f64 - rate / speed).abs() <= 1.0, "{} {} {}", rate, speed, n);
            }
        }
        let src: Vec<i16> = (0..62_500).flat_map(|i| [((i as f64 * 200.0 * TAU / IN_RATE).sin() * 20000.0) as i16; 2]).collect();
        let mut r = Resampler::new();
        let (mut last, mut max) = (0.0f32, 0.0f32);
        for (i, part) in src.chunks(250).enumerate() {
            r.push(part, 48_000.0, 1.0, 1.0, i / 7 % 2 == 1, |v| {
                max = max.max((v[0] - last).abs());
                last = v[0];
            });
        }
        // 200Hz の傾きの最大は 1 つあたり約 524。切り替えのずれ（30 数個分の遅れ）は最大でも 1 万台で、振り切れたり 0 に落ちたりしない
        assert!(max < 17_000.0, "{}", max);
    }
}
