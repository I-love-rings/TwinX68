use crate::bus::{Bus, BusError, IrqAck};
use serde::{Deserialize, Serialize};

mod cop;
mod ec030;
mod m040;
mod mmu;

pub use m040::Ext040;
pub use mmu::Mmu as MmuState;

const C: u16 = 0x01;
const V: u16 = 0x02;
const Z: u16 = 0x04;
const N: u16 = 0x08;
const X: u16 = 0x10;
const SR_S: u16 = 0x2000;
const SR_T: u16 = 0x8000;
const SR_MASK: u16 = 0xA71F;
/// 68030 のマスタ／割り込みスタックの切り替えビット。
const SR_M: u16 = 0x1000;
/// 68030 の SR で実装されているビット（T1 T0 S M I2-I0 XNZVC）。
const SR_MASK_030: u16 = 0xF71F;

// アドレッシングモードの種類（ビットマスク）
const M_DN: u16 = 1 << 0;
const M_AN: u16 = 1 << 1;
const M_IND: u16 = 1 << 2;
const M_INC: u16 = 1 << 3;
const M_DEC: u16 = 1 << 4;
const M_D16: u16 = 1 << 5;
const M_IDX: u16 = 1 << 6;
const M_ABSW: u16 = 1 << 7;
const M_ABSL: u16 = 1 << 8;
const M_PCD: u16 = 1 << 9;
const M_PCX: u16 = 1 << 10;
const M_IMM: u16 = 1 << 11;

const EA_ALL: u16 = 0xFFF;
const EA_DATA: u16 = EA_ALL & !M_AN;
const EA_CTRL: u16 = M_IND | M_D16 | M_IDX | M_ABSW | M_ABSL | M_PCD | M_PCX;
const EA_ALT: u16 = M_DN | M_AN | M_IND | M_INC | M_DEC | M_D16 | M_IDX | M_ABSW | M_ABSL;
const EA_DATA_ALT: u16 = EA_ALT & !M_AN;
const EA_MEM_ALT: u16 = EA_DATA_ALT & !M_DN;

#[inline]
fn ea_bit(mode: u16, reg: usize) -> u16 {
    if mode < 7 {
        1 << mode
    } else if reg <= 4 {
        1 << (7 + reg)
    } else {
        0
    }
}

#[inline]
fn mask(sz: u32) -> u32 {
    match sz {
        1 => 0xFF,
        2 => 0xFFFF,
        _ => 0xFFFF_FFFF,
    }
}

#[inline]
fn msb(sz: u32) -> u32 {
    match sz {
        1 => 0x80,
        2 => 0x8000,
        _ => 0x8000_0000,
    }
}

#[inline]
fn sext(v: u32, sz: u32) -> u32 {
    match sz {
        1 => v as u8 as i8 as i32 as u32,
        2 => v as u16 as i16 as i32 as u32,
        _ => v,
    }
}

#[inline]
fn inc(sz: u32, reg: usize) -> u32 {
    if sz == 1 && reg == 7 {
        2
    } else {
        sz
    }
}

/// グループ 0 例外（バスエラー・アドレスエラー）の原因。
#[derive(Clone, Copy, Debug)]
struct Fault {
    addr: u32,
    read: bool,
    prog: bool,
    bus: bool,
    /// アクセスの大きさ（バイト数）。68030 の SSW 用。
    sz: u8,
}

type R<T> = Result<T, Fault>;

/// CPU の種類。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum CpuType {
    /// MC68000。
    M68000,
    /// MC68EC030（MMU なしの 68030）。
    M68EC030,
    /// MC68030（MMU つき）。
    M68030,
    /// MC68040（MMU・FPU つき）。
    M68040,
    /// MC68060（MMU・FPU つき）。
    M68060,
}

/// 命令の実行前のレジスタ（68030 モードで、バスエラーのときに巻き戻す）。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
struct Snap {
    d: [u32; 8],
    a: [u32; 8],
    pc: u32,
    sr: u16,
    usp: u32,
    ssp: u32,
    isp: u32,
    msp: u32,
}

#[derive(Clone, Copy)]
enum Loc {
    D(usize),
    A(usize),
    M(u32),
    Imm(u32),
}

