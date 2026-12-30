//! MC68EC030 モードのテスト（その 2）: コプロセッサインターフェース。
//!
//! 相手は `common::Cop`（台本どおりに応答 CIR を返す模擬コプロセッサ）。
//! CPU が CIR をどの順に、どの大きさで読み書きしたかを記録と突き合わせる。
//! 応答プリミティブの形式は MC68030 User's Manual の 10 章による。

mod common;
use common::Cir::{R, W};
use common::*;

const RESP: u8 = 0x00;
const CTRL: u8 = 0x02;
const SAVE: u8 = 0x04;
const RESTORE: u8 = 0x06;
const OPWORD: u8 = 0x08;
const CMD: u8 = 0x0A;
const COND: u8 = 0x0E;
const OPER: u8 = 0x10;
const REGSEL: u8 = 0x14;
const IADDR: u8 = 0x18;

/// F ライン例外（形式 $0、PC は命令の先頭）になったことを確かめる。
fn assert_fline(c: &m68k::Cpu, m: &Mem) {
    assert_eq!(c.pc, VEC(11));
    assert_eq!(c.a[7], 0x8000 - 8);
    assert_eq!(m.r32(c.a[7] + 2), 0x1000);
    assert_eq!(m.r16(c.a[7] + 6), 0x002C);
}

// ----------------------------------------------------------------------
// コプロセッサの有無
// ----------------------------------------------------------------------

#[test]
fn no_coprocessor_is_f_line() {
    // FMOVE.L D0,FP0 / FBEQ / FSAVE -(A7) / FRESTORE (A7)+ / FScc
    for code in [&[0xF200u16, 0x4000][..], &[0xF281, 0x0010], &[0xF327], &[0xF35F], &[0xF240, 0x0001]] {
        let (mut c, mut m) = boot(code);
        c.step(&mut m, 0);
        assert_fline(&c, &m);
        assert_eq!(c.sr, 0x2700);
        // Mem::cop_read / cop_write は、つながっていないと assert で落ちる
        assert!(m.cop.log.is_empty());
    }
}

#[test]
fn coprocessor_id_is_checked() {
    // cpID 1 だけがつながっている。cpID 2 の命令は F ライン例外
    let (mut c, mut m) = cop_boot(&[0xF400, 0x1234], &[0x0802]);
    c.step(&mut m, 0);
    assert_fline(&c, &m);
    assert!(m.cop.log.is_empty());
    // cpID 2 をつなげば、cpID 2 として呼ばれる
    let (mut c, mut m) = cop_boot(&[0xF400, 0x1234], &[0x0802]);
    m.cop.id = 2;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1004);
    assert_eq!(m.cop.log, vec![W(CMD, 2, 0x1234), R(RESP, 2, 0x0802)]);
}

#[test]
fn undefined_coprocessor_instruction_types() {
    // タイプ 6・7 は未定義
    for op in [0xF380u16, 0xF3C0, 0xF3FF] {
        let (mut c, mut m) = cop_boot(&[op, 0], &[]);
        c.step(&mut m, 0);
        assert_fline(&c, &m);
        assert!(m.cop.log.is_empty());
    }
}

// ----------------------------------------------------------------------
// cpGEN とヌルプリミティブ
// ----------------------------------------------------------------------

#[test]
fn cpgen_writes_command_and_reads_response() {
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x0802]);
    let regs = (c.d, c.a);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1004);
    assert_eq!(m.cop.log, vec![W(CMD, 2, 0x1234), R(RESP, 2, 0x0802)]);
    assert_eq!((c.d, c.a), regs);
    assert_eq!(c.sr, 0x2700);
}

#[test]
fn null_with_come_again_rereads_response() {
    // $8900: 処理中（CA と IA つきのヌル）
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x8900, 0x8900, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1004);
    assert_eq!(
        m.cop.log,
        vec![W(CMD, 2, 0x1234), R(RESP, 2, 0x8900), R(RESP, 2, 0x8900), R(RESP, 2, 0x0802)]
    );
}

#[test]
fn endless_busy_restarts_the_instruction() {
    for busy in [0x8900u16, 0xA400] {
        // 途中で (A0)+ を進めてから、ずっとビジー
        let (mut c, mut m) = cop_boot(&[0xF218, 0x4000], &[0x9504]);
        m.cop.idle = busy;
        c.a[0] = 0x2000;
        let cyc = c.step(&mut m, 0);
        assert!(cyc > 0);
        // 命令の先頭へ戻り、レジスタも元どおり。例外にはしない
        assert_eq!(c.pc, 0x1000);
        assert_eq!(c.a[0], 0x2000);
        assert_eq!(c.a[7], 0x8000);
        assert!(!c.halted);
        let polls = m.cop.log.iter().filter(|x| matches!(x, R(RESP, _, _))).count();
        assert!(polls > 1000 && polls < 100_000, "{}", polls);
        // 次の step で同じ命令をやり直す（コマンドを書き直す）
        m.cop.log.clear();
        m.cop.idle = 0x0802;
        c.step(&mut m, 0);
        assert_eq!(c.pc, 0x1004);
        assert_eq!(m.cop.log, vec![W(CMD, 2, 0x4000), R(RESP, 2, 0x0802)]);
    }
}

#[test]
fn pc_bit_passes_instruction_address() {
    // ヌル + PC ビット
    let (mut c, mut m) = cop_boot(&[0x4E71, 0xF200, 0x1234], &[0x4802]);
    c.step(&mut m, 0);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log, vec![W(CMD, 2, 0x1234), R(RESP, 2, 0x4802), W(IADDR, 4, 0x1002)]);
    // データ転送 + PC ビット: 命令アドレスを先に渡す
    let (mut c, mut m) = cop_boot(&[0xF201, 0x4000], &[0xD504, 0x0802]);
    c.d[1] = 0x1122_3344;
    c.step(&mut m, 0);
    assert_eq!(
        m.cop.log,
        vec![
            W(CMD, 2, 0x4000),
            R(RESP, 2, 0xD504),
            W(IADDR, 4, 0x1000),
            W(OPER, 4, 0x1122_3344),
            R(RESP, 2, 0x0802)
        ]
    );
}

#[test]
fn primitive_without_come_again_ends_the_instruction() {
    // CA なしのデータ転送: 済んだら応答を読み直さない
    let (mut c, mut m) = cop_boot(&[0xF201, 0x4000], &[0x1504]);
    m.cop.idle = 0x0000;
    c.d[1] = 0x1122_3344;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1004);
    assert_eq!(m.cop.log, vec![W(CMD, 2, 0x4000), R(RESP, 2, 0x1504), W(OPER, 4, 0x1122_3344)]);
}

// ----------------------------------------------------------------------
// EA を評価してデータを転送（メインプロセッサ → コプロセッサ）
// ----------------------------------------------------------------------

