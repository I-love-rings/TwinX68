//! 68020/68030 のコプロセッサインターフェース（F ライン命令）と、68EC030 の MMU 命令の読み飛ばし。
//!
//! コプロセッサの中身（68881 など）はマシン側が [`Bus::cop_read`] / [`Bus::cop_write`] で
//! コプロセッサインターフェースレジスタ（CIR）として見せる。ここは MC68030 ユーザーズマニュアルの
//! 10 章にある、メインプロセッサ側の手順（応答プリミティブの処理）だけを受け持つ。

use super::*;
use crate::bus::Bus;

const CIR_RESPONSE: u8 = 0x00;
const CIR_CONTROL: u8 = 0x02;
const CIR_SAVE: u8 = 0x04;
const CIR_RESTORE: u8 = 0x06;
const CIR_OPWORD: u8 = 0x08;
const CIR_COMMAND: u8 = 0x0A;
const CIR_CONDITION: u8 = 0x0E;
const CIR_OPERAND: u8 = 0x10;
const CIR_REGSEL: u8 = 0x14;
const CIR_IADDR: u8 = 0x18;

/// コントロール CIR へ書く値。
const CTRL_ABORT: u32 = 0x0001;
const CTRL_EXC_ACK: u32 = 0x0002;

/// 「あとでもう一度」の応答が続いたときに、あきらめて命令をやり直すまでの回数。
const POLL_LIMIT: u32 = 4096;

/// 応答プリミティブの処理の結末。
enum CopEnd {
    /// 完了。中身はヌルプリミティブの真偽ビット（条件つき命令用）。
    Done(bool),
    /// 例外を取った。命令はここで終わり。
    Taken,
    /// コプロセッサがビジーのまま。レジスタを戻して同じ命令をやり直す。
    Restart,
}

/// 1 回の転送の大きさ（4 バイトずつ、端数は 2・1）。
#[inline]
fn chunk(rem: u32) -> u32 {
    if rem >= 4 {
        4
    } else if rem >= 2 {
        2
    } else {
        1
    }
}

impl Cpu {
    #[inline]
    fn cir_rd<B: Bus>(&mut self, bus: &mut B, cpid: u8, reg: u8, size: u32) -> u32 {
        self.cyc += 4;
        bus.cop_read(cpid, reg, size as u8) & mask(size)
    }

    #[inline]
    fn cir_wr<B: Bus>(&mut self, bus: &mut B, cpid: u8, reg: u8, size: u32, v: u32) {
        self.cyc += 4;
        bus.cop_write(cpid, reg, size as u8, v & mask(size));
    }

    pub(super) fn fline<B: Bus>(&mut self, bus: &mut B) -> R<()> {
        self.no_trace = true;
        let pc = self.op_pc;
        self.exception(bus, 11, pc)?;
        self.cyc += 10;
        Ok(())
    }