/// MC68000。
///
/// ステートセーブのために、非公開のものを含めて全部のフィールドを serde で書き出せる。
/// フィールドを足したり順番を変えたりしたら、ステートの形式の版番号（x68k 側）を上げること。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cpu {
    pub d: [u32; 8],
    /// `a[7]` は現在有効なスタックポインタ。
    pub a: [u32; 8],
    /// 次に実行する命令のアドレス。
    pub pc: u32,
    pub sr: u16,
    /// S=1 のあいだの USP の退避値。
    pub usp: u32,
    /// S=0 のあいだの SSP の退避値。
    /// 68030 モードでは、最後に使っていたスーパバイザスタック（ISP か MSP）の値の控え。
    pub ssp: u32,
    /// ベクタベースレジスタ（68030 モード）。
    pub vbr: u32,
    /// ソース機能コードレジスタ（68030 モード。3 ビット）。
    pub sfc: u32,
    /// デスティネーション機能コードレジスタ（68030 モード。3 ビット）。
    pub dfc: u32,
    /// キャッシュ制御レジスタ（68030 モード。値を覚えるだけ）。
    pub cacr: u32,
    /// キャッシュアドレスレジスタ（68030 モード。値を覚えるだけ）。
    pub caar: u32,
    /// マスタスタックポインタ（68030 モード）。S=1・M=1 で使用中のあいだは `a[7]` が実体で、これは退避値。
    pub msp: u32,
    /// 割り込みスタックポインタ（68030 モード）。S=1・M=0 で使用中のあいだは `a[7]` が実体で、これは退避値。
    pub isp: u32,
    /// STOP 命令で停止中。
    pub stopped: bool,
    /// ダブルバスフォールトで停止。リセットするまで動かない。
    pub halted: bool,

    ir: u16,
    cyc: u32,
    op_pc: u32,
    prev_ipl: u8,
    no_trace: bool,
    /// グループ 0 例外で積む PC（None なら現在の pc）。
    fault_pc: Option<u32>,
    /// 例外処理の途中かどうか（グループ 0 フレームの I/N ビット用）。
    in_exception: bool,

    cpu_type: CpuType,
    /// 68030 系（`M68EC030` か `M68030`）。
    is030: bool,
    /// MMU のレジスタ。ステートの形を変えないように、ここでは書き出さない
    /// （[`Cpu::mmu_state`] / [`Cpu::set_mmu_state`] で別に出し入れする）。
    #[serde(skip)]
    mmu: mmu::Mmu,
    #[serde(skip)]
    atc: mmu::Atc,
    /// アドレス変換の近道（[`Cpu::xl`]）。
    #[serde(skip)]
    ftlb: mmu::Ftlb,
    /// いまのフォルトは MMU が出したもの（フレームの機能コードとフォルトアドレスの決め方が変わる）。
    #[serde(skip)]
    mmu_flt: bool,
    /// バスエラーのハンドラが SSW の DF を落として RTE したとき（「そのバスサイクルはソフトで済ませた」の意味）の、
    /// やり直さないサイクル。0＝なし、2＝RTE が用意した、1＝いまの命令で有効。[`Cpu::soft_done`] を参照。
    #[serde(skip)]
    skip030: u8,
    #[serde(skip)]
    skip_read: bool,
    #[serde(skip)]
    skip_addr: u32,
    #[serde(skip)]
    skip_len: u32,
    #[serde(skip)]
    skip_dib: u32,
    #[serde(skip)]
    flt_fc: u8,
    /// MOVES のあいだだけ、8 + 機能コード。ふだんは 0。
    #[serde(skip)]
    fc_force: u8,
    /// 68040／68060 で増えるレジスタ（[`Cpu::ext040_state`] / [`Cpu::set_ext040_state`] で出し入れする）。
    #[serde(skip)]
    x4: m040::Ext040,
    /// 68040／68060 の MMU のフォルトの理由（FSLW のビット）。
    #[serde(skip)]
    flt_st: u32,
    /// アドレスを 32 ビットのままバスへ渡す（[`Cpu::set_wide`]）。false なら 24 ビットにマスクする。
    #[serde(skip)]
    wide: bool,
    /// この命令で分岐・SR の書き換えがあった（68030 の T0 トレース用）。
    branched: bool,
    /// 68030 モードで、命令（または割り込み受け付け）の直前のレジスタ。
    snap: Snap,
    /// 例外の回数（ベクタ 0〜15）。動作確認のための数で、ステートには入れない。
    #[serde(skip)]
    pub exc_counts: [u32; 16],
    /// 直前に実行した命令のアドレスの履歴（調査用。空なら記録しない。68000 モードだけ）
    #[serde(skip)]
    pub hist: Vec<u32>,
    #[serde(skip)]
    pub hist_pos: usize,
    /// このベクタの例外が起きたら履歴を止める（0 なら止めない）
    #[serde(skip)]
    pub hist_stop: u32,
    #[serde(skip)]
    pub hist_frozen: bool,
    /// これらの番地の命令を実行する直前のレジスタを `brk_log` に残す（調査用。履歴を取っているときだけ）
    #[serde(skip)]
    pub brk_pc: Vec<u32>,
    /// (PC, D0〜D7, A0〜A7, SR)
    #[serde(skip)]
    pub brk_log: Vec<(u32, [u32; 8], [u32; 8], u16)>,
    /// `brk_pc` に当たった瞬間に読むメモリの範囲（番地、バイト数）。番地が $FFFFFFFF なら、そのときの A7 から
    #[serde(skip)]
    pub brk_peek: Vec<(u32, u32)>,
    /// (PC, 番地, 中身)
    #[serde(skip)]
    pub brk_mem: Vec<(u32, u32, Vec<u8>)>,
    /// 例外の記録（調査用）：(フレーム, ベクタ, 命令の番地, バスエラー・アドレスエラーの番地)。`exc_log_on` のときだけ残す
    #[serde(skip)]
    pub exc_log_on: bool,
    #[serde(skip)]
    pub exc_log: Vec<(u32, u32, u32, u32)>,
    /// 調査用：いまのフレーム番号（外から入れる）
    #[serde(skip)]
    pub dbg_frame: u32,
}

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Cpu {
    /// MC68000 として作る。
    pub fn new() -> Self {
        Self::with_type(CpuType::M68000)
    }

    /// CPU の種類を指定して作る。
    pub fn with_type(t: CpuType) -> Self {
        Cpu {
            d: [0; 8],
            a: [0; 8],
            pc: 0,
            sr: 0x2700,
            usp: 0,
            ssp: 0,
            vbr: 0,
            sfc: 0,
            dfc: 0,
            cacr: 0,
            caar: 0,
            msp: 0,
            isp: 0,
            stopped: false,
            halted: false,
            ir: 0,
            cyc: 0,
            op_pc: 0,
            prev_ipl: 0,
            no_trace: false,
            fault_pc: None,
            in_exception: false,
            cpu_type: t,
            is030: t != CpuType::M68000,
            mmu: mmu::Mmu::default(),
            atc: mmu::Atc::default(),
            ftlb: mmu::Ftlb::default(),
            mmu_flt: false,
            skip030: 0,
            skip_read: false,
            skip_addr: 0,
            skip_len: 0,
            skip_dib: 0,
            flt_fc: 0,
            fc_force: 0,
            x4: m040::Ext040::default(),
            flt_st: 0,
            wide: false,
            branched: false,
            snap: Snap::default(),
            exc_counts: [0; 16],
            hist: Vec::new(),
            hist_pos: 0,
            hist_stop: 0,
            hist_frozen: false,
            brk_pc: Vec::new(),
            brk_log: Vec::new(),
            brk_peek: Vec::new(),
            brk_mem: Vec::new(),
            exc_log_on: false,
            exc_log: Vec::new(),
            dbg_frame: 0,
        }
    }

    /// CPU の種類。
    pub fn cpu_type(&self) -> CpuType {
        self.cpu_type
    }

    /// アドレスを 32 ビットのままバスへ渡すかどうかを決める（アクセラレータ上のメモリなど、
    /// 16MB より上を使う構成で true にする）。ステートには入らないので、読み込んだあとにも呼ぶこと。
    pub fn set_wide(&mut self, wide: bool) {
        self.wide = wide;
    }

    #[inline]
    fn amask(&self) -> u32 {
        if self.wide {
            !0
        } else {
            0xFF_FFFF
        }
    }

    /// 最後に実行した（または実行中の）命令の先頭アドレス。ログ用。
    pub fn instr_pc(&self) -> u32 {
        self.op_pc
    }

    /// 最後に実行した（または実行中の）命令のオペコード。ログ用。
    pub fn opcode(&self) -> u16 {
        self.ir
    }

    /// リセット例外。0 番地から SSP、4 番地から PC を読み、SR=0x2700。
    pub fn reset<B: Bus>(&mut self, bus: &mut B) {
        if self.is030 {
            return self.reset030(bus);
        }
        if self.sr & SR_S == 0 {
            self.usp = self.a[7];
        }
        self.sr = 0x2700;
        self.stopped = false;
        self.halted = false;
        self.prev_ipl = 0;
        self.cyc = 0;
        let sp = self.rd32(bus, 0);
        let pc = self.rd32(bus, 4);
        match (sp, pc) {
            (Ok(sp), Ok(pc)) => {
                self.a[7] = sp;
                self.ssp = sp;
                self.pc = pc;
            }
            _ => self.halted = true,
        }
    }

    /// 1 命令（または割り込み・例外の受け付け）を実行し、消費クロック数を返す。
    pub fn step<B: Bus>(&mut self, bus: &mut B, ipl: u8) -> u32 {
        if self.is030 {
            return self.step030(bus, ipl);
        }
        if self.halted {
            return 4;
        }
        self.cyc = 0;
        let ipl = ipl & 7;
        let nmi = ipl == 7 && self.prev_ipl != 7;
        self.prev_ipl = ipl;
        if ipl as u16 > ((self.sr >> 8) & 7) || nmi {
            self.interrupt(bus, ipl);
            return self.cyc;
        }
        if self.stopped {
            return 4;
        }
        let trace = self.sr & SR_T != 0;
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
        self.fault_pc = None;
        self.in_exception = false;
        match self.exec(bus) {
            Ok(()) => {
                if trace && !self.no_trace {
                    self.in_exception = true;
                    let pc = self.pc;
                    match self.exception(bus, 9, pc) {
                        Ok(()) => self.cyc += 14,
                        Err(f) => self.group0(bus, f),
                    }
                }
            }
            Err(f) => self.group0(bus, f),
        }
        self.cyc
    }

    // ------------------------------------------------------------------
    // SR
    // ------------------------------------------------------------------

    fn set_sr(&mut self, v: u16) {
        if self.is030 {
            return self.set_sr030(v);
        }
        let v = v & SR_MASK;
        if (self.sr ^ v) & SR_S != 0 {
            if v & SR_S != 0 {
                self.usp = self.a[7];
                self.a[7] = self.ssp;
            } else {
                self.ssp = self.a[7];
                self.a[7] = self.usp;
            }
        }
        self.sr = v;
    }

    #[inline]
    fn set_ccr(&mut self, v: u16) {
        self.sr = (self.sr & 0xFF00) | (v & 0x1F);
    }

    #[inline]
    fn flag(&mut self, f: u16, on: bool) {
        if on {
            self.sr |= f;
        } else {
            self.sr &= !f;
        }
    }

    #[inline]
    fn supervisor(&self) -> bool {
        self.sr & SR_S != 0
    }

    fn cond(&self, cc: u16) -> bool {
        let c = self.sr & C != 0;
        let v = self.sr & V != 0;
        let z = self.sr & Z != 0;
        let n = self.sr & N != 0;
        match cc & 15 {
            0 => true,
            1 => false,
            2 => !c && !z,
            3 => c || z,
            4 => !c,
            5 => c,
            6 => !z,
            7 => z,
            8 => !v,
            9 => v,
            10 => !n,
            11 => n,
            12 => n == v,
            13 => n != v,
            14 => !z && n == v,
            _ => z || n != v,
        }
    }

    // ------------------------------------------------------------------
    // バスアクセス（1 回につき 4 クロック）
    // ------------------------------------------------------------------

    #[inline]
    fn rd8<B: Bus>(&mut self, bus: &mut B, addr: u32) -> R<u32> {
        self.cyc += 4;
        let pa = if self.mmu.on { self.xl::<B, 1>(bus, addr, 1)? } else { addr };
        let pa = pa & self.amask();
        let r = if self.sr & SR_S == 0 && bus.user_denied(pa) { Err(BusError) } else { bus.read8(pa) };
        match r {
            Ok(v) => Ok(v as u32),
            Err(_) => match self.soft_done(addr, 1, true) {
                Some(v) => Ok(v),
                None => Err(Fault { addr, read: true, prog: false, bus: true, sz: 1 }),
            },
        }
    }

    #[inline]
    fn rd16<B: Bus>(&mut self, bus: &mut B, addr: u32) -> R<u32> {
        if addr & 1 != 0 {
            if self.is030 {
                // 68030 はデータの奇数番地アクセスを例外にしない。バイトに分けて読む。
                let hi = self.rd8(bus, addr)?;
                let lo = self.rd8(bus, addr.wrapping_add(1))?;
                return Ok((hi << 8) | lo);
            }
            return Err(Fault { addr, read: true, prog: false, bus: false, sz: 2 });
        }
        self.cyc += 4;
        let pa = if self.mmu.on { self.xl::<B, 1>(bus, addr, 2)? } else { addr };
        let pa = pa & self.amask();
        let r = if self.sr & SR_S == 0 && bus.user_denied(pa) { Err(BusError) } else { bus.read16(pa) };
        match r {
            Ok(v) => Ok(v as u32),
            Err(_) => match self.soft_done(addr, 2, true) {
                Some(v) => Ok(v),
                None => Err(Fault { addr, read: true, prog: false, bus: true, sz: 2 }),
            },
        }
    }

    /// バスエラーになったデータのアクセスが、直前の RTE で「ソフトで済ませた」とされたサイクルなら、
    /// 読み出しではフレームのデータ入力バッファの値を返す（書き込みでは値は使わない）。
    ///
    /// 68030 の実機は、バスエラーのフレームの SSW で DF が落ちていると、そのバスサイクルをやり直さずに
    /// 命令の続きを実行する。このエミュレータは命令を先頭からやり直すので、やり直した命令が同じ番地に
    /// アクセスしてバスエラーになるところを、1 命令のあいだだけ通す。
    #[cold]
    fn soft_done(&mut self, addr: u32, sz: u32, read: bool) -> Option<u32> {
        if self.skip030 != 1 || self.skip_read != read {
            return None;
        }
        let off = addr.wrapping_sub(self.skip_addr);
        if off >= self.skip_len || off + sz > self.skip_len {
            return None;
        }
        let sh = (self.skip_len - off - sz) * 8;
        Some((self.skip_dib >> sh) & if sz == 1 { 0xFF } else { 0xFFFF })
    }

    #[inline]
    fn rd32<B: Bus>(&mut self, bus: &mut B, addr: u32) -> R<u32> {
        let hi = self.rd16(bus, addr).map_err(|f| self.long_fault(f, addr))?;
        let lo = self.rd16(bus, addr.wrapping_add(2)).map_err(|f| self.long_fault(f, addr))?;
        Ok((hi << 16) | lo)
    }

    /// ロングワードのアクセスで起きたフォルト。68030 モードでは、フォルトアドレスと大きさを
    /// ロングワード全体のものにする（68000 モードでは何も変えない）。
    #[cold]
    fn long_fault(&self, mut f: Fault, addr: u32) -> Fault {
        // MMU のフォルトは、変換できなかった番地そのものを返す（ページをまたぐロングワードで、
        // 後ろ半分のページだけが無いときに、OS が正しいページを用意できるように）。
        if self.is030 && !self.mmu_flt {
            f.addr = addr;
            f.sz = 4;
        } else if self.mmu_flt && f.addr == addr {
            f.sz = 4;
        }
        f
    }

    #[inline]
    fn rd<B: Bus>(&mut self, bus: &mut B, addr: u32, sz: u32) -> R<u32> {
        match sz {
            1 => self.rd8(bus, addr),
            2 => self.rd16(bus, addr),
            _ => self.rd32(bus, addr),
        }
    }

    #[inline]
    fn wr8<B: Bus>(&mut self, bus: &mut B, addr: u32, v: u32) -> R<()> {
        self.cyc += 4;
        let pa = if self.mmu.on { self.xl::<B, 2>(bus, addr, 1)? } else { addr };
        let pa = pa & self.amask();
        let r = if self.sr & SR_S == 0 && bus.user_denied(pa) { Err(BusError) } else { bus.write8(pa, v as u8) };
        match r {
            Ok(()) => Ok(()),
            Err(_) if self.soft_done(addr, 1, false).is_some() => Ok(()),
            Err(_) => Err(Fault { addr, read: false, prog: false, bus: true, sz: 1 }),
        }
    }

    #[inline]
    fn wr16<B: Bus>(&mut self, bus: &mut B, addr: u32, v: u32) -> R<()> {
        if addr & 1 != 0 {
            if self.is030 {
                self.wr8(bus, addr, (v >> 8) & 0xFF)?;
                return self.wr8(bus, addr.wrapping_add(1), v & 0xFF);
            }
            return Err(Fault { addr, read: false, prog: false, bus: false, sz: 2 });
        }
        self.cyc += 4;
        let pa = if self.mmu.on { self.xl::<B, 2>(bus, addr, 2)? } else { addr };
        let pa = pa & self.amask();
        let r = if self.sr & SR_S == 0 && bus.user_denied(pa) { Err(BusError) } else { bus.write16(pa, v as u16) };
        match r {
            Ok(()) => Ok(()),
            Err(_) if self.soft_done(addr, 2, false).is_some() => Ok(()),
            Err(_) => Err(Fault { addr, read: false, prog: false, bus: true, sz: 2 }),
        }
    }

    #[inline]
    fn wr32<B: Bus>(&mut self, bus: &mut B, addr: u32, v: u32) -> R<()> {
        self.wr16(bus, addr, v >> 16).map_err(|f| self.long_fault(f, addr))?;
        self.wr16(bus, addr.wrapping_add(2), v & 0xFFFF).map_err(|f| self.long_fault(f, addr))
    }

    #[inline]
    fn wr<B: Bus>(&mut self, bus: &mut B, addr: u32, sz: u32, v: u32) -> R<()> {
        match sz {
            1 => self.wr8(bus, addr, v),
            2 => self.wr16(bus, addr, v),
            _ => self.wr32(bus, addr, v),
        }
    }

    #[inline]
    fn fetch16<B: Bus>(&mut self, bus: &mut B) -> R<u32> {
        let addr = self.pc;
        if addr & 1 != 0 {
            return Err(Fault { addr, read: true, prog: true, bus: false, sz: 2 });
        }
        self.cyc += 4;
        let pa = if self.mmu.on { self.xl::<B, 0>(bus, addr, 2)? } else { addr };
        let pa = pa & self.amask();
        let r = if self.sr & SR_S == 0 && bus.user_denied(pa) { Err(BusError) } else { bus.read16(pa) };
        match r {
            Ok(v) => {
                self.pc = addr.wrapping_add(2);
                Ok(v as u32)
            }
            Err(_) => Err(Fault { addr, read: true, prog: true, bus: true, sz: 2 }),
        }
    }

    #[inline]
    fn fetch32<B: Bus>(&mut self, bus: &mut B) -> R<u32> {
        let hi = self.fetch16(bus)?;
        let lo = self.fetch16(bus)?;
        Ok((hi << 16) | lo)
    }

    #[inline]
    fn fetch_imm<B: Bus>(&mut self, bus: &mut B, sz: u32) -> R<u32> {
        match sz {
            1 => Ok(self.fetch16(bus)? & 0xFF),
            2 => self.fetch16(bus),
            _ => self.fetch32(bus),
        }
    }

    /// -(An) の読み出し。ロングは下位ワードから読み、An を 2 ずつ減らす（ADDX/SUBX）。
    fn rd_predec<B: Bus>(&mut self, bus: &mut B, reg: usize, sz: u32) -> R<u32> {
        if sz == 4 {
            self.a[reg] = self.a[reg].wrapping_sub(2);
            let lo = self.rd16(bus, self.a[reg])?;
            self.a[reg] = self.a[reg].wrapping_sub(2);
            let hi = self.rd16(bus, self.a[reg])?;
            Ok((hi << 16) | lo)
        } else {
            self.a[reg] = self.a[reg].wrapping_sub(inc(sz, reg));
            self.rd(bus, self.a[reg], sz)
        }
    }

    #[inline]
    fn push16<B: Bus>(&mut self, bus: &mut B, v: u32) -> R<()> {
        self.a[7] = self.a[7].wrapping_sub(2);
        self.wr16(bus, self.a[7], v)
    }

    #[inline]
    fn push32<B: Bus>(&mut self, bus: &mut B, v: u32) -> R<()> {
        self.a[7] = self.a[7].wrapping_sub(4);
        self.wr32(bus, self.a[7], v)
    }

    #[inline]
    fn pop16<B: Bus>(&mut self, bus: &mut B) -> R<u32> {
        let v = self.rd16(bus, self.a[7])?;
        self.a[7] = self.a[7].wrapping_add(2);
        Ok(v)
    }

    #[inline]
    fn pop32<B: Bus>(&mut self, bus: &mut B) -> R<u32> {
        let v = self.rd32(bus, self.a[7])?;
        self.a[7] = self.a[7].wrapping_add(4);
        Ok(v)
    }

    /// 分岐。飛び先が奇数ならその場でアドレスエラー（次の命令のプリフェッチで起きるため）。
    #[inline]
    fn jump(&mut self, target: u32) -> R<()> {
        self.pc = target;
        self.branched = true;
        if target & 1 != 0 {
            return Err(Fault { addr: target, read: true, prog: true, bus: false, sz: 2 });
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // 実効アドレス
    // ------------------------------------------------------------------

    fn index<B: Bus>(&mut self, bus: &mut B, base: u32) -> R<u32> {
        let ext = self.fetch16(bus)?;
        if self.is030 {
            return self.index030(bus, base, ext);
        }
        let r = ((ext >> 12) & 7) as usize;
        let mut idx = if ext & 0x8000 != 0 { self.a[r] } else { self.d[r] };
        if ext & 0x0800 == 0 {
            idx = idx as u16 as i16 as i32 as u32;
        }
        self.cyc += 2;
        Ok(base.wrapping_add(idx).wrapping_add(ext as u8 as i8 as i32 as u32))
    }

    /// メモリを指すモード（2〜7.3）のアドレスを求める。(An)+ と -(An) はレジスタを更新する。
    /// -(An) は 2 クロック、インデックス付きは 2 クロックの内部サイクルを加える。
    fn ea_addr<B: Bus>(&mut self, bus: &mut B, mode: u16, reg: usize, sz: u32) -> R<u32> {
        Ok(match mode {
            2 => self.a[reg],
            3 => {
                let v = self.a[reg];
                self.a[reg] = v.wrapping_add(inc(sz, reg));
                v
            }
            4 => {
                self.a[reg] = self.a[reg].wrapping_sub(inc(sz, reg));
                self.cyc += 2;
                self.a[reg]
            }
            5 => {
                let d = self.fetch16(bus)? as u16 as i16 as i32 as u32;
                self.a[reg].wrapping_add(d)
            }
            6 => self.index(bus, self.a[reg])?,
            _ => match reg {
                0 => self.fetch16(bus)? as u16 as i16 as i32 as u32,
                1 => self.fetch32(bus)?,
                2 => {
                    let base = self.pc;
                    let d = self.fetch16(bus)? as u16 as i16 as i32 as u32;
                    base.wrapping_add(d)
                }
                _ => {
                    let base = self.pc;
                    self.index(bus, base)?
                }
            },
        })
    }

    fn loc<B: Bus>(&mut self, bus: &mut B, mode: u16, reg: usize, sz: u32) -> R<Loc> {
        Ok(match mode {
            0 => Loc::D(reg),
            1 => Loc::A(reg),
            7 if reg == 4 => Loc::Imm(self.fetch_imm(bus, sz)?),
            _ => Loc::M(self.ea_addr(bus, mode, reg, sz)?),
        })
    }

    #[inline]
    fn load<B: Bus>(&mut self, bus: &mut B, loc: Loc, sz: u32) -> R<u32> {
        match loc {
            Loc::D(r) => Ok(self.d[r] & mask(sz)),
            Loc::A(r) => Ok(self.a[r] & mask(sz)),
            Loc::Imm(v) => Ok(v),
            Loc::M(a) => self.rd(bus, a, sz),
        }
    }

    #[inline]
    fn store<B: Bus>(&mut self, bus: &mut B, loc: Loc, sz: u32, v: u32) -> R<()> {
        match loc {
            Loc::D(r) => {
                self.set_d(r, sz, v);
                Ok(())
            }
            Loc::A(r) => {
                self.a[r] = v;
                Ok(())
            }
            Loc::M(a) => self.wr(bus, a, sz, v),
            Loc::Imm(_) => Ok(()),
        }
    }

    #[inline]
    fn set_d(&mut self, r: usize, sz: u32, v: u32) {
        let m = mask(sz);
        self.d[r] = (self.d[r] & !m) | (v & m);
    }

    // ------------------------------------------------------------------
    // 例外
    // ------------------------------------------------------------------

    /// グループ 1・2 の例外。6 バイトのフレームを積んでベクタへ飛ぶ。
    fn exception<B: Bus>(&mut self, bus: &mut B, vector: u32, ret_pc: u32) -> R<()> {
        if vector < 16 {
            self.exc_counts[vector as usize] += 1;
        }
        if self.exc_log_on && matches!(vector, 4..=7 | 10 | 14) && self.exc_log.len() < 4096 {
            self.exc_log.push((self.dbg_frame, vector, self.op_pc, 0));
        }
        if vector == self.hist_stop && vector != 0 {
            self.hist_frozen = true;
        }
        if self.is030 {
            return self.exception030(bus, vector, ret_pc);
        }
        let old = self.sr;
        self.in_exception = true;
        self.set_sr((old | SR_S) & !SR_T);
        self.push32(bus, ret_pc)?;
        self.push16(bus, old as u32)?;
        let v = self.rd32(bus, vector * 4)?;
        self.jump(v)
    }

    fn illegal<B: Bus>(&mut self, bus: &mut B) -> R<()> {
        self.no_trace = true;
        let pc = self.op_pc;
        self.exception(bus, 4, pc)?;
        self.cyc += 10;
        Ok(())
    }

    fn privilege<B: Bus>(&mut self, bus: &mut B) -> R<()> {
        self.no_trace = true;
        let pc = self.op_pc;
        self.exception(bus, 8, pc)?;
        self.cyc += 10;
        Ok(())
    }

    fn interrupt<B: Bus>(&mut self, bus: &mut B, level: u8) {
        self.stopped = false;
        self.in_exception = true;
        self.fault_pc = None;
        let old = self.sr;
        self.set_sr((old & !(SR_T | 0x0700)) | SR_S | ((level as u16) << 8));
        let vector = match bus.irq_ack(level) {
            IrqAck::Vector(v) => v as u32,
            IrqAck::Auto => 24 + level as u32,
            IrqAck::Spurious => 24,
        };
        let pc = self.pc;
        let r = (|| -> R<()> {
            self.push32(bus, pc)?;
            self.push16(bus, old as u32)?;
            let v = self.rd32(bus, vector * 4)?;
            self.jump(v)
        })();
        match r {
            Ok(()) => self.cyc += 24,
            Err(f) => self.group0(bus, f),
        }
    }

    /// 68000 がバスエラー・アドレスエラーで積む PC。命令の先頭ではなく、そこから 2〜10 バイト先になる。
    /// どこまで進んでいるかは命令の形で決まる（SingleStepTests/m68000 = MAME のマイクロコード版に合わせた）。
    /// 受け側が「8 バイト捨てて rte」で次へ進むソフトは、これが命令の先頭だと同じ命令をくり返して止まる。
    fn group0_pc(&self, read: bool, odd_jump: bool) -> u32 {
        // アクセスする時点で PC が進んでいる分
        fn ahead(mode: u16, reg: u16, long: bool) -> u32 {
            match (mode, reg) {
                (4, _) if !long => 2,
                (7, 0) => 2,
                (7, 1) => 4,
                _ => 0,
            }
        }
        // 拡張ワードの長さ
        fn ext(mode: u16, reg: u16, long: bool) -> u32 {
            match (mode, reg) {
                (5, _) | (6, _) | (7, 0) | (7, 2) | (7, 3) => 2,
                (7, 1) => 4,
                (7, 4) => if long { 4 } else { 2 },
                _ => 0,
            }
        }
        let op = self.ir;
        let (mode, reg) = ((op >> 3) & 7, op & 7);
        let base = self.op_pc.wrapping_add(2);
        let off = if odd_jump {
            match op {
                // BSR は飛び先（奇数）、DBcc は変位の次
                _ if op & 0xFF00 == 0x6100 => return self.pc,
                _ if op & 0xF0F8 == 0x50C8 => 2,
                _ if op & 0xFFC0 == 0x4E80 => match (mode, reg) {
                    (2, _) => 0,
                    (7, 1) => 4,
                    _ => 2,
                },
                _ => 0,
            }
        } else {
            match op >> 12 {
                0 if op & 0x0138 == 0x0108 => 2, // MOVEP
                0 => {
                    let long = op & 0xC0 == 0x80;
                    let imm = if op & 0x0100 != 0 { 0 } else if long && op & 0x0F00 != 0x0800 { 4 } else { 2 };
                    imm + ahead(mode, reg, long && op & 0x0F00 != 0x0800 && op & 0x0100 == 0)
                }
                1..=3 => {
                    let long = op >> 12 == 2;
                    if read {
                        ahead(mode, reg, long)
                    } else {
                        // メモリから (xxx).L へは、最後のプリフェッチの前に書く
                        let to_absl = (op >> 6) & 7 == 7 && (op >> 9) & 7 == 1;
                        let from_mem = mode >= 2 && !(mode == 7 && reg == 4);
                        ext(mode, reg, long) + if to_absl && !from_mem { 4 } else { 2 }
                    }
                }
                4 if op & 0xFB80 == 0x4880 && mode >= 2 => 4 + ext(mode, reg, false), // MOVEM
                4 if op & 0xFFF8 == 0x4E58 => 2,                                      // UNLK
                4 if (0x4E50..0x4E80).contains(&op) => 0,
                4 => ahead(mode, reg, op & 0x01C0 == 0x0080),
                // ADDX・SUBX・ABCD・SBCD・CMPM のメモリどうし
                8 | 9 | 0xC | 0xD if op & 0x0138 == 0x0108 && op & 0xC0 != 0xC0 => 2,
                0xB if op & 0x0138 == 0x0108 && op & 0xC0 != 0xC0 => 2,
                9 | 0xB | 0xD => ahead(mode, reg, op & 0xC0 == 0x80 || op & 0x01C0 == 0x01C0),
                5 | 8 | 0xC => ahead(mode, reg, op & 0xC0 == 0x80),
                0xE => ahead(mode, reg, false),
                _ => 0,
            }
        };
        base.wrapping_add(off)
    }

    /// バスエラー（ベクタ 2）・アドレスエラー（ベクタ 3）。14 バイトのフレームを積む。
    fn group0<B: Bus>(&mut self, bus: &mut B, f: Fault) {
        let old = self.sr;
        self.set_sr((old | SR_S) & !SR_T);
        let fc: u16 = (if old & SR_S != 0 { 4 } else { 0 }) | (if f.prog { 2 } else { 1 });
        let mut status = (self.ir & 0xFFE0) | fc;
        if f.read {
            status |= 0x10;
        }
        if self.in_exception {
            status |= 0x08;
        }
        // 奇数番地への分岐は、飛び先のプリフェッチで起きる。
        let odd_jump = f.prog && !f.bus;
        if odd_jump {
            status |= 0x08;
        }
        let pc = if f.prog && f.bus {
            self.pc
        } else if self.in_exception {
            self.pc.wrapping_sub(2)
        } else {
            self.group0_pc(f.read, odd_jump)
        };
        let vector = if f.bus { 2 } else { 3 };
        self.exc_counts[vector as usize] += 1;
        if self.exc_log_on && self.exc_log.len() < 4096 {
            self.exc_log.push((self.dbg_frame, vector, self.op_pc, f.addr));
        }
        if vector == self.hist_stop {
            self.hist_frozen = true;
        }
        let ir = self.ir as u32;
        let r = (|| -> R<()> {
            self.push32(bus, pc)?;
            self.push16(bus, old as u32)?;
            self.push16(bus, ir)?;
            self.push32(bus, f.addr)?;
            self.push16(bus, status as u32)?;
            let v = self.rd32(bus, vector * 4)?;
            self.pc = v;
            if v & 1 != 0 {
                return Err(Fault { addr: v, read: true, prog: true, bus: false, sz: 2 });
            }
            Ok(())
        })();
        if r.is_err() {
            self.halted = true;
        }
        self.cyc += if odd_jump { 6 } else { 10 };
    }

    // ------------------------------------------------------------------
    // 演算
    // ------------------------------------------------------------------

    #[inline]
    fn logic_flags(&mut self, r: u32, sz: u32) {
        let r = r & mask(sz);
        let mut f = self.sr & !(N | Z | V | C);
        if r & msb(sz) != 0 {
            f |= N;
        }
        if r == 0 {
            f |= Z;
        }
        self.sr = f;
    }

    /// d + s (+x)。XNZVC を更新。`keep_z` は ADDX 用（結果が 0 でないときだけ Z を落とす）。
    fn add(&mut self, s: u32, d: u32, sz: u32, x: u32, keep_z: bool) -> u32 {
        let m = mask(sz);
        let hb = msb(sz);
        let r = d.wrapping_add(s).wrapping_add(x) & m;
        let c = ((s & d) | (!r & (s | d))) & hb != 0;
        let v = ((s ^ r) & (d ^ r)) & hb != 0;
        let mut f = self.sr & !(X | N | V | C);
        if !keep_z {
            f &= !Z;
            if r == 0 {
                f |= Z;
            }
        } else if r != 0 {
            f &= !Z;
        }
        if c {
            f |= X | C;
        }
        if v {
            f |= V;
        }
        if r & hb != 0 {
            f |= N;
        }
        self.sr = f;
        r
    }

    /// d - s (-x)。`set_x` が偽なら X は変えない（CMP 用）。
    fn sub(&mut self, s: u32, d: u32, sz: u32, x: u32, keep_z: bool, set_x: bool) -> u32 {
        let m = mask(sz);
        let hb = msb(sz);
        let r = d.wrapping_sub(s).wrapping_sub(x) & m;
        let c = ((s & !d) | (r & (s | !d))) & hb != 0;
        let v = ((s ^ d) & (r ^ d)) & hb != 0;
        let mut f = self.sr & !(N | V | C);
        if !keep_z {
            f &= !Z;
            if r == 0 {
                f |= Z;
            }
        } else if r != 0 {
            f &= !Z;
        }
        if set_x {
            f &= !X;
            if c {
                f |= X;
            }
        }
        if c {
            f |= C;
        }
        if v {
            f |= V;
        }
        if r & hb != 0 {
            f |= N;
        }
        self.sr = f;
        r
    }

    fn abcd(&mut self, s: u32, d: u32) -> u32 {
        let x = (self.sr & X != 0) as u32;
        let ss = (s + d + x) & 0xFF;
        let bc = ((s & d) | (!ss & s) | (!ss & d)) & 0x88;
        let dc = (((ss + 0x66) ^ ss) & 0x110) >> 1;
        let corf = (bc | dc) - ((bc | dc) >> 2);
        let rr = (ss + corf) & 0xFF;
        let c = (bc | (ss & !rr)) & 0x80 != 0;
        let v = (!ss & rr) & 0x80 != 0;
        self.flag(X, c);
        self.flag(C, c);
        self.flag(V, v);
        if rr != 0 {
            self.sr &= !Z;
        }
        self.flag(N, rr & 0x80 != 0);
        rr
    }

    fn sbcd(&mut self, s: u32, d: u32) -> u32 {
        let x = (self.sr & X != 0) as u32;
        let dd = d.wrapping_sub(s).wrapping_sub(x) & 0xFF;
        let bc = ((!d & s) | (dd & !d) | (dd & s)) & 0x88;
        let corf = bc - (bc >> 2);
        let rr = dd.wrapping_sub(corf) & 0xFF;
        let c = (bc | (!dd & rr)) & 0x80 != 0;
        let v = (dd & !rr) & 0x80 != 0;
        self.flag(X, c);
        self.flag(C, c);
        self.flag(V, v);
        if rr != 0 {
            self.sr &= !Z;
        }
        self.flag(N, rr & 0x80 != 0);
        rr
    }

    /// シフト・ローテート。ty: 0=AS 1=LS 2=ROX 3=RO。
    fn shift(&mut self, ty: u16, left: bool, v: u32, n: u32, sz: u32) -> u32 {
        let m = mask(sz);
        let hb = msb(sz);
        let mut v = v & m;
        let mut c = false;
        let mut vf = false;
        let mut x = self.sr & X != 0;
        match (ty, left) {
            (0, true) => {
                for _ in 0..n {
                    c = v & hb != 0;
                    let nv = (v << 1) & m;
                    if (nv ^ v) & hb != 0 {
                        vf = true;
                    }
                    v = nv;
                    x = c;
                }
            }
            (0, false) => {
                for _ in 0..n {
                    c = v & 1 != 0;
                    v = (v >> 1) | (v & hb);
                    x = c;
                }
            }
            (1, true) => {
                for _ in 0..n {
                    c = v & hb != 0;
                    v = (v << 1) & m;
                    x = c;
                }
            }
            (1, false) => {
                for _ in 0..n {
                    c = v & 1 != 0;
                    v >>= 1;
                    x = c;
                }
            }
            (2, true) => {
                for _ in 0..n {
                    let nc = v & hb != 0;
                    v = ((v << 1) | x as u32) & m;
                    x = nc;
                }
                c = x;
            }
            (2, false) => {
                for _ in 0..n {
                    let nc = v & 1 != 0;
                    v = (v >> 1) | if x { hb } else { 0 };
                    x = nc;
                }
                c = x;
            }
            (_, true) => {
                for _ in 0..n {
                    c = v & hb != 0;
                    v = ((v << 1) | c as u32) & m;
                }
            }
            (_, false) => {
                for _ in 0..n {
                    c = v & 1 != 0;
                    v = (v >> 1) | if c { hb } else { 0 };
                }
            }
        }
        let mut f = self.sr & !(X | N | Z | V | C);
        if x {
            f |= X;
        }
        if c {
            f |= C;
        }
        if vf {
            f |= V;
        }
        if v & hb != 0 {
            f |= N;
        }
        if v == 0 {
            f |= Z;
        }
        self.sr = f;
        v
    }

    // ------------------------------------------------------------------
    // 命令の実行
    // ------------------------------------------------------------------

    fn exec<B: Bus>(&mut self, bus: &mut B) -> R<()> {
        let op = self.fetch16(bus)? as u16;
        self.ir = op;
        match op >> 12 {
            0x0 => self.op_group0(bus, op),
            0x1 => self.op_move(bus, op, 1),
            0x2 => self.op_move(bus, op, 4),
            0x3 => self.op_move(bus, op, 2),
            0x4 => self.op_group4(bus, op),
            0x5 => self.op_group5(bus, op),
            0x6 => self.op_branch(bus, op),
            0x7 => {
                if op & 0x0100 != 0 {
                    return self.illegal(bus);
                }
                let v = op as u8 as i8 as i32 as u32;
                self.d[((op >> 9) & 7) as usize] = v;
                self.logic_flags(v, 4);
                Ok(())
            }
            0x8 => self.op_group8(bus, op),
            0x9 => self.op_addsub(bus, op, false),
            0xA => {
                self.no_trace = true;
                let pc = self.op_pc;
                self.exception(bus, 10, pc)?;
                self.cyc += 10;
                Ok(())
            }
            0xB => self.op_groupb(bus, op),
            0xC => self.op_groupc(bus, op),
            0xD => self.op_addsub(bus, op, true),
            0xE => self.op_shift(bus, op),
            _ => {
                if self.is040() {
                    return self.op_fline040(bus, op);
                }
                if self.is030 {
                    return self.op_fline030(bus, op);
                }
                self.no_trace = true;
                let pc = self.op_pc;
                self.exception(bus, 11, pc)?;
                self.cyc += 10;
                Ok(())
            }
        }
    }

    // ---- 0000: ビット操作・MOVEP・イミディエイト ----

    fn op_group0<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        if self.is030 && self.g0_030(bus, op)? {
            return Ok(());
        }
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if op & 0x0100 != 0 {
            if mode == 1 {
                return self.op_movep(bus, op);
            }
            return self.op_bit(bus, op, false);
        }
        let kind = (op >> 9) & 7;
        if kind == 4 {
            return self.op_bit(bus, op, true);
        }
        let szc = (op >> 6) & 3;
        if kind == 7 || szc == 3 {
            return self.illegal(bus);
        }
        let sz = 1u32 << szc;
        if mode == 7 && reg == 4 {
            // ORI/ANDI/EORI to CCR/SR
            if !(kind == 0 || kind == 1 || kind == 5) || sz == 4 {
                return self.illegal(bus);
            }
            if sz == 2 && !self.supervisor() {
                return self.privilege(bus);
            }
            let imm = self.fetch16(bus)? as u16;
            let cur = self.sr;
            if sz == 1 {
                let i = imm & 0xFF;
                let v = match kind {
                    0 => cur | i,
                    1 => cur & (i | 0xFF00),
                    _ => cur ^ i,
                };
                self.set_ccr(v);
            } else {
                let v = match kind {
                    0 => cur | imm,
                    1 => cur & imm,
                    _ => cur ^ imm,
                };
                self.set_sr(v);
            }
            self.cyc += 12;
            return Ok(());
        }
        if ea_bit(mode, reg) & EA_DATA_ALT == 0 {
            return self.illegal(bus);
        }
        let imm = self.fetch_imm(bus, sz)?;
        let loc = self.loc(bus, mode, reg, sz)?;
        let dv = self.load(bus, loc, sz)?;
        let r = match kind {
            0 => {
                let r = dv | imm;
                self.logic_flags(r, sz);
                r
            }
            1 => {
                let r = dv & imm;
                self.logic_flags(r, sz);
                r
            }
            2 => self.sub(imm, dv, sz, 0, false, true),
            3 => self.add(imm, dv, sz, 0, false),
            5 => {
                let r = dv ^ imm;
                self.logic_flags(r, sz);
                r
            }
            _ => {
                self.sub(imm, dv, sz, 0, false, false);
                if mode == 0 && sz == 4 {
                    self.cyc += 2;
                }
                return Ok(());
            }
        };
        self.store(bus, loc, sz, r)?;
        if mode == 0 && sz == 4 {
            self.cyc += 4;
        }
        Ok(())
    }

    fn op_bit<B: Bus>(&mut self, bus: &mut B, op: u16, is_static: bool) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let ty = (op >> 6) & 3;
        let valid = if ty == 0 {
            if is_static {
                EA_DATA & !M_IMM
            } else {
                EA_DATA
            }
        } else {
            EA_DATA_ALT
        };
        if ea_bit(mode, reg) & valid == 0 {
            return self.illegal(bus);
        }
        let bit = if is_static {
            self.fetch16(bus)?
        } else {
            self.d[((op >> 9) & 7) as usize]
        };
        if mode == 0 {
            let b = bit & 31;
            let m = 1u32 << b;
            let v = self.d[reg];
            self.flag(Z, v & m == 0);
            match ty {
                0 => self.cyc += 2,
                1 => {
                    self.d[reg] = v ^ m;
                    self.cyc += if b > 15 { 4 } else { 2 };
                }
                2 => {
                    self.d[reg] = v & !m;
                    self.cyc += if b > 15 { 6 } else { 4 };
                }
                _ => {
                    self.d[reg] = v | m;
                    self.cyc += if b > 15 { 4 } else { 2 };
                }
            }
        } else {
            let loc = self.loc(bus, mode, reg, 1)?;
            let v = self.load(bus, loc, 1)?;
            let m = 1u32 << (bit & 7);
            self.flag(Z, v & m == 0);
            match ty {
                0 => {
                    if mode == 7 && reg == 4 {
                        self.cyc += 2;
                    }
                }
                1 => self.store(bus, loc, 1, v ^ m)?,
                2 => self.store(bus, loc, 1, v & !m)?,
                _ => self.store(bus, loc, 1, v | m)?,
            }
        }
        Ok(())
    }

    fn op_movep<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let reg = (op & 7) as usize;
        let dn = ((op >> 9) & 7) as usize;
        let disp = self.fetch16(bus)? as u16 as i16 as i32 as u32;
        let addr = self.a[reg].wrapping_add(disp);
        match (op >> 6) & 3 {
            0 => {
                let hi = self.rd8(bus, addr)?;
                let lo = self.rd8(bus, addr.wrapping_add(2))?;
                self.set_d(dn, 2, (hi << 8) | lo);
            }
            1 => {
                let mut v = 0;
                for i in 0..4 {
                    v = (v << 8) | self.rd8(bus, addr.wrapping_add(i * 2))?;
                }
                self.d[dn] = v;
            }
            2 => {
                let v = self.d[dn];
                self.wr8(bus, addr, (v >> 8) & 0xFF)?;
                self.wr8(bus, addr.wrapping_add(2), v & 0xFF)?;
            }
            _ => {
                let v = self.d[dn];
                for i in 0..4 {
                    self.wr8(bus, addr.wrapping_add(i * 2), (v >> (24 - i * 8)) & 0xFF)?;
                }
            }
        }
        Ok(())
    }

    // ---- MOVE / MOVEA ----

    fn op_move<B: Bus>(&mut self, bus: &mut B, op: u16, sz: u32) -> R<()> {
        let smode = (op >> 3) & 7;
        let sreg = (op & 7) as usize;
        let dmode = (op >> 6) & 7;
        let dreg = ((op >> 9) & 7) as usize;
        let sbit = ea_bit(smode, sreg);
        let dbit = ea_bit(dmode, dreg);
        if sbit == 0 || dbit & EA_ALT == 0 || (sz == 1 && (smode == 1 || dmode == 1)) {
            return self.illegal(bus);
        }
        let src = self.loc(bus, smode, sreg, sz)?;
        let v = self.load(bus, src, sz)?;
        match dmode {
            0 => {
                self.set_d(dreg, sz, v);
                self.logic_flags(v, sz);
            }
            1 => self.a[dreg] = sext(v, sz),
            _ => {
                if dmode == 3 {
                    // (An)+ は書き込みが済んでから増やす
                    let addr = self.a[dreg];
                    self.logic_flags(v, sz);
                    self.wr(bus, addr, sz, v)?;
                    self.a[dreg] = addr.wrapping_add(inc(sz, dreg));
                    return Ok(());
                }
                if dmode == 4 {
                    // -(An) は次の命令のプリフェッチが書き込みより先。ロングは下位ワードから書く。
                    self.logic_flags(v, sz);
                    self.fault_pc = Some(self.pc);
                    self.cyc += 4;
                    if sz == 4 {
                        let a = self.a[dreg].wrapping_sub(2);
                        self.a[dreg] = a;
                        self.wr16(bus, a, v & 0xFFFF)?;
                        let a = a.wrapping_sub(2);
                        self.a[dreg] = a;
                        self.wr16(bus, a, v >> 16)?;
                    } else {
                        let a = self.a[dreg].wrapping_sub(inc(sz, dreg));
                        self.a[dreg] = a;
                        self.wr(bus, a, sz, v)?;
                    }
                    self.cyc -= 4;
                    self.fault_pc = None;
                    return Ok(());
                }
                if dmode == 7 && dreg == 1 && smode >= 2 && !(smode == 7 && sreg == 4) {
                    // メモリから (xxx).L へ: アドレスの下位ワードを取った直後に書く（プリフェッチが 1 回少ない）
                    let addr = self.fetch32(bus)?;
                    self.logic_flags(v, sz);
                    self.fault_pc = Some(self.pc.wrapping_sub(4));
                    self.cyc -= 4;
                    self.wr(bus, addr, sz, v)?;
                    self.cyc += 4;
                    self.fault_pc = None;
                    return Ok(());
                }
                let addr = self.ea_addr(bus, dmode, dreg, sz)?;
                self.logic_flags(v, sz);
                self.wr(bus, addr, sz, v)?;
            }
        }
        Ok(())
    }

    // ---- 0100: その他 ----

    fn op_group4<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        if self.is030 && self.g4_030(bus, op)? {
            return Ok(());
        }
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let dn = ((op >> 9) & 7) as usize;
        let ebit = ea_bit(mode, reg);
        if op & 0x0100 != 0 {
            match (op >> 6) & 3 {
                2 => {
                    // CHK
                    if ebit & EA_DATA == 0 {
                        return self.illegal(bus);
                    }
                    let loc = self.loc(bus, mode, reg, 2)?;
                    let bound = self.load(bus, loc, 2)? as u16 as i16;
                    let v = self.d[dn] as u16 as i16;
                    // N 以外は未定義だが、実機は Z・V・C を落とす。例外にならないとき N は変わらない。
                    let old_n = self.sr & N;
                    self.sr &= !(N | Z | V | C);
                    if v > bound {
                        if v < 0 {
                            self.sr |= N;
                        }
                        let pc = self.pc;
                        self.exception(bus, 6, pc)?;
                        self.cyc += 14;
                    } else if v < 0 {
                        self.sr |= N;
                        let pc = self.pc;
                        self.exception(bus, 6, pc)?;
                        self.cyc += 16;
                    } else {
                        self.sr |= old_n;
                        self.cyc += 6;
                    }
                    return Ok(());
                }
                3 => {
                    // LEA
                    if ebit & EA_CTRL == 0 {
                        return self.illegal(bus);
                    }
                    let addr = self.ea_addr(bus, mode, reg, 4)?;
                    if mode == 6 || (mode == 7 && reg == 3) {
                        self.cyc += 2;
                    }
                    self.a[dn] = addr;
                    return Ok(());
                }
                _ => return self.illegal(bus),
            }
        }
        let szc = (op >> 6) & 3;
        let sz = 1u32 << szc;
        match (op >> 9) & 7 {
            0 => {
                if ebit & EA_DATA_ALT == 0 {
                    return self.illegal(bus);
                }
                if szc == 3 {
                    // MOVE from SR
                    if self.is030 && !self.supervisor() {
                        // 68010 以降は特権命令
                        return self.privilege(bus);
                    }
                    if mode == 0 {
                        self.set_d(reg, 2, self.sr as u32);
                        self.cyc += 2;
                    } else {
                        let addr = self.ea_addr(bus, mode, reg, 2)?;
                        if !self.is030 {
                            self.rd16(bus, addr)?;
                        }
                        self.wr16(bus, addr, self.sr as u32)?;
                    }
                    return Ok(());
                }
                // NEGX
                let loc = self.loc(bus, mode, reg, sz)?;
                let v = self.load(bus, loc, sz)?;
                let x = (self.sr & X != 0) as u32;
                let r = self.sub(v, 0, sz, x, true, true);
                self.store(bus, loc, sz, r)?;
                if mode == 0 && sz == 4 {
                    self.cyc += 2;
                }
                Ok(())
            }
            1 => {
                // CLR
                if szc == 3 || ebit & EA_DATA_ALT == 0 {
                    return self.illegal(bus);
                }
                let loc = self.loc(bus, mode, reg, sz)?;
                if !self.is030 {
                    // 68000 は書く前に読む
                    self.load(bus, loc, sz)?;
                }
                self.sr = (self.sr & !(N | V | C)) | Z;
                self.store(bus, loc, sz, 0)?;
                if mode == 0 && sz == 4 {
                    self.cyc += 2;
                }
                Ok(())
            }
            2 => {
                if szc == 3 {
                    // MOVE to CCR
                    if ebit & EA_DATA == 0 {
                        return self.illegal(bus);
                    }
                    let loc = self.loc(bus, mode, reg, 2)?;
                    let v = self.load(bus, loc, 2)?;
                    self.set_ccr(v as u16);
                    self.cyc += 8;
                    return Ok(());
                }
                // NEG
                if ebit & EA_DATA_ALT == 0 {
                    return self.illegal(bus);
                }
                let loc = self.loc(bus, mode, reg, sz)?;
                let v = self.load(bus, loc, sz)?;
                let r = self.sub(v, 0, sz, 0, false, true);
                self.store(bus, loc, sz, r)?;
                if mode == 0 && sz == 4 {
                    self.cyc += 2;
                }
                Ok(())
            }
            3 => {
                if szc == 3 {
                    // MOVE to SR
                    if ebit & EA_DATA == 0 {
                        return self.illegal(bus);
                    }
                    if !self.supervisor() {
                        return self.privilege(bus);
                    }
                    let loc = self.loc(bus, mode, reg, 2)?;
                    let v = self.load(bus, loc, 2)?;
                    self.set_sr(v as u16);
                    self.cyc += 8;
                    return Ok(());
                }
                // NOT
                if ebit & EA_DATA_ALT == 0 {
                    return self.illegal(bus);
                }
                let loc = self.loc(bus, mode, reg, sz)?;
                let v = self.load(bus, loc, sz)?;
                let r = !v & mask(sz);
                self.logic_flags(r, sz);
                self.store(bus, loc, sz, r)?;
                if mode == 0 && sz == 4 {
                    self.cyc += 2;
                }
                Ok(())
            }
            4 => match szc {
                0 => {
                    // NBCD
                    if ebit & EA_DATA_ALT == 0 {
                        return self.illegal(bus);
                    }
                    let loc = self.loc(bus, mode, reg, 1)?;
                    let v = self.load(bus, loc, 1)?;
                    let r = self.sbcd(v, 0);
                    self.store(bus, loc, 1, r)?;
                    if mode == 0 {
                        self.cyc += 2;
                    }
                    Ok(())
                }
                1 => {
                    if mode == 0 {
                        // SWAP
                        let v = self.d[reg].rotate_left(16);
                        self.d[reg] = v;
                        self.logic_flags(v, 4);
                        return Ok(());
                    }
                    // PEA
                    if ebit & EA_CTRL == 0 {
                        return self.illegal(bus);
                    }
                    let addr = self.ea_addr(bus, mode, reg, 4)?;
                    if mode == 6 || (mode == 7 && reg == 3) {
                        self.cyc += 2;
                    }
                    self.push32(bus, addr)
                }
                _ => {
                    let sz = if szc == 2 { 2 } else { 4 };
                    if mode == 0 {
                        // EXT
                        if sz == 2 {
                            let v = self.d[reg] as u8 as i8 as i16 as u16 as u32;
                            self.set_d(reg, 2, v);
                            self.logic_flags(v, 2);
                        } else {
                            let v = self.d[reg] as u16 as i16 as i32 as u32;
                            self.d[reg] = v;
                            self.logic_flags(v, 4);
                        }
                        return Ok(());
                    }
                    self.op_movem_to_mem(bus, op, sz)
                }
            },
            5 => {
                if szc == 3 {
                    if op == 0x4AFC {
                        return self.illegal(bus);
                    }
                    // TAS
                    if ebit & EA_DATA_ALT == 0 {
                        return self.illegal(bus);
                    }
                    if mode == 0 {
                        let v = self.d[reg] & 0xFF;
                        self.logic_flags(v, 1);
                        self.d[reg] |= 0x80;
                    } else {
                        let addr = self.ea_addr(bus, mode, reg, 1)?;
                        let v = self.rd8(bus, addr)?;
                        self.logic_flags(v, 1);
                        self.wr8(bus, addr, v | 0x80)?;
                        self.cyc += 2;
                    }
                    return Ok(());
                }
                // TST
                let valid = if !self.is030 {
                    EA_DATA_ALT
                } else if sz == 1 {
                    // 68020 以降は PC 相対と即値も可
                    EA_DATA
                } else {
                    EA_ALL
                };
                if ebit & valid == 0 {
                    return self.illegal(bus);
                }
                let loc = self.loc(bus, mode, reg, sz)?;
                let v = self.load(bus, loc, sz)?;
                self.logic_flags(v, sz);
                Ok(())
            }
            6 => {
                if szc < 2 {
                    return self.illegal(bus);
                }
                self.op_movem_to_reg(bus, op, if szc == 2 { 2 } else { 4 })
            }
            _ => self.op_misc(bus, op),
        }
    }

    fn op_movem_to_mem<B: Bus>(&mut self, bus: &mut B, op: u16, sz: u32) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & (EA_CTRL & !(M_PCD | M_PCX) | M_DEC) == 0 {
            return self.illegal(bus);
        }
        let list = self.fetch16(bus)?;
        if mode == 4 {
            let mut addr = self.a[reg];
            for i in 0..16 {
                if list & (1 << i) != 0 {
                    // ビット 0 が A7、ビット 15 が D0
                    let r = 15 - i;
                    let mut v = if r >= 8 { self.a[r - 8] } else { self.d[r] };
                    if self.is030 && r == 8 + reg {
                        // 68020 以降は、ベースレジスタ自身を積むとき、減らしたあとの値を書く
                        v = v.wrapping_sub(sz);
                    }
                    addr = addr.wrapping_sub(sz);
                    if sz == 2 {
                        self.wr16(bus, addr, v & 0xFFFF)?;
                    } else {
                        // -(An) のロングは下位ワードから書く
                        self.wr16(bus, addr.wrapping_add(2), v & 0xFFFF)?;
                        self.wr16(bus, addr, v >> 16)?;
                    }
                }
            }
            self.a[reg] = addr;
        } else {
            let mut addr = self.ea_addr(bus, mode, reg, sz)?;
            for i in 0..16 {
                if list & (1 << i) != 0 {
                    let v = if i >= 8 { self.a[i - 8] } else { self.d[i] };
                    self.wr(bus, addr, sz, v)?;
                    addr = addr.wrapping_add(sz);
                }
            }
        }
        Ok(())
    }

    fn op_movem_to_reg<B: Bus>(&mut self, bus: &mut B, op: u16, sz: u32) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        if ea_bit(mode, reg) & (EA_CTRL | M_INC) == 0 {
            return self.illegal(bus);
        }
        let list = self.fetch16(bus)?;
        let mut addr = if mode == 3 { self.a[reg] } else { self.ea_addr(bus, mode, reg, sz)? };
        for i in 0..16 {
            if list & (1 << i) != 0 {
                let v = match self.rd(bus, addr, sz) {
                    Ok(v) => sext(v, sz),
                    Err(f) => {
                        if mode == 3 && !f.bus {
                            // (An)+ でアドレスエラーになると、An は 2 進んだ状態で残る
                            self.a[reg] = addr.wrapping_add(2);
                        }
                        return Err(f);
                    }
                };
                if i >= 8 {
                    self.a[i - 8] = v;
                } else {
                    self.d[i] = v;
                }
                addr = addr.wrapping_add(sz);
            }
        }
        // 68000 の実機は最後にもう 1 ワード余分に読む
        if !self.is030 {
            self.rd16(bus, addr)?;
        }
        if mode == 3 {
            self.a[reg] = addr;
        }
        Ok(())
    }

    fn op_misc<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        if self.is030 {
            match op {
                0x4E73 => return self.op_rte030(bus),
                0x4E74 => return self.op_rtd(bus),
                0x4E7A | 0x4E7B => return self.op_movec(bus, op),
                _ => {}
            }
        }
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        match (op >> 6) & 3 {
            1 => match (op >> 3) & 7 {
                0 | 1 => {
                    // TRAP
                    let pc = self.pc;
                    self.exception(bus, 32 + (op & 15) as u32, pc)?;
                    self.cyc += 10;
                    Ok(())
                }
                2 => {
                    // LINK
                    let disp = self.fetch16(bus)? as u16 as i16 as i32 as u32;
                    let v = if reg == 7 { self.a[7].wrapping_sub(4) } else { self.a[reg] };
                    self.push32(bus, v)?;
                    self.a[reg] = self.a[7];
                    self.a[7] = self.a[7].wrapping_add(disp);
                    Ok(())
                }
                3 => {
                    // UNLK
                    self.a[7] = self.a[reg];
                    let v = self.rd32(bus, self.a[7])?;
                    self.a[7] = self.a[7].wrapping_add(4);
                    self.a[reg] = v;
                    Ok(())
                }
                4 => {
                    if !self.supervisor() {
                        return self.privilege(bus);
                    }
                    self.usp = self.a[reg];
                    Ok(())
                }
                5 => {
                    if !self.supervisor() {
                        return self.privilege(bus);
                    }
                    self.a[reg] = self.usp;
                    Ok(())
                }
                6 => match op & 7 {
                    0 => {
                        // RESET
                        if !self.supervisor() {
                            return self.privilege(bus);
                        }
                        bus.reset_out();
                        self.cyc += 128;
                        Ok(())
                    }
                    1 => Ok(()), // NOP
                    2 => {
                        // STOP
                        if !self.supervisor() {
                            return self.privilege(bus);
                        }
                        let v = self.fetch16(bus)?;
                        self.set_sr(v as u16);
                        self.stopped = true;
                        self.cyc -= 4;
                        Ok(())
                    }
                    3 => {
                        // RTE
                        if !self.supervisor() {
                            return self.privilege(bus);
                        }
                        let sr = self.pop16(bus)?;
                        let pc = self.pop32(bus)?;
                        self.set_sr(sr as u16);
                        self.cyc += 4;
                        self.jump(pc)
                    }
                    5 => {
                        // RTS
                        let pc = self.pop32(bus)?;
                        self.cyc += 4;
                        self.jump(pc)
                    }
                    6 => {
                        // TRAPV
                        if self.sr & V != 0 {
                            let pc = self.pc;
                            self.exception(bus, 7, pc)?;
                            self.cyc += 10;
                        }
                        Ok(())
                    }
                    7 => {
                        // RTR
                        let ccr = self.pop16(bus)?;
                        let pc = self.pop32(bus)?;
                        self.set_ccr(ccr as u16);
                        self.cyc += 4;
                        self.jump(pc)
                    }
                    _ => self.illegal(bus),
                },
                _ => self.illegal(bus),
            },
            2 | 3 => {
                // JSR / JMP
                if ea_bit(mode, reg) & EA_CTRL == 0 {
                    return self.illegal(bus);
                }
                let addr = self.ea_addr(bus, mode, reg, 4)?;
                self.cyc += match (mode, reg) {
                    (2, _) => 4,
                    (6, _) | (7, 3) => 4,
                    (7, 1) => 0,
                    _ => 2,
                };
                if (op >> 6) & 3 == 2 {
                    // 飛び先のプリフェッチが先なので、奇数番地なら戻り番地を積む前に例外になる
                    let ret = self.pc;
                    self.jump(addr)?;
                    self.push32(bus, ret)?;
                    return Ok(());
                }
                self.jump(addr)
            }
            _ => self.illegal(bus),
        }
    }

    // ---- 0101: ADDQ / SUBQ / Scc / DBcc ----

    fn op_group5<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let szc = (op >> 6) & 3;
        if szc == 3 {
            let cc = (op >> 8) & 15;
            if mode == 1 {
                // DBcc
                let base = self.pc;
                let disp = self.fetch16(bus)? as u16 as i16 as i32 as u32;
                if self.cond(cc) {
                    self.cyc += 4;
                    return Ok(());
                }
                let cnt = (self.d[reg] as u16).wrapping_sub(1);
                self.set_d(reg, 2, cnt as u32);
                if cnt != 0xFFFF {
                    self.cyc += 2;
                    bus.dbcc_taken(disp == 0xFFFF_FFFE);
                    return self.jump(base.wrapping_add(disp));
                }
                self.cyc += 6;
                return Ok(());
            }
            // Scc
            if ea_bit(mode, reg) & EA_DATA_ALT == 0 {
                if self.is030 && mode == 7 && (2..=4).contains(&reg) {
                    return self.op_trapcc(bus, op);
                }
                return self.illegal(bus);
            }
            let t = self.cond(cc);
            if mode == 0 {
                self.set_d(reg, 1, if t { 0xFF } else { 0 });
                if t {
                    self.cyc += 2;
                }
            } else {
                let addr = self.ea_addr(bus, mode, reg, 1)?;
                if !self.is030 {
                    self.rd8(bus, addr)?;
                }
                self.wr8(bus, addr, if t { 0xFF } else { 0 })?;
            }
            return Ok(());
        }
        let sz = 1u32 << szc;
        if ea_bit(mode, reg) & EA_ALT == 0 || (mode == 1 && sz == 1) {
            return self.illegal(bus);
        }
        let mut q = ((op >> 9) & 7) as u32;
        if q == 0 {
            q = 8;
        }
        let is_sub = op & 0x0100 != 0;
        if mode == 1 {
            self.a[reg] = if is_sub { self.a[reg].wrapping_sub(q) } else { self.a[reg].wrapping_add(q) };
            self.cyc += 4;
            return Ok(());
        }
        let loc = self.loc(bus, mode, reg, sz)?;
        let dv = self.load(bus, loc, sz)?;
        let r = if is_sub { self.sub(q, dv, sz, 0, false, true) } else { self.add(q, dv, sz, 0, false) };
        self.store(bus, loc, sz, r)?;
        if mode == 0 && sz == 4 {
            self.cyc += 4;
        }
        Ok(())
    }

    // ---- 0110: Bcc / BSR / BRA ----

    fn op_branch<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let cc = (op >> 8) & 15;
        let base = self.pc;
        let d8 = op as u8;
        if d8 == 0xFF && self.is030 {
            // 68020 以降: 32 ビットディスプレースメント
            return self.op_branch32(bus, op);
        }
        let word = d8 == 0;
        if cc == 1 {
            // BSR
            let disp = if word { self.fetch16(bus)? as u16 as i16 as i32 as u32 } else { d8 as i8 as i32 as u32 };
            let ret = self.pc;
            self.push32(bus, ret)?;
            self.cyc += if word { 2 } else { 6 };
            return self.jump(base.wrapping_add(disp));
        }
        if self.cond(cc) {
            let disp = if word { self.fetch16(bus)? as u16 as i16 as i32 as u32 } else { d8 as i8 as i32 as u32 };
            self.cyc += if word { 2 } else { 6 };
            self.jump(base.wrapping_add(disp))
        } else {
            if word {
                self.fetch16(bus)?;
            }
            self.cyc += 4;
            Ok(())
        }
    }

    // ---- 1000: OR / DIVU / DIVS / SBCD ----

    fn op_group8<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let dn = ((op >> 9) & 7) as usize;
        let opmode = (op >> 6) & 7;
        match opmode {
            3 | 7 => self.op_div(bus, op, opmode == 7),
            4 if mode <= 1 => self.op_bcd(bus, op, false),
            _ => {
                if opmode >= 4 && mode <= 1 {
                    if self.is030 {
                        // PACK / UNPK
                        return self.op_pack(bus, op);
                    }
                    return self.illegal(bus);
                }
                self.op_logic(bus, mode, reg, dn, opmode, 0)
            }
        }
    }

    /// OR(0) / AND(1) の <ea>,Dn と Dn,<ea>。
    fn op_logic<B: Bus>(&mut self, bus: &mut B, mode: u16, reg: usize, dn: usize, opmode: u16, kind: u8) -> R<()> {
        let sz = 1u32 << (opmode & 3);
        let ebit = ea_bit(mode, reg);
        if opmode < 4 {
            if ebit & EA_DATA == 0 {
                return self.illegal(bus);
            }
            let loc = self.loc(bus, mode, reg, sz)?;
            let s = self.load(bus, loc, sz)?;
            let d = self.d[dn] & mask(sz);
            let r = if kind == 0 { d | s } else { d & s };
            self.logic_flags(r, sz);
            self.set_d(dn, sz, r);
            if sz == 4 {
                self.cyc += if mode == 0 || (mode == 7 && reg == 4) { 4 } else { 2 };
            }
        } else {
            if ebit & EA_MEM_ALT == 0 {
                return self.illegal(bus);
            }
            let loc = self.loc(bus, mode, reg, sz)?;
            let d = self.load(bus, loc, sz)?;
            let s = self.d[dn] & mask(sz);
            let r = if kind == 0 { d | s } else { d & s };
            self.logic_flags(r, sz);
            self.store(bus, loc, sz, r)?;
        }
        Ok(())
    }

    fn op_bcd<B: Bus>(&mut self, bus: &mut B, op: u16, is_add: bool) -> R<()> {
        let ry = (op & 7) as usize;
        let rx = ((op >> 9) & 7) as usize;
        if (op >> 3) & 7 == 0 {
            let s = self.d[ry] & 0xFF;
            let d = self.d[rx] & 0xFF;
            let r = if is_add { self.abcd(s, d) } else { self.sbcd(s, d) };
            self.set_d(rx, 1, r);
            self.cyc += 2;
        } else {
            self.a[ry] = self.a[ry].wrapping_sub(inc(1, ry));
            let s = self.rd8(bus, self.a[ry])?;
            self.a[rx] = self.a[rx].wrapping_sub(inc(1, rx));
            let d = self.rd8(bus, self.a[rx])?;
            let r = if is_add { self.abcd(s, d) } else { self.sbcd(s, d) };
            self.wr8(bus, self.a[rx], r)?;
            self.cyc += 2;
        }
        Ok(())
    }

    fn op_div<B: Bus>(&mut self, bus: &mut B, op: u16, signed: bool) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let dn = ((op >> 9) & 7) as usize;
        if ea_bit(mode, reg) & EA_DATA == 0 {
            return self.illegal(bus);
        }
        let loc = self.loc(bus, mode, reg, 2)?;
        let s = self.load(bus, loc, 2)?;
        if s == 0 {
            // ゼロ除算のときのフラグ（未定義）は実機の挙動に合わせる
            self.sr &= !(N | Z | V | C);
            if signed {
                self.sr |= Z;
            } else {
                if self.d[dn] & 0x8000_0000 != 0 {
                    self.sr |= N;
                }
                if self.d[dn] >> 16 == 0 {
                    self.sr |= Z;
                }
            }
            let pc = self.pc;
            self.exception(bus, 5, pc)?;
            self.cyc += 14;
            return Ok(());
        }
        let dv = self.d[dn];
        if !signed {
            self.cyc += divu_cycles(dv, s as u16) - 4;
            let q = dv / s;
            let r = dv % s;
            if q > 0xFFFF {
                self.sr = (self.sr & !(Z | C)) | V | N;
            } else {
                self.logic_flags(q, 2);
                self.d[dn] = (r << 16) | q;
            }
        } else {
            let dividend = dv as i32;
            let divisor = s as u16 as i16;
            self.cyc += divs_cycles(dividend, divisor) - 4;
            let q = (dividend as i64) / (divisor as i64);
            let r = (dividend as i64) % (divisor as i64);
            if q > 32767 || q < -32768 {
                self.sr = (self.sr & !(Z | C)) | V | N;
            } else {
                self.logic_flags(q as u32, 2);
                self.d[dn] = (((r as u32) & 0xFFFF) << 16) | ((q as u32) & 0xFFFF);
            }
        }
        Ok(())
    }

    // ---- 1001 / 1101: SUB / ADD ----

    fn op_addsub<B: Bus>(&mut self, bus: &mut B, op: u16, is_add: bool) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let dn = ((op >> 9) & 7) as usize;
        let opmode = (op >> 6) & 7;
        let ebit = ea_bit(mode, reg);
        match opmode {
            3 | 7 => {
                // ADDA / SUBA
                let sz = if opmode == 3 { 2 } else { 4 };
                if ebit == 0 {
                    return self.illegal(bus);
                }
                let loc = self.loc(bus, mode, reg, sz)?;
                let s = sext(self.load(bus, loc, sz)?, sz);
                self.a[dn] = if is_add { self.a[dn].wrapping_add(s) } else { self.a[dn].wrapping_sub(s) };
                self.cyc += if sz == 2 || mode <= 1 || (mode == 7 && reg == 4) { 4 } else { 2 };
            }
            0..=2 => {
                let sz = 1u32 << opmode;
                if ebit == 0 || (mode == 1 && sz == 1) {
                    return self.illegal(bus);
                }
                let loc = self.loc(bus, mode, reg, sz)?;
                let s = self.load(bus, loc, sz)?;
                let d = self.d[dn] & mask(sz);
                let r = if is_add { self.add(s, d, sz, 0, false) } else { self.sub(s, d, sz, 0, false, true) };
                self.set_d(dn, sz, r);
                if sz == 4 {
                    self.cyc += if mode <= 1 || (mode == 7 && reg == 4) { 4 } else { 2 };
                }
            }
            _ => {
                let sz = 1u32 << (opmode & 3);
                if mode <= 1 {
                    // ADDX / SUBX
                    let x = (self.sr & X != 0) as u32;
                    if mode == 0 {
                        let s = self.d[reg] & mask(sz);
                        let d = self.d[dn] & mask(sz);
                        let r = if is_add { self.add(s, d, sz, x, true) } else { self.sub(s, d, sz, x, true, true) };
                        self.set_d(dn, sz, r);
                        if sz == 4 {
                            self.cyc += 4;
                        }
                    } else {
                        self.cyc += 2;
                        let s = self.rd_predec(bus, reg, sz)?;
                        let d = self.rd_predec(bus, dn, sz)?;
                        let r = if is_add { self.add(s, d, sz, x, true) } else { self.sub(s, d, sz, x, true, true) };
                        self.wr(bus, self.a[dn], sz, r)?;
                    }
                    return Ok(());
                }
                if ebit & EA_MEM_ALT == 0 {
                    return self.illegal(bus);
                }
                let loc = self.loc(bus, mode, reg, sz)?;
                let d = self.load(bus, loc, sz)?;
                let s = self.d[dn] & mask(sz);
                let r = if is_add { self.add(s, d, sz, 0, false) } else { self.sub(s, d, sz, 0, false, true) };
                self.store(bus, loc, sz, r)?;
            }
        }
        Ok(())
    }

    // ---- 1011: CMP / CMPA / CMPM / EOR ----

    fn op_groupb<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let dn = ((op >> 9) & 7) as usize;
        let opmode = (op >> 6) & 7;
        let ebit = ea_bit(mode, reg);
        match opmode {
            3 | 7 => {
                let sz = if opmode == 3 { 2 } else { 4 };
                if ebit == 0 {
                    return self.illegal(bus);
                }
                let loc = self.loc(bus, mode, reg, sz)?;
                let s = sext(self.load(bus, loc, sz)?, sz);
                self.sub(s, self.a[dn], 4, 0, false, false);
                self.cyc += 2;
            }
            0..=2 => {
                let sz = 1u32 << opmode;
                if ebit == 0 || (mode == 1 && sz == 1) {
                    return self.illegal(bus);
                }
                let loc = self.loc(bus, mode, reg, sz)?;
                let s = self.load(bus, loc, sz)?;
                let d = self.d[dn] & mask(sz);
                self.sub(s, d, sz, 0, false, false);
                if sz == 4 {
                    self.cyc += 2;
                }
            }
            _ => {
                let sz = 1u32 << (opmode & 3);
                if mode == 1 {
                    // CMPM (Ay)+,(Ax)+
                    let sa = self.a[reg];
                    self.a[reg] = sa.wrapping_add(inc(sz, reg));
                    let s = self.rd(bus, sa, sz)?;
                    let da = self.a[dn];
                    self.a[dn] = da.wrapping_add(inc(sz, dn));
                    let d = self.rd(bus, da, sz)?;
                    self.sub(s, d, sz, 0, false, false);
                    return Ok(());
                }
                // EOR
                if ebit & EA_DATA_ALT == 0 {
                    return self.illegal(bus);
                }
                let loc = self.loc(bus, mode, reg, sz)?;
                let d = self.load(bus, loc, sz)?;
                let r = d ^ (self.d[dn] & mask(sz));
                self.logic_flags(r, sz);
                self.store(bus, loc, sz, r)?;
                if mode == 0 && sz == 4 {
                    self.cyc += 4;
                }
            }
        }
        Ok(())
    }

    // ---- 1100: AND / MULU / MULS / ABCD / EXG ----

    fn op_groupc<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let mode = (op >> 3) & 7;
        let reg = (op & 7) as usize;
        let dn = ((op >> 9) & 7) as usize;
        let opmode = (op >> 6) & 7;
        match opmode {
            3 | 7 => {
                if ea_bit(mode, reg) & EA_DATA == 0 {
                    return self.illegal(bus);
                }
                let loc = self.loc(bus, mode, reg, 2)?;
                let s = self.load(bus, loc, 2)?;
                let d = self.d[dn] & 0xFFFF;
                let (r, n) = if opmode == 3 {
                    (d * s, s.count_ones())
                } else {
                    let r = ((d as u16 as i16 as i32) * (s as u16 as i16 as i32)) as u32;
                    let t = (s << 1) ^ s;
                    (r, (t & 0xFFFF).count_ones())
                };
                self.d[dn] = r;
                self.logic_flags(r, 4);
                self.cyc += 34 + 2 * n;
                Ok(())
            }
            4 if mode <= 1 => self.op_bcd(bus, op, true),
            5 if mode <= 1 => {
                if mode == 0 {
                    self.d.swap(dn, reg);
                } else {
                    self.a.swap(dn, reg);
                }
                self.cyc += 2;
                Ok(())
            }
            6 if mode <= 1 => {
                if mode == 0 {
                    return self.illegal(bus);
                }
                std::mem::swap(&mut self.d[dn], &mut self.a[reg]);
                self.cyc += 2;
                Ok(())
            }
            _ => self.op_logic(bus, mode, reg, dn, opmode, 1),
        }
    }

    // ---- 1110: シフト・ローテート ----

    fn op_shift<B: Bus>(&mut self, bus: &mut B, op: u16) -> R<()> {
        let szc = (op >> 6) & 3;
        let left = op & 0x0100 != 0;
        if szc == 3 {
            let mode = (op >> 3) & 7;
            let reg = (op & 7) as usize;
            if op & 0x0800 != 0 {
                if self.is030 {
                    return self.op_bitfield(bus, op);
                }
                return self.illegal(bus);
            }
            if ea_bit(mode, reg) & EA_MEM_ALT == 0 {
                return self.illegal(bus);
            }
            let ty = (op >> 9) & 3;
            let addr = self.ea_addr(bus, mode, reg, 2)?;
            let v = self.rd16(bus, addr)?;
            let r = self.shift(ty, left, v, 1, 2);
            return self.wr16(bus, addr, r);
        }
        let sz = 1u32 << szc;
        let reg = (op & 7) as usize;
        let ty = (op >> 3) & 3;
        let n = if op & 0x20 != 0 {
            self.d[((op >> 9) & 7) as usize] & 63
        } else {
            let q = ((op >> 9) & 7) as u32;
            if q == 0 {
                8
            } else {
                q
            }
        };
        let v = self.d[reg];
        let r = self.shift(ty, left, v, n, sz);
        self.set_d(reg, sz, r);
        self.cyc += if sz == 4 { 4 } else { 2 } + 2 * n;
        Ok(())
    }
}

