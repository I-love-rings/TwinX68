//! MC68040／MC68060 のテスト: 制御レジスタ、MMU、アクセスエラーのフレーム、増えた命令。
//!
//! 期待値は M68040 User's Manual・M68060 User's Manual の定義から手で求めたもの。
//! 変換表はルート $10000、ポインタ $10200、ページ $10400 で、論理 0〜$1FFFF をそのまま対応させる。

mod common;
use common::*;
use m68k::{Cpu, CpuType};

const ROOT: u32 = 0x10000;
const PTR: u32 = 0x10200;
const PAGE: u32 = 0x10400;

/// URP・SRP・TC を入れて MMU を有効にする命令列（5 命令、$1000〜$1017）。
const ENABLE: [u16; 12] = [
    0x203C, 0x0001, 0x0000, // MOVE.L #$10000,D0
    0x4E7B, 0x0806, // MOVEC D0,URP
    0x4E7B, 0x0807, // MOVEC D0,SRP
    0x203C, 0x0000, 0x8000, // MOVE.L #$8000,D0
    0x4E7B, 0x0003, // MOVEC D0,TC
];

fn setup(t: CpuType) -> (Cpu, Mem) {
    let mut m = Mem::new();
    m.w32(ROOT, PTR | 2);
    m.w32(PTR, PAGE | 2);
    for i in 0..32 {
        m.w32(PAGE + i * 4, (i << 12) | 1);
    }
    // アクセスエラーのハンドラは RTE だけ
    m.code(VEC(2), &[0x4E73]);
    let mut c = Cpu::with_type(t);
    c.reset(&mut m);
    (c, m)
}

fn enable(c: &mut Cpu, m: &mut Mem, code: &[u16]) {
    m.code(0x1000, &ENABLE);
    m.code(0x1018, code);
    run(c, m, 5);
    assert_eq!(c.pc, 0x1018);
    assert_eq!(c.ext040_state().tc, 0x8000);
}

fn run(c: &mut Cpu, m: &mut Mem, n: usize) {
    for _ in 0..n {
        c.step(m, 0);
    }
}

fn pte(m: &Mem, page: u32) -> u32 {
    m.r32(PAGE + page * 4)
}

// ----------------------------------------------------------------------
// 制御レジスタ
// ----------------------------------------------------------------------

#[test]
fn movec_registers_of_68040() {
    let (mut c, mut m) = setup(CpuType::M68040);
    m.code(
        0x1000,
        &[
            0x70FF, // MOVEQ #-1,D0
            0x4E7B, 0x0003, // MOVEC D0,TC … E と P だけ残る。ここでは変換表が無いので、すぐ下で消す
            0x4E7A, 0x1003, // MOVEC TC,D1
            0x7400, // MOVEQ #0,D2
            0x4E7B, 0x2003, // MOVEC D2,TC
            0x4E7B, 0x0006, // MOVEC D0,DTT0
            0x4E7A, 0x3006, // MOVEC DTT0,D3
            0x4E7B, 0x2006, // MOVEC D2,DTT0
            0x4E7B, 0x0806, // MOVEC D0,URP
            0x4E7A, 0x4806, // MOVEC URP,D4
            0x4E7B, 0x0805, // MOVEC D0,MMUSR
            0x4E7A, 0x5805, // MOVEC MMUSR,D5
            0x4E7B, 0x0002, // MOVEC D0,CACR
            0x4E7A, 0x6002, // MOVEC CACR,D6
            0x4E7A, 0x7808, // MOVEC PCR,D7 … 68040 には無い
        ],
    );
    // TC を全部 1 にした瞬間は変換表が無いので、スーパバイザのルートを先に用意しておく
    c.set_ext040_state(m68k::Ext040 { srp: ROOT, urp: ROOT, ..Default::default() });
    run(&mut c, &mut m, 15);
    assert_eq!(c.d[1], 0xC000);
    assert_eq!(c.d[3], 0xFFFF_E364);
    assert_eq!(c.d[4], 0xFFFF_FE00);
    assert_eq!(c.d[5], 0xFFFF_FFFF);
    assert_eq!(c.d[6], 0x8000_8000);
    // 無い制御レジスタは不当命令
    assert_eq!(c.pc, VEC(4));
}