#[test]
fn ea_to_cop_from_data_register() {
    // $9504 / $9502 / $9501 : ロング・ワード・バイト
    for (resp, size, val) in [(0x9504u16, 4u8, 0x1122_3344u32), (0x9502, 2, 0x3344), (0x9501, 1, 0x44)] {
        let (mut c, mut m) = cop_boot(&[0xF201, 0x4000], &[resp, 0x0802]);
        c.d[1] = 0x1122_3344;
        c.step(&mut m, 0);
        assert_eq!(c.pc, 0x1004);
        assert_eq!(
            m.cop.log,
            vec![W(CMD, 2, 0x4000), R(RESP, 2, resp as u32), W(OPER, size, val), R(RESP, 2, 0x0802)]
        );
    }
}

#[test]
fn ea_to_cop_from_memory() {
    // ワード (A0)
    let (mut c, mut m) = cop_boot(&[0xF210, 0x5000], &[0x9502, 0x0802]);
    c.a[0] = 0x2000;
    m.w16(0x2000, 0xBEEF);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses(), vec![W(CMD, 2, 0x5000), W(OPER, 2, 0xBEEF)]);
    assert_eq!(c.a[0], 0x2000);

    // バイト (A0)+
    let (mut c, mut m) = cop_boot(&[0xF218, 0x5800], &[0x9501, 0x0802]);
    c.a[0] = 0x2000;
    m.ram[0x2000] = 0xAB;
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses(), vec![W(CMD, 2, 0x5800), W(OPER, 1, 0xAB)]);
    assert_eq!(c.a[0], 0x2001);

    // バイト (A7)+ / -(A7) : スタックポインタは 2 ずつ
    let (mut c, mut m) = cop_boot(&[0xF21F, 0x5800], &[0x9501, 0x0802]);
    c.a[7] = 0x7000;
    m.ram[0x7000] = 0xCD;
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses()[1], W(OPER, 1, 0xCD));
    assert_eq!(c.a[7], 0x7002);
    let (mut c, mut m) = cop_boot(&[0xF227, 0x5800], &[0x9501, 0x0802]);
    c.a[7] = 0x7000;
    m.ram[0x6FFE] = 0xEF;
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses()[1], W(OPER, 1, 0xEF));
    assert_eq!(c.a[7], 0x6FFE);

    // ロング (8,A0) : EA の拡張ワードはコマンドワードの後ろ
    let (mut c, mut m) = cop_boot(&[0xF228, 0x4000, 0x0008], &[0x9504, 0x0802]);
    c.a[0] = 0x2000;
    m.w32(0x2008, 0x0102_0304);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses(), vec![W(CMD, 2, 0x4000), W(OPER, 4, 0x0102_0304)]);
    assert_eq!(c.pc, 0x1006);

    // ロング (d16,PC) : 基準は d16 の番地 $1004
    let (mut c, mut m) = cop_boot(&[0xF23A, 0x4000, 0x0FFC], &[0x9504, 0x0802]);
    m.w32(0x2000, 0xA1B2_C3D4);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses()[1], W(OPER, 4, 0xA1B2_C3D4));

    // 倍精度（8 バイト）(A0)+ : 4 バイトずつ、低い番地から
    let (mut c, mut m) = cop_boot(&[0xF218, 0x5400], &[0x9608, 0x0802]);
    c.a[0] = 0x2000;
    m.w32(0x2000, 0x3FF0_0001);
    m.w32(0x2004, 0x2345_6789);
    c.step(&mut m, 0);
    assert_eq!(
        m.cop.log,
        vec![
            W(CMD, 2, 0x5400),
            R(RESP, 2, 0x9608),
            W(OPER, 4, 0x3FF0_0001),
            W(OPER, 4, 0x2345_6789),
            R(RESP, 2, 0x0802)
        ]
    );
    assert_eq!(c.a[0], 0x2008);

    // 拡張精度（12 バイト）-(A0) : 12 引いてから、低い番地から
    let (mut c, mut m) = cop_boot(&[0xF220, 0x4800], &[0x960C, 0x0802]);
    c.a[0] = 0x200C;
    for i in 0..12 {
        m.ram[0x2000 + i] = i as u8;
    }
    c.step(&mut m, 0);
    assert_eq!(
        m.cop.log_without_responses(),
        vec![W(CMD, 2, 0x4800), W(OPER, 4, 0x0001_0203), W(OPER, 4, 0x0405_0607), W(OPER, 4, 0x0809_0A0B)]
    );
    assert_eq!(c.a[0], 0x2000);
    // 奇数番地のオペランドでもよい
    let (mut c, mut m) = cop_boot(&[0xF210, 0x4000], &[0x9504, 0x0802]);
    c.a[0] = 0x2001;
    m.ram[0x2001..0x2005].copy_from_slice(&[9, 8, 7, 6]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses()[1], W(OPER, 4, 0x0908_0706));
}

