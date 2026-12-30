//! MC68EC030 モードのテスト（その 1）: 例外フレーム、拡張アドレッシング、68020/68030 の追加命令。
//! コプロセッサインターフェースは `ec030_cop.rs`。
//!
//! 期待値は Motorola のマニュアル（M68000 Family Programmer's Reference Manual、
//! MC68030 User's Manual）の定義から手で求めたもの。

mod common;
use common::*;
use m68k::{Bus, Cpu, CpuType, IrqAck};

const C: u16 = 0x01;
const V: u16 = 0x02;
const Z: u16 = 0x04;
const N: u16 = 0x08;
const X: u16 = 0x10;

// ----------------------------------------------------------------------
// 種類の切り替え
// ----------------------------------------------------------------------

#[test]
fn cpu_type_api() {
    assert_eq!(Cpu::new().cpu_type(), CpuType::M68000);
    assert_eq!(Cpu::default().cpu_type(), CpuType::M68000);
    assert_eq!(Cpu::with_type(CpuType::M68000).cpu_type(), CpuType::M68000);
    assert_eq!(Cpu::with_type(CpuType::M68EC030).cpu_type(), CpuType::M68EC030);
}

#[test]
fn m68000_mode_keeps_rejecting_68020_instructions() {
    // EXTB.L D0 / MOVEC VBR,D0 / RTD / BFTST D0{0:1} / MULU.L D1,D0 / TST.L A0 / LINK.L
    for code in [
        &[0x49C0u16][..],
        &[0x4E7A, 0x0801],
        &[0x4E74, 0x0000],
        &[0xE8C0, 0x0001],
        &[0x4C01, 0x0000],
        &[0x4A88],
        &[0x480E, 0, 0],
        &[0x50FC],
        &[0x42C0],
        &[0x0AD0, 0x0040],
        &[0x8340, 0],
    ] {
        let mut m = Mem::new();
        m.code(0x1000, code);
        let mut c = Cpu::new();
        c.reset(&mut m);
        c.step(&mut m, 0);
        assert_eq!(c.pc, VEC(4), "{:04X}", code[0]);
        // 68000 のフレームは 6 バイト
        assert_eq!(c.a[7], 0x8000 - 6);
        assert_eq!(m.r32(c.a[7] + 2), 0x1000);
    }
    // F ラインは、コプロセッサがあっても 68000 では F ライン例外
    let mut m = Mem::new();
    m.cop.present = true;
    m.code(0x1000, &[0xF200, 0x0000]);
    let mut c = Cpu::new();
    c.reset(&mut m);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(11));
    assert_eq!(c.a[7], 0x8000 - 6);
    assert!(m.cop.log.is_empty());
}

#[test]
fn m68000_mode_ignores_index_scale() {
    // LEA (4,A0,D1.W*4),A1 は、68000 ではスケールなし
    let mut m = Mem::new();
    m.code(0x1000, &[0x43F0, 0x1404]);
    let mut c = Cpu::new();
    c.reset(&mut m);
    c.a[0] = 0x2000;
    c.d[1] = 0x10;
    c.step(&mut m, 0);
    assert_eq!(c.a[1], 0x2014);
}

#[test]
fn reset_state() {
    let (c, _) = boot(&[0x4E71]);
    assert_eq!(c.a[7], 0x8000);
    assert_eq!(c.isp, 0x8000);
    assert_eq!(c.pc, 0x1000);
    assert_eq!(c.sr, 0x2700);
    assert_eq!(c.vbr, 0);
    assert_eq!(c.cacr, 0);
    assert!(!c.halted && !c.stopped);
}

#[test]
fn reset_clears_vbr_and_m_bit() {
    let (mut c, mut m) = boot(&[0x4E71]);
    c.vbr = 0x12345678;
    c.cacr = 0x0101;
    c.msp = 0x6000;
    c.sr = 0x3000;
    c.a[7] = 0x6000;
    c.reset(&mut m);
    assert_eq!(c.sr, 0x2700);
    assert_eq!(c.vbr, 0);
    assert_eq!(c.cacr, 0);
    assert_eq!(c.a[7], 0x8000);
    assert_eq!(c.pc, 0x1000);
}

// ----------------------------------------------------------------------
// 拡張アドレッシング
// ----------------------------------------------------------------------

/// LEA <ea>,A1 を実行して A1 を返す。A0=$2000、D1 と A2 は引数。
fn lea(code: &[u16], d1: u32, a2: u32, setup: impl FnOnce(&mut Mem)) -> (u32, u32) {
    let (mut c, mut m) = boot(code);
    setup(&mut m);
    c.a[0] = 0x2000;
    c.d[1] = d1;
    c.a[2] = a2;
    c.step(&mut m, 0);
    assert!(c.pc < 0x4000, "例外になった: pc={:X}", c.pc);
    (c.a[1], c.pc)
}

#[test]
fn ea_brief_scaled_index() {
    // (4,A0,D1.W*4)
    assert_eq!(lea(&[0x43F0, 0x1404], 0x10, 0, |_| {}), (0x2044, 0x1004));
    // D1.W は符号拡張してからスケール: -2 * 4 = -8
    assert_eq!(lea(&[0x43F0, 0x1404], 0x1234_FFFE, 0, |_| {}).0, 0x1FFC);
    // (4,A0,D1.L*4) は上位も使う
    assert_eq!(lea(&[0x43F0, 0x1C04], 0x0001_0000, 0, |_| {}).0, 0x42004);
    // (-2,A0,A2.L*8)
    assert_eq!(lea(&[0x43F0, 0xAEFE], 0, 0x100, |_| {}).0, 0x27FE);
    // (0,A0,D1.W*2) / *1
    assert_eq!(lea(&[0x43F0, 0x1200], 0x10, 0, |_| {}).0, 0x2020);
    assert_eq!(lea(&[0x43F0, 0x1000], 0x10, 0, |_| {}).0, 0x2010);
}

#[test]
fn ea_full_base_displacement() {
    // (bd.W,A0,D1.L*2)
    assert_eq!(lea(&[0x43F0, 0x1B20, 0x1234], 0x10, 0, |_| {}), (0x3254, 0x1006));
    // 負のベースディスプレースメント
    assert_eq!(lea(&[0x43F0, 0x1B20, 0xFFF0], 0x10, 0, |_| {}).0, 0x2010);
    // (bd.L,A0,D1.L*2)
    assert_eq!(lea(&[0x43F0, 0x1B30, 0x0001, 0x2345], 0x10, 0, |_| {}), (0x14365, 0x1008));
    // ベースディスプレースメントなし（BD サイズ 1）
    assert_eq!(lea(&[0x43F0, 0x1B10], 0x10, 0, |_| {}), (0x2020, 0x1004));
    // ベース抑止: (bd.W,D1.L*2)
    assert_eq!(lea(&[0x43F0, 0x1BA0, 0x0100], 0x10, 0, |_| {}).0, 0x0120);
    // インデックス抑止: (bd.W,A0)
    assert_eq!(lea(&[0x43F0, 0x1B60, 0x0100], 0x10, 0, |_| {}).0, 0x2100);
    // 両方抑止: (bd.L)
    assert_eq!(lea(&[0x43F0, 0x01F0, 0x00AB, 0xCDEF], 0x10, 0, |_| {}), (0xABCDEF, 0x1008));
}

#[test]
fn ea_memory_indirect_preindexed() {
    // ([$10,A0,D1.L*2]) : ポインタは $2030
    let set = |m: &mut Mem| m.w32(0x2030, 0x3000);
    assert_eq!(lea(&[0x43F0, 0x1B21, 0x0010], 0x10, 0, set), (0x3000, 0x1006));
    // ([$10,A0,D1.L*2],od.W)
    assert_eq!(lea(&[0x43F0, 0x1B22, 0x0010, 0x0008], 0x10, 0, set), (0x3008, 0x1008));
    assert_eq!(lea(&[0x43F0, 0x1B22, 0x0010, 0xFFF8], 0x10, 0, set).0, 0x2FF8);
    // ([$10,A0,D1.L*2],od.L)
    assert_eq!(lea(&[0x43F0, 0x1B23, 0x0010, 0x0001, 0x0000], 0x10, 0, set), (0x13000, 0x100A));
}

#[test]
fn ea_memory_indirect_postindexed() {
    // ([$10,A0],D1.L*2) : ポインタは $2010
    let set = |m: &mut Mem| m.w32(0x2010, 0x5000);
    assert_eq!(lea(&[0x43F0, 0x1B25, 0x0010], 0x10, 0, set), (0x5020, 0x1006));
    // ([$10,A0],D1.L*2,od.W)
    assert_eq!(lea(&[0x43F0, 0x1B26, 0x0010, 0x0008], 0x10, 0, set), (0x5028, 0x1008));
    // ([$10,A0],D1.L*2,od.L)
    assert_eq!(lea(&[0x43F0, 0x1B27, 0x0010, 0xFFFF, 0xFFFC], 0x10, 0, set), (0x501C, 0x100A));
    // ([A0],D1.W*1) : ベースディスプレースメントなし
    let set = |m: &mut Mem| m.w32(0x2000, 0x6000);
    assert_eq!(lea(&[0x43F0, 0x1115], 0xFFFF, 0, set), (0x5FFF, 0x1004));
}

#[test]
fn ea_memory_indirect_without_index() {
    // ([bd.L,A0],od.L) : インデックス抑止
    let set = |m: &mut Mem| m.w32(0x2100, 0x7000);
    assert_eq!(lea(&[0x43F0, 0x0173, 0x0000, 0x0100, 0x0000, 0x0020], 0x10, 0, set), (0x7020, 0x100C));
    // ([bd.L]) : ベースも抑止（絶対番地の間接）
    let set = |m: &mut Mem| m.w32(0x3000, 0x1234_5678);
    assert_eq!(lea(&[0x43F0, 0x01F1, 0x0000, 0x3000], 0x10, 0, set), (0x1234_5678, 0x1008));
}

#[test]
fn ea_pc_relative_extended() {
    // (6,PC,D1.W*2) : 基準は拡張ワードの番地 $1002
    assert_eq!(lea(&[0x43FB, 0x1206], 0x10, 0, |_| {}), (0x1028, 0x1004));
    // (bd.W,PC,D1.L*4)
    assert_eq!(lea(&[0x43FB, 0x1D20, 0x0100], 0x10, 0, |_| {}), (0x1142, 0x1006));
    // ([bd.W,PC],od.W) : $1002 + $0FFE = $2000 にポインタ
    let set = |m: &mut Mem| m.w32(0x2000, 0x6000);
    assert_eq!(lea(&[0x43FB, 0x0162, 0x0FFE, 0x0004], 0x10, 0, set), (0x6004, 0x1008));
    // ベース抑止（ZPC）: (bd.W,D1.L)
    assert_eq!(lea(&[0x43FB, 0x19A0, 0x0100], 0x10, 0, |_| {}).0, 0x0110);
}

#[test]
fn ea_extended_modes_in_data_access() {
    // MOVE.L ([8,A0],D1.L*4,2),D0
    let (mut c, mut m) = boot(&[0x2030, 0x1D26, 0x0008, 0x0002]);
    m.w32(0x2008, 0x3000);
    m.w32(0x3042, 0xDEAD_BEEF);
    c.a[0] = 0x2000;
    c.d[1] = 0x10;
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0xDEAD_BEEF);
    assert_eq!(c.pc, 0x1008);
    assert_eq!(c.sr & 0x1F, N);

    // MOVE.L D0,($100,A0,D1.L*2) : 書き込み先にも使える
    let (mut c, mut m) = boot(&[0x2180, 0x1B20, 0x0100]);
    c.a[0] = 0x2000;
    c.d[1] = 0x10;
    c.d[0] = 0x1122_3344;
    c.step(&mut m, 0);
    assert_eq!(m.r32(0x2120), 0x1122_3344);

    // MOVE.W (2,A0,D1.W*8),(4,A0,D1.W*2) : 両側
    let (mut c, mut m) = boot(&[0x31B0, 0x1602, 0x1204]);
    c.a[0] = 0x2000;
    c.d[1] = 4;
    m.w16(0x2022, 0xBEEF);
    c.step(&mut m, 0);
    assert_eq!(m.r16(0x200C), 0xBEEF);
    assert_eq!(c.pc, 0x1006);

    // JMP ([4,A0]) : ジャンプテーブル
    let (mut c, mut m) = boot(&[0x4EF0, 0x0161, 0x0004]);
    c.a[0] = 0x2000;
    m.w32(0x2004, 0x3000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x3000);
}