    /// F ライン（$Fxxx）。
    pub(super) fn op_fline030<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let cpid = ((op >> 9) & 7) as u8;
        let ty = (op >> 6) & 7;
        if cpid == 0 {
            // cpID 0 は内蔵 MMU。68030 にあるのは $F000〜$F03F の系統だけ
            if ty == 0 {
                return self.op_mmu(bus, op);
            }
            return self.fline(bus);
        }
        if ty >= 6 {
            return self.fline(bus);
        }
        if (ty == 4 || ty == 5) && !self.supervisor() {
            // cpSAVE / cpRESTORE は特権命令
            return self.privilege(bus);
        }
        if !bus.cop_present(cpid) {
            // コプロセッサがつながっていない（実機では CIR へのアクセスがバスエラーになる）
            return self.fline(bus);
        }
        self.cyc += 8;
        match ty {
            0 => {
                // cpGEN
                let cmd = self.fetch16(bus)?;
                self.cir_wr(bus, cpid, CIR_COMMAND, 2, cmd);
                if let CopEnd::Restart = self.cop_run(bus, cpid, op)? {
                    self.cop_restart();
                }
                Ok(())
            }
            1 => self.op_cpscc(bus, cpid, op),
            2 | 3 => {
                // cpBcc。ディスプレースメントの基準はオペコードの次
                let base = self.pc;
                let Some(t) = self.cop_cond(bus, cpid, op, op as u32)? else {
                    return Ok(());
                };
                let disp = if ty == 2 { self.fetch16(bus)? as u16 as i16 as i32 as u32 } else { self.fetch32(bus)? };
                if t {
                    self.jump(base.wrapping_add(disp))
                } else {
                    Ok(())
                }
            }
            4 => self.op_cpsave(bus, cpid, op),
            _ => self.op_cprestore(bus, cpid, op),
        }
    }

    /// 同じ命令を次の `step` でやり直す。
    fn cop_restart(&mut self) {
        self.restore_snap();
        self.no_trace = true;
    }

    /// 条件をコンディション CIR へ書き、応答を処理して真偽を得る。
    /// 例外を取った・やり直しになったときは None。
    fn cop_cond<B: Bus>(&mut self, bus: &mut B, cpid: u8, op: u16, cond: u32) -> R<Option<bool>> {
        self.cir_wr(bus, cpid, CIR_CONDITION, 2, cond & 0x3F);
        Ok(match self.cop_run(bus, cpid, op)? {
            CopEnd::Done(t) => Some(t),
            CopEnd::Taken => None,
            CopEnd::Restart => {
                self.cop_restart();
                None
            }
        })
    }

    /// cpScc / cpDBcc / cpTRAPcc。
    fn op_cpscc<B: Bus>(&mut self, bus: &mut B, cpid: u8, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if mode == 1 {
            // cpDBcc
            let cond = self.fetch16(bus)?;
            let Some(t) = self.cop_cond(bus, cpid, op, cond)? else {
                return Ok(());
            };
            let base = self.pc;
            let disp = self.fetch16(bus)? as u16 as i16 as i32 as u32;
            if !t {
                let cnt = (self.d[reg] as u16).wrapping_sub(1);
                self.set_d(reg, 2, cnt as u32);
                if cnt != 0xFFFF {
                    return self.jump(base.wrapping_add(disp));
                }
            }
            return Ok(());
        }
        if mode == 7 && (2..=4).contains(&reg) {
            // cpTRAPcc
            let cond = self.fetch16(bus)?;
            let Some(t) = self.cop_cond(bus, cpid, op, cond)? else {
                return Ok(());
            };
            match reg {
                2 => {
                    self.fetch16(bus)?;
                }
                3 => {
                    self.fetch32(bus)?;
                }
                _ => {}
            }
            if t {
                let pc = self.pc;
                self.exception(bus, 7, pc)?;
                self.cyc += 10;
            }
            return Ok(());
        }
        // cpScc
        if ea_bit(mode, reg) & EA_DATA_ALT == 0 {
            return self.fline(bus);
        }
        let cond = self.fetch16(bus)?;
        let Some(t) = self.cop_cond(bus, cpid, op, cond)? else {
            return Ok(());
        };
        let v = if t { 0xFF } else { 0 };
        if mode == 0 {
            self.set_d(reg, 1, v);
        } else {
            let addr = self.ea_addr(bus, mode, reg, 1)?;
            self.wr8(bus, addr, v)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // 応答プリミティブ
    // ------------------------------------------------------------------

    /// メモリ → オペランド CIR。
    fn cop_send<B: Bus>(&mut self, bus: &mut B, cpid: u8, addr: u32, len: u32) -> R<()> {
        let mut off = 0;
        while off < len {
            let n = chunk(len - off);
            let v = self.rd(bus, addr.wrapping_add(off), n)?;
            self.cir_wr(bus, cpid, CIR_OPERAND, n, v);
            off += n;
        }
        Ok(())
    }

    /// オペランド CIR → メモリ。
    fn cop_recv<B: Bus>(&mut self, bus: &mut B, cpid: u8, addr: u32, len: u32) -> R<()> {
        let mut off = 0;
        while off < len {
            let n = chunk(len - off);
            let v = self.cir_rd(bus, cpid, CIR_OPERAND, n);
            self.wr(bus, addr.wrapping_add(off), n, v)?;
            off += n;
        }
        Ok(())
    }

    /// 命令ストリーム → オペランド CIR。長さ 1 はワードの下位バイト。
    fn cop_send_stream<B: Bus>(&mut self, bus: &mut B, cpid: u8, len: u32) -> R<()> {
        if len == 1 {
            let v = self.fetch16(bus)? & 0xFF;
            self.cir_wr(bus, cpid, CIR_OPERAND, 1, v);
            return Ok(());
        }
        let mut off = 0;
        while off < len {
            if len - off >= 4 {
                let v = self.fetch32(bus)?;
                self.cir_wr(bus, cpid, CIR_OPERAND, 4, v);
                off += 4;
            } else {
                let v = self.fetch16(bus)?;
                self.cir_wr(bus, cpid, CIR_OPERAND, 2, v);
                off += 2;
            }
        }
        Ok(())
    }

    /// レジスタ（Dn / An）とオペランド CIR のあいだの転送。`to_reg` ならコプロセッサ → レジスタ。
    fn cop_reg<B: Bus>(&mut self, bus: &mut B, cpid: u8, is_a: bool, reg: usize, len: u32, to_reg: bool) {
        let n = chunk(len);
        if to_reg {
            let v = self.cir_rd(bus, cpid, CIR_OPERAND, n);
            if is_a {
                self.a[reg] = sext(v, n);
            } else {
                self.set_d(reg, n, v);
            }
        } else {
            let v = if is_a { self.a[reg] } else { self.d[reg] } & mask(n);
            self.cir_wr(bus, cpid, CIR_OPERAND, n, v);
        }
    }

    /// 「EA を評価してデータを転送」。EA がプリミティブの求める種類に合わなければ false。
    fn cop_ea_data<B: Bus>(&mut self, bus: &mut B, cpid: u8, op: u16, valid: u32, dr: bool, len: u32, last: &mut Option<Loc>) -> R<bool> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let allowed = match valid {
            0 => EA_CTRL & !(M_PCD | M_PCX),
            1 => EA_DATA_ALT,
            2 => EA_MEM_ALT,
            3 => EA_ALT,
            4 => EA_CTRL,
            5 => EA_DATA,
            6 => EA_DATA & !M_DN,
            _ => EA_ALL,
        };
        let bit = ea_bit(mode, reg);
        if bit & allowed == 0 || (dr && bit & EA_ALT == 0) {
            return Ok(false);
        }
        match mode {
            0 | 1 => {
                self.cop_reg(bus, cpid, mode == 1, reg, len, dr);
                *last = Some(if mode == 0 { Loc::D(reg) } else { Loc::A(reg) });
            }
            7 if reg == 4 => self.cop_send_stream(bus, cpid, len)?,
            _ => {
                // (An)+ と -(An) は長さの分だけ動かす（A7 のバイトは 2）
                let addr = self.ea_addr(bus, mode, reg, len)?;
                *last = Some(Loc::M(addr));
                if dr {
                    self.cop_recv(bus, cpid, addr, len)?;
                } else {
                    self.cop_send(bus, cpid, addr, len)?;
                }
            }
        }
        Ok(true)
    }

    /// 中止を伝えて F ライン例外。EA がプリミティブに合わないときなど。
    fn cop_abort_fline<B: Bus>(&mut self, bus: &mut B, cpid: u8) -> R<CopEnd> {
        self.cir_wr(bus, cpid, CIR_CONTROL, 2, CTRL_ABORT);
        self.fline(bus)?;
        Ok(CopEnd::Taken)
    }

    /// プロトコル違反（ベクタ 13、命令中例外のフレーム）。
    fn cop_violation<B: Bus>(&mut self, bus: &mut B, cpid: u8) -> R<CopEnd> {
        self.cir_wr(bus, cpid, CIR_CONTROL, 2, CTRL_ABORT);
        self.no_trace = true;
        let pc = self.pc;
        self.exc_frame(bus, 13, pc, 9)?;
        self.cyc += 10;
        Ok(CopEnd::Taken)
    }

    /// 応答 CIR を読み、プリミティブを処理する。CA（ビット 15）が立っているあいだ繰り返す。
    fn cop_run<B: Bus>(&mut self, bus: &mut B, cpid: u8, op: u16) -> R<CopEnd> {
        // 直前に評価した EA（「評価済みの EA へ書く」用）
        let mut last: Option<Loc> = None;
        let mut polls = 0u32;
        loop {
            let resp = self.cir_rd(bus, cpid, CIR_RESPONSE, 2);
            let ca = resp & 0x8000 != 0;
            let dr = resp & 0x2000 != 0;
            let len = resp & 0xFF;
            if resp & 0x4000 != 0 {
                // PC ビット: 命令の先頭アドレスを渡す
                let pc = self.op_pc;
                self.cir_wr(bus, cpid, CIR_IADDR, 4, pc);
            }
            match (resp >> 8) & 0x1F {
                // ビジー（1x1 00100）: あとで読み直す
                0x04 if dr => {
                    polls += 1;
                    if polls > POLL_LIMIT {
                        return Ok(CopEnd::Restart);
                    }
                    continue;
                }
                // スーパバイザチェック
                0x04 => {
                    if !self.supervisor() {
                        self.cir_wr(bus, cpid, CIR_CONTROL, 2, CTRL_ABORT);
                        self.privilege(bus)?;
                        return Ok(CopEnd::Taken);
                    }
                }
                // ヌル（xx0 0100 IA … PF TF）
                0x08 | 0x09 if !dr => {
                    if !ca {
                        return Ok(CopEnd::Done(resp & 1 != 0));
                    }
                    // CA つきのヌルは「処理中。もう一度読め」
                    polls += 1;
                    if polls > POLL_LIMIT {
                        return Ok(CopEnd::Restart);
                    }
                    continue;
                }
                // EA を評価してデータを転送
                0x10..=0x17 => {
                    if !self.cop_ea_data(bus, cpid, op, (resp >> 8) & 7, dr, len, &mut last)? {
                        return self.cop_abort_fline(bus, cpid);
                    }
                }
                // 評価済みの EA へ書く
                0x00 if dr => match last {
                    Some(Loc::M(addr)) => self.cop_recv(bus, cpid, addr, len)?,
                    Some(Loc::D(r)) => self.cop_reg(bus, cpid, false, r, len, true),
                    Some(Loc::A(r)) => self.cop_reg(bus, cpid, true, r, len, true),
                    _ => return self.cop_violation(bus, cpid),
                },
                // EA を評価してアドレスを転送
                0x0A => {
                    let mode = (op >> 3) & 7;
                    let reg = (op & 7) as usize;
                    if ea_bit(mode, reg) & EA_CTRL == 0 {
                        return self.cop_abort_fline(bus, cpid);
                    }
                    let addr = self.ea_addr(bus, mode, reg, 4)?;
                    last = Some(Loc::M(addr));
                    self.cir_wr(bus, cpid, CIR_OPERAND, 4, addr);
                }
                // アドレスを受け取ってデータを転送
                0x05 => {
                    let addr = self.cir_rd(bus, cpid, CIR_OPERAND, 4);
                    if dr {
                        self.cop_recv(bus, cpid, addr, len)?;
                    } else {
                        self.cop_send(bus, cpid, addr, len)?;
                    }
                }
                // スタックの先頭との転送（長さ 1・2・4）
                0x0E => {
                    let n = chunk(len);
                    if dr {
                        let v = self.cir_rd(bus, cpid, CIR_OPERAND, n);
                        self.a[7] = self.a[7].wrapping_sub(inc(n, 7));
                        self.wr(bus, self.a[7], n, v)?;
                    } else {
                        let v = self.rd(bus, self.a[7], n)?;
                        self.a[7] = self.a[7].wrapping_add(inc(n, 7));
                        self.cir_wr(bus, cpid, CIR_OPERAND, n, v);
                    }
                }
                // メインプロセッサのレジスタ 1 個を転送（下位 4 ビットが D/A とレジスタ番号）
                0x0C => self.cop_reg(bus, cpid, resp & 8 != 0, (resp & 7) as usize, 4, dr),
                // メインプロセッサの制御レジスタを転送（番号はレジスタセレクト CIR）
                0x0D => {
                    let code = self.cir_rd(bus, cpid, CIR_REGSEL, 2) & 0xFFF;
                    if dr {
                        let v = self.cir_rd(bus, cpid, CIR_OPERAND, 4);
                        if !self.ctrl_write(code, v) {
                            return self.cop_abort_fline(bus, cpid);
                        }
                    } else {
                        let Some(v) = self.ctrl_read(code) else {
                            return self.cop_abort_fline(bus, cpid);
                        };
                        self.cir_wr(bus, cpid, CIR_OPERAND, 4, v);
                    }
                }
                // メインプロセッサのレジスタ複数を転送（ビット 0 = D0 … ビット 15 = A7）
                0x06 => {
                    let list = self.cir_rd(bus, cpid, CIR_REGSEL, 2);
                    for i in 0..16usize {
                        if list & (1 << i) != 0 {
                            self.cop_reg(bus, cpid, i >= 8, i & 7, 4, dr);
                        }
                    }
                }
                // コプロセッサのレジスタ複数を転送
                0x01 => {
                    if !self.cop_multi(bus, cpid, op, dr, len)? {
                        return self.cop_abort_fline(bus, cpid);
                    }
                }
                // オペレーションワードを転送
                0x07 => self.cir_wr(bus, cpid, CIR_OPWORD, 2, op as u32),
                // 命令ストリームから転送
                0x0F => self.cop_send_stream(bus, cpid, len)?,
                // ステータスレジスタ（と ScanPC）を転送。ScanPC は命令アドレス CIR を通す
                0x02 | 0x03 => {
                    let with_pc = resp & 0x0100 != 0;
                    if dr {
                        let sr = self.cir_rd(bus, cpid, CIR_OPERAND, 2);
                        if with_pc {
                            self.pc = self.cir_rd(bus, cpid, CIR_IADDR, 4);
                        }
                        self.set_sr(sr as u16);
                    } else {
                        let sr = self.sr as u32;
                        self.cir_wr(bus, cpid, CIR_OPERAND, 2, sr);
                        if with_pc {
                            let pc = self.pc;
                            self.cir_wr(bus, cpid, CIR_IADDR, 4, pc);
                        }
                    }
                }
                // 命令前の例外（形式 $0。PC は命令の先頭）
                0x1C => {
                    self.cir_wr(bus, cpid, CIR_CONTROL, 2, CTRL_EXC_ACK);
                    self.no_trace = true;
                    let pc = self.op_pc;
                    self.exc_frame(bus, len, pc, 0)?;
                    self.cyc += 10;
                    return Ok(CopEnd::Taken);
                }
                // 命令中の例外（形式 $9。PC は ScanPC）
                0x1D => {
                    self.cir_wr(bus, cpid, CIR_CONTROL, 2, CTRL_EXC_ACK);
                    self.no_trace = true;
                    let pc = self.pc;
                    self.exc_frame(bus, len, pc, 9)?;
                    self.cyc += 10;
                    return Ok(CopEnd::Taken);
                }
                // 命令後の例外（形式 $2。PC は次の命令）
                0x1E => {
                    self.cir_wr(bus, cpid, CIR_CONTROL, 2, CTRL_EXC_ACK);
                    let pc = self.pc;
                    self.exc_frame(bus, len, pc, 2)?;
                    self.cyc += 10;
                    return Ok(CopEnd::Taken);
                }
                _ => return self.cop_violation(bus, cpid),
            }
            if !ca {
                return Ok(CopEnd::Done(false));
            }
        }
    }

    /// 「コプロセッサのレジスタ複数を転送」。レジスタセレクト CIR をワードで読み、
    /// 立っているビットの数だけ、`len` バイトずつ転送する。EA が合わなければ false。
    fn cop_multi<B: Bus>(&mut self, bus: &mut B, cpid: u8, op: u16, dr: bool, len: u32) -> R<bool> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let allowed = if dr { (EA_CTRL & !(M_PCD | M_PCX)) | M_DEC } else { EA_CTRL | M_INC };
        if ea_bit(mode, reg) & allowed == 0 {
            return Ok(false);
        }
        let count = self.cir_rd(bus, cpid, CIR_REGSEL, 2).count_ones();
        if mode == 4 {
            // -(An): レジスタごとに下の番地へ。1 個の中は上位バイトが低い番地
            for _ in 0..count {
                self.a[reg] = self.a[reg].wrapping_sub(len);
                self.cop_recv(bus, cpid, self.a[reg], len)?;
            }
            return Ok(true);
        }
        let mut addr = if mode == 3 { self.a[reg] } else { self.ea_addr(bus, mode, reg, len)? };
        for _ in 0..count {
            if dr {
                self.cop_recv(bus, cpid, addr, len)?;
            } else {
                self.cop_send(bus, cpid, addr, len)?;
            }
            addr = addr.wrapping_add(len);
        }
        if mode == 3 {
            self.a[reg] = addr;
        }
        Ok(true)
    }

    // ------------------------------------------------------------------
    // cpSAVE / cpRESTORE
    // ------------------------------------------------------------------

    /// フォーマットエラー（ベクタ 14）。コプロセッサには中止を伝える。
    fn cop_format_error<B: Bus>(&mut self, bus: &mut B, cpid: u8) -> R<()> {
        self.cir_wr(bus, cpid, CIR_CONTROL, 2, CTRL_ABORT);
        self.no_trace = true;
        let pc = self.op_pc;
        self.exception(bus, 14, pc)?;
        self.cyc += 10;
        Ok(())
    }

    fn op_cpsave<B: Bus>(&mut self, bus: &mut B, cpid: u8, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & ((EA_CTRL & !(M_PCD | M_PCX)) | M_DEC) == 0 {
            return self.fline(bus);
        }
        // セーブ CIR を読むとフォーマットワードが得られる。$01xx は「あとでもう一度」
        let mut polls = 0;
        let fw = loop {
            let fw = self.cir_rd(bus, cpid, CIR_SAVE, 2);
            if fw >> 8 != 0x01 {
                break fw;
            }
            polls += 1;
            if polls > POLL_LIMIT {
                self.cop_restart();
                return Ok(());
            }
        };
        if fw >> 8 == 0x02 {
            return self.cop_format_error(bus, cpid);
        }
        // $00xx は空のフレーム（フォーマットワードだけ）
        let len = if fw >> 8 == 0 { 0 } else { fw & 0xFF };
        let addr = if mode == 4 {
            self.a[reg] = self.a[reg].wrapping_sub(len + 4);
            self.a[reg]
        } else {
            self.ea_addr(bus, mode, reg, 4)?
        };
        self.wr32(bus, addr, fw << 16)?;
        // 本体は 4 バイトずつ読み、フレームの末尾（高い番地）から順に置く。
        // cpRESTORE は低い番地から送るので、コプロセッサから見ると読んだ順の逆になる。
        let mut off = len;
        while off > 0 {
            let n = chunk(off);
            off -= n;
            let v = self.cir_rd(bus, cpid, CIR_OPERAND, n);
            self.wr(bus, addr.wrapping_add(4 + off), n, v)?;
        }
        Ok(())
    }

    fn op_cprestore<B: Bus>(&mut self, bus: &mut B, cpid: u8, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & (EA_CTRL | M_INC) == 0 {
            return self.fline(bus);
        }
        let addr = if mode == 3 { self.a[reg] } else { self.ea_addr(bus, mode, reg, 4)? };
        let fw = self.rd16(bus, addr)?;
        // フォーマットワードをリストア CIR へ書き、読み返して確かめる（$02xx は不正）
        self.cir_wr(bus, cpid, CIR_RESTORE, 2, fw);
        let check = self.cir_rd(bus, cpid, CIR_RESTORE, 2);
        if check >> 8 == 0x02 {
            return self.cop_format_error(bus, cpid);
        }
        let len = if fw >> 8 == 0 { 0 } else { fw & 0xFF };
        self.cop_send(bus, cpid, addr.wrapping_add(4), len)?;
        if mode == 3 {
            self.a[reg] = addr.wrapping_add(len + 4);
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // MMU 命令（$F000〜$F03F）
    // ------------------------------------------------------------------

    /// PMOVE / PFLUSH / PLOAD / PTEST。68EC030 には MMU が無いが、これらは例外にならない。
    /// 拡張ワードと EA を読み進めるだけで、何もしない。PMOVE でレジスタを読む向きは 0 を書く。
    fn op_mmu<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        if self.has_mmu() {
            return self.op_pmmu(bus, op);
        }
        if !self.supervisor() {
            return self.privilege(bus);
        }
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let ext = self.fetch16(bus)?;
        // PMOVE で転送するバイト数（PMOVE でなければ 0）と、EA を使うかどうか
        let (size, uses_ea) = match ext >> 13 {
            // PMOVE TT0 / TT1（68EC030 では AC0 / AC1）
            0 => match (ext >> 10) & 7 {
                2 | 3 => (4, true),
                _ => return self.fline(bus),
            },
            // PLOAD / PFLUSH
            1 => {
                if ext & 0x1DE0 == 0x0000 {
                    // PLOAD
                    (0, true)
                } else {
                    match (ext >> 10) & 7 {
                        1 | 4 => (0, false),
                        6 => (0, true),
                        _ => return self.fline(bus),
                    }
                }
            }
            // PMOVE TC / SRP / CRP
            2 => match (ext >> 10) & 7 {
                0 => (4, true),
                2 | 3 => (8, true),
                _ => return self.fline(bus),
            },
            // PMOVE MMUSR
            3 => match (ext >> 10) & 7 {
                0 => (2, true),
                _ => return self.fline(bus),
            },
            // PTEST
            4 => (0, true),
            _ => return self.fline(bus),
        };
        if uses_ea {
            if ea_bit(mode, reg) & (EA_CTRL & !(M_PCD | M_PCX)) == 0 {
                return self.fline(bus);
            }
            let addr = self.ea_addr(bus, mode, reg, 4)?;
            if size != 0 && ext & 0x0200 != 0 {
                // レジスタ → メモリ。中身は 0
                let mut off = 0;
                while off < size {
                    self.wr16(bus, addr.wrapping_add(off), 0)?;
                    off += 2;
                }
            }
        }
        self.cyc += 8;
        Ok(())
    }
}
