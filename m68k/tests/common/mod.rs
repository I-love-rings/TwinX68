//! 68EC030 モードのテストで共用する、メモリと模擬コプロセッサ。
#![allow(dead_code)]

use m68k::{Bus, BusError, Cpu, CpuType, IrqAck};
use std::collections::VecDeque;

/// CIR へのアクセスの記録。中身は (CIR のオフセット, バイト数, 値)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cir {
    R(u8, u8, u32),
    W(u8, u8, u32),
}

/// 台本どおりに応答する模擬コプロセッサ。
pub struct Cop {
    pub present: bool,
    /// つながっている cpID。
    pub id: u8,
    /// 応答 CIR（$00）を読むたびに先頭から返す。
    pub responses: VecDeque<u16>,
    /// 台本が尽きたあとの応答。
    pub idle: u16,
    /// オペランド CIR（$10）から読ませるバイト列。
    pub operand: VecDeque<u8>,
    /// レジスタセレクト CIR（$14）の値。
    pub regsel: u16,
    /// セーブ CIR（$04）を読むたびに先頭から返す。
    pub save: VecDeque<u16>,
    /// リストア CIR（$06）へ書かれた値。読むとこれが返る。
    pub restore: u16,
    /// リストア CIR の読み返しを差し替える（不正なフォーマットの模擬）。
    pub restore_reply: Option<u16>,
    /// 命令アドレス CIR（$18）から読ませる値。
    pub iaddr: u32,
    pub log: Vec<Cir>,
}

impl Cop {
    fn new() -> Self {
        Cop {
            present: false,
            id: 1,
            responses: VecDeque::new(),
            idle: 0x0802,
            operand: VecDeque::new(),
            regsel: 0,
            save: VecDeque::new(),
            restore: 0,
            restore_reply: None,
            iaddr: 0,
            log: Vec::new(),
        }
    }

    /// 応答 CIR の読み出しを除いた記録。
    pub fn log_without_responses(&self) -> Vec<Cir> {
        self.log.iter().copied().filter(|c| !matches!(c, Cir::R(0x00, _, _))).collect()
    }

    /// オペランド CIR へ書かれたバイト列。
    pub fn operand_written(&self) -> Vec<u8> {
        let mut v = Vec::new();
        for c in &self.log {
            if let Cir::W(0x10, size, val) = *c {
                for i in (0..size).rev() {
                    v.push((val >> (8 * i as u32)) as u8);
                }
            }
        }
        v
    }
}

pub struct Mem {
    pub ram: Vec<u8>,
    /// この番地以上はバスエラー。
    pub berr_from: u32,
    pub ack: IrqAck,
    pub acked: Vec<u8>,
    pub resets: u32,
    /// 読んだ番地の記録。
    pub rlog: Vec<u32>,
    pub cop: Cop,
}

impl Mem {
    pub fn new() -> Self {
        let mut m = Mem {
            ram: vec![0; 0x20000],
            berr_from: 0x20000,
            ack: IrqAck::Auto,
            acked: vec![],
            resets: 0,
            rlog: vec![],
            cop: Cop::new(),
        };
        // ベクタ n は 0x4000 + n*0x10 へ
        for v in 2..256u32 {
            m.w32(v * 4, 0x4000 + v * 0x10);
        }
        m.w32(0, 0x8000);
        m.w32(4, 0x1000);
        m
    }
    pub fn w16(&mut self, a: u32, v: u16) {
        self.ram[a as usize] = (v >> 8) as u8;
        self.ram[a as usize + 1] = v as u8;
    }
    pub fn w32(&mut self, a: u32, v: u32) {
        self.w16(a, (v >> 16) as u16);
        self.w16(a + 2, v as u16);
    }
    pub fn r16(&self, a: u32) -> u16 {
        ((self.ram[a as usize] as u16) << 8) | self.ram[a as usize + 1] as u16
    }
    pub fn r32(&self, a: u32) -> u32 {
        ((self.r16(a) as u32) << 16) | self.r16(a + 2) as u32
    }
    pub fn code(&mut self, at: u32, words: &[u16]) {
        for (i, w) in words.iter().enumerate() {
            self.w16(at + i as u32 * 2, *w);
        }
    }
    fn ok(&self, a: u32) -> bool {
        a < self.berr_from && (a as usize) < self.ram.len()
    }
}