// ----------------------------------------------------------------------
// 奇数番地
// ----------------------------------------------------------------------

#[test]
fn odd_address_data_access_is_allowed() {
    // MOVE.L (A0),D0 / MOVE.W D0,(A1) / MOVE.L D0,-(A7)
    let (mut c, mut m) = boot(&[0x2010, 0x3280, 0x2F00, 0x201F]);
    for (i, b) in [0x11u8, 0x22, 0x33, 0x44].iter().enumerate() {
        m.ram[0x2001 + i] = *b;
    }
    c.a[0] = 0x2001;
    c.a[1] = 0x3003;
    c.a[7] = 0x7001;
    // Mem::read16 / write16 は奇数番地が来ると assert で落ちる
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0x1122_3344);
    c.step(&mut m, 0);
    assert_eq!(m.ram[0x3003], 0x33);
    assert_eq!(m.ram[0x3004], 0x44);
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x6FFD);
    assert_eq!(&m.ram[0x6FFD..0x7001], &[0x11, 0x22, 0x33, 0x44]);
    // MOVE.L (A7)+,D0
    c.d[0] = 0;
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0x1122_3344);
    assert_eq!(c.a[7], 0x7001);
    assert!(c.pc == 0x1008 && !c.halted);
}

#[test]
fn odd_stack_pointer_exception_frame() {
    // スタックポインタが奇数でも例外フレームを積める
    let (mut c, mut m) = boot(&[0x4E40]);
    c.a[7] = 0x7FFF;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(32));
    assert_eq!(c.a[7], 0x7FF7);
    assert_eq!(m.r16(0x7FF7), 0x2700);
    assert_eq!(m.r32(0x7FF9), 0x1002);
    assert_eq!(m.r16(0x7FFD), 0x0080);
}

#[test]
fn odd_pc_is_address_error() {
    // JMP (A0) で奇数番地へ
    let (mut c, mut m) = boot(&[0x4ED0]);
    c.a[0] = 0x2001;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(3));
    assert!(!c.halted);
    // 形式 $B（92 バイト）。PC は JMP 自身
    let sp = c.a[7];
    assert_eq!(sp, 0x8000 - 92);
    assert_eq!(m.r16(sp), 0x2700);
    assert_eq!(m.r32(sp + 2), 0x1000);
    assert_eq!(m.r16(sp + 6), 0xB00C);
    assert_eq!(m.r32(sp + 0x10), 0x2001);

    // RTS で奇数番地へ: スタックポインタは命令の前に戻る
    let (mut c, mut m) = boot(&[0x4E75]);
    c.a[7] = 0x7000;
    m.w32(0x7000, 0x2001);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(3));
    assert_eq!(c.a[7], 0x7000 - 92);
    assert_eq!(m.r32(c.a[7] + 2), 0x1000);
}

// ----------------------------------------------------------------------
// バスエラー
// ----------------------------------------------------------------------

#[test]
fn bus_error_long_frame_and_rerun() {
    // MOVE.L (A0)+,D0 が、何もない番地を読む
    let (mut c, mut m) = boot(&[0x2018]);
    m.berr_from = 0x10000;
    m.code(VEC(2), &[0x4E73]);
    m.w32(0x18000, 0xCAFE_F00D);
    c.a[0] = 0x18000;
    c.sr = 0x2015;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(2));
    // (A0)+ は元へ戻っている
    assert_eq!(c.a[0], 0x18000);
    assert_eq!(c.d[0], 0);
    let sp = c.a[7];
    assert_eq!(sp, 0x8000 - 92);
    assert_eq!(m.r16(sp), 0x2015);
    assert_eq!(m.r32(sp + 2), 0x1000);
    assert_eq!(m.r16(sp + 6), 0xB008);
    // SSW: DF、読み出し、ロング、機能コード 5（スーパバイザデータ）
    assert_eq!(m.r16(sp + 0x0A), 0x0145);
    assert_eq!(m.r32(sp + 0x10), 0x18000);
    // ハンドラがメモリを用意したことにして RTE → 同じ命令をやり直す
    m.berr_from = 0x20000;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1000);
    assert_eq!(c.a[7], 0x8000);
    assert_eq!(c.sr, 0x2015);
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0xCAFE_F00D);
    assert_eq!(c.a[0], 0x18004);
    assert_eq!(c.pc, 0x1002);
}

#[test]
fn bus_error_ssw_for_writes_and_sizes() {
    // MOVE.B D0,-(A0)
    let (mut c, mut m) = boot(&[0x1100]);
    m.berr_from = 0x10000;
    c.a[0] = 0x18001;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(2));
    assert_eq!(c.a[0], 0x18001);
    let sp = c.a[7];
    // DF、書き込み、バイト
    assert_eq!(m.r16(sp + 0x0A), 0x0115);
    assert_eq!(m.r32(sp + 0x10), 0x18000);

    // MOVE.W D0,(A0) をユーザーモードで
    let (mut c, mut m) = boot(&[0x3080]);
    m.berr_from = 0x10000;
    c.a[0] = 0x18000;
    user_mode(&mut c, 0x7000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(2));
    assert_eq!(c.sr, 0x2000);
    let sp = c.a[7];
    assert_eq!(sp, 0x8000 - 92);
    assert_eq!(m.r16(sp), 0x0000);
    // DF、書き込み、ワード、機能コード 1（ユーザデータ）
    assert_eq!(m.r16(sp + 0x0A), 0x0121);
    assert_eq!(c.usp, 0x7000);
}

#[test]
fn bus_error_restores_flags_and_registers() {
    // ADD.L D1,(A0)+ ではなく、MOVE.L (A1)+,(A0)+ : 読みは通って書きで落ちる
    let (mut c, mut m) = boot(&[0x20D9]);
    m.berr_from = 0x10000;
    m.w32(0x2000, 0x8000_0000);
    c.a[1] = 0x2000;
    c.a[0] = 0x18000;
    c.sr = 0x2704;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(2));
    assert_eq!(c.a[1], 0x2000);
    assert_eq!(c.a[0], 0x18000);
    // 積まれた SR は命令の前のもの（MOVE が N を立てる前）
    assert_eq!(m.r16(c.a[7]), 0x2704);
}

#[test]
fn bus_error_at_instruction_fetch_is_short_frame() {
    // JMP $18000 → 次のフェッチでバスエラー
    let (mut c, mut m) = boot(&[0x4EF9, 0x0001, 0x8000]);
    m.berr_from = 0x10000;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x18000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(2));
    // 形式 $A（32 バイト）
    let sp = c.a[7];
    assert_eq!(sp, 0x8000 - 32);
    assert_eq!(m.r32(sp + 2), 0x18000);
    assert_eq!(m.r16(sp + 6), 0xA008);
    // SSW: 命令パイプのフォルト、機能コード 6（スーパバイザプログラム）
    assert_eq!(m.r16(sp + 0x0A), 0x5006);
    assert_eq!(m.r32(sp + 0x10), 0x18000);
}

#[test]
fn bus_error_in_extension_word_is_long_frame() {
    // $FFFE に MOVE.W #imm,D0 を置くと、即値のフェッチ（$10000）で落ちる
    let (mut c, mut m) = boot(&[0x4EF9, 0x0000, 0xFFFE]);
    m.berr_from = 0x10000;
    m.w16(0xFFFE, 0x303C);
    c.step(&mut m, 0);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(2));
    let sp = c.a[7];
    assert_eq!(sp, 0x8000 - 92);
    assert_eq!(m.r32(sp + 2), 0xFFFE);
    assert_eq!(m.r16(sp + 6), 0xB008);
    assert_eq!(m.r32(sp + 0x10), 0x10000);
}

#[test]
fn double_bus_fault_halts() {
    // スタックが何もない番地を指していると、バスエラーのフレームが積めない
    let (mut c, mut m) = boot(&[0x2010]);
    m.berr_from = 0x10000;
    c.a[0] = 0x18000;
    c.a[7] = 0x18000;
    c.step(&mut m, 0);
    assert!(c.halted);
    assert_eq!(c.step(&mut m, 0), 4);
}

// ----------------------------------------------------------------------
// 例外フレームと VBR
// ----------------------------------------------------------------------

#[test]
fn trap_uses_vbr_and_format_0() {
    let (mut c, mut m) = boot(&[0x4E40]);
    c.vbr = 0x10000;
    m.w32(0x10000 + 0x80, 0x5000);
    c.sr = 0x271F;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x5000);
    assert_eq!(c.a[7], 0x8000 - 8);
    assert_eq!(m.r16(0x7FF8), 0x271F);
    assert_eq!(m.r32(0x7FFA), 0x1002);
    assert_eq!(m.r16(0x7FFE), 0x0080);
}

/// 例外を 1 つ起こして、(ベクタ番号から決まる飛び先か, SP, 形式ワード, 積まれた PC) を確かめる。
fn expect_exception(c: &mut Cpu, m: &mut Mem, vector: u32, format: u16, pc: u32, size: u32) {
    let sp0 = c.a[7];
    let sr0 = c.sr;
    c.step(m, 0);
    assert_eq!(c.pc, VEC(vector), "ベクタ");
    let sp = c.a[7];
    assert_eq!(sp0 - sp, size, "フレームの大きさ");
    assert_eq!(m.r16(sp), sr0, "SR");
    assert_eq!(m.r32(sp + 2), pc, "PC");
    assert_eq!(m.r16(sp + 6), format, "形式ワード");
    assert_eq!(c.sr & 0xF000, 0x2000, "S=1、T1/T0=0");
}

#[test]
fn format_0_exceptions() {
    // 不当命令
    let (mut c, mut m) = boot(&[0x4AFC]);
    expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
    // A ライン
    let (mut c, mut m) = boot(&[0xA123]);
    expect_exception(&mut c, &mut m, 10, 0x0028, 0x1000, 8);
    // F ライン（cpID 7、コプロセッサなし）
    let (mut c, mut m) = boot(&[0xFE00]);
    expect_exception(&mut c, &mut m, 11, 0x002C, 0x1000, 8);
    // TRAP #15
    let (mut c, mut m) = boot(&[0x4E4F]);
    expect_exception(&mut c, &mut m, 47, 0x00BC, 0x1002, 8);
    // BKPT #0 は不当命令
    let (mut c, mut m) = boot(&[0x4848]);
    expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
    // CALLM / RTM は 68020 専用
    let (mut c, mut m) = boot(&[0x06D0, 0x0000]);
    expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
    let (mut c, mut m) = boot(&[0x06C0]);
    expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
}

#[test]
fn privilege_violation_frame() {
    // MOVE #$2700,SR をユーザーモードで
    let (mut c, mut m) = boot(&[0x46FC, 0x2700]);
    user_mode(&mut c, 0x7000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(8));
    assert_eq!(c.sr, 0x2000);
    assert_eq!(c.a[7], 0x8000 - 8);
    assert_eq!(c.usp, 0x7000);
    assert_eq!(m.r16(0x7FF8), 0x0000);
    assert_eq!(m.r32(0x7FFA), 0x1000);
    assert_eq!(m.r16(0x7FFE), 0x0020);
}

