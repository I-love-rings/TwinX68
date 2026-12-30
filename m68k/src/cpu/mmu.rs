//! MC68030 の MMU。
//!
//! - アドレス変換（透過変換レジスタ TT0・TT1、変換表の探索、ATC）
//! - PMOVE / PFLUSH / PFLUSHA / PLOAD / PTEST
//! - MMU コンフィギュレーション例外（ベクタ 56）
//!
//! [`CpuType::M68030`] のときだけ使う。68EC030 では MMU 命令は読み飛ばすだけ（`cop.rs`）。
//!
//! 実機との違い:
//! - ATC は 22 エントリの連想メモリではなく、256 エントリのダイレクトマップ。
//!   無効（バスエラー）のエントリは覚えず、フォルトになるアクセスは毎回、変換表を探し直す。
//! - フォルトのあとの RTE は、バスサイクルの再開ではなく命令のやり直し（`ec030.rs` の `fault030`）。
//! - PC 相対のデータ読み出しも、データ空間の機能コードで変換する。
//! - 物理アドレスは、ほかと同じく 24 ビットにマスクしてバスへ渡す（X68030 は上位 8 ビットを見ない）。

use super::*;
use crate::bus::Bus;

const TC_E: u32 = 0x8000_0000;
const TC_SRE: u32 = 0x0200_0000;
const TC_FCL: u32 = 0x0100_0000;
const TT_E: u32 = 0x8000;

// MMUSR のビット
const MS_B: u16 = 0x8000;
const MS_L: u16 = 0x4000;
const MS_S: u16 = 0x2000;
const MS_W: u16 = 0x0800;
const MS_I: u16 = 0x0400;
const MS_M: u16 = 0x0200;
const MS_T: u16 = 0x0040;

const ATC_SIZE: usize = 256;

/// MMU のレジスタ。ステートセーブのために、まとめて出し入れできる。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mmu {
    pub tc: u32,
    pub tt0: u32,
    pub tt1: u32,
    /// スーパバイザルートポインタ（上位・下位）。
    pub srp: [u32; 2],
    /// CPU ルートポインタ（上位・下位）。
    pub crp: [u32; 2],
    pub mmusr: u16,
    /// TC・TT0・TT1 のどれかが有効（アクセスのたびに変換が要る）。
    pub on: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct AtcEntry {
    pub(super) valid: bool,
    pub(super) fc: u8,
    pub(super) wp: bool,
    pub(super) modified: bool,
    /// 論理ページ番号（アドレス >> PS）。
    pub(super) vpn: u32,
    /// 物理ページの先頭。
    pub(super) phys: u32,
}

/// アドレス変換キャッシュ。ステートには入れない（読み込んだあとは空から始める）。
#[derive(Clone, Debug)]
pub(super) struct Atc {
    pub(super) e: [AtcEntry; ATC_SIZE],
}

/// アドレス変換の近道の 1 種類あたりの数（2 のべき）。
const FTLB_BITS: u32 = 7;
/// 近道の表の全体の数。種類は「プログラム・データ読み・データ書き・予備」×「ユーザー・スーパバイザ」の 8 つ。
const FTLB_SIZE: usize = 8 << FTLB_BITS;

/// アドレス変換の近道。直前に変換に成功したページ（4KB 単位）の、論理ページ番号と物理ページの先頭を覚えておく。
/// TT レジスタ・変換表・書き込み禁止・M ビットの検査を通ったあとの結果だけが入るので、当たったら何も調べずに使える。
/// ATC を消すとき、MMU のレジスタを書くときに、全部消す。ステートには入れない。
#[derive(Clone, Debug)]
pub(super) struct Ftlb {
    /// (論理アドレス >> 12, 物理ページの先頭)。空きは論理側が !0。
    e: Box<[(u32, u32); FTLB_SIZE]>,
}

impl Default for Ftlb {
    fn default() -> Self {
        Ftlb { e: Box::new([(!0, 0); FTLB_SIZE]) }
    }
}