#[test]
fn ea_to_cop_immediate() {
    // 倍精度の即値
    let (mut c, mut m) = cop_boot(&[0xF23C, 0x5400, 0x3FF0, 0x1234, 0x5678, 0x9ABC], &[0x9608, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(
        m.cop.log_without_responses(),
        vec![W(CMD, 2, 0x5400), W(OPER, 4, 0x3FF0_1234), W(OPER, 4, 0x5678_9ABC)]
    );
    assert_eq!(c.pc, 0x100C);
    // バイトの即値は 1 ワードの下位バイト
    let (mut c, mut m) = cop_boot(&[0xF23C, 0x5800, 0xFF12], &[0x9501, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses()[1], W(OPER, 1, 0x12));
    assert_eq!(c.pc, 0x1006);
    // ワード
    let (mut c, mut m) = cop_boot(&[0xF23C, 0x5000, 0x1234], &[0x9502, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses()[1], W(OPER, 2, 0x1234));
    assert_eq!(c.pc, 0x1006);
    // ロング（$9704: FMOVE.L #imm,FPCR）
    let (mut c, mut m) = cop_boot(&[0xF23C, 0x9000, 0x0000, 0x0030], &[0x9704, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses()[1], W(OPER, 4, 0x30));
    assert_eq!(c.pc, 0x1008);
    // 拡張精度（12 バイト）
    let (mut c, mut m) = cop_boot(&[0xF23C, 0x4800, 1, 2, 3, 4, 5, 6], &[0x960C, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(
        m.cop.log_without_responses(),
        vec![W(CMD, 2, 0x4800), W(OPER, 4, 0x0001_0002), W(OPER, 4, 0x0003_0004), W(OPER, 4, 0x0005_0006)]
    );
    assert_eq!(c.pc, 0x1010);
}

// ----------------------------------------------------------------------
// EA を評価してデータを転送（コプロセッサ → メインプロセッサ）
// ----------------------------------------------------------------------

#[test]
fn cop_to_ea_data_register() {
    // $B104: ロング
    let (mut c, mut m) = cop_boot(&[0xF200, 0x6000], &[0xB104, 0x0802]);
    m.cop.operand.extend([0xDE, 0xAD, 0xBE, 0xEF]);
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0xDEAD_BEEF);
    assert_eq!(
        m.cop.log,
        vec![W(CMD, 2, 0x6000), R(RESP, 2, 0xB104), R(OPER, 4, 0xDEAD_BEEF), R(RESP, 2, 0x0802)]
    );
    assert_eq!(c.sr, 0x2700);
    // $B102: ワードは下位 16 ビットだけ変える
    let (mut c, mut m) = cop_boot(&[0xF200, 0x7000], &[0xB102, 0x0802]);
    m.cop.operand.extend([0xAB, 0xCD]);
    c.d[0] = 0x1122_3344;
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0x1122_ABCD);
    assert_eq!(m.cop.log[2], R(OPER, 2, 0xABCD));
    // $B101: バイト
    let (mut c, mut m) = cop_boot(&[0xF200, 0x7800], &[0xB101, 0x0802]);
    m.cop.operand.extend([0x7F]);
    c.d[0] = 0x1122_3344;
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0x1122_337F);
    assert_eq!(m.cop.log[2], R(OPER, 1, 0x7F));
}

#[test]
fn cop_to_ea_memory() {
    // ワード (A0)
    let (mut c, mut m) = cop_boot(&[0xF210, 0x7000], &[0xB102, 0x0802]);
    m.cop.operand.extend([0x12, 0x34]);
    c.a[0] = 0x2000;
    c.step(&mut m, 0);
    assert_eq!(m.r16(0x2000), 0x1234);
    assert_eq!(m.r16(0x2002), 0);
    // バイト -(A7)
    let (mut c, mut m) = cop_boot(&[0xF227, 0x7800], &[0xB101, 0x0802]);
    m.cop.operand.extend([0x99]);
    c.a[7] = 0x7000;
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x6FFE);
    assert_eq!(m.ram[0x6FFE], 0x99);
    // 倍精度 (A0)+
    let (mut c, mut m) = cop_boot(&[0xF218, 0x7400], &[0xB208, 0x0802]);
    m.cop.operand.extend(1..=8u8);
    c.a[0] = 0x2000;
    c.step(&mut m, 0);
    assert_eq!(&m.ram[0x2000..0x2008], &[1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(c.a[0], 0x2008);
    assert_eq!(
        m.cop.log,
        vec![
            W(CMD, 2, 0x7400),
            R(RESP, 2, 0xB208),
            R(OPER, 4, 0x0102_0304),
            R(OPER, 4, 0x0506_0708),
            R(RESP, 2, 0x0802)
        ]
    );
    // 拡張精度 -(A0)
    let (mut c, mut m) = cop_boot(&[0xF220, 0x6800], &[0xB20C, 0x0802]);
    m.cop.operand.extend(1..=12u8);
    c.a[0] = 0x200C;
    c.step(&mut m, 0);
    assert_eq!(&m.ram[0x2000..0x200C], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    assert_eq!(c.a[0], 0x2000);
    // ロング ($3000).L
    let (mut c, mut m) = cop_boot(&[0xF239, 0x6000, 0x0000, 0x3000], &[0xB104, 0x0802]);
    m.cop.operand.extend([1, 2, 3, 4]);
    c.step(&mut m, 0);
    assert_eq!(m.r32(0x3000), 0x0102_0304);
    assert_eq!(c.pc, 0x1008);
}

#[test]
fn control_register_transfers_allow_address_registers() {
    // $9704: FMOVE.L A0,FPIAR
    let (mut c, mut m) = cop_boot(&[0xF208, 0x8400], &[0x9704, 0x0802]);
    c.a[0] = 0x0012_3456;
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses(), vec![W(CMD, 2, 0x8400), W(OPER, 4, 0x0012_3456)]);
    // $B304: FMOVE.L FPIAR,A1
    let (mut c, mut m) = cop_boot(&[0xF209, 0xA400], &[0xB304, 0x0802]);
    m.cop.operand.extend([0x00, 0x01, 0x23, 0x45]);
    c.step(&mut m, 0);
    assert_eq!(c.a[1], 0x0001_2345);
    // $B304: FMOVE.L FPCR,D0
    let (mut c, mut m) = cop_boot(&[0xF200, 0xB000], &[0xB304, 0x0802]);
    m.cop.operand.extend([0x00, 0x00, 0x00, 0x30]);
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0x30);
}

#[test]
fn ea_category_is_checked() {
    // プリミティブの「有効な EA」: 0 制御可変 1 データ可変 2 メモリ可変 3 可変 4 制御 5 データ 6 メモリ 7 すべて
    // EA: Dn, An, (An), (An)+, -(An), (d16,An), (d16,PC), #imm
    let eas: [(u16, &[u8]); 8] = [
        (0x00, &[1, 3, 5, 7]),
        (0x08, &[3, 7]),
        (0x10, &[0, 1, 2, 3, 4, 5, 6, 7]),
        (0x18, &[1, 2, 3, 5, 6, 7]),
        (0x20, &[1, 2, 3, 5, 6, 7]),
        (0x28, &[0, 1, 2, 3, 4, 5, 6, 7]),
        (0x3A, &[4, 5, 6, 7]),
        (0x3C, &[5, 6, 7]),
    ];
    for (ea, ok) in eas {
        for valid in 0..8u8 {
            // メインプロセッサ → コプロセッサ
            let resp = 0x9004 | ((valid as u16) << 8);
            let (mut c, mut m) = cop_boot(&[0xF200 | ea, 0x4000, 0x0010, 0x0000], &[resp, 0x0802]);
            c.a[0] = 0x2000;
            c.step(&mut m, 0);
            let last = *m.cop.log.last().unwrap();
            if ok.contains(&valid) {
                assert!(c.pc < 0x2000, "EA {:02X} valid {}", ea, valid);
                assert_eq!(last, R(RESP, 2, 0x0802), "EA {:02X} valid {}", ea, valid);
            } else {
                // 中止を伝えてから F ライン例外
                assert_eq!(last, W(CTRL, 2, 0x0001), "EA {:02X} valid {}", ea, valid);
                assert_fline(&c, &m);
                assert_eq!(c.a[0], 0x2000);
            }
            // コプロセッサ → メインプロセッサ: PC 相対と即値には書けない
            let resp = 0xB004 | ((valid as u16) << 8);
            let (mut c, mut m) = cop_boot(&[0xF200 | ea, 0x6000, 0x0010, 0x0000], &[resp, 0x0802]);
            m.cop.operand.extend([1, 2, 3, 4]);
            c.a[0] = 0x2000;
            c.step(&mut m, 0);
            let last = *m.cop.log.last().unwrap();
            if ok.contains(&valid) && ea != 0x3A && ea != 0x3C {
                assert_eq!(last, R(RESP, 2, 0x0802), "EA {:02X} valid {}", ea, valid);
            } else {
                assert_eq!(last, W(CTRL, 2, 0x0001), "EA {:02X} valid {}", ea, valid);
                assert_fline(&c, &m);
            }
        }
    }
}

// ----------------------------------------------------------------------
// コプロセッサのレジスタ複数を転送（FMOVEM）
// ----------------------------------------------------------------------

#[test]
fn multiple_registers_to_predecrement() {
    // FMOVEM FP6-FP7,-(A7) : $A10C、レジスタセレクトのビットが 2 個
    let (mut c, mut m) = cop_boot(&[0xF227, 0xE003], &[0xA10C, 0x0802]);
    m.cop.regsel = 0x0300;
    m.cop.operand.extend(0..24u8);
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x8000 - 24);
    // 最初に来たレジスタが高い番地。1 個の中は上位バイトが低い番地
    let first: Vec<u8> = (0..12).collect();
    let second: Vec<u8> = (12..24).collect();
    assert_eq!(&m.ram[0x7FF4..0x8000], &first[..]);
    assert_eq!(&m.ram[0x7FE8..0x7FF4], &second[..]);
    assert_eq!(
        m.cop.log,
        vec![
            W(CMD, 2, 0xE003),
            R(RESP, 2, 0xA10C),
            R(REGSEL, 2, 0x0300),
            R(OPER, 4, 0x0001_0203),
            R(OPER, 4, 0x0405_0607),
            R(OPER, 4, 0x0809_0A0B),
            R(OPER, 4, 0x0C0D_0E0F),
            R(OPER, 4, 0x1011_1213),
            R(OPER, 4, 0x1415_1617),
            R(RESP, 2, 0x0802)
        ]
    );
    assert_eq!(c.pc, 0x1004);
}

#[test]
fn multiple_registers_from_postincrement() {
    // FMOVEM (A7)+,FP0-FP1 : $810C
    let (mut c, mut m) = cop_boot(&[0xF21F, 0xD0C0], &[0x810C, 0x0802]);
    m.cop.regsel = 0xC000;
    c.a[7] = 0x7000;
    for i in 0..24 {
        m.ram[0x7000 + i] = 0x40 + i as u8;
    }
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x7018);
    let expect: Vec<u8> = (0..24).map(|i| 0x40 + i as u8).collect();
    assert_eq!(m.cop.operand_written(), expect);
    assert_eq!(m.cop.log[2], R(REGSEL, 2, 0xC000));
    assert_eq!(m.cop.log.len(), 3 + 6 + 1);
}

#[test]
fn multiple_registers_control_modes() {
    // FMOVEM FP0-FP2,(16,A0) : 低い番地から順に
    let (mut c, mut m) = cop_boot(&[0xF228, 0xF0E0, 0x0010], &[0xA10C, 0x0802]);
    m.cop.regsel = 0xE000;
    m.cop.operand.extend(0..36u8);
    c.a[0] = 0x2000;
    c.step(&mut m, 0);
    let expect: Vec<u8> = (0..36).collect();
    assert_eq!(&m.ram[0x2010..0x2034], &expect[..]);
    assert_eq!(c.a[0], 0x2000);
    assert_eq!(c.pc, 0x1006);
    // FMOVEM (16,A0),FP0-FP2
    let (mut c, mut m) = cop_boot(&[0xF228, 0xD0E0, 0x0010], &[0x810C, 0x0802]);
    m.cop.regsel = 0xE000;
    c.a[0] = 0x2000;
    for i in 0..36 {
        m.ram[0x2010 + i] = i as u8;
    }
    c.step(&mut m, 0);
    assert_eq!(m.cop.operand_written(), expect);
    // FMOVEM (d16,PC),FP0 も可
    let (mut c, mut m) = cop_boot(&[0xF23A, 0xD080, 0x0FFC], &[0x810C, 0x0802]);
    m.cop.regsel = 0x8000;
    for i in 0..12 {
        m.ram[0x2000 + i] = i as u8;
    }
    c.step(&mut m, 0);
    assert_eq!(m.cop.operand_written(), (0..12).collect::<Vec<u8>>());
    // レジスタが 0 個なら転送なし
    let (mut c, mut m) = cop_boot(&[0xF210, 0xF000], &[0xA10C, 0x0802]);
    m.cop.regsel = 0;
    c.a[0] = 0x2000;
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses(), vec![W(CMD, 2, 0xF000), R(REGSEL, 2, 0)]);
    assert_eq!(c.pc, 0x1004);
}

#[test]
fn multiple_registers_invalid_ea() {
    // メモリへ書く向きは (An)+ と PC 相対が不可、読む向きは -(An) が不可。レジスタと即値はどちらも不可
    for (ea, resp) in [
        (0x18u16, 0xA10Cu16),
        (0x3A, 0xA10C),
        (0x20, 0x810C),
        (0x00, 0xA10C),
        (0x00, 0x810C),
        (0x08, 0x810C),
        (0x3C, 0x810C),
    ] {
        let (mut c, mut m) = cop_boot(&[0xF200 | ea, 0xE003, 0x0000], &[resp, 0x0802]);
        m.cop.regsel = 0x0300;
        c.a[0] = 0x2000;
        c.step(&mut m, 0);
        assert_eq!(*m.cop.log.last().unwrap(), W(CTRL, 2, 0x0001), "EA {:02X} {:04X}", ea, resp);
        assert_fline(&c, &m);
        assert_eq!(c.a[0], 0x2000);
    }
}

// ----------------------------------------------------------------------
// そのほかのプリミティブ
// ----------------------------------------------------------------------

#[test]
fn transfer_single_main_register() {
    // $8C01: D1 → コプロセッサ / $8C0A: A2 → コプロセッサ
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x8C01, 0x8C0A, 0x0802]);
    c.d[1] = 0x1111_2222;
    c.a[2] = 0x3333_4444;
    c.step(&mut m, 0);
    assert_eq!(
        m.cop.log_without_responses(),
        vec![W(CMD, 2, 0x1234), W(OPER, 4, 0x1111_2222), W(OPER, 4, 0x3333_4444)]
    );
    // $AC09: コプロセッサ → A1 / $AC03: → D3
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0xAC09, 0xAC03, 0x0802]);
    m.cop.operand.extend([1, 2, 3, 4, 5, 6, 7, 8]);
    c.step(&mut m, 0);
    assert_eq!(c.a[1], 0x0102_0304);
    assert_eq!(c.d[3], 0x0506_0708);
    assert_eq!(c.pc, 0x1004);
}

