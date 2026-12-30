//! MC68901 MFP。タイマ、GPIP、割り込み、キーボード用 USART。

use serde::{Deserialize, Serialize};

const PRESCALE_NS: [u32; 8] = [0, 1000, 2500, 4000, 12500, 16000, 25000, 50000];
const TIMER_SRC: [u8; 4] = [13, 8, 5, 4];
const GPIP_SRC: [u8; 8] = [0, 1, 2, 3, 6, 7, 14, 15];

pub const GPIP_ALARM: u8 = 0;
pub const GPIP_FMIRQ: u8 = 3;
pub const GPIP_VDISP: u8 = 4;
pub const GPIP_CIRQ: u8 = 6;
pub const GPIP_HSYNC: u8 = 7;

#[derive(Serialize, Deserialize)]
pub struct Mfp {
    gpip: u8,
    aer: u8,
    ddr: u8,
    ier: u16,
    ipr: u16,
    isr: u16,
    imr: u16,
    vr: u8,
    tcr: [u8; 4],
    tdr: [u8; 4],
    tcnt: [u8; 4],
    tacc: [u32; 4],
    scr: u8,
    ucr: u8,
    rsr: u8,
    tsr: u8,
    udr: u8,
    /// キーボードへ送られたバイト
    pub tx_out: Option<u8>,
    pub irq: bool,
}

impl Mfp {
    pub fn new() -> Self {
        Mfp {
            gpip: 0x7B,
            aer: 0,
            ddr: 0,
            ier: 0,
            ipr: 0,
            isr: 0,
            imr: 0,
            vr: 0,
            tcr: [0; 4],
            tdr: [0; 4],
            tcnt: [0; 4],
            tacc: [0; 4],
            scr: 0,
            ucr: 0,
            rsr: 0,
            tsr: 0x80,
            udr: 0,
            tx_out: None,
            irq: false,
        }
    }

    pub fn reset(&mut self) {
        let gpip = self.gpip;
        *self = Mfp::new();
        self.gpip = gpip;
    }

    fn update_irq(&mut self) {
        let pend = self.ipr & self.imr;
        if pend == 0 {
            self.irq = false;
            return;
        }
        if self.isr == 0 {
            self.irq = true;
            return;
        }
        let hp = 15 - pend.leading_zeros();
        let hs = 15 - self.isr.leading_zeros();
        self.irq = hp > hs;
    }

    fn raise(&mut self, src: u8) {
        let bit = 1u16 << src;
        if self.ier & bit != 0 {
            self.ipr |= bit;
            self.update_irq();
        }
    }

    /// 割り込みアクノリッジ。ベクタ番号を返す。
    pub fn ack(&mut self) -> Option<u8> {
        let pend = self.ipr & self.imr;
        if pend == 0 {
            return None;
        }
        let n = 15 - pend.leading_zeros();
        let bit = 1u16 << n;
        self.ipr &= !bit;
        if self.vr & 8 != 0 {
            self.isr |= bit;
        }
        self.update_irq();
        Some((self.vr & 0xF0) | n as u8)
    }

    /// GPIP の入力を変える。エッジが AER と合えば割り込みを上げる。
    pub fn set_gpip(&mut self, bit: u8, level: bool) {
        let m = 1u8 << bit;
        let old = self.gpip & m != 0;
        if old == level {
            return;
        }
        if level {
            self.gpip |= m;
        } else {
            self.gpip &= !m;
        }
        let mut rising = self.aer & m != 0;
        // タイマ A がパルス幅測定モードのときは、V-DISP の割り込みの向きが逆になる（測り終わりで割り込む。Inside X68000 p.89）
        if bit == GPIP_VDISP && self.tcr[0] & 0x0F > 8 {
            rising = !rising;
        }
        if rising == level {
            self.raise(GPIP_SRC[bit as usize]);
            // タイマ A のイベントカウント入力（TAI）は V-DISP につながっている
            if bit == GPIP_VDISP && self.tcr[0] & 0x0F == 8 {
                self.count(0);
            }
        }
    }

    #[inline]
    fn count(&mut self, t: usize) {
        self.tcnt[t] = self.tcnt[t].wrapping_sub(1);
        if self.tcnt[t] == 0 {
            self.tcnt[t] = self.tdr[t];
            self.raise(TIMER_SRC[t]);
        }
    }

