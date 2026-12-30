//! MC68040／MC68060 で増える部分。
//!
//! - 制御レジスタ（TC・ITT0/1・DTT0/1・URP・SRP・MMUSR・PCR・BUSCR）
//! - MMU（透過変換レジスタと、3 段の変換表。ページは 4KB か 8KB）
//! - アクセスエラーのフレーム（68040 は形式 $7、68060 は形式 $4）
//! - 増えた命令（MOVE16・CINV・CPUSH・PFLUSH・PTEST・PLPA・LPSTOP）と、内蔵 FPU の FSAVE／FRESTORE
//!
//! 実機との違い:
//! - キャッシュは無い（CINV・CPUSH は何もしない。CACR は値を覚えるだけ）。
//! - ATC は 68030 と同じ 256 エントリのダイレクトマップ。PFLUSH はどの形でも全部を捨てる。
//! - アクセスエラーのあとは、レジスタを命令の実行前へ戻して命令を最初からやり直す。
//!   68040 のフレームの書き戻し（WB1〜WB3）は、いつも「無効」にして積む。
//! - 68060 に無い整数命令（MOVEP・CAS2・CHK2・CMP2・64 ビットの MULx／DIVx）と、68040／68060 の FPU に無い
//!   命令（超越関数など）は、例外にせずそのまま実行する（実機では 060SP・FPSP が例外の中で肩代わりする）。
//! - 内蔵 FPU は、68030 と同じコプロセッサの手順で、マシン側の FPU を使う。

use super::mmu::AtcEntry;
use super::*;
use crate::bus::Bus;

const TC4_E: u32 = 0x8000;
const TC4_P: u32 = 0x4000;
const TTR_E: u32 = 0x8000;
const TTR_MASK: u32 = 0xFFFF_E364;

// フォルトの理由。68060 の FSLW と同じ並び。
const FS_RW_W: u32 = 0x0080_0000;
const FS_RW_R: u32 = 0x0100_0000;
const FS_IO: u32 = 0x0000_8000;
// ビット 14（PBE）と 13（SBE）は、プッシュバッファ・ストアバッファの書き込みで起きたバスエラー。
// テーブルサーチ中のバスエラーは TWE になる（電脳倶楽部 122 号 68060_04.DOC）。
const FS_PTA: u32 = 0x0000_1000;
const FS_PTB: u32 = 0x0000_0800;
const FS_IL: u32 = 0x0000_0400;
const FS_PF: u32 = 0x0000_0200;
const FS_SP: u32 = 0x0000_0100;
const FS_WP: u32 = 0x0000_0080;
const FS_TWE: u32 = 0x0000_0040;
const FS_RE: u32 = 0x0000_0020;
const FS_WE: u32 = 0x0000_0010;
const FS_TTR: u32 = 0x0000_0008;

/// 68060 の PCR。上位ワードは識別番号（$0430）、その下がリビジョン。
const PCR_060: u32 = 0x0430_0600;
/// PCR のうち書けるビット（EDEBUG・DFP・ESS）。
const PCR_WMASK: u32 = 0x83;

const CIR_RESTORE: u8 = 0x06;

/// 68040／68060 で増えるレジスタ。ステートセーブのために、まとめて出し入れできる。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ext040 {
    pub tc: u32,
    pub itt0: u32,
    pub itt1: u32,
    pub dtt0: u32,
    pub dtt1: u32,
    pub urp: u32,
    pub srp: u32,
    /// 68040 だけ。
    pub mmusr: u32,
    /// 68060 だけ。
    pub pcr: u32,
    /// 68060 だけ。
    pub buscr: u32,
}

fn ttr_match(t: u32, addr: u32, sup: bool) -> bool {
    if t & TTR_E == 0 {
        return false;
    }
    if ((addr >> 24) ^ (t >> 24)) & !(t >> 16) & 0xFF != 0 {
        return false;
    }
    match (t >> 13) & 3 {
        0 => !sup,
        1 => sup,
        _ => true,
    }
}

/// 変換表の探索の結果。
struct Walk4 {
    /// 0 なら成功。そうでなければフォルトの理由（FSLW のビット）。
    st: u32,
    phys: u32,
    wp: bool,
    modified: bool,
    /// ページディスクリプタ（PTEST 用）。
    desc: u32,
}

