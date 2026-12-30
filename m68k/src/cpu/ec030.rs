//! MC68EC030 モードで増える部分。
//!
//! - リセット・ステップ・割り込み・例外フレーム（形式 $0 / $1 / $2 / $9 / $A / $B）と RTE
//! - 68020 の拡張アドレッシング（スケール付きインデックス、フル形式の拡張ワード、メモリ間接）
//! - 68020/68030 で増えた命令（コプロセッサと MMU 命令は `cop.rs`）
//!
//! 68000 モードからは呼ばれない。クロック数は概算。

use super::*;
use crate::bus::{Bus, IrqAck};

/// CACR のうち値が残るビット（WA DBE FD ED IBE FI EI）。
/// クリア要求の CD・CED・CI・CEI は書いても 0 に戻る。
const CACR_MASK: u32 = 0x3313;

impl Cpu {
    // ------------------------------------------------------------------
    // リセット・ステップ
    // ------------------------------------------------------------------

    pub(super) fn reset030<B: Bus>(&mut self, bus: &mut B) {
        self.sp_save();
        self.sr = 0x2700;
        self.vbr = 0;
        self.cacr = 0;
        self.mmu_reset();
        if self.is040() {
            self.reset040();
        }
        self.stopped = false;
        self.halted = false;
        self.prev_ipl = 0;
        self.cyc = 0;
        let sp = self.rd32(bus, 0);
        let pc = self.rd32(bus, 4);
        match (sp, pc) {
            (Ok(sp), Ok(pc)) => {
                self.a[7] = sp;
                self.isp = sp;
                self.ssp = sp;
                self.pc = pc;
            }
            _ => self.halted = true,
        }
    }

    fn take_snap(&mut self) {
        self.snap = Snap {
            d: self.d,
            a: self.a,
            pc: self.pc,
            sr: self.sr,
            usp: self.usp,
            ssp: self.ssp,
            isp: self.isp,
            msp: self.msp,
        };
    }

    /// レジスタを命令の実行前へ戻す。
    pub(super) fn restore_snap(&mut self) {
        let s = self.snap;
        self.d = s.d;
        self.a = s.a;
        self.pc = s.pc;
        self.sr = s.sr;
        self.usp = s.usp;
        self.ssp = s.ssp;
        self.isp = s.isp;
        self.msp = s.msp;
    }

    pub(super) fn step030<B: Bus>(&mut self, bus: &mut B, ipl: u8) -> u32 {
        if self.halted {
            return 4;
        }
        self.cyc = 0;
        let ipl = ipl & 7;
        let nmi = ipl == 7 && self.prev_ipl != 7;
        self.prev_ipl = ipl;
        let irq = ipl as u16 > ((self.sr >> 8) & 7) || nmi;
        if !irq && self.stopped {
            return 4;
        }
        self.take_snap();
        self.mmu_flt = false;
        self.fc_force = 0;
        if self.skip030 != 0 {
            // RTE の次の 1 命令だけ有効
            self.skip030 -= 1;
        }
        if irq {
            self.interrupt030(bus, ipl);
            return self.cyc;
        }
        // T1（ビット 15）は毎命令、T0（ビット 14）は流れが変わったときだけ
        let trace = self.sr & 0xC000;
        self.op_pc = self.pc;
        if !self.hist.is_empty() && !self.hist_frozen {
            let n = self.hist.len();
            self.hist[self.hist_pos % n] = self.pc;
            self.hist_pos += 1;
            if self.brk_pc.contains(&self.pc) {
                // 直近の分だけを残す
                if self.brk_log.len() >= 4096 {
                    self.brk_log.drain(..2048);
                }
                self.brk_log.push((self.pc, self.d, self.a, self.sr));
                if self.brk_mem.len() >= 512 {
                    self.brk_mem.drain(..256);
                }
                {
                    for k in 0..self.brk_peek.len() {
                        let (a0, n) = self.brk_peek[k];
                        let a0 = if a0 == 0xFFFF_FFFF { self.a[7] } else { a0 };
                        let v: Vec<u8> = (0..n).map(|o| bus.read8(a0.wrapping_add(o)).unwrap_or(0xEE)).collect();
                        self.brk_mem.push((self.pc, a0, v));
                    }
                }
            }
        }
        self.no_trace = false;
        self.branched = false;
        match self.exec(bus) {
            Ok(()) => {
                if !self.no_trace && (trace & 0x8000 != 0 || (trace & 0x4000 != 0 && self.branched)) {
                    // ここでフォルトしても、済んだ命令をやり直さないように取り直す
                    self.take_snap();
                    self.stopped = false;
                    let pc = self.pc;
                    match self.exception(bus, 9, pc) {
                        Ok(()) => self.cyc += 14,
                        Err(f) => self.fault030(bus, f),
                    }
                }
            }
            Err(f) => self.fault030(bus, f),
        }
        self.cyc
    }

    // ------------------------------------------------------------------
    // SR とスタックポインタ
    // ------------------------------------------------------------------

    /// スタックを切り替える M ビット。68060 にはマスタスタックが無く、M は値を覚えるだけなので 0 を返す。
    #[inline]
    fn sr_m(&self) -> u16 {
        if self.is060() {
            0
        } else {
            SR_M
        }
    }

