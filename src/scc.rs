//! Z8530 SCC。チャンネル B にマウスがつながっている。チャンネル A（RS-232C）は、ふだんは未接続扱い。
//! `rsmidi` を入れると、チャンネル A に MIDI アダプタ（RS-MIDI）がつながっているものとして、送信したバイトを `tx` にためる。

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Serialize, Deserialize)]
pub struct Scc {
    ptr: [u8; 2],
    wr: [[u8; 16]; 2],
    rx: [VecDeque<u8>; 2],
    pub irq: bool,
    mouse_dx: i32,
    mouse_dy: i32,
    mouse_btn: u8,
    /// 確認用。マウスのデータを送った回数
    #[serde(skip)]
    pub stat_latch: u32,
    /// RS-232C に MIDI アダプタがつながっている（RS-MIDI）
    #[serde(skip)]
    pub rsmidi: bool,
    /// RS-MIDI の、まだ受け取っていないデータ（ステートには入れない）
    #[serde(skip)]
    line_a: VecDeque<u8>,
    #[serde(skip)]
    rx_acc: u32,
    /// チャンネル A から送り終えたバイト。呼び出し側が MIDI 出力へ回す
    #[serde(skip)]
    pub tx: Vec<u8>,
    /// チャンネル A で送信中のバイトが出終わるまでの残り時間（ns）。0 なら送信バッファは空
    #[serde(skip)]
    tx_left: u32,
    /// チャンネル A の送信バッファ空の割り込み要求
    #[serde(skip)]
    tx_ip: bool,
}

const B: usize = 0;
const A: usize = 1;

/// 1 バイト（10 ビット）を 31250bps で送るのにかかる時間。ボーレートの設定は見ない（38400bps のアダプタでも大差ない）
const TX_NS: u32 = 320_000;

/// 受信割り込みの IUS（処理中の印）を置く場所。WR8 は送信データで、レジスタとしては覚えないので、
/// その枠を借りる（ステートの形を変えないため）。
const IUS_SLOT: usize = 8;

impl Scc {
    pub fn new() -> Self {
        Scc {
            ptr: [0; 2],
            wr: [[0; 16]; 2],
            rx: [VecDeque::new(), VecDeque::new()],
            irq: false,
            mouse_dx: 0,
            mouse_dy: 0,
            mouse_btn: 0,
            stat_latch: 0,
            rsmidi: false,
            line_a: VecDeque::new(),
            rx_acc: 0,
            tx: Vec::new(),
            tx_left: 0,
            tx_ip: false,
        }
    }

    pub fn reset(&mut self) {
        self.ptr = [0; 2];
        self.wr = [[0; 16]; 2];
        self.rx[0].clear();
        self.rx[1].clear();
        self.irq = false;
        self.tx_left = 0;
        self.tx_ip = false;
    }

    /// RS-MIDI の受信。線に載せておき、1 バイトずつの速さで受け取る
    pub fn push_input(&mut self, data: &[u8]) {
        if self.rsmidi && self.line_a.len() + data.len() <= 1 << 20 {
            self.line_a.extend(data);
        }
    }

    /// 線の上のデータを受け取る。受信 FIFO は 3 バイトで、読まれるまで次は待たせる
    fn tick_rx(&mut self, ns: u32) {
        if self.line_a.is_empty() {
            self.rx_acc = 0;
            return;
        }
        self.rx_acc = (self.rx_acc + ns).min(4 * TX_NS);
        while self.rx_acc >= TX_NS && self.rx[A].len() < 3 {
            let Some(b) = self.line_a.pop_front() else {
                break;
            };
            self.rx_acc = if self.line_a.is_empty() { 0 } else { self.rx_acc - TX_NS };
            // 受信を許していなければ捨てる
            if self.wr[A][3] & 1 != 0 {
                self.rx[A].push_back(b);
                self.update_irq();
            }
        }
    }

    /// 時間を進める。送信中のバイトが出終わったら、送信バッファ空の割り込みを要求する。
    pub fn tick(&mut self, ns: u32) {
        self.tick_rx(ns);
        if self.tx_left == 0 {
            return;
        }
        self.tx_left = self.tx_left.saturating_sub(ns);
        if self.tx_left == 0 {
            self.tx_ip = true;
            self.update_irq();
        }
    }

