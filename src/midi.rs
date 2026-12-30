//! MIDI ボード（CZ-6BM1 相当）。YM3802 MCS。
//! 送信データは `out` にたまり、フロントエンドがホストの MIDI 出力へ流す。

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// 1 バイトの送信時間（31250bps、10 ビット）
const TX_BYTE_NS: u32 = 320_000;
/// タイマの 1 カウント
const TIMER_UNIT_NS: u64 = 8_000;
/// 受信 FIFO の大きさ
const RX_FIFO: usize = 128;
/// 受信の線で待たせておける量（大きなエクスクルーシブでも入る）
const LINE_MAX: usize = 1 << 20;
/// 何も届かないまま、これだけたつとオフライン
const OFFLINE_NS: u32 = 327_680_000;

#[derive(Serialize, Deserialize)]
pub struct Midi {
    pub enabled: bool,
    pub irq: bool,
    /// ホストへ送るバイト列（ステートには入れない）
    #[serde(skip)]
    pub out: Vec<u8>,
    rgr: u8,
    ior: u8,
    imr: u8,
    ier: u8,
    isr: u8,
    reg: [[u8; 4]; 10],
    // 送信 FIFO（中身はすでに out へ出してあり、ここは残り時間の勘定だけ）
    tx_count: u32,
    tx_acc: u32,
    rx: VecDeque<u8>,
    /// 線の上にあって、まだ受け取っていないデータ（1 バイトに 320 マイクロ秒かかる）。ここから下はステートに入れない
    #[serde(skip)]
    line: VecDeque<u8>,
    #[serde(skip)]
    rx_acc: u32,
    /// 何も届いていない時間
    #[serde(skip)]
    rx_idle: u32,
    /// 受信ステータスの、あふれた印（ビット 6）とオフラインの印（ビット 2）
    #[serde(skip)]
    rx_flags: u8,
    /// リアルタイムメッセージ（$F8〜$FD）の FIFO（4 個）
    #[serde(skip)]
    rt: VecDeque<u8>,
    /// アドレスハンタの段階（0 = 通す、1 = メーカー ID 待ち、2 = デバイス ID 待ち、3 = 自分宛てでないので捨てる）
    #[serde(skip)]
    hunt: u8,
    // 汎用タイマ
    gtr: u32,
    gt_acc: u64,
    // MIDI クロックタイマとクリックカウンタ
    mtr: u32,
    mt_acc: u64,
    click: u32,
    /// 再生カウンタ（MIDI クロックで減り、負になると割り込む）と、その端数。ステートでは本体の後ろに別に書く
    #[serde(skip, default = "play_stopped")]
    play: i32,
    #[serde(skip)]
    play_acc: u64,
}

/// 再生カウンタの下限。ここで止まる
const PLAY_MIN: i32 = -0x8000;

fn play_stopped() -> i32 {
    PLAY_MIN
}

impl Midi {
    pub fn new(enabled: bool) -> Self {
        Midi {
            enabled,
            irq: false,
            out: Vec::new(),
            rgr: 0,
            ior: 0,
            imr: 0,
            ier: 0,
            isr: 0,
            reg: [[0; 4]; 10],
            tx_count: 0,
            tx_acc: 0,
            rx: VecDeque::new(),
            line: VecDeque::new(),
            rx_acc: 0,
            rx_idle: 0,
            rx_flags: 0,
            rt: VecDeque::new(),
            hunt: 0,
            gtr: 0,
            gt_acc: 0,
            mtr: 0,
            mt_acc: 0,
            click: 0,
            play: PLAY_MIN,
            play_acc: 0,
        }
    }

    pub fn reset(&mut self) {
        let en = self.enabled;
        let out = std::mem::take(&mut self.out);
        *self = Midi::new(en);
        self.out = out;
        if en {
            // 鳴りっぱなしを止める
            for ch in 0..16u8 {
                self.out.extend_from_slice(&[0xB0 | ch, 123, 0, 0xB0 | ch, 121, 0]);
            }
        }
    }

    /// ホストの MIDI 入力から届いたデータ
    pub fn push_input(&mut self, data: &[u8]) {
        if self.enabled && self.line.len() + data.len() <= LINE_MAX {
            self.line.extend(data);
        }
    }

