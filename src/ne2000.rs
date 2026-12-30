//! イーサネットボード Neptune-X（NE2000 互換、DP8390）。
//!
//! Neptune-X は X68000 の拡張スロットに ISA バスの NE2000 互換カードをつなぐボードで、ISA の I/O ポート p（$200〜）が
//! `$ECE000 + (p - $200) * 2` に見える。カードはポート $300 なので、レジスタ r（0〜$1F）は `$ECE200 + r * 2`。
//! バイトのレジスタは偶数番地で読み書きする。データポート（r＝$10）をワードで読み書きすると、偶数番地のバイトが先、
//! 奇数番地のバイトが後の順でリモート DMA のバイト列になる（NetBSD/x68k の neptune.c・ne2000.c の使い方に合わせた）。
//! 割り込みはレベル 2、ベクタ $F9。ボードに ROM は無い。
//!
//! チップが持つのは、局アドレスの PROM（$0000〜$001F。ワード幅のカードなので 1 バイトずつ 2 回並ぶ）と、
//! 16KB のバッファメモリ（$4000〜$7FFF）。送信は「TPSR のページから TBCR バイトを送れ」、受信はリングバッファ
//! （PSTART〜PSTOP のページ）へ 4 バイトの見出しつきで積む。
//!
//! 相手側（LAN）は持たない。送ったフレームは [`Ne2000::tx`] に溜まり、受けるフレームは [`Ne2000::receive`] で渡す。
//! つなぐのは画面付きの本体や headless（[`crate::nat`]）。ステートには入れない（読み込んだあとは、いまの状態のまま）。

use std::collections::VecDeque;

/// レジスタが見える範囲（Neptune-X のバス。$400 バイト）
pub const BASE: u32 = 0xECE000;
pub const SIZE: u32 = 0x400;
/// NE2000 のレジスタの先頭（ISA のポート $300）
const REGS: u32 = BASE + 0x200;
/// 割り込みベクタ
pub const VECTOR: u8 = 0xF9;

const MEM_START: usize = 0x4000;
const MEM_END: usize = 0x8000;

// コマンドレジスタ
const CR_STP: u8 = 0x01;
const CR_STA: u8 = 0x02;
const CR_TXP: u8 = 0x04;
// 割り込みステータス
const ISR_PRX: u8 = 0x01;
const ISR_PTX: u8 = 0x02;
const ISR_RDC: u8 = 0x40;
const ISR_RST: u8 = 0x80;

/// 受信待ちに溜めておくフレームの上限（あふれたら古いものから捨てる）
const RXQ_MAX: usize = 256;

pub struct Ne2000 {
    pub enabled: bool,
    pub irq: bool,
    /// 局アドレス（PROM の中身）
    pub mac: [u8; 6],
    cr: u8,
    isr: u8,
    imr: u8,
    dcr: u8,
    tcr: u8,
    rcr: u8,
    tsr: u8,
    rsr: u8,
    pstart: u8,
    pstop: u8,
    bnry: u8,
    curr: u8,
    tpsr: u8,
    tbcr: u16,
    rsar: u16,
    rbcr: u16,
    par: [u8; 6],
    mar: [u8; 8],
    mem: Vec<u8>,
    /// 送ったフレーム（つないだ側が取り出す）
    pub tx: Vec<Vec<u8>>,
    /// 送信が終わるまでの残り時間（ns）。0 なら送信中ではない。
    tx_left: u64,
    /// リングバッファに空きができるのを待っているフレーム
    rxq: VecDeque<Vec<u8>>,
}

impl Default for Ne2000 {
    fn default() -> Self {
        Self::new()
    }
}