#[test]
fn transfer_operation_word_and_instruction_stream() {
    // $8700: オペレーションワード
    let (mut c, mut m) = cop_boot(&[0xF205, 0x1234], &[0x8700, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses(), vec![W(CMD, 2, 0x1234), W(OPWORD, 2, 0xF205)]);
    // $8F04: 命令ストリームから 4 バイト
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234, 0xAAAA, 0xBBBB], &[0x8F04, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses()[1], W(OPER, 4, 0xAAAA_BBBB));
    assert_eq!(c.pc, 0x1008);
    // $8F02 / $8F01 / $8F06
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234, 0xAAAA, 0xBBBB], &[0x8F02, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses()[1], W(OPER, 2, 0xAAAA));
    assert_eq!(c.pc, 0x1006);
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234, 0x12CD], &[0x8F01, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses()[1], W(OPER, 1, 0xCD));
    assert_eq!(c.pc, 0x1006);
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234, 1, 2, 3], &[0x8F06, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses()[1..], [W(OPER, 4, 0x0001_0002), W(OPER, 2, 0x0003)]);
    assert_eq!(c.pc, 0x100A);
}

#[test]
fn evaluate_and_transfer_address() {
    // $8A00 : (8,A0) のアドレス
    let (mut c, mut m) = cop_boot(&[0xF228, 0x1234, 0x0008], &[0x8A00, 0x0802]);
    c.a[0] = 0x2000;
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses(), vec![W(CMD, 2, 0x1234), W(OPER, 4, 0x2008)]);
    assert_eq!(c.pc, 0x1006);
    // 制御モード以外は F ライン例外
    for ea in [0x00u16, 0x08, 0x18, 0x20, 0x3C] {
        let (mut c, mut m) = cop_boot(&[0xF200 | ea, 0x1234], &[0x8A00, 0x0802]);
        c.step(&mut m, 0);
        assert_eq!(*m.cop.log.last().unwrap(), W(CTRL, 2, 0x0001));
        assert_fline(&c, &m);
    }
}