impl Cpu {
    /// 68040 か 68060。
    #[inline]
    pub(super) fn is040(&self) -> bool {
        matches!(self.cpu_type, CpuType::M68040 | CpuType::M68060)
    }

    #[inline]
    pub(super) fn is060(&self) -> bool {
        self.cpu_type == CpuType::M68060
    }

    /// 68040／68060 で増えるレジスタ（ステートセーブ用）。
    pub fn ext040_state(&self) -> Ext040 {
        self.x4
    }

    /// 68040／68060 で増えるレジスタを入れ直す（ステートの読み込み用）。
    pub fn set_ext040_state(&mut self, s: Ext040) {
        self.x4 = if self.is040() { s } else { Ext040::default() };
        if self.is040() {
            self.mmu040_update_on();
        }
    }

    pub(super) fn reset040(&mut self) {
        self.x4.tc = 0;
        self.x4.itt0 &= !TTR_E;
        self.x4.itt1 &= !TTR_E;
        self.x4.dtt0 &= !TTR_E;
        self.x4.dtt1 &= !TTR_E;
        self.x4.pcr = if self.is060() { PCR_060 } else { 0 };
        self.x4.buscr = 0;
        self.flt_st = 0;
        self.mmu040_update_on();
    }

    fn mmu040_update_on(&mut self) {
        let x = &self.x4;
        self.mmu.on = (x.tc | x.itt0 | x.itt1 | x.dtt0 | x.dtt1) & TTR_E != 0;
        self.atc_flush_all();
    }

    // ------------------------------------------------------------------
    // 制御レジスタ（MOVEC）
    // ------------------------------------------------------------------

    pub(super) fn ctrl_read040(&self, code: u32) -> Option<u32> {
        let x = &self.x4;
        let six = self.is060();
        Some(match code {
            0x003 => x.tc,
            0x004 => x.itt0,
            0x005 => x.itt1,
            0x006 => x.dtt0,
            0x007 => x.dtt1,
            0x008 if six => x.buscr,
            0x805 if !six => x.mmusr,
            0x806 => x.urp,
            0x807 => x.srp,
            0x808 if six => x.pcr,
            _ => return None,
        })
    }

    pub(super) fn ctrl_write040(&mut self, code: u32, v: u32) -> bool {
        let six = self.is060();
        match code {
            0x003 => self.x4.tc = v & if six { 0xFFFE } else { 0xC000 },
            0x004 => self.x4.itt0 = v & TTR_MASK,
            0x005 => self.x4.itt1 = v & TTR_MASK,
            0x006 => self.x4.dtt0 = v & TTR_MASK,
            0x007 => self.x4.dtt1 = v & TTR_MASK,
            0x008 if six => self.x4.buscr = v & 0xF000_0000,
            0x805 if !six => self.x4.mmusr = v,
            0x806 => self.x4.urp = v & 0xFFFF_FE00,
            0x807 => self.x4.srp = v & 0xFFFF_FE00,
            0x808 if six => self.x4.pcr = (self.x4.pcr & !PCR_WMASK) | (v & PCR_WMASK),
            _ => return false,
        }
        self.mmu040_update_on();
        true
    }

    // ------------------------------------------------------------------
    // MMU
    // ------------------------------------------------------------------

    fn prd32<B: Bus>(&self, bus: &mut B, a: u32) -> Option<u32> {
        let m = self.amask() & !1;
        let hi = bus.read16(a & m).ok()? as u32;
        let lo = bus.read16(a.wrapping_add(2) & m).ok()? as u32;
        Some((hi << 16) | lo)
    }

    fn pwr32<B: Bus>(&self, bus: &mut B, a: u32, v: u32) {
        let m = self.amask() & !1;
        let _ = bus.write16(a & m, (v >> 16) as u16);
        let _ = bus.write16(a.wrapping_add(2) & m, v as u16);
    }

    /// 透過変換レジスタに当たるか。当たれば Some（中身は書き込み禁止かどうか）。
    fn ttr_hit(&self, addr: u32, sup: bool, code: bool) -> Option<bool> {
        let x = &self.x4;
        let (t0, t1) = if code { (x.itt0, x.itt1) } else { (x.dtt0, x.dtt1) };
        if ttr_match(t0, addr, sup) {
            return Some(t0 & 4 != 0);
        }
        if ttr_match(t1, addr, sup) {
            return Some(t1 & 4 != 0);
        }
        None
    }