#[test]
fn movec_registers_of_68060() {
    let (mut c, mut m) = setup(CpuType::M68060);
    m.code(
        0x1000,
        &[
            0x4E7A, 0x0808, // MOVEC PCR,D0
            0x72FF, // MOVEQ #-1,D1
            0x4E7B, 0x1008, // MOVEC D1,BUSCR
            0x4E7A, 0x2008, // MOVEC BUSCR,D2
            0x4E7B, 0x1002, // MOVEC D1,CACR
            0x4E7A, 0x3002, // MOVEC CACR,D3
            0x4E7A, 0x4803, // MOVEC MSP,D4 … 68060 には無い
        ],
    );
    run(&mut c, &mut m, 7);
    assert_eq!(c.d[0] >> 16, 0x0430);
    assert_eq!(c.d[2], 0xF000_0000);
    assert_eq!(c.d[3], 0xF880_E000);
    assert_eq!(c.pc, VEC(4));
}

#[test]
fn caar_is_gone() {
    for t in [CpuType::M68040, CpuType::M68060] {
        let (mut c, mut m) = setup(t);
        m.code(0x1000, &[0x4E7A, 0x0802]); // MOVEC CAAR,D0
        run(&mut c, &mut m, 1);
        assert_eq!(c.pc, VEC(4));
    }
}

#[test]
fn pmove_of_68030_is_an_f_line_exception() {
    for t in [CpuType::M68040, CpuType::M68060] {
        let (mut c, mut m) = setup(t);
        m.code(0x1000, &[0xF010, 0x4000]); // PMOVE (A0),TC
        run(&mut c, &mut m, 1);
        assert_eq!(c.pc, VEC(11));
        assert_eq!(m.r32(c.a[7] + 2), 0x1000);
    }
}

#[test]
fn m_bit_of_68060_does_not_switch_stacks() {
    let (mut c, mut m) = setup(CpuType::M68060);
    m.code(0x1000, &[0x46FC, 0x3700]); // MOVE #$3700,SR
    let sp = c.a[7];
    run(&mut c, &mut m, 1);
    assert_eq!(c.sr & 0x3000, 0x3000);
    assert_eq!(c.a[7], sp);
    // 68040 は切り替わる
    let (mut c, mut m) = setup(CpuType::M68040);
    m.code(0x1000, &[0x203C, 0x0000, 0x7000, 0x4E7B, 0x0803, 0x46FC, 0x3700]); // MSP = $7000
    run(&mut c, &mut m, 3);
    assert_eq!(c.a[7], 0x7000);
}

// ----------------------------------------------------------------------
// 変換
// ----------------------------------------------------------------------

#[test]
fn translates_and_sets_used_and_modified() {
    for t in [CpuType::M68040, CpuType::M68060] {
        let (mut c, mut m) = setup(t);
        // 論理 $5000 を物理 $9000 へ
        m.w32(PAGE + 5 * 4, 0x9001);
        m.w16(0x9FE0, 0x1234);
        enable(
            &mut c,
            &mut m,
            &[
                0x3038, 0x5FE0, // MOVE.W $5FE0,D0
                0x31C0, 0x5FE2, // MOVE.W D0,$5FE2
            ],
        );
        run(&mut c, &mut m, 1);
        assert_eq!(c.d[0] & 0xFFFF, 0x1234);
        assert_eq!(pte(&m, 5), 0x9009, "読んだだけなら U だけ");
        run(&mut c, &mut m, 1);
        assert_eq!(m.r16(0x9FE2), 0x1234);
        assert_eq!(pte(&m, 5), 0x9019, "書いたら M も");
        // 表のディスクリプタにも U が立つ
        assert_eq!(m.r32(ROOT), PTR | 0xA);
        assert_eq!(m.r32(PTR), PAGE | 0xA);
    }
}