    /// チャンネル A の送信データ
    fn send_a(&mut self, val: u8) {
        self.tx_ip = false;
        // 何もつないでいないときは、送信が終わったことにしない（割り込みを出すと、XIX! が起動の途中で止まる）
        if self.rsmidi && self.wr[A][5] & 0x08 != 0 {
            self.tx.push(val);
            self.tx_left = TX_NS;
        }
        self.update_irq();
    }

    fn tx_pending(&self) -> bool {
        self.tx_ip && self.wr[A][1] & 0x02 != 0 && self.wr[A][9] & 0x08 != 0
    }

    /// 確認用。マウス側（チャンネル B）の設定と状態
    pub fn debug(&self) -> String {
        format!("latch={} B:wr1={:02X} wr3={:02X} wr5={:02X} wr9={:02X} rx={} irq={} iusA={} iusB={} btn={}", self.stat_latch, self.wr[B][1], self.wr[B][3], self.wr[B][5], self.wr[A][9], self.rx[B].len(), self.irq, self.ius(A), self.ius(B), self.mouse_btn)
    }

    pub fn mouse_move(&mut self, dx: i32, dy: i32) {
        self.mouse_dx = (self.mouse_dx + dx).clamp(-2000, 2000);
        self.mouse_dy = (self.mouse_dy + dy).clamp(-2000, 2000);
    }

    pub fn mouse_buttons(&mut self, left: bool, right: bool) {
        self.mouse_btn = (left as u8) | ((right as u8) << 1);
    }

    /// ステートを読み込んだあと、マウスのボタンを、いま実際に押されている状態（`held`）にする
    pub fn inherit_buttons(&mut self, held: &Scc) {
        self.mouse_btn = held.mouse_btn;
    }

    fn rx_int_enabled(&self, ch: usize) -> bool {
        let m = self.wr[ch][1] & 0x18;
        (m == 0x08 || m == 0x10) && self.wr[A][9] & 0x08 != 0
    }

    fn rx_pending(&self, ch: usize) -> bool {
        !self.rx[ch].is_empty() && self.rx_int_enabled(ch)
    }

    fn ius(&self, ch: usize) -> bool {
        self.wr[ch][IUS_SLOT] & 1 != 0
    }

    /// 割り込み線。受け付けた割り込みは、プログラムが「最上位の IUS をリセット」するまで処理中になり、
    /// そのあいだ同じ順位と、それより下の順位（A が上、B が下）の割り込みは出ない。
    fn update_irq(&mut self) {
        self.irq = if self.ius(A) {
            false
        } else if self.rx_pending(A) || self.tx_pending() {
            true
        } else {
            !self.ius(B) && self.rx_pending(B)
        };
    }

    /// 割り込みを受け付けたとき（ベクタを返す前）に呼ぶ
    fn accept(&mut self) {
        if self.ius(A) {
            return;
        }
        if self.rx_pending(A) || self.tx_pending() {
            self.wr[A][IUS_SLOT] |= 1;
        } else if !self.ius(B) && self.rx_pending(B) {
            self.wr[B][IUS_SLOT] |= 1;
        }
        self.update_irq();
    }

    /// 割り込み応答。ベクタを返し、その割り込みを処理中にする。
    pub fn ack(&mut self) -> u8 {
        let v = self.vector();
        self.accept();
        v
    }

    fn vector(&self) -> u8 {
        let v = self.wr[A][2];
        let w9 = self.wr[A][9];
        if w9 & 1 == 0 {
            return v;
        }
        let status: u8 = if !self.rx[A].is_empty() && self.rx_int_enabled(A) {
            0b110
        } else if self.tx_pending() {
            0b100
        } else if !self.rx[B].is_empty() && self.rx_int_enabled(B) {
            0b010
        } else {
            0b011
        };
        if w9 & 0x10 != 0 {
            let rev = ((status & 1) << 2) | (status & 2) | ((status >> 2) & 1);
            (v & 0x8F) | (rev << 4)
        } else {
            (v & 0xF1) | (status << 1)
        }
    }