    /// 論理アドレスを物理アドレスへ変換する。変換できなければアクセスエラー。
    pub(super) fn xlate040<B: Bus>(&mut self, bus: &mut B, addr: u32, write: bool, prog: bool, sz: u8) -> R<u32> {
        let fc = self.cur_fc(prog);
        // ユーザー・スーパバイザのデータとプログラム（1・2・5・6）だけが変換を通る。
        // MOVES でほかのファンクションコード（0・3・4・7）を指定したアクセスは、物理番地のまま
        // （060turbo.sys は、MMU を有効にしたあとの変換表を SFC・DFC＝3 の MOVES で読み書きする）。
        if matches!(fc & 7, 0 | 3 | 4 | 7) {
            return Ok(addr);
        }
        let sup = fc & 4 != 0;
        let code = fc & 3 == 2;
        if let Some(wp) = self.ttr_hit(addr, sup, code) {
            if write && wp {
                self.mmu_flt = true;
                self.flt_fc = fc;
                self.flt_st = FS_WP | FS_TTR;
                return Err(Fault { addr, read: false, prog, bus: true, sz });
            }
            return Ok(addr);
        }
        let tc = self.x4.tc;
        if tc & TC4_E == 0 {
            return Ok(addr);
        }
        let ps = if tc & TC4_P != 0 { 13 } else { 12 };
        let pmask = (1u32 << ps) - 1;
        let vpn = addr >> ps;
        let i = Self::atc_index(vpn, fc);
        let e = self.atc.e[i];
        if e.valid && e.vpn == vpn && e.fc == fc && !(write && (e.wp || !e.modified)) {
            return Ok(e.phys | (addr & pmask));
        }
        let w = self.walk040(bus, addr, sup, write, true);
        if w.st != 0 {
            if e.vpn == vpn && e.fc == fc {
                self.atc.e[i].valid = false;
            }
            self.mmu_flt = true;
            self.flt_fc = fc;
            self.flt_st = w.st;
            return Err(Fault { addr, read: !write, prog, bus: true, sz });
        }
        self.atc.e[i] = AtcEntry { valid: true, fc, wp: w.wp, modified: w.modified, vpn, phys: w.phys & !pmask };
        Ok(w.phys)
    }

    /// 変換表（ルート 7 ビット・ポインタ 7 ビット・ページ 6 か 5 ビット）を探す。
    /// `update` が true なら U・M ビットを書く。
    fn walk040<B: Bus>(&mut self, bus: &mut B, addr: u32, sup: bool, write: bool, update: bool) -> Walk4 {
        let x = self.x4;
        let mut w = Walk4 { st: 0, phys: 0, wp: false, modified: false, desc: 0 };
        let rp = if sup { x.srp } else { x.urp };
        // ルートテーブル
        let ra = (rp & !0x1FF) | ((addr >> 25) << 2);
        let Some(mut rd) = self.prd32(bus, ra) else {
            w.st = FS_TWE;
            return w;
        };
        if rd & 2 == 0 {
            w.st = FS_PTA;
            return w;
        }
        w.wp |= rd & 4 != 0;
        if update && rd & 8 == 0 {
            rd |= 8;
            self.pwr32(bus, ra, rd);
        }
        // ポインタテーブル
        let pa = (rd & !0x1FF) | (((addr >> 18) & 0x7F) << 2);
        let Some(mut pd) = self.prd32(bus, pa) else {
            w.st = FS_TWE;
            return w;
        };
        if pd & 2 == 0 {
            w.st = FS_PTB;
            return w;
        }
        w.wp |= pd & 4 != 0;
        if update && pd & 8 == 0 {
            pd |= 8;
            self.pwr32(bus, pa, pd);
        }
        // ページテーブル
        let (tmask, idx, pmask) = if x.tc & TC4_P != 0 { (0x7Fu32, (addr >> 13) & 0x1F, 0x1FFFu32) } else { (0xFFu32, (addr >> 12) & 0x3F, 0xFFFu32) };
        let mut da = (pd & !tmask) | (idx << 2);
        let Some(mut d) = self.prd32(bus, da) else {
            w.st = FS_TWE;
            return w;
        };
        if d & 3 == 2 {
            // 間接ディスクリプタ。指す先はページディスクリプタでなければならない
            da = d & !3;
            let Some(i) = self.prd32(bus, da) else {
                w.st = FS_TWE;
                return w;
            };
            if i & 3 == 2 || i & 3 == 0 {
                w.st = FS_IL;
                return w;
            }
            d = i;
        }
        if d & 3 == 0 {
            w.st = FS_PF;
            return w;
        }
        w.wp |= d & 4 != 0;
        w.desc = d;
        w.phys = (d & !pmask) | (addr & pmask);
        if d & 0x80 != 0 && !sup {
            w.st = FS_SP;
            return w;
        }
        if write && w.wp {
            w.st = FS_WP;
            return w;
        }
        if update {
            let mut nd = d | 8;
            if write {
                nd |= 0x10;
            }
            if nd != d {
                self.pwr32(bus, da, nd);
                d = nd;
            }
        }
        w.modified = d & 0x10 != 0;
        w.desc = d;
        w
    }