    /// いまの `a[7]` を、SR が示すスタックポインタの退避先へ書く。
    fn sp_save(&mut self) {
        if self.sr & SR_S == 0 {
            self.usp = self.a[7];
        } else {
            self.ssp = self.a[7];
            if self.sr & self.sr_m() != 0 {
                self.msp = self.a[7];
            } else {
                self.isp = self.a[7];
            }
        }
    }

    pub(super) fn set_sr030(&mut self, v: u16) {
        // 68060 にあるトレースのビットは T（ビット 15）だけ
        let v = v & if self.is060() { SR_MASK_030 & !0x4000 } else { SR_MASK_030 };
        let m = self.sr_m();
        if (self.sr ^ v) & (SR_S | m) != 0 {
            self.sp_save();
            self.sr = v;
            self.a[7] = if v & SR_S == 0 {
                self.usp
            } else if v & m != 0 {
                self.msp
            } else {
                self.isp
            };
        } else {
            self.sr = v;
        }
        // SR を書き換える命令は T0 トレースの対象
        self.branched = true;
    }

    /// 制御レジスタを読む（MOVEC とコプロセッサのプリミティブ用）。68EC030 に無いものは None。
    pub(super) fn ctrl_read(&self, code: u32) -> Option<u32> {
        if self.is040() {
            // 68040 に CAAR は無い。68060 には MSP・ISP も無い
            match code {
                0x802 => return None,
                0x803 | 0x804 if self.is060() => return None,
                0x003..=0x008 | 0x805..=0x808 => return self.ctrl_read040(code),
                _ => {}
            }
        }
        Some(match code {
            0x000 => self.sfc,
            0x001 => self.dfc,
            0x002 => self.cacr,
            0x800 => {
                if self.sr & SR_S == 0 {
                    self.a[7]
                } else {
                    self.usp
                }
            }
            0x801 => self.vbr,
            0x802 => self.caar,
            0x803 => {
                if self.sr & (SR_S | SR_M) == (SR_S | SR_M) {
                    self.a[7]
                } else {
                    self.msp
                }
            }
            0x804 => {
                if self.sr & (SR_S | SR_M) == SR_S {
                    self.a[7]
                } else {
                    self.isp
                }
            }
            _ => return None,
        })
    }

    /// 制御レジスタへ書く。68EC030 に無いものは false。
    pub(super) fn ctrl_write(&mut self, code: u32, v: u32) -> bool {
        if self.is040() {
            match code {
                0x802 => return false,
                0x803 | 0x804 if self.is060() => return false,
                0x003..=0x008 | 0x805..=0x808 => return self.ctrl_write040(code, v),
                _ => {}
            }
        }
        match code {
            0x000 => self.sfc = v & 7,
            0x001 => self.dfc = v & 7,
            0x002 => {
                self.cacr = v & match self.cpu_type {
                    // 68040: DE・IE。68060: EDC NAD ESB DPI FOC EBC EIC NAI FIC（CABC・CUBC は書いても 0 に戻る）
                    CpuType::M68040 => 0x8000_8000,
                    CpuType::M68060 => 0xF880_E000,
                    _ => CACR_MASK,
                }
            }
            0x800 => {
                if self.sr & SR_S == 0 {
                    self.a[7] = v;
                } else {
                    self.usp = v;
                }
            }
            0x801 => self.vbr = v,
            0x802 => self.caar = v,
            0x803 => {
                if self.sr & (SR_S | SR_M) == (SR_S | SR_M) {
                    self.a[7] = v;
                } else {
                    self.msp = v;
                }
            }
            0x804 => {
                if self.sr & (SR_S | SR_M) == SR_S {
                    self.a[7] = v;
                } else {
                    self.isp = v;
                }
            }
            _ => return false,
        }
        true
    }

    // ------------------------------------------------------------------
    // 例外
    // ------------------------------------------------------------------

    /// 68000 と共通の入口から来る例外。ベクタ番号でフレームの形式を決める。
    pub(super) fn exception030<B: Bus>(&mut self, bus: &mut B, vector: u32, ret_pc: u32) -> R<()> {
        // ゼロ除算・CHK/CHK2・TRAPcc/TRAPV・トレースは、命令アドレス付きの形式 $2
        let fmt = if matches!(vector, 5 | 6 | 7 | 9) { 2 } else { 0 };
        self.exc_frame(bus, vector, ret_pc, fmt)
    }

    /// 形式 $0（4 ワード）・$2（6 ワード）・$9（10 ワード）のフレームを積んで、ベクタへ飛ぶ。
    pub(super) fn exc_frame<B: Bus>(&mut self, bus: &mut B, vector: u32, ret_pc: u32, fmt: u32) -> R<()> {
        let old = self.sr;
        self.set_sr((old | SR_S) & !0xC000);
        match fmt {
            2 => self.push32(bus, self.op_pc)?,
            9 => {
                // 内部レジスタ 4 ワード（中身は使わない。オペコードだけ入れておく）
                self.push32(bus, 0)?;
                self.push16(bus, 0)?;
                self.push16(bus, self.ir as u32)?;
                self.push32(bus, self.op_pc)?;
            }
            _ => {}
        }
        self.push16(bus, (fmt << 12) | (vector * 4))?;
        self.push32(bus, ret_pc)?;
        self.push16(bus, old as u32)?;
        let v = self.rd32(bus, self.vbr.wrapping_add(vector * 4))?;
        self.jump(v)
    }

