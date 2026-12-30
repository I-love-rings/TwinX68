//! YM2151（OPM）FM 音源。1 サンプル = マスタークロック 64 個分（4MHz なら 62.5kHz）。

use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

const TL_RES: usize = 256;
const TL_TAB_LEN: usize = 13 * 2 * TL_RES;
const SIN_LEN: usize = 1024;
const ENV_QUIET: u32 = (TL_TAB_LEN >> 3) as u32;
const MAX_ATT: i32 = 1023;

const EG_ATT: u8 = 4;
const EG_DEC: u8 = 3;
const EG_SUS: u8 = 2;
const EG_REL: u8 = 1;
const EG_OFF: u8 = 0;

#[rustfmt::skip]
const EG_INC: [u8; 19 * 8] = [
    0,1, 0,1, 0,1, 0,1,
    0,1, 0,1, 1,1, 0,1,
    0,1, 1,1, 0,1, 1,1,
    0,1, 1,1, 1,1, 1,1,
    1,1, 1,1, 1,1, 1,1,
    1,1, 1,2, 1,1, 1,2,
    1,2, 1,2, 1,2, 1,2,
    1,2, 2,2, 1,2, 2,2,
    2,2, 2,2, 2,2, 2,2,
    2,2, 2,4, 2,2, 2,4,
    2,4, 2,4, 2,4, 2,4,
    2,4, 4,4, 2,4, 4,4,
    4,4, 4,4, 4,4, 4,4,
    4,4, 4,8, 4,4, 4,8,
    4,8, 4,8, 4,8, 4,8,
    4,8, 8,8, 4,8, 8,8,
    8,8, 8,8, 8,8, 8,8,
    16,16,16,16,16,16,16,16,
    0,0, 0,0, 0,0, 0,0,
];

#[rustfmt::skip]
const DT1_TAB: [u8; 4 * 32] = [
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0, 0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
    0,0,0,0,1,1,1,1,1,1,1,1,2,2,2,2, 2,3,3,3,4,4,4,5,5,6,6,7,8,8,8,8,
    1,1,1,1,2,2,2,2,2,3,3,3,4,4,4,5, 5,6,6,7,8,8,9,10,11,12,13,14,16,16,16,16,
    2,2,2,2,2,3,3,3,4,4,4,5,5,6,6,7, 8,8,9,10,11,12,13,14,16,17,19,20,22,22,22,22,
];

const DT2_TAB: [u32; 4] = [0, 384, 500, 608];