    // ------------------------------------------------------------------
    // アクセスエラー・アドレスエラー
    // ------------------------------------------------------------------

    /// アクセスエラー（ベクタ 2）・アドレスエラー（ベクタ 3）。
    /// レジスタを命令の実行前へ戻し、積む PC を命令の先頭にする。
    pub(super) fn fault040<B: Bus>(&mut self, bus: &mut B, f: Fault) {
        self.restore_snap();
        self.stopped = false;
        let old = self.sr;
        let pc = self.pc;
        self.set_sr((old | SR_S) & !0xC000);
        let mmu_flt = std::mem::take(&mut self.mmu_flt);
        let st = std::mem::take(&mut self.flt_st);
        self.fc_force = 0;
        let fc: u32 = if mmu_flt {
            self.flt_fc as u32
        } else {
            (if old & SR_S != 0 { 4 } else { 0 }) | (if f.prog { 2 } else { 1 })
        };
        let vector: u32 = if f.bus { 2 } else { 3 };
        let mut frame = [0u32; 30];
        frame[0] = old as u32;
        frame[1] = pc >> 16;
        frame[2] = pc & 0xFFFF;
        let words;
        if !f.bus {
            // アドレスエラー（奇数番地への分岐）。形式 $2 で、アドレスの欄は飛び先からビット 0 を落としたもの
            let a = f.addr & !1;
            frame[3] = 0x2000 | (vector * 4);
            frame[4] = a >> 16;
            frame[5] = a & 0xFFFF;
            words = 6;
        } else if self.is060() {
            // 形式 $4: フォルトアドレスと FSLW
            let mut fslw = if f.read { FS_RW_R } else { FS_RW_W };
            // SIZE は 00＝ロング、01＝バイト、10＝ワード。ユーザーズマニュアルの表（00＝バイト…）は誤りで、
            // 実機は move.b の読み出しで $01250020（SIZE＝01）になる（電脳倶楽部 116 号 scd060.doc、122 号 68060_04.DOC）。
            fslw |= match f.sz {
                1 => 1,
                2 => 2,
                _ => 0,
            } << 21;
            fslw |= fc << 16;
            if f.prog {
                fslw |= FS_IO;
            }
            fslw |= if mmu_flt {
                st
            } else if f.read {
                FS_RE
            } else {
                FS_WE
            };
            frame[3] = 0x4000 | (vector * 4);
            frame[4] = f.addr >> 16;
            frame[5] = f.addr & 0xFFFF;
            frame[6] = fslw >> 16;
            frame[7] = fslw & 0xFFFF;
            words = 8;
        } else {
            // 形式 $7（30 ワード）。SSW: ATC（ビット 10）、RW（ビット 8。読み出しで 1）、SIZE、TM
            let mut ssw = fc;
            if mmu_flt {
                ssw |= 0x0400;
            }
            if f.read {
                ssw |= 0x0100;
            }
            ssw |= match f.sz {
                1 => 0x20,
                2 => 0x40,
                _ => 0x00,
            };
            frame[3] = 0x7000 | (vector * 4);
            // +$08: 実効アドレス、+$0C: SSW、+$0E〜: 書き戻しの状態（どれも無効）、+$14: フォルトアドレス
            frame[4] = f.addr >> 16;
            frame[5] = f.addr & 0xFFFF;
            frame[6] = ssw;
            frame[10] = f.addr >> 16;
            frame[11] = f.addr & 0xFFFF;
            words = 30;
        }
        let r = (|| -> R<()> {
            let sp = self.a[7].wrapping_sub(words as u32 * 2);
            self.a[7] = sp;
            for (i, w) in frame.iter().take(words).enumerate() {
                self.wr16(bus, sp.wrapping_add(i as u32 * 2), *w)?;
            }
            let v = self.rd32(bus, self.vbr.wrapping_add(vector * 4))?;
            self.pc = v;
            if v & 1 != 0 {
                return Err(Fault { addr: v, read: true, prog: true, bus: false, sz: 2 });
            }
            Ok(())
        })();
        if r.is_err() {
            self.halted = true;
        }
        self.cyc += 50;
    }