    fn interrupt030<B: Bus>(&mut self, bus: &mut B, level: u8) {
        self.stopped = false;
        let old = self.sr;
        let vector = match bus.irq_ack(level) {
            IrqAck::Vector(v) => v as u32,
            IrqAck::Auto => 24 + level as u32,
            IrqAck::Spurious => 24,
        };
        let pc = self.pc;
        let r = (|| -> R<()> {
            self.set_sr((old & !(0xC000 | 0x0700)) | SR_S | ((level as u16) << 8));
            self.push16(bus, vector * 4)?;
            self.push32(bus, pc)?;
            self.push16(bus, old as u32)?;
            if self.sr & SR_M != 0 && self.is060() {
                // 68060 は M を落とすだけ
                let sr = self.sr;
                self.set_sr(sr & !SR_M);
            } else if self.sr & SR_M != 0 {
                // マスタスタックを使っていたときは、M を落として割り込みスタックへ
                // スローアウェイフレーム（形式 $1）を積む。SR の写しは S を立てたもの。
                let sr = self.sr;
                self.set_sr(sr & !SR_M);
                self.push16(bus, 0x1000 | (vector * 4))?;
                self.push32(bus, pc)?;
                self.push16(bus, (old | SR_S) as u32)?;
            }
            let v = self.rd32(bus, self.vbr.wrapping_add(vector * 4))?;
            self.jump(v)
        })();
        match r {
            Ok(()) => self.cyc += 24,
            Err(f) => self.fault030(bus, f),
        }
    }

    /// バスエラー（ベクタ 2）・アドレスエラー（ベクタ 3）。
    ///
    /// 実機のようなバスサイクルの再開はしない。レジスタを命令の実行前へ戻し、
    /// 積む PC を命令の先頭にして、RTE でその命令を最初からやり直す。
    /// ハンドラが SSW の DF を落として RTE したとき（そのサイクルはやり直さない）は `op_rte030` と `soft_done` が扱う。
    /// 命令の先頭ワードのフェッチで起きたものは形式 $A（16 ワード）、それ以外は形式 $B（46 ワード）。
    pub(super) fn fault030<B: Bus>(&mut self, bus: &mut B, f: Fault) {
        self.exc_counts[if f.bus { 2 } else { 3 }] += 1;
        if self.exc_log_on && self.exc_log.len() < 4096 {
            self.exc_log.push((self.dbg_frame, if f.bus { 2 } else { 3 }, self.op_pc, f.addr));
        }
        if self.hist_stop == if f.bus { 2 } else { 3 } {
            self.hist_frozen = true;
        }
        if self.is040() {
            return self.fault040(bus, f);
        }
        self.restore_snap();
        self.stopped = false;
        let old = self.sr;
        let pc = self.pc;
        self.set_sr((old | SR_S) & !0xC000);
        // スペシャルステータスワード
        let mmu_flt = std::mem::take(&mut self.mmu_flt);
        self.fc_force = 0;
        let fc: u32 = if mmu_flt {
            self.flt_fc as u32
        } else {
            (if old & SR_S != 0 { 4 } else { 0 }) | (if f.prog { 2 } else { 1 })
        };
        let mut ssw = fc;
        if f.prog {
            // 命令パイプのステージ B のフォルト（FB）と、その再実行（RB）
            ssw |= 0x5000;
        } else {
            // データサイクルのフォルト（DF）。RW は読み出しで 1。SIZ は 01=バイト 10=ワード 00=ロング
            ssw |= 0x0100;
            if f.read {
                ssw |= 0x0040;
            }
            ssw |= match f.sz {
                1 => 0x10,
                2 => 0x20,
                _ => 0x00,
            };
        }
        // MMU つきでは、命令のフォルトをいつも形式 $B にする。OS は形式 $A のとき、フォルトした番地を
        // 「積んである PC + 4」と見なすので、ページの終わり近くの命令で別のページを用意してしまう。
        let short = f.prog && f.addr == pc && !self.has_mmu();
        let vector: u32 = if f.bus { 2 } else { 3 };
        let words = if short { 16 } else { 46 };
        let mut frame = [0u32; 46];
        frame[0] = old as u32;
        frame[1] = pc >> 16;
        frame[2] = pc & 0xFFFF;
        frame[3] = (if short { 0xA000 } else { 0xB000 }) | (vector * 4);
        frame[5] = ssw;
        // +$0C / +$0E: 命令パイプのステージ C・B
        frame[6] = self.ir as u32;
        // +$10: フォルトアドレス
        frame[8] = f.addr >> 16;
        frame[9] = f.addr & 0xFFFF;
        if !short {
            // +$24: ステージ B のアドレス
            let sb = if f.prog { f.addr } else { pc.wrapping_add(4) };
            frame[18] = sb >> 16;
            frame[19] = sb & 0xFFFF;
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
            // バスエラーの処理中のフォルトは、ダブルバスフォルトで停止
            self.halted = true;
        }
        self.cyc += 50;
    }