#[test]
fn write_to_previously_evaluated_ea() {
    // $9504 で (A0)+ を読ませ、$A004 で同じ場所へ書き戻す
    let (mut c, mut m) = cop_boot(&[0xF218, 0x1234], &[0x9504, 0xA004, 0x0802]);
    m.cop.operand.extend([0x22, 0x22, 0x22, 0x22]);
    c.a[0] = 0x2000;
    m.w32(0x2000, 0x1111_1111);
    c.step(&mut m, 0);
    assert_eq!(
        m.cop.log_without_responses(),
        vec![W(CMD, 2, 0x1234), W(OPER, 4, 0x1111_1111), R(OPER, 4, 0x2222_2222)]
    );
    assert_eq!(m.r32(0x2000), 0x2222_2222);
    // (A0)+ は 1 回だけ進む
    assert_eq!(c.a[0], 0x2004);
    // データレジスタ
    let (mut c, mut m) = cop_boot(&[0xF201, 0x1234], &[0x9504, 0xA004, 0x0802]);
    m.cop.operand.extend([0, 0, 0, 5]);
    c.d[1] = 99;
    c.step(&mut m, 0);
    assert_eq!(c.d[1], 5);
    // 評価済みの EA が無ければプロトコル違反
    let (mut c, mut m) = cop_boot(&[0xF201, 0x1234], &[0xA004, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(13));
}

#[test]
fn take_address_and_transfer_data() {
    // $8504 : オペランド CIR から番地を受け取り、そこの 4 バイトを渡す
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x8504, 0x0802]);
    m.cop.operand.extend([0x00, 0x00, 0x30, 0x00]);
    m.w32(0x3000, 0xFACE_B00C);
    c.step(&mut m, 0);
    assert_eq!(
        m.cop.log_without_responses(),
        vec![W(CMD, 2, 0x1234), R(OPER, 4, 0x3000), W(OPER, 4, 0xFACE_B00C)]
    );
    // $A502 : その番地へ 2 バイト書く
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0xA502, 0x0802]);
    m.cop.operand.extend([0x00, 0x00, 0x30, 0x00, 0xAB, 0xCD]);
    c.step(&mut m, 0);
    assert_eq!(m.r16(0x3000), 0xABCD);
    assert_eq!(m.cop.log_without_responses()[1..], [R(OPER, 4, 0x3000), R(OPER, 2, 0xABCD)]);
}

#[test]
fn transfer_to_and_from_top_of_stack() {
    // $AE04 : コプロセッサ → スタック
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0xAE04, 0x0802]);
    m.cop.operand.extend([1, 2, 3, 4]);
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x7FFC);
    assert_eq!(m.r32(0x7FFC), 0x0102_0304);
    // $8E04 / $8E02 : スタック → コプロセッサ
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x8E04, 0x8E02, 0x0802]);
    c.a[7] = 0x7000;
    m.w32(0x7000, 0x0A0B_0C0D);
    m.w16(0x7004, 0x0E0F);
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x7006);
    assert_eq!(
        m.cop.log_without_responses(),
        vec![W(CMD, 2, 0x1234), W(OPER, 4, 0x0A0B_0C0D), W(OPER, 2, 0x0E0F)]
    );
}

#[test]
fn transfer_multiple_main_registers() {
    // $8600 : レジスタセレクト CIR のマスク（ビット 0 = D0 … ビット 15 = A7）
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x8600, 0x0802]);
    m.cop.regsel = 0x0103;
    c.d[0] = 0xD0;
    c.d[1] = 0xD1;
    c.a[0] = 0xA0;
    c.step(&mut m, 0);
    assert_eq!(
        m.cop.log_without_responses(),
        vec![W(CMD, 2, 0x1234), R(REGSEL, 2, 0x0103), W(OPER, 4, 0xD0), W(OPER, 4, 0xD1), W(OPER, 4, 0xA0)]
    );
    // $A600 : 逆向き
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0xA600, 0x0802]);
    m.cop.regsel = 0x4080;
    m.cop.operand.extend([0, 0, 0, 7, 0, 0, 0x60, 0]);
    c.step(&mut m, 0);
    assert_eq!(c.d[7], 7);
    assert_eq!(c.a[6], 0x6000);
}

#[test]
fn transfer_main_control_register() {
    // $8D00 : レジスタセレクト CIR が制御レジスタの番号（$801 = VBR）
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x8D00, 0x0802]);
    m.cop.regsel = 0x0801;
    c.vbr = 0x1234_0000;
    c.step(&mut m, 0);
    assert_eq!(
        m.cop.log_without_responses(),
        vec![W(CMD, 2, 0x1234), R(REGSEL, 2, 0x0801), W(OPER, 4, 0x1234_0000)]
    );
    // $AD00 : 書き込み（CACR は MOVEC と同じマスク）
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0xAD00, 0x0802]);
    m.cop.regsel = 0x0002;
    m.cop.operand.extend([0xFF; 4]);
    c.step(&mut m, 0);
    assert_eq!(c.cacr, 0x3313);
    // 無い制御レジスタは F ライン例外
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x8D00, 0x0802]);
    m.cop.regsel = 0x0003;
    c.step(&mut m, 0);
    assert_eq!(*m.cop.log.last().unwrap(), W(CTRL, 2, 0x0001));
    assert_fline(&c, &m);
}

#[test]
fn transfer_status_register_and_scanpc() {
    // $8200 : SR だけ
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x8200, 0x0802]);
    c.sr = 0x2715;
    c.step(&mut m, 0);
    assert_eq!(m.cop.log_without_responses(), vec![W(CMD, 2, 0x1234), W(OPER, 2, 0x2715)]);
    // $8300 : SR と ScanPC（コマンドワードの次）
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x8300, 0x0802]);
    c.sr = 0x2715;
    c.step(&mut m, 0);
    assert_eq!(
        m.cop.log_without_responses(),
        vec![W(CMD, 2, 0x1234), W(OPER, 2, 0x2715), W(IADDR, 4, 0x1004)]
    );
    // $A300 : コプロセッサが SR と ScanPC を書き換える
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0xA300]);
    m.cop.operand.extend([0x27, 0x1F]);
    m.cop.iaddr = 0x2000;
    c.step(&mut m, 0);
    assert_eq!(c.sr, 0x271F);
    assert_eq!(c.pc, 0x2000);
    // $A200 : SR だけ
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0xA200, 0x0802]);
    m.cop.operand.extend([0x20, 0x04]);
    c.step(&mut m, 0);
    assert_eq!(c.sr, 0x2004);
    assert_eq!(c.pc, 0x1004);
}

