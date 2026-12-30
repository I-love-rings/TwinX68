//! MC68030（MMU つき）のテスト: アドレス変換、変換表の探索、フォルトのフレーム、MMU 命令。
//!
//! 期待値は MC68030 User's Manual の定義から手で求めたもの。
//! 変換表はページ 4KB、TIA = TIB = 10 ビットの 2 段（TC = $80C0AA00）を基本にしている。

mod common;
use common::*;
use m68k::{Cpu, CpuType};

/// 1 段目の表（1024 個）と 2 段目の表（1024 個）。
const TA: u32 = 0x10000;
const TB: u32 = 0x11000;
/// PMOVE の読み込み元に使う場所。
const CRP_AT: u32 = 0x2000;
const TC_AT: u32 = 0x2010;
const TC_VAL: u32 = 0x80C0_AA00;

const B: u16 = 0x8000;
const L: u16 = 0x4000;
const W: u16 = 0x0800;
const I: u16 = 0x0400;
const M: u16 = 0x0200;
const T: u16 = 0x0040;

/// CRP と TC を読み込んで MMU を有効にする命令列（4 命令、$1000〜$100F）。
const ENABLE: [u16; 8] = [
    0x41F8, 0x2000, // LEA $2000,A0
    0xF010, 0x4C00, // PMOVE (A0),CRP
    0x41F8, 0x2010, // LEA $2010,A0
    0xF010, 0x4000, // PMOVE (A0),TC
];

/// ショート形式の 2 段の表で、論理 0〜$1FFFF をそのまま物理へ対応させる。
fn setup() -> (Cpu, Mem) {
    let mut m = Mem::new();
    m.w32(TA, TB | 2);
    for i in 0..32 {
        m.w32(TB + i * 4, (i << 12) | 1);
    }
    m.w32(CRP_AT, 0x8000_0002);
    m.w32(CRP_AT + 4, TA);
    m.w32(TC_AT, TC_VAL);
    // バスエラーのハンドラは RTE だけ
    m.code(VEC(2), &[0x4E73]);
    let mut c = Cpu::with_type(CpuType::M68030);
    c.reset(&mut m);
    (c, m)
}

/// MMU を有効にしてから、$1010 に置いた命令列を実行できる状態にする。
fn enable(c: &mut Cpu, m: &mut Mem, code: &[u16]) {
    m.code(0x1000, &ENABLE);
    m.code(0x1010, code);
    run(c, m, 4);
    assert_eq!(c.pc, 0x1010);
    assert_eq!(c.mmu_regs().0, TC_VAL);
}

fn run(c: &mut Cpu, m: &mut Mem, n: usize) {
    for _ in 0..n {
        c.step(m, 0);
    }
}

/// バスエラーのフレーム（形式 $B）の中身: (積んだ PC, SSW, フォルトアドレス, ステージ B のアドレス)。
fn berr_frame(c: &Cpu, m: &Mem) -> (u32, u16, u32, u32) {
    let sp = c.a[7];
    assert_eq!(c.pc, VEC(2), "バスエラーになっていない");
    assert_eq!(m.r16(sp + 6), 0xB008);
    (m.r32(sp + 2), m.r16(sp + 0x0A), m.r32(sp + 0x10), m.r32(sp + 0x24))
}

// ----------------------------------------------------------------------
// レジスタ
// ----------------------------------------------------------------------

