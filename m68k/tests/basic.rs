//! SingleStepTests に含まれない動作（割り込み・STOP・トレース・特権違反・バスエラーなど）のテスト。

use m68k::{Bus, BusError, Cpu, IrqAck};

struct Mem {
    ram: Vec<u8>,
    /// この番地以上はバスエラー
    berr_from: u32,
    ack: IrqAck,
    acked: Vec<u8>,
    resets: u32,
}

impl Mem {
    fn new() -> Self {
        let mut m = Mem { ram: vec![0; 0x20000], berr_from: 0x20000, ack: IrqAck::Auto, acked: vec![], resets: 0 };
        // ベクタ n は 0x4000 + n*0x10 へ
        for v in 2..256u32 {
            m.w32(v * 4, 0x4000 + v * 0x10);
        }
        m.w32(0, 0x8000);
        m.w32(4, 0x1000);
        m
    }
    fn w16(&mut self, a: u32, v: u16) {
        self.ram[a as usize] = (v >> 8) as u8;
        self.ram[a as usize + 1] = v as u8;
    }
    fn w32(&mut self, a: u32, v: u32) {
        self.w16(a, (v >> 16) as u16);
        self.w16(a + 2, v as u16);
    }
    fn r16(&self, a: u32) -> u16 {
        ((self.ram[a as usize] as u16) << 8) | self.ram[a as usize + 1] as u16
    }
    fn r32(&self, a: u32) -> u32 {
        ((self.r16(a) as u32) << 16) | self.r16(a + 2) as u32
    }
    fn code(&mut self, at: u32, words: &[u16]) {
        for (i, w) in words.iter().enumerate() {
            self.w16(at + i as u32 * 2, *w);
        }
    }
}