impl Default for Atc {
    fn default() -> Self {
        Atc { e: [AtcEntry::default(); ATC_SIZE] }
    }
}

/// 変換表の探索の結果。
struct Walk {
    /// MMUSR と同じ並びの状態ビット（B L S W I M）。
    st: u16,
    /// 読んだディスクリプタの数。
    n: u8,
    /// 物理アドレス（ページ内のオフセットを含む）。
    phys: u32,
    /// 最後に読んだディスクリプタの物理アドレス。
    desc: u32,
}

fn phys_rd32<B: Bus>(bus: &mut B, a: u32) -> Option<u32> {
    let hi = bus.read16(a & 0xFF_FFFE).ok()? as u32;
    let lo = bus.read16(a.wrapping_add(2) & 0xFF_FFFE).ok()? as u32;
    Some((hi << 16) | lo)
}

/// 論理アドレスの、上から `used` ビットを飛ばした次の `bits` ビット。
#[inline]
fn field(addr: u32, used: u32, bits: u32) -> u32 {
    if bits == 0 || used >= 32 {
        return 0;
    }
    (addr << used) >> (32 - bits)
}

/// ロング形式のディスクリプタのリミット。L/U=1 なら下限、0 なら上限。
#[inline]
fn limit_violation(hi: u32, idx: u32) -> bool {
    let lim = (hi >> 16) & 0x7FFF;
    if hi & 0x8000_0000 != 0 {
        idx < lim
    } else {
        idx > lim
    }
}

fn tt_match(tt: u32, addr: u32, fc: u8, write: bool) -> bool {
    if tt & TT_E == 0 {
        return false;
    }
    if ((addr >> 24) ^ (tt >> 24)) & !(tt >> 16) & 0xFF != 0 {
        return false;
    }
    if (fc as u32 ^ (tt >> 4)) & !tt & 7 != 0 {
        return false;
    }
    // RWM=0 なら、R/W（1 が読み出し）が合うアクセスだけ
    if tt & 0x100 == 0 && (tt & 0x200 != 0) == write {
        return false;
    }
    true
}

impl Cpu {
    /// MMU のレジスタ（TC, TT0, TT1, SRP, CRP, MMUSR）。ログ用。
    pub fn mmu_regs(&self) -> (u32, u32, u32, [u32; 2], [u32; 2], u16) {
        let m = &self.mmu;
        (m.tc, m.tt0, m.tt1, m.srp, m.crp, m.mmusr)
    }

    /// MMU つき（MC68030）かどうか。
    #[inline]
    pub(super) fn has_mmu(&self) -> bool {
        self.cpu_type == CpuType::M68030
    }

    /// MMU のレジスタをまとめて取り出す（ステートセーブ用）。
    pub fn mmu_state(&self) -> MmuState {
        self.mmu
    }

    /// MMU のレジスタを入れ直す（ステートの読み込み用）。ATC は空から始める。
    pub fn set_mmu_state(&mut self, s: MmuState) {
        let on = self.mmu.on;
        self.mmu = if self.has_mmu() { s } else { Mmu::default() };
        if self.is040() {
            // 68040／68060 の MMU のレジスタは別に持つ。変換が有効かどうかだけ、ここを使う
            self.mmu.on = on;
        }
        self.atc_flush_all();
        self.mmu_flt = false;
        self.fc_force = 0;
    }

    pub(super) fn mmu_reset(&mut self) {
        self.mmu.tc &= !TC_E;
        self.mmu.tt0 &= !TT_E;
        self.mmu.tt1 &= !TT_E;
        self.mmu.on = false;
        self.atc_flush_all();
        self.mmu_flt = false;
        self.fc_force = 0;
    }

    fn mmu_update_on(&mut self) {
        let m = &self.mmu;
        self.mmu.on = m.tc & TC_E != 0 || m.tt0 & TT_E != 0 || m.tt1 & TT_E != 0;
        // ATC を残す指定（FD）でも、TT レジスタは ATC を通らないので、近道は消す
        self.ftlb_flush();
    }