#[test]
fn pmove_registers_round_trip() {
    let (mut c, mut m) = setup();
    m.w32(0x2020, 0x1234_8777); // TT0（E は立てない値にする）
    m.w32(0x2024, 0xFFFF_FFFF); // TT1 … 実装されているビットだけ残る
    m.w32(0x2028, 0x7FFF_0003); // SRP
    m.w32(0x202C, 0x0001_234F);
    m.w16(0x2030, 0xFFFF); // MMUSR
    m.w32(TC_AT, 0x7FC0_AA00); // E=0 の TC。予約ビットは落ちる
    m.code(
        0x1000,
        &[
            0x41F8, 0x2000, // LEA $2000,A0
            0xF028, 0x0800, 0x0020, // PMOVE (32,A0),TT0
            0xF028, 0x0C00, 0x0024, // PMOVE (36,A0),TT1
            0xF028, 0x4800, 0x0028, // PMOVE (40,A0),SRP
            0xF028, 0x6000, 0x0030, // PMOVE (48,A0),MMUSR
            0xF028, 0x4000, 0x0010, // PMOVE (16,A0),TC
            0xF010, 0x4C00, // PMOVE (A0),CRP
            0x41F8, 0x3000, // LEA $3000,A0
            0xF010, 0x0A00, // PMOVE TT0,(A0)
            0xF028, 0x0E00, 0x0004, // PMOVE TT1,(4,A0)
            0xF028, 0x4A00, 0x0008, // PMOVE SRP,(8,A0)
            0xF028, 0x4E00, 0x0010, // PMOVE CRP,(16,A0)
            0xF028, 0x4200, 0x0018, // PMOVE TC,(24,A0)
            0xF028, 0x6200, 0x001C, // PMOVE MMUSR,(28,A0)
        ],
    );
    run(&mut c, &mut m, 14);
    assert_eq!(c.pc, 0x1000 + 2 * 38);
    assert_eq!(m.r32(0x3000), 0x1234_8777 & 0xFFFF_8777);
    assert_eq!(m.r32(0x3004), 0xFFFF_8777);
    assert_eq!(m.r32(0x3008), 0x7FFF_0003);
    assert_eq!(m.r32(0x300C), 0x0001_2340);
    assert_eq!(m.r32(0x3010), 0x8000_0002);
    assert_eq!(m.r32(0x3014), TA);
    assert_eq!(m.r32(0x3018), 0x03C0_AA00);
    assert_eq!(m.r16(0x301C), 0xEE47);
    // TT1 は E が立っているので、すべて素通し。動作は変わらない
    assert_eq!(c.a[0], 0x3000);
}

/// ページディスクリプタのアドレスのうち、ページの大きさより下のビット（4KB なら 8〜11）は
/// 使われない。NetBSD はここに固定ページの印（$100）を置く。最初のアクセス（表を引く）でも
/// 2 回目（ATC に当たる）でも、同じ物理番地になること。
#[test]
fn unused_page_address_bits_are_ignored() {
    let (mut c, mut m) = setup();
    // 論理 $5000 → 物理 $9000。未使用の $F00 を全部立てておく
    m.w32(TB + 5 * 4, 0x9F01);
    m.w32(0x9FE0, 0x1122_3344);
    enable(
        &mut c,
        &mut m,
        &[
            0x2038, 0x5FE0, // MOVE.L $5FE0,D0   （表を引く）
            0x2238, 0x5FE0, // MOVE.L $5FE0,D1   （ATC）
            0x21FC, 0xA5A5, 0x5A5A, 0x5FE4, // MOVE.L #$A5A55A5A,$5FE4  （書き込みで引き直す）
            0x2438, 0x5FE4, // MOVE.L $5FE4,D2
        ],
    );
    run(&mut c, &mut m, 4);
    assert_eq!(c.d[0], 0x1122_3344);
    assert_eq!(c.d[1], 0x1122_3344);
    assert_eq!(m.r32(0x9FE4), 0xA5A5_5A5A);
    assert_eq!(c.d[2], 0xA5A5_5A5A);
    // U と M が立ち、未使用ビットはそのまま残る
    assert_eq!(m.r32(TB + 5 * 4), 0x9F19);
}

#[test]
fn mmu_instructions_are_privileged() {
    let (mut c, mut m) = setup();
    m.code(0x1000, &[0xF010, 0x4200]); // PMOVE TC,(A0)
    user_mode(&mut c, 0x6000);
    c.step(&mut m, 0);
    assert_eq!(c.pc, VEC(8));
}

#[test]
fn reset_disables_translation() {
    let (mut c, mut m) = setup();
    enable(&mut c, &mut m, &[]);
    c.reset(&mut m);
    assert_eq!(c.mmu_regs().0, TC_VAL & 0x7FFF_FFFF);
    assert_eq!(c.pc, 0x1000);
}

#[test]
fn bad_configuration_raises_vector_56() {
    // PS + TIA + TIB = 31 にしかならない TC
    let (mut c, mut m) = setup();
    m.w32(TC_AT, 0x80C0_A900);
    m.code(0x1000, &ENABLE);
    run(&mut c, &mut m, 4);
    assert_eq!(c.pc, VEC(56));
    let sp = c.a[7];
    assert_eq!(m.r16(sp + 6), 0x2000 | 56 * 4);
    // 積む PC は次の命令、命令アドレスは PMOVE 自身
    assert_eq!(m.r32(sp + 2), 0x1010);
    assert_eq!(m.r32(sp + 8), 0x100C);
    // E は落ちる
    assert_eq!(c.mmu_regs().0, 0x00C0_A900);

    // ページが 256 バイトより小さい
    let (mut c, mut m) = setup();
    m.w32(TC_AT, 0x8070_CD00);
    m.code(0x1000, &ENABLE);
    run(&mut c, &mut m, 4);
    assert_eq!(c.pc, VEC(56));

    // DT = 0 のルートポインタ
    let (mut c, mut m) = setup();
    m.w32(CRP_AT, 0x8000_0000);
    m.code(0x1000, &ENABLE);
    run(&mut c, &mut m, 2);
    assert_eq!(c.pc, VEC(56));
    assert_eq!(c.mmu_regs().4, [0x8000_0000, TA]);
}