impl Ne2000 {
    pub fn new() -> Self {
        let mut n = Ne2000 {
            enabled: false,
            irq: false,
            // 先頭バイトのビット 1 を立てた、ローカル管理のアドレス
            mac: [0x02, 0x68, 0x30, 0x4E, 0x58, 0x01],
            cr: CR_STP | 0x20,
            isr: ISR_RST,
            imr: 0,
            dcr: 0,
            tcr: 0,
            rcr: 0,
            tsr: 0,
            rsr: 0,
            pstart: 0,
            pstop: 0,
            bnry: 0,
            curr: 0,
            tpsr: 0,
            tbcr: 0,
            rsar: 0,
            rbcr: 0,
            par: [0; 6],
            mar: [0; 8],
            mem: vec![0; MEM_END],
            tx: Vec::new(),
            rxq: VecDeque::new(),
            tx_left: 0,
        };
        n.fill_prom();
        n
    }

    fn fill_prom(&mut self) {
        for i in 0..6 {
            self.mem[i * 2] = self.mac[i];
            self.mem[i * 2 + 1] = self.mac[i];
        }
        // NE2000（ワード幅）の印
        for i in 28..32 {
            self.mem[i] = 0x57;
        }
    }

    /// 本体のリセット、またはリセットポートを読んだとき
    pub fn reset(&mut self) {
        self.cr = CR_STP | 0x20;
        self.isr = ISR_RST;
        self.imr = 0;
        self.dcr = 0;
        self.tcr = 0;
        self.rcr = 0;
        self.tsr = 0;
        self.tx_left = 0;
        self.rsr = 0;
        self.rsar = 0;
        self.rbcr = 0;
        self.rxq.clear();
        self.update_irq();
    }

    #[inline]
    pub fn hit(&self, a: u32) -> bool {
        self.enabled && (BASE..BASE + SIZE).contains(&a)
    }

    fn update_irq(&mut self) {
        self.irq = self.isr & self.imr & 0x7F != 0;
    }

    fn page(&self) -> u8 {
        self.cr >> 6
    }

    fn mem_read(&self, a: u16) -> u8 {
        let a = a as usize;
        if a < 32 || (MEM_START..MEM_END).contains(&a) {
            self.mem[a]
        } else {
            0xFF
        }
    }

    fn mem_write(&mut self, a: u16, v: u8) {
        let a = a as usize;
        if (MEM_START..MEM_END).contains(&a) {
            self.mem[a] = v;
        }
    }

    /// リモート DMA の番地を 1 つ進める（受信リングの終わりでは先頭へ戻る）
    fn rsar_step(&mut self) {
        self.rsar = self.rsar.wrapping_add(1);
        if self.pstop != 0 && self.rsar == (self.pstop as u16) << 8 {
            self.rsar = (self.pstart as u16) << 8;
        }
        if self.rbcr > 0 {
            self.rbcr -= 1;
            if self.rbcr == 0 {
                self.isr |= ISR_RDC;
                self.update_irq();
            }
        }
    }

    fn data_read(&mut self) -> u8 {
        let v = self.mem_read(self.rsar);
        self.rsar_step();
        v
    }

    fn data_write(&mut self, v: u8) {
        self.mem_write(self.rsar, v);
        self.rsar_step();
    }

    pub fn read(&mut self, a: u32) -> u8 {
        if a < REGS || a >= REGS + 0x40 {
            return 0xFF;
        }
        let r = ((a - REGS) >> 1) as u8;
        if r >= 0x18 {
            // リセットポート。読むとリセットがかかる。
            if a & 1 == 0 {
                self.reset();
            }
            return 0;
        }
        if r >= 0x10 {
            // データポート。ワード幅のときは奇数番地が後半のバイト。
            if a & 1 == 0 || self.dcr & 1 != 0 {
                return self.data_read();
            }
            return 0xFF;
        }
        if a & 1 != 0 {
            return 0xFF;
        }
        if r == 0 {
            return self.cr;
        }
        match self.page() {
            0 => match r {
                3 => self.bnry,
                4 => self.tsr,
                7 => self.isr,
                8 => self.rsar as u8,
                9 => (self.rsar >> 8) as u8,
                0x0C => self.rsr,
                _ => 0,
            },
            1 => match r {
                1..=6 => self.par[(r - 1) as usize],
                7 => self.curr,
                _ => self.mar[(r - 8) as usize],
            },
            2 => match r {
                1 => self.pstart,
                2 => self.pstop,
                4 => self.tpsr,
                0x0C => self.rcr,
                0x0D => self.tcr,
                0x0E => self.dcr,
                0x0F => self.imr,
                _ => 0,
            },
            _ => 0,
        }
    }