#[test]
fn invalid_page_frame_of_68040() {
    let (mut c, mut m) = setup(CpuType::M68040);
    m.w32(PAGE + 6 * 4, 0);
    enable(&mut c, &mut m, &[0x2038, 0x6004]); // MOVE.L $6004,D0
    let sp = c.a[7];
    run(&mut c, &mut m, 1);
    assert_eq!(c.pc, VEC(2));
    let f = c.a[7];
    assert_eq!(sp - f, 60);
    assert_eq!(m.r32(f + 2), 0x1018, "積む PC は命令の先頭");
    assert_eq!(m.r16(f + 6), 0x7008);
    // SSW: ATC・読み出し・ロング・スーパバイザのデータ
    assert_eq!(m.r16(f + 0x0C), 0x0400 | 0x0100 | 5);
    assert_eq!(m.r32(f + 0x14), 0x6004);
    // ページを用意して RTE すると、命令をやり直す
    m.w32(PAGE + 6 * 4, 0x6001);
    m.w32(0x6004, 0xCAFE_F00D);
    run(&mut c, &mut m, 2);
    assert_eq!(c.a[7], sp);
    assert_eq!(c.d[0], 0xCAFE_F00D);
}

#[test]
fn invalid_page_frame_of_68060() {
    let (mut c, mut m) = setup(CpuType::M68060);
    m.w32(PAGE + 6 * 4, 0);
    enable(&mut c, &mut m, &[0x31C0, 0x6004]); // MOVE.W D0,$6004
    let sp = c.a[7];
    run(&mut c, &mut m, 1);
    assert_eq!(c.pc, VEC(2));
    let f = c.a[7];
    assert_eq!(sp - f, 16);
    assert_eq!(m.r32(f + 2), 0x1018);
    assert_eq!(m.r16(f + 6), 0x4008);
    assert_eq!(m.r32(f + 8), 0x6004);
    // FSLW: 書き込み・ワード（SIZE＝10）・スーパバイザのデータ・ページフォルト
    assert_eq!(m.r32(f + 12), 0x0080_0000 | (2 << 21) | (5 << 16) | 0x0200);
    m.w32(PAGE + 6 * 4, 0x6001);
    c.d[0] = 0xBEEF;
    run(&mut c, &mut m, 2);
    assert_eq!(c.a[7], sp);
    assert_eq!(m.r16(0x6004), 0xBEEF);
}

#[test]
fn write_protect_and_supervisor_only() {
    let (mut c, mut m) = setup(CpuType::M68060);
    m.w32(PAGE + 6 * 4, 0x6005); // W
    m.w32(PAGE + 7 * 4, 0x7081); // S
    enable(
        &mut c,
        &mut m,
        &[
            0x3038, 0x6000, // MOVE.W $6000,D0 … 読むのはよい
            0x31C0, 0x6000, // MOVE.W D0,$6000 … 書くとフォルト
        ],
    );
    run(&mut c, &mut m, 2);
    assert_eq!(c.pc, VEC(2));
    assert_eq!(m.r32(c.a[7] + 12) & 0xFFFF, 0x0080, "WP");
    assert_eq!(pte(&m, 6) & 0x10, 0, "M は立たない");
    // ユーザーモードからスーパバイザ専用のページ
    let (mut c, mut m) = setup(CpuType::M68060);
    m.w32(PAGE + 7 * 4, 0x7081);
    enable(
        &mut c,
        &mut m,
        &[
            0x46FC, 0x0000, // MOVE #0,SR
            0x3038, 0x7000, // MOVE.W $7000,D0
        ],
    );
    run(&mut c, &mut m, 2);
    assert_eq!(c.pc, VEC(2));
    let fslw = m.r32(c.a[7] + 12);
    assert_eq!(fslw & 0xFFFF, 0x0100, "SP");
    assert_eq!((fslw >> 16) & 7, 1, "ユーザーのデータ");
}

#[test]
fn invalid_table_descriptors() {
    let (mut c, mut m) = setup(CpuType::M68060);
    enable(
        &mut c,
        &mut m,
        &[
            0x2039, 0x0200, 0x0000, // MOVE.L $02000000,D0 … ルートの 1 番は無効
            0x2039, 0x0004, 0x0000, // MOVE.L $00040000,D0 … ポインタの 1 番は無効
        ],
    );
    run(&mut c, &mut m, 1);
    assert_eq!(c.pc, VEC(2));
    assert_eq!(m.r32(c.a[7] + 12) & 0xFFFF, 0x1000, "PTA");
    run(&mut c, &mut m, 1);
    // ハンドラは RTE だけなので、同じ命令をもう一度フォルトさせないように PC を進める
    c.pc = 0x101E;
    run(&mut c, &mut m, 1);
    assert_eq!(c.pc, VEC(2));
    assert_eq!(m.r32(c.a[7] + 12) & 0xFFFF, 0x0800, "PTB");
}