    /// 受信を進める。データは 31250bps の速さで 1 バイトずつ届く。
    #[inline]
    fn tick_rx(&mut self, ns: u32) {
        let on = self.reg[3][1] & 1 != 0;
        if self.line.is_empty() {
            self.rx_acc = 0;
            if on {
                self.rx_idle += ns;
                if self.rx_idle >= OFFLINE_NS {
                    self.rx_idle = 0;
                    self.rx_flags |= 0x04;
                    if self.imr & 4 == 0 {
                        self.raise(4);
                    }
                }
            }
            return;
        }
        self.rx_acc += ns;
        while self.rx_acc >= TX_BYTE_NS {
            let Some(b) = self.line.pop_front() else {
                break;
            };
            self.rx_acc = if self.line.is_empty() { 0 } else { self.rx_acc - TX_BYTE_NS };
            if on {
                self.receive(b);
            }
        }
    }

    /// 1 バイト受け取る
    fn receive(&mut self, b: u8) {
        self.rx_idle = 0;
        let rcr = self.reg[3][1];
        // リアルタイムメッセージは、R14 のビット 3 で専用の FIFO にも入る
        if (0xF8..=0xFD).contains(&b) && self.reg[1][0] & 8 != 0 {
            if self.rt.len() == 4 {
                self.rt.pop_front();
            }
            self.rt.push_back(b);
            if b == 0xF8 {
                self.clock();
            }
            self.check_rt();
        }
        // MIDI クロックのフィルタ
        if b == 0xF8 && rcr & 0x10 != 0 {
            return;
        }
        // アドレスハンタ：エクスクルーシブのうち、R26・R27 のメーカー ID・デバイス ID と違うものを捨てる
        if rcr & 2 == 0 {
            self.hunt = 0;
        } else if b == 0xF0 {
            self.hunt = 1;
        } else if (0x80..0xF8).contains(&b) {
            // 終わり（$F7）か、途中で別のメッセージが来た
            let skip = b == 0xF7 && self.hunt == 3;
            self.hunt = 0;
            if skip {
                return;
            }
        } else if b < 0x80 {
            let (maker, dev) = (self.reg[2][2], self.reg[2][3]);
            self.hunt = match self.hunt {
                1 if b != maker & 0x7F => 3,
                1 if maker & 0x80 != 0 => 2,
                2 if b != dev & 0x7F => 3,
                3 => 3,
                _ => 0,
            };
            if self.hunt == 3 {
                return;
            }
        }
        if self.rx.len() >= RX_FIFO {
            self.rx_flags |= 0x40;
            self.rx.pop_front();
        }
        self.rx.push_back(b);
        self.raise(5);
    }

    /// MIDI クロック 1 個。クリックカウンタが 0 になったら割り込み。
    fn clock(&mut self) {
        let reload = (self.reg[6][3] & 0x7F) as u32;
        if self.click <= 1 {
            self.click = reload.max(1);
            self.raise(1);
        } else {
            self.click -= 1;
        }
    }

    /// リアルタイムメッセージの割り込み。先頭のデータの種類で決まる（$F8 は R05 のビット 3 が 1 なら 1 番、$F9〜$FD は 0 番）
    fn check_rt(&mut self) {
        let head = self.rt.front().copied().unwrap_or(0);
        self.isr &= !1;
        if self.imr & 8 != 0 {
            self.isr &= !2;
            if head == 0xF8 {
                self.raise(1);
            }
        }
        if head >= 0xF9 {
            self.raise(0);
        }
        self.update_irq();
    }

    fn raise(&mut self, n: u8) {
        let bit = 1u8 << n;
        if self.ier & bit != 0 {
            self.isr |= bit;
            self.irq = true;
        }
    }

    fn update_irq(&mut self) {
        self.irq = self.isr & self.ier != 0;
    }

    fn vector(&self) -> u8 {
        let p = self.isr & self.ier;
        let n = if p == 0 { 8 } else { 7 - p.leading_zeros() as u8 };
        (self.ior & 0xE0) | (n << 1)
    }

    pub fn ack(&mut self) -> u8 {
        self.vector()
    }