    pub fn write(&mut self, a: u32, v: u8) {
        if a < REGS || a >= REGS + 0x40 {
            return;
        }
        let r = ((a - REGS) >> 1) as u8;
        if r >= 0x18 {
            return;
        }
        if r >= 0x10 {
            if a & 1 == 0 || self.dcr & 1 != 0 {
                self.data_write(v);
            }
            return;
        }
        if a & 1 != 0 {
            return;
        }
        if r == 0 {
            return self.write_cr(v);
        }
        match self.page() {
            0 => match r {
                1 => self.pstart = v,
                2 => self.pstop = v,
                3 => {
                    self.bnry = v;
                    self.pump();
                }
                4 => self.tpsr = v,
                5 => self.tbcr = (self.tbcr & 0xFF00) | v as u16,
                6 => self.tbcr = (self.tbcr & 0x00FF) | ((v as u16) << 8),
                7 => {
                    // 1 を書いたビットを落とす（RST は書いても落ちない）
                    self.isr &= !(v & 0x7F);
                    self.update_irq();
                    self.pump();
                }
                8 => self.rsar = (self.rsar & 0xFF00) | v as u16,
                9 => self.rsar = (self.rsar & 0x00FF) | ((v as u16) << 8),
                0x0A => self.rbcr = (self.rbcr & 0xFF00) | v as u16,
                0x0B => self.rbcr = (self.rbcr & 0x00FF) | ((v as u16) << 8),
                0x0C => self.rcr = v,
                0x0D => self.tcr = v,
                0x0E => self.dcr = v,
                _ => {
                    self.imr = v;
                    self.update_irq();
                }
            },
            1 => match r {
                1..=6 => self.par[(r - 1) as usize] = v,
                7 => {
                    self.curr = v;
                    self.pump();
                }
                _ => self.mar[(r - 8) as usize] = v,
            },
            _ => {}
        }
    }

    fn write_cr(&mut self, v: u8) {
        // TXP は送信が終わると勝手に落ちる。送信中は立ったままにする。
        self.cr = (v & !CR_TXP) | if self.tx_left != 0 { CR_TXP } else { 0 };
        if v & CR_STP != 0 {
            self.isr |= ISR_RST;
        } else if v & CR_STA != 0 {
            self.isr &= !ISR_RST;
        }
        // リモート DMA：読み書きの指定で長さが 0 なら、その場で完了
        if v & 0x38 != 0 && v & 0x20 == 0 && self.rbcr == 0 {
            self.isr |= ISR_RDC;
        }
        if v & CR_TXP != 0 && v & CR_STP == 0 {
            let start = (self.tpsr as usize) << 8;
            let len = self.tbcr as usize;
            // ループバックの指定（TCR のビット 1・2）のあいだは外へ出さない
            if self.tcr & 0x06 == 0 && len >= 14 && start >= MEM_START && start + len <= MEM_END {
                self.tx.push(self.mem[start..start + len].to_vec());
            }
            // 送信完了の割り込みは、10Mbps で送るのにかかる時間（前置き 8 バイト＋中身＋CRC 4 バイト、
            // 1 バイト 800ns）だけ遅らせる。すぐに上げると、送信命令のあとで「送信中」の印を付ける
            // ドライバ（Human68k 用の ether_ne.sys）が、印を消せなくなって二度と送信しなくなる。
            self.tx_left = (len.max(60) as u64 + 12) * 800;
            self.cr |= CR_TXP;
        }
        self.update_irq();
        self.pump();
    }

    /// 時間を進める。送信にかかる時間が過ぎたら、送信完了を知らせる。
    pub fn tick(&mut self, ns: u64) {
        if self.tx_left == 0 {
            return;
        }
        self.tx_left = self.tx_left.saturating_sub(ns);
        if self.tx_left == 0 {
            self.cr &= !CR_TXP;
            self.tsr = 0x01;
            self.isr |= ISR_PTX;
            self.update_irq();
        }
    }