// ----------------------------------------------------------------------
// 変換
// ----------------------------------------------------------------------

#[test]
fn translates_and_sets_used_and_modified() {
    let (mut c, mut m) = setup();
    // 論理 $9000 を物理 $A000 へ
    m.w32(TB + 9 * 4, 0xA000 | 1);
    m.w16(0xA002, 0x5678);
    enable(
        &mut c,
        &mut m,
        &[
            0x33FC, 0x1234, 0x0000, 0x9000, // MOVE.W #$1234,$9000
            0x3039, 0x0000, 0x9000, // MOVE.W $9000,D0
            0x3239, 0x0000, 0x9002, // MOVE.W $9002,D1
            0x3439, 0x0000, 0x5000, // MOVE.W $5000,D2
        ],
    );
    run(&mut c, &mut m, 4);
    assert_eq!(c.pc, 0x102A);
    assert_eq!(m.r16(0xA000), 0x1234);
    assert_eq!(m.r16(0x9000), 0);
    assert_eq!(c.d[0] & 0xFFFF, 0x1234);
    assert_eq!(c.d[1] & 0xFFFF, 0x5678);
    // 表のディスクリプタは U、書いたページは U と M、読んだだけのページは U だけ
    assert_eq!(m.r32(TA), TB | 2 | 8);
    assert_eq!(m.r32(TB + 9 * 4), 0xA000 | 1 | 8 | 0x10);
    assert_eq!(m.r32(TB + 5 * 4), 0x5000 | 1 | 8);
    assert_eq!(m.r32(TB + 4), 0x1000 | 1 | 8);
    // 使っていないページは手つかず
    assert_eq!(m.r32(TB + 6 * 4), 0x6000 | 1);
}

#[test]
fn read_then_write_sets_modified_later() {
    let (mut c, mut m) = setup();
    enable(
        &mut c,
        &mut m,
        &[
            0x3039, 0x0000, 0x9000, // MOVE.W $9000,D0
            0x33C0, 0x0000, 0x9000, // MOVE.W D0,$9000
        ],
    );
    c.step(&mut m, 0);
    assert_eq!(m.r32(TB + 9 * 4), 0x9000 | 1 | 8);
    c.step(&mut m, 0);
    assert_eq!(m.r32(TB + 9 * 4), 0x9000 | 1 | 8 | 0x10);
}

#[test]
fn invalid_page_faults_and_restarts_after_rte() {
    let (mut c, mut m) = setup();
    m.w32(TB + 11 * 4, 0);
    m.w16(0xB000, 0x4321);
    enable(&mut c, &mut m, &[0x3039, 0x0000, 0xB000]); // MOVE.W $B000,D0
    let sp0 = c.a[7];
    c.step(&mut m, 0);
    let (pc, ssw, addr, _) = berr_frame(&c, &m);
    assert_eq!(pc, 0x1010);
    // DF、読み出し、ワード、スーパバイザデータ
    assert_eq!(ssw, 0x0100 | 0x0040 | 0x0020 | 5);
    assert_eq!(addr, 0xB000);
    assert_eq!(c.a[7], sp0 - 92);
    // OS がページを用意して RTE すると、命令をやり直して読める
    m.w32(TB + 11 * 4, 0xB000 | 1);
    run(&mut c, &mut m, 2);
    assert_eq!(c.pc, 0x1016);
    assert_eq!(c.a[7], sp0);
    assert_eq!(c.d[0] & 0xFFFF, 0x4321);
}