#[test]
fn indirect_descriptor() {
    let (mut c, mut m) = setup(CpuType::M68040);
    // ページ 5 は間接。$10600 にあるディスクリプタが物理 $A000 を指す
    m.w32(PAGE + 5 * 4, 0x10600 | 2);
    m.w32(0x10600, 0xA001);
    m.w16(0xA010, 0x5678);
    enable(&mut c, &mut m, &[0x3038, 0x5010, 0x31C0, 0x5012]);
    run(&mut c, &mut m, 2);
    assert_eq!(c.d[0] & 0xFFFF, 0x5678);
    assert_eq!(m.r16(0xA012), 0x5678);
    assert_eq!(m.r32(0x10600), 0xA019, "U と M は指す先へ");
    assert_eq!(pte(&m, 5), 0x10600 | 2);
}

#[test]
fn page_size_8k() {
    let (mut c, mut m) = setup(CpuType::M68040);
    // 8KB ページでは、ページテーブルは 32 個で、インデックスはアドレスのビット 17〜13
    for i in 0..16 {
        m.w32(PAGE + i * 4, (i << 13) | 1);
    }
    m.w32(PAGE + 3 * 4, 0xC001); // 論理 $6000〜$7FFF を物理 $C000〜 へ
    m.w16(0xDFFE, 0x4321);
    m.code(
        0x1000,
        &[
            0x203C, 0x0001, 0x0000, 0x4E7B, 0x0806, 0x4E7B, 0x0807, // URP・SRP
            0x203C, 0x0000, 0xC000, 0x4E7B, 0x0003, // TC = E + P
            0x3038, 0x7FFE, // MOVE.W $7FFE,D0
        ],
    );
    run(&mut c, &mut m, 6);
    assert_eq!(c.d[0] & 0xFFFF, 0x4321);
}

#[test]
fn transparent_translation() {
    let (mut c, mut m) = setup(CpuType::M68060);
    // ページ 6 は無効。DTT0 で $00xxxxxx をスーパバイザだけ素通しにする
    m.w32(PAGE + 6 * 4, 0);
    m.w16(0x6000, 0x7777);
    enable(
        &mut c,
        &mut m,
        &[
            0x203C, 0x0000, 0xA000, // MOVE.L #$0000A000,D0 … E、S=01（スーパバイザだけ）
            0x4E7B, 0x0006, // MOVEC D0,DTT0
            0x3238, 0x6000, // MOVE.W $6000,D1
            0x203C, 0x0000, 0x8004, // ユーザーだけ（S=00）、書き込み禁止に
            0x4E7B, 0x0006,
            0x46FC, 0x0000, // MOVE #0,SR
            0x31C1, 0x6002, // MOVE.W D1,$6002
        ],
    );
    run(&mut c, &mut m, 3);
    assert_eq!(c.d[1] & 0xFFFF, 0x7777);
    run(&mut c, &mut m, 4);
    assert_eq!(c.pc, VEC(2));
    assert_eq!(m.r32(c.a[7] + 12) & 0xFFFF, 0x0088, "WP と TTR");
    // 命令のフェッチは ITT のほうを見る（DTT では素通しにならない）
    let (mut c, mut m) = setup(CpuType::M68040);
    m.w32(PAGE + 1 * 4, 0); // 命令のあるページを無効に
    m.code(
        0x1000,
        &[
            0x203C, 0x0001, 0x0000, 0x4E7B, 0x0806, 0x4E7B, 0x0807, // URP・SRP
            0x203C, 0x0000, 0xC000, // E、S=1x（どちらでも）
            0x4E7B, 0x0004, // MOVEC D0,ITT0
            0x203C, 0x0000, 0x8000,
            0x4E7B, 0x0003, // MOVEC D0,TC
            0x7205, // MOVEQ #5,D1
        ],
    );
    run(&mut c, &mut m, 8);
    assert_eq!(c.d[1], 5);
}