    // ------------------------------------------------------------------
    // F ライン
    // ------------------------------------------------------------------

    pub(super) fn op_fline040<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        match (op >> 9) & 7 {
            // 内蔵 FPU
            1 => {
                if self.x4.pcr & 2 != 0 {
                    // FPU を止めてある（68060 の PCR の DFP）
                    return self.fline(bus);
                }
                match (op >> 6) & 7 {
                    4 | 5 => {
                        if !self.supervisor() {
                            return self.privilege(bus);
                        }
                        if !bus.cop_present(1) {
                            return self.fline(bus);
                        }
                        self.cyc += 8;
                        if (op >> 6) & 7 == 4 {
                            self.op_fsave040(bus, op)
                        } else {
                            self.op_frestore040(bus, op)
                        }
                    }
                    _ => self.op_fline030(bus, op),
                }
            }
            2 => self.op_f4xx(bus, op),
            3 => {
                if op & 0x01C0 == 0 && (op & 0x20 == 0 || op & 0x18 == 0) {
                    self.op_move16(bus, op)
                } else {
                    self.fline(bus)
                }
            }
            4 if op == 0xF800 && self.is060() => self.op_lpstop(bus),
            _ => self.fline(bus),
        }
    }

    /// $F4xx・$F5xx: CINV・CPUSH・PFLUSH・PTEST・PLPA。
    fn op_f4xx<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let reg = (op & 7) as usize;
        let known = match op & 0xFFF8 {
            // PFLUSHN (An) / PFLUSH (An) / PFLUSHAN / PFLUSHA
            0xF500 | 0xF508 | 0xF510 | 0xF518 => true,
            // PTESTW / PTESTR は 68040 だけ、PLPAW / PLPAR は 68060 だけ
            0xF548 | 0xF568 => !self.is060(),
            0xF588 | 0xF5C8 => self.is060(),
            // CINV / CPUSH
            _ => op & 0xFF00 == 0xF400,
        };
        if !known {
            return self.fline(bus);
        }
        if !self.supervisor() {
            return self.privilege(bus);
        }
        self.cyc += 8;
        match op & 0xFFF8 {
            0xF500 | 0xF508 | 0xF510 | 0xF518 => self.atc_flush_all(),
            0xF548 | 0xF568 => self.op_ptest040(bus, reg, op & 0x20 == 0),
            0xF588 | 0xF5C8 => {
                let addr = self.a[reg];
                if self.mmu.on {
                    self.fc_force = 8 | (self.dfc as u8 & 7);
                    let r = self.xlate040(bus, addr, op & 0x40 == 0, false, 1);
                    self.fc_force = 0;
                    self.a[reg] = r?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// PTESTR / PTESTW (An)。DFC の空間で変換表を探し、結果を MMUSR に入れる。
    fn op_ptest040<B: Bus>(&mut self, bus: &mut B, reg: usize, write: bool) {
        let addr = self.a[reg];
        let fc = self.dfc as u8 & 7;
        let sup = fc & 4 != 0;
        if self.ttr_hit(addr, sup, fc & 3 == 2).is_some() {
            // 透過変換に当たった: T と R
            self.x4.mmusr = 3;
            return;
        }
        let w = self.walk040(bus, addr, sup, write, true);
        let pmask: u32 = if self.x4.tc & TC4_P != 0 { 0x1FFF } else { 0xFFF };
        self.x4.mmusr = if w.st & FS_TWE != 0 {
            0x800
        } else if w.st & (FS_PTA | FS_PTB | FS_IL | FS_PF) != 0 {
            0
        } else {
            // 物理アドレス、G・U1・U0・S・CM・M は見つけたディスクリプタのもの、W は途中の段も含む
            (w.phys & !pmask) | (w.desc & 0x7F0) | (if w.wp { 4 } else { 0 }) | 1
        };
        self.cyc += 20;
    }

    /// MOVE16。16 バイトの境界にそろえた 1 行分を写す。
    fn op_move16<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let an = (op & 7) as usize;
        let (src, dst);
        // 終わったあとで進めるレジスタ
        let mut inc: [Option<usize>; 2] = [None, None];
        if op & 0x20 != 0 {
            // MOVE16 (Ax)+,(Ay)+
            let ext = self.fetch16(bus)?;
            let ay = ((ext >> 12) & 7) as usize;
            src = self.a[an];
            dst = self.a[ay];
            inc[0] = Some(an);
            if ay != an {
                inc[1] = Some(ay);
            }
        } else {
            let abs = self.fetch32(bus)?;
            match (op >> 3) & 3 {
                0 => {
                    src = self.a[an];
                    dst = abs;
                    inc[0] = Some(an);
                }
                1 => {
                    src = abs;
                    dst = self.a[an];
                    inc[0] = Some(an);
                }
                2 => {
                    src = self.a[an];
                    dst = abs;
                }
                _ => {
                    src = abs;
                    dst = self.a[an];
                }
            }
        }
        let (s, d) = (src & !15, dst & !15);
        let mut buf = [0u32; 4];
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self.rd32(bus, s.wrapping_add(i as u32 * 4))?;
        }
        for (i, b) in buf.iter().enumerate() {
            self.wr32(bus, d.wrapping_add(i as u32 * 4), *b)?;
        }
        for r in inc.into_iter().flatten() {
            self.a[r] = self.a[r].wrapping_add(16);
        }
        Ok(())
    }

    /// LPSTOP #imm（68060）。STOP と同じに扱う。
    fn op_lpstop<B: Bus>(&mut self, bus: &mut B) -> R<()> {
        let w = self.fetch16(bus)?;
        if w != 0x01C0 {
            return self.fline(bus);
        }
        if !self.supervisor() {
            return self.privilege(bus);
        }
        let imm = self.fetch16(bus)?;
        self.set_sr(imm as u16);
        self.stopped = true;
        self.cyc += 8;
        Ok(())
    }

    /// FSAVE。いつもアイドル状態のフレームを書く（68040 は 4 バイト、68060 は 12 バイト）。
    fn op_fsave040<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & ((EA_CTRL & !(M_PCD | M_PCX)) | M_DEC) == 0 {
            return self.fline(bus);
        }
        let six = self.is060();
        let len: u32 = if six { 12 } else { 4 };
        let addr = if mode == 4 { self.a[reg].wrapping_sub(len) } else { self.ea_addr(bus, mode, reg, 4)? };
        if six {
            self.wr32(bus, addr, 0x0000_6000)?;
            self.wr32(bus, addr.wrapping_add(4), 0)?;
            self.wr32(bus, addr.wrapping_add(8), 0)?;
        } else {
            self.wr32(bus, addr, 0x4100_0000)?;
        }
        if mode == 4 {
            self.a[reg] = addr;
        }
        Ok(())
    }

    /// FRESTORE。ヌルのフレームなら FPU をリセットする。ほかは読み飛ばす。
    fn op_frestore040<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & (EA_CTRL | M_INC) == 0 {
            return self.fline(bus);
        }
        let addr = if mode == 3 { self.a[reg] } else { self.ea_addr(bus, mode, reg, 4)? };
        let w = self.rd32(bus, addr)?;
        let (null, len) = if self.is060() {
            let fmt = (w >> 8) & 0xFF;
            if !matches!(fmt, 0x00 | 0x60 | 0xE0) {
                return self.format_error(bus);
            }
            (fmt == 0, 12)
        } else if w >> 24 == 0 {
            (true, 4)
        } else {
            (false, 4 + ((w >> 16) & 0xFF))
        };
        if null {
            bus.cop_write(1, CIR_RESTORE, 2, 0);
        }
        if mode == 3 {
            self.a[reg] = addr.wrapping_add(len);
        }
        Ok(())
    }

    /// フォーマットエラー（ベクタ 14）。
    fn format_error<B: Bus>(&mut self, bus: &mut B) -> R<()> {
        self.no_trace = true;
        let pc = self.op_pc;
        self.exception(bus, 14, pc)?;
        self.cyc += 10;
        Ok(())
    }
}
