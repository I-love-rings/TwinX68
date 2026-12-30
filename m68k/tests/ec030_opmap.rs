//! MC68EC030 モードのテスト（その 3）: 全オペコード（$0000〜$EFFF）について、
//! 不当命令になるかどうかを、ここに書いた 68030 の命令表と突き合わせる。
//!
//! 命令表は M68000 Family Programmer's Reference Manual の命令ごとの
//! 「有効なアドレッシングモード」から起こしたもので、CPU コアの実装とは独立している。
//! 拡張ワードはすべて 0 にして 1 命令だけ実行し、不当命令例外（ベクタ 4）へ飛んだかどうかを見る。

use m68k::{Bus, BusError, Cpu, CpuType, IrqAck};

struct Mem(Vec<u8>);

impl Bus for Mem {
    fn read8(&mut self, a: u32) -> Result<u8, BusError> {
        Ok(self.0[a as usize & 0xFFFF])
    }
    fn read16(&mut self, a: u32) -> Result<u16, BusError> {
        let a = a as usize & 0xFFFF;
        Ok(((self.0[a] as u16) << 8) | self.0[(a + 1) & 0xFFFF] as u16)
    }
    fn write8(&mut self, a: u32, v: u8) -> Result<(), BusError> {
        self.0[a as usize & 0xFFFF] = v;
        Ok(())
    }
    fn write16(&mut self, a: u32, v: u16) -> Result<(), BusError> {
        let a = a as usize & 0xFFFF;
        self.0[a] = (v >> 8) as u8;
        self.0[(a + 1) & 0xFFFF] = v as u8;
        Ok(())
    }
    fn irq_ack(&mut self, _l: u8) -> IrqAck {
        IrqAck::Auto
    }
    fn reset_out(&mut self) {}
}

// アドレッシングモードの種類
const DN: u16 = 1 << 0;
const AN: u16 = 1 << 1;
const IND: u16 = 1 << 2;
const INC: u16 = 1 << 3;
const DEC: u16 = 1 << 4;
const D16: u16 = 1 << 5;
const IDX: u16 = 1 << 6;
const ABSW: u16 = 1 << 7;
const ABSL: u16 = 1 << 8;
const PCD: u16 = 1 << 9;
const PCX: u16 = 1 << 10;
const IMM: u16 = 1 << 11;

const ALL: u16 = 0xFFF;
const DATA: u16 = ALL & !AN;
const CTRL: u16 = IND | D16 | IDX | ABSW | ABSL | PCD | PCX;
const ALT: u16 = DN | AN | IND | INC | DEC | D16 | IDX | ABSW | ABSL;
const DALT: u16 = ALT & !AN;
const MALT: u16 = DALT & !DN;
const CALT: u16 = CTRL & !(PCD | PCX);

fn kind(mode: u16, reg: u16) -> u16 {
    match mode {
        0 => DN,
        1 => AN,
        2 => IND,
        3 => INC,
        4 => DEC,
        5 => D16,
        6 => IDX,
        _ => match reg {
            0 => ABSW,
            1 => ABSL,
            2 => PCD,
            3 => PCX,
            4 => IMM,
            _ => 0,
        },
    }
}

