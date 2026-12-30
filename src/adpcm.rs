//! MSM6258 ADPCM。データは DMAC チャンネル 3 から 1 バイトずつもらう。

use serde::{Deserialize, Serialize};

const STEP_TAB: [i32; 49] = [
    16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230,
    253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552,
];
const INDEX_ADJ: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];

#[derive(Serialize, Deserialize)]
pub struct Adpcm {
    pub playing: bool,
    signal: i32,
    step: i32,
    data: Option<u8>,
    high: bool,
    cur: u8,
    /// 現在の出力レベル（12 ビット符号つき）
    pub out: i32,
    /// 4MHz（OPM の CT1 が 1）か 8MHz か
    pub clock_4m: bool,
    /// 倍速改造。CT1 が 1 のとき、4MHz ではなく 16MHz で動く（最高 31.25kHz）
    #[serde(skip)]
    pub double: bool,
    /// PPI ポート C の bit3-2
    pub rate_sel: u8,
    /// PPI ポート C の bit1-0（1 で消音）。bit0 = 左、bit1 = 右。
    pub pan: u8,
    pub event_at: u64,
    /// 録音中。入力につながるものは無いので、無音のデータを周期どおりに渡す
    #[serde(skip)]
    recording: bool,
    /// 録音したデータ（2 サンプル分の 1 バイト）が引き取られるのを待っている
    #[serde(skip)]
    rec_ready: bool,
    /// 再生を始めたときに、出力がひととびに変わった量。音を作る側が受け取り、なだらかにつなぐ
    #[serde(skip)]
    jump: i32,
}

impl Adpcm {
    pub(crate) fn volatile(&self) -> (bool, bool, i32) {
        (self.recording, self.rec_ready, self.jump)
    }
    pub(crate) fn set_volatile(&mut self, v: (bool, bool, i32)) {
        (self.recording, self.rec_ready, self.jump) = v;
    }

    pub fn new() -> Self {
        Adpcm {
            playing: false,
            signal: 0,
            step: 0,
            data: None,
            high: false,
            cur: 0,
            out: 0,
            clock_4m: false,
            double: false,
            rate_sel: 0,
            pan: 0,
            event_at: u64::MAX,
            recording: false,
            rec_ready: false,
            jump: 0,
        }
    }

    pub fn reset(&mut self) {
        self.recording = false;
        self.rec_ready = false;
        self.playing = false;
        self.signal = 0;
        self.step = 0;
        self.data = None;
        self.high = false;
        self.out = 0;
        self.event_at = u64::MAX;
    }

    /// 1 サンプル（4 ビット）の時間
    pub fn sample_ns(&self) -> u64 {
        let div: u64 = match self.rate_sel & 3 {
            0 => 1024,
            1 => 768,
            _ => 512,
        };
        let clk: u64 = match (self.clock_4m, self.double) {
            (false, _) => 8_000_000,
            (true, false) => 4_000_000,
            (true, true) => 16_000_000,
        };
        div * 1_000_000_000 / clk
    }

    pub fn read_status(&self) -> u8 {
        // D7 は再生中に 0（X68000 テクニカルデータブック p.115：0 = PLAY 中）。D6 はいつも 1
        if self.playing {
            0x40
        } else {
            0xC0
        }
    }

    pub fn write_command(&mut self, v: u8, now: u64) {
        if v & 1 != 0 {
            self.playing = false;
            self.recording = false;
            self.rec_ready = false;
            self.event_at = u64::MAX;
        } else if v & 4 != 0 {
            // 録音の開始（データブック p.115、Inside X68000 p.293）
            if !self.playing && !self.recording {
                self.recording = true;
                self.rec_ready = false;
                self.event_at = now + 2 * self.sample_ns();
            }
        } else if v & 2 != 0 {
            if !self.playing {
                self.recording = false;
                self.playing = true;
                // 前の音の終わりの高さから 0 へとぶ。そのままだと「プチッ」と鳴る
                self.jump += self.out;
                self.out = 0;
                self.signal = 0;
                self.step = 0;
                self.high = false;
                self.data = None;
                self.event_at = now + self.sample_ns();
            }
        }
    }

    /// 前に呼んでからいままでに、再生の始まりで出力がとんだ量
    pub fn take_jump(&mut self) -> i32 {
        std::mem::take(&mut self.jump)
    }

    pub fn write_data(&mut self, v: u8) {
        self.data = Some(v);
    }

    /// バイトの切れ目で、次のデータが必要か
    pub fn wants_data(&self) -> bool {
        self.playing && !self.high && self.data.is_none()
    }

    /// 録音したデータがたまっているか
    pub fn has_data(&self) -> bool {
        self.recording && self.rec_ready
    }

    /// $E92003 の読み出し（録音データ）。無音は +0 と -0 の繰り返し
    pub fn read_data(&mut self) -> u8 {
        if !self.recording {
            return 0xFF;
        }
        self.rec_ready = false;
        0x80
    }

    fn decode(&mut self, n: u8) {
        let st = STEP_TAB[self.step as usize];
        let mut diff = st >> 3;
        if n & 1 != 0 {
            diff += st >> 2;
        }
        if n & 2 != 0 {
            diff += st >> 1;
        }
        if n & 4 != 0 {
            diff += st;
        }
        if n & 8 != 0 {
            self.signal -= diff;
        } else {
            self.signal += diff;
        }
        self.signal = self.signal.clamp(-2048, 2047);
        self.step = (self.step + INDEX_ADJ[(n & 7) as usize]).clamp(0, 48);
        self.out = self.signal;
    }

    /// サンプル周期ごとに呼ぶ。`wants_data` で DMA 要求を済ませたあとに呼ぶこと。
    pub fn clock(&mut self, now: u64) {
        if self.recording {
            self.rec_ready = true;
            self.event_at = now + 2 * self.sample_ns();
            return;
        }
        if !self.playing {
            self.event_at = u64::MAX;
            return;
        }
        if !self.high {
            if let Some(b) = self.data.take() {
                self.cur = b;
                self.decode(b & 15);
                self.high = true;
            }
        } else {
            let n = self.cur >> 4;
            self.decode(n);
            self.high = false;
        }
        self.event_at = now + self.sample_ns();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_speed_mod() {
        let mut a = Adpcm::new();
        a.rate_sel = 2;
        let mut ns = |ct1: bool, double: bool| {
            (a.clock_4m, a.double) = (ct1, double);
            a.sample_ns()
        };
        // 15.625kHz、7.8125kHz、改造機の 31.25kHz
        assert_eq!([ns(false, false), ns(true, false), ns(false, true), ns(true, true)], [64_000, 128_000, 64_000, 32_000]);
    }

    #[test]
    fn restart_reports_jump() {
        let mut a = Adpcm::new();
        a.write_command(2, 0);
        assert_eq!(a.take_jump(), 0);
        for _ in 0..8 {
            a.write_data(0x77);
            a.clock(0);
            a.clock(0);
        }
        let end = a.out;
        assert!(end > 100);
        a.write_command(1, 0);
        assert_eq!((a.out, a.take_jump()), (end, 0)); // 止めただけでは、とばない
        a.write_command(2, 0);
        assert_eq!((a.out, a.take_jump(), a.take_jump()), (0, end, 0));
    }
}