#[test]
fn atc_keeps_a_mapping_until_flushed() {
    for t in [CpuType::M68040, CpuType::M68060] {
        let (mut c, mut m) = setup(t);
        m.w16(0x5000, 0x1111);
        m.w16(0x9000, 0x2222);
        enable(
            &mut c,
            &mut m,
            &[
                0x3038, 0x5000, // MOVE.W $5000,D0
                0x3238, 0x5000, // MOVE.W $5000,D1 … 表を書き換えても ATC のまま
                0xF518, // PFLUSHA
                0x3438, 0x5000, // MOVE.W $5000,D2
            ],
        );
        run(&mut c, &mut m, 1);
        m.w32(PAGE + 5 * 4, 0x9001);
        run(&mut c, &mut m, 3);
        assert_eq!(c.d[0] & 0xFFFF, 0x1111);
        assert_eq!(c.d[1] & 0xFFFF, 0x1111);
        assert_eq!(c.d[2] & 0xFFFF, 0x2222);
    }
}

#[test]
fn ptest_of_68040() {
    let (mut c, mut m) = setup(CpuType::M68040);
    m.w32(PAGE + 5 * 4, 0x9485); // 物理 $9000、G・S・W
    m.w32(PAGE + 6 * 4, 0);
    enable(
        &mut c,
        &mut m,
        &[
            0x7005, 0x4E7B, 0x0001, // DFC = 5
            0x41F8, 0x5123, // LEA $5123,A0
            0xF568, // PTESTR (A0)
            0x4E7A, 0x1805, // MOVEC MMUSR,D1
            0x41F8, 0x6000, // LEA $6000,A0
            0xF568, // PTESTR (A0)
            0x4E7A, 0x2805, // MOVEC MMUSR,D2
        ],
    );
    run(&mut c, &mut m, 8);
    assert_eq!(c.d[1], 0x9000 | 0x400 | 0x80 | 4 | 1);
    assert_eq!(c.d[2], 0);
    // 68060 に PTEST は無い
    let (mut c, mut m) = setup(CpuType::M68060);
    m.code(0x1000, &[0xF568]);
    run(&mut c, &mut m, 1);
    assert_eq!(c.pc, VEC(11));
}

#[test]
fn plpa_of_68060() {
    let (mut c, mut m) = setup(CpuType::M68060);
    m.w32(PAGE + 5 * 4, 0x9001);
    m.w32(PAGE + 6 * 4, 0);
    enable(
        &mut c,
        &mut m,
        &[
            0x7005, 0x4E7B, 0x0001, // DFC = 5
            0x41F8, 0x5123, // LEA $5123,A0
            0xF5C8, // PLPAR (A0)
            0x43F8, 0x6000, // LEA $6000,A1
            0xF5C9, // PLPAR (A1)
        ],
    );
    run(&mut c, &mut m, 4);
    assert_eq!(c.a[0], 0x9123);
    run(&mut c, &mut m, 2);
    assert_eq!(c.pc, VEC(2));
    assert_eq!(m.r32(c.a[7] + 8), 0x6000);
    assert_eq!(c.a[1], 0x6000);
}

// ----------------------------------------------------------------------
// アクセスエラー（物理バスエラー）・アドレスエラー
// ----------------------------------------------------------------------

#[test]
fn bus_error_frames_without_mmu() {
    let (mut c, mut m) = setup(CpuType::M68040);
    m.code(0x1000, &[0x1039, 0x0003, 0x0000]); // MOVE.B $30000,D0
    run(&mut c, &mut m, 1);
    assert_eq!(c.pc, VEC(2));
    let f = c.a[7];
    assert_eq!(m.r16(f + 6), 0x7008);
    assert_eq!(m.r16(f + 0x0C), 0x0100 | 0x20 | 5, "ATC は立たない。読み出し・バイト");
    assert_eq!(m.r32(f + 0x14), 0x30000);

    let (mut c, mut m) = setup(CpuType::M68060);
    m.code(0x1000, &[0x13C0, 0x0003, 0x0000]); // MOVE.B D0,$30000
    run(&mut c, &mut m, 1);
    assert_eq!(c.pc, VEC(2));
    let f = c.a[7];
    assert_eq!(m.r16(f + 6), 0x4008);
    assert_eq!(m.r32(f + 8), 0x30000);
    assert_eq!(m.r32(f + 12), 0x0080_0000 | (1 << 21) | (5 << 16) | 0x10, "書き込み・バイト（SIZE＝01）・WE");
}

