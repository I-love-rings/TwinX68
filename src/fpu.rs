//! 数値演算プロセッサボード（CZ-6BP1 相当）。
//! MC68881 を、コプロセッサインターフェースレジスタ（CIR）を I/O ポートとして叩く形で使う。
//! 内部の演算は倍精度（f64）で行う。

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const RESP_DONE: u16 = 0x0802;
/// 条件評価の結果を返すヌル応答（bit0 が真偽）
const RESP_COND: u16 = 0x0800;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
enum Pending {
    None,
    /// <ea> → FPn の演算。オペランド待ち。
    Source { cmd: u16 },
    /// <ea> → 制御レジスタ
    CtrlIn { mask: u8 },
    /// FMOVEM <ea> → FPn
    MovemIn { list: u8, predec: bool },
    /// FSAVE のフレームを読ませている／FRESTORE のフレームを受け取っている
    Frame,
}

#[derive(Serialize, Deserialize)]
pub struct Fpu {
    pub enabled: bool,
    fp: [f64; 8],
    fpcr: u32,
    fpsr: u32,
    fpiar: u32,
    response: u16,
    pending: Pending,
    need: usize,
    inbuf: Vec<u8>,
    outbuf: VecDeque<u8>,
    reg_select: u16,
    latch: u16,
    hi: u8,
    restore: u16,
    #[serde(skip)]
    pub trace: bool,
    #[serde(skip)]
    pub log: Vec<String>,
}

fn ldexp(mut x: f64, mut n: i32) -> f64 {
    while n > 1000 {
        x *= 2f64.powi(1000);
        n -= 1000;
    }
    while n < -1000 {
        x *= 2f64.powi(-1000);
        n += 1000;
    }
    x * 2f64.powi(n)
}

/// 拡張精度（96 ビット）→ f64
fn from_ext(b: &[u8]) -> f64 {
    let se = u16::from_be_bytes([b[0], b[1]]);
    let mant = u64::from_be_bytes([b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11]]);
    let neg = se & 0x8000 != 0;
    let exp = (se & 0x7FFF) as i32;
    let v = if exp == 0x7FFF {
        if mant << 1 == 0 {
            f64::INFINITY
        } else {
            f64::NAN
        }
    } else if mant == 0 {
        0.0
    } else {
        ldexp(mant as f64, exp - 16383 - 63)
    };
    if neg {
        -v
    } else {
        v
    }
}

/// f64 → 拡張精度
fn to_ext(v: f64) -> [u8; 12] {
    let bits = v.to_bits();
    let neg = bits >> 63 != 0;
    let e = ((bits >> 52) & 0x7FF) as i32;
    let f = bits & 0x000F_FFFF_FFFF_FFFF;
    let (exp, mant): (u16, u64) = if e == 0x7FF {
        (0x7FFF, if f == 0 { 0 } else { 0xC000_0000_0000_0000 | (f << 11) })
    } else if e == 0 {
        if f == 0 {
            (0, 0)
        } else {
            // 非正規化数は正規化して入れる
            let sh = f.leading_zeros();
            ((16383 - 1022 - (sh as i32 - 11)) as u16, f << sh)
        }
    } else {
        ((e - 1023 + 16383) as u16, 0x8000_0000_0000_0000 | (f << 11))
    };
    let se = exp | if neg { 0x8000 } else { 0 };
    let mut o = [0u8; 12];
    o[0..2].copy_from_slice(&se.to_be_bytes());
    o[4..12].copy_from_slice(&mant.to_be_bytes());
    o
}

/// パック 10 進（96 ビット）→ f64
fn from_packed(b: &[u8]) -> f64 {
    let sm = b[0] & 0x80 != 0;
    let se = b[0] & 0x40 != 0;
    if b[0] & 0x30 == 0x30 && b[0] & 0x0F == 0x0F && b[1] == 0xFF {
        let z = b[4..12].iter().all(|&x| x == 0);
        let v = if z { f64::INFINITY } else { f64::NAN };
        return if sm { -v } else { v };
    }
    let exp = ((b[0] & 15) as i32) * 100 + ((b[1] >> 4) as i32) * 10 + (b[1] & 15) as i32;
    let mut s = String::new();
    if sm {
        s.push('-');
    }
    s.push((b'0' + (b[3] & 15).min(9)) as char);
    s.push('.');
    for &x in &b[4..12] {
        s.push((b'0' + (x >> 4).min(9)) as char);
        s.push((b'0' + (x & 15).min(9)) as char);
    }
    s.push('e');
    if se {
        s.push('-');
    }
    s.push_str(&exp.to_string());
    s.parse::<f64>().unwrap_or(0.0)
}