/// 68030 で有効な命令かどうか（BKPT は不当命令例外になるので、ここでは無効に数える）。
fn valid030(op: u16) -> bool {
    let mode = (op >> 3) & 7;
    let reg = op & 7;
    let ea = kind(mode, reg);
    let is = |set: u16| ea & set != 0;
    let size = (op >> 6) & 3;
    let opmode = (op >> 6) & 7;
    match op >> 12 {
        0x0 => {
            if op & 0x0100 != 0 {
                if mode == 1 {
                    return true; // MOVEP
                }
                return if size == 0 { is(DATA) } else { is(DALT) }; // BTST / BCHG BCLR BSET
            }
            match (op >> 9) & 7 {
                // ORI / ANDI / EORI（CCR・SR 向けを含む）、CHK2・CMP2、CAS.B
                k @ (0 | 1 | 5) => {
                    if size < 3 {
                        is(DALT) || (size < 2 && ea == IMM)
                    } else if k == 5 {
                        is(MALT) // CAS.B
                    } else {
                        is(CTRL) // CHK2 / CMP2
                    }
                }
                // SUBI、CHK2・CMP2.L
                2 => {
                    if size < 3 {
                        is(DALT)
                    } else {
                        is(CTRL)
                    }
                }
                // ADDI。サイズ 3 は CALLM / RTM（68020 専用）
                3 => size < 3 && is(DALT),
                // ビット番号が即値のビット操作
                4 => {
                    if size == 0 {
                        is(DATA & !IMM)
                    } else {
                        is(DALT)
                    }
                }
                // CMPI（68020 以降は PC 相対も可）、CAS.W / CAS2.W
                6 => {
                    if size < 3 {
                        is(DALT | PCD | PCX)
                    } else {
                        is(MALT) || ea == IMM
                    }
                }
                // MOVES、CAS.L / CAS2.L
                _ => {
                    if size < 3 {
                        is(MALT)
                    } else {
                        is(MALT) || ea == IMM
                    }
                }
            }
        }
        0x1 | 0x2 | 0x3 => {
            let dst = kind((op >> 6) & 7, (op >> 9) & 7);
            if op >> 12 == 1 {
                is(DATA) && dst & DALT != 0
            } else {
                is(ALL) && dst & ALT != 0
            }
        }
        0x4 => {
            if op & 0x0100 != 0 {
                return match size {
                    0 | 2 => is(DATA),                         // CHK.L / CHK.W
                    3 => is(CTRL) || op & 0xFFF8 == 0x49C0,    // LEA / EXTB.L
                    _ => false,
                };
            }
            match (op >> 9) & 7 {
                0 | 1 => is(DALT), // NEGX / MOVE SR,<ea> / CLR / MOVE CCR,<ea>
                2 | 3 => {
                    // NEG / NOT / MOVE <ea>,CCR / MOVE <ea>,SR
                    if size < 3 {
                        is(DALT)
                    } else {
                        is(DATA)
                    }
                }
                4 => match size {
                    0 => is(DALT) || mode == 1,          // NBCD / LINK.L
                    1 => mode == 0 || is(CTRL),          // SWAP / PEA（モード 1 は BKPT）
                    _ => mode == 0 || is(CALT | DEC),    // EXT / MOVEM レジスタ → メモリ
                },
                5 => match size {
                    0 => is(DATA),                        // TST.B
                    3 => is(DALT),                        // TAS（$4AFC は ILLEGAL）
                    _ => is(ALL),                         // TST.W / TST.L
                },
                6 => {
                    if size < 2 {
                        is(DATA) // MULx.L / DIVx.L
                    } else {
                        is(CTRL | INC) // MOVEM メモリ → レジスタ
                    }
                }
                _ => match size {
                    1 => match op & 0x3F {
                        0x00..=0x2F => true,                      // TRAP / LINK / UNLK / MOVE USP
                        0x30..=0x37 => true,                      // RESET NOP STOP RTE RTD RTS TRAPV RTR
                        0x3A | 0x3B => true,                      // MOVEC
                        _ => false,
                    },
                    2 | 3 => is(CTRL), // JSR / JMP
                    _ => false,
                },
            }
        }
        0x5 => {
            if size == 3 {
                // DBcc / TRAPcc / Scc
                mode == 1 || (mode == 7 && (2..=4).contains(&reg)) || is(DALT)
            } else {
                // ADDQ / SUBQ
                is(ALT) && !(size == 0 && ea == AN)
            }
        }
        0x6 => true,
        0x7 => op & 0x0100 == 0,
        0x8 | 0xC => {
            let c = op >> 12 == 0xC;
            match opmode {
                3 | 7 => is(DATA),     // DIVU DIVS / MULU MULS
                0..=2 => is(DATA),     // OR / AND <ea>,Dn
                4 => mode <= 1 || is(MALT), // SBCD / ABCD
                5 => {
                    // PACK（$8）、EXG Dn,Dn・EXG An,An（$C）
                    mode <= 1 || is(MALT)
                }
                _ => {
                    // UNPK（$8）、EXG Dn,An（$C。モード 0 は無い）
                    if mode == 0 {
                        !c
                    } else {
                        mode == 1 || is(MALT)
                    }
                }
            }
        }
        0x9 | 0xD => match opmode {
            3 | 7 => is(ALL),                               // SUBA / ADDA
            0..=2 => is(ALL) && !(opmode == 0 && ea == AN), // <ea>,Dn
            _ => mode <= 1 || is(MALT),                     // SUBX ADDX / Dn,<ea>
        },
        0xB => match opmode {
            3 | 7 => is(ALL),                               // CMPA
            0..=2 => is(ALL) && !(opmode == 0 && ea == AN), // CMP
            _ => mode == 1 || is(DALT),                     // CMPM / EOR
        },
        0xE => {
            if size < 3 {
                return true;
            }
            if op & 0x0800 == 0 {
                return is(MALT); // メモリのシフト・ローテート
            }
            match (op >> 8) & 7 {
                0 | 1 | 3 | 5 => is(DN | CTRL), // BFTST BFEXTU BFEXTS BFFFO
                _ => is(DN | CALT),             // BFCHG BFCLR BFSET BFINS
            }
        }
        _ => false,
    }
}