#[test]
fn write_protect_faults_only_on_write() {
    let (mut c, mut m) = setup();
    m.w32(TB + 9 * 4, 0x9000 | 4 | 1);
    m.w16(0x9000, 0x1111);
    enable(
        &mut c,
        &mut m,
        &[
            0x3039, 0x0000, 0x9000, // MOVE.W $9000,D0
            0x13FC, 0x0055, 0x0000, 0x9001, // MOVE.B #$55,$9001
        ],
    );
    c.step(&mut m, 0);
    assert_eq!(c.d[0] & 0xFFFF, 0x1111);
    c.step(&mut m, 0);
    let (pc, ssw, addr, _) = berr_frame(&c, &m);
    assert_eq!(pc, 0x1016);
    // DF、書き込み、バイト、スーパバイザデータ
    assert_eq!(ssw, 0x0100 | 0x0010 | 5);
    assert_eq!(addr, 0x9001);
    assert_eq!(m.r16(0x9000), 0x1111);
    // M は立たない
    assert_eq!(m.r32(TB + 9 * 4) & 0x10, 0);
}

#[test]
fn long_word_across_pages_reports_the_missing_page() {
    let (mut c, mut m) = setup();
    m.w32(TB + 10 * 4, 0);
    enable(&mut c, &mut m, &[0x23FC, 0x1122, 0x3344, 0x0000, 0x9FFE]); // MOVE.L #$11223344,$9FFE
    c.step(&mut m, 0);
    let (pc, ssw, addr, _) = berr_frame(&c, &m);
    assert_eq!(pc, 0x1010);
    assert_eq!(addr, 0xA000);
    assert_eq!(ssw, 0x0100 | 0x0020 | 5);
    m.w32(TB + 10 * 4, 0xA000 | 1);
    run(&mut c, &mut m, 2);
    assert_eq!(c.pc, 0x101A);
    assert_eq!(m.r32(0x9FFE), 0x1122_3344);
}

#[test]
fn instruction_fault_reports_stage_b_address() {
    // 飛び先のページが無い
    let (mut c, mut m) = setup();
    m.w32(TB + 12 * 4, 0);
    m.code(0xC000, &[0x7005]); // MOVEQ #5,D0
    enable(&mut c, &mut m, &[0x4EF9, 0x0000, 0xC000]); // JMP $C000
    run(&mut c, &mut m, 2);
    let (pc, ssw, _, stage_b) = berr_frame(&c, &m);
    assert_eq!(pc, 0xC000);
    // FB と RB、スーパバイザプログラム
    assert_eq!(ssw, 0x5000 | 6);
    assert_eq!(stage_b, 0xC000);
    m.w32(TB + 12 * 4, 0xC000 | 1);
    run(&mut c, &mut m, 2);
    assert_eq!(c.d[0], 5);

    // 命令がページをまたいでいて、後ろのページが無い
    let (mut c, mut m) = setup();
    m.w32(TB + 9 * 4, 0);
    m.code(0x8FFE, &[0x303C, 0x0BAD]); // MOVE.W #$0BAD,D0
    enable(&mut c, &mut m, &[0x4EF9, 0x0000, 0x8FFE]);
    run(&mut c, &mut m, 2);
    let (pc, ssw, _, stage_b) = berr_frame(&c, &m);
    assert_eq!(pc, 0x8FFE);
    assert_eq!(ssw, 0x5000 | 6);
    assert_eq!(stage_b, 0x9000);
    m.w32(TB + 9 * 4, 0x9000 | 1);
    run(&mut c, &mut m, 2);
    assert_eq!(c.d[0] & 0xFFFF, 0x0BAD);
}

#[test]
fn early_termination_maps_a_contiguous_block() {
    let (mut c, mut m) = setup();
    // 1 段目の 1 番（論理 $00400000〜）がページディスクリプタ。物理 $4000 から続く領域になる
    m.w32(TA + 4, 0x4000 | 1);
    m.w16(0x7000, 0xCAFE);
    enable(&mut c, &mut m, &[0x3039, 0x0040, 0x3000]); // MOVE.W $00403000,D0
    c.step(&mut m, 0);
    assert_eq!(c.pc, 0x1016);
    assert_eq!(c.d[0] & 0xFFFF, 0xCAFE);
    assert_eq!(m.r32(TA + 4), 0x4000 | 1 | 8);
}