/// f64 → パック 10 進
fn to_packed(v: f64) -> [u8; 12] {
    let mut o = [0u8; 12];
    if v.is_nan() || v.is_infinite() {
        o[0] = 0x7F | if v.is_sign_negative() { 0x80 } else { 0 };
        o[1] = 0xFF;
        if v.is_nan() {
            o[4] = 0x40;
        }
        return o;
    }
    if v == 0.0 {
        if v.is_sign_negative() {
            o[0] = 0x80;
        }
        return o;
    }
    let s = format!("{:.16e}", v.abs());
    let (m, e) = s.split_once('e').unwrap();
    let e: i32 = e.parse().unwrap_or(0);
    let digits: Vec<u8> = m.bytes().filter(|c| c.is_ascii_digit()).map(|c| c - b'0').collect();
    if v < 0.0 {
        o[0] |= 0x80;
    }
    if e < 0 {
        o[0] |= 0x40;
    }
    let ea = e.unsigned_abs().min(999);
    o[0] |= (ea / 100) as u8;
    o[1] = (((ea / 10) % 10) as u8) << 4 | (ea % 10) as u8;
    o[3] = digits[0];
    for i in 0..16 {
        let d = digits.get(1 + i).copied().unwrap_or(0);
        if i & 1 == 0 {
            o[4 + i / 2] |= d << 4;
        } else {
            o[4 + i / 2] |= d;
        }
    }
    o
}

fn round_mode(v: f64, mode: u32) -> f64 {
    match mode & 3 {
        0 => {
            let r = v.round();
            // 最近接偶数への丸め
            if (v - v.trunc()).abs() == 0.5 {
                2.0 * (v / 2.0).round()
            } else {
                r
            }
        }
        1 => v.trunc(),
        2 => v.floor(),
        _ => v.ceil(),
    }
}

fn fmt_len(fmt: u16) -> usize {
    match fmt {
        0 | 1 => 4,
        2 | 3 => 12,
        4 => 2,
        5 => 8,
        _ => 1,
    }
}