    #[inline]
    pub fn tick(&mut self, ns: u32) {
        // 汎用タイマは 14 ビットのダウンカウンタで、値が 0 のままでも一周（16384 単位）ごとに割り込む。
        // スーパー上海 ドラゴンズアイは、値を入れないまま割り込みを許可し、最初の割り込みの中でテンポを設定する。
        if self.gtr != 0 || self.ier & 0x80 != 0 {
            self.gt_acc += ns as u64;
            let p = (if self.gtr == 0 { 0x4000 } else { self.gtr as u64 }) * TIMER_UNIT_NS;
            if self.gt_acc >= p {
                self.gt_acc -= p;
                self.raise(7);
            }
        }
        if self.mtr != 0 {
            self.mt_acc += ns as u64;
            let p = self.mtr as u64 * TIMER_UNIT_NS;
            if self.mt_acc >= p {
                self.mt_acc -= p;
                self.clock();
            }
        }
        self.tick_play(ns);
        self.tick_rx(ns);
        if self.tx_count != 0 {
            self.tx_acc += ns;
            while self.tx_acc >= TX_BYTE_NS && self.tx_count != 0 {
                self.tx_acc -= TX_BYTE_NS;
                self.tx_count -= 1;
                if self.tx_count == 0 {
                    self.tx_acc = 0;
                    self.raise(6);
                }
            }
        }
    }

    /// 再生カウンタを進める。MIDI クロックを R75 の下位 4 ビット（補間）で細かく割った周期ごとに 1 減る。
    /// 負のあいだは、R06 のビット 2 と R05 のビット 1 で許していれば、割り込みを出し続ける
    /// （止めるには、R76・R77 の値を足して 0 以上に戻し、R03 で要求を消す）。
    #[inline]
    fn tick_play(&mut self, ns: u32) {
        // 使っていないあいだは数えない
        if self.play == PLAY_MIN && self.ier & 4 == 0 {
            return;
        }
        let mtr = if self.mtr == 0 { 0x4000 } else { self.mtr as u64 };
        let p = mtr * TIMER_UNIT_NS;
        self.play_acc += ns as u64 * (self.reg[7][1] & 15).max(1) as u64;
        while self.play_acc >= p {
            self.play_acc -= p;
            self.play = (self.play - 1).max(PLAY_MIN);
            if self.play < 0 && self.imr & 2 != 0 {
                self.raise(2);
            }
        }
    }

    pub(crate) fn play_state(&self) -> (i32, u64) {
        (self.play, self.play_acc)
    }

    pub(crate) fn set_play_state(&mut self, (play, acc): (i32, u64)) {
        self.play = play.clamp(PLAY_MIN, 0x7FFF);
        self.play_acc = acc;
    }

    pub fn read(&mut self, addr: u32) -> u8 {
        if addr & 1 == 0 {
            return 0xFF;
        }
        let r = (addr >> 1) & 7;
        match r {
            0 => self.vector(),
            1 => self.rgr,
            2 => self.isr,
            3 => 0,
            _ => {
                let i = (r - 4) as usize;
                match (self.rgr & 15, i) {
                    // R16 リアルタイムメッセージの FIFO の先頭
                    (1, 2) => self.rt.front().copied().unwrap_or(0),
                    // R34 受信ステータス。bit7 = データあり、bit6 = あふれた、bit2 = オフライン、bit1 = アドレスハンタが入
                    (3, 0) => {
                        (!self.rx.is_empty() as u8) << 7 | self.rx_flags | self.reg[3][1] & 2
                    }
                    // R36 受信データ
                    (3, 2) => {
                        let v = self.rx.pop_front().unwrap_or(0);
                        if self.rx.is_empty() {
                            self.isr &= !0x20;
                            self.update_irq();
                        }
                        v
                    }
                    // R54 送信ステータス。bit7 = FIFO が空、bit6 = 書き込める、bit0 = 送信中。
                    (5, 0) => {
                        let mut v = 0;
                        if self.tx_count == 0 {
                            v |= 0x80 | 0x04;
                        } else {
                            v |= 0x01;
                        }
                        if self.tx_count < 16 {
                            v |= 0x40;
                        }
                        v
                    }
                    // R97 外部入力
                    (9, 3) => 0xFF,
                    _ => 0,
                }
            }
        }
    }