#[test]
fn format_2_exceptions() {
    // DIVU #0,D0（条件コードは未定義なので、積まれた SR は上位だけ見る）
    let (mut c, mut m) = boot(&[0x80FC, 0x0000]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(5));
    assert_eq!(c.a[7], 0x8000 - 12);
    assert_eq!(m.r16(c.a[7]) & 0xFF00, 0x2700);
    assert_eq!(m.r32(c.a[7] + 2), 0x1004);
    assert_eq!(m.r16(c.a[7] + 6), 0x2014);
    assert_eq!(m.r32(c.a[7] + 8), 0x1000);
    // CHK #5,D0（D0 = 6）
    let (mut c, mut m) = boot(&[0x41BC, 0x0005]);
    c.d[0] = 6;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(6));
    assert_eq!(c.a[7], 0x8000 - 12);
    assert_eq!(m.r32(c.a[7] + 2), 0x1004);
    assert_eq!(m.r16(c.a[7] + 6), 0x2018);
    assert_eq!(m.r32(c.a[7] + 8), 0x1000);
    // TRAPV（V = 1）
    let (mut c, mut m) = boot(&[0x4E71, 0x4E76]);
    c.sr = 0x2702;
    c.step(&mut m, 0);
    expect_exception(&mut c, &mut m, 7, 0x201C, 0x1004, 12);
    assert_eq!(m.r32(c.a[7] + 8), 0x1002);
    // TRAPV（V = 0）は何もしない
    let (mut c, mut m) = boot(&[0x4E76]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1002);
}

#[test]
fn trace_t1_and_t0() {
    // T1: どの命令でもトレース。形式 $2、命令アドレスはトレースした命令
    let (mut c, mut m) = boot(&[0x4E71, 0x4E71]);
    c.sr = 0xA700;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(9));
    assert_eq!(c.sr, 0x2700);
    let sp = c.a[7];
    assert_eq!(sp, 0x8000 - 12);
    assert_eq!(m.r16(sp), 0xA700);
    assert_eq!(m.r32(sp + 2), 0x1002);
    assert_eq!(m.r16(sp + 6), 0x2024);
    assert_eq!(m.r32(sp + 8), 0x1000);

    // T0: 流れが変わらない命令はトレースしない
    let (mut c, mut m) = boot(&[0x4E71, 0x6002, 0x4E71, 0x4E71]);
    c.sr = 0x6700;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1002);
    assert_eq!(c.sr, 0x6700);
    // BRA はトレースする
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(9));
    assert_eq!(c.sr, 0x2700);
    let sp = c.a[7];
    assert_eq!(m.r16(sp), 0x6700);
    assert_eq!(m.r32(sp + 2), 0x1006);
    assert_eq!(m.r16(sp + 6), 0x2024);
    assert_eq!(m.r32(sp + 8), 0x1002);

    // T0: 成立しない Bcc はトレースしない
    let (mut c, mut m) = boot(&[0x6702, 0x4E71]);
    c.sr = 0x6700;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1002);
}

#[test]
fn status_register_mask() {
    // MOVE #$FFFF,SR : 030 で実装されているのは T1 T0 S M I2-I0 と CCR
    let (mut c, mut m) = boot(&[0x46FC, 0xFFFF]);
    c.msp = 0x6000;
    c.step(&mut m, 0);
    assert_eq!(c.sr, 0xF71F);
    // M が立ったのでマスタスタックへ。トレースは命令の前の T ビットで決まるので、ここでは起きない
    assert_eq!(c.a[7], 0x6000);
    assert_eq!(c.pc, 0x1004);
    // 次の命令からトレースされる
    m.code(0x1004, &[0x4E71]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(9));
    assert_eq!(m.r16(c.a[7]), 0xF71F);
}

// ----------------------------------------------------------------------
// 割り込みとスタックポインタ
// ----------------------------------------------------------------------

#[test]
fn interrupt_on_interrupt_stack() {
    let (mut c, mut m) = boot(&[0x4E71]);
    c.sr = 0x2200;
    c.vbr = 0x10000;
    m.w32(0x10000 + 27 * 4, 0x5000);
    c.step(&mut m, 3);
    assert_eq!(m.acked, vec![3]);
    assert_eq!(c.pc, 0x5000);
    assert_eq!(c.sr, 0x2300);
    assert_eq!(c.a[7], 0x8000 - 8);
    assert_eq!(m.r16(0x7FF8), 0x2200);
    assert_eq!(m.r32(0x7FFA), 0x1000);
    assert_eq!(m.r16(0x7FFE), 0x006C);
}

#[test]
fn interrupt_vectored_uses_vector_offset() {
    let (mut c, mut m) = boot(&[0x4E71]);
    c.sr = 0x2000;
    m.ack = IrqAck::Vector(0x40);
    c.step(&mut m, 6);
    assert_eq!(c.pc, VEC(0x40));
    assert_eq!(c.sr, 0x2600);
    assert_eq!(m.r16(0x7FFE), 0x0100);
}

#[test]
fn interrupt_with_master_stack_makes_throwaway_frame() {
    let (mut c, mut m) = boot(&[0x4E71, 0x4E71]);
    m.code(VEC(27), &[0x4E73]);
    // マスタスタックで動いている状態
    c.sr = 0x3000;
    c.a[7] = 0x7000;
    assert_eq!(c.isp, 0x8000);
    c.step(&mut m, 3);
    assert_eq!(c.pc, VEC(27));
    // M は落ち、割り込みスタックに切り替わる
    assert_eq!(c.sr, 0x2300);
    assert_eq!(c.a[7], 0x8000 - 8);
    assert_eq!(c.msp, 0x7000 - 8);
    // マスタスタック: 形式 $0
    assert_eq!(m.r16(0x6FF8), 0x3000);
    assert_eq!(m.r32(0x6FFA), 0x1000);
    assert_eq!(m.r16(0x6FFE), 0x006C);
    // 割り込みスタック: 形式 $1（スローアウェイ）
    assert_eq!(m.r16(0x7FF8), 0x3000);
    assert_eq!(m.r32(0x7FFA), 0x1000);
    assert_eq!(m.r16(0x7FFE), 0x106C);
    // RTE は両方のフレームを片づけて、マスタスタックへ戻る
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1000);
    assert_eq!(c.sr, 0x3000);
    assert_eq!(c.a[7], 0x7000);
    assert_eq!(c.isp, 0x8000);
}

#[test]
fn interrupt_from_user_mode_with_m_bit() {
    // ユーザーモード（M=1）から割り込み: 形式 $0 はマスタスタックへ
    let (mut c, mut m) = boot(&[0x4E71]);
    c.usp = 0x5000;
    c.msp = 0x7000;
    c.isp = 0x8000;
    c.a[7] = 0x5000;
    c.sr = 0x1000;
    c.step(&mut m, 2);
    assert_eq!(c.sr, 0x2200);
    assert_eq!(c.usp, 0x5000);
    assert_eq!(c.msp, 0x6FF8);
    assert_eq!(c.a[7], 0x7FF8);
    assert_eq!(m.r16(0x6FF8), 0x1000);
    assert_eq!(m.r16(0x6FFE), 0x0068);
    // スローアウェイの SR は S を立てたもの
    assert_eq!(m.r16(0x7FF8), 0x3000);
    assert_eq!(m.r16(0x7FFE), 0x1068);
    // RTE でユーザーモードへ
    m.code(VEC(26), &[0x4E73]);
    c.step(&mut m, 0);
    assert_eq!(c.sr, 0x1000);
    assert_eq!(c.a[7], 0x5000);
    assert_eq!(c.msp, 0x7000);
    assert_eq!(c.isp, 0x8000);
    assert_eq!(c.pc, 0x1000);
}

#[test]
fn stop_and_interrupt() {
    // STOP #$2000
    let (mut c, mut m) = boot(&[0x4E72, 0x2000, 0x4E71]);
    c.step(&mut m, 0);
    assert!(c.stopped);
    assert_eq!(c.sr, 0x2000);
    assert_eq!(c.step(&mut m, 0), 4);
    assert!(c.stopped);
    c.step(&mut m, 2);
    assert!(!c.stopped);
    assert_eq!(c.pc, VEC(26));
    assert_eq!(m.r32(c.a[7] + 2), 0x1004);
    assert_eq!(m.r16(c.a[7] + 6), 0x0068);
}

#[test]
fn nmi_is_edge_triggered() {
    let (mut c, mut m) = boot(&[0x4E71]);
    m.code(VEC(31), &[0x4E71, 0x4E71]);
    c.step(&mut m, 7);
    assert_eq!(c.pc, VEC(31));
    c.step(&mut m, 7);
    assert_eq!(c.pc, VEC(31) + 2);
    c.step(&mut m, 0);
    c.step(&mut m, 7);
    assert_eq!(c.pc, VEC(31));
}

#[test]
fn sr_m_bit_switches_stacks() {
    // MOVE #$3000,SR / MOVE #$2000,SR / MOVE #$0000,SR
    let (mut c, mut m) = boot(&[0x46FC, 0x3000, 0x46FC, 0x2000, 0x46FC, 0x0000]);
    c.msp = 0x6000;
    c.usp = 0x5000;
    c.step(&mut m, 0);
    assert_eq!(c.sr, 0x3000);
    assert_eq!(c.a[7], 0x6000);
    assert_eq!(c.isp, 0x8000);
    c.a[7] = 0x5FF0;
    c.step(&mut m, 0);
    assert_eq!(c.sr, 0x2000);
    assert_eq!(c.a[7], 0x8000);
    assert_eq!(c.msp, 0x5FF0);
    c.step(&mut m, 0);
    assert_eq!(c.sr, 0x0000);
    assert_eq!(c.a[7], 0x5000);
    assert_eq!(c.isp, 0x8000);
}

#[test]
fn exception_from_master_state_stays_on_master_stack() {
    // M=1 のまま TRAP: 割り込みではないので M は変わらず、マスタスタックに積む
    let (mut c, mut m) = boot(&[0x4E40]);
    c.sr = 0x3000;
    c.a[7] = 0x7000;
    c.step(&mut m, 0);
    assert_eq!(c.sr, 0x3000);
    assert_eq!(c.a[7], 0x7000 - 8);
    assert_eq!(c.isp, 0x8000);
    assert_eq!(m.r16(0x6FFE), 0x0080);
}

// ----------------------------------------------------------------------
// RTE
// ----------------------------------------------------------------------

/// SP に SR=0（ユーザー）、PC=$2000、形式ワードを置いて RTE する。
fn rte_with(format_word: u16) -> (Cpu, Mem) {
    let (mut c, mut m) = boot(&[0x4E73]);
    c.a[7] = 0x7000;
    c.usp = 0x5000;
    m.w16(0x7000, 0x001F);
    m.w32(0x7002, 0x2000);
    m.w16(0x7006, format_word);
    c.step(&mut m, 0);
    (c, m)
}

#[test]
fn rte_pops_each_frame_format() {
    for (fw, size) in [(0x0080u16, 8u32), (0x2018, 12), (0x9034, 20), (0xA008, 32), (0xB008, 92)] {
        let (c, _) = rte_with(fw);
        assert_eq!(c.pc, 0x2000, "形式 {:04X}", fw);
        assert_eq!(c.sr, 0x001F);
        assert_eq!(c.a[7], 0x5000);
        assert_eq!(c.isp, 0x7000 + size, "形式 {:04X}", fw);
    }
}

#[test]
fn rte_bad_format_is_format_error() {
    for fw in [0x3000u16, 0x4010, 0x7000, 0x8008, 0xC000, 0xF000] {
        let (c, m) = rte_with(fw);
        assert_eq!(c.pc, VEC(14), "形式 {:04X}", fw);
        // 元のフレームは残したまま、形式 $0 のフレームを積む。PC は RTE 自身
        assert_eq!(c.a[7], 0x7000 - 8);
        assert_eq!(c.sr, 0x2700);
        assert_eq!(m.r16(0x6FF8), 0x2700);
        assert_eq!(m.r32(0x6FFA), 0x1000);
        assert_eq!(m.r16(0x6FFE), 0x0038);
    }
}