    pub(super) fn atc_flush_all(&mut self) {
        for e in self.atc.e.iter_mut() {
            e.valid = false;
        }
        self.ftlb_flush();
    }

    #[inline]
    pub(super) fn ftlb_flush(&mut self) {
        self.ftlb.e.fill((!0, 0));
    }

    /// 論理アドレスを物理アドレスへ変換する（MMU が有効なときに呼ぶ）。`KIND` は 0＝プログラム、1＝データの読み出し、
    /// 2＝データの書き込み。同じページへの同じ種類のアクセスが続くあいだは、近道の表だけで済ませる。
    #[inline(always)]
    pub(super) fn xl<B: Bus, const KIND: usize>(&mut self, bus: &mut B, addr: u32, sz: u8) -> R<u32> {
        let vp = addr >> 12;
        let i = (((KIND | ((self.sr as usize >> 11) & 4)) << FTLB_BITS) | (vp as usize & ((1 << FTLB_BITS) - 1))) & (FTLB_SIZE - 1);
        let e = self.ftlb.e[i];
        if e.0 == vp && self.fc_force == 0 {
            return Ok(e.1 | (addr & 0xFFF));
        }
        self.xl_slow(bus, addr, KIND, sz, i)
    }

    #[inline(never)]
    fn xl_slow<B: Bus>(&mut self, bus: &mut B, addr: u32, kind: usize, sz: u8, i: usize) -> R<u32> {
        let pa = self.xlate(bus, addr, kind == 2, kind == 0, sz)?;
        // MOVES のあいだ（機能コードを指定したアクセス）は覚えない。4KB より小さいページ（68030 だけ）も覚えない。
        if self.fc_force == 0 && (self.is040() || self.mmu.tc & TC_E == 0 || (self.mmu.tc >> 20) & 15 >= 12) {
            self.ftlb.e[i] = (addr >> 12, pa & !0xFFF);
        }
        Ok(pa)
    }

    #[inline]
    pub(super) fn atc_index(vpn: u32, fc: u8) -> usize {
        ((vpn ^ (vpn >> 8)) as usize ^ ((fc as usize) << 5)) & (ATC_SIZE - 1)
    }

    /// いまのアクセスの機能コード。MOVES のあいだは SFC・DFC。
    #[inline]
    pub(super) fn cur_fc(&self, prog: bool) -> u8 {
        if self.fc_force != 0 {
            self.fc_force & 7
        } else {
            (if self.sr & SR_S != 0 { 4 } else { 0 }) | (if prog { 2 } else { 1 })
        }
    }

    /// 装置のエミュレーション用。ドライバが渡してきた論理アドレスを、いまの MPU の状態（スーパーバイザかどうか、
    /// MMU の設定）で物理アドレスへ変換する。MMU が切なら、そのまま返す。変換できなければ None。
    pub fn logical_to_physical<B: Bus>(&mut self, bus: &mut B, addr: u32, write: bool) -> Option<u32> {
        if !self.mmu.on {
            return Some(addr);
        }
        self.xlate(bus, addr, write, false, 1).ok()
    }