#[test]
fn address_error_uses_format_2() {
    for t in [CpuType::M68040, CpuType::M68060] {
        let (mut c, mut m) = setup(t);
        m.code(0x1000, &[0x4EF8, 0x2001]); // JMP $2001
        let sp = c.a[7];
        run(&mut c, &mut m, 1);
        assert_eq!(c.pc, VEC(3));
        let f = c.a[7];
        assert_eq!(sp - f, 12);
        assert_eq!(m.r16(f + 6), 0x200C);
        assert_eq!(m.r32(f + 8), 0x2000);
    }
}

// ----------------------------------------------------------------------
// 増えた命令
// ----------------------------------------------------------------------

#[test]
fn move16() {
    let (mut c, mut m) = setup(CpuType::M68040);
    for i in 0..16u32 {
        m.ram[0x3000 + i as usize] = 0xA0 + i as u8;
    }
    m.code(
        0x1000,
        &[
            0x41F8, 0x3004, // LEA $3004,A0 … 下位 4 ビットは無視される
            0x43F8, 0x3105, // LEA $3105,A1
            0xF620, 0x9000, // MOVE16 (A0)+,(A1)+
            0xF618, 0x0000, 0x3000, // MOVE16 $3000,(A0) … A0 は $3014 → $3010 の行へ
            0xF608, 0x0000, 0x3100, // MOVE16 $3100,(A0)+
        ],
    );
    run(&mut c, &mut m, 3);
    assert_eq!(c.a[0], 0x3014);
    assert_eq!(c.a[1], 0x3115);
    assert_eq!(&m.ram[0x3100..0x3110], &m.ram[0x3000..0x3010].to_vec()[..]);
    run(&mut c, &mut m, 1);
    assert_eq!(c.a[0], 0x3014);
    assert_eq!(m.ram[0x3010], 0xA0);
    assert_eq!(m.ram[0x301F], 0xAF);
    run(&mut c, &mut m, 1);
    assert_eq!(c.a[0], 0x3024);
}

#[test]
fn cache_and_flush_instructions_are_privileged_no_ops() {
    for t in [CpuType::M68040, CpuType::M68060] {
        let (mut c, mut m) = setup(t);
        m.code(
            0x1000,
            &[
                0xF4D8, // CINVA BC
                0xF4F8, // CPUSHA BC
                0xF508, // PFLUSH (A0)
                0xF518, // PFLUSHA
                0x46FC, 0x0000, // MOVE #0,SR
                0xF4D8, // CINVA BC … ユーザーモードでは特権違反
            ],
        );
        run(&mut c, &mut m, 4);
        assert_eq!(c.pc, 0x1008);
        run(&mut c, &mut m, 2);
        assert_eq!(c.pc, VEC(8));
    }
}

#[test]
fn lpstop_of_68060() {
    let (mut c, mut m) = setup(CpuType::M68060);
    m.code(0x1000, &[0xF800, 0x01C0, 0x2500]); // LPSTOP #$2500
    run(&mut c, &mut m, 1);
    assert!(c.stopped);
    assert_eq!(c.sr, 0x2500);
    assert_eq!(c.pc, 0x1006);
    // 68040 では F ライン例外
    let (mut c, mut m) = setup(CpuType::M68040);
    m.code(0x1000, &[0xF800, 0x01C0, 0x2500]);
    run(&mut c, &mut m, 1);
    assert_eq!(c.pc, VEC(11));
}