#[test]
fn rte_is_privileged() {
    let (mut c, mut m) = boot(&[0x4E73]);
    user_mode(&mut c, 0x7000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(8));
}

#[test]
fn rte_throwaway_then_format_2() {
    // 割り込みスタックに形式 $1、マスタスタックに形式 $2
    let (mut c, mut m) = boot(&[0x4E73]);
    c.a[7] = 0x7FF8;
    c.msp = 0x6000;
    m.w16(0x7FF8, 0x3000);
    m.w32(0x7FFA, 0x1234);
    m.w16(0x7FFE, 0x1064);
    m.w16(0x6000, 0x3005);
    m.w32(0x6002, 0x2000);
    m.w16(0x6006, 0x2018);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x2000);
    assert_eq!(c.sr, 0x3005);
    assert_eq!(c.a[7], 0x600C);
    assert_eq!(c.isp, 0x8000);
}

// ----------------------------------------------------------------------
// MOVEC / MOVES / MOVE SR / MOVE CCR
// ----------------------------------------------------------------------

#[test]
fn movec_all_registers() {
    let (mut c, mut m) = boot(&[
        0x4E7B, 0x0801, // MOVEC D0,VBR
        0x4E7A, 0x1801, // MOVEC VBR,D1
        0x4E7B, 0x0002, // MOVEC D0,CACR
        0x4E7A, 0x2002, // MOVEC CACR,D2
        0x4E7B, 0x0000, // MOVEC D0,SFC
        0x4E7A, 0x3000, // MOVEC SFC,D3
        0x4E7B, 0x0001, // MOVEC D0,DFC
        0x4E7A, 0x4001, // MOVEC DFC,D4
        0x4E7B, 0x0802, // MOVEC D0,CAAR
        0x4E7A, 0x5802, // MOVEC CAAR,D5
        0x4E7B, 0x0800, // MOVEC D0,USP
        0x4E7A, 0x9800, // MOVEC USP,A1
        0x4E7B, 0x0803, // MOVEC D0,MSP
        0x4E7A, 0xA803, // MOVEC MSP,A2
        0x4E7A, 0xB804, // MOVEC ISP,A3
        0x4E7B, 0x0804, // MOVEC D0,ISP
    ]);
    c.d[0] = 0xFFFF_FFFF;
    c.sr = 0x271F;
    for _ in 0..16 {
        c.step(&mut m, 0);
    }
    assert_eq!(c.pc, 0x1040);
    assert_eq!(c.vbr, 0xFFFF_FFFF);
    assert_eq!(c.d[1], 0xFFFF_FFFF);
    // CACR: クリア要求（CD CED CI CEI）は 0 に戻り、未実装ビットは 0
    assert_eq!(c.cacr, 0x3313);
    assert_eq!(c.d[2], 0x3313);
    assert_eq!((c.sfc, c.d[3]), (7, 7));
    assert_eq!((c.dfc, c.d[4]), (7, 7));
    assert_eq!((c.caar, c.d[5]), (0xFFFF_FFFF, 0xFFFF_FFFF));
    assert_eq!((c.usp, c.a[1]), (0xFFFF_FFFF, 0xFFFF_FFFF));
    assert_eq!((c.msp, c.a[2]), (0xFFFF_FFFF, 0xFFFF_FFFF));
    // ISP は使用中なので A7 が実体
    assert_eq!(c.a[3], 0x8000);
    assert_eq!(c.a[7], 0xFFFF_FFFF);
    // 条件コードは変わらない
    assert_eq!(c.sr, 0x271F);
}

#[test]
fn movec_stack_pointers_when_master_is_active() {
    // M=1: MSP が A7、ISP は退避値
    let (mut c, mut m) = boot(&[0x4E7A, 0x0803, 0x4E7A, 0x1804, 0x4E7B, 0x2804, 0x4E7B, 0x3803]);
    c.sr = 0x3000;
    c.a[7] = 0x6000;
    c.d[2] = 0x7800;
    c.d[3] = 0x5800;
    for _ in 0..4 {
        c.step(&mut m, 0);
    }
    assert_eq!(c.d[0], 0x6000);
    assert_eq!(c.d[1], 0x8000);
    assert_eq!(c.isp, 0x7800);
    assert_eq!(c.a[7], 0x5800);
}

#[test]
fn movec_unknown_register_is_illegal() {
    // 68EC030 に無い制御レジスタ: TC($003) ITT0($004) MMUSR($805) URP($806) SRP($807) など
    for code in [0x003u16, 0x004, 0x005, 0x006, 0x007, 0x805, 0x806, 0x807, 0x808, 0xFFF, 0x010] {
        for op in [0x4E7Au16, 0x4E7B] {
            let (mut c, mut m) = boot(&[op, code]);
            expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
        }
    }
}

#[test]
fn movec_is_privileged() {
    let (mut c, mut m) = boot(&[0x4E7A, 0x0801]);
    user_mode(&mut c, 0x7000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(8));
    assert_eq!(m.r32(c.a[7] + 2), 0x1000);
}

#[test]
fn move_from_sr_is_privileged_and_move_from_ccr_is_not() {
    // MOVE SR,D0
    let (mut c, mut m) = boot(&[0x40C0]);
    user_mode(&mut c, 0x7000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(8));
    // スーパバイザなら読める
    let (mut c, mut m) = boot(&[0x40C0]);
    c.sr = 0x2715;
    c.d[0] = 0xFFFF_FFFF;
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0xFFFF_2715);
    // MOVE CCR,D0 / MOVE CCR,(A0) はユーザーモードでも可
    let (mut c, mut m) = boot(&[0x42C0, 0x42D0]);
    user_mode(&mut c, 0x7000);
    c.sr = 0x0015;
    c.d[0] = 0xFFFF_FFFF;
    c.a[0] = 0x2000;
    m.w16(0x2000, 0xFFFF);
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0xFFFF_0015);
    c.step(&mut m, 0);
    assert_eq!(m.r16(0x2000), 0x0015);
    assert_eq!(c.pc, 0x1004);
}

#[test]
fn moves_reads_and_writes() {
    // MOVES.L D1,(A0) / MOVES.W (A0),A2 / MOVES.B (A0)+,D3 / MOVES.B D1,-(A0)
    let (mut c, mut m) = boot(&[0x0E90, 0x1800, 0x0E50, 0xA000, 0x0E18, 0x3000, 0x0E20, 0x1800]);
    c.a[0] = 0x2000;
    c.d[1] = 0x89AB_CDEF;
    c.d[3] = 0x1111_1111;
    c.sr = 0x271F;
    c.step(&mut m, 0);
    assert_eq!(m.r32(0x2000), 0x89AB_CDEF);
    c.step(&mut m, 0);
    assert_eq!(c.a[2], 0xFFFF_89AB);
    c.step(&mut m, 0);
    assert_eq!(c.d[3], 0x1111_1189);
    assert_eq!(c.a[0], 0x2001);
    c.step(&mut m, 0);
    assert_eq!(c.a[0], 0x2000);
    assert_eq!(m.ram[0x2000], 0xEF);
    // 条件コードは変わらない
    assert_eq!(c.sr, 0x271F);
    assert_eq!(c.pc, 0x1010);

    // ユーザーモードでは特権違反
    let (mut c, mut m) = boot(&[0x0E90, 0x1800]);
    user_mode(&mut c, 0x7000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(8));
    // Dn は EA にできない
    let (mut c, mut m) = boot(&[0x0E80, 0x1800]);
    expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
}

// ----------------------------------------------------------------------
// 乗除算
// ----------------------------------------------------------------------

/// MULx.L / DIVx.L を D1 をソースにして実行。戻り値は (D0, D2, CCR)。
fn muldiv(op: u16, ext: u16, d0: u32, d1: u32, d2: u32) -> (u32, u32, u16) {
    let (mut c, mut m) = boot(&[op, ext]);
    c.d[0] = d0;
    c.d[1] = d1;
    c.d[2] = d2;
    c.sr = 0x2710;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1004, "例外になった");
    (c.d[0], c.d[2], c.sr & 0x1F)
}

#[test]
fn mulu_l_32bit() {
    // MULU.L D1,D0
    assert_eq!(muldiv(0x4C01, 0x0000, 3, 5, 0x77), (15, 0x77, X));
    assert_eq!(muldiv(0x4C01, 0x0000, 0, 5, 0x77), (0, 0x77, X | Z));
    assert_eq!(muldiv(0x4C01, 0x0000, 0x8000_0000, 1, 0), (0x8000_0000, 0, X | N));
    // 上位 32 ビットが 0 でなければオーバーフロー
    assert_eq!(muldiv(0x4C01, 0x0000, 0x10000, 0x10000, 0), (0, 0, X | Z | V));
    assert_eq!(muldiv(0x4C01, 0x0000, 0xFFFF_FFFF, 2, 0), (0xFFFF_FFFE, 0, X | N | V));
    assert_eq!(muldiv(0x4C01, 0x0000, 0xFFFF_FFFF, 1, 0), (0xFFFF_FFFF, 0, X | N));
}

#[test]
fn muls_l_32bit() {
    // MULS.L D1,D0
    assert_eq!(muldiv(0x4C01, 0x0800, 0xFFFF_FFFE, 3, 0x77), (0xFFFF_FFFA, 0x77, X | N));
    assert_eq!(muldiv(0x4C01, 0x0800, 0xFFFF_FFFF, 0xFFFF_FFFF, 0), (1, 0, X));
    // 符号つき 32 ビットに収まらなければオーバーフロー
    assert_eq!(muldiv(0x4C01, 0x0800, 0x4000_0000, 4, 0), (0, 0, X | Z | V));
    assert_eq!(muldiv(0x4C01, 0x0800, 0x7FFF_FFFF, 2, 0), (0xFFFF_FFFE, 0, X | N | V));
    assert_eq!(muldiv(0x4C01, 0x0800, 0x8000_0000, 0xFFFF_FFFF, 0), (0x8000_0000, 0, X | N | V));
    assert_eq!(muldiv(0x4C01, 0x0800, 0x8000_0000, 1, 0), (0x8000_0000, 0, X | N));
}

#[test]
fn mul_l_64bit() {
    // MULU.L D1,D2:D0
    assert_eq!(muldiv(0x4C01, 0x0402, 0xFFFF_FFFF, 0xFFFF_FFFF, 0x77), (1, 0xFFFF_FFFE, X | N));
    assert_eq!(muldiv(0x4C01, 0x0402, 0x10000, 0x10000, 0x77), (0, 1, X));
    assert_eq!(muldiv(0x4C01, 0x0402, 0, 0x10000, 0x77), (0, 0, X | Z));
    // MULS.L D1,D2:D0
    assert_eq!(muldiv(0x4C01, 0x0C02, 0xFFFF_FFFF, 0xFFFF_FFFF, 0x77), (1, 0, X));
    assert_eq!(muldiv(0x4C01, 0x0C02, 0xFFFF_FFFF, 2, 0x77), (0xFFFF_FFFE, 0xFFFF_FFFF, X | N));
    assert_eq!(muldiv(0x4C01, 0x0C02, 0x8000_0000, 0x8000_0000, 0), (0, 0x4000_0000, X));
}

#[test]
fn mul_l_with_memory_and_immediate() {
    // MULU.L #$100,D3 / MULS.L (A0),D3
    let (mut c, mut m) = boot(&[0x4C3C, 0x3000, 0x0000, 0x0100, 0x4C10, 0x3800]);
    c.d[3] = 0x1234;
    c.a[0] = 0x2000;
    m.w32(0x2000, 0xFFFF_FFFF);
    c.step(&mut m, 0);
    assert_eq!(c.d[3], 0x123400);
    assert_eq!(c.pc, 0x1008);
    c.step(&mut m, 0);
    assert_eq!(c.d[3], 0xFFED_CC00);
    // MULU.L A0,D0 は不当命令
    let (mut c, mut m) = boot(&[0x4C08, 0x0000]);
    expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
}