    /// 論理アドレスを物理アドレスへ変換する。変換できなければバスエラー。
    pub(super) fn xlate<B: Bus>(&mut self, bus: &mut B, addr: u32, write: bool, prog: bool, sz: u8) -> R<u32> {
        if self.is040() {
            return self.xlate040(bus, addr, write, prog, sz);
        }
        let fc = self.cur_fc(prog);
        // CPU 空間は変換しない
        if fc == 7 {
            return Ok(addr);
        }
        let m = &self.mmu;
        if tt_match(m.tt0, addr, fc, write) || tt_match(m.tt1, addr, fc, write) {
            return Ok(addr);
        }
        if m.tc & TC_E == 0 {
            return Ok(addr);
        }
        let ps = (m.tc >> 20) & 15;
        let pmask = (1u32 << ps) - 1;
        let vpn = addr >> ps;
        let i = Self::atc_index(vpn, fc);
        let e = self.atc.e[i];
        // 書き込みで M がまだ立っていないときは、ディスクリプタの M を立てるために探し直す
        if e.valid && e.vpn == vpn && e.fc == fc && !(write && (e.wp || !e.modified)) {
            return Ok(e.phys | (addr & pmask));
        }
        let w = self.mmu_walk(bus, addr, fc, write, 7, true);
        if w.st & (MS_B | MS_L | MS_I | MS_S) != 0 || (write && w.st & MS_W != 0) {
            if e.vpn == vpn && e.fc == fc {
                self.atc.e[i].valid = false;
            }
            self.mmu_flt = true;
            self.flt_fc = fc;
            return Err(Fault { addr, read: !write, prog, bus: true, sz });
        }
        self.atc.e[i] = AtcEntry {
            valid: true,
            fc,
            wp: w.st & MS_W != 0,
            // ルートポインタがページを直接指しているときは、立てる M が無い
            modified: w.st & MS_M != 0 || w.n == 0,
            vpn,
            phys: w.phys & !pmask,
        };
        Ok(w.phys)
    }

    /// 変換表を探す。`max` は読むディスクリプタの数の上限（PTEST のレベル。ふつうは 7）、
    /// `update` が true なら U・M ビットを書く（PTEST は書かない）。
    fn mmu_walk<B: Bus>(&mut self, bus: &mut B, addr: u32, fc: u8, write: bool, max: u8, update: bool) -> Walk {
        let tc = self.mmu.tc;
        let ti = [(tc >> 12) & 15, (tc >> 8) & 15, (tc >> 4) & 15, tc & 15];
        let rp = if tc & TC_SRE != 0 && fc & 4 != 0 { self.mmu.srp } else { self.mmu.crp };
        let mut w = Walk { st: 0, n: 0, phys: 0, desc: 0 };
        // いま見ているディスクリプタ。hi は DT と状態ビット（ロング形式ではリミットも）、
        // lo はアドレスの入ったロングワード（ショート形式では hi と同じもの）。
        let mut hi = rp[0];
        let mut lo = rp[1];
        let mut long = true;
        let mut root = true;
        // 論理アドレスの上から何ビット使ったか（最初は IS の分）
        let mut used = (tc >> 16) & 15;
        let mut lvl = 0usize;
        let mut by_fc = tc & TC_FCL != 0;
        loop {
            if !root {
                if hi & 4 != 0 {
                    w.st |= MS_W;
                }
                if long && hi & 0x100 != 0 && fc & 4 == 0 {
                    w.st |= MS_S;
                }
            }
            let more = by_fc || (lvl < 4 && ti[lvl] != 0);
            match hi & 3 {
                0 => {
                    w.st |= MS_I;
                    break;
                }
                1 => {
                    // ページディスクリプタ。インデックスが残っていれば早期終了で、
                    // 残りのビットもページ内のオフセットとして足す（連続した領域になる）。
                    if long && !root && more && !by_fc && limit_violation(hi, field(addr, used, ti[lvl])) {
                        w.st |= MS_L | MS_I;
                        break;
                    }
                    let mask = if used == 0 {
                        !0
                    } else if used >= 32 {
                        0
                    } else {
                        (1u32 << (32 - used)) - 1
                    };
                    // ページアドレスのうち、ページの大きさより下のビットは使われない。
                    // OS が自分用の印を入れていることがある（NetBSD は固定ページの印をビット 8 に置く）。
                    let pmask = (1u32 << ((tc >> 20) & 15)) - 1;
                    w.phys = (lo & !pmask).wrapping_add(addr & mask);
                    if !root {
                        let mut nhi = hi;
                        if update {
                            nhi |= 8;
                            if write && w.st & (MS_W | MS_S) == 0 {
                                nhi |= 0x10;
                            }
                            if nhi != hi {
                                let _ = bus.write16(w.desc.wrapping_add(2) & 0xFF_FFFE, nhi as u16);
                            }
                        }
                        if nhi & 0x10 != 0 {
                            w.st |= MS_M;
                        }
                    }
                    break;
                }
                dt => {
                    if !more {
                        // インデックスを使い切ったのに、まだ表を指している
                        w.st |= MS_I;
                        break;
                    }
                    if w.n >= max {
                        break;
                    }
                    let idx = if by_fc {
                        by_fc = false;
                        fc as u32
                    } else {
                        let i = field(addr, used, ti[lvl]);
                        used += ti[lvl];
                        lvl += 1;
                        if long && limit_violation(hi, i) {
                            w.st |= MS_L | MS_I;
                            break;
                        }
                        i
                    };
                    let nlong = dt == 3;
                    let da = (lo & !0xF).wrapping_add(idx << if nlong { 3 } else { 2 });
                    let Some((nhi, nlo)) = Self::mmu_fetch(bus, da, nlong) else {
                        w.st |= MS_B | MS_I;
                        break;
                    };
                    w.n += 1;
                    w.desc = da;
                    let last = !by_fc && !(lvl < 4 && ti[lvl] != 0);
                    if last && nhi & 3 >= 2 {
                        // 最後の段で表を指していたら間接ディスクリプタ。指す先はページディスクリプタ
                        if w.n >= max {
                            break;
                        }
                        let ilong = nhi & 3 == 3;
                        let ia = nlo & !3;
                        let Some((ihi, ilo)) = Self::mmu_fetch(bus, ia, ilong) else {
                            w.st |= MS_B | MS_I;
                            break;
                        };
                        w.n += 1;
                        w.desc = ia;
                        if ihi & 3 >= 2 {
                            w.st |= MS_I;
                            break;
                        }
                        hi = ihi;
                        lo = ilo;
                        long = ilong;
                    } else {
                        hi = nhi;
                        lo = nlo;
                        long = nlong;
                        // 表を指すディスクリプタの U ビット
                        if update && hi & 3 >= 2 && hi & 8 == 0 {
                            hi |= 8;
                            let _ = bus.write16(da.wrapping_add(2) & 0xFF_FFFE, hi as u16);
                        }
                    }
                    root = false;
                }
            }
        }
        w
    }