    /// RTE。形式ワードを見て、フレームの大きさだけ取り出す。
    pub(super) fn op_rte030<B: Bus>(&mut self, bus: &mut B) -> R<()> {
        if !self.supervisor() {
            return self.privilege(bus);
        }
        // 形式 $1（スローアウェイ）が続くあいだは次のフレームへ進む。回数の上限は暴走よけ。
        for _ in 0..16 {
            let sp = self.a[7];
            let sr = self.rd16(bus, sp)?;
            let pc = self.rd32(bus, sp.wrapping_add(2))?;
            let fmt = self.rd16(bus, sp.wrapping_add(6))? >> 12;
            let size = match fmt {
                0x0 | 0x1 => 8,
                0x2 => 12,
                // 68040 の FPU の形式 $3 と形式 $7、68060 の形式 $4
                0x3 if self.is040() => 12,
                0x4 if self.is060() => 16,
                0x7 if self.cpu_type == CpuType::M68040 => 60,
                0x9 => 20,
                // バスエラーのフレームは捨てるだけ。積んである PC（命令の先頭）からやり直す。
                0xA => 32,
                0xB => 92,
                _ => break,
            };
            if fmt == 0xB && !self.is040() {
                // SSW のフォルト・再実行の印（FC・FB・RC・RB・DF）が全部落ちていれば、データサイクルを
                // ハンドラがソフトで済ませたということ。やり直す命令の、その番地へのアクセスを 1 回だけ通す。
                let ssw = self.rd16(bus, sp.wrapping_add(0x0A))?;
                if ssw & 0xF100 == 0 {
                    self.skip_addr = self.rd32(bus, sp.wrapping_add(0x10))?;
                    self.skip_dib = self.rd32(bus, sp.wrapping_add(0x2C))?;
                    self.skip_read = ssw & 0x0040 != 0;
                    self.skip_len = match (ssw >> 4) & 3 {
                        1 => 1,
                        2 => 2,
                        _ => 4,
                    };
                    self.skip030 = 2;
                }
            }
            self.a[7] = sp.wrapping_add(size);
            self.set_sr(sr as u16);
            if fmt == 1 {
                continue;
            }
            self.cyc += 4;
            return self.jump(pc);
        }
        // フォーマットエラー（ベクタ 14）。積む PC は RTE 自身。
        self.no_trace = true;
        let pc = self.op_pc;
        self.exception(bus, 14, pc)?;
        self.cyc += 10;
        Ok(())
    }

    // ------------------------------------------------------------------
    // 拡張アドレッシング
    // ------------------------------------------------------------------

    /// インデックス付きモード（68020 の拡張ワード）。`ext` は読み済みの拡張ワード、
    /// `base` は An または拡張ワードの番地（PC 相対）。
    pub(super) fn index030<B: Bus>(&mut self, bus: &mut B, base: u32, ext: u32) -> R<u32> {
        let r = ((ext >> 12) & 7) as usize;
        let mut idx = if ext & 0x8000 != 0 { self.a[r] } else { self.d[r] };
        if ext & 0x0800 == 0 {
            idx = idx as u16 as i16 as i32 as u32;
        }
        idx <<= (ext >> 9) & 3;
        self.cyc += 2;
        if ext & 0x0100 == 0 {
            // ブリーフ形式
            return Ok(base.wrapping_add(idx).wrapping_add(ext as u8 as i8 as i32 as u32));
        }
        // フル形式
        let base = if ext & 0x80 != 0 { 0 } else { base };
        if ext & 0x40 != 0 {
            idx = 0;
        }
        let bd = match (ext >> 4) & 3 {
            2 => self.fetch16(bus)? as u16 as i16 as i32 as u32,
            3 => self.fetch32(bus)?,
            _ => 0,
        };
        let ea = base.wrapping_add(bd);
        let iis = ext & 7;
        if iis == 0 {
            // メモリ間接なし
            return Ok(ea.wrapping_add(idx));
        }
        let od = match iis & 3 {
            2 => self.fetch16(bus)? as u16 as i16 as i32 as u32,
            3 => self.fetch32(bus)?,
            _ => 0,
        };
        if iis & 4 != 0 {
            // ポストインデックス: ([bd,An],Xn,od)
            let p = self.rd32(bus, ea)?;
            Ok(p.wrapping_add(idx).wrapping_add(od))
        } else {
            // プリインデックス: ([bd,An,Xn],od)
            let p = self.rd32(bus, ea.wrapping_add(idx))?;
            Ok(p.wrapping_add(od))
        }
    }

    // ------------------------------------------------------------------
    // グループ 0: CHK2 / CMP2 / CAS / CAS2 / MOVES / CMPI の PC 相対
    // ------------------------------------------------------------------