#[test]
fn divu_l() {
    // DIVU.L D1,D0（32 ÷ 32、商だけ）
    assert_eq!(muldiv(0x4C41, 0x0000, 100, 7, 0x77), (14, 0x77, X));
    assert_eq!(muldiv(0x4C41, 0x0000, 0, 7, 0x77), (0, 0x77, X | Z));
    assert_eq!(muldiv(0x4C41, 0x0000, 0xFFFF_FFFF, 1, 0x77), (0xFFFF_FFFF, 0x77, X | N));
    // DIVUL.L D1,D2:D0（32 ÷ 32、D2 に余り）
    assert_eq!(muldiv(0x4C41, 0x0002, 100, 7, 0x77), (14, 2, X));
    // DIVU.L D1,D2:D0（64 ÷ 32）
    assert_eq!(muldiv(0x4C41, 0x0402, 0, 0x10, 1), (0x1000_0000, 0, X));
    assert_eq!(muldiv(0x4C41, 0x0402, 5, 0xFFFF_FFFF, 0xFFFF_FFFE), (0xFFFF_FFFF, 4, X | N));
    // 商が 32 ビットに収まらない: V を立て、レジスタは変えない
    let (d0, d2, ccr) = muldiv(0x4C41, 0x0402, 0, 0x10, 0x10);
    assert_eq!((d0, d2), (0, 0x10));
    assert_eq!(ccr & (V | C | X), V | X);
}

#[test]
fn divs_l() {
    // DIVSL.L D1,D2:D0（32 ÷ 32）: 余りの符号は被除数に合わせる
    assert_eq!(muldiv(0x4C41, 0x0802, (-100i32) as u32, 7, 0x77), ((-14i32) as u32, (-2i32) as u32, X | N));
    assert_eq!(muldiv(0x4C41, 0x0802, 100, (-7i32) as u32, 0x77), ((-14i32) as u32, 2, X | N));
    assert_eq!(muldiv(0x4C41, 0x0802, (-100i32) as u32, (-7i32) as u32, 0x77), (14, (-2i32) as u32, X));
    // DIVS.L D1,D0（商だけ）
    assert_eq!(muldiv(0x4C41, 0x0800, (-100i32) as u32, 7, 0x77), ((-14i32) as u32, 0x77, X | N));
    // DIVS.L D1,D2:D0（64 ÷ 32）
    assert_eq!(muldiv(0x4C41, 0x0C02, (-100i32) as u32, (-7i32) as u32, 0xFFFF_FFFF), (14, (-2i32) as u32, X));
    // 64 ÷ 32 で商が 2^31: 符号つきに収まらない
    let (d0, d2, ccr) = muldiv(0x4C41, 0x0C02, 0, 2, 1);
    assert_eq!((d0, d2), (0, 1));
    assert_eq!(ccr & (V | C), V);
    // $80000000 ÷ -1 もオーバーフロー
    let (d0, d2, ccr) = muldiv(0x4C41, 0x0802, 0x8000_0000, 0xFFFF_FFFF, 0x77);
    assert_eq!((d0, d2), (0x8000_0000, 0x77));
    assert_eq!(ccr & (V | C), V);
    // 最小の商 -2^31 は収まる
    assert_eq!(muldiv(0x4C41, 0x0C02, 0, 2, 0xFFFF_FFFF), (0x8000_0000, 0, X | N));
}

#[test]
fn div_l_by_zero() {
    // DIVU.L D1,D0 で D1 = 0
    let (mut c, mut m) = boot(&[0x4C41, 0x0000]);
    c.d[0] = 100;
    expect_exception(&mut c, &mut m, 5, 0x2014, 0x1004, 12);
    assert_eq!(m.r32(c.a[7] + 8), 0x1000);
    assert_eq!(c.d[0], 100);
    // DIVS.L #0,D0
    let (mut c, mut m) = boot(&[0x4C7C, 0x0800, 0, 0]);
    expect_exception(&mut c, &mut m, 5, 0x2014, 0x1008, 12);
}

// ----------------------------------------------------------------------
// そのほかの追加命令
// ----------------------------------------------------------------------

#[test]
fn extb_l() {
    let (mut c, mut m) = boot(&[0x49C0, 0x49C1, 0x49C2]);
    c.d[0] = 0x1234_5680;
    c.d[1] = 0xFFFF_FF7F;
    c.d[2] = 0xFFFF_FF00;
    c.sr = 0x271F;
    c.step(&mut m, 0);
    assert_eq!(c.d[0], 0xFFFF_FF80);
    assert_eq!(c.sr & 0x1F, X | N);
    c.step(&mut m, 0);
    assert_eq!(c.d[1], 0x7F);
    assert_eq!(c.sr & 0x1F, X);
    c.step(&mut m, 0);
    assert_eq!(c.d[2], 0);
    assert_eq!(c.sr & 0x1F, X | Z);
}

#[test]
fn link_l_and_rtd() {
    // LINK.L A6,#-$10000
    let (mut c, mut m) = boot(&[0x480E, 0xFFFF, 0x0000]);
    c.a[6] = 0x1234_5678;
    c.step(&mut m, 0);
    assert_eq!(m.r32(0x7FFC), 0x1234_5678);
    assert_eq!(c.a[6], 0x7FFC);
    assert_eq!(c.a[7], 0x7FFCu32.wrapping_sub(0x10000));
    assert_eq!(c.pc, 0x1006);

    // RTD #8
    let (mut c, mut m) = boot(&[0x4E74, 0x0008]);
    c.a[7] = 0x7000;
    m.w32(0x7000, 0x2000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x2000);
    assert_eq!(c.a[7], 0x700C);
    // RTD #-4
    let (mut c, mut m) = boot(&[0x4E74, 0xFFFC]);
    c.a[7] = 0x7000;
    m.w32(0x7000, 0x2000);
    c.step(&mut m, 0);
    assert_eq!(c.a[7], 0x7000);
}

#[test]
fn branch_long_displacement() {
    // BRA.L
    let (mut c, mut m) = boot(&[0x60FF, 0x0000, 0x1000]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x2002);
    // 後ろ向き
    let (mut c, mut m) = boot(&[0x60FF, 0xFFFF, 0xFFFE]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1000);
    // BSR.L : 戻り番地はディスプレースメントの次
    let (mut c, mut m) = boot(&[0x61FF, 0x0000, 0x1000]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x2002);
    assert_eq!(c.a[7], 0x7FFC);
    assert_eq!(m.r32(0x7FFC), 0x1006);
    // BEQ.L 不成立 / 成立
    let (mut c, mut m) = boot(&[0x67FF, 0x0000, 0x1000]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1006);
    let (mut c, mut m) = boot(&[0x67FF, 0x0000, 0x1000]);
    c.sr |= Z;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x2002);
}

#[test]
fn trapcc() {
    // TRAPT（オペランドなし）
    let (mut c, mut m) = boot(&[0x50FC]);
    expect_exception(&mut c, &mut m, 7, 0x201C, 0x1002, 12);
    assert_eq!(m.r32(c.a[7] + 8), 0x1000);
    // TRAPT.W #imm
    let (mut c, mut m) = boot(&[0x50FA, 0x1234]);
    expect_exception(&mut c, &mut m, 7, 0x201C, 0x1004, 12);
    // TRAPT.L #imm
    let (mut c, mut m) = boot(&[0x50FB, 0x1234, 0x5678]);
    expect_exception(&mut c, &mut m, 7, 0x201C, 0x1006, 12);
    // TRAPF は読み飛ばすだけ
    let (mut c, mut m) = boot(&[0x51FC, 0x51FA, 0, 0x51FB, 0, 0]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1002);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1006);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x100C);
    // TRAPEQ は Z で決まる
    let (mut c, mut m) = boot(&[0x57FC, 0x57FC]);
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1002);
    c.sr |= Z;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(7));
    // モード 7 のレジスタ 5〜7 は不当命令
    let (mut c, mut m) = boot(&[0x50FD]);
    expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
}

#[test]
fn tst_extended_addressing() {
    // TST.L A0 / TST.W A1 / TST.W (d16,PC) / TST.L #imm / TST.B #imm / TST.B (d8,PC,D0.W)
    let (mut c, mut m) = boot(&[
        0x4A88, 0x4A49, 0x4A7A, 0x0FFA, 0x4ABC, 0x0000, 0x0000, 0x4A3C, 0x0080, 0x4A3B, 0x0000,
    ]);
    c.a[0] = 0x8000_0000;
    c.a[1] = 0xFFFF_0000;
    m.w16(0x2000, 0x8000);
    c.sr = 0x271F;
    c.step(&mut m, 0);
    assert_eq!(c.sr & 0x1F, X | N);
    c.step(&mut m, 0);
    assert_eq!(c.sr & 0x1F, X | Z);
    c.step(&mut m, 0);
    assert_eq!(c.sr & 0x1F, X | N);
    c.step(&mut m, 0);
    assert_eq!(c.sr & 0x1F, X | Z);
    assert_eq!(c.pc, 0x100E);
    c.step(&mut m, 0);
    assert_eq!(c.sr & 0x1F, X | N);
    assert_eq!(c.pc, 0x1012);
    // (0,PC,D0.W) は拡張ワード自身の番地 $1014 を読む: 上位バイトは $00
    c.step(&mut m, 0);
    assert_eq!(c.sr & 0x1F, X | Z);
    assert_eq!(c.pc, 0x1016);
    // TST.B A0 は不当命令
    let (mut c, mut m) = boot(&[0x4A08]);
    expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
}

#[test]
fn cmpi_pc_relative() {
    // CMPI.W #$1234,(d16,PC) : d16 の番地 $1004 + $0FFC = $2000
    let (mut c, mut m) = boot(&[0x0C7A, 0x1234, 0x0FFC, 0x0C3B, 0x0005, 0x0000, 0x0CBA, 0x0000, 0x0001, 0x0FF0]);
    m.w16(0x2000, 0x1234);
    m.w32(0x2000 + 2, 0);
    c.step(&mut m, 0);
    assert_eq!(c.sr & 0x0F, Z);
    assert_eq!(c.pc, 0x1006);
    // CMPI.B #5,(0,PC,D0.W) : 拡張ワード $100A の上位バイト $00 と比べる → 0 - 5
    c.step(&mut m, 0);
    assert_eq!(c.sr & 0x0F, N | C);
    assert_eq!(c.pc, 0x100C);
    // CMPI.L #1,(d16,PC) : $1012 + $0FF0 = $2002
    c.step(&mut m, 0);
    assert_eq!(c.sr & 0x0F, N | C);
    assert_eq!(c.pc, 0x1014);
}

#[test]
fn chk_l() {
    // CHK.L D1,D0
    let run = |d0: u32, d1: u32| {
        let (mut c, mut m) = boot(&[0x4101]);
        c.d[0] = d0;
        c.d[1] = d1;
        c.sr = 0x2700;
        c.step(&mut m, 0);
        (c.pc, c.a[7], m.r16(c.a[7] + 6), m.r16(c.a[7]) & N)
    };
    // 範囲内
    assert_eq!(run(0x10000, 0x10000).0, 0x1002);
    assert_eq!(run(0, 0x7FFF_FFFF).0, 0x1002);
    // 上限を超える（ワードの CHK では見えない差）: N = 0
    assert_eq!(run(0x10001, 0x10000), (VEC(6), 0x8000 - 12, 0x2018, 0));
    // 負: N = 1
    let (mut c, mut m) = boot(&[0x4101]);
    c.d[0] = 0xFFFF_FFFF;
    c.d[1] = 0x10000;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(6));
    assert_eq!(c.sr & N, N);
    assert_eq!(m.r32(c.a[7] + 2), 0x1002);
    assert_eq!(m.r32(c.a[7] + 8), 0x1000);
}