#[test]
fn fsave_and_frestore_frames() {
    let (mut c, mut m) = setup(CpuType::M68040);
    m.cop.present = true;
    m.code(
        0x1000,
        &[
            0x41F8, 0x3010, // LEA $3010,A0
            0xF320, // FSAVE -(A0)
            0xF358, // FRESTORE (A0)+
            0x42A0, // CLR.L -(A0) … ヌルのフレーム
            0xF358, // FRESTORE (A0)+
        ],
    );
    run(&mut c, &mut m, 2);
    assert_eq!(c.a[0], 0x300C);
    assert_eq!(m.r32(0x300C), 0x4100_0000);
    run(&mut c, &mut m, 1);
    assert_eq!(c.a[0], 0x3010);
    assert!(m.cop.log.is_empty(), "アイドルのフレームでは FPU に触れない");
    run(&mut c, &mut m, 2);
    assert_eq!(c.a[0], 0x3010);
    assert_eq!(m.cop.log, vec![Cir::W(0x06, 2, 0)], "ヌルのフレームは FPU のリセット");

    let (mut c, mut m) = setup(CpuType::M68060);
    m.cop.present = true;
    m.code(
        0x1000,
        &[
            0x41F8, 0x3010, // LEA $3010,A0
            0xF320, // FSAVE -(A0)
            0xF358, // FRESTORE (A0)+
            0x4290, // CLR.L (A0)
            0xF350, // FRESTORE (A0)
            0x20BC, 0x0000, 0x1200, // MOVE.L #$00001200,(A0) … 知らない形式
            0xF350, // FRESTORE (A0)
        ],
    );
    run(&mut c, &mut m, 2);
    assert_eq!(c.a[0], 0x3004);
    assert_eq!(m.r32(0x3004), 0x0000_6000);
    run(&mut c, &mut m, 1);
    assert_eq!(c.a[0], 0x3010);
    run(&mut c, &mut m, 2);
    assert_eq!(m.cop.log, vec![Cir::W(0x06, 2, 0)]);
    run(&mut c, &mut m, 2);
    assert_eq!(c.pc, VEC(14), "フォーマットエラー");
}

#[test]
fn wide_addresses_reach_the_bus() {
    // 24 ビットにマスクしない設定では、$01000000 より上はメモリの外（この模型ではバスエラー）
    let (mut c, mut m) = setup(CpuType::M68060);
    m.w16(0x3000, 0x9999);
    m.code(0x1000, &[0x3039, 0x0100, 0x3000, 0x3039, 0x0100, 0x3000]); // MOVE.W $01003000,D0
    run(&mut c, &mut m, 1);
    assert_eq!(c.d[0] & 0xFFFF, 0x9999, "マスクすると $003000 が読める");
    c.set_wide(true);
    run(&mut c, &mut m, 1);
    assert_eq!(c.pc, VEC(2));
    assert_eq!(m.r32(c.a[7] + 8), 0x0100_3000);
}

/// MOVES で、データ・プログラム以外のファンクションコード（0・3・4・7）を指定したアクセスは、
/// 変換表を通らない。060turbo.sys は、MMU を有効にしたあとの変換表を SFC・DFC＝3 の MOVES で読み書きする。
#[test]
fn moves_with_other_function_codes_is_not_translated() {
    for t in [CpuType::M68040, CpuType::M68060] {
        let (mut c, mut m) = setup(t);
        // 論理 $3000 を物理 $5000 へ
        m.w32(PAGE + 3 * 4, 0x5000 | 1);
        m.w32(0x3000, 0x1111_1111);
        m.w32(0x5000, 0x2222_2222);
        enable(
            &mut c,
            &mut m,
            &[
                0x7003, // MOVEQ #3,D0
                0x4E7B, 0x0000, // MOVEC D0,SFC
                0x0EB8, 0x1000, 0x3000, // MOVES.L $3000,D1 … 物理 $3000
                0x2438, 0x3000, // MOVE.L $3000,D2 … 論理 $3000 ＝ 物理 $5000
                0x7005, // MOVEQ #5,D0
                0x4E7B, 0x0000, // MOVEC D0,SFC
                0x0EB8, 0x3000, 0x3000, // MOVES.L $3000,D3 … スーパバイザのデータなので変換を通る
            ],
        );
        run(&mut c, &mut m, 7);
        assert_eq!(c.d[1], 0x1111_1111);
        assert_eq!(c.d[2], 0x2222_2222);
        assert_eq!(c.d[3], 0x2222_2222);
    }
}