#[test]
fn supervisor_check() {
    // $8400 : スーパバイザなら続行
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x8400, 0x0802]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1004);
    assert_eq!(m.cop.log, vec![W(CMD, 2, 0x1234), R(RESP, 2, 0x8400), R(RESP, 2, 0x0802)]);
    // ユーザーモードなら中止して特権違反
    let (mut c, mut m) = cop_boot(&[0xF200, 0x1234], &[0x8400, 0x0802]);
    user_mode(&mut c, 0x7000);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log, vec![W(CMD, 2, 0x1234), R(RESP, 2, 0x8400), W(CTRL, 2, 0x0001)]);
    assert_eq!(c.pc, VEC(8));
    assert_eq!(m.r32(c.a[7] + 2), 0x1000);
    assert_eq!(m.r16(c.a[7] + 6), 0x0020);
}

// ----------------------------------------------------------------------
// 例外を要求するプリミティブ
// ----------------------------------------------------------------------

#[test]
fn take_pre_instruction_exception() {
    // $1C0B : F ライン例外を要求（68881 が知らないコマンドを受けたとき）
    let (mut c, mut m) = cop_boot(&[0xF200, 0x2000], &[0x1C0B]);
    c.sr = 0x2715;
    c.step(&mut m, 0);
    // 例外アクノリッジを書いてから、形式 $0 で命令の先頭を積む
    assert_eq!(m.cop.log, vec![W(CMD, 2, 0x2000), R(RESP, 2, 0x1C0B), W(CTRL, 2, 0x0002)]);
    assert_fline(&c, &m);
    assert_eq!(m.r16(c.a[7]), 0x2715);
    // ほかのベクタ（$30 = BSUN）でも同じ
    let (mut c, mut m) = cop_boot(&[0xF200, 0x2000], &[0x1C30]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(0x30));
    assert_eq!(c.a[7], 0x8000 - 8);
    assert_eq!(m.r32(c.a[7] + 2), 0x1000);
    assert_eq!(m.r16(c.a[7] + 6), 0x00C0);
}

#[test]
fn pre_instruction_exception_is_not_traced() {
    let (mut c, mut m) = cop_boot(&[0xF200, 0x2000], &[0x1C0B]);
    c.sr = 0xA700;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(11));
    assert_eq!(c.a[7], 0x8000 - 8);
    assert_eq!(c.sr, 0x2700);
    // ふつうに終わった命令はトレースされる
    let (mut c, mut m) = cop_boot(&[0xF200, 0x2000], &[0x0802]);
    c.sr = 0xA700;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(9));
    assert_eq!(m.r32(c.a[7] + 2), 0x1004);
    assert_eq!(m.r32(c.a[7] + 8), 0x1000);
}

#[test]
fn take_mid_instruction_exception() {
    // $1D30 : 形式 $9（20 バイト）。PC は ScanPC、命令アドレスつき
    let (mut c, mut m) = cop_boot(&[0xF200, 0x2000, 0x4E71], &[0x1D30]);
    m.code(VEC(0x30), &[0x4E73]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log, vec![W(CMD, 2, 0x2000), R(RESP, 2, 0x1D30), W(CTRL, 2, 0x0002)]);
    assert_eq!(c.pc, VEC(0x30));
    let sp = c.a[7];
    assert_eq!(sp, 0x8000 - 20);
    assert_eq!(m.r16(sp), 0x2700);
    assert_eq!(m.r32(sp + 2), 0x1004);
    assert_eq!(m.r16(sp + 6), 0x90C0);
    assert_eq!(m.r32(sp + 8), 0x1000);
    // RTE はフレームを捨てて ScanPC から続ける
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1004);
    assert_eq!(c.a[7], 0x8000);
}

#[test]
fn take_post_instruction_exception() {
    // $1E31 : 形式 $2。PC は次の命令
    let (mut c, mut m) = cop_boot(&[0xF200, 0x2000], &[0x1E31]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log, vec![W(CMD, 2, 0x2000), R(RESP, 2, 0x1E31), W(CTRL, 2, 0x0002)]);
    assert_eq!(c.pc, VEC(0x31));
    let sp = c.a[7];
    assert_eq!(sp, 0x8000 - 12);
    assert_eq!(m.r32(sp + 2), 0x1004);
    assert_eq!(m.r16(sp + 6), 0x20C4);
    assert_eq!(m.r32(sp + 8), 0x1000);
}

#[test]
fn invalid_primitive_is_protocol_violation() {
    // 未定義の機能コード、向きのビットが合わないヌルなど
    for resp in [0x0000u16, 0x2800, 0x0B00, 0x1F00, 0x1800, 0x8000] {
        let (mut c, mut m) = cop_boot(&[0xF200, 0x2000], &[resp]);
        c.step(&mut m, 0);
        // 中止を伝え、ベクタ 13 を形式 $9 で取る
        assert_eq!(
            m.cop.log,
            vec![W(CMD, 2, 0x2000), R(RESP, 2, resp as u32), W(CTRL, 2, 0x0001)],
            "{:04X}",
            resp
        );
        assert_eq!(c.pc, VEC(13));
        let sp = c.a[7];
        assert_eq!(sp, 0x8000 - 20);
        assert_eq!(m.r32(sp + 2), 0x1004);
        assert_eq!(m.r16(sp + 6), 0x9034);
        assert_eq!(m.r32(sp + 8), 0x1000);
    }
}

#[test]
fn bus_error_during_transfer_rewinds_registers() {
    // $9504 で (A0)+ を読むときにバスエラー
    let (mut c, mut m) = cop_boot(&[0xF218, 0x4000], &[0x9504, 0x0802]);
    m.berr_from = 0x10000;
    c.a[0] = 0x18000;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(2));
    assert_eq!(c.a[0], 0x18000);
    let sp = c.a[7];
    assert_eq!(sp, 0x8000 - 92);
    assert_eq!(m.r32(sp + 2), 0x1000);
    assert_eq!(m.r32(sp + 0x10), 0x18000);
    // FMOVEM -(A0) の途中でバスエラー: A0 は元へ戻る
    let (mut c, mut m) = cop_boot(&[0xF220, 0xE003], &[0xA10C, 0x0802]);
    m.berr_from = 0x10000;
    m.cop.regsel = 0x0300;
    m.cop.operand.extend(0..24u8);
    c.a[0] = 0x1000C;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(2));
    assert_eq!(c.a[0], 0x1000C);
}

// ----------------------------------------------------------------------
// 条件つき命令
// ----------------------------------------------------------------------