#[test]
fn cmp2_and_chk2() {
    // CMP2.B (A0),D1。戻り値は CCR の Z と C
    let cmp2 = |op: u16, ext: u16, lo: u32, hi: u32, v: u32| {
        let (mut c, mut m) = boot(&[op, ext]);
        let sz = match op & 0x0600 {
            0x0000 => 1,
            0x0200 => 2,
            _ => 4,
        };
        c.a[0] = 0x2000;
        match sz {
            1 => {
                m.ram[0x2000] = lo as u8;
                m.ram[0x2001] = hi as u8;
            }
            2 => {
                m.w16(0x2000, lo as u16);
                m.w16(0x2002, hi as u16);
            }
            _ => {
                m.w32(0x2000, lo);
                m.w32(0x2004, hi);
            }
        }
        c.d[1] = v;
        c.a[1] = v;
        c.sr = 0x2700;
        c.step(&mut m, 0);
        assert_eq!(c.pc, 0x1004);
        c.sr & (Z | C)
    };
    // 符号なしの境界 [$10, $20]
    assert_eq!(cmp2(0x00D0, 0x1000, 0x10, 0x20, 0x15), 0);
    assert_eq!(cmp2(0x00D0, 0x1000, 0x10, 0x20, 0x10), Z);
    assert_eq!(cmp2(0x00D0, 0x1000, 0x10, 0x20, 0x20), Z);
    assert_eq!(cmp2(0x00D0, 0x1000, 0x10, 0x20, 0x21), C);
    assert_eq!(cmp2(0x00D0, 0x1000, 0x10, 0x20, 0x0F), C);
    // データレジスタはオペランドの大きさだけを比べる
    assert_eq!(cmp2(0x00D0, 0x1000, 0x10, 0x20, 0xFFFF_FF15), 0);
    // 符号つきの境界 [-16, +16]
    assert_eq!(cmp2(0x00D0, 0x1000, 0xF0, 0x10, 0x00), 0);
    assert_eq!(cmp2(0x00D0, 0x1000, 0xF0, 0x10, 0xFF), 0);
    assert_eq!(cmp2(0x00D0, 0x1000, 0xF0, 0x10, 0xF0), Z);
    assert_eq!(cmp2(0x00D0, 0x1000, 0xF0, 0x10, 0x11), C);
    assert_eq!(cmp2(0x00D0, 0x1000, 0xF0, 0x10, 0xEF), C);
    // 符号なしで広い境界 [$10, $F0]
    assert_eq!(cmp2(0x00D0, 0x1000, 0x10, 0xF0, 0x80), 0);
    assert_eq!(cmp2(0x00D0, 0x1000, 0x10, 0xF0, 0x05), C);
    // 下限 = 上限
    assert_eq!(cmp2(0x00D0, 0x1000, 0x40, 0x40, 0x40), Z);
    assert_eq!(cmp2(0x00D0, 0x1000, 0x40, 0x40, 0x41), C);
    // ワード
    assert_eq!(cmp2(0x02D0, 0x1000, 0x1000, 0x2000, 0x1800), 0);
    assert_eq!(cmp2(0x02D0, 0x1000, 0x1000, 0x2000, 0x2001), C);
    assert_eq!(cmp2(0x02D0, 0x1000, 0x1000, 0x2000, 0xABCD_2000), Z);
    // アドレスレジスタ: 境界を符号拡張して 32 ビットで比べる。[-16, +16]
    assert_eq!(cmp2(0x02D0, 0x9000, 0xFFF0, 0x0010, 0xFFFF_FFF8), 0);
    assert_eq!(cmp2(0x02D0, 0x9000, 0xFFF0, 0x0010, 0x0000_FFF8), C);
    assert_eq!(cmp2(0x02D0, 0x9000, 0xFFF0, 0x0010, 0xFFFF_FFF0), Z);
    assert_eq!(cmp2(0x00D0, 0x9000, 0x10, 0x20, 0x0000_0115), C);
    // ロング
    assert_eq!(cmp2(0x04D0, 0x1000, 0x1000, 0x2_0000, 0x1_8000), 0);
    assert_eq!(cmp2(0x04D0, 0x1000, 0x1000, 0x2_0000, 0x2_0001), C);
    assert_eq!(cmp2(0x04D0, 0x1000, 0x8000_0000, 0x7FFF_FFFF, 0), 0);
    // CHK2 は範囲内なら何もしない
    assert_eq!(cmp2(0x00D0, 0x1800, 0x10, 0x20, 0x15), 0);
    assert_eq!(cmp2(0x00D0, 0x1800, 0x10, 0x20, 0x20), Z);

    // CHK2.W (A0),D1 で範囲外: CHK 例外（ベクタ 6、形式 $2）
    let (mut c, mut m) = boot(&[0x02D0, 0x1800]);
    c.a[0] = 0x2000;
    m.w16(0x2000, 0x1000);
    m.w16(0x2002, 0x2000);
    c.d[1] = 0x2001;
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(6));
    assert_eq!(c.a[7], 0x8000 - 12);
    assert_eq!(m.r32(c.a[7] + 2), 0x1004);
    assert_eq!(m.r16(c.a[7] + 6), 0x2018);
    assert_eq!(m.r32(c.a[7] + 8), 0x1000);

    // CMP2 (d16,PC) も可。Dn や (An)+ は不当命令
    let (mut c, mut m) = boot(&[0x02FA, 0x1000, 0x0FFC]);
    m.w16(0x2000, 0x1000);
    m.w16(0x2002, 0x2000);
    c.d[1] = 0x1000;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1006);
    assert_eq!(c.sr & (Z | C), Z);
    for op in [0x02C0u16, 0x02D8, 0x02E0, 0x02FC] {
        let (mut c, mut m) = boot(&[op, 0x1000]);
        expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
    }
}

#[test]
fn cas() {
    // CAS.L D0,D1,(A0) : 一致 → 書き換え
    let (mut c, mut m) = boot(&[0x0ED0, 0x0040]);
    c.a[0] = 0x2000;
    m.w32(0x2000, 0x1111_1111);
    c.d[0] = 0x1111_1111;
    c.d[1] = 0x2222_2222;
    c.sr = 0x2710;
    c.step(&mut m, 0);
    assert_eq!(m.r32(0x2000), 0x2222_2222);
    assert_eq!(c.d[0], 0x1111_1111);
    assert_eq!(c.sr & 0x1F, X | Z);
    assert_eq!(c.pc, 0x1004);

    // 不一致 → Dc に読み込む。条件コードは (ea) - Dc
    let (mut c, mut m) = boot(&[0x0ED0, 0x0040]);
    c.a[0] = 0x2000;
    m.w32(0x2000, 0x3333_3333);
    c.d[0] = 0x1111_1111;
    c.d[1] = 0x2222_2222;
    c.step(&mut m, 0);
    assert_eq!(m.r32(0x2000), 0x3333_3333);
    assert_eq!(c.d[0], 0x3333_3333);
    assert_eq!(c.sr & 0x0F, 0);

    // CAS.B D0,D1,(A0) : 1 - 2 → N と C。Dc は下位バイトだけ変わる
    let (mut c, mut m) = boot(&[0x0AD0, 0x0040]);
    c.a[0] = 0x2000;
    m.ram[0x2000] = 0x01;
    c.d[0] = 0xAABB_CC02;
    c.d[1] = 0xFF;
    c.step(&mut m, 0);
    assert_eq!(m.ram[0x2000], 0x01);
    assert_eq!(c.d[0], 0xAABB_CC01);
    assert_eq!(c.sr & 0x0F, N | C);

    // CAS.W D2,D3,(A0)+ : 上位は比べない
    let (mut c, mut m) = boot(&[0x0CD8, 0x00C2]);
    c.a[0] = 0x2000;
    m.w16(0x2000, 0x8000);
    m.w16(0x2002, 0x5555);
    c.d[2] = 0xFFFF_8000;
    c.d[3] = 0x1234_ABCD;
    c.step(&mut m, 0);
    assert_eq!(m.r16(0x2000), 0xABCD);
    assert_eq!(m.r16(0x2002), 0x5555);
    assert_eq!(c.a[0], 0x2002);
    assert_eq!(c.sr & 0x0F, Z);

    // オーバーフロー: $80 - $01 = $7F
    let (mut c, mut m) = boot(&[0x0AD0, 0x0040]);
    c.a[0] = 0x2000;
    m.ram[0x2000] = 0x80;
    c.d[0] = 0x01;
    c.step(&mut m, 0);
    assert_eq!(c.sr & 0x0F, V);
    assert_eq!(c.d[0], 0x80);

    // CAS Dn は不当命令
    let (mut c, mut m) = boot(&[0x0EC0, 0x0040]);
    expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
}

#[test]
fn cas2() {
    // CAS2.L D0:D1,D2:D3,(A0):(A1)
    let setup = |m1: u32, m2: u32| {
        let (mut c, mut m) = boot(&[0x0EFC, 0x8080, 0x90C1]);
        c.a[0] = 0x2000;
        c.a[1] = 0x3000;
        m.w32(0x2000, m1);
        m.w32(0x3000, m2);
        c.d[0] = 0x1111;
        c.d[1] = 0x2222;
        c.d[2] = 0xAAAA;
        c.d[3] = 0xBBBB;
        c.step(&mut m, 0);
        assert_eq!(c.pc, 0x1006);
        (c, m)
    };
    // 両方一致
    let (c, m) = setup(0x1111, 0x2222);
    assert_eq!((m.r32(0x2000), m.r32(0x3000)), (0xAAAA, 0xBBBB));
    assert_eq!((c.d[0], c.d[1]), (0x1111, 0x2222));
    assert_eq!(c.sr & 0x0F, Z);
    // 2 つめが不一致: どちらも書かず、両方の Dc に読み込む
    let (c, m) = setup(0x1111, 0x9999);
    assert_eq!((m.r32(0x2000), m.r32(0x3000)), (0x1111, 0x9999));
    assert_eq!((c.d[0], c.d[1]), (0x1111, 0x9999));
    assert_eq!(c.sr & 0x0F, 0);
    // 1 つめが不一致
    let (c, m) = setup(0x0005, 0x2222);
    assert_eq!((m.r32(0x2000), m.r32(0x3000)), (0x0005, 0x2222));
    assert_eq!((c.d[0], c.d[1]), (0x0005, 0x2222));
    // 5 - $1111 は借りが出る
    assert_eq!(c.sr & 0x0F, N | C);

    // CAS2.W D0:D1,D2:D3,(A0):(D4) : データレジスタをポインタにもできる
    let (mut c, mut m) = boot(&[0x0CFC, 0x8080, 0x40C1]);
    c.a[0] = 0x2000;
    c.d[4] = 0x3000;
    m.w16(0x2000, 0x1111);
    m.w16(0x3000, 0x2222);
    c.d[0] = 0xFFFF_1111;
    c.d[1] = 0xFFFF_2222;
    c.d[2] = 0xAAAA;
    c.d[3] = 0xBBBB;
    c.step(&mut m, 0);
    assert_eq!((m.r16(0x2000), m.r16(0x3000)), (0xAAAA, 0xBBBB));
    assert_eq!(c.sr & 0x0F, Z);
}