    /// 動いていて、受信リングが設定されているか
    fn running(&self) -> bool {
        self.cr & CR_STP == 0 && self.cr & CR_STA != 0 && self.pstart != 0 && self.pstop > self.pstart && self.tcr & 0x06 == 0
    }

    /// このフレームを受け取る設定か（RCR と局アドレス）
    fn wanted(&self, f: &[u8]) -> bool {
        if self.rcr & 0x10 != 0 {
            return true;
        }
        if f[..6] == [0xFF; 6] {
            return self.rcr & 0x04 != 0;
        }
        if f[0] & 1 != 0 {
            // マルチキャスト。ハッシュ表までは見ない（受ける設定なら全部受ける）。
            return self.rcr & 0x08 != 0;
        }
        f[..6] == self.par
    }

    /// 受信リングの空き（バイト）
    fn room(&self) -> usize {
        let (start, stop) = ((self.pstart as usize) << 8, (self.pstop as usize) << 8);
        let (cur, bnd) = ((self.curr as usize) << 8, (self.bnry as usize) << 8);
        if cur < bnd {
            bnd - cur
        } else {
            (stop - start) - (cur - bnd)
        }
    }

    /// LAN から届いたフレームを渡す。リングに空きが無ければ、空くまで溜めておく。
    pub fn receive(&mut self, frame: Vec<u8>) {
        if !self.enabled || frame.len() < 14 || frame.len() > 1514 {
            return;
        }
        if self.rxq.len() >= RXQ_MAX {
            self.rxq.pop_front();
        }
        self.rxq.push_back(frame);
        self.pump();
    }