impl Bus for Mem {
    fn read8(&mut self, a: u32) -> Result<u8, BusError> {
        if a >= self.berr_from {
            return Err(BusError);
        }
        Ok(self.ram[a as usize])
    }
    fn read16(&mut self, a: u32) -> Result<u16, BusError> {
        assert_eq!(a & 1, 0, "CPU は奇数番地のワードアクセスを出さない");
        if a >= self.berr_from {
            return Err(BusError);
        }
        Ok(self.r16(a))
    }
    fn write8(&mut self, a: u32, v: u8) -> Result<(), BusError> {
        if a >= self.berr_from {
            return Err(BusError);
        }
        self.ram[a as usize] = v;
        Ok(())
    }
    fn write16(&mut self, a: u32, v: u16) -> Result<(), BusError> {
        assert_eq!(a & 1, 0);
        if a >= self.berr_from {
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
}

fn boot(code: &[u16]) -> (Cpu, Mem) {
    let mut m = Mem::new();
    m.code(0x1000, code);
    let mut c = Cpu::new();
    c.reset(&mut m);
    (c, m)
}

const VEC: fn(u32) -> u32 = |n| 0x4000 + n * 0x10;

#[test]
fn reset_loads_vectors() {
    let (c, _) = boot(&[0x4E71]);
    assert_eq!(c.a[7], 0x8000);
    assert_eq!(c.pc, 0x1000);
    assert_eq!(c.sr, 0x2700);
    assert!(!c.halted && !c.stopped);
}

#[test]
fn interrupt_autovector_and_mask() {
    let (mut c, mut m) = boot(&[0x4E71, 0x4E71]);
    // マスク 7 のあいだはレベル 3 を受け付けない
    assert_eq!(c.step(&mut m, 3), 4);
    assert_eq!(c.pc, 0x1002);
    c.sr = 0x2200;
    // マスク 2 ならレベル 3 が通る
    let cyc = c.step(&mut m, 3);
    assert_eq!(cyc, 44);
    assert_eq!(m.acked, vec![3]);
    assert_eq!(c.pc, VEC(27));
    assert_eq!(c.sr, 0x2300);
    assert_eq!(c.a[7], 0x8000 - 6);
    assert_eq!(m.r16(0x8000 - 6), 0x2200);
    assert_eq!(m.r32(0x8000 - 4), 0x1002);
    // 同じレベルは、マスクが上がったのでもう入らない
    m.code(VEC(27), &[0x4E71]);
    c.step(&mut m, 3);
    assert_eq!(c.pc, VEC(27) + 2);
}

#[test]
fn interrupt_vectored_and_spurious() {
    let (mut c, mut m) = boot(&[0x4E71]);
    c.sr = 0x2000;
    m.ack = IrqAck::Vector(0x40);
    c.step(&mut m, 6);
    assert_eq!(c.pc, VEC(0x40));
    assert_eq!(c.sr, 0x2600);

    let (mut c, mut m) = boot(&[0x4E71]);
    c.sr = 0x2000;
    m.ack = IrqAck::Spurious;
    c.step(&mut m, 1);
    assert_eq!(c.pc, VEC(24));
}

#[test]
fn nmi_is_edge_triggered() {
    let (mut c, mut m) = boot(&[0x4E71]);
    m.code(VEC(31), &[0x4E71, 0x4E71, 0x4E71]);
    // マスク 7 でもレベル 7 は入る
    c.step(&mut m, 7);
    assert_eq!(c.pc, VEC(31));
    // 7 のままなら再度は入らない
    c.step(&mut m, 7);
    assert_eq!(c.pc, VEC(31) + 2);
    // いったん下がってから上がれば入る
    c.step(&mut m, 0);
    c.step(&mut m, 7);
    assert_eq!(c.pc, VEC(31));
}

#[test]
fn stop_waits_for_interrupt() {
    // STOP #$2000
    let (mut c, mut m) = boot(&[0x4E72, 0x2000, 0x4E71]);
    c.step(&mut m, 0);
    assert!(c.stopped);
    assert_eq!(c.sr, 0x2000);
    assert_eq!(c.pc, 0x1004);
    assert_eq!(c.step(&mut m, 0), 4);
    assert!(c.stopped);
    c.step(&mut m, 2);
    assert!(!c.stopped);
    assert_eq!(c.pc, VEC(26));
    // 戻り番地は STOP の次
    assert_eq!(m.r32(c.a[7] + 2), 0x1004);
}

#[test]
fn trace_exception_after_instruction() {
    let (mut c, mut m) = boot(&[0x4E71, 0x4E71]);
    c.sr = 0xA700;
    let cyc = c.step(&mut m, 0);
    assert_eq!(cyc, 4 + 34);
    assert_eq!(c.pc, VEC(9));
    assert_eq!(c.sr, 0x2700);
    assert_eq!(m.r16(c.a[7]), 0xA700);
    assert_eq!(m.r32(c.a[7] + 2), 0x1002);
}

#[test]
fn privilege_violation_in_user_mode() {
    // MOVE #$2700,SR
    let (mut c, mut m) = boot(&[0x46FC, 0x2700]);
    // ユーザーモードへ
    c.usp = 0x7000;
    c.ssp = c.a[7];
    c.a[7] = c.usp;
    c.sr = 0x0000;
    let cyc = c.step(&mut m, 0);
    assert_eq!(cyc, 34);
    assert_eq!(c.pc, VEC(8));
    assert_eq!(c.sr, 0x2000);
    assert_eq!(c.a[7], 0x8000 - 6);
    assert_eq!(c.usp, 0x7000);
    assert_eq!(m.r16(c.a[7]), 0x0000);
    // 積まれる PC は違反した命令自身
    assert_eq!(m.r32(c.a[7] + 2), 0x1000);
}

#[test]
fn illegal_and_line_emulators() {
    for (op, vec) in [(0x4AFCu16, 4u32), (0xA123, 10), (0xF123, 11), (0x4E7B, 4), (0x06C0, 4)] {
        let (mut c, mut m) = boot(&[op]);
        let cyc = c.step(&mut m, 0);
        assert_eq!(cyc, 34, "op {:04x}", op);
        assert_eq!(c.pc, VEC(vec), "op {:04x}", op);
        assert_eq!(m.r32(c.a[7] + 2), 0x1000);
    }
}

#[test]
fn trap_pushes_next_pc() {
    let (mut c, mut m) = boot(&[0x4E4F]);
    let cyc = c.step(&mut m, 0);
    assert_eq!(cyc, 34);
    assert_eq!(c.pc, VEC(47));
    assert_eq!(m.r32(c.a[7] + 2), 0x1002);
}

#[test]
fn bus_error_read_frame() {
    // MOVE.W $00030000,D0
    let (mut c, mut m) = boot(&[0x3039, 0x0003, 0x0000]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(2));
    assert!(!c.halted);
    let sp = c.a[7];
    assert_eq!(sp, 0x8000 - 14);
    let status = m.r16(sp);
    assert_eq!(status & 0x1F, 0x10 | 5, "読み出し・スーパーバイザデータ");
    assert_eq!(status & 0xFFE0, 0x3039 & 0xFFE0);
    assert_eq!(m.r32(sp + 2), 0x0003_0000);
    assert_eq!(m.r16(sp + 6), 0x3039);
    assert_eq!(m.r16(sp + 8), 0x2700);
}

/// 積まれる PC は命令の先頭ではなく、2〜10 バイト先（SingleStepTests/m68000 の値）。
#[test]
fn bus_error_stacked_pc() {
    let cases: &[(&[u16], u32)] = &[
        (&[0x3215], 2),                         // MOVE.W (A5),D1
        (&[0x3225], 4),                         // MOVE.W -(A5),D1
        (&[0x2225], 2),                         // MOVE.L -(A5),D1
        (&[0x322D, 0x0010], 2),                 // MOVE.W 16(A5),D1
        (&[0x3239, 0x0003, 0x0000], 6),         // MOVE.W $30000,D1
        (&[0x3A81], 4),                         // MOVE.W D1,(A5)
        (&[0x33C1, 0x0003, 0x0000], 6),         // MOVE.W D1,$30000
        (&[0x4A15], 2),                         // TST.B (A5)
        (&[0x0C55, 0x1234], 4),                 // CMPI.W #$1234,(A5)
        (&[0x4CD5, 0x0003], 6),                 // MOVEM.L (A5),D0-D1
    ];
    for (code, off) in cases {
        let (mut c, mut m) = boot(code);
        c.a[5] = 0x0003_0100;
        let start = c.pc;
        c.step(&mut m, 0);
        assert_eq!(c.pc, VEC(2), "{:04X?}", code);
        assert_eq!(m.r32(c.a[7] + 10), start + off, "{:04X?}", code);
    }
}

/// ボードの有無を調べる受け側「8 バイト捨てて rte」で、読み出しの次の命令へ進む。
#[test]
fn bus_error_probe_resumes() {
    let (mut c, mut m) = boot(&[0x3215, 0x7201]); // MOVE.W (A5),D1 / MOVEQ #1,D1
    c.a[5] = 0x0003_0100;
    let start = c.pc;
    c.step(&mut m, 0);
    c.a[7] += 8;
    c.pc = 0x1800;
    m.write16(0x1800, 0x4E73).unwrap();
    c.step(&mut m, 0);
    assert_eq!(c.pc, start + 2);
}

#[test]
fn bus_error_write_frame() {
    // MOVE.B D0,$00030001
    let (mut c, mut m) = boot(&[0x13C0, 0x0003, 0x0001]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(2));
    let sp = c.a[7];
    assert_eq!(m.r16(sp) & 0x1F, 5, "書き込み・スーパーバイザデータ");
    assert_eq!(m.r32(sp + 2), 0x0003_0001);
}

#[test]
fn bus_error_on_fetch() {
    // JMP $00030000 のあと、飛び先のフェッチでバスエラー
    let (mut c, mut m) = boot(&[0x4EF9, 0x0003, 0x0000]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x0003_0000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(2));
    let sp = c.a[7];
    assert_eq!(m.r16(sp) & 0x1F, 0x10 | 6, "読み出し・スーパーバイザプログラム");
    assert_eq!(m.r32(sp + 2), 0x0003_0000);
}

#[test]
fn address_error_vector() {
    // MOVE.W $00001001,D0
    let (mut c, mut m) = boot(&[0x3039, 0x0000, 0x1001]);
    let cyc = c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(3));
    assert_eq!(m.r32(c.a[7] + 2), 0x1001);
    assert_eq!(cyc, 4 * 3 + 50 - 4);
}

#[test]
fn double_fault_halts() {
    // スタックがバスエラー領域にある状態でバスエラー
    let (mut c, mut m) = boot(&[0x3039, 0x0003, 0x0000]);
    c.a[7] = 0x0003_0000;
    c.step(&mut m, 0);
    assert!(c.halted);
    assert_eq!(c.step(&mut m, 0), 4);
    // リセットで復帰
    c.reset(&mut m);
    assert!(!c.halted);
    assert_eq!(c.pc, 0x1000);
}

#[test]
fn rte_to_user_mode_switches_stack() {
    // RTE
    let (mut c, mut m) = boot(&[0x4E73]);
    c.usp = 0x7000;
    c.a[7] = 0x8000 - 6;
    m.w16(0x8000 - 6, 0x0015);
    m.w32(0x8000 - 4, 0x2000);
    let cyc = c.step(&mut m, 0);
    assert_eq!(cyc, 20);
    assert_eq!(c.pc, 0x2000);
    assert_eq!(c.sr, 0x0015);
    assert_eq!(c.a[7], 0x7000);
    assert_eq!(c.ssp, 0x8000);
}

#[test]
fn reset_instruction_calls_bus() {
    let (mut c, mut m) = boot(&[0x4E70]);
    let cyc = c.step(&mut m, 0);
    assert_eq!(cyc, 132);
    assert_eq!(m.resets, 1);
    assert_eq!(c.pc, 0x1002);
}

#[test]
fn address_is_masked_to_24_bits() {
    // MOVE.W ($FF001234).L,D0 は $001234 を読む
    let (mut c, mut m) = boot(&[0x3039, 0xFF00, 0x1234]);
    m.w16(0x1234, 0xBEEF);
    c.step(&mut m, 0);
    assert_eq!(c.d[0] & 0xFFFF, 0xBEEF);
}

#[test]
fn simple_program_loop() {
    // MOVEQ #10,D0 / MOVEQ #0,D1 / loop: ADD.W D0,D1 / SUBQ.W #1,D0 / BNE loop / NOP
    let (mut c, mut m) = boot(&[0x700A, 0x7200, 0xD240, 0x5340, 0x66FA, 0x4E71]);
    let mut total = 0;
    while c.pc != 0x100A {
        total += c.step(&mut m, 0);
        assert!(total < 10000);
    }
    assert_eq!(c.d[1] & 0xFFFF, 55);
    // MOVEQ 4*2 + (ADD 4 + SUBQ 4 + BNE 10)*9 + (4 + 4 + 8)
    assert_eq!(total, 8 + 18 * 9 + 16);
}