#[test]
fn pack_and_unpk() {
    // PACK D0,D1,#0
    let (mut c, mut m) = boot(&[0x8340, 0x0000, 0x8340, 0x0101]);
    c.d[0] = 0xFFFF_3432;
    c.d[1] = 0xFFFF_FFFF;
    c.sr = 0x271F;
    c.step(&mut m, 0);
    assert_eq!(c.d[1], 0xFFFF_FF42);
    assert_eq!(c.sr, 0x271F);
    // 調整値を足してから詰める: $3432 + $0101 = $3533 → $53
    c.step(&mut m, 0);
    assert_eq!(c.d[1], 0xFFFF_FF53);

    // UNPK D0,D1,#$3030
    let (mut c, mut m) = boot(&[0x8380, 0x3030]);
    c.d[0] = 0xFFFF_FF42;
    c.d[1] = 0xFFFF_FFFF;
    c.step(&mut m, 0);
    assert_eq!(c.d[1], 0xFFFF_3432);

    // PACK -(A0),-(A1),#0
    let (mut c, mut m) = boot(&[0x8348, 0x0000]);
    c.a[0] = 0x2002;
    c.a[1] = 0x3001;
    m.ram[0x2000] = 0x34;
    m.ram[0x2001] = 0x32;
    c.step(&mut m, 0);
    assert_eq!(m.ram[0x3000], 0x42);
    assert_eq!((c.a[0], c.a[1]), (0x2000, 0x3000));

    // UNPK -(A0),-(A1),#$3030
    let (mut c, mut m) = boot(&[0x8388, 0x3030]);
    c.a[0] = 0x2001;
    c.a[1] = 0x3002;
    m.ram[0x2000] = 0x42;
    c.step(&mut m, 0);
    assert_eq!((m.ram[0x3000], m.ram[0x3001]), (0x34, 0x32));
    assert_eq!((c.a[0], c.a[1]), (0x2000, 0x3000));
    assert_eq!(c.pc, 0x1004);
}

#[test]
fn movem_predecrement_writes_decremented_base() {
    // MOVEM.L D0/A0,-(A0) : 68020 以降は、減らしたあとの A0 を書く
    let (mut c, mut m) = boot(&[0x48E0, 0x8080]);
    c.a[0] = 0x2010;
    c.d[0] = 0x1234_5678;
    c.step(&mut m, 0);
    assert_eq!(c.a[0], 0x2008);
    assert_eq!(m.r32(0x200C), 0x200C);
    assert_eq!(m.r32(0x2008), 0x1234_5678);
    // 68000 は最初の値
    let mut m = Mem::new();
    m.code(0x1000, &[0x48E0, 0x8080]);
    let mut c = Cpu::new();
    c.reset(&mut m);
    c.a[0] = 0x2010;
    c.step(&mut m, 0);
    assert_eq!(m.r32(0x200C), 0x2010);
}

#[test]
fn no_dummy_reads_on_clr_scc_movem() {
    // CLR.W (A0) / ST (A1) / MOVEM.W (A2),D0 : 68000 のような余分な読み出しをしない
    let (mut c, mut m) = boot(&[0x4250, 0x50D1, 0x4C92, 0x0001]);
    c.a[0] = 0x2000;
    c.a[1] = 0x3000;
    c.a[2] = 0x5000;
    m.w16(0x2000, 0xFFFF);
    m.w16(0x5000, 0x1234);
    m.rlog.clear();
    c.step(&mut m, 0);
    c.step(&mut m, 0);
    c.step(&mut m, 0);
    assert_eq!(m.r16(0x2000), 0);
    assert_eq!(m.ram[0x3000], 0xFF);
    assert_eq!(c.d[0], 0x1234);
    let data: Vec<u32> = m.rlog.iter().copied().filter(|a| *a >= 0x2000).collect();
    assert_eq!(data, vec![0x5000]);
}

// ----------------------------------------------------------------------
// ビットフィールド
// ----------------------------------------------------------------------

/// データレジスタ D0 に対するビットフィールド命令。戻り値は (D0, D1, NZVC)。
fn bf_reg(op: u16, ext: u16, d0: u32, d1: u32) -> (u32, u32, u16) {
    let (mut c, mut m) = boot(&[op, ext]);
    c.d[0] = d0;
    c.d[1] = d1;
    c.d[2] = 36;
    c.d[3] = 40;
    c.sr = 0x271F;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1004);
    assert_eq!(c.sr & X, X, "X は変わらない");
    (c.d[0], c.d[1], c.sr & 0x0F)
}

#[test]
fn bitfield_register_extract() {
    // BFEXTU D0{4:8},D1
    assert_eq!(bf_reg(0xE9C0, 0x1108, 0x1234_5678, 0), (0x1234_5678, 0x23, 0));
    // BFEXTU D0{0:32},D1（幅 0 は 32）
    assert_eq!(bf_reg(0xE9C0, 0x1000, 0x8234_5678, 0), (0x8234_5678, 0x8234_5678, N));
    // BFEXTU D0{4:32},D1 : 端で折り返す
    assert_eq!(bf_reg(0xE9C0, 0x1100, 0x1234_5678, 0), (0x1234_5678, 0x2345_6781, 0));
    // BFEXTU D0{28:8},D1 : 下位 4 ビット + 上位 4 ビット
    assert_eq!(bf_reg(0xE9C0, 0x1708, 0x1234_5678, 0), (0x1234_5678, 0x81, N));
    // BFEXTU D0{31:1},D1
    assert_eq!(bf_reg(0xE9C0, 0x17C1, 0x0000_0001, 0), (1, 1, N));
    // フィールドが 0 なら Z
    assert_eq!(bf_reg(0xE9C0, 0x1108, 0xF00F_FFFF, 0x55), (0xF00F_FFFF, 0, Z));
    // BFEXTS D0{8:4},D1 : 符号拡張
    assert_eq!(bf_reg(0xEBC0, 0x1204, 0x00F0_0000, 0), (0x00F0_0000, 0xFFFF_FFFF, N));
    assert_eq!(bf_reg(0xEBC0, 0x1204, 0x0070_0000, 0), (0x0070_0000, 7, 0));
    assert_eq!(bf_reg(0xEBC0, 0x1204, 0x0080_0000, 0), (0x0080_0000, 0xFFFF_FFF8, N));
    // オフセットと幅をレジスタで: D2 = 36（32 を法として 4）、D3 = 40（同じく 8）
    assert_eq!(bf_reg(0xE9C0, 0x18A3, 0x1234_5678, 0), (0x1234_5678, 0x23, 0));
    // BFEXTU D0{4:8},D0 : 取り出し先が同じレジスタ
    assert_eq!(bf_reg(0xE9C0, 0x0108, 0x1234_5678, 0).0, 0x23);
}

#[test]
fn bitfield_register_modify() {
    // BFTST D0{0:1}
    assert_eq!(bf_reg(0xE8C0, 0x0001, 0x8000_0000, 0), (0x8000_0000, 0, N));
    assert_eq!(bf_reg(0xE8C0, 0x0001, 0x7FFF_FFFF, 0), (0x7FFF_FFFF, 0, Z));
    // BFCHG / BFCLR / BFSET D0{4:8} : 条件コードは元のフィールド
    assert_eq!(bf_reg(0xEAC0, 0x0108, 0x1234_5678, 0), (0x1DC4_5678, 0, 0));
    assert_eq!(bf_reg(0xECC0, 0x0108, 0x1234_5678, 0), (0x1004_5678, 0, 0));
    assert_eq!(bf_reg(0xEEC0, 0x0108, 0x1234_5678, 0), (0x1FF4_5678, 0, 0));
    assert_eq!(bf_reg(0xEEC0, 0x0108, 0x1004_5678, 0), (0x1FF4_5678, 0, Z));
    assert_eq!(bf_reg(0xECC0, 0x0108, 0x1804_5678, 0), (0x1004_5678, 0, N));
    // BFCHG D0{28:8} : 折り返し
    assert_eq!(bf_reg(0xEAC0, 0x0708, 0x1234_5678, 0), (0xE234_5677, 0, N));
    // BFSET D0{0:32}
    assert_eq!(bf_reg(0xEEC0, 0x0000, 0, 0), (0xFFFF_FFFF, 0, Z));
    // BFINS D1,D0{4:8} : 条件コードは入れた値
    assert_eq!(bf_reg(0xEFC0, 0x1108, 0x1234_5678, 0xABCD), (0x1CD4_5678, 0xABCD, N));
    assert_eq!(bf_reg(0xEFC0, 0x1108, 0x1234_5678, 0xAB00), (0x1004_5678, 0xAB00, Z));
    assert_eq!(bf_reg(0xEFC0, 0x1108, 0x1234_5678, 0x7F), (0x17F4_5678, 0x7F, 0));
    // BFINS D1,D0{28:8} : 折り返し
    assert_eq!(bf_reg(0xEFC0, 0x1708, 0x1234_5678, 0xA5), (0x5234_567A, 0xA5, N));
    // BFINS D1,D0{0:32}
    assert_eq!(bf_reg(0xEFC0, 0x1000, 0x1234_5678, 0x8765_4321), (0x8765_4321, 0x8765_4321, N));
}

#[test]
fn bitfield_register_bfffo() {
    // BFFFO D0{4:8},D1 : フィールド $23 = 0010 0011 → 最初の 1 は 2 ビットめ
    assert_eq!(bf_reg(0xEDC0, 0x1108, 0x1234_5678, 0), (0x1234_5678, 6, 0));
    // フィールドが 0 なら オフセット + 幅
    assert_eq!(bf_reg(0xEDC0, 0x1108, 0xF00F_FFFF, 0), (0xF00F_FFFF, 12, Z));
    // 先頭が 1
    assert_eq!(bf_reg(0xEDC0, 0x1108, 0x0800_0000, 0), (0x0800_0000, 4, N));
    // BFFFO D0{0:32}
    assert_eq!(bf_reg(0xEDC0, 0x1000, 0x0000_0001, 0), (1, 31, 0));
    assert_eq!(bf_reg(0xEDC0, 0x1000, 0, 0), (0, 32, Z));
    // オフセットをレジスタで（D2 = 36）: 32 を法とした 4 から数える
    assert_eq!(bf_reg(0xEDC0, 0x18A3, 0x1234_5678, 0), (0x1234_5678, 6, 0));
}

/// メモリ (A0)=$2000 に対するビットフィールド命令。メモリは $1FFC〜 に `bytes` を置く。
fn bf_mem(op: u16, ext: u16, bytes: &[u8], d1: u32, d2: u32) -> (Vec<u8>, u32, u16) {
    let (mut c, mut m) = boot(&[op, ext]);
    m.ram[0x1FFC..0x1FFC + bytes.len()].copy_from_slice(bytes);
    c.a[0] = 0x2000;
    c.d[1] = d1;
    c.d[2] = d2;
    c.d[3] = 8;
    c.sr = 0x2710;
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1004);
    (m.ram[0x1FFC..0x1FFC + bytes.len()].to_vec(), c.d[1], c.sr & 0x0F)
}

const BF: [u8; 12] = [0xDE, 0xAD, 0xBE, 0xEF, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0];