#[test]
fn indirect_descriptor() {
    let (mut c, mut m) = setup();
    // 2 段目の 10 番は、$12000 にあるページディスクリプタを指す
    m.w32(TB + 10 * 4, 0x12000 | 2);
    m.w32(0x12000, 0x3000 | 1);
    m.w16(0x3004, 0xBEEF);
    enable(
        &mut c,
        &mut m,
        &[
            0x3039, 0x0000, 0xA004, // MOVE.W $A004,D0
            0x41F9, 0x0000, 0xA004, // LEA $A004,A0
            0xF010, 0x9F35, // PTESTR #5,(A0),#7,A1
        ],
    );
    run(&mut c, &mut m, 3);
    assert_eq!(c.d[0] & 0xFFFF, 0xBEEF);
    // U が付くのは指された先のページディスクリプタ
    assert_eq!(m.r32(0x12000), 0x3000 | 1 | 8);
    assert_eq!(m.r32(TB + 10 * 4), 0x12000 | 2);
    assert_eq!(c.mmu_regs().5, 3);
    assert_eq!(c.a[1], 0x12000);

    // 指された先がまた表を指していたら無効
    let (mut c, mut m) = setup();
    m.w32(TB + 10 * 4, 0x12000 | 2);
    m.w32(0x12000, 0x12100 | 2);
    enable(&mut c, &mut m, &[0x3039, 0x0000, 0xA004]);
    c.step(&mut m, 0);
    assert_eq!(berr_frame(&c, &m).2, 0xA004);
}

/// ロング形式の表: 1 段目（8 バイト × 1024）を $10000 に、2 段目（ショート形式）を $12000 に置く。
fn setup_long() -> (Cpu, Mem) {
    let (c, mut m) = setup();
    for a in (TA..TA + 0x2000).step_by(4) {
        m.w32(a, 0);
    }
    const TB2: u32 = 0x12000;
    // 0 番: 上限 15 のリミット付きで 2 段目へ
    m.w32(TA, 0x000F_FC02);
    m.w32(TA + 4, TB2);
    for i in 0..32 {
        m.w32(TB2 + i * 4, (i << 12) | 1);
    }
    // 1 番（論理 $00400000〜）: スーパバイザ専用の早期終了。物理 0 から
    m.w32(TA + 8, 0x7FFF_FD01);
    m.w32(TA + 12, 0);
    // 2 番（論理 $00800000〜）: 上限 3 の早期終了。物理 0 から
    m.w32(TA + 16, 0x0003_FC01);
    m.w32(TA + 20, 0);
    // 3 番（論理 $00C00000〜）: 下限 2 で 2 段目へ
    m.w32(TA + 24, 0x8002_FC02);
    m.w32(TA + 28, TB2);
    m.w32(CRP_AT, 0x8000_0003);
    (c, m)
}

#[test]
fn long_format_supervisor_only() {
    let (mut c, mut m) = setup_long();
    m.w16(0x3000, 0x7777);
    enable(
        &mut c,
        &mut m,
        &[
            0x3039, 0x0040, 0x3000, // MOVE.W $00403000,D0
            0x46FC, 0x0000, // MOVE #0,SR
            0x3239, 0x0040, 0x3000, // MOVE.W $00403000,D1
        ],
    );
    c.usp = 0x6000;
    run(&mut c, &mut m, 3);
    assert_eq!(c.d[0] & 0xFFFF, 0x7777);
    let (pc, ssw, addr, _) = berr_frame(&c, &m);
    assert_eq!(pc, 0x101A);
    // ユーザデータ
    assert_eq!(ssw, 0x0100 | 0x0040 | 0x0020 | 1);
    assert_eq!(addr, 0x0040_3000);
    // フレームの SR はユーザモード
    assert_eq!(m.r16(c.a[7]) & 0x2000, 0);
}

#[test]
fn long_format_limits() {
    let (mut c, mut m) = setup_long();
    m.w16(0x3000, 0x7777);
    m.w16(0x2FFE, 0x2222);
    enable(
        &mut c,
        &mut m,
        &[
            0x3039, 0x0000, 0xF000, // MOVE.W $F000,D0 … 15 番は上限の内側
            0x3239, 0x0080, 0x3000, // MOVE.W $00803000,D1 … 早期終了、3 番は上限の内側
            0x3439, 0x00C0, 0x2FFE, // MOVE.W $00C02FFE,D2 … 下限 2 ちょうど
            0x41F9, 0x0001, 0x0000, // LEA $10000,A0
            0xF010, 0x9E15, // PTESTR #5,(A0),#7 … 16 番は上限の外
            0x4A79, 0x0080, 0x4000, // TST.W $00804000 … 早期終了の上限の外
        ],
    );
    run(&mut c, &mut m, 5);
    assert_eq!(c.pc, 0x102C);
    assert_eq!(c.d[1] & 0xFFFF, 0x7777);
    assert_eq!(c.d[2] & 0xFFFF, 0x2222);
    assert_eq!(c.mmu_regs().5, L | I | 1);
    c.step(&mut m, 0);
    assert_eq!(berr_frame(&c, &m).2, 0x0080_4000);

    // 下限の外
    let (mut c, mut m) = setup_long();
    enable(&mut c, &mut m, &[0x4A79, 0x00C0, 0x1000]); // TST.W $00C01000
    c.step(&mut m, 0);
    assert_eq!(berr_frame(&c, &m).2, 0x00C0_1000);
}

