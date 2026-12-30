//! 全 65536 オペコードについて、不当命令になるかどうかを公式の命令マップ
//! （SingleStepTests/680x0 の map/68000.official.json）と突き合わせる。
//!
//! 使い方: cargo run --release --example opmap -- [map.json]

use m68k::{Bus, BusError, Cpu, IrqAck};

struct Mem(Vec<u8>);

impl Bus for Mem {
    fn read8(&mut self, a: u32) -> Result<u8, BusError> {
        Ok(self.0[a as usize])
    }
    fn read16(&mut self, a: u32) -> Result<u16, BusError> {
        Ok(((self.0[a as usize] as u16) << 8) | self.0[(a as usize + 1) & 0xFF_FFFF] as u16)
    }
    fn write8(&mut self, a: u32, v: u8) -> Result<(), BusError> {
        self.0[a as usize] = v;
        Ok(())
    }
    fn write16(&mut self, a: u32, v: u16) -> Result<(), BusError> {
        self.0[a as usize] = (v >> 8) as u8;
        self.0[(a as usize + 1) & 0xFF_FFFF] = v as u8;
        Ok(())
    }
    fn irq_ack(&mut self, _l: u8) -> IrqAck {
        IrqAck::Auto
    }
    fn reset_out(&mut self) {}
}

fn main() {
    let path = std::env::args().nth(1).unwrap_or("Z:/TEMP/x68k-build/harte/map/68000.official.json".into());
    let map: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut mem = Mem(vec![0; 1 << 24]);
    let mut bad = 0;
    let (mut n_valid, mut n_invalid) = (0, 0);
    for op in 0..=0xFFFFu32 {
        let official = map[format!("{:04x}", op)].as_str().unwrap();
        let expect_invalid = official == "None";
        for b in mem.0[..0x10000].iter_mut() {
            *b = 0;
        }
        // 例外ベクタ: n 番は 0x8000 + n*16 へ
        for v in 0..64u32 {
            let h = 0x8000 + v * 16;
            let _ = mem.write16(v * 4, (h >> 16) as u16);
            let _ = mem.write16(v * 4 + 2, h as u16);
        }
        let _ = mem.write16(0x1000, op as u16);
        let mut cpu = Cpu::new();
        cpu.sr = 0x2700;
        cpu.pc = 0x1000;
        for i in 0..8 {
            cpu.d[i] = 0x0001_0002;
            cpu.a[i] = 0x4000 + i as u32 * 0x100;
        }
        cpu.step(&mut mem, 0);
        let got_invalid = cpu.pc == 0x8000 + 4 * 16 || cpu.pc == 0x8000 + 10 * 16 || cpu.pc == 0x8000 + 11 * 16;
        if expect_invalid {
            n_invalid += 1;
        } else {
            n_valid += 1;
        }
        if got_invalid != expect_invalid {
            bad += 1;
            if bad <= 60 {
                println!("{:04x}: official={} / core={}", op, official, if got_invalid { "invalid" } else { "valid" });
            }
        }
    }
    println!("valid {} invalid {} mismatches {}", n_valid, n_invalid, bad);
}