/// DIVU の実行クロック数（Jorge Cwik の解析による）。
fn divu_cycles(dividend: u32, divisor: u16) -> u32 {
    if (dividend >> 16) >= divisor as u32 {
        return 10;
    }
    let mut mcycles = 38u32;
    let hdivisor = (divisor as u32) << 16;
    let mut dividend = dividend;
    for _ in 0..15 {
        let temp = dividend;
        dividend <<= 1;
        if (temp as i32) < 0 {
            dividend = dividend.wrapping_sub(hdivisor);
        } else {
            mcycles += 2;
            if dividend >= hdivisor {
                dividend = dividend.wrapping_sub(hdivisor);
                mcycles -= 1;
            }
        }
    }
    mcycles * 2
}

/// DIVS の実行クロック数（Jorge Cwik の解析による）。
fn divs_cycles(dividend: i32, divisor: i16) -> u32 {
    let mut mcycles = 6u32;
    if dividend < 0 {
        mcycles += 1;
    }
    let ad = (dividend as i64).unsigned_abs() as u32;
    let av = (divisor as i32).unsigned_abs();
    if (ad >> 16) >= av {
        return (mcycles + 2) * 2;
    }
    let mut aquot = ad / av;
    mcycles += 55;
    if divisor >= 0 {
        if dividend >= 0 {
            mcycles -= 1;
        } else {
            mcycles += 1;
        }
    }
    for _ in 0..15 {
        if (aquot as u16 as i16) >= 0 {
            mcycles += 1;
        }
        aquot <<= 1;
    }
    mcycles * 2
}