#[test]
fn function_code_lookup_and_moves() {
    let (mut c, mut m) = setup();
    // ルート → 機能コードの表（8 個）→ 1 段目
    const TF: u32 = 0x12000;
    m.w32(TF + 5 * 4, TA | 2);
    m.w32(TF + 6 * 4, TA | 2);
    m.w32(CRP_AT + 4, TF);
    m.w32(TC_AT, TC_VAL | 0x0100_0000);
    m.code(0x1000, &ENABLE);
    m.code(
        0x1010,
        &[
            0x7005, // MOVEQ #5,D0
            0x4E7B, 0x0001, // MOVEC D0,DFC
            0x41F9, 0x0000, 0x9000, // LEA $9000,A0
            0x0E50, 0x0800, // MOVES.W D0,(A0)
            0x7001, // MOVEQ #1,D0
            0x4E7B, 0x0000, // MOVEC D0,SFC
            0x0E50, 0x1000, // MOVES.W (A0),D1
        ],
    );
    run(&mut c, &mut m, 8);
    assert_eq!(c.pc, 0x1020);
    assert_eq!(m.r16(0x9000), 5);
    // 読んだディスクリプタは 3 つ（機能コードの表、1 段目、2 段目）
    run(&mut c, &mut m, 3);
    let (pc, ssw, addr, _) = berr_frame(&c, &m);
    assert_eq!(pc, 0x1026);
    // SFC = 1（ユーザデータ）の表は無効
    assert_eq!(ssw, 0x0100 | 0x0040 | 0x0020 | 1);
    assert_eq!(addr, 0x9000);
}

#[test]
fn supervisor_root_pointer() {
    let (mut c, mut m) = setup();
    // SRE を立てる。スーパバイザは SRP（恒等変換）、ユーザは CRP（$9000 → $A000）
    const UA: u32 = 0x12000;
    const UB: u32 = 0x13000;
    m.w32(UA, UB | 2);
    for i in 0..32 {
        m.w32(UB + i * 4, (i << 12) | 1);
    }
    m.w32(UB + 9 * 4, 0xA000 | 1);
    m.w32(0x2020, 0x8000_0002);
    m.w32(0x2024, TA);
    m.w32(CRP_AT + 4, UA);
    m.w32(TC_AT, TC_VAL | 0x0200_0000);
    m.w16(0x9000, 0x1111);
    m.w16(0xA000, 0x2222);
    m.code(
        0x1000,
        &[
            0x41F8, 0x2000, // LEA $2000,A0
            0xF010, 0x4C00, // PMOVE (A0),CRP
            0xF028, 0x4800, 0x0020, // PMOVE (32,A0),SRP
            0xF028, 0x4000, 0x0010, // PMOVE (16,A0),TC
            0x3039, 0x0000, 0x9000, // MOVE.W $9000,D0
            0x46FC, 0x0000, // MOVE #0,SR
            0x3239, 0x0000, 0x9000, // MOVE.W $9000,D1
        ],
    );
    c.usp = 0x6000;
    run(&mut c, &mut m, 7);
    assert_eq!(c.d[0] & 0xFFFF, 0x1111);
    assert_eq!(c.d[1] & 0xFFFF, 0x2222);
}