#[test]
fn cpbcc() {
    // FBcc.W（条件 3）: 成立
    let (mut c, mut m) = cop_boot(&[0xF283, 0x0010], &[0x0803]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log, vec![W(COND, 2, 0x0003), R(RESP, 2, 0x0803)]);
    assert_eq!(c.pc, 0x1012);
    // 不成立
    let (mut c, mut m) = cop_boot(&[0xF283, 0x0010], &[0x0802]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1004);
    // 後ろ向き
    let (mut c, mut m) = cop_boot(&[0xF283, 0xFFFE], &[0x0803]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1000);
    // FBcc.L
    let (mut c, mut m) = cop_boot(&[0xF2C3, 0x0000, 0x0100], &[0x0803]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1102);
    let (mut c, mut m) = cop_boot(&[0xF2C3, 0x0000, 0x0100], &[0x0802]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1006);
    // 条件は 6 ビット
    let (mut c, mut m) = cop_boot(&[0xF2BF, 0x0010], &[0x0802]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log[0], W(COND, 2, 0x003F));
    // 処理中の応答のあとで真偽が来る
    let (mut c, mut m) = cop_boot(&[0xF283, 0x0010], &[0x8900, 0x0803]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1012);
    // 条件の評価で例外（BSUN）: 分岐せず、命令の先頭を積む
    let (mut c, mut m) = cop_boot(&[0xF283, 0x0010], &[0x1C30]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log, vec![W(COND, 2, 0x0003), R(RESP, 2, 0x1C30), W(CTRL, 2, 0x0002)]);
    assert_eq!(c.pc, VEC(0x30));
    assert_eq!(m.r32(c.a[7] + 2), 0x1000);
}

#[test]
fn cpscc() {
    // FScc D0
    let (mut c, mut m) = cop_boot(&[0xF240, 0x0005], &[0x0803]);
    c.d[0] = 0x1122_3344;
    c.step(&mut m, 0);
    assert_eq!(m.cop.log, vec![W(COND, 2, 0x0005), R(RESP, 2, 0x0803)]);
    assert_eq!(c.d[0], 0x1122_33FF);
    assert_eq!(c.pc, 0x1004);
    let (mut c, mut m) = cop_boot(&[0xF240, 0x0005], &[0x0802]);
    c.d[0] = 0x1122_3344;
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0x1122_3300);
    // FScc (A0)+ / FScc (8,A0)
    let (mut c, mut m) = cop_boot(&[0xF258, 0x0005, 0xF268, 0x0005, 0x0008], &[0x0803, 0x0802]);
    c.a[0] = 0x2000;
    m.ram[0x2009] = 0x55;
    c.step(&mut m, 0);
    assert_eq!(m.ram[0x2000], 0xFF);
    assert_eq!(c.a[0], 0x2001);
    c.step(&mut m, 0);
    assert_eq!(m.ram[0x2009], 0x00);
    assert_eq!(c.pc, 0x100A);
    // 書けない EA は F ライン例外（コプロセッサには触らない）
    let (mut c, mut m) = cop_boot(&[0xF27D, 0x0005], &[0x0803]);
    c.step(&mut m, 0);
    assert_fline(&c, &m);
    assert!(m.cop.log.is_empty());
}

#[test]
fn cpdbcc() {
    // FDBcc D0,*-4 : 不成立ならカウントして分岐
    let (mut c, mut m) = cop_boot(&[0xF248, 0x0005, 0xFFFC], &[0x0802]);
    c.d[0] = 0x0001_0002;
    c.step(&mut m, 0);
    assert_eq!(m.cop.log, vec![W(COND, 2, 0x0005), R(RESP, 2, 0x0802)]);
    assert_eq!(c.d[0], 0x0001_0001);
    assert_eq!(c.pc, 0x1000);
    // 成立なら何もしない
    let (mut c, mut m) = cop_boot(&[0xF248, 0x0005, 0xFFFC], &[0x0803]);
    c.d[0] = 0x0001_0002;
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0x0001_0002);
    assert_eq!(c.pc, 0x1006);
    // カウンタが -1 になったら抜ける
    let (mut c, mut m) = cop_boot(&[0xF248, 0x0005, 0xFFFC], &[0x0802]);
    c.d[0] = 0x0001_0000;
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0x0001_FFFF);
    assert_eq!(c.pc, 0x1006);
}

#[test]
fn cptrapcc() {
    // FTRAPcc（オペランドなし）: 成立
    let (mut c, mut m) = cop_boot(&[0xF27C, 0x0005], &[0x0803]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log, vec![W(COND, 2, 0x0005), R(RESP, 2, 0x0803)]);
    assert_eq!(c.pc, VEC(7));
    let sp = c.a[7];
    assert_eq!(sp, 0x8000 - 12);
    assert_eq!(m.r32(sp + 2), 0x1004);
    assert_eq!(m.r16(sp + 6), 0x201C);
    assert_eq!(m.r32(sp + 8), 0x1000);
    // 不成立
    let (mut c, mut m) = cop_boot(&[0xF27C, 0x0005], &[0x0802]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1004);
    // ワードのオペランドつき: 成立
    let (mut c, mut m) = cop_boot(&[0xF27A, 0x0005, 0x1234], &[0x0803]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(7));
    assert_eq!(m.r32(c.a[7] + 2), 0x1006);
    // ロングのオペランドつき: 不成立
    let (mut c, mut m) = cop_boot(&[0xF27B, 0x0005, 0x1234, 0x5678], &[0x0802]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1008);
}

// ----------------------------------------------------------------------
// cpSAVE / cpRESTORE
// ----------------------------------------------------------------------

#[test]
fn cpsave_predecrement() {
    // FSAVE -(A7) : 68881 のアイドルフレーム（$1F18、本体 24 バイト）
    let (mut c, mut m) = cop_boot(&[0xF327], &[]);
    m.cop.save.extend([0x1F18]);
    m.cop.operand.extend(0..24u8);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1002);
    assert_eq!(c.a[7], 0x8000 - 28);
    // フォーマットワードが先頭
    assert_eq!(m.r32(0x7FE4), 0x1F18_0000);
    // 本体は、読んだ順に高い番地から置く
    for k in 0..6u32 {
        let at = 0x7FE8 + 4 * (5 - k);
        let b = (k * 4) as u8;
        assert_eq!(&m.ram[at as usize..at as usize + 4], &[b, b + 1, b + 2, b + 3], "ロング {}", k);
    }
    assert_eq!(
        m.cop.log,
        vec![
            R(SAVE, 2, 0x1F18),
            R(OPER, 4, 0x0001_0203),
            R(OPER, 4, 0x0405_0607),
            R(OPER, 4, 0x0809_0A0B),
            R(OPER, 4, 0x0C0D_0E0F),
            R(OPER, 4, 0x1011_1213),
            R(OPER, 4, 0x1415_1617)
        ]
    );
}

#[test]
fn cpsave_null_and_come_again() {
    // 空のフレーム（$0000）: フォーマットワードだけ
    let (mut c, mut m) = cop_boot(&[0xF327], &[]);
    m.cop.save.extend([0x0000]);
    m.w32(0x7FFC, 0xFFFF_FFFF);
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x7FFC);
    assert_eq!(m.r32(0x7FFC), 0);
    assert_eq!(m.cop.log, vec![R(SAVE, 2, 0)]);
    // $01xx は「あとでもう一度」
    let (mut c, mut m) = cop_boot(&[0xF327], &[]);
    m.cop.save.extend([0x0100, 0x0100, 0x1F04]);
    m.cop.operand.extend([1, 2, 3, 4]);
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x7FF8);
    assert_eq!(m.r32(0x7FF8), 0x1F04_0000);
    assert_eq!(m.r32(0x7FFC), 0x0102_0304);
    assert_eq!(m.cop.log[..3], [R(SAVE, 2, 0x0100), R(SAVE, 2, 0x0100), R(SAVE, 2, 0x1F04)]);
    // ずっと「あとで」なら、命令をやり直す
    let (mut c, mut m) = cop_boot(&[0xF327], &[]);
    m.cop.save.extend(std::iter::repeat(0x0100).take(100_000));
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1000);
    assert_eq!(c.a[7], 0x8000);
}