    /// 時間を進める
    #[inline]
    pub fn tick(&mut self, ns: u32) {
        for t in 0..4 {
            let m = self.tcr[t];
            if m & 7 == 0 {
                continue;
            }
            // パルス幅測定モード：入力が AER で決めたレベルのあいだだけ数える（TAI = V-DISP、TBI は L 固定）
            if m & 8 != 0 {
                let input = t == 0 && self.gpip & (1 << GPIP_VDISP) != 0;
                let edge = if t == 0 { GPIP_VDISP } else { GPIP_FMIRQ };
                if input != (self.aer & (1 << edge) != 0) {
                    continue;
                }
            }
            let p = PRESCALE_NS[(m & 7) as usize];
            self.tacc[t] += ns;
            while self.tacc[t] >= p {
                self.tacc[t] -= p;
                self.count(t);
            }
        }
    }

    /// キーボードからの 1 バイトを受け取れるか
    pub fn rx_ready(&self) -> bool {
        self.rsr & 0x01 != 0 && self.rsr & 0x80 == 0
    }

    pub fn rx_push(&mut self, b: u8) {
        self.udr = b;
        self.rsr |= 0x80;
        self.raise(12);
    }

    pub fn read(&mut self, addr: u32) -> u8 {
        if addr & 1 == 0 {
            return 0xFF;
        }
        match (addr >> 1) & 0x1F {
            0 => self.gpip,
            1 => self.aer,
            2 => self.ddr,
            3 => (self.ier >> 8) as u8,
            4 => self.ier as u8,
            5 => (self.ipr >> 8) as u8,
            6 => self.ipr as u8,
            7 => (self.isr >> 8) as u8,
            8 => self.isr as u8,
            9 => (self.imr >> 8) as u8,
            10 => self.imr as u8,
            11 => self.vr,
            12 => self.tcr[0],
            13 => self.tcr[1],
            14 => (self.tcr[2] << 4) | self.tcr[3],
            15 => self.tcnt[0],
            16 => self.tcnt[1],
            17 => self.tcnt[2],
            18 => self.tcnt[3],
            19 => self.scr,
            20 => self.ucr,
            21 => self.rsr,
            22 => self.tsr,
            23 => {
                self.rsr &= !0xC0;
                self.udr
            }
            _ => 0xFF,
        }
    }

    pub fn write(&mut self, addr: u32, val: u8) {
        if addr & 1 == 0 {
            return;
        }
        match (addr >> 1) & 0x1F {
            0 => {}
            1 => self.aer = val,
            2 => self.ddr = val,
            3 => {
                self.ier = (self.ier & 0x00FF) | ((val as u16) << 8);
                self.ipr &= self.ier;
                self.update_irq();
            }
            4 => {
                self.ier = (self.ier & 0xFF00) | val as u16;
                self.ipr &= self.ier;
                self.update_irq();
            }
            5 => {
                self.ipr &= ((val as u16) << 8) | 0x00FF;
                self.update_irq();
            }
            6 => {
                self.ipr &= 0xFF00 | val as u16;
                self.update_irq();
            }
            7 => {
                self.isr &= ((val as u16) << 8) | 0x00FF;
                self.update_irq();
            }
            8 => {
                self.isr &= 0xFF00 | val as u16;
                self.update_irq();
            }
            9 => {
                self.imr = (self.imr & 0x00FF) | ((val as u16) << 8);
                self.update_irq();
            }
            10 => {
                self.imr = (self.imr & 0xFF00) | val as u16;
                self.update_irq();
            }
            11 => {
                self.vr = val;
                if val & 8 == 0 {
                    self.isr = 0;
                    self.update_irq();
                }
            }
            12 => self.set_tcr(0, val & 0x0F),
            13 => self.set_tcr(1, val & 0x0F),
            14 => {
                self.set_tcr(2, (val >> 4) & 7);
                self.set_tcr(3, val & 7);
            }
            15..=18 => {
                let t = (((addr >> 1) & 0x1F) - 15) as usize;
                self.tdr[t] = val;
                if self.tcr[t] == 0 {
                    self.tcnt[t] = val;
                }
            }
            19 => self.scr = val,
            20 => self.ucr = val,
            21 => {
                self.rsr = (self.rsr & 0xC0) | (val & 0x3F);
                if val & 1 == 0 {
                    self.rsr &= !0xC0;
                }
            }
            // 送信を止める（TE = 0）と、END（ビット 4）が立つ（Inside X68000 p.99〜100）
            22 => self.tsr = (val & 0x2F) | 0x80 | if val & 1 == 0 { 0x10 } else { 0 },
            23 => {
                if self.tsr & 1 != 0 {
                    self.tx_out = Some(val);
                    self.raise(10);
                }
            }
            _ => {}
        }
    }

    fn set_tcr(&mut self, t: usize, mode: u8) {
        if self.tcr[t] == 0 && mode != 0 {
            self.tacc[t] = 0;
        }
        self.tcr[t] = mode;
    }
}