impl Fpu {
    pub fn new(enabled: bool) -> Self {
        Fpu {
            enabled,
            fp: [f64::NAN; 8],
            fpcr: 0,
            fpsr: 0,
            fpiar: 0,
            response: RESP_DONE,
            pending: Pending::None,
            need: 0,
            inbuf: Vec::new(),
            outbuf: VecDeque::new(),
            reg_select: 0,
            latch: 0,
            hi: 0,
            restore: 0,
            trace: false,
            log: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.fp = [f64::NAN; 8];
        self.fpcr = 0;
        self.fpsr = 0;
        self.fpiar = 0;
        self.abort();
    }

    fn abort(&mut self) {
        self.response = RESP_DONE;
        self.pending = Pending::None;
        self.need = 0;
        self.inbuf.clear();
        self.outbuf.clear();
    }

    fn tr(&mut self, s: String) {
        if self.trace && self.log.len() < 4000 {
            self.log.push(s);
        }
    }

    // ---- ポート ----

    pub fn read(&mut self, addr: u32) -> u8 {
        let off = addr & 0x1F;
        match off {
            0x00 => {
                self.latch = self.response;
                if self.response & !1 == RESP_COND {
                    // 条件の結果を渡したら、待機中の応答に戻る
                    self.response = RESP_DONE;
                }
                let l = self.latch;
                self.tr(format!("FPU response -> {:04X}", l));
                (self.latch >> 8) as u8
            }
            0x04 => {
                // セーブ CIR。アイドル状態のフレーム（本体 24 バイト）を渡す。
                self.latch = 0x1F18;
                self.outbuf.clear();
                self.outbuf.extend(std::iter::repeat(0u8).take(0x18));
                self.pending = Pending::Frame;
                (self.latch >> 8) as u8
            }
            0x06 => {
                self.latch = self.restore;
                (self.latch >> 8) as u8
            }
            0x14 => {
                self.latch = self.reg_select;
                (self.latch >> 8) as u8
            }
            0x01 | 0x05 | 0x07 | 0x15 => self.latch as u8,
            0x10..=0x13 => {
                let v = self.outbuf.pop_front().unwrap_or(0);
                if self.outbuf.is_empty() {
                    self.response = RESP_DONE;
                    if self.pending == Pending::Frame {
                        self.pending = Pending::None;
                    }
                }
                v
            }
            _ => 0,
        }
    }

    pub fn write(&mut self, addr: u32, val: u8) {
        let off = addr & 0x1F;
        match off {
            0x02 | 0x06 | 0x0A | 0x0E => self.hi = val,
            0x03 => self.abort(),
            0x07 => {
                let w = ((self.hi as u16) << 8) | val as u16;
                self.restore = w;
                self.abort();
                if w == 0 {
                    self.reset();
                } else {
                    // フレーム本体が続く。中身は使わない。
                    self.pending = Pending::Frame;
                    self.need = (w & 0xFF) as usize;
                }
            }
            0x0B => {
                let w = ((self.hi as u16) << 8) | val as u16;
                self.command(w);
            }
            0x0F => {
                let w = ((self.hi as u16) << 8) | val as u16;
                let t = self.condition(w & 0x3F);
                // 条件の結果は、処理中でないヌル応答（$0800）の bit0 で返る。実機用のプログラムは
                // (応答 & $BFFE) == $0800 になるのを待つ（Oh!X 1992 年 9 月号 p.102 のリスト 2）。
                self.response = RESP_COND | t as u16;
                self.tr(format!("FPU cond {:02X} -> {}", w & 0x3F, t));
            }
            0x10..=0x13 => {
                if self.pending != Pending::None && self.need > 0 {
                    self.inbuf.push(val);
                    if self.inbuf.len() >= self.need {
                        self.operand_complete();
                    }
                }
            }
            _ => {}
        }
    }

    // ---- コマンド ----

    fn command(&mut self, w: u16) {
        self.tr(format!("FPU command {:04X}", w));
        self.inbuf.clear();
        self.outbuf.clear();
        self.pending = Pending::None;
        self.need = 0;
        let opclass = w >> 13;
        let rx = (w >> 10) & 7;
        let ry = ((w >> 7) & 7) as usize;
        match opclass {
            0 => {
                let src = self.fp[rx as usize];
                self.execute(w, src);
                self.response = RESP_DONE;
            }
            2 => {
                if rx == 7 {
                    // FMOVECR
                    let v = Self::constant(w & 0x7F);
                    self.fp[ry] = self.round_prec(v);
                    self.set_cc(self.fp[ry]);
                    self.response = RESP_DONE;
                } else {
                    let len = fmt_len(rx);
                    self.pending = Pending::Source { cmd: w };
                    self.need = len;
                    self.response = if len > 4 { 0x9600 } else { 0x9500 } | len as u16;
                }
            }
            3 => {
                let v = self.fp[ry];
                let mode = self.fpcr >> 4;
                let bytes: Vec<u8> = match rx {
                    0 => {
                        let r = round_mode(v, mode).clamp(-2147483648.0, 2147483647.0);
                        (if v.is_nan() { 0 } else { r as i32 }).to_be_bytes().to_vec()
                    }
                    1 => (v as f32).to_bits().to_be_bytes().to_vec(),
                    2 => to_ext(v).to_vec(),
                    3 | 7 => to_packed(v).to_vec(),
                    4 => {
                        let r = round_mode(v, mode).clamp(-32768.0, 32767.0);
                        (if v.is_nan() { 0 } else { r as i16 }).to_be_bytes().to_vec()
                    }
                    5 => v.to_bits().to_be_bytes().to_vec(),
                    _ => {
                        let r = round_mode(v, mode).clamp(-128.0, 127.0);
                        vec![(if v.is_nan() { 0 } else { r as i8 }) as u8]
                    }
                };
                let len = bytes.len() as u16;
                self.outbuf.extend(bytes);
                self.response = if len > 4 { 0xB200 } else { 0xB100 } | len;
            }
            4 => {
                let mask = rx as u8;
                let n = mask.count_ones() as usize;
                if n == 0 {
                    self.response = RESP_DONE;
                } else {
                    self.pending = Pending::CtrlIn { mask };
                    self.need = n * 4;
                    self.response = if n == 1 { 0x9704 } else { 0x9600 | (n * 4) as u16 };
                }
            }
            5 => {
                let mask = rx as u8;
                let n = mask.count_ones() as u16;
                if mask & 4 != 0 {
                    self.outbuf.extend(self.fpcr.to_be_bytes());
                }
                if mask & 2 != 0 {
                    self.outbuf.extend(self.fpsr.to_be_bytes());
                }
                if mask & 1 != 0 {
                    self.outbuf.extend(self.fpiar.to_be_bytes());
                }
                self.response = if n == 0 {
                    RESP_DONE
                } else if n == 1 {
                    0xB304
                } else {
                    0xB200 | n * 4
                };
            }
            6 | 7 => {
                // FMOVEM。レジスタリストは静的なものだけ扱う。
                let predec = (w >> 12) & 1 == 0;
                let list = (w & 0xFF) as u8;
                let n = list.count_ones() as usize;
                self.reg_select = (list as u16) << 8;
                if n == 0 {
                    self.response = RESP_DONE;
                } else if opclass == 6 {
                    self.pending = Pending::MovemIn { list, predec };
                    self.need = n * 12;
                    self.response = 0x810C;
                } else {
                    for bit in (0..8).rev() {
                        if list & (1 << bit) != 0 {
                            let r = if predec { bit } else { 7 - bit };
                            self.outbuf.extend(to_ext(self.fp[r]));
                        }
                    }
                    self.response = 0xA10C;
                }
            }
            _ => {
                // 不当なコマンド。F ライン例外を要求する。
                self.response = 0x1C0B;
            }
        }
    }

    fn operand_complete(&mut self) {
        let buf = std::mem::take(&mut self.inbuf);
        let p = std::mem::replace(&mut self.pending, Pending::None);
        self.need = 0;
        match p {
            Pending::Source { cmd } => {
                let fmt = (cmd >> 10) & 7;
                let src = match fmt {
                    0 => i32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as f64,
                    1 => f32::from_bits(u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]])) as f64,
                    2 => from_ext(&buf),
                    3 => from_packed(&buf),
                    4 => i16::from_be_bytes([buf[0], buf[1]]) as f64,
                    5 => f64::from_bits(u64::from_be_bytes([buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7]])),
                    _ => (buf[0] as i8) as f64,
                };
                self.execute(cmd, src);
            }
            Pending::CtrlIn { mask } => {
                let mut i = 0;
                let mut next = || {
                    let v = u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
                    i += 4;
                    v
                };
                if mask & 4 != 0 {
                    self.fpcr = next() & 0xFFF0;
                }
                if mask & 2 != 0 {
                    self.fpsr = next() & 0x0FFF_FFF8;
                }
                if mask & 1 != 0 {
                    self.fpiar = next();
                }
            }
            Pending::MovemIn { list, predec } => {
                let mut i = 0;
                for bit in (0..8).rev() {
                    if list & (1 << bit) != 0 {
                        let r = if predec { bit } else { 7 - bit };
                        self.fp[r] = from_ext(&buf[i..i + 12]);
                        i += 12;
                    }
                }
            }
            _ => {}
        }
        self.inbuf = buf;
        self.inbuf.clear();
        self.response = RESP_DONE;
    }

    fn constant(n: u16) -> f64 {
        match n {
            0x00 => std::f64::consts::PI,
            0x0B => std::f64::consts::LOG10_2,
            0x0C => std::f64::consts::E,
            0x0D => std::f64::consts::LOG2_E,
            0x0E => std::f64::consts::LOG10_E,
            0x0F => 0.0,
            0x30 => std::f64::consts::LN_2,
            0x31 => std::f64::consts::LN_10,
            0x32 => 1.0,
            0x33 => 10.0,
            0x34 => 1e2,
            0x35 => 1e4,
            0x36 => 1e8,
            0x37 => 1e16,
            0x38 => 1e32,
            0x39 => 1e64,
            0x3A => 1e128,
            0x3B => 1e256,
            0x3C..=0x3F => f64::INFINITY,
            _ => 0.0,
        }
    }

    fn round_prec(&self, v: f64) -> f64 {
        if (self.fpcr >> 6) & 3 == 1 {
            (v as f32) as f64
        } else {
            v
        }
    }

    fn set_cc(&mut self, v: f64) {
        let mut cc = 0u32;
        if v.is_nan() {
            cc |= 1 << 24;
        } else {
            if v.is_sign_negative() {
                cc |= 1 << 27;
            }
            if v == 0.0 {
                cc |= 1 << 26;
            }
            if v.is_infinite() {
                cc |= 1 << 25;
            }
        }
        self.fpsr = (self.fpsr & 0x00FF_FFFF) | cc;
    }

    fn set_quotient(&mut self, q: f64) {
        let n = (q.abs() % 128.0) as u32;
        let s = if q < 0.0 { 0x80 } else { 0 };
        self.fpsr = (self.fpsr & 0xFF00_FFFF) | ((s | n) << 16);
    }

    fn execute(&mut self, cmd: u16, src: f64) {
        let ry = ((cmd >> 7) & 7) as usize;
        let op = cmd & 0x7F;
        let dst = self.fp[ry];
        let mode = self.fpcr >> 4;
        let res: f64 = match op {
            0x00 => src,
            0x01 => round_mode(src, mode),
            0x02 => src.sinh(),
            0x03 => src.trunc(),
            0x04 => src.sqrt(),
            0x06 => src.ln_1p(),
            0x08 => src.exp_m1(),
            0x09 => src.tanh(),
            0x0A => src.atan(),
            0x0C => src.asin(),
            0x0D => src.atanh(),
            0x0E => src.sin(),
            0x0F => src.tan(),
            0x10 => src.exp(),
            0x11 => src.exp2(),
            0x12 => 10f64.powf(src),
            0x14 => src.ln(),
            0x15 => src.log10(),
            0x16 => src.log2(),
            0x18 => src.abs(),
            0x19 => src.cosh(),
            0x1A => -src,
            0x1C => src.acos(),
            0x1D => src.cos(),
            0x1E => {
                if src == 0.0 || src.is_nan() || src.is_infinite() {
                    if src.is_infinite() {
                        f64::NAN
                    } else {
                        src
                    }
                } else {
                    src.abs().log2().floor()
                }
            }
            0x1F => {
                if src == 0.0 || src.is_nan() {
                    src
                } else if src.is_infinite() {
                    f64::NAN
                } else {
                    let e = src.abs().log2().floor();
                    let m = src.abs() / 2f64.powf(e);
                    let m = if m >= 2.0 {
                        m / 2.0
                    } else if m < 1.0 {
                        m * 2.0
                    } else {
                        m
                    };
                    m.copysign(src)
                }
            }
            0x20 => dst / src,
            0x21 => {
                let q = (dst / src).trunc();
                self.set_quotient(q);
                dst % src
            }
            0x22 => dst + src,
            0x23 => dst * src,
            0x24 => ((dst as f32) / (src as f32)) as f64,
            0x25 => {
                let q = round_mode(dst / src, 0);
                self.set_quotient(q);
                if src.is_infinite() && dst.is_finite() {
                    dst
                } else {
                    dst - q * src
                }
            }
            0x26 => ldexp(dst, src.trunc().clamp(-70000.0, 70000.0) as i32),
            0x27 => ((dst as f32) * (src as f32)) as f64,
            0x28 => dst - src,
            0x30..=0x37 => {
                let c = (op & 7) as usize;
                self.fp[c] = self.round_prec(src.cos());
                src.sin()
            }
            0x38 => {
                // FCMP。結果は捨てて、条件コードだけ作る。
                let mut cc = 0u32;
                if dst.is_nan() || src.is_nan() {
                    cc |= 1 << 24;
                } else if dst == src {
                    cc |= 1 << 26;
                    if dst.is_sign_negative() {
                        cc |= 1 << 27;
                    }
                } else if dst < src {
                    cc |= 1 << 27;
                }
                self.fpsr = (self.fpsr & 0x00FF_FFFF) | cc;
                return;
            }
            0x3A => {
                self.set_cc(src);
                return;
            }
            _ => src,
        };
        let res = self.round_prec(res);
        self.fp[ry] = res;
        self.set_cc(res);
    }

    fn condition(&self, pred: u16) -> bool {
        let n = self.fpsr & (1 << 27) != 0;
        let z = self.fpsr & (1 << 26) != 0;
        let nan = self.fpsr & (1 << 24) != 0;
        match pred & 15 {
            0 => false,
            1 => z,
            2 => !(nan || z || n),
            3 => z || !(nan || n),
            4 => n && !(nan || z),
            5 => z || (n && !nan),
            6 => !(nan || z),
            7 => !nan,
            8 => nan,
            9 => nan || z,
            10 => nan || !(n || z),
            11 => nan || z || !n,
            12 => nan || (n && !z),
            13 => nan || z || n,
            14 => !z,
            _ => true,
        }
    }
}