    /// グループ 0 のうち 68020 以降で増えたもの。処理したら true。
    pub(super) fn g0_030<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<bool> {
        if op & 0x0100 != 0 {
            return Ok(false);
        }
        let kind = (op >> 9) & 7;
        let szc = (op >> 6) & 3;
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if szc == 3 {
            match kind {
                0..=2 => self.op_chk2(bus, op, 1 << kind)?,
                5..=7 => {
                    if mode == 7 && reg == 4 {
                        if kind == 5 {
                            return Ok(false);
                        }
                        self.op_cas2(bus, 1 << (kind - 5))?;
                    } else {
                        self.op_cas(bus, op, 1 << (kind - 5))?;
                    }
                }
                // 3 は CALLM / RTM（68020 専用。不正命令）、4 は BSET
                _ => return Ok(false),
            }
            return Ok(true);
        }
        if kind == 7 {
            self.op_moves(bus, op, 1 << szc)?;
            return Ok(true);
        }
        if kind == 6 && mode == 7 && (reg == 2 || reg == 3) {
            // CMPI #imm,(d16,PC) / (d8,PC,Xn)
            let sz = 1u32 << szc;
            let imm = self.fetch_imm(bus, sz)?;
            let addr = self.ea_addr(bus, mode, reg, sz)?;
            let v = self.rd(bus, addr, sz)?;
            self.sub(imm, v, sz, 0, false, false);
            return Ok(true);
        }
        Ok(false)
    }