    pub fn write(&mut self, addr: u32, val: u8) {
        if addr & 1 == 0 {
            return;
        }
        let r = (addr >> 1) & 7;
        match r {
            0 | 2 => {}
            1 => {
                if val & 0x80 != 0 {
                    let en = self.enabled;
                    let (out, line) = (std::mem::take(&mut self.out), std::mem::take(&mut self.line));
                    *self = Midi::new(en);
                    (self.out, self.line) = (out, line);
                }
                self.rgr = val & 0x0F;
            }
            3 => {
                self.isr &= !val;
                self.update_irq();
            }
            _ => {
                let g = (self.rgr & 15) as usize;
                let i = (r - 4) as usize;
                if g < 10 {
                    self.reg[g][i] = val;
                }
                match (g, i) {
                    (0, 0) => self.ior = val,
                    (0, 1) => self.imr = val,
                    (0, 2) => {
                        // 許す前から届いていたデータがあれば、すぐ割り込む
                        let rx = val & !self.ier & 0x20 != 0 && !self.rx.is_empty();
                        self.ier = val;
                        self.isr &= val;
                        self.update_irq();
                        if rx {
                            self.raise(5);
                        }
                    }
                    // R17 ビット 0 で、リアルタイムメッセージの FIFO を 1 つ進める
                    (1, 3) => {
                        if val & 1 != 0 && self.rt.pop_front().is_some() {
                            self.check_rt();
                        }
                    }
                    // R35 受信制御。bit7 でバッファをクリア、bit6・bit2 であふれた印・オフラインの印を消す。
                    (3, 1) => {
                        self.rx_flags &= !(val & 0x44);
                        if val & 4 != 0 && self.imr & 4 == 0 {
                            self.isr &= !0x10;
                            self.update_irq();
                        }
                        if val & 0x80 != 0 {
                            self.rx.clear();
                            if !self.rt.is_empty() {
                                self.rt.clear();
                                self.check_rt();
                            }
                            self.isr &= !0x20;
                            self.update_irq();
                        }
                    }
                    // R55 送信制御。bit7 で FIFO をクリア。
                    (5, 1) => {
                        if val & 0x80 != 0 {
                            self.tx_count = 0;
                            self.tx_acc = 0;
                        }
                    }
                    // R56 送信データ
                    (5, 2) => {
                        if self.out.len() < 65536 {
                            self.out.push(val);
                        }
                        self.tx_count = (self.tx_count + 1).min(16);
                    }
                    // R67 クリックカウンタの値
                    (6, 3) => self.click = (val & 0x7F) as u32,
                    // R75 補間と再生カウンタ。ビット 4 で 0 に戻し、ビット 5 で R76・R77 の値（15 ビット）を足す
                    (7, 1) => {
                        if val & 0x10 != 0 {
                            self.play = 0;
                        }
                        if val & 0x20 != 0 {
                            let add = ((self.reg[7][3] & 0x7F) as i32) << 8 | self.reg[7][2] as i32;
                            self.play = (self.play + add).min(0x7FFF);
                        }
                    }
                    // R84/R85 汎用タイマ
                    (8, 0) | (8, 1) => {
                        self.gtr = (((self.reg[8][1] & 0x3F) as u32) << 8) | self.reg[8][0] as u32;
                        if i == 1 && val & 0x80 != 0 {
                            self.gt_acc = 0;
                        }
                    }
                    // R86/R87 MIDI クロックタイマ
                    (8, 2) | (8, 3) => {
                        self.mtr = (((self.reg[8][3] & 0x3F) as u32) << 8) | self.reg[8][2] as u32;
                        if i == 3 && val & 0x80 != 0 {
                            self.mt_acc = 0;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(m: &mut Midi, r: u8, v: u8) {
        m.write(0xEAFA03, r >> 4 & 15);
        m.write(0xEAFA01 + (r as u32 & 15) * 2, v);
    }
    /// 割り込みが出るまでの時間（マイクロ秒）。出なければ None
    fn wait(m: &mut Midi) -> Option<u32> {
        (1..=50_000).find(|_| {
            m.tick(1000);
            m.irq
        })
    }

    fn get(m: &mut Midi, r: u8) -> u8 {
        m.write(0xEAFA03, r >> 4 & 15);
        m.read(0xEAFA01 + (r as u32 & 15) * 2)
    }

    /// 受信：31250bps で 1 バイトずつ届き、読み終えると割り込みが下りる
    #[test]
    fn receive_bytes() {
        let mut m = Midi::new(true);
        put(&mut m, 0x04, 0x40);
        m.push_input(&[0x90]);
        m.tick(400_000);
        assert_eq!(get(&mut m, 0x34), 0, "受信を許すまでは捨てる");
        put(&mut m, 0x35, 0x01);
        m.push_input(&[0x90, 0x3C, 0x40]);
        m.tick(300_000);
        assert_eq!(get(&mut m, 0x34), 0);
        m.tick(20_000);
        assert_eq!(get(&mut m, 0x34), 0x80);
        assert!(!m.irq);
        put(&mut m, 0x06, 0x20);
        assert!(m.irq, "許す前に届いた分でも割り込む");
        assert_eq!(m.ack(), 0x4A);
        assert_eq!(get(&mut m, 0x36), 0x90);
        assert!(!m.irq);
        m.tick(320_000);
        assert!(m.irq);
        m.tick(320_000);
        assert_eq!(get(&mut m, 0x36), 0x3C);
        assert!(m.irq);
        assert_eq!(get(&mut m, 0x36), 0x40);
        assert!(!m.irq);
        // あふれると古いものから消え、印が立つ
        m.push_input(&[7; 130]);
        m.tick(130 * TX_BYTE_NS);
        assert_eq!(get(&mut m, 0x34), 0xC0);
        put(&mut m, 0x35, 0xC1);
        assert_eq!(get(&mut m, 0x34), 0);
        // 何も届かないとオフライン
        put(&mut m, 0x06, 0x10);
        m.tick(OFFLINE_NS - 1);
        assert!(!m.irq);
        m.tick(1);
        assert!(m.irq);
        assert_eq!(get(&mut m, 0x34), 4);
        put(&mut m, 0x35, 0x05);
        assert!(!m.irq);
    }

    /// リアルタイムメッセージ、MIDI クロックのフィルタ、アドレスハンタ
    #[test]
    fn receive_filters() {
        let mut m = Midi::new(true);
        let mut feed = |m: &mut Midi, d: &[u8]| {
            m.push_input(d);
            m.tick(d.len() as u32 * TX_BYTE_NS);
        };
        let all = |m: &mut Midi| {
            let mut v = vec![];
            while get(m, 0x34) & 0x80 != 0 {
                v.push(get(m, 0x36));
            }
            v
        };
        put(&mut m, 0x14, 0x08);
        put(&mut m, 0x05, 0x08);
        put(&mut m, 0x35, 0x11);
        put(&mut m, 0x06, 0x03);
        feed(&mut m, &[0xF8, 0xFA]);
        assert_eq!((get(&mut m, 0x16), m.ack() & 0x1F), (0xF8, 2));
        put(&mut m, 0x17, 1);
        assert_eq!((get(&mut m, 0x16), m.ack() & 0x1F), (0xFA, 0));
        put(&mut m, 0x17, 1);
        assert!(!m.irq);
        assert_eq!(all(&mut m), [0xFA], "クロックだけ取り除く");
        put(&mut m, 0x26, 0xC1);
        put(&mut m, 0x27, 0x10);
        put(&mut m, 0x35, 0x03);
        feed(&mut m, &[0xF0, 0x43, 0x10, 1, 0xF7, 0xF0, 0x41, 0x11, 2, 0xF7, 0x90, 60, 1, 0xF0, 0x41, 0x10, 3, 0xF7]);
        let v = all(&mut m);
        assert_eq!(v[v.len() - 8..], [0x90, 60, 1, 0xF0, 0x41, 0x10, 3, 0xF7]);
        assert!(!v.contains(&2) || !v.contains(&0x11));
    }

    #[test]
    fn playback_counter() {
        let mut m = Midi::new(true);
        put(&mut m, 0x04, 0x40);
        put(&mut m, 0x86, 100); // MIDI クロック 800 マイクロ秒
        put(&mut m, 0x87, 0);
        put(&mut m, 0x76, 5);
        put(&mut m, 0x77, 0);
        put(&mut m, 0x05, 2);
        put(&mut m, 0x75, 0x31); // 0 に戻してから 5 を足す。補間なし
        put(&mut m, 0x06, 4);
        assert_eq!(wait(&mut m), Some(4800)); // 5 → -1 で割り込む
        assert_eq!(m.ack(), 0x44); // ベクタ +4
        put(&mut m, 0x75, 0x24); // 5 を足して 4。周期は 4 分の 1
        m.write(0xEAFA07, 4);
        assert!(!m.irq);
        assert_eq!(wait(&mut m), Some(1000));
        m.write(0xEAFA07, 4);
        assert_eq!(wait(&mut m), Some(200)); // 負のあいだは出し続ける
        put(&mut m, 0x05, 0);
        m.write(0xEAFA07, 4);
        assert_eq!(wait(&mut m), None); // R05 で止めてある
    }
}