    /// ディスクリプタを読む。ショート形式なら 2 つとも同じ値を返す。
    fn mmu_fetch<B: Bus>(bus: &mut B, a: u32, long: bool) -> Option<(u32, u32)> {
        let hi = phys_rd32(bus, a)?;
        let lo = if long { phys_rd32(bus, a.wrapping_add(4))? } else { hi };
        Some((hi, lo))
    }

    // ------------------------------------------------------------------
    // MMU 命令（$F000〜$F03F）
    // ------------------------------------------------------------------

    /// MMU 命令の機能コードの指定（5 ビット）。
    fn mmu_fc_field(&self, f: u32) -> Option<u8> {
        Some(match f & 0x1F {
            0 => self.sfc as u8 & 7,
            1 => self.dfc as u8 & 7,
            x if x & 0x18 == 0x08 => (self.d[(x & 7) as usize] & 7) as u8,
            x if x & 0x18 == 0x10 => (x & 7) as u8,
            _ => return None,
        })
    }

    /// MMU コンフィギュレーション例外。積む PC は次の命令、形式 $2 で命令のアドレスも積む。
    fn mmu_config_error<B: Bus>(&mut self, bus: &mut B) -> R<()> {
        self.no_trace = true;
        let pc = self.pc;
        self.exc_frame(bus, 56, pc, 2)?;
        self.cyc += 20;
        Ok(())
    }