#[test]
fn opcode_map_matches_68030_table() {
    let mut mem = Mem(vec![0; 0x10000]);
    let vec_addr = |n: u32| 0x8000 + n * 16;
    let mut bad = Vec::new();
    let (mut n_valid, mut n_invalid) = (0, 0);
    for op in 0..0xF000u32 {
        let op = op as u16;
        // $4AFC（ILLEGAL）と BKPT は命令としては定義されているが、結果は不当命令例外
        let expect_valid = valid030(op) && op != 0x4AFC;
        for b in mem.0.iter_mut() {
            *b = 0;
        }
        for v in 0..64u32 {
            let h = vec_addr(v);
            let _ = mem.write16(v * 4 + 2, h as u16);
        }
        let _ = mem.write16(0x1000, op);
        let mut cpu = Cpu::with_type(CpuType::M68EC030);
        cpu.sr = 0x2700;
        cpu.pc = 0x1000;
        for i in 0..8 {
            cpu.d[i] = 0x0001_0002;
            cpu.a[i] = 0x4000 + i as u32 * 0x100;
        }
        cpu.step(&mut mem, 0);
        assert!(!cpu.halted, "{:04X}", op);
        let got_valid = if op >> 12 == 0xA {
            // A ラインはベクタ 10
            assert_eq!(cpu.pc, vec_addr(10), "{:04X}", op);
            false
        } else {
            cpu.pc != vec_addr(4)
        };
        if expect_valid {
            n_valid += 1;
        } else {
            n_invalid += 1;
        }
        if got_valid != expect_valid && bad.len() < 40 {
            bad.push(format!("{:04X}: 表={} コア={}", op, expect_valid, got_valid));
        }
    }
    assert!(bad.is_empty(), "食い違い:\n{}", bad.join("\n"));
    // 68000 の有効な命令（F ラインを除く）は 45815 個。030 ではそれより多い
    assert!(n_valid > 45815, "valid {} invalid {}", n_valid, n_invalid);
    println!("valid {} invalid {}", n_valid, n_invalid);
}

/// 表そのものの確かめ: 代表的な命令が有効・無効のどちらに入っているか。
#[test]
fn opcode_table_spot_checks() {
    for op in [
        0x49C0u16, // EXTB.L D0
        0x4808,    // LINK.L A0
        0x4E74,    // RTD
        0x4E7A,    // MOVEC
        0x4E7B,
        0x42C0,    // MOVE CCR,D0
        0x4C00,    // MULU.L D0
        0x4C7C,    // DIVU.L #imm
        0x4100,    // CHK.L D0,D0
        0x4A88,    // TST.L A0
        0x4A7A,    // TST.W (d16,PC)
        0x4A3C,    // TST.B #imm
        0x0C3A,    // CMPI.B #imm,(d16,PC)
        0x00D0,    // CMP2.B (A0)
        0x04FB,    // CMP2.L (d8,PC,Xn)
        0x0AD0,    // CAS.B (A0)
        0x0CFC,    // CAS2.W
        0x0EFC,    // CAS2.L
        0x0E10,    // MOVES.B (A0)
        0x8140,    // PACK D0,D0
        0x8188,    // UNPK -(A0),-(A0)
        0x50FA,    // TRAPT.W
        0x50FC,    // TRAPT
        0xE8C0,    // BFTST D0
        0xE8FA,    // BFTST (d16,PC)
        0xEFD0,    // BFINS (A0)
        0x60FF,    // BRA.L
    ] {
        assert!(valid030(op), "{:04X} は有効のはず", op);
    }
    for op in [
        0x06C0u16, // RTM D0（68020 専用）
        0x06D0,    // CALLM（68020 専用）
        0x4848,    // BKPT
        0x4AFA,    // BGND（CPU32）
        0x4A08,    // TST.B A0
        0x4E78,    // 未定義
        0x4E7C,
        0x0AFC,    // CAS.B に CAS2 は無い
        0x00C0,    // CMP2 Dn
        0x00FC,
        0x0E00,    // MOVES Dn
        0x0CC0,    // CAS.W Dn
        0x4C08,    // MULU.L An
        0x50FD,    // TRAPcc の形だがレジスタ 5
        0xEFFA,    // BFINS (d16,PC)
        0xE8D8,    // BFTST (A0)+
        0xE8FC,    // BFTST #imm
        0xC180,    // EXG のモード 0（オペモード 6）
        0x7100,    // MOVEQ のビット 8
        0x4140,    // CHK のサイズ 01
    ] {
        assert!(!valid030(op), "{:04X} は無効のはず", op);
    }
}