#[test]
fn cpsave_invalid_format_is_format_error() {
    let (mut c, mut m) = cop_boot(&[0xF327], &[]);
    m.cop.save.extend([0x0200]);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log, vec![R(SAVE, 2, 0x0200), W(CTRL, 2, 0x0001)]);
    assert_eq!(c.pc, VEC(14));
    assert_eq!(c.a[7], 0x8000 - 8);
    assert_eq!(m.r32(c.a[7] + 2), 0x1000);
    assert_eq!(m.r16(c.a[7] + 6), 0x0038);
}

#[test]
fn cpsave_control_modes_and_invalid_ea() {
    // FSAVE (A0)
    let (mut c, mut m) = cop_boot(&[0xF310], &[]);
    m.cop.save.extend([0x1F08]);
    m.cop.operand.extend([1, 2, 3, 4, 5, 6, 7, 8]);
    c.a[0] = 0x2000;
    c.step(&mut m, 0);
    assert_eq!(c.a[0], 0x2000);
    assert_eq!(m.r32(0x2000), 0x1F08_0000);
    assert_eq!(m.r32(0x2004), 0x0506_0708);
    assert_eq!(m.r32(0x2008), 0x0102_0304);
    // FSAVE (16,A0) : コマンドワードは無いので、オペコードの次が EA の拡張ワード
    let (mut c, mut m) = cop_boot(&[0xF328, 0x0010], &[]);
    m.cop.save.extend([0x0000]);
    c.a[0] = 0x2000;
    m.w32(0x2010, 0x5555_5555);
    c.step(&mut m, 0);
    assert_eq!(m.r32(0x2010), 0);
    assert_eq!(c.pc, 0x1004);
    // (An)+・Dn・PC 相対は不可
    for op in [0xF318u16, 0xF300, 0xF308, 0xF33A, 0xF33C] {
        let (mut c, mut m) = cop_boot(&[op, 0], &[]);
        c.step(&mut m, 0);
        assert_fline(&c, &m);
        assert!(m.cop.log.is_empty());
    }
}

#[test]
fn cprestore_postincrement() {
    // FRESTORE (A7)+
    let (mut c, mut m) = cop_boot(&[0xF35F], &[]);
    c.a[7] = 0x7000;
    m.w32(0x7000, 0x1F18_0000);
    for i in 0..24 {
        m.ram[0x7004 + i] = i as u8;
    }
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1002);
    assert_eq!(c.a[7], 0x701C);
    // フォーマットワードを書き、読み返してから、本体を低い番地から送る
    assert_eq!(
        m.cop.log,
        vec![
            W(RESTORE, 2, 0x1F18),
            R(RESTORE, 2, 0x1F18),
            W(OPER, 4, 0x0001_0203),
            W(OPER, 4, 0x0405_0607),
            W(OPER, 4, 0x0809_0A0B),
            W(OPER, 4, 0x0C0D_0E0F),
            W(OPER, 4, 0x1011_1213),
            W(OPER, 4, 0x1415_1617)
        ]
    );
}

#[test]
fn cprestore_null_frame_and_other_modes() {
    // 空のフレーム: フォーマットワードだけ
    let (mut c, mut m) = cop_boot(&[0xF35F], &[]);
    c.a[7] = 0x7000;
    m.w32(0x7000, 0x0000_0000);
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x7004);
    assert_eq!(m.cop.log, vec![W(RESTORE, 2, 0), R(RESTORE, 2, 0)]);
    // FRESTORE (A0)
    let (mut c, mut m) = cop_boot(&[0xF350], &[]);
    c.a[0] = 0x2000;
    m.w32(0x2000, 0x1F04_0000);
    m.w32(0x2004, 0xCAFE_BABE);
    c.step(&mut m, 0);
    assert_eq!(c.a[0], 0x2000);
    assert_eq!(m.cop.log[2..], [W(OPER, 4, 0xCAFE_BABE)]);
    // FRESTORE (d16,PC) も可: d16 の番地 $1002 + $0FFE = $2000
    let (mut c, mut m) = cop_boot(&[0xF37A, 0x0FFE], &[]);
    m.w32(0x2000, 0x1F04_0000);
    m.w32(0x2004, 0x0BAD_F00D);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log[2..], [W(OPER, 4, 0x0BAD_F00D)]);
    assert_eq!(c.pc, 0x1004);
    // -(An)・Dn・即値は不可
    for op in [0xF360u16, 0xF340, 0xF348, 0xF37C] {
        let (mut c, mut m) = cop_boot(&[op, 0], &[]);
        c.step(&mut m, 0);
        assert_fline(&c, &m);
        assert!(m.cop.log.is_empty());
    }
}

#[test]
fn cprestore_invalid_format_is_format_error() {
    // 読み返したリストア CIR が $02xx
    let (mut c, mut m) = cop_boot(&[0xF350], &[]);
    m.cop.restore_reply = Some(0x0200);
    c.a[0] = 0x2000;
    m.w32(0x2000, 0x7718_0000);
    c.step(&mut m, 0);
    assert_eq!(m.cop.log, vec![W(RESTORE, 2, 0x7718), R(RESTORE, 2, 0x0200), W(CTRL, 2, 0x0001)]);
    assert_eq!(c.pc, VEC(14));
    assert_eq!(c.a[7], 0x8000 - 8);
    assert_eq!(m.r32(c.a[7] + 2), 0x1000);
    assert_eq!(m.r16(c.a[7] + 6), 0x0038);
}

#[test]
fn cpsave_and_cprestore_are_privileged() {
    for op in [0xF327u16, 0xF35F] {
        let (mut c, mut m) = cop_boot(&[op], &[]);
        user_mode(&mut c, 0x7000);
        c.step(&mut m, 0);
        assert_eq!(c.pc, VEC(8));
        assert_eq!(m.r32(c.a[7] + 2), 0x1000);
        assert_eq!(c.usp, 0x7000);
        assert!(m.cop.log.is_empty());
    }
    // コプロセッサが無くても、ユーザーモードなら特権違反が先
    let (mut c, mut m) = boot(&[0xF327]);
    user_mode(&mut c, 0x7000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(8));
}

#[test]
fn cpsave_then_cprestore_returns_frame_in_reverse_read_order() {
    // FSAVE -(A7) / FRESTORE (A7)+
    let (mut c, mut m) = cop_boot(&[0xF327, 0xF35F], &[]);
    m.cop.save.extend([0x1F0C]);
    m.cop.operand.extend(0..12u8);
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x8000 - 16);
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x8000);
    // セーブで最後に読んだロングが、リストアでは最初に戻る
    assert_eq!(m.cop.operand_written(), vec![8, 9, 10, 11, 4, 5, 6, 7, 0, 1, 2, 3]);
}