    /// PMOVE / PFLUSH / PLOAD / PTEST（MMU つきの 68030）。
    pub(super) fn op_pmmu<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        if !self.supervisor() {
            return self.privilege(bus);
        }
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let ext = self.fetch16(bus)?;
        let ea_ok = ea_bit(mode, reg) & (EA_CTRL & !(M_PCD | M_PCX)) != 0;
        let to_mem = ext & 0x0200 != 0;
        let fd = ext & 0x0100 != 0;
        let preg = (ext >> 10) & 7;
        self.cyc += 8;
        match ext >> 13 {
            // PMOVE TT0 / TT1
            0 => {
                if !ea_ok || !matches!(preg, 2 | 3) || ext & 0xFF != 0 {
                    return self.fline(bus);
                }
                let addr = self.ea_addr(bus, mode, reg, 4)?;
                if to_mem {
                    let v = if preg == 2 { self.mmu.tt0 } else { self.mmu.tt1 };
                    return self.wr32(bus, addr, v);
                }
                let v = self.rd32(bus, addr)? & 0xFFFF_8777;
                if preg == 2 {
                    self.mmu.tt0 = v;
                } else {
                    self.mmu.tt1 = v;
                }
                if !fd {
                    self.atc_flush_all();
                }
                self.mmu_update_on();
                Ok(())
            }
            1 => {
                let Some(fc) = self.mmu_fc_field(ext) else {
                    return self.fline(bus);
                };
                if ext & 0x1DE0 == 0 {
                    // PLOADR / PLOADW
                    if !ea_ok {
                        return self.fline(bus);
                    }
                    let addr = self.ea_addr(bus, mode, reg, 4)?;
                    if self.mmu.tc & TC_E != 0 {
                        self.mmu_load(bus, addr, fc, !to_mem);
                    }
                    return Ok(());
                }
                let mask = ((ext >> 5) & 7) as u8;
                match preg {
                    // PFLUSHA
                    1 => self.atc_flush_all(),
                    // PFLUSH fc,#mask
                    4 => {
                        for e in self.atc.e.iter_mut() {
                            if (e.fc ^ fc) & mask == 0 {
                                e.valid = false;
                            }
                        }
                        self.ftlb_flush();
                    }
                    // PFLUSH fc,#mask,<ea>
                    6 => {
                        if !ea_ok {
                            return self.fline(bus);
                        }
                        let addr = self.ea_addr(bus, mode, reg, 4)?;
                        let vpn = addr >> ((self.mmu.tc >> 20) & 15);
                        for e in self.atc.e.iter_mut() {
                            if (e.fc ^ fc) & mask == 0 && e.vpn == vpn {
                                e.valid = false;
                            }
                        }
                        self.ftlb_flush();
                    }
                    _ => return self.fline(bus),
                }
                Ok(())
            }
            // PMOVE TC / SRP / CRP
            2 => {
                if !ea_ok || !matches!(preg, 0 | 2 | 3) || ext & 0xFF != 0 {
                    return self.fline(bus);
                }
                let addr = self.ea_addr(bus, mode, reg, 4)?;
                if preg == 0 {
                    if to_mem {
                        return self.wr32(bus, addr, self.mmu.tc);
                    }
                    let v = self.rd32(bus, addr)? & 0x83FF_FFFF;
                    self.mmu.tc = v;
                    if !fd {
                        self.atc_flush_all();
                    }
                    let bad = v & TC_E != 0 && !Self::tc_valid(v);
                    if bad {
                        self.mmu.tc &= !TC_E;
                    }
                    self.mmu_update_on();
                    if bad {
                        return self.mmu_config_error(bus);
                    }
                    return Ok(());
                }
                if to_mem {
                    let v = if preg == 2 { self.mmu.srp } else { self.mmu.crp };
                    self.wr32(bus, addr, v[0])?;
                    return self.wr32(bus, addr.wrapping_add(4), v[1]);
                }
                let hi = self.rd32(bus, addr)? & 0xFFFF_0003;
                let lo = self.rd32(bus, addr.wrapping_add(4))? & 0xFFFF_FFF0;
                if preg == 2 {
                    self.mmu.srp = [hi, lo];
                } else {
                    self.mmu.crp = [hi, lo];
                }
                if !fd {
                    self.atc_flush_all();
                }
                self.ftlb_flush();
                if hi & 3 == 0 {
                    return self.mmu_config_error(bus);
                }
                Ok(())
            }
            // PMOVE MMUSR
            3 => {
                if !ea_ok || preg != 0 || ext & 0x1FF != 0 {
                    return self.fline(bus);
                }
                let addr = self.ea_addr(bus, mode, reg, 2)?;
                if to_mem {
                    return self.wr16(bus, addr, self.mmu.mmusr as u32);
                }
                self.mmu.mmusr = self.rd16(bus, addr)? as u16 & 0xEE47;
                Ok(())
            }
            // PTESTR / PTESTW
            4 => {
                let level = preg as u8;
                let Some(fc) = self.mmu_fc_field(ext) else {
                    return self.fline(bus);
                };
                // レベル 0 は ATC を見るだけなので、ディスクリプタのアドレスは返せない
                if !ea_ok || (level == 0 && fd) {
                    return self.fline(bus);
                }
                let addr = self.ea_addr(bus, mode, reg, 4)?;
                let write = !to_mem;
                if level == 0 {
                    let m = &self.mmu;
                    let mut st = 0;
                    if tt_match(m.tt0, addr, fc, write) || tt_match(m.tt1, addr, fc, write) {
                        st |= MS_T;
                    } else {
                        let vpn = addr >> ((m.tc >> 20) & 15);
                        let e = self.atc.e[Self::atc_index(vpn, fc)];
                        if e.valid && e.vpn == vpn && e.fc == fc {
                            if e.wp {
                                st |= MS_W;
                            }
                            if e.modified {
                                st |= MS_M;
                            }
                        } else {
                            st |= MS_I;
                        }
                    }
                    self.mmu.mmusr = st;
                    return Ok(());
                }
                let w = self.mmu_walk(bus, addr, fc, false, level, false);
                self.mmu.mmusr = w.st | w.n as u16;
                if fd {
                    self.a[((ext >> 5) & 7) as usize] = w.desc;
                }
                self.cyc += 20;
                Ok(())
            }
            _ => self.fline(bus),
        }
    }

    /// TC の値がつじつまの合うものか。PS は 8 以上、IS + TIA 〜（0 の手前まで）+ PS = 32。
    fn tc_valid(tc: u32) -> bool {
        let ps = (tc >> 20) & 15;
        let tia = (tc >> 12) & 15;
        if ps < 8 || tia == 0 {
            return false;
        }
        let mut sum = ps + ((tc >> 16) & 15) + tia;
        for sh in [8, 4, 0] {
            let t = (tc >> sh) & 15;
            if t == 0 {
                break;
            }
            sum += t;
        }
        sum == 32
    }

    /// PLOAD。変換表を探して ATC へ入れる。フォルトにはしない。
    fn mmu_load<B: Bus>(&mut self, bus: &mut B, addr: u32, fc: u8, write: bool) {
        let ps = (self.mmu.tc >> 20) & 15;
        let pmask = (1u32 << ps) - 1;
        let vpn = addr >> ps;
        let i = Self::atc_index(vpn, fc);
        let w = self.mmu_walk(bus, addr, fc, write, 7, true);
        // ATC の中身を入れ替えるので、近道も消す
        self.ftlb_flush();
        if w.st & (MS_B | MS_L | MS_I | MS_S) != 0 {
            if self.atc.e[i].vpn == vpn && self.atc.e[i].fc == fc {
                self.atc.e[i].valid = false;
            }
            return;
        }
        self.atc.e[i] = AtcEntry {
            valid: true,
            fc,
            wp: w.st & MS_W != 0,
            modified: w.st & MS_M != 0 || w.n == 0,
            vpn,
            phys: w.phys & !pmask,
        };
        self.cyc += 20;
    }
}