/// レート番号（0〜127）から、EG カウンタのシフト量と増分表の行を引く
fn eg_params(rate: u32) -> (u8, u8) {
    if rate < 32 {
        return (0, 18);
    }
    let r = rate - 32;
    if r >= 60 {
        return (0, 16);
    }
    let hi = r >> 2;
    let lo = r & 3;
    if hi < 12 {
        ((11 - hi) as u8, lo as u8)
    } else {
        (0, (4 + (hi - 12) * 4 + lo) as u8)
    }
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Op {
    phase: u32,
    freq: u32,
    dt1: u8,
    dt2: u8,
    mul: u32,
    tl: u32,
    volume: i32,
    state: u8,
    key: u8,
    ar: u32,
    d1r: u32,
    d2r: u32,
    rr: u32,
    ks: u32,
    d1l: i32,
    sh_ar: u8,
    sel_ar: u8,
    sh_d1r: u8,
    sel_d1r: u8,
    sh_d2r: u8,
    sel_d2r: u8,
    sh_rr: u8,
    sel_rr: u8,
    am: bool,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Ch {
    ops: [Op; 4], // M1, M2, C1, C2
    kc: u8,
    kf: u8,
    kc_i: u32,
    pms: u8,
    ams: u8,
    fb_shift: u8,
    con: u8,
    pan: u8,
    fb_prev: i32,
    fb_curr: i32,
    mem: i32,
}

#[derive(Serialize, Deserialize)]
pub struct Opm {
    // 計算で決まる表。ステートには入れず、読み込み時に作り直す。
    #[serde(skip, default = "make_tl_tab")]
    tl_tab: Vec<i32>,
    #[serde(skip, default = "make_sin_tab")]
    sin_tab: Vec<u32>,
    #[serde(skip, default = "make_freq_tab")]
    freq_tab: Vec<u32>,
    #[serde(skip, default = "make_lfo_noise")]
    lfo_noise: [u8; 256],
    ch: [Ch; 8],
    addr: u8,
    eg_cnt: u32,
    eg_timer: u8,
    // LFO
    lfo_phase: u32,
    lfo_timer: u32,
    lfo_overflow: u32,
    lfo_counter: u32,
    lfo_counter_add: u32,
    lfo_wave: u8,
    amd: u32,
    pmd: i32,
    lfa: u32,
    lfp: i32,
    test: u8,
    // ノイズ
    noise: u8,
    noise_rng: u32,
    noise_acc: u32,
    // タイマ
    clka: u32,
    clkb: u32,
    tctrl: u8,
    ta_acc: u64,
    tb_acc: u64,
    status: u8,
    pub irq: bool,
    /// CT1（bit1）・CT2（bit0）の出力
    pub ct: u8,
}

fn make_tl_tab() -> Vec<i32> {
    let mut tl_tab = vec![0i32; TL_TAB_LEN];
    for x in 0..TL_RES {
        let m = (65536.0 / 2f64.powf((x as f64 + 1.0) * (1.0 / 32.0) / 8.0)).floor();
        let mut n = m as i32;
        n >>= 4;
        n = if n & 1 != 0 { (n >> 1) + 1 } else { n >> 1 };
        n <<= 2;
        for i in 0..13 {
            tl_tab[x * 2 + i * 2 * TL_RES] = n >> i;
            tl_tab[x * 2 + 1 + i * 2 * TL_RES] = -(n >> i);
        }
    }
    tl_tab
}

fn make_sin_tab() -> Vec<u32> {
    let mut sin_tab = vec![0u32; SIN_LEN];
    for i in 0..SIN_LEN {
        let m = ((i as f64 * 2.0 + 1.0) * PI / SIN_LEN as f64).sin();
        let o = 8.0 * (1.0 / m.abs()).log2() * 32.0;
        let n = (2.0 * o) as i32;
        let n = if n & 1 != 0 { (n >> 1) + 1 } else { n >> 1 };
        sin_tab[i] = (n * 2 + if m >= 0.0 { 0 } else { 1 }) as u32;
    }
    sin_tab
}

/// オクターブ 0 の位相増分。KC=$4A（オクターブ 4 の A）が、3.579545MHz のとき 440Hz。
fn make_freq_tab() -> Vec<u32> {
    let mut freq_tab = vec![0u32; 768];
    for (i, f) in freq_tab.iter_mut().enumerate() {
        let hz = 440.0 * 2f64.powf(-4.0 + (i as f64 - 512.0) / 768.0);
        *f = (hz / (3_579_545.0 / 64.0) * 4_294_967_296.0 * 16.0) as u32;
    }
    freq_tab
}

fn make_lfo_noise() -> [u8; 256] {
    let mut lfo_noise = [0u8; 256];
    let mut s = 0x1234_5678u32;
    for v in lfo_noise.iter_mut() {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        *v = (s >> 8) as u8;
    }
    lfo_noise
}

impl Opm {
    pub fn new() -> Self {
        let mut o = Opm {
            tl_tab: make_tl_tab(),
            sin_tab: make_sin_tab(),
            freq_tab: make_freq_tab(),
            lfo_noise: make_lfo_noise(),
            ch: [Ch::default(); 8],
            addr: 0,
            eg_cnt: 0,
            eg_timer: 0,
            lfo_phase: 0,
            lfo_timer: 0,
            lfo_overflow: 1 << 18,
            lfo_counter: 0,
            lfo_counter_add: 0x10,
            lfo_wave: 0,
            amd: 0,
            pmd: 0,
            lfa: 0,
            lfp: 0,
            test: 0,
            noise: 0,
            noise_rng: 0,
            noise_acc: 0,
            clka: 0,
            clkb: 0,
            tctrl: 0,
            ta_acc: 0,
            tb_acc: 0,
            status: 0,
            irq: false,
            ct: 0,
        };
        o.reset();
        o
    }

    pub fn reset(&mut self) {
        self.ch = [Ch::default(); 8];
        for c in self.ch.iter_mut() {
            for op in c.ops.iter_mut() {
                op.volume = MAX_ATT;
                op.mul = 1;
                op.ks = 5;
                op.tl = 127 << 3;
            }
        }
        self.eg_cnt = 0;
        self.eg_timer = 0;
        self.lfo_phase = 0;
        self.lfo_timer = 0;
        self.lfo_counter = 0;
        self.lfo_overflow = 1 << 18;
        self.lfo_counter_add = 0x10;
        self.amd = 0;
        self.pmd = 0;
        self.test = 0;
        self.noise = 0;
        self.noise_rng = 0;
        self.tctrl = 0;
        self.status = 0;
        self.irq = false;
        self.ct = 0;
        for r in 0x20..=0xFFu8 {
            self.write_reg(r, 0);
        }
        for c in 0..8 {
            self.refresh_ch(c);
        }
    }

    // ---- タイマ ----

    #[inline]
    pub fn tick(&mut self, ns: u32) {
        if self.tctrl & 3 == 0 {
            return;
        }
        if self.tctrl & 1 != 0 {
            self.ta_acc += ns as u64;
            let p = (1024 - self.clka) as u64 * 16_000;
            if self.ta_acc >= p {
                self.ta_acc -= p;
                if self.tctrl & 0x04 != 0 {
                    self.status |= 1;
                    self.irq = true;
                }
                if self.tctrl & 0x80 != 0 {
                    self.csm_key_on();
                }
            }
        }
        if self.tctrl & 2 != 0 {
            self.tb_acc += ns as u64;
            let p = (256 - self.clkb) as u64 * 256_000;
            if self.tb_acc >= p {
                self.tb_acc -= p;
                if self.tctrl & 0x08 != 0 {
                    self.status |= 2;
                    self.irq = true;
                }
            }
        }
    }

    fn csm_key_on(&mut self) {
        for c in 0..8 {
            for o in 0..4 {
                self.key_on(c, o, 2);
            }
            for o in 0..4 {
                self.key_off(c, o, 2);
            }
        }
    }

    pub fn read_status(&self) -> u8 {
        self.status
    }

    pub fn write_addr(&mut self, v: u8) {
        self.addr = v;
    }

    pub fn write_data(&mut self, v: u8) {
        let a = self.addr;
        self.write_reg(a, v);
    }

    // ---- レジスタ ----

    fn key_on(&mut self, c: usize, o: usize, src: u8) {
        let cnt = self.eg_cnt;
        let op = &mut self.ch[c].ops[o];
        if op.key == 0 {
            op.phase = 0;
            op.state = EG_ATT;
            let inc = EG_INC[op.sel_ar as usize * 8 + ((cnt >> op.sh_ar) & 7) as usize] as i32;
            op.volume += (!op.volume * inc) >> 4;
            if op.volume <= 0 {
                op.volume = 0;
                op.state = EG_DEC;
            }
        }
        op.key |= src;
    }

    fn key_off(&mut self, c: usize, o: usize, src: u8) {
        let op = &mut self.ch[c].ops[o];
        if op.key != 0 {
            op.key &= !src;
            if op.key == 0 && op.state > EG_REL {
                op.state = EG_REL;
            }
        }
    }

    fn refresh_ch(&mut self, c: usize) {
        for o in 0..4 {
            self.refresh_op(c, o);
        }
    }

    fn op_freq(&self, kc_i: u32, kc: u8, op: &Op) -> u32 {
        let t = kc_i + DT2_TAB[op.dt2 as usize];
        let oct = t / 768;
        let base = ((self.freq_tab[(t % 768) as usize] as u64) << oct) >> 4;
        let d = (DT1_TAB[((op.dt1 & 3) as usize) * 32 + (kc >> 2) as usize] as i64) << 12;
        let f = if op.dt1 & 4 != 0 { base as i64 - d } else { base as i64 + d };
        ((f.max(0) as u64 * op.mul as u64) >> 1) as u32
    }

    fn refresh_op(&mut self, c: usize, o: usize) {
        let kc = self.ch[c].kc;
        let kc_i = self.ch[c].kc_i;
        let mut op = self.ch[c].ops[o];
        op.freq = self.op_freq(kc_i, kc, &op);
        let v = (kc as u32) >> op.ks;
        if op.ar + v < 32 + 62 {
            let (sh, sel) = eg_params(op.ar + v);
            op.sh_ar = sh;
            op.sel_ar = sel;
        } else {
            op.sh_ar = 0;
            op.sel_ar = 17;
        }
        let (sh, sel) = eg_params(op.d1r + v);
        op.sh_d1r = sh;
        op.sel_d1r = sel;
        let (sh, sel) = eg_params(op.d2r + v);
        op.sh_d2r = sh;
        op.sel_d2r = sel;
        let (sh, sel) = eg_params(op.rr + v);
        op.sh_rr = sh;
        op.sel_rr = sel;
        self.ch[c].ops[o] = op;
    }

    fn write_reg(&mut self, r: u8, v: u8) {
        match r {
            0x01 => {
                self.test = v;
                if v & 2 != 0 {
                    self.lfo_phase = 0;
                }
            }
            0x08 => {
                let c = (v & 7) as usize;
                // レジスタのビット並びは M1, C1, M2, C2。配列は M1, M2, C1, C2。
                for (bit, o) in [(0x08u8, 0usize), (0x20, 1), (0x10, 2), (0x40, 3)] {
                    if v & bit != 0 {
                        self.key_on(c, o, 1);
                    } else {
                        self.key_off(c, o, 1);
                    }
                }
            }
            0x0F => self.noise = v,
            0x10 => self.clka = (self.clka & 3) | ((v as u32) << 2),
            0x11 => self.clka = (self.clka & 0x3FC) | (v as u32 & 3),
            0x12 => self.clkb = v as u32,
            0x14 => {
                if v & 0x10 != 0 {
                    self.status &= !1;
                }
                if v & 0x20 != 0 {
                    self.status &= !2;
                }
                if v & 1 != 0 && self.tctrl & 1 == 0 {
                    self.ta_acc = 0;
                }
                if v & 2 != 0 && self.tctrl & 2 == 0 {
                    self.tb_acc = 0;
                }
                self.tctrl = v;
                self.irq = self.status & 3 != 0;
            }
            0x18 => {
                self.lfo_overflow = 1 << ((15 - (v >> 4) as u32) + 3);
                self.lfo_counter_add = 0x10 + (v & 15) as u32;
            }
            0x19 => {
                if v & 0x80 != 0 {
                    self.pmd = (v & 0x7F) as i32;
                } else {
                    self.amd = (v & 0x7F) as u32;
                }
            }
            0x1B => {
                self.ct = v >> 6;
                self.lfo_wave = v & 3;
            }
            0x20..=0x3F => {
                let c = (r & 7) as usize;
                match r & 0x18 {
                    0x00 => {
                        let ch = &mut self.ch[c];
                        ch.pan = v & 0xC0;
                        let fb = (v >> 3) & 7;
                        ch.fb_shift = if fb != 0 { fb + 6 } else { 0 };
                        ch.con = v & 7;
                    }
                    0x08 => {
                        let v = v & 0x7F;
                        if self.ch[c].kc != v {
                            self.ch[c].kc = v;
                            self.update_pitch(c);
                        }
                    }
                    0x10 => {
                        let v = v >> 2;
                        if self.ch[c].kf != v {
                            self.ch[c].kf = v;
                            self.update_pitch(c);
                        }
                    }
                    _ => {
                        self.ch[c].pms = (v >> 4) & 7;
                        self.ch[c].ams = v & 3;
                    }
                }
            }
            _ => {
                let c = (r & 7) as usize;
                let o = ((r >> 3) & 3) as usize;
                let op = &mut self.ch[c].ops[o];
                match r & 0xE0 {
                    0x40 => {
                        op.dt1 = (v >> 4) & 7;
                        op.mul = if v & 15 != 0 { (v as u32 & 15) << 1 } else { 1 };
                    }
                    0x60 => op.tl = (v as u32 & 0x7F) << 3,
                    0x80 => {
                        op.ks = 5 - (v >> 6) as u32;
                        op.ar = if v & 0x1F != 0 { 32 + ((v as u32 & 0x1F) << 1) } else { 0 };
                    }
                    0xA0 => {
                        op.am = v & 0x80 != 0;
                        op.d1r = if v & 0x1F != 0 { 32 + ((v as u32 & 0x1F) << 1) } else { 0 };
                    }
                    0xC0 => {
                        op.dt2 = v >> 6;
                        op.d2r = if v & 0x1F != 0 { 32 + ((v as u32 & 0x1F) << 1) } else { 0 };
                    }
                    0xE0 => {
                        let d = (v >> 4) as i32;
                        op.d1l = if d != 15 { d * 32 } else { 31 * 32 };
                        op.rr = 34 + ((v as u32 & 15) << 2);
                    }
                    _ => return,
                }
                self.refresh_op(c, o);
            }
        }
    }

    fn update_pitch(&mut self, c: usize) {
        let ch = &mut self.ch[c];
        let code = (ch.kc & 15) as u32;
        let note = code - (code >> 2);
        ch.kc_i = ((ch.kc >> 4) as u32) * 768 + note * 64 + ch.kf as u32;
        self.refresh_ch(c);
    }

    // ---- 音声生成 ----

    #[inline]
    fn op_calc(&self, phase: u32, env: u32, pm: i32) -> i32 {
        let p = (env << 3) + self.sin_tab[((phase.wrapping_add((pm as u32) << 21)) >> 22) as usize & (SIN_LEN - 1)];
        if p as usize >= TL_TAB_LEN {
            0
        } else {
            self.tl_tab[p as usize]
        }
    }

    #[inline]
    fn op_calc_fb(&self, phase: u32, env: u32, pm: i32) -> i32 {
        let p = (env << 3) + self.sin_tab[((phase.wrapping_add((pm as u32) << 6)) >> 22) as usize & (SIN_LEN - 1)];
        if p as usize >= TL_TAB_LEN {
            0
        } else {
            self.tl_tab[p as usize]
        }
    }

    fn chan_calc(&mut self, c: usize) -> i32 {
        let ch = self.ch[c];
        let am = if ch.ams != 0 { self.lfa << (ch.ams - 1) } else { 0 };
        let env = |op: &Op| -> u32 { op.tl + op.volume as u32 + if op.am { am } else { 0 } };

        let (mut m2, mut c1, mut c2, mut mem, mut out) = (0i32, 0i32, 0i32, 0i32, 0i32);
        // 1 サンプル遅れで届く信号
        match ch.con {
            0 | 1 | 2 | 5 => m2 = ch.mem,
            3 => c2 = ch.mem,
            _ => {}
        }

        // M1（自己フィードバックつき）
        let e = env(&ch.ops[0]);
        let fb_in = ch.fb_prev + ch.fb_curr;
        let fb_prev = ch.fb_curr;
        match ch.con {
            0 | 3 | 4 | 6 => c1 += fb_prev,
            1 => mem += fb_prev,
            2 => c2 += fb_prev,
            5 => {
                mem = fb_prev;
                c1 = fb_prev;
                c2 = fb_prev;
            }
            _ => out += fb_prev,
        }
        let fb_curr = if e < ENV_QUIET {
            let pm = if ch.fb_shift != 0 { fb_in << ch.fb_shift } else { 0 };
            self.op_calc_fb(ch.ops[0].phase, e, pm)
        } else {
            0
        };

        // M2
        let e = env(&ch.ops[1]);
        if e < ENV_QUIET {
            let v = self.op_calc(ch.ops[1].phase, e, m2);
            match ch.con {
                0..=4 => c2 += v,
                _ => out += v,
            }
        }
        // C1
        let e = env(&ch.ops[2]);
        if e < ENV_QUIET {
            let v = self.op_calc(ch.ops[2].phase, e, c1);
            match ch.con {
                0..=3 => mem += v,
                _ => out += v,
            }
        }
        // C2（チャンネル 8 はノイズに差し替えられる）
        let e = env(&ch.ops[3]);
        if c == 7 && self.noise & 0x80 != 0 {
            let n = if e < 0x3FF { ((e ^ 0x3FF) * 2) as i32 } else { 0 };
            out += if self.noise_rng & 0x10000 != 0 { n } else { -n };
        } else if e < ENV_QUIET {
            out += self.op_calc(ch.ops[3].phase, e, c2);
        }

        let chm = &mut self.ch[c];
        chm.fb_prev = fb_prev;
        chm.fb_curr = fb_curr;
        chm.mem = mem;
        out
    }

    fn advance_eg(&mut self) {
        self.eg_timer += 1;
        if self.eg_timer < 3 {
            return;
        }
        self.eg_timer = 0;
        self.eg_cnt = self.eg_cnt.wrapping_add(1);
        let cnt = self.eg_cnt;
        for ch in self.ch.iter_mut() {
            for op in ch.ops.iter_mut() {
                match op.state {
                    EG_ATT => {
                        if cnt & ((1 << op.sh_ar) - 1) == 0 {
                            let inc = EG_INC[op.sel_ar as usize * 8 + ((cnt >> op.sh_ar) & 7) as usize] as i32;
                            op.volume += (!op.volume * inc) >> 4;
                            if op.volume <= 0 {
                                op.volume = 0;
                                op.state = EG_DEC;
                            }
                        }
                    }
                    EG_DEC => {
                        if cnt & ((1 << op.sh_d1r) - 1) == 0 {
                            op.volume += EG_INC[op.sel_d1r as usize * 8 + ((cnt >> op.sh_d1r) & 7) as usize] as i32;
                            if op.volume >= op.d1l {
                                op.state = EG_SUS;
                            }
                        }
                    }
                    EG_SUS => {
                        if cnt & ((1 << op.sh_d2r) - 1) == 0 {
                            op.volume += EG_INC[op.sel_d2r as usize * 8 + ((cnt >> op.sh_d2r) & 7) as usize] as i32;
                            if op.volume >= MAX_ATT {
                                op.volume = MAX_ATT;
                                op.state = EG_OFF;
                            }
                        }
                    }
                    EG_REL => {
                        if cnt & ((1 << op.sh_rr) - 1) == 0 {
                            op.volume += EG_INC[op.sel_rr as usize * 8 + ((cnt >> op.sh_rr) & 7) as usize] as i32;
                            if op.volume >= MAX_ATT {
                                op.volume = MAX_ATT;
                                op.state = EG_OFF;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn advance(&mut self) {
        // LFO
        if self.test & 2 != 0 {
            self.lfo_phase = 0;
        } else {
            self.lfo_timer += 1;
            if self.lfo_timer >= self.lfo_overflow {
                self.lfo_timer -= self.lfo_overflow;
                self.lfo_counter += self.lfo_counter_add;
                self.lfo_phase = (self.lfo_phase + (self.lfo_counter >> 4)) & 255;
                self.lfo_counter &= 15;
            }
        }
        let i = self.lfo_phase as i32;
        let (a, p): (i32, i32) = match self.lfo_wave {
            0 => (255 - i, if i < 128 { i } else { i - 255 }),
            1 => {
                if i < 128 {
                    (255, 128)
                } else {
                    (0, -128)
                }
            }
            2 => (
                if i < 128 { 255 - i * 2 } else { i * 2 - 256 },
                if i < 64 {
                    i * 2
                } else if i < 128 {
                    255 - i * 2
                } else if i < 192 {
                    256 - i * 2
                } else {
                    i * 2 - 511
                },
            ),
            _ => {
                let a = self.lfo_noise[i as usize] as i32;
                (a, a - 128)
            }
        };
        self.lfa = (a as u32 * self.amd) / 128;
        self.lfp = p * self.pmd / 128;

        // ノイズ
        let nf = (self.noise & 0x1F).min(30) as u32;
        self.noise_acc += 2;
        while self.noise_acc >= 32 - nf {
            self.noise_acc -= 32 - nf;
            let j = ((self.noise_rng ^ (self.noise_rng >> 3)) & 1) ^ 1;
            self.noise_rng = (j << 16) | (self.noise_rng >> 1);
        }

        // 位相
        for c in 0..8 {
            let ch = &self.ch[c];
            let mut modi = self.lfp;
            if ch.pms != 0 && modi != 0 {
                if ch.pms < 6 {
                    modi >>= 6 - ch.pms;
                } else {
                    modi <<= ch.pms - 5;
                }
            } else {
                modi = 0;
            }
            if modi != 0 {
                let kc_i = (ch.kc_i as i32 + modi).max(0) as u32;
                let kc = ch.kc;
                for o in 0..4 {
                    let f = self.op_freq(kc_i, kc, &self.ch[c].ops[o]);
                    let op = &mut self.ch[c].ops[o];
                    op.phase = op.phase.wrapping_add(f);
                }
            } else {
                for op in self.ch[c].ops.iter_mut() {
                    op.phase = op.phase.wrapping_add(op.freq);
                }
            }
        }
    }

    /// 1 サンプル作る。戻り値は（左, 右）。
    pub fn generate(&mut self) -> (i32, i32) {
        self.advance_eg();
        let mut l = 0;
        let mut r = 0;
        for c in 0..8 {
            let v = self.chan_calc(c);
            let pan = self.ch[c].pan;
            if pan & 0x40 != 0 {
                l += v;
            }
            if pan & 0x80 != 0 {
                r += v;
            }
        }
        self.advance();
        (l, r)
    }
}
