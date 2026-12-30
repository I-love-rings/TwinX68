//! HD63450 DMAC のレジスタ部。実際の転送はバス側（bus.rs の dma_step）で行う。

use serde::{Deserialize, Serialize};

pub const CSR_COC: u8 = 0x80;
pub const CSR_BTC: u8 = 0x40;
pub const CSR_NDT: u8 = 0x20;
pub const CSR_ERR: u8 = 0x10;
pub const CSR_ACT: u8 = 0x08;

pub const CCR_INT: u8 = 0x08;
pub const CCR_HLT: u8 = 0x20;
pub const CCR_CNT: u8 = 0x40;

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct DmaCh {
    pub csr: u8,
    pub cer: u8,
    pub dcr: u8,
    pub ocr: u8,
    pub scr: u8,
    pub ccr: u8,
    pub mtc: u16,
    pub mar: u32,
    pub dar: u32,
    pub btc: u16,
    pub bar: u32,
    pub niv: u8,
    pub eiv: u8,
    pub mfc: u8,
    pub cpr: u8,
    pub dfc: u8,
    pub bfc: u8,
}

impl DmaCh {
    #[inline]
    pub fn active(&self) -> bool {
        self.csr & CSR_ACT != 0 && self.ccr & CCR_HLT == 0
    }

    pub fn error(&mut self, code: u8) {
        self.csr &= !CSR_ACT;
        self.csr |= CSR_COC | CSR_ERR;
        self.cer = code;
    }
}

#[derive(Serialize, Deserialize)]
pub struct Dmac {
    pub ch: [DmaCh; 4],
    gcr: u8,
    pub irq: bool,
}

/// CCR への書き込みで起きたこと
#[derive(PartialEq, Eq, Clone, Copy)]
pub enum CcrEvent {
    None,
    Start,
    Abort,
}

impl Dmac {
    /// GCR（限定速度のオートリクエストで、バスを使ってよい割合を決める）
    #[inline]
    pub fn gcr(&self) -> u8 {
        self.gcr
    }

    pub fn new() -> Self {
        let mut d = Dmac { ch: Default::default(), gcr: 0, irq: false };
        d.reset();
        d
    }

    pub fn reset(&mut self) {
        for c in self.ch.iter_mut() {
            *c = DmaCh::default();
            c.niv = 0x0F;
            c.eiv = 0x0F;
        }
        self.gcr = 0;
        self.irq = false;
    }

    pub fn update_irq(&mut self) {
        self.irq = self.ch.iter().any(|c| c.ccr & CCR_INT != 0 && c.csr & (CSR_COC | CSR_BTC | CSR_NDT | CSR_ERR) != 0);
    }

    pub fn ack(&mut self) -> Option<u8> {
        let mut best: Option<usize> = None;
        for (i, c) in self.ch.iter().enumerate() {
            if c.ccr & CCR_INT != 0 && c.csr & (CSR_COC | CSR_BTC | CSR_NDT | CSR_ERR) != 0 {
                match best {
                    Some(b) if (self.ch[b].cpr & 3) <= (c.cpr & 3) => {}
                    _ => best = Some(i),
                }
            }
        }
        best.map(|i| {
            let c = &self.ch[i];
            if c.csr & CSR_ERR != 0 {
                c.eiv
            } else {
                c.niv
            }
        })
    }

    pub fn read(&self, addr: u32) -> u8 {
        let c = &self.ch[((addr >> 6) & 3) as usize];
        let r = addr & 0x3F;
        let b32 = |v: u32, i: u32| (v >> (24 - 8 * i)) as u8;
        match r {
            0x00 => c.csr,
            0x01 => c.cer,
            0x04 => c.dcr,
            0x05 => c.ocr,
            0x06 => c.scr,
            0x07 => c.ccr,
            0x0A => (c.mtc >> 8) as u8,
            0x0B => c.mtc as u8,
            0x0C..=0x0F => b32(c.mar, r - 0x0C),
            0x14..=0x17 => b32(c.dar, r - 0x14),
            0x1A => (c.btc >> 8) as u8,
            0x1B => c.btc as u8,
            0x1C..=0x1F => b32(c.bar, r - 0x1C),
            0x25 => c.niv,
            0x27 => c.eiv,
            0x29 => c.mfc,
            0x2D => c.cpr,
            0x31 => c.dfc,
            0x39 => c.bfc,
            0x3F => self.gcr,
            _ => 0,
        }
    }

    pub fn write(&mut self, addr: u32, val: u8) -> (usize, CcrEvent) {
        let n = ((addr >> 6) & 3) as usize;
        let r = addr & 0x3F;
        let mut ev = CcrEvent::None;
        let set32 = |v: &mut u32, i: u32| {
            let sh = 24 - 8 * i;
            *v = (*v & !(0xFF << sh)) | ((val as u32) << sh);
        };
        {
            let c = &mut self.ch[n];
            match r {
                0x00 => {
                    c.csr &= !(val & 0xF6);
                    if c.csr & CSR_ERR == 0 {
                        c.cer = 0;
                    }
                }
                0x04 => c.dcr = val,
                0x05 => c.ocr = val,
                0x06 => c.scr = val,
                0x07 => {
                    c.ccr = (c.ccr & CCR_CNT) | (val & (CCR_INT | CCR_HLT | CCR_CNT));
                    if val & 0x10 != 0 {
                        // ソフトウェアアボート
                        if c.csr & CSR_ACT != 0 {
                            c.error(0x11);
                        }
                        c.ccr &= !CCR_CNT;
                        ev = CcrEvent::Abort;
                    } else if val & 0x80 != 0 {
                        if c.csr & (CSR_COC | CSR_BTC | CSR_NDT | CSR_ERR | CSR_ACT) != 0 {
                            c.error(0x02);
                        } else {
                            ev = CcrEvent::Start;
                        }
                    }
                }
                0x0A => c.mtc = (c.mtc & 0x00FF) | ((val as u16) << 8),
                0x0B => c.mtc = (c.mtc & 0xFF00) | val as u16,
                0x0C..=0x0F => set32(&mut c.mar, r - 0x0C),
                0x14..=0x17 => set32(&mut c.dar, r - 0x14),
                0x1A => c.btc = (c.btc & 0x00FF) | ((val as u16) << 8),
                0x1B => c.btc = (c.btc & 0xFF00) | val as u16,
                0x1C..=0x1F => set32(&mut c.bar, r - 0x1C),
                0x25 => c.niv = val,
                0x27 => c.eiv = val,
                0x29 => c.mfc = val,
                0x2D => c.cpr = val,
                0x31 => c.dfc = val,
                0x39 => c.bfc = val,
                0x3F => self.gcr = val,
                _ => {}
            }
        }
        self.update_irq();
        (n, ev)
    }
}