    fn latch_mouse(&mut self) {
        let dx = self.mouse_dx.clamp(-128, 127);
        let dy = self.mouse_dy.clamp(-128, 127);
        let mut st = self.mouse_btn;
        if self.mouse_dx > 127 {
            st |= 0x10;
        }
        if self.mouse_dx < -128 {
            st |= 0x20;
        }
        if self.mouse_dy > 127 {
            st |= 0x40;
        }
        if self.mouse_dy < -128 {
            st |= 0x80;
        }
        self.mouse_dx = 0;
        self.mouse_dy = 0;
        self.stat_latch += 1;
        self.rx[B].push_back(st);
        self.rx[B].push_back(dx as u8);
        self.rx[B].push_back(dy as u8);
    }

    pub fn read(&mut self, addr: u32) -> u8 {
        if addr & 1 == 0 {
            return 0xFF;
        }
        let port = (addr >> 1) & 3;
        let ch = (port >> 1) as usize;
        if port & 1 == 1 {
            let v = self.rx[ch].pop_front().unwrap_or(0);
            self.update_irq();
            return v;
        }
        let r = self.ptr[ch];
        self.ptr[ch] = 0;
        match r & 15 {
            0 | 4 => (if ch == A && self.tx_left != 0 { 0 } else { 0x04 }) | 0x20 | (!self.rx[ch].is_empty()) as u8,
            1 | 5 => 0x01,
            2 | 6 => {
                if ch == A {
                    self.wr[A][2]
                } else {
                    self.vector()
                }
            }
            3 | 7 => {
                if ch == A {
                    let mut v = 0;
                    if !self.rx[B].is_empty() && self.rx_int_enabled(B) {
                        v |= 0x04;
                    }
                    if !self.rx[A].is_empty() && self.rx_int_enabled(A) {
                        v |= 0x20;
                    }
                    if self.tx_pending() {
                        v |= 0x10;
                    }
                    v
                } else {
                    0
                }
            }
            12 => self.wr[ch][12],
            13 => self.wr[ch][13],
            15 => self.wr[ch][15],
            _ => 0,
        }
    }