#[test]
fn transparent_translation() {
    let (mut c, mut m) = setup();
    // 表はすべて無効。TT0 でスーパバイザ（機能コード 4〜7）の $00xxxxxx を素通しにする
    m.w32(TA, 0);
    m.w32(0x2020, 0x0000_8143);
    m.w16(0x9000, 0x3333);
    m.code(
        0x1000,
        &[
            0x41F8, 0x2000, // LEA $2000,A0
            0xF010, 0x4C00, // PMOVE (A0),CRP
            0xF028, 0x0800, 0x0020, // PMOVE (32,A0),TT0
            0xF028, 0x4000, 0x0010, // PMOVE (16,A0),TC
            0x3039, 0x0000, 0x9000, // MOVE.W $9000,D0
            0x41F9, 0x0000, 0x9000, // LEA $9000,A0
            0xF010, 0x8215, // PTESTR #5,(A0),#0
            0x46FC, 0x0000, // MOVE #0,SR
        ],
    );
    c.usp = 0x6000;
    run(&mut c, &mut m, 7);
    assert_eq!(c.d[0] & 0xFFFF, 0x3333);
    assert_eq!(c.mmu_regs().5, T);
    // ユーザモードになると、次の命令のフェッチで変換表を引いてフォルトになる
    run(&mut c, &mut m, 2);
    let (_, ssw, _, stage_b) = berr_frame(&c, &m);
    assert_eq!(ssw, 0x5000 | 2);
    assert_eq!(stage_b, 0x1028);

    // 読み出しだけを素通しにする TT（RWM = 0、R/W = 1）。書き込みは変換表へ
    let (mut c, mut m) = setup();
    m.w32(TB + 9 * 4, 0xA000 | 1);
    m.w32(0x2020, 0x0000_8243);
    m.w16(0x9000, 0x4444);
    m.code(
        0x1000,
        &[
            0x41F8, 0x2000, // LEA $2000,A0
            0xF010, 0x4C00, // PMOVE (A0),CRP
            0xF028, 0x0800, 0x0020, // PMOVE (32,A0),TT0
            0xF028, 0x4000, 0x0010, // PMOVE (16,A0),TC
            0x3039, 0x0000, 0x9000, // MOVE.W $9000,D0
            0x33FC, 0x5555, 0x0000, 0x9000, // MOVE.W #$5555,$9000
        ],
    );
    run(&mut c, &mut m, 6);
    assert_eq!(c.d[0] & 0xFFFF, 0x4444);
    assert_eq!(m.r16(0xA000), 0x5555);
    assert_eq!(m.r16(0x9000), 0x4444);
}

// ----------------------------------------------------------------------
// PTEST / PFLUSH / PLOAD
// ----------------------------------------------------------------------

#[test]
fn ptest_reports_status_and_descriptor_address() {
    let (mut c, mut m) = setup();
    m.w32(TB + 10 * 4, 0);
    m.w32(TB + 11 * 4, 0xB000 | 4 | 1);
    enable(
        &mut c,
        &mut m,
        &[
            0x41F9, 0x0000, 0x9000, // LEA $9000,A0
            0xF010, 0x9F35, // PTESTR #5,(A0),#7,A1
            0xF028, 0x9F55, 0x1000, // PTESTR #5,($1000,A0),#7,A2 … 無効
            0xF028, 0x9F75, 0x2000, // PTESTR #5,($2000,A0),#7,A3 … 書き込み禁止
            0xF010, 0x8615, // PTESTR #5,(A0),#1 … 1 段目まで
            0xF010, 0x8215, // PTESTR #5,(A0),#0 … ATC に無い
        ],
    );
    run(&mut c, &mut m, 2);
    assert_eq!(c.mmu_regs().5, 2);
    assert_eq!(c.a[1], TB + 9 * 4);
    // PTEST は U を立てない
    assert_eq!(m.r32(TB + 9 * 4), 0x9000 | 1);
    c.step(&mut m, 0);
    assert_eq!(c.mmu_regs().5, I | 2);
    assert_eq!(c.a[2], TB + 10 * 4);
    c.step(&mut m, 0);
    assert_eq!(c.mmu_regs().5, W | 2);
    assert_eq!(c.a[3], TB + 11 * 4);
    c.step(&mut m, 0);
    assert_eq!(c.mmu_regs().5, 1);
    c.step(&mut m, 0);
    assert_eq!(c.mmu_regs().5, I);
    assert_eq!(c.pc, 0x102E);
}

#[test]
fn ptest_level_0_sees_the_atc_and_bus_errors_in_tables() {
    let (mut c, mut m) = setup();
    // 1 段目の 2 番は、メモリの無い番地の表を指す
    m.w32(TA + 8, 0x0080_0000 | 2);
    enable(
        &mut c,
        &mut m,
        &[
            0x33FC, 0x0001, 0x0000, 0x9000, // MOVE.W #1,$9000
            0x41F9, 0x0000, 0x9000, // LEA $9000,A0
            0xF010, 0x8215, // PTESTR #5,(A0),#0
            0x41F9, 0x0080, 0x0000, // LEA $00800000,A0
            0xF010, 0x9E15, // PTESTR #5,(A0),#7
        ],
    );
    run(&mut c, &mut m, 3);
    assert_eq!(c.mmu_regs().5, M);
    run(&mut c, &mut m, 2);
    assert_eq!(c.mmu_regs().5, B | I | 1);
}