impl Bus for Mem {
    fn read8(&mut self, a: u32) -> Result<u8, BusError> {
        if !self.ok(a) {
            return Err(BusError);
        }
        self.rlog.push(a);
        Ok(self.ram[a as usize])
    }
    fn read16(&mut self, a: u32) -> Result<u16, BusError> {
        assert_eq!(a & 1, 0, "CPU は奇数番地のワードアクセスを出さない");
        if !self.ok(a) {
            return Err(BusError);
        }
        self.rlog.push(a);
        Ok(self.r16(a))
    }
    fn write8(&mut self, a: u32, v: u8) -> Result<(), BusError> {
        if !self.ok(a) {
            return Err(BusError);
        }
        self.ram[a as usize] = v;
        Ok(())
    }
    fn write16(&mut self, a: u32, v: u16) -> Result<(), BusError> {
        assert_eq!(a & 1, 0, "CPU は奇数番地のワードアクセスを出さない");
        if !self.ok(a) {
            return Err(BusError);
        }
        self.w16(a, v);
        Ok(())
    }
    fn irq_ack(&mut self, level: u8) -> IrqAck {
        self.acked.push(level);
        self.ack
    }
    fn reset_out(&mut self) {
        self.resets += 1;
    }

    fn cop_present(&mut self, cpid: u8) -> bool {
        self.cop.present && cpid == self.cop.id
    }
    fn cop_read(&mut self, cpid: u8, reg: u8, size: u8) -> u32 {
        let c = &mut self.cop;
        assert!(c.present && cpid == c.id, "つながっていないコプロセッサを読んだ");
        assert!(matches!(size, 1 | 2 | 4));
        let v = match reg {
            0x00 => c.responses.pop_front().unwrap_or(c.idle) as u32,
            0x04 => c.save.pop_front().unwrap_or(0) as u32,
            0x06 => c.restore_reply.unwrap_or(c.restore) as u32,
            0x10 => {
                let mut v = 0u32;
                for _ in 0..size {
                    v = (v << 8) | c.operand.pop_front().expect("オペランド CIR に読ませるデータが足りない") as u32;
                }
                v
            }
            0x14 => c.regsel as u32,
            0x18 => c.iaddr,
            _ => panic!("読めない CIR ${:02X}", reg),
        };
        c.log.push(Cir::R(reg, size, v));
        v
    }
    fn cop_write(&mut self, cpid: u8, reg: u8, size: u8, val: u32) {
        let c = &mut self.cop;
        assert!(c.present && cpid == c.id, "つながっていないコプロセッサへ書いた");
        assert!(matches!(size, 1 | 2 | 4));
        if size < 4 {
            assert_eq!(val >> (8 * size as u32), 0, "値がバイト数からはみ出している");
        }
        if reg == 0x06 {
            c.restore = val as u16;
        }
        c.log.push(Cir::W(reg, size, val));
    }
}

/// ベクタ n の飛び先（VBR = 0 のとき）。
#[allow(non_snake_case)]
pub fn VEC(n: u32) -> u32 {
    0x4000 + n * 0x10
}

/// 68EC030 を、$1000 に `code` を置いてリセットした状態にする（ISP = $8000）。
pub fn boot(code: &[u16]) -> (Cpu, Mem) {
    let mut m = Mem::new();
    m.code(0x1000, code);
    let mut c = Cpu::with_type(CpuType::M68EC030);
    c.reset(&mut m);
    (c, m)
}

/// コプロセッサ（cpID 1）つきで起動する。`responses` は応答 CIR の台本。
pub fn cop_boot(code: &[u16], responses: &[u16]) -> (Cpu, Mem) {
    let (c, mut m) = boot(code);
    m.cop.present = true;
    m.cop.responses = responses.iter().copied().collect();
    (c, m)
}

/// ユーザーモードへ切り替える（リセット直後の状態から）。
pub fn user_mode(c: &mut Cpu, usp: u32) {
    c.isp = c.a[7];
    c.ssp = c.a[7];
    c.usp = usp;
    c.a[7] = usp;
    c.sr = 0x0000;
}
