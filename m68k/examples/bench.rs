//! 速度の目安を測る。DBRA のループを回して、実時間 1 秒あたり何クロック分進むかを出す。

use m68k::{Bus, BusError, Cpu, IrqAck};

struct Mem(Vec<u8>);

impl Bus for Mem {
    fn read8(&mut self, a: u32) -> Result<u8, BusError> {
        Ok(self.0[a as usize & 0xFFFF])
    }
    fn read16(&mut self, a: u32) -> Result<u16, BusError> {
        let a = a as usize & 0xFFFF;
        Ok(((self.0[a] as u16) << 8) | self.0[a + 1] as u16)
    }
    fn write8(&mut self, a: u32, v: u8) -> Result<(), BusError> {
        self.0[a as usize & 0xFFFF] = v;
        Ok(())
    }
    fn write16(&mut self, a: u32, v: u16) -> Result<(), BusError> {
        let a = a as usize & 0xFFFF;
        self.0[a] = (v >> 8) as u8;
        self.0[a + 1] = v as u8;
        Ok(())
    }
    fn irq_ack(&mut self, _l: u8) -> IrqAck {
        IrqAck::Auto
    }
    fn reset_out(&mut self) {}
}

fn main() {
    let mut m = Mem(vec![0; 0x10002]);
    // 0: SSP=$8000, PC=$1000
    let prog: [u16; 10] = [
        0x41F8, 0x2000, // LEA $2000.w,A0
        0x3018, //        MOVE.W (A0)+,D0
        0xD240, //        ADD.W D0,D1
        0x3101, //        MOVE.W D1,-(A0)
        0xE359, //        ROL.W #1,D1
        0x51CA, 0xFFF6, // DBRA D2,(-10)
        0x60F0, //        BRA.S 先頭へ
        0x4E71,
    ];
    m.0[2] = 0x80;
    m.0[6] = 0x10;
    for (i, w) in prog.iter().enumerate() {
        m.0[0x1000 + i * 2] = (w >> 8) as u8;
        m.0[0x1001 + i * 2] = *w as u8;
    }
    let mut c = Cpu::new();
    c.reset(&mut m);
    let t = std::time::Instant::now();
    let mut cyc = 0u64;
    let mut n = 0u64;
    while n < 200_000_000 {
        cyc += c.step(&mut m, 0) as u64;
        n += 1;
    }
    let s = t.elapsed().as_secs_f64();
    println!("{} 命令 / {:.2} 秒 = {:.0} MIPS、{:.0} MHz 相当（10MHz の {:.0} 倍）", n, s, n as f64 / s / 1e6, cyc as f64 / s / 1e6, cyc as f64 / s / 1e7);
}