#[test]
fn atc_keeps_a_mapping_until_flushed() {
    for (flush, expect_new) in [
        (&[0x4E71u16, 0x4E71][..], false), // NOP NOP
        (&[0xF000, 0x2400], true),         // PFLUSHA
        (&[0xF000, 0x30F5], true),         // PFLUSH #5,#7
        (&[0xF000, 0x30F1], false),        // PFLUSH #1,#7 … 機能コードが違う
        (&[0xF000, 0x3095], true),         // PFLUSH #5,#4 … スーパバイザ全部
        (&[0xF010, 0x38F5], true),         // PFLUSH #5,#7,(A0)
        (&[0xF011, 0x38F5], false),        // PFLUSH #5,#7,(A1) … 別のページ
        (&[0xF011, 0x2215], false),        // PLOADR #5,(A1)
        (&[0xF010, 0x2215], true),         // PLOADR #5,(A0) … 表を引き直して入れ替える
    ] {
        let (mut c, mut m) = setup();
        m.w16(0x9000, 0x1111);
        m.w16(0xA000, 0x2222);
        let mut code = vec![
            0x41F9, 0x0000, 0x9000, // LEA $9000,A0
            0x43F9, 0x0000, 0x5000, // LEA $5000,A1
            0x3010, // MOVE.W (A0),D0
        ];
        code.extend_from_slice(flush);
        code.push(0x3210); // MOVE.W (A0),D1
        enable(&mut c, &mut m, &code);
        run(&mut c, &mut m, 3);
        assert_eq!(c.d[0] & 0xFFFF, 0x1111);
        // OS が表を書き換える
        m.w32(TB + 9 * 4, 0xA000 | 1);
        run(&mut c, &mut m, if flush[0] == 0x4E71 { 3 } else { 2 });
        let want = if expect_new { 0x2222 } else { 0x1111 };
        assert_eq!(c.d[1] & 0xFFFF, want, "{:04X} {:04X}", flush[0], flush[1]);
    }
}

#[test]
fn pmove_flushes_unless_fd() {
    for (ext, expect_new) in [(0x4C00u16, true), (0x4D00, false)] {
        let (mut c, mut m) = setup();
        m.w16(0x9000, 0x1111);
        m.w16(0xA000, 0x2222);
        enable(
            &mut c,
            &mut m,
            &[
                0x3039, 0x0000, 0x9000, // MOVE.W $9000,D0
                0x41F8, 0x2000, // LEA $2000,A0
                0xF010, ext, // PMOVE / PMOVEFD (A0),CRP
                0x3239, 0x0000, 0x9000, // MOVE.W $9000,D1
            ],
        );
        c.step(&mut m, 0);
        m.w32(TB + 9 * 4, 0xA000 | 1);
        run(&mut c, &mut m, 3);
        assert_eq!(c.d[1] & 0xFFFF, if expect_new { 0x2222 } else { 0x1111 });
    }
}

#[test]
fn pload_sets_used_and_modified() {
    let (mut c, mut m) = setup();
    enable(
        &mut c,
        &mut m,
        &[
            0x41F9, 0x0000, 0x9000, // LEA $9000,A0
            0xF010, 0x2215, // PLOADR #5,(A0)
            0xF010, 0x8215, // PTESTR #5,(A0),#0
            0xF010, 0x2015, // PLOADW #5,(A0)
            0xF010, 0x8215, // PTESTR #5,(A0),#0
        ],
    );
    run(&mut c, &mut m, 3);
    assert_eq!(m.r32(TB + 9 * 4), 0x9000 | 1 | 8);
    assert_eq!(c.mmu_regs().5, 0);
    run(&mut c, &mut m, 2);
    assert_eq!(m.r32(TB + 9 * 4), 0x9000 | 1 | 8 | 0x10);
    assert_eq!(c.mmu_regs().5, M);
}

// ----------------------------------------------------------------------
// 68EC030 は変わらない
// ----------------------------------------------------------------------

#[test]
fn ec030_still_ignores_mmu_instructions() {
    let mut m = Mem::new();
    m.w32(CRP_AT, 0x8000_0002);
    m.w32(CRP_AT + 4, TA);
    m.w32(TC_AT, TC_VAL);
    m.w16(0x9000, 0x1111);
    m.code(0x1000, &ENABLE);
    m.code(0x1010, &[0x3039, 0x0000, 0x9000]);
    let mut c = Cpu::with_type(CpuType::M68EC030);
    c.reset(&mut m);
    run(&mut c, &mut m, 5);
    // 変換表は空のままでも、そのまま読める
    assert_eq!(c.d[0] & 0xFFFF, 0x1111);
    assert_eq!(c.mmu_regs().0, 0);
}