#[test]
fn bitfield_memory_extract() {
    // BFEXTU (A0){4:8},D1
    assert_eq!(bf_mem(0xE9D0, 0x1108, &BF, 0, 0).1, 0x23);
    // BFEXTU (A0){0:8} / {8:16} / {0:32}
    assert_eq!(bf_mem(0xE9D0, 0x1008, &BF, 0, 0).1, 0x12);
    assert_eq!(bf_mem(0xE9D0, 0x1210, &BF, 0, 0).1, 0x3456);
    assert_eq!(bf_mem(0xE9D0, 0x1000, &BF, 0, 0).1, 0x1234_5678);
    // BFEXTU (A0){12:32},D1 : 5 バイトにまたがる
    assert_eq!(bf_mem(0xE9D0, 0x1300, &BF, 0, 0).1, 0x4567_89AB);
    // BFEXTU (A0){31:32} : オフセット 31 → バイト 3 のビット 7 から
    assert_eq!(bf_mem(0xE9D0, 0x17C0, &BF, 0, 0).1, 0x4D5E_6F78);
    // オフセットをレジスタで: 負なら手前のバイト。D2 = -8 → $1FFF
    assert_eq!(bf_mem(0xE9D0, 0x1888, &BF, 0, (-8i32) as u32), (BF.to_vec(), 0xEF, N));
    // D2 = -1、幅 2 : $1FFF の最下位ビットと $2000 の最上位ビット
    assert_eq!(bf_mem(0xE9D0, 0x1882, &BF, 0, (-1i32) as u32).1, 0b10);
    // D2 = -32、幅 32
    assert_eq!(bf_mem(0xE9D0, 0x1880, &BF, 0, (-32i32) as u32).1, 0xDEAD_BEEF);
    // D2 = 36（バイト 4 のビット 4）、幅は D3 = 8
    assert_eq!(bf_mem(0xE9D0, 0x18A3, &BF, 0, 36).1, 0xAB);
    // BFEXTS (A0){4:8} / {8:4}
    assert_eq!(bf_mem(0xEBD0, 0x1108, &BF, 0, 0), (BF.to_vec(), 0x23, 0));
    assert_eq!(bf_mem(0xEBD0, 0x1888, &BF, 0, (-8i32) as u32), (BF.to_vec(), 0xFFFF_FFEF, N));
    // BFTST (A0){8:8}
    assert_eq!(bf_mem(0xE8D0, 0x0208, &BF, 0x55, 0), (BF.to_vec(), 0x55, 0));
    // BFFFO (A0){4:8},D1 : $23 → 4 + 2
    assert_eq!(bf_mem(0xEDD0, 0x1108, &BF, 0, 0).1, 6);
    // BFFFO でオフセットが負: -8 + 0（$EF は先頭が 1）
    assert_eq!(bf_mem(0xEDD0, 0x1888, &BF, 0, (-8i32) as u32), (BF.to_vec(), 0xFFFF_FFF8, N));
    // フィールドが 0: オフセット + 幅
    let zero = [0u8; 12];
    assert_eq!(bf_mem(0xEDD0, 0x1888, &zero, 0, 100), (zero.to_vec(), 108, Z));
}

#[test]
fn bitfield_memory_modify() {
    let with = |at: usize, new: &[u8]| {
        let mut v = BF.to_vec();
        v[at..at + new.len()].copy_from_slice(new);
        v
    };
    // BFINS D1,(A0){4:8} : $12 $34 → $1C $D4
    assert_eq!(bf_mem(0xEFD0, 0x1108, &BF, 0xCD, 0), (with(4, &[0x1C, 0xD4]), 0xCD, N));
    // BFINS D1,(A0){4:32} : 5 バイト
    assert_eq!(bf_mem(0xEFD0, 0x1100, &BF, 0xDEAD_BEEF, 0).0, with(4, &[0x1D, 0xEA, 0xDB, 0xEE, 0xFA]));
    // BFINS D1,(A0){0:32}
    assert_eq!(bf_mem(0xEFD0, 0x1000, &BF, 0x0102_0304, 0), (with(4, &[1, 2, 3, 4]), 0x0102_0304, 0));
    // BFINS で負のオフセット: D2 = -4、幅 8 → $1FFF の下位 4 ビットと $2000 の上位 4 ビット
    assert_eq!(bf_mem(0xEFD0, 0x1888, &BF, 0x00, (-4i32) as u32), (with(3, &[0xE0, 0x02]), 0, Z));
    // BFCLR / BFSET / BFCHG (A0){6:4} : $12 $34 のビット 6〜9 は 1000
    assert_eq!(bf_mem(0xECD0, 0x0184, &BF, 0, 0), (with(4, &[0x10, 0x34]), 0, N));
    assert_eq!(bf_mem(0xEED0, 0x0184, &BF, 0, 0), (with(4, &[0x13, 0xF4]), 0, N));
    assert_eq!(bf_mem(0xEAD0, 0x0184, &BF, 0, 0), (with(4, &[0x11, 0xF4]), 0, N));
    // BFSET (A0){0:32} / BFCLR (A0){1:31}
    assert_eq!(bf_mem(0xEED0, 0x0000, &BF, 0, 0).0, with(4, &[0xFF; 4]));
    assert_eq!(bf_mem(0xECD0, 0x0040 | 31, &BF, 0, 0), (with(4, &[0, 0, 0, 0]), 0, 0));
    // フィールドの外のバイトには触らない: BFSET (A0){8:8}
    assert_eq!(bf_mem(0xEED0, 0x0208, &BF, 0, 0).0, with(5, &[0xFF]));
}

#[test]
fn bitfield_addressing_modes() {
    // BFEXTU (8,A0){0:8},D1
    let (mut c, mut m) = boot(&[0xE9E8, 0x1008, 0x0008]);
    c.a[0] = 0x2000;
    m.ram[0x2008] = 0x5A;
    c.step(&mut m, 0);
    assert_eq!(c.d[1], 0x5A);
    assert_eq!(c.pc, 0x1006);
    // BFTST (d16,PC){0:8} : d16 の番地 $1004 + $0FFC = $2000
    let (mut c, mut m) = boot(&[0xE8FA, 0x0008, 0x0FFC]);
    m.ram[0x2000] = 0x80;
    c.step(&mut m, 0);
    assert_eq!(c.sr & 0x0F, N);
    assert_eq!(c.pc, 0x1006);
    // 書き換える命令は PC 相対を使えない。(An)+ / -(An) / 即値はどれも不可
    for op in [0xECFAu16, 0xEEFB, 0xEAFA, 0xEFFA, 0xE8D8, 0xE9E0, 0xE8FC, 0xE8C8] {
        let (mut c, mut m) = boot(&[op, 0x0008, 0]);
        expect_exception(&mut c, &mut m, 4, 0x0010, 0x1000, 8);
    }
    // メモリの読み出しは必要なバイトだけ（バスエラーの手前で止まる）
    let (mut c, mut m) = boot(&[0xE9D0, 0x1008]);
    m.berr_from = 0x10000;
    c.a[0] = 0xFFFF;
    m.ram[0xFFFF] = 0x77;
    c.step(&mut m, 0);
    assert_eq!(c.d[1], 0x77);
    assert_eq!(c.pc, 0x1004);
}

// ----------------------------------------------------------------------
// MMU 命令（68EC030 では何もしない）
// ----------------------------------------------------------------------

#[test]
fn mmu_instructions_are_no_ops() {
    let (mut c, mut m) = boot(&[
        0xF010, 0x4000, // PMOVE (A0),TC
        0xF010, 0x4200, // PMOVE TC,(A0)
        0xF028, 0x4E00, 0x0010, // PMOVE CRP,(16,A0)
        0xF010, 0x4A00, // PMOVE SRP,(A0)
        0xF010, 0x6200, // PMOVE MMUSR,(A0)
        0xF010, 0x0A00, // PMOVE TT0,(A0)
        0xF039, 0x0C00, 0x0000, 0x2000, // PMOVE ($2000).L,TT1
        0xF010, 0x4100, // PMOVEFD (A0),TC
        0xF000, 0x2400, // PFLUSHA
        0xF000, 0x3010, // PFLUSH #0,#0
        0xF010, 0x3891, // PFLUSH #1,#4,(A0)
        0xF010, 0x2211, // PLOADR #1,(A0)
        0xF010, 0x9E11, // PTESTR #1,(A0),#7
        0x4E71,
    ]);
    c.a[0] = 0x2000;
    for i in 0..0x20 {
        m.ram[0x2000 + i] = 0xEE;
    }
    c.sr = 0x271F;
    let regs = (c.d, c.a);
    let mut pcs = vec![];
    for _ in 0..13 {
        c.step(&mut m, 0);
        pcs.push(c.pc);
    }
    assert_eq!(
        pcs,
        vec![0x1004, 0x1008, 0x100E, 0x1012, 0x1016, 0x101A, 0x1022, 0x1026, 0x102A, 0x102E, 0x1032, 0x1036, 0x103A]
    );
    assert_eq!((c.d, c.a), regs);
    assert_eq!(c.sr, 0x271F);
    // レジスタを読む向きは 0 が書かれる（TC = 4 バイト、CRP = 8 バイト）
    assert_eq!(&m.ram[0x2000..0x2008], &[0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(&m.ram[0x2008..0x2010], &[0xEE; 8]);
    assert_eq!(&m.ram[0x2010..0x2018], &[0; 8]);
    assert_eq!(&m.ram[0x2018..0x2020], &[0xEE; 8]);
}

#[test]
fn mmu_register_read_sizes() {
    // PMOVE MMUSR,(A0) は 2 バイト、PMOVE TT0,(A0) は 4 バイト
    for (ext, n) in [(0x6200u16, 2usize), (0x0A00, 4), (0x0E00, 4), (0x4200, 4), (0x4A00, 8), (0x4E00, 8)] {
        let (mut c, mut m) = boot(&[0xF010, ext]);
        c.a[0] = 0x2000;
        for i in 0..12 {
            m.ram[0x2000 + i] = 0xEE;
        }
        c.step(&mut m, 0);
        assert_eq!(c.pc, 0x1004, "{:04X}", ext);
        assert!(m.ram[0x2000..0x2000 + n].iter().all(|b| *b == 0), "{:04X}", ext);
        assert!(m.ram[0x2000 + n..0x200C].iter().all(|b| *b == 0xEE), "{:04X}", ext);
    }
}

#[test]
fn mmu_instructions_are_privileged() {
    let (mut c, mut m) = boot(&[0xF010, 0x4200]);
    user_mode(&mut c, 0x7000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(8));
    assert_eq!(m.r32(c.a[7] + 2), 0x1000);
    assert_eq!(m.r16(c.a[7] + 6), 0x0020);
}

#[test]
fn cpid_0_other_types_are_f_line() {
    // cpID 0 の cpScc / cpBcc / cpSAVE / cpRESTORE の位置は、68030 では F ライン例外
    for op in [0xF040u16, 0xF080, 0xF0C0, 0xF100, 0xF140, 0xF180, 0xF1C0] {
        let (mut c, mut m) = boot(&[op, 0]);
        m.cop.present = true;
        expect_exception(&mut c, &mut m, 11, 0x002C, 0x1000, 8);
        assert!(m.cop.log.is_empty());
    }
}

#[test]
fn irq_ack_default_and_cop_defaults() {
    // Bus の既定実装: コプロセッサなし
    struct Bare(Vec<u8>);
    impl Bus for Bare {
        fn read8(&mut self, a: u32) -> Result<u8, m68k::BusError> {
            Ok(self.0[a as usize])
        }
        fn read16(&mut self, a: u32) -> Result<u16, m68k::BusError> {
            Ok(((self.0[a as usize] as u16) << 8) | self.0[a as usize + 1] as u16)
        }
        fn write8(&mut self, a: u32, v: u8) -> Result<(), m68k::BusError> {
            self.0[a as usize] = v;
            Ok(())
        }
        fn write16(&mut self, a: u32, v: u16) -> Result<(), m68k::BusError> {
            self.0[a as usize] = (v >> 8) as u8;
            self.0[a as usize + 1] = v as u8;
            Ok(())
        }
        fn irq_ack(&mut self, _l: u8) -> IrqAck {
            IrqAck::Auto
        }
        fn reset_out(&mut self) {}
    }
    let mut b = Bare(vec![0; 0x10000]);
    assert!(!b.cop_present(1));
    assert_eq!(b.cop_read(1, 0, 2), 0);
    b.cop_write(1, 0x0A, 2, 0);
    // SSP=$8000、PC=$1000、F ライン（ベクタ 11）→ $3000
    b.0[2] = 0x80;
    b.0[6] = 0x10;
    b.0[0x2E] = 0x30;
    // FMOVE.L D0,FP0
    b.0[0x1000] = 0xF2;
    b.0[0x1002] = 0x40;
    let mut c = Cpu::with_type(CpuType::M68EC030);
    c.reset(&mut b);
    c.step(&mut b, 0);
    assert_eq!(c.pc, 0x3000);
    assert_eq!(c.a[7], 0x8000 - 8);
}