    /// 溜めてあるフレームを、入るだけ受信リングへ移す
    fn pump(&mut self) {
        if !self.running() {
            return;
        }
        while let Some(f) = self.rxq.front() {
            if !self.wanted(f) {
                self.rxq.pop_front();
                continue;
            }
            let len = f.len().max(60);
            // 見出し 4 バイト＋中身＋CRC 4 バイト分を、ページ単位に切り上げる。1 ページは空けておく。
            let need = (4 + len + 4 + 255) & !255;
            if self.room() < need + 256 {
                break;
            }
            let f = self.rxq.pop_front().unwrap();
            let (start, stop) = ((self.pstart as usize) << 8, (self.pstop as usize) << 8);
            let mut at = (self.curr as usize) << 8;
            if at < start || at >= stop || stop > MEM_END || start < MEM_START {
                continue;
            }
            let mut next = at + need;
            if next >= stop {
                next -= stop - start;
            }
            let total = len + 4;
            self.rsr = 0x01 | if f[0] & 1 != 0 { 0x20 } else { 0 };
            let head = [self.rsr, (next >> 8) as u8, total as u8, (total >> 8) as u8];
            for i in 0..total {
                let b = if i < 4 {
                    head[i]
                } else if i - 4 < f.len() {
                    f[i - 4]
                } else {
                    0
                };
                self.mem[at] = b;
                at += 1;
                if at == stop {
                    at = start;
                }
            }
            self.curr = (next >> 8) as u8;
            self.isr |= ISR_PRX;
        }
        self.update_irq();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(n: &mut Ne2000, r: u32, v: u8) {
        n.write(REGS + r * 2, v);
    }
    fn r(n: &mut Ne2000, reg: u32) -> u8 {
        n.read(REGS + reg * 2)
    }

    /// NetBSD の dp8390_init と同じ順で初期化する
    fn init(n: &mut Ne2000) {
        n.enabled = true;
        r(n, 0x1F);
        w(n, 0, 0x21);
        w(n, 0x0E, 0x49);
        w(n, 0x0A, 0);
        w(n, 0x0B, 0);
        w(n, 0x0C, 0x20);
        w(n, 0x0D, 0x02);
        w(n, 3, 0x46);
        w(n, 1, 0x46);
        w(n, 2, 0x80);
        w(n, 7, 0xFF);
        w(n, 0x0F, 0x3F);
        w(n, 0, 0x61);
        let mac = n.mac;
        for i in 0..6 {
            w(n, 1 + i as u32, mac[i]);
        }
        w(n, 7, 0x47);
        w(n, 0, 0x22);
        w(n, 0x0D, 0);
        w(n, 0x0C, 0x04);
    }

    #[test]
    fn prom_reads_mac_doubled_in_word_mode() {
        let mut n = Ne2000::new();
        n.enabled = true;
        w(&mut n, 0x0E, 0x49);
        w(&mut n, 8, 0);
        w(&mut n, 9, 0);
        w(&mut n, 0x0A, 32);
        w(&mut n, 0x0B, 0);
        w(&mut n, 0, 0x0A);
        let mut got = Vec::new();
        for _ in 0..16 {
            got.push(n.read(REGS + 0x20));
            got.push(n.read(REGS + 0x21));
        }
        assert_eq!(got[0], n.mac[0]);
        assert_eq!(got[1], n.mac[0]);
        assert_eq!(got[10], n.mac[5]);
        assert_eq!(&got[28..32], &[0x57; 4]);
        assert!(r(&mut n, 7) & ISR_RDC != 0);
    }

    #[test]
    fn transmits_and_receives() {
        let mut n = Ne2000::new();
        init(&mut n);
        // 送信：$4000 に 64 バイトを書いて送る
        w(&mut n, 8, 0);
        w(&mut n, 9, 0x40);
        w(&mut n, 0x0A, 64);
        w(&mut n, 0x0B, 0);
        w(&mut n, 0, 0x12);
        for i in 0..32u8 {
            n.write(REGS + 0x20, i * 2);
            n.write(REGS + 0x21, i * 2 + 1);
        }
        w(&mut n, 4, 0x40);
        w(&mut n, 5, 64);
        w(&mut n, 6, 0);
        w(&mut n, 0, 0x26);
        assert_eq!(n.tx.len(), 1);
        assert_eq!(n.tx[0], (0..64u8).collect::<Vec<_>>());
        // 送信完了は、送るのにかかる時間が過ぎてから
        assert!(r(&mut n, 0) & CR_TXP != 0 && r(&mut n, 7) & ISR_PTX == 0);
        n.tick(30_000);
        assert!(r(&mut n, 7) & ISR_PTX == 0);
        n.tick(40_000);
        assert!(r(&mut n, 0) & CR_TXP == 0);
        assert!(n.irq && r(&mut n, 7) & ISR_PTX != 0);
        w(&mut n, 7, ISR_PTX | ISR_RDC);
        assert!(!n.irq);
        // 受信：自分あてのフレームは見出しつきでリングに入る。よそあては捨てる。
        let mut f = vec![0u8; 100];
        f[..6].copy_from_slice(&n.mac);
        f[99] = 0xAB;
        let mut other = f.clone();
        other[5] ^= 1;
        n.receive(other);
        assert!(!n.irq);
        n.receive(f);
        assert!(n.irq && r(&mut n, 7) & ISR_PRX != 0);
        assert_eq!(&n.mem[0x4700..0x4704], &[0x01, 0x48, 104, 0]);
        assert_eq!(n.mem[0x4704 + 99], 0xAB);
        assert_eq!(n.curr, 0x48);
    }

    #[test]
    fn waits_for_room_in_ring() {
        let mut n = Ne2000::new();
        init(&mut n);
        let mut f = vec![0u8; 1514];
        f[..6].copy_from_slice(&n.mac);
        for _ in 0..20 {
            n.receive(f.clone());
        }
        // リングは $46〜$80 の 58 ページ。1 フレームは 6 ページなので、全部は入らない。
        let queued = n.rxq.len();
        assert!(queued > 0 && queued < 20);
        // 読み進めた（BNRY を進めた）ら、続きが入る
        let cur = n.curr;
        w(&mut n, 3, cur.wrapping_sub(1).max(0x46));
        assert!(n.rxq.len() < queued);
    }
}