    /// CHK2 / CMP2。境界は符号つきでも符号なしでもよいので、下限からの距離で比べる。
    fn op_chk2<B: Bus>(&mut self, bus: &mut B, op: u16, sz: u32) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & EA_CTRL == 0 {
            return self.illegal(bus);
        }
        let ext = self.fetch16(bus)?;
        let addr = self.ea_addr(bus, mode, reg, sz)?;
        let lo = self.rd(bus, addr, sz)?;
        let hi = self.rd(bus, addr.wrapping_add(sz), sz)?;
        let r = ((ext >> 12) & 7) as usize;
        let (v, lo, hi, m) = if ext & 0x8000 != 0 {
            // アドレスレジスタは、境界を符号拡張して 32 ビットで比べる
            (self.a[r], sext(lo, sz), sext(hi, sz), 0xFFFF_FFFF)
        } else {
            (self.d[r] & mask(sz), lo, hi, mask(sz))
        };
        let out = (v.wrapping_sub(lo) & m) > (hi.wrapping_sub(lo) & m);
        self.flag(Z, v == lo || v == hi);
        self.flag(C, out);
        self.cyc += 8;
        if out && ext & 0x0800 != 0 {
            // CHK2
            let pc = self.pc;
            self.exception(bus, 6, pc)?;
            self.cyc += 14;
        }
        Ok(())
    }

    fn op_cas<B: Bus>(&mut self, bus: &mut B, op: u16, sz: u32) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & EA_MEM_ALT == 0 {
            return self.illegal(bus);
        }
        let ext = self.fetch16(bus)?;
        let dc = (ext & 7) as usize;
        let du = ((ext >> 6) & 7) as usize;
        let addr = self.ea_addr(bus, mode, reg, sz)?;
        let v = self.rd(bus, addr, sz)?;
        let c = self.d[dc] & mask(sz);
        self.sub(c, v, sz, 0, false, false);
        if self.sr & Z != 0 {
            let u = self.d[du] & mask(sz);
            self.wr(bus, addr, sz, u)?;
        } else {
            self.set_d(dc, sz, v);
        }
        self.cyc += 6;
        Ok(())
    }

    fn op_cas2<B: Bus>(&mut self, bus: &mut B, sz: u32) -> R<()> {
        let e1 = self.fetch16(bus)?;
        let e2 = self.fetch16(bus)?;
        let rn = |c: &Cpu, e: u32| {
            let r = ((e >> 12) & 7) as usize;
            if e & 0x8000 != 0 {
                c.a[r]
            } else {
                c.d[r]
            }
        };
        let (a1, a2) = (rn(self, e1), rn(self, e2));
        let (dc1, dc2) = ((e1 & 7) as usize, (e2 & 7) as usize);
        let (du1, du2) = (((e1 >> 6) & 7) as usize, ((e2 >> 6) & 7) as usize);
        let v1 = self.rd(bus, a1, sz)?;
        let v2 = self.rd(bus, a2, sz)?;
        let m = mask(sz);
        self.sub(self.d[dc1] & m, v1, sz, 0, false, false);
        if self.sr & Z != 0 {
            self.sub(self.d[dc2] & m, v2, sz, 0, false, false);
            if self.sr & Z != 0 {
                let (u1, u2) = (self.d[du1] & m, self.d[du2] & m);
                self.wr(bus, a1, sz, u1)?;
                self.wr(bus, a2, sz, u2)?;
                self.cyc += 12;
                return Ok(());
            }
        }
        self.set_d(dc1, sz, v1);
        self.set_d(dc2, sz, v2);
        self.cyc += 12;
        Ok(())
    }

    /// MOVES。MMU つきのときは、SFC・DFC の機能コードでアドレスを変換する。
    fn op_moves<B: Bus>(&mut self, bus: &mut B, op: u16, sz: u32) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & EA_MEM_ALT == 0 {
            return self.illegal(bus);
        }
        if !self.supervisor() {
            return self.privilege(bus);
        }
        let ext = self.fetch16(bus)?;
        let r = ((ext >> 12) & 7) as usize;
        let is_a = ext & 0x8000 != 0;
        if ext & 0x0800 != 0 {
            // Rn → <ea>
            let mut v = if is_a { self.a[r] } else { self.d[r] } & mask(sz);
            let addr = self.ea_addr(bus, mode, reg, sz)?;
            // MOVES An,(An)+ と MOVES An,-(An) で書く値は、68010〜68040 が更新後、68060 が更新前
            // （電脳倶楽部 129 号 68060_07.DOC）
            if is_a && r == reg && (mode == 3 || mode == 4) && !self.is060() {
                v = self.a[r] & mask(sz);
            }
            self.fc_force = 8 | self.dfc as u8;
            let res = self.wr(bus, addr, sz, v);
            self.fc_force = 0;
            res?;
        } else {
            let addr = self.ea_addr(bus, mode, reg, sz)?;
            self.fc_force = 8 | self.sfc as u8;
            let res = self.rd(bus, addr, sz);
            self.fc_force = 0;
            let v = res?;
            if is_a {
                self.a[r] = sext(v, sz);
            } else {
                self.set_d(r, sz, v);
            }
        }
        self.cyc += 4;
        Ok(())
    }

    // ------------------------------------------------------------------
    // グループ 4: CHK.L / EXTB.L / MOVE CCR,<ea> / LINK.L / MULx.L / DIVx.L / RTD / MOVEC
    // ------------------------------------------------------------------

    /// グループ 4 のうち 68020 以降で増えたもの。処理したら true。
    pub(super) fn g4_030<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<bool> {
        let mode = (op >> 3) & 7;
        if op & 0x0100 != 0 {
            if (op >> 6) & 3 == 0 {
                self.op_chk_l(bus, op)?;
                return Ok(true);
            }
            if op & 0xFFF8 == 0x49C0 {
                // EXTB.L
                let reg = (op & 7) as usize;
                let v = self.d[reg] as u8 as i8 as i32 as u32;
                self.d[reg] = v;
                self.logic_flags(v, 4);
                return Ok(true);
            }
            return Ok(false);
        }
        match op & 0xFFC0 {
            0x42C0 => self.op_move_from_ccr(bus, op)?,
            0x4800 if mode == 1 => {
                // LINK.L
                let reg = (op & 7) as usize;
                let disp = self.fetch32(bus)?;
                let v = if reg == 7 { self.a[7].wrapping_sub(4) } else { self.a[reg] };
                self.push32(bus, v)?;
                self.a[reg] = self.a[7];
                self.a[7] = self.a[7].wrapping_add(disp);
            }
            0x4C00 => self.op_mull(bus, op)?,
            0x4C40 => self.op_divl(bus, op)?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn op_chk_l<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let dn = ((op >> 9) & 7) as usize;
        if ea_bit(mode, reg) & EA_DATA == 0 {
            return self.illegal(bus);
        }
        let loc = self.loc(bus, mode, reg, 4)?;
        let bound = self.load(bus, loc, 4)? as i32;
        let v = self.d[dn] as i32;
        // N は、Dn < 0 で 1、Dn > 上限で 0。それ以外は未定義なので変えない。
        let old_n = self.sr & N;
        self.sr &= !(N | Z | V | C);
        if v < 0 {
            self.sr |= N;
        } else if v <= bound {
            self.sr |= old_n;
            self.cyc += 6;
            return Ok(());
        }
        let pc = self.pc;
        self.exception(bus, 6, pc)?;
        self.cyc += 16;
        Ok(())
    }

    fn op_move_from_ccr<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & EA_DATA_ALT == 0 {
            return self.illegal(bus);
        }
        let v = (self.sr & 0x1F) as u32;
        if mode == 0 {
            self.set_d(reg, 2, v);
            self.cyc += 2;
        } else {
            let addr = self.ea_addr(bus, mode, reg, 2)?;
            self.wr16(bus, addr, v)?;
        }
        Ok(())
    }

    /// MULU.L / MULS.L（32 ビットまたは 64 ビットの積）。
    fn op_mull<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & EA_DATA == 0 {
            return self.illegal(bus);
        }
        let ext = self.fetch16(bus)?;
        let loc = self.loc(bus, mode, reg, 4)?;
        let s = self.load(bus, loc, 4)?;
        let dl = ((ext >> 12) & 7) as usize;
        let dh = (ext & 7) as usize;
        let d = self.d[dl];
        let quad = ext & 0x0400 != 0;
        let (r, overflow) = if ext & 0x0800 != 0 {
            let r = (s as i32 as i64) * (d as i32 as i64);
            (r as u64, r != r as i32 as i64)
        } else {
            let r = (s as u64) * (d as u64);
            (r, r >> 32 != 0)
        };
        self.sr &= !(N | Z | V | C);
        if quad {
            self.d[dh] = (r >> 32) as u32;
            self.d[dl] = r as u32;
            if r == 0 {
                self.sr |= Z;
            }
            if r >> 63 != 0 {
                self.sr |= N;
            }
        } else {
            self.d[dl] = r as u32;
            if r as u32 == 0 {
                self.sr |= Z;
            }
            if r as u32 & 0x8000_0000 != 0 {
                self.sr |= N;
            }
            if overflow {
                self.sr |= V;
            }
        }
        self.cyc += 40;
        Ok(())
    }

    /// DIVU.L / DIVS.L / DIVUL / DIVSL（被除数は 32 ビットまたは 64 ビット）。
    fn op_divl<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & EA_DATA == 0 {
            return self.illegal(bus);
        }
        let ext = self.fetch16(bus)?;
        let loc = self.loc(bus, mode, reg, 4)?;
        let s = self.load(bus, loc, 4)?;
        let dq = ((ext >> 12) & 7) as usize;
        let dr = (ext & 7) as usize;
        if s == 0 {
            let pc = self.pc;
            self.exception(bus, 5, pc)?;
            self.cyc += 14;
            return Ok(());
        }
        let quad = ext & 0x0400 != 0;
        // (商, 余り)。商が 32 ビットに収まらなければ None。
        let res: Option<(u32, u32)> = if ext & 0x0800 != 0 {
            let dividend: i128 = if quad {
                ((((self.d[dr] as u64) << 32) | self.d[dq] as u64) as i64) as i128
            } else {
                self.d[dq] as i32 as i128
            };
            let divisor = s as i32 as i128;
            let q = dividend / divisor;
            let r = dividend % divisor;
            if q > i32::MAX as i128 || q < i32::MIN as i128 {
                None
            } else {
                Some((q as i32 as u32, r as i32 as u32))
            }
        } else {
            let dividend: u64 = if quad { ((self.d[dr] as u64) << 32) | self.d[dq] as u64 } else { self.d[dq] as u64 };
            let q = dividend / s as u64;
            let r = dividend % s as u64;
            if q > u32::MAX as u64 {
                None
            } else {
                Some((q as u32, r as u32))
            }
        };
        self.cyc += 80;
        match res {
            None => {
                // オーバーフロー: V を立て、オペランドは変えない（N・Z は未定義）
                self.sr = (self.sr & !C) | V;
            }
            Some((q, r)) => {
                // Dr と Dq が同じなら商だけが残る
                self.d[dr] = r;
                self.d[dq] = q;
                self.logic_flags(q, 4);
            }
        }
        Ok(())
    }

    pub(super) fn op_rtd<B: Bus>(&mut self, bus: &mut B) -> R<()> {
        let disp = self.fetch16(bus)? as u16 as i16 as i32 as u32;
        let pc = self.pop32(bus)?;
        self.a[7] = self.a[7].wrapping_add(disp);
        self.cyc += 4;
        self.jump(pc)
    }

    pub(super) fn op_movec<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        if !self.supervisor() {
            return self.privilege(bus);
        }
        let ext = self.fetch16(bus)?;
        let r = ((ext >> 12) & 7) as usize;
        let is_a = ext & 0x8000 != 0;
        let code = ext & 0xFFF;
        if op & 1 == 0 {
            // Rc → Rn
            let Some(v) = self.ctrl_read(code) else {
                return self.illegal(bus);
            };
            if is_a {
                self.a[r] = v;
            } else {
                self.d[r] = v;
            }
        } else {
            let v = if is_a { self.a[r] } else { self.d[r] };
            if !self.ctrl_write(code, v) {
                return self.illegal(bus);
            }
        }
        self.cyc += 8;
        Ok(())
    }

    // ------------------------------------------------------------------
    // TRAPcc / Bcc.L / PACK / UNPK
    // ------------------------------------------------------------------

    pub(super) fn op_trapcc<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        // オペランド（ワード・ロング）は読み飛ばすだけ
        match op & 7 {
            2 => {
                self.fetch16(bus)?;
            }
            3 => {
                self.fetch32(bus)?;
            }
            _ => {}
        }
        if self.cond((op >> 8) & 15) {
            let pc = self.pc;
            self.exception(bus, 7, pc)?;
            self.cyc += 10;
        }
        Ok(())
    }

    pub(super) fn op_branch32<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let cc = (op >> 8) & 15;
        let base = self.pc;
        let disp = self.fetch32(bus)?;
        let target = base.wrapping_add(disp);
        if cc == 1 {
            // BSR
            let ret = self.pc;
            self.push32(bus, ret)?;
            self.cyc += 2;
            return self.jump(target);
        }
        if self.cond(cc) {
            self.cyc += 2;
            self.jump(target)
        } else {
            Ok(())
        }
    }

    pub(super) fn op_pack<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let src = (op & 7) as usize;
        let dst = ((op >> 9) & 7) as usize;
        let mem = op & 8 != 0;
        let unpk = (op >> 6) & 7 == 6;
        let adj = self.fetch16(bus)?;
        if !unpk {
            // PACK: 2 桁の非パック BCD（2 バイト）→ 1 バイト
            let v = if mem {
                self.a[src] = self.a[src].wrapping_sub(1);
                let lo = self.rd8(bus, self.a[src])?;
                self.a[src] = self.a[src].wrapping_sub(1);
                let hi = self.rd8(bus, self.a[src])?;
                (hi << 8) | lo
            } else {
                self.d[src] & 0xFFFF
            };
            let t = v.wrapping_add(adj);
            let r = ((t >> 4) & 0xF0) | (t & 0x0F);
            if mem {
                self.a[dst] = self.a[dst].wrapping_sub(inc(1, dst));
                self.wr8(bus, self.a[dst], r)?;
            } else {
                self.set_d(dst, 1, r);
            }
        } else {
            // UNPK: 1 バイト → 2 バイト
            let v = if mem {
                self.a[src] = self.a[src].wrapping_sub(inc(1, src));
                self.rd8(bus, self.a[src])?
            } else {
                self.d[src] & 0xFF
            };
            let t = (((v << 4) & 0x0F00) | (v & 0x000F)).wrapping_add(adj) & 0xFFFF;
            if mem {
                self.a[dst] = self.a[dst].wrapping_sub(1);
                self.wr8(bus, self.a[dst], t & 0xFF)?;
                self.a[dst] = self.a[dst].wrapping_sub(1);
                self.wr8(bus, self.a[dst], t >> 8)?;
            } else {
                self.set_d(dst, 2, t);
            }
        }
        self.cyc += 4;
        Ok(())
    }

    // ------------------------------------------------------------------
    // ビットフィールド
    // ------------------------------------------------------------------

    pub(super) fn op_bitfield<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        // 0=BFTST 1=BFEXTU 2=BFCHG 3=BFEXTS 4=BFCLR 5=BFFFO 6=BFSET 7=BFINS
        let ty = (op >> 8) & 7;
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let valid = match ty {
            0 | 1 | 3 | 5 => M_DN | EA_CTRL,
            _ => M_DN | (EA_CTRL & !(M_PCD | M_PCX)),
        };
        if ea_bit(mode, reg) & valid == 0 {
            return self.illegal(bus);
        }
        let ext = self.fetch16(bus)?;
        let dn = ((ext >> 12) & 7) as usize;
        let offset = if ext & 0x0800 != 0 { self.d[((ext >> 6) & 7) as usize] as i32 } else { ((ext >> 6) & 31) as i32 };
        let width = if ext & 0x0020 != 0 { self.d[(ext & 7) as usize] } else { ext };
        // 幅は 1〜32（0 は 32）
        let width = (width.wrapping_sub(1) & 31) + 1;
        let fmask: u32 = if width == 32 { !0 } else { (1u32 << width) - 1 };
        let ins = self.d[dn] & fmask;
        // フィールドの値（右詰め）と、BFFFO で足すオフセット
        let field;
        let base_off;
        if mode == 0 {
            // データレジスタ: オフセットは 32 を法とし、フィールドは端で折り返す
            let off = (offset & 31) as u32;
            let cur = self.d[reg].rotate_left(off);
            let sh = 32 - width;
            field = cur >> sh;
            let new = match ty {
                2 => Some(cur ^ (fmask << sh)),
                4 => Some(cur & !(fmask << sh)),
                6 => Some(cur | (fmask << sh)),
                7 => Some((cur & !(fmask << sh)) | (ins << sh)),
                _ => None,
            };
            if let Some(n) = new {
                self.d[reg] = n.rotate_right(off);
            }
            base_off = off;
            self.cyc += 4;
        } else {
            // メモリ: オフセットは符号つき 32 ビット。フィールドは最大 5 バイトにまたがる
            let addr = self.ea_addr(bus, mode, reg, 1)?.wrapping_add((offset >> 3) as u32);
            let bit = (offset & 7) as u32;
            let n = (bit + width + 7) / 8;
            let mut buf: u64 = 0;
            for i in 0..n {
                buf |= (self.rd8(bus, addr.wrapping_add(i))? as u64) << (56 - 8 * i);
            }
            let sh = 64 - bit - width;
            let m64 = (fmask as u64) << sh;
            field = ((buf & m64) >> sh) as u32;
            let new = match ty {
                2 => Some(buf ^ m64),
                4 => Some(buf & !m64),
                6 => Some(buf | m64),
                7 => Some((buf & !m64) | ((ins as u64) << sh)),
                _ => None,
            };
            if let Some(nb) = new {
                for i in 0..n {
                    self.wr8(bus, addr.wrapping_add(i), ((nb >> (56 - 8 * i)) & 0xFF) as u32)?;
                }
            }
            base_off = offset as u32;
        }
        // 条件コード。BFINS は入れた値、ほかは元のフィールドで決まる
        let t = if ty == 7 { ins } else { field };
        self.sr &= !(N | Z | V | C);
        if t & (1 << (width - 1)) != 0 {
            self.sr |= N;
        }
        if t == 0 {
            self.sr |= Z;
        }
        match ty {
            1 => self.d[dn] = field,
            3 => {
                self.d[dn] = if field & (1 << (width - 1)) != 0 { field | !fmask } else { field };
            }
            5 => {
                // 最上位側から最初の 1 を探す。無ければ オフセット + 幅
                let lz = (field << (32 - width)).leading_zeros().min(width);
                self.d[dn] = base_off.wrapping_add(lz);
            }
            _ => {}
        }
        Ok(())
    }
}