    pub fn write(&mut self, addr: u32, val: u8) {
        if addr & 1 == 0 {
            return;
        }
        let port = (addr >> 1) & 3;
        let ch = (port >> 1) as usize;
        if port & 1 == 1 {
            // 送信データ。チャンネル B（マウス）へ送ったものは捨てる
            if ch == A {
                self.send_a(val);
            }
            return;
        }
        let r = self.ptr[ch] as usize;
        if r == 0 {
            let mut p = val & 7;
            if val & 0x38 == 0x08 {
                p |= 8;
            }
            self.ptr[ch] = p;
            self.wr[ch][0] = val;
            if val & 0x38 == 0x28 && ch == A {
                // 送信割り込み要求をリセット
                self.tx_ip = false;
                self.update_irq();
            }
            if val & 0x38 == 0x38 {
                // 最上位の IUS をリセット
                if self.ius(A) {
                    self.wr[A][IUS_SLOT] = 0;
                } else {
                    self.wr[B][IUS_SLOT] = 0;
                }
                self.update_irq();
            }
            return;
        }
        if r == 8 {
            // 送信データ
            self.ptr[ch] = 0;
            if ch == A {
                self.send_a(val);
            }
            return;
        }
        self.ptr[ch] = 0;
        let old = self.wr[ch][r];
        self.wr[ch][r] = val;
        match r {
            2 => {
                self.wr[A][2] = val;
                self.wr[B][2] = val;
            }
            9 => {
                self.wr[A][9] = val;
                self.wr[B][9] = val;
                // チャンネルリセット。割り込みの許可・受信許可・送信許可・RTS などが 0 に戻る（Inside X68000 p.328〜342）
                for (ch, bit) in [(A, 0x80), (B, 0x40)] {
                    if val & bit != 0 {
                        self.wr[ch][1] &= 0x24;
                        self.wr[ch][3] &= !0x01;
                        self.wr[ch][5] &= 0x61;
                    }
                }
                if val & 0x80 != 0 {
                    self.rx[A].clear();
                    self.wr[A][IUS_SLOT] = 0;
                }
                if val & 0x40 != 0 {
                    self.rx[B].clear();
                    self.wr[B][IUS_SLOT] = 0;
                }
            }
            5 => {
                // マウスは MSCTRL（チャンネル B の RTS）の変化でデータを 3 バイト送る
                if ch == B && old & 2 == 0 && val & 2 != 0 && self.wr[B][3] & 1 != 0 && self.rx[B].is_empty() {
                    self.latch_mouse();
                }
            }
            _ => {}
        }
        self.update_irq();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wr(s: &mut Scc, reg: u8, v: u8) {
        s.write(0xE98005, reg);
        s.write(0xE98005, v);
    }

    /// RS-MIDI：チャンネル A へ書いたバイトが tx に出て、送っている間は送信バッファ空のビットが下りる。
    #[test]
    fn rsmidi_tx() {
        let mut s = Scc::new();
        s.write(0xE98007, 0x90);
        assert!(s.tx.is_empty(), "RS-MIDI が切のときは捨てる");
        s.rsmidi = true;
        s.write(0xE98007, 0x90);
        assert!(s.tx.is_empty(), "送信を許可するまでは出ない");
        wr(&mut s, 5, 0x68);
        assert_eq!(s.read(0xE98005) & 4, 4);
        s.write(0xE98007, 0x90);
        assert_eq!(s.tx, vec![0x90]);
        assert_eq!(s.read(0xE98005) & 4, 0);
        s.tick(200_000);
        assert_eq!(s.read(0xE98005) & 4, 0);
        s.tick(200_000);
        assert_eq!(s.read(0xE98005) & 4, 4);
        assert!(!s.irq, "送信割り込みを許可していなければ割り込まない");
    }

    /// RS-MIDI の受信：1 バイトずつ届き、許していれば割り込む
    #[test]
    fn rsmidi_rx() {
        let mut s = Scc::new();
        s.push_input(&[0x90]);
        s.rsmidi = true;
        wr(&mut s, 2, 0x50);
        wr(&mut s, 9, 0x09);
        wr(&mut s, 3, 0xC1);
        wr(&mut s, 1, 0x10);
        s.tick(TX_NS);
        assert!(!s.irq, "RS-MIDI が切のときのデータは捨てる");
        s.push_input(&[0x90, 0x3C]);
        s.tick(TX_NS - 1);
        assert_eq!(s.read(0xE98005) & 1, 0);
        s.tick(1);
        assert!(s.irq);
        assert_eq!(s.ack(), 0x5C);
        assert_eq!(s.read(0xE98007), 0x90);
        s.write(0xE98005, 0x38);
        assert!(!s.irq);
        s.tick(TX_NS);
        assert!(s.irq);
        assert_eq!(s.read(0xE98007), 0x3C);
    }

    /// 送信割り込み：送り終えると割り込み、次のバイトを書くか要求をリセットすると下りる。
    #[test]
    fn rsmidi_tx_irq() {
        let mut s = Scc::new();
        s.rsmidi = true;
        wr(&mut s, 2, 0x50);
        wr(&mut s, 9, 0x09);
        wr(&mut s, 5, 0x68);
        wr(&mut s, 1, 0x02);
        s.write(0xE98007, 0x3C);
        assert!(!s.irq);
        s.tick(TX_NS);
        assert!(s.irq);
        // チャンネル A の送信バッファ空：状態 100 がベクタのビット 1〜3 に入る
        assert_eq!(s.ack(), 0x58);
        assert!(!s.irq);
        s.write(0xE98005, 0x28);
        s.write(0xE98005, 0x38);
        assert!(!s.irq);
        s.write(0xE98007, 0x40);
        s.tick(TX_NS);
        assert!(s.irq);
        s.write(0xE98007, 0x41);
        assert!(!s.irq);
        assert_eq!(s.tx, vec![0x3C, 0x40, 0x41]);
    }
}
