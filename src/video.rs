//! CRTC、ビデオコントローラ、テキスト／グラフィック VRAM、スプライト／BG と、
//! それらを 1 ラスタずつ合成する描画部。

use serde::{Deserialize, Serialize};

pub const FB_STRIDE: usize = 1024;
pub const FB_LINES: usize = 1024;

/// 画面の中で絵が占める場所。左、上、幅、高さの順で、全体を 1 とする。
pub type Place = [f32; 4];
/// 全体
pub const FULL: Place = [0.0, 0.0, 1.0, 1.0];

const OSC_HIGH: f64 = 69_551_990.0;
const OSC_LOW: f64 = 38_863_630.0;
/// X68000 Compact と X68030 にだけある発振器（R20 の水平の設定が 11 のときに使う）
const OSC_50: f64 = 50_350_000.0;

#[derive(Serialize, Deserialize)]
pub struct Video {
    pub crtc: [u16; 24],
    pub op: u8,
    pub vc0: u16,
    pub vc1: u16,
    pub vc2: u16,
    #[serde(with = "crate::state::arr")]
    pub pal: [u16; 512],
    #[serde(with = "crate::state::boxed_bytes")]
    pub tvram: Box<[u8]>,
    pub gvram: Box<[u16]>,
    #[serde(with = "crate::state::arr")]
    pub spr: [u16; 512],
    /// スプライトのレジスタの、いまのラスタと、1 つ前・2 つ前のラスタを描いたときの中身（`latch_sprites`）。`after_load` で作る。
    #[serde(skip, default = "empty_hist")]
    spr_hist: Box<[[u16; 512]; 3]>,
    /// 控えと中身が違うかもしれないラスタの数
    #[serde(skip)]
    spr_dirty: u8,
    /// いまのラスタで使う BG のレジスタ（`latch_bg`）。`after_load` で作る。
    #[serde(skip)]
    bg_reg: [u16; 16],
    /// 2 度読みの組の 1 本目を描いたときの BG のレジスタ
    #[serde(skip)]
    bg_first: [u16; 16],
    /// ラスタの途中で表示の設定が変わったときの、その位置（ドット）。ここから右はまだ描き直していない
    #[serde(skip)]
    split: Option<usize>,
    /// 描き直す範囲の左端
    #[serde(skip)]
    clip: usize,
    pub bgr: [u16; 16],
    #[serde(with = "crate::state::boxed_bytes")]
    pub pcg: Box<[u8]>,
    pub hrl: bool,
    /// 50MHz の発振器がある機種か（Compact、X68030）。機種から決まるので、ステートには入れない。
    #[serde(skip)]
    pub osc50: bool,
    /// 1 ラスタに出せるスプライトを 32 枚までにする（実機と同じ）。設定から決まるので、ステートには入れない。
    #[serde(skip)]
    pub sprite_limit: bool,
    contrast: u8,
    contrast_target: u8,
    /// 色変換の表。コントラストから作り直せるので、ステートには入れない（`after_load` で作る）。
    #[serde(skip, default = "empty_lut")]
    lut: Box<[u32]>,

    // タイミング
    pub raster: u32,
    pub vtotal: u32,
    pub line_ns: u64,
    pub hsync_ns: u64,
    pub hstart_ns: u64,
    fastclr: u8,

    // 出力
    pub fb: Box<[u32]>,
    pub fb_w: usize,
    pub fb_h: usize,
    /// 画面の縦横比を決めるための情報（15kHz か 31kHz か）
    pub hf31: bool,

    // 1 ラスタを合成するときの作業用。念のため、そのままステートに入れる。
    #[serde(with = "crate::state::boxed_arr")]
    gr_col: Box<[u16; FB_STRIDE]>,
    #[serde(with = "crate::state::boxed_arr")]
    gr_flag: Box<[u8; FB_STRIDE]>,
    #[serde(with = "crate::state::boxed_arr")]
    tx_col: Box<[u16; FB_STRIDE]>,
    #[serde(with = "crate::state::boxed_arr")]
    tx_op: Box<[u8; FB_STRIDE]>,
    #[serde(with = "crate::state::boxed_arr")]
    sp_col: Box<[u16; FB_STRIDE]>,
    #[serde(with = "crate::state::boxed_arr")]
    sp_op: Box<[u8; FB_STRIDE]>,
    #[serde(with = "crate::state::boxed_arr")]
    sp_pix: Box<[u8; FB_STRIDE + 64]>,
    #[serde(with = "crate::state::boxed_arr")]
    sp_prw: Box<[u8; FB_STRIDE + 64]>,
    #[serde(with = "crate::state::boxed_arr")]
    out: Box<[u16; FB_STRIDE]>,
}

fn empty_hist() -> Box<[[u16; 512]; 3]> {
    Box::new([[0; 512]; 3])
}

fn empty_lut() -> Box<[u32]> {
    vec![0u32; 65536].into_boxed_slice()
}

/// 1 ラスタに出せるスプライトの数
const SPRITES_PER_RASTER: usize = 32;

const GF_OPAQUE: u8 = 1;
const GF_SPECIAL: u8 = 2;
const GF_HALF_TX: u8 = 4;

#[inline]
fn avg16(a: u16, b: u16) -> u16 {
    (a & b).wrapping_add(((a ^ b) & 0xF7BC) >> 1)
}

impl Video {
    pub fn new() -> Self {
        let mut v = Video {
            crtc: [0; 24],
            op: 0,
            vc0: 0,
            vc1: 0,
            vc2: 0,
            pal: [0; 512],
            tvram: vec![0u8; 0x80000].into_boxed_slice(),
            gvram: vec![0u16; 512 * 512].into_boxed_slice(),
            spr: [0; 512],
            spr_hist: empty_hist(),
            spr_dirty: 0,
            bg_reg: [0; 16],
            bg_first: [0; 16],
            split: None,
            clip: 0,
            bgr: [0; 16],
            pcg: vec![0u8; 0x8000].into_boxed_slice(),
            hrl: false,
            osc50: false,
            sprite_limit: true,
            contrast: 0,
            contrast_target: 0,
            lut: empty_lut(),
            raster: 0,
            vtotal: 568,
            line_ns: 31746,
            hsync_ns: 3000,
            hstart_ns: 6000,
            fastclr: 0,
            fb: vec![0xFF00_0000u32; FB_STRIDE * FB_LINES].into_boxed_slice(),
            fb_w: 768,
            fb_h: 512,
            hf31: true,
            gr_col: Box::new([0; FB_STRIDE]),
            gr_flag: Box::new([0; FB_STRIDE]),
            tx_col: Box::new([0; FB_STRIDE]),
            tx_op: Box::new([0; FB_STRIDE]),
            sp_col: Box::new([0; FB_STRIDE]),
            sp_op: Box::new([0; FB_STRIDE]),
            sp_pix: Box::new([0; FB_STRIDE + 64]),
            sp_prw: Box::new([0; FB_STRIDE + 64]),
            out: Box::new([0; FB_STRIDE]),
        };
        v.build_lut();
        v.update_timing();
        v
    }

    pub fn reset(&mut self) {
        self.crtc = [0; 24];
        self.op = 0;
        self.vc0 = 0;
        self.vc1 = 0;
        self.vc2 = 0;
        self.bgr = [0; 16];
        self.fastclr = 0;
        self.raster = 0;
        self.update_timing();
    }

    /// ステートを読み込んだあとに呼ぶ。状態から作り直せるものを作る。
    pub fn after_load(&mut self) {
        *self.spr_hist = [self.spr; 3];
        self.bg_reg = self.bgr;
        self.bg_first = self.bgr;
        self.split = None;
        self.spr_dirty = 0;
        self.build_lut();
    }

    /// ステートから読み込んだものの大きさが、想定どおりか
    pub fn loaded_ok(&self) -> bool {
        self.tvram.len() == 0x80000
            && self.gvram.len() == 512 * 512
            && self.pcg.len() == 0x8000
            && self.fb.len() == FB_STRIDE * FB_LINES
            && self.fb_w <= FB_STRIDE
            && self.fb_h <= FB_LINES
            && self.contrast <= 15
            && self.contrast_target <= 15
    }

    // ---- 色 ----

    fn build_lut(&mut self) {
        let k = self.contrast as u32;
        for c in 0..65536u32 {
            let i = c & 1;
            let g = (((c >> 11) & 31) << 1) | i;
            let r = (((c >> 6) & 31) << 1) | i;
            let b = (((c >> 1) & 31) << 1) | i;
            let f = |v: u32| -> u32 { (v * 255 * k + (63 * 15) / 2) / (63 * 15) };
            self.lut[c as usize] = 0xFF00_0000 | (f(b) << 16) | (f(g) << 8) | f(r);
        }
    }

    pub fn set_contrast(&mut self, v: u8) {
        self.contrast_target = v & 15;
    }

    pub fn contrast(&self) -> u8 {
        self.contrast_target
    }

    /// コントラストは実機でもゆっくり変わる。1 フレームに 1 段ずつ近づける。
    pub fn step_contrast(&mut self) {
        if self.contrast != self.contrast_target {
            if self.contrast < self.contrast_target {
                self.contrast += 1;
            } else {
                self.contrast -= 1;
            }
            self.build_lut();
        }
    }

    // ---- タイミング ----

    pub fn update_timing(&mut self) {
        let r20 = self.crtc[20];
        let hf = r20 & 0x10 != 0;
        let hd = (r20 & 3) as usize;
        // ドットクロックの選び方は「X68030 Inside/Out」p.44〜47 の図 4・図 5 による。
        // 水平の設定が 11 のとき、Compact より前の機種は 01 と同じ、Compact と X68030 は 50MHz の 2 分周。
        let dot = if hf {
            if hd == 3 && self.osc50 {
                OSC_50 / 2.0
            } else {
                let hd = if hd == 3 { 1 } else { hd };
                let div = if self.hrl { [8.0, 4.0, 2.0][hd] } else { [6.0, 3.0, 2.0][hd] };
                OSC_HIGH / div
            }
        } else {
            OSC_LOW / [8.0, 4.0, 8.0, 8.0][hd]
        };
        // R00 の最下位ビットは 1 に固定（偶数を書いても、水平の周期は次の奇数を書いたときと同じになる）
        let htotal = (self.crtc[0] & 0xFF | 1) as f64 + 1.0;
        let mut line = htotal * 8.0 * 1e9 / dot;
        if !(20_000.0..=120_000.0).contains(&line) {
            line = if hf { 31_746.0 } else { 62_854.0 };
        }
        self.line_ns = line as u64;
        let char_ns = 8.0 * 1e9 / dot;
        let hs = ((self.crtc[1] & 0xFF) as f64 + 1.0) * char_ns;
        let st = ((self.crtc[2] & 0xFF) as f64 + 5.0) * char_ns;
        self.hsync_ns = (hs as u64).clamp(1000, self.line_ns / 4);
        self.hstart_ns = (st as u64).clamp(self.hsync_ns + 500, self.line_ns / 2);
        let vt = (self.crtc[4] & 0x3FF) as u32 + 1;
        self.vtotal = if vt < 64 { if hf { 568 } else { 260 } } else { vt };
        self.hf31 = hf;
    }

    fn geometry(&self) -> (usize, usize) {
        let w = ((self.crtc[3] & 0xFF) as i32 - (self.crtc[2] & 0xFF) as i32) * 8;
        let rasters = (self.crtc[7] & 0x3FF) as i32 - (self.crtc[6] & 0x3FF) as i32;
        let w = w.clamp(0, FB_STRIDE as i32) as usize;
        let rasters = rasters.clamp(0, 1024);
        let vd = (self.crtc[20] >> 2) & 3;
        let hf = self.crtc[20] & 0x10 != 0;
        let h = if hf {
            match vd {
                0 => rasters / 2,
                1 => rasters,
                _ => rasters * 2,
            }
        } else if vd == 0 {
            rasters
        } else {
            rasters * 2
        };
        (w, (h.clamp(0, FB_LINES as i32)) as usize)
    }

    /// 実機のモニタに映る位置と大きさ。標準の画面（31kHz の 768×512 など）が占める範囲を 1 とする。
    ///
    /// ブラウン管のビームは同じ速さで動くので、横は絵を出している時間、縦は走査線の本数に比例する。
    /// はみ出す分は、範囲の中に収める。
    pub fn place(&self) -> Place {
        let r = |i: usize, m: u16| (self.crtc[i] & m) as f64;
        // 標準の画面の、横の時間（マイクロ秒）、同期が終わってから絵が出るまでの時間、縦の本数、上の余白、全体の本数
        let (sw, sx, sh, sy, st) = match self.line_ns {
            0..=36_000 => (22.08, 4.14, 512.0, 40.0, 568.0),
            36_001..=50_000 => (29.45, 4.6, 848.0, 80.0, 932.0),
            _ => (52.7, 4.94, 256.0, 8.0, 260.0),
        };
        let chr = self.line_ns as f64 / 1000.0 / ((self.crtc[0] & 0xFF | 1) + 1) as f64;
        let w = (r(3, 0xFF) - r(2, 0xFF)) * chr / sw;
        let x = ((r(2, 0xFF) - r(1, 0xFF) + 4.0) * chr - sx) / sw;
        // 24kHz の飛び越し走査でないときは、同じ高さを半分の本数で描く
        let k = if st > 900.0 && self.vtotal < 700 { 2.0 } else { 1.0 };
        let h = (r(7, 0x3FF) - r(6, 0x3FF)) * k / sh;
        let y = (r(6, 0x3FF) * k - sy + (st - self.vtotal as f64 * k) / 2.0) / sh;
        if w <= 0.0 || h <= 0.0 {
            return FULL;
        }
        let fit = |p: f64, n: f64| {
            // 標準とのごくわずかな差は、標準とみなす
            let n = if n > 0.985 { 1.0 } else { n };
            (p.clamp(0.0, 1.0 - n) as f32, n as f32)
        };
        let ((x, w), (y, h)) = (fit(x, w), fit(y, h));
        [x, y, w, h]
    }

    /// 垂直表示期間かどうか
    pub fn in_vdisp(&self) -> bool {
        self.in_vdisp_at(self.raster)
    }

    /// ラスタ r が垂直表示期間に入っているか
    pub fn in_vdisp_at(&self, r: u32) -> bool {
        r > (self.crtc[6] & 0x3FF) as u32 && r <= (self.crtc[7] & 0x3FF) as u32
    }

    pub fn raster_irq(&self) -> bool {
        self.raster == (self.crtc[9] & 0x3FF) as u32
    }

    /// 垂直表示の始まりで呼ぶ
    pub fn on_vdisp_start(&mut self) {
        let (w, h) = self.geometry();
        if w != self.fb_w || h != self.fb_h {
            self.fb_w = w;
            self.fb_h = h;
        }
        if self.fastclr == 1 {
            self.fastclr = 2;
            // 状態ビットは、実行しているあいだ（この垂直表示期間）だけ 1 に読める
            self.op |= 2;
            self.fast_clear();
        }
    }

    pub fn on_vdisp_end(&mut self) {
        if self.fastclr == 2 {
            self.fastclr = 0;
            self.op &= !2;
        }
    }

    /// 水平同期のたびに呼ぶ（ラスタコピー）
    pub fn on_hsync(&mut self) {
        if self.op & 8 != 0 {
            self.raster_copy();
        }
    }

    fn raster_copy(&mut self) {
        let src = ((self.crtc[22] >> 8) as usize) * 512;
        let dst = ((self.crtc[22] & 0xFF) as usize) * 512;
        if src == dst {
            return;
        }
        for p in 0..4 {
            if self.crtc[21] & (1 << p) != 0 {
                let base = p * 0x20000;
                self.tvram.copy_within(base + src..base + src + 512, base + dst);
            }
        }
    }

    /// グラフィック画面の高速クリア。消える範囲は Technical Data Book p.30・34 と Inside X68000 p.203〜204 による。
    fn fast_clear(&mut self) {
        let v = if self.crtc[20] & 4 != 0 { 512 } else { 256 };
        let h256 = self.crtc[20] & 3 == 0;
        if self.crtc[20] & 0x0400 != 0 {
            // 実画面 1024×1024。R21 のページ選択は無効で、縦は表示している範囲、横は実画面の幅いっぱい
            // （水平 256 ドットのときは、表示している幅の帯が 512 ドットおきに消える）。
            let sx = (self.crtc[12] & 1023) as usize;
            let sy = (self.crtc[13] & 1023) as usize;
            for y in 0..v {
                let yy = (y + sy) & 1023;
                let row = (yy & 511) * 512;
                for x in 0..1024usize {
                    if h256 && (x.wrapping_sub(sx) & 511) >= 256 {
                        continue;
                    }
                    let page = ((yy >> 9) << 1) | (x >> 9);
                    self.gvram[row + (x & 511)] &= !(0xF << (page * 4));
                }
            }
            return;
        }
        let sel = self.crtc[21] & 15;
        let mut mask = 0xFFFFu16;
        for n in 0..4 {
            if sel & (1 << n) != 0 {
                mask &= !(0xF << (n * 4));
            }
        }
        let h = if h256 { 256 } else { 512 };
        let sx = (self.crtc[12] & 511) as usize;
        let sy = (self.crtc[13] & 511) as usize;
        for y in 0..v {
            let row = ((y + sy) & 511) * 512;
            for x in 0..h {
                self.gvram[row + ((x + sx) & 511)] &= mask;
            }
        }
    }

    // ---- レジスタ ----

    pub fn crtc_read(&self, addr: u32) -> u8 {
        let a = addr & 0x7FF;
        if a < 0x400 {
            let r = ((a & 0x3F) >> 1) as usize;
            if r == 20 || r == 21 {
                let v = self.crtc[r];
                return if a & 1 == 0 { (v >> 8) as u8 } else { v as u8 };
            }
            0
        } else if a == 0x481 {
            self.op
        } else {
            0
        }
    }

    pub fn crtc_write(&mut self, addr: u32, val: u8) {
        let a = addr & 0x7FF;
        if a < 0x400 {
            let r = ((a & 0x3F) >> 1) as usize;
            if r >= 24 {
                return;
            }
            let old = self.crtc[r];
            let mut v = if a & 1 == 0 { (old & 0x00FF) | ((val as u16) << 8) } else { (old & 0xFF00) | val as u16 };
            v &= match r {
                0..=3 | 8 => 0x00FF,
                4..=7 | 9..=13 => 0x03FF,
                14..=19 => 0x01FF,
                // ビット 11 は、グラフィック VRAM を 16 ビットのままのバッファとして読み書きする設定
                20 => 0x0F1F,
                21 => 0x03FF,
                _ => 0xFFFF,
            };
            self.crtc[r] = v;
            if v != old && (r <= 8 || r == 20) {
                self.update_timing();
            }
        } else if a == 0x481 {
            let v = val & 0x0B;
            // 高速クリアは次の垂直表示期間に実行される。状態ビットは、頼んでから始まるまでは 0、
            // 実行中だけ 1 に読める（Pitapat は「0 になるまで待つ → 1 になるまで待つ → 0 になるまで待つ」の順で待つ）
            if v & 2 != 0 && self.fastclr == 0 {
                self.fastclr = 1;
            }
            let fc = if self.fastclr == 2 { 2 } else { 0 };
            self.op = (v & !2) | fc;
            if v & 8 != 0 {
                self.raster_copy();
            }
        }
    }

    pub fn vc_read(&self, addr: u32) -> u8 {
        let a = addr & 0x1FFF;
        let w = if a < 0x400 {
            self.pal[(a >> 1) as usize]
        } else {
            match a & 0xF00 {
                0x400 => self.vc0,
                0x500 => self.vc1,
                0x600 => self.vc2,
                _ => 0,
            }
        };
        if a & 1 == 0 {
            (w >> 8) as u8
        } else {
            w as u8
        }
    }

    pub fn vc_write(&mut self, addr: u32, val: u8) {
        let a = addr & 0x1FFF;
        let merge = |old: u16| -> u16 {
            if a & 1 == 0 {
                (old & 0x00FF) | ((val as u16) << 8)
            } else {
                (old & 0xFF00) | val as u16
            }
        };
        if a < 0x400 {
            let i = (a >> 1) as usize;
            self.pal[i] = merge(self.pal[i]);
        } else {
            match a & 0xF00 {
                0x400 => self.vc0 = merge(self.vc0) & 0x0007,
                0x500 => self.vc1 = merge(self.vc1) & 0x3FFF,
                0x600 => self.vc2 = merge(self.vc2) & 0xFF7F,
                _ => {}
            }
        }
    }

    // ---- テキスト VRAM ----

    #[inline]
    pub fn tvram_read(&self, addr: u32) -> u8 {
        self.tvram[(addr & 0x7FFFF) as usize]
    }

    pub fn tvram_write(&mut self, addr: u32, val: u8) {
        let a = (addr & 0x7FFFF) as usize;
        let r21 = self.crtc[21];
        let off = a & 0x1FFFF;
        let (mask, masked) = if r21 & 0x200 != 0 {
            let m = self.crtc[23];
            (if a & 1 == 0 { (m >> 8) as u8 } else { m as u8 }, true)
        } else {
            (0, false)
        };
        if r21 & 0x100 != 0 {
            for p in 0..4 {
                if r21 & (0x10 << p) != 0 {
                    let i = p * 0x20000 + off;
                    self.tvram[i] = if masked { (self.tvram[i] & mask) | (val & !mask) } else { val };
                }
            }
        } else {
            self.tvram[a] = if masked { (self.tvram[a] & mask) | (val & !mask) } else { val };
        }
    }

    // ---- グラフィック VRAM ----

    /// CPU から見たグラフィック VRAM の並び（CRTC R20 のビット 10〜8）。
    /// ビット 11 が立っているあいだは、色数の設定に関係なく 1 ワード 16 ビットがそのまま読み書きできる
    /// （65536 色と同じ並び）。Quiz Torimonochou は、これでファイルを VRAM に読み込んでから展開する。
    #[inline]
    fn gvram_mem_mode(&self) -> u16 {
        if self.crtc[20] & 0x0800 != 0 {
            3
        } else {
            (self.crtc[20] >> 8) & 7
        }
    }

    pub fn gvram_read16(&self, addr: u32) -> u16 {
        let a = addr & 0x1FFFFF;
        let mode = self.gvram_mem_mode();
        if mode & 4 != 0 {
            let x = (a >> 1) & 1023;
            let y = (a >> 11) & 1023;
            let page = ((y >> 9) << 1) | (x >> 9);
            let w = self.gvram[(((y & 511) << 9) | (x & 511)) as usize];
            return (w >> (page * 4)) & 15;
        }
        let idx = ((a >> 1) & 0x3FFFF) as usize;
        let page = a >> 19;
        match mode & 3 {
            0 => (self.gvram[idx] >> (page * 4)) & 15,
            1 | 2 => {
                if page < 2 {
                    (self.gvram[idx] >> (page * 8)) & 0xFF
                } else {
                    0
                }
            }
            _ => {
                if page == 0 {
                    self.gvram[idx]
                } else {
                    0
                }
            }
        }
    }

    pub fn gvram_write16(&mut self, addr: u32, val: u16, hi: bool, lo: bool) {
        let a = addr & 0x1FFFFF;
        let mode = self.gvram_mem_mode();
        if mode & 4 != 0 {
            if !lo {
                return;
            }
            let x = (a >> 1) & 1023;
            let y = (a >> 11) & 1023;
            let page = ((y >> 9) << 1) | (x >> 9);
            let i = (((y & 511) << 9) | (x & 511)) as usize;
            let sh = page * 4;
            self.gvram[i] = (self.gvram[i] & !(15 << sh)) | ((val & 15) << sh);
            return;
        }
        let idx = ((a >> 1) & 0x3FFFF) as usize;
        let page = a >> 19;
        match mode & 3 {
            0 => {
                if lo {
                    let sh = page * 4;
                    self.gvram[idx] = (self.gvram[idx] & !(15 << sh)) | ((val & 15) << sh);
                }
            }
            1 | 2 => {
                if lo && page < 2 {
                    let sh = page * 8;
                    self.gvram[idx] = (self.gvram[idx] & !(0xFF << sh)) | ((val & 0xFF) << sh);
                }
            }
            _ => {
                if page == 0 {
                    let mut w = self.gvram[idx];
                    if hi {
                        w = (w & 0x00FF) | (val & 0xFF00);
                    }
                    if lo {
                        w = (w & 0xFF00) | (val & 0x00FF);
                    }
                    self.gvram[idx] = w;
                }
            }
        }
    }

    // ---- スプライト／BG ----

    pub fn sprite_read(&self, addr: u32) -> u8 {
        let a = addr & 0xFFFF;
        let w = if a < 0x400 {
            self.spr[(a >> 1) as usize]
        } else if a < 0x800 {
            // $EB0400〜$EB07FF には何もない
            0xFFFF
        } else if a < 0x820 {
            self.bgr[((a - 0x800) >> 1) as usize]
        } else if a >= 0x8000 {
            return self.pcg[(a - 0x8000) as usize];
        } else {
            0
        };
        if a & 1 == 0 {
            (w >> 8) as u8
        } else {
            w as u8
        }
    }

    pub fn sprite_write(&mut self, addr: u32, val: u8) {
        let a = addr & 0xFFFF;
        let merge = |old: u16| -> u16 {
            if a & 1 == 0 {
                (old & 0x00FF) | ((val as u16) << 8)
            } else {
                (old & 0xFF00) | val as u16
            }
        };
        if a < 0x400 {
            let i = (a >> 1) as usize;
            let m = match i & 3 {
                0 | 1 => 0x03FF,
                2 => 0xCFFF,
                _ => 0x0003,
            };
            self.spr[i] = merge(self.spr[i]) & m;
            self.spr_dirty = 3;
        } else if a < 0x800 {
            // $EB0400〜$EB07FF には何もない。スプライト 256 個分を DMA でまとめて送るソフトがあるので、
            // 前半（スプライトレジスタ）へ折り返してはいけない。
        } else if a < 0x820 {
            let i = ((a - 0x800) >> 1) as usize;
            self.bgr[i] = merge(self.bgr[i]);
        } else if a >= 0x8000 {
            self.pcg[(a - 0x8000) as usize] = val;
        }
    }

    /// スプライトの回路が表示のために動いているか（$EB0808 のビット 9）
    pub fn sprite_busy(&self) -> bool {
        self.bgr[4] & 0x200 != 0
    }

    /// ラスタごとに、描く直前に呼ぶ。スプライトのレジスタは表示の 2 ライン前に読まれるので、書き換えた内容は
    /// 2 ライン過ぎて 3 ライン目から画面に出る（Technical Data Book p.52）。
    pub fn latch_sprites(&mut self) {
        if self.spr_dirty != 0 {
            self.spr_dirty -= 1;
            self.spr_hist[2] = self.spr_hist[1];
            self.spr_hist[1] = self.spr_hist[0];
            self.spr_hist[0] = self.spr;
        }
    }

    /// 水平表示の始まりに、ラスタごとに呼ぶ。BG のスクロールなどのレジスタは二段になっていて、書いた内容は、
    /// 表示が終わる少し前から次の表示が始まる少し前までのあいだに内部へ移る（Technical Data Book p.53 図 2-18）。
    /// 帰線期間が終わる前に書けばそのラスタから、表示が始まってから書けば次のラスタから効く。
    /// A-JAX の 3 面は、ラスタ割り込みで BG を消して、折り返した先の 1 ラインを隠している。
    pub fn latch_bg(&mut self) {
        self.bg_reg = self.bgr;
    }

    /// 表示しているラスタの、いま走査している位置（ドット）。`ns` はラスタの始まりからの時間。
    /// 表示期間の外なら None。
    pub fn beam_x(&self, ns: u64) -> Option<usize> {
        let dots = ((self.crtc[0] & 0xFF | 1) as u64 + 1) * 8;
        let x = (ns.checked_sub(self.hstart_ns)? * dots / self.line_ns.max(1)) as usize;
        (x < self.fb_w).then_some(x)
    }

    /// ビデオコントローラへの書き込み。`x` は、もう描いたラスタの途中なら、走査している位置。
    /// 優先順位と表示のオン・オフ（レジスタ 2・3）は書いたところから右に効くので、
    /// 16 ドット単位で描き直す（256 色の 2 画面を走査線の途中で切り替えて、横 768 ドットに出すソフトがある）。
    pub fn vc_write_at(&mut self, addr: u32, val: u8, x: Option<usize>) {
        let old = (self.vc1, self.vc2);
        self.vc_write(addr, val);
        let new = (self.vc1, self.vc2);
        let Some(x) = x.map(|x| x & !15).filter(|_| old != new) else {
            return;
        };
        if self.split.is_some_and(|s| s != x) {
            (self.vc1, self.vc2) = old;
            self.finish_split();
            (self.vc1, self.vc2) = new;
        }
        self.split = Some(x);
    }

    /// ラスタの途中で変わった設定で、残りの右側を描き直す
    pub fn finish_split(&mut self) {
        if let Some(x) = self.split.take() {
            self.clip = x;
            self.render_raster();
            self.clip = 0;
        }
    }

    // ---- 描画 ----

    /// 表示期間のラスタを 1 本描く
    pub fn render_raster(&mut self) {
        let line = self.raster as i32 - (self.crtc[6] & 0x3FF) as i32 - 1;
        if line < 0 {
            return;
        }
        let line = line as usize;
        let vd = (self.crtc[20] >> 2) & 3;
        let hf = self.crtc[20] & 0x10 != 0;
        if hf {
            match vd {
                0 => {
                    // 同じ行を 2 本続けて走査する。ふつうは 1 本目で描けば足りる。組の途中で BG の設定が変わったときは、
                    // 実機では走査線 1 本ずつ別の絵になるので、2 本を平均した色にする
                    if line & 1 == 0 {
                        self.bg_first = self.bg_reg;
                        self.compose(line / 2, line / 2);
                    } else if self.clip == 0 && self.bg_first != self.bg_reg {
                        let (y, w) = (line / 2, self.fb_w);
                        if y < self.fb_h && y < FB_LINES {
                            let at = y * FB_STRIDE;
                            let first = self.fb[at..at + w].to_vec();
                            self.compose(y, y);
                            for (p, q) in self.fb[at..at + w].iter_mut().zip(first) {
                                *p = (*p & q) + (((*p ^ q) & 0xFEFE_FEFE) >> 1);
                            }
                        }
                    }
                }
                1 => self.compose(line, line),
                _ => {
                    self.compose(line * 2, line * 2);
                    self.compose(line * 2 + 1, line * 2 + 1);
                }
            }
        } else if vd == 0 {
            self.compose(line, line);
        } else {
            self.compose(line * 2, line * 2);
            self.compose(line * 2 + 1, line * 2 + 1);
        }
    }

    fn compose(&mut self, y: usize, row: usize) {
        if row >= self.fb_h || row >= FB_LINES {
            return;
        }
        let w = self.fb_w;
        if w == 0 {
            return;
        }
        let vc2 = self.vc2;
        let mut gr_on = if self.vc0 & 4 != 0 { vc2 & 0x10 != 0 } else { vc2 & 0x0F != 0 };
        // 768x512 の高解像度で使えるグラフィック画面は、公式には 16 色（実画面 1024x1024）だけ。
        // コーエーの作品（伊忍道、ランペルール、大航海時代）は、768x512 のまま CRTC とビデオコントローラを
        // 65536 色に切り替えて、グラフィック VRAM を 512KB の作業用メモリとして使う。表示ビットは入ったままなので、
        // そのまま描くとメモリの中身が背景に見えてしまう。ここでは「この組み合わせではグラフィック画面は出ない」
        // として扱う（実機での見え方は確かめられていない。推定）。
        // 同じ設定でも、水平の表示幅を 512 ドットにしたもの（正方形の画素の 512x512・65536 色。
        // 060turbo のドライバディスクのマンデルブロ集合のデモが使う）は、ふつうに表示する。
        if self.crtc[20] & 0x13 == 0x12 && self.vc0 & 7 == 3 && w > 512 {
            gr_on = false;
        }
        let tx_on = vc2 & 0x20 != 0;
        let sp_on = vc2 & 0x40 != 0 && self.bgr[4] & 0x200 != 0 && w <= 512;

        if gr_on {
            self.graphic_line(y, w);
            // AH（レジスタ 3 の D14）：グラフィック画面を、テキスト（スプライト）パレット 0 番の色と半透明にする
            // （X68000 テクニカルデータブック p.65〜66）
            if vc2 & 0x4000 != 0 {
                let t = self.pal[256];
                for x in 0..w {
                    if self.gr_flag[x] != 0 {
                        self.gr_col[x] = avg16(self.gr_col[x], t);
                    }
                }
            }
        }
        if tx_on {
            self.text_line(y, w);
        }
        if sp_on {
            self.sprite_line(y, w);
        }
        // 優先順位。数字が小さいほど手前。3 は決められていない値で、2 と同じ（いちばん奥）になる。
        // 同じ値が重なったときは、手前からテキスト、スプライト、グラフィックの順
        // （サンダーフォース II はスプライト 3・グラフィック 2 にして、機体を地形の手前に出している）。
        let sp_pri = ((self.vc1 >> 12) & 3).min(2);
        let tx_pri = ((self.vc1 >> 10) & 3).min(2);
        let gr_pri = ((self.vc1 >> 8) & 3).min(2);
        let mut order: [(u16, u8, bool); 3] = [(tx_pri, 1, tx_on), (sp_pri, 0, sp_on), (gr_pri, 2, gr_on)];
        order.sort_by_key(|e| e.0);

        // レイヤーどうしを重ねるときは、パレットを引いたあとの色が $0000 の画素も透明になる
        // （パレットを $0000 にして絵を隠すソフトがある。見える黒は $0001）。
        // いちばん奥のレイヤーは下に何もないので、$0000 の画素はそのまま黒で出る
        // （OS-9 のウィンドウは、テキスト画面だけを出して文字をパレット $0000 の黒で描く）。
        // テキストは、グラフィックより手前にあるときだけ。スプライトの上では $0000 も黒で出る
        // （演奏ソフトの SCM は、スプライトで描いた枠の上に、曲の一覧をパレット $0000 の黒い文字で書く）。
        let bottom = order.iter().rev().find(|e| e.2).map(|e| e.1);
        let place = |id: u8| order.iter().position(|e| e.1 == id);
        if tx_on && gr_on && place(1) < place(2) {
            for x in 0..w {
                if self.tx_col[x] == 0 {
                    self.tx_op[x] = 0;
                }
            }
        }
        if sp_on && bottom != Some(0) {
            for x in 0..w {
                if self.sp_col[x] == 0 {
                    self.sp_op[x] = 0;
                }
            }
        }
        if gr_on && bottom != Some(2) {
            for x in 0..w {
                // 半透明・特殊プライオリティの画素は、輝度ビットを落とした色を持っているので除く
                if self.gr_flag[x] == GF_OPAQUE && self.gr_col[x] == 0 {
                    self.gr_flag[x] = 0;
                }
            }
        }

        // いちばん奥の有効なレイヤーは、透明色もそのパレット 0 番の色で塗られる
        let mut backdrop = 0u16;
        for e in order.iter().rev() {
            if e.2 {
                backdrop = if e.1 != 2 {
                    self.pal[256]
                } else if self.vc0 & 3 == 3 {
                    // 65536 色モードでは、0 番も上位・下位を別々に引いた色
                    self.pal64k(0)
                } else {
                    self.pal[0]
                };
                break;
            }
        }
        let out = &mut self.out[..w];
        if order.iter().rev().find(|e| e.2).map(|e| e.1) == Some(0) {
            // スプライト面がいちばん奥のときは、何も出ない画素も BG の色番号の色になる
            out.copy_from_slice(&self.sp_col[..w]);
        } else {
            out.fill(backdrop);
        }

        let exon = vc2 & 0x5000 == 0x1000; // AH を立てると、ほかの特殊モードは働かない（Inside X68000 p.210）
        let half = vc2 & 0x0800 != 0;
        let half_tx = exon && half && vc2 & 0x0100 != 0;

        for e in order.iter().rev() {
            if !e.2 {
                continue;
            }
            match e.1 {
                0 => {
                    for x in 0..w {
                        if self.sp_op[x] != 0 {
                            out[x] = self.sp_col[x];
                        }
                    }
                }
                1 => {
                    for x in 0..w {
                        if self.tx_op[x] != 0 {
                            out[x] = self.tx_col[x];
                        }
                    }
                }
                _ => {
                    if half_tx {
                        for x in 0..w {
                            let f = self.gr_flag[x];
                            if f & GF_HALF_TX != 0 {
                                out[x] = avg16(self.gr_col[x], out[x]);
                            } else if f & GF_OPAQUE != 0 {
                                out[x] = self.gr_col[x];
                            }
                        }
                    } else {
                        for x in 0..w {
                            if self.gr_flag[x] & GF_OPAQUE != 0 {
                                out[x] = self.gr_col[x];
                            }
                        }
                    }
                }
            }
        }
        // 特殊プライオリティの画素は、ほかのどのレイヤーよりも手前に出る
        if gr_on && exon && !half {
            for x in 0..w {
                if self.gr_flag[x] & GF_SPECIAL != 0 {
                    out[x] = self.gr_col[x];
                }
            }
        }
        // テキストやスプライトがグラフィックより手前にあるときは、半透明にせず、ふつうに上へ重ねる
        // （データブック p.66、Inside X68000 p.208）

        let dst = &mut self.fb[row * FB_STRIDE..row * FB_STRIDE + w];
        for x in self.clip..w {
            dst[x] = self.lut[out[x] as usize];
        }
    }

    fn text_line(&mut self, y: usize, w: usize) {
        let sx = (self.crtc[10] & 0x3FF) as usize;
        let ty = (y + (self.crtc[11] & 0x3FF) as usize) & 1023;
        let row = ty * 128;
        let t = &self.tvram;
        let mut x = 0usize;
        while x < w {
            let tx = (x + sx) & 1023;
            let b = row + (tx >> 3);
            let p0 = t[b];
            let p1 = t[0x20000 + b];
            let p2 = t[0x40000 + b];
            let p3 = t[0x60000 + b];
            let bit0 = tx & 7;
            let n = (8 - bit0).min(w - x);
            if p0 | p1 | p2 | p3 == 0 {
                for i in 0..n {
                    self.tx_op[x + i] = 0;
                }
            } else {
                for i in 0..n {
                    let sh = 7 - (bit0 + i);
                    let c = ((p0 >> sh) & 1) | (((p1 >> sh) & 1) << 1) | (((p2 >> sh) & 1) << 2) | (((p3 >> sh) & 1) << 3);
                    self.tx_op[x + i] = c;
                    self.tx_col[x + i] = self.pal[256 + c as usize];
                }
            }
            x += n;
        }
    }

    /// 65536 色モードのパレット変換。画素の上位・下位バイトで別々にパレットを引く。
    #[inline]
    fn pal64k(&self, v: u16) -> u16 {
        let lo = (v & 0xFF) as usize;
        let hi = (v >> 8) as usize;
        let pb = |i: usize| -> u16 {
            // i は $E82000 からのバイト位置
            let w = self.pal[(i >> 1) & 0xFF];
            if i & 1 == 0 {
                w >> 8
            } else {
                w & 0xFF
            }
        };
        // パレットのバイト位置は「値の上位 7 ビット・上位/下位の別・値の最下位ビット」。
        // 下位バイトは偶数番のワード、上位バイトは奇数番のワードを引く。
        (pb(((hi & 0xFE) << 1) | 2 | (hi & 1)) << 8) | pb(((lo & 0xFE) << 1) | (lo & 1))
    }

    fn graphic_line(&mut self, y: usize, w: usize) {
        let vc2 = self.vc2;
        let exon = vc2 & 0x5000 == 0x1000; // AH を立てると、ほかの特殊モードは働かない（Inside X68000 p.210）
        let half = vc2 & 0x0800 != 0;
        let gg = exon && half && vc2 & 0x0200 != 0;
        let gt = exon && half && vc2 & 0x0100 != 0;
        let special = exon && !half;
        let g = &self.gvram;

        if self.vc0 & 4 != 0 {
            // 1024×1024、16 色
            let sx = (self.crtc[12] & 0x3FF) as usize;
            let yy = (y + (self.crtc[13] & 0x3FF) as usize) & 1023;
            let row = (yy & 511) * 512;
            for x in 0..w {
                let xx = (x + sx) & 1023;
                // 4 つの区画に出す VRAM は、レジスタ 1 の下位 8 ビットで決まる（Inside X68000 p.194）
                let page = (self.vc1 >> ((((yy >> 9) << 1) | (xx >> 9)) * 2)) & 3;
                let c = (g[row + (xx & 511)] >> (page * 4)) & 15;
                self.gr_flag[x] = if c != 0 { GF_OPAQUE } else { 0 };
                self.gr_col[x] = self.pal[c as usize];
            }
            return;
        }

        match self.vc0 & 3 {
            0 => {
                // 16 色 × 4 ページ。優先順位の枠 s（0 が手前）に入るページは vc1 で決まる。
                let mut rows = [0usize; 4];
                let mut sxs = [0usize; 4];
                let mut shs = [0u32; 4];
                let mut ons = [false; 4];
                for s in 0..4 {
                    let page = ((self.vc1 >> (s * 2)) & 3) as usize;
                    sxs[s] = (self.crtc[12 + page * 2] & 511) as usize;
                    rows[s] = ((y + (self.crtc[13 + page * 2] & 511) as usize) & 511) * 512;
                    shs[s] = page as u32 * 4;
                    ons[s] = vc2 & (1 << s) != 0;
                }
                for x in 0..w {
                    let mut idx = [0u16; 4];
                    for s in 0..4 {
                        if ons[s] {
                            idx[s] = (g[rows[s] + ((x + sxs[s]) & 511)] >> shs[s]) & 15;
                        }
                    }
                    let c0 = idx[0];
                    let lower = if idx[1] != 0 { idx[1] } else if idx[2] != 0 { idx[2] } else { idx[3] };
                    let (col, flag) = if c0 != 0 {
                        if special && c0 & 1 != 0 {
                            (self.pal[(c0 & !1) as usize], GF_OPAQUE | GF_SPECIAL)
                        } else if (gg || gt) && c0 & 1 != 0 {
                            let base = self.pal[(c0 & !1) as usize];
                            let mut col = base;
                            let mut f = GF_OPAQUE;
                            if gg && lower != 0 {
                                col = avg16(base, self.pal[lower as usize]);
                            }
                            if gt {
                                f |= GF_HALF_TX;
                            }
                            (col, f)
                        } else {
                            (self.pal[c0 as usize], GF_OPAQUE)
                        }
                    } else if lower != 0 {
                        (self.pal[lower as usize], GF_OPAQUE)
                    } else {
                        (0, 0)
                    };
                    self.gr_col[x] = col;
                    self.gr_flag[x] = flag;
                }
            }
            1 | 2 => {
                // 256 色 × 2 画面。優先順位の枠 s（0 が手前）ごとに、vc1 で決まるページから 4 ビットずつ取り、
                // 枠 0・1 で手前の画面、枠 2・3 で奥の画面の 8 ビットを作る。表示のオン・オフ（vc2）も枠ごと。
                let mut rows = [0usize; 4];
                let mut sxs = [0usize; 4];
                let mut shs = [0u32; 4];
                let mut ons = [false; 4];
                for s in 0..4 {
                    let page = ((self.vc1 >> (s * 2)) & 3) as usize;
                    sxs[s] = (self.crtc[12 + page * 2] & 511) as usize;
                    rows[s] = ((y + (self.crtc[13 + page * 2] & 511) as usize) & 511) * 512;
                    shs[s] = page as u32 * 4;
                    ons[s] = vc2 & (1 << s) != 0;
                }
                for x in 0..w {
                    let mut nib = [0u16; 4];
                    for s in 0..4 {
                        if ons[s] {
                            nib[s] = (g[rows[s] + ((x + sxs[s]) & 511)] >> shs[s]) & 15;
                        }
                    }
                    let c0 = nib[0] | (nib[1] << 4);
                    let lower = nib[2] | (nib[3] << 4);
                    let (col, flag) = if c0 != 0 {
                        if special && c0 & 1 != 0 {
                            (self.pal[(c0 & !1) as usize], GF_OPAQUE | GF_SPECIAL)
                        } else if (gg || gt) && c0 & 1 != 0 {
                            let base = self.pal[(c0 & !1) as usize];
                            let mut col = base;
                            let mut f = GF_OPAQUE;
                            if gg && lower != 0 {
                                col = avg16(base, self.pal[lower as usize]);
                            }
                            if gt {
                                f |= GF_HALF_TX;
                            }
                            (col, f)
                        } else {
                            (self.pal[c0 as usize], GF_OPAQUE)
                        }
                    } else if lower != 0 {
                        (self.pal[lower as usize], GF_OPAQUE)
                    } else {
                        (0, 0)
                    };
                    self.gr_col[x] = col;
                    self.gr_flag[x] = flag;
                }
            }
            _ => {
                // 65536 色
                let sx = (self.crtc[12] & 511) as usize;
                let row = ((y + (self.crtc[13] & 511) as usize) & 511) * 512;
                // 実際は 4 ビットずつ 4 つの VRAM の組み合わせで、表示位置（R12〜R19）と組み合わせ方
                // （レジスタ 1 の下位 8 ビット）は別々に決まる（Inside X68000 p.192〜194）
                let plain = self.vc1 & 0xFF == 0xE4
                    && (1..4).all(|p| (self.crtc[12 + p * 2] ^ self.crtc[12]) & 511 == 0 && (self.crtc[13 + p * 2] ^ self.crtc[13]) & 511 == 0);
                for x in 0..w {
                    let v = if plain {
                        g[row + ((x + sx) & 511)]
                    } else {
                        (0..4).fold(0u16, |v, s| {
                            let p = ((self.vc1 >> (s * 2)) & 3) as usize;
                            let py = (y + (self.crtc[13 + p * 2] & 511) as usize) & 511;
                            let px = (x + (self.crtc[12 + p * 2] & 511) as usize) & 511;
                            v | ((g[py * 512 + px] >> (p * 4)) & 15) << (s * 4)
                        })
                    };
                    if v == 0 {
                        self.gr_flag[x] = 0;
                        self.gr_col[x] = 0;
                    } else {
                        let c = self.pal64k(v);
                        let mut f = GF_OPAQUE;
                        if c & 1 != 0 {
                            if special {
                                f |= GF_SPECIAL;
                            } else if gt {
                                f |= GF_HALF_TX;
                            }
                        }
                        self.gr_flag[x] = f;
                        self.gr_col[x] = if f != GF_OPAQUE { c & !1 } else { c };
                    }
                }
            }
        }
    }

    fn sprite_line(&mut self, y: usize, w: usize) {
        let res = self.bg_reg[8];
        let big = res & 3 != 0; // 16×16 の BG（横 512 ドット）
        let bg_w: usize = if big { 512 } else { 256 };
        // 画面が 512 ドット幅でスプライト面が 256 ドットのときは、1 ドットが 2 倍の幅になる
        let hscale = if w > 256 + 128 && !big { 2 } else { 1 };
        let vdouble = self.fb_h > 256 + 64 && res & 0x0C == 0;
        let sy = if vdouble { y / 2 } else { y } as i32;
        let hadj = ((self.bg_reg[6] & 0xFF) as i32 - ((self.crtc[2] & 0xFF) as i32 + 4)) * 8;
        let vadj = {
            let d = (self.bg_reg[7] & 0x3FF) as i32 - (self.crtc[6] & 0x3FF) as i32;
            if res & 0x0C != 0 || !self.hf31 {
                d
            } else {
                d / 2
            }
        };
        let ly = sy - vadj;
        let n = (w / hscale).min(bg_w + 32).min(FB_STRIDE);

        // スプライト。番号の小さいものが手前（SP0 > SPn > SP127。Technical Data Book p.35）。優先順位（PRW）は
        // BG との間の決まりで（同 p.41）、スプライトどうしには使わない。パックマニアは、PRW の違う
        // スプライトを重ねていて、PRW を先に見ると、手前のキャラクターに奥の絵の線が出る。
        // 1 ラスタに出せるのは 32 枚まで（`sprite_limit`）。番号順に数え、横が画面の外のものも数に入る。
        let mut left = if self.sprite_limit { SPRITES_PER_RASTER } else { usize::MAX };
        let buf_len = FB_STRIDE + 64;
        self.sp_pix[..buf_len].fill(0);
        for i in 0..128usize {
            let spr = &self.spr_hist[2][i * 4..i * 4 + 4];
            let prw = (spr[3] & 3) as u8;
            if prw == 0 {
                continue;
            }
            let spy = (spr[1] & 0x3FF) as i32;
            let mut dy = ly + 16 - spy;
            if !(0..16).contains(&dy) {
                continue;
            }
            if left == 0 {
                break;
            }
            left -= 1;
            let ctrl = spr[2];
            if ctrl & 0x8000 != 0 {
                dy = 15 - dy;
            }
            let hflip = ctrl & 0x4000 != 0;
            let color = ((ctrl >> 8) & 15) as u8;
            let pat = (ctrl & 0xFF) as usize * 128;
            let spx = (spr[0] & 0x3FF) as usize;
            for px in 0..16usize {
                let bx = spx + px;
                if bx >= buf_len || self.sp_pix[bx] != 0 {
                    continue;
                }
                let sxp = if hflip { 15 - px } else { px };
                let off = pat + (sxp >> 3) * 64 + ((dy as usize) >> 3) * 32 + ((dy as usize) & 7) * 4 + ((sxp & 7) >> 1);
                let b = self.pcg[off];
                let pix = if sxp & 1 == 0 { b >> 4 } else { b & 15 };
                if pix != 0 {
                    self.sp_pix[bx] = (color << 4) | pix;
                    self.sp_prw[bx] = prw;
                }
            }
        }

        let ctrl = self.bg_reg[4];
        let bg0_on = ctrl & 1 != 0;
        let bg1_on = ctrl & 8 != 0 && !big;
        let bg0_area = 0x4000 + (((ctrl >> 1) & 1) as usize) * 0x2000;
        let bg1_area = 0x4000 + (((ctrl >> 4) & 1) as usize) * 0x2000;
        let bg0x = (self.bg_reg[0] & 0x3FF) as i32;
        let bg0y = (self.bg_reg[1] & 0x3FF) as i32;
        let bg1x = (self.bg_reg[2] & 0x3FF) as i32;
        let bg1y = (self.bg_reg[3] & 0x3FF) as i32;

        for x in 0..n {
            let lx = x as i32 - hadj;
            let mut c: u8 = 0;
            let sidx = lx + 16;
            let (sp, prw) = if sidx >= 0 && (sidx as usize) < buf_len {
                let s = self.sp_pix[sidx as usize];
                (s, if s != 0 { self.sp_prw[sidx as usize] } else { 0 })
            } else {
                (0, 0)
            };
            // 何も出ない画素でも、BG の色番号（パレットブロック × 16）は残る。スプライト面がいちばん奥のときは
            // その色で塗られる（スーパーハングオンの空は、色番号 0 の画素と、パレットだけ指定した空のタイルで描かれている）。
            // BG が 2 面とも出ているときは BG1 の色番号が先で、それが 0 なら BG0 の色番号になる。
            let mut under: u8 = 0;
            if prw == 3 {
                c = sp;
            }
            if c == 0 && bg0_on {
                let v = self.bg_pixel(bg0_area, lx + bg0x, ly + bg0y, big);
                if v & 15 != 0 {
                    c = v;
                } else {
                    under = v;
                }
            }
            if c == 0 && prw == 2 {
                c = sp;
            }
            if c == 0 && bg1_on {
                let v = self.bg_pixel(bg1_area, lx + bg1x, ly + bg1y, false);
                if v & 15 != 0 {
                    c = v;
                } else if v != 0 {
                    under = v;
                }
            }
            if c == 0 && prw == 1 {
                c = sp;
            }
            let col = self.pal[256 + (if c != 0 { c } else { under }) as usize];
            for k in 0..hscale {
                let ox = x * hscale + k;
                if ox < w {
                    self.sp_op[ox] = c;
                    self.sp_col[ox] = col;
                }
            }
        }
        for ox in n * hscale..w {
            self.sp_op[ox] = 0;
            self.sp_col[ox] = self.pal[256];
        }
    }

    /// BG の 1 画素の色番号（上位 4 ビットがパレットブロック）。下位 4 ビットが 0 なら透明。
    #[inline]
    fn bg_pixel(&self, area: usize, x: i32, y: i32, big: bool) -> u8 {
        if big {
            let x = (x & 1023) as usize;
            let y = (y & 1023) as usize;
            let e = area + ((y >> 4) * 64 + (x >> 4)) * 2;
            let ent = ((self.pcg[e] as u16) << 8) | self.pcg[e + 1] as u16;
            let mut px = x & 15;
            let mut py = y & 15;
            if ent & 0x4000 != 0 {
                px = 15 - px;
            }
            if ent & 0x8000 != 0 {
                py = 15 - py;
            }
            let off = (ent & 0xFF) as usize * 128 + (px >> 3) * 64 + (py >> 3) * 32 + (py & 7) * 4 + ((px & 7) >> 1);
            let b = self.pcg[off];
            let pix = if px & 1 == 0 { b >> 4 } else { b & 15 };
            ((((ent >> 8) & 15) as u8) << 4) | pix
        } else {
            let x = (x & 511) as usize;
            let y = (y & 511) as usize;
            let e = area + ((y >> 3) * 64 + (x >> 3)) * 2;
            let ent = ((self.pcg[e] as u16) << 8) | self.pcg[e + 1] as u16;
            let mut px = x & 7;
            let mut py = y & 7;
            if ent & 0x4000 != 0 {
                px = 7 - px;
            }
            if ent & 0x8000 != 0 {
                py = 7 - py;
            }
            let off = (ent & 0xFF) as usize * 32 + py * 4 + (px >> 1);
            let b = self.pcg[off];
            let pix = if px & 1 == 0 { b >> 4 } else { b & 15 };
            ((((ent >> 8) & 15) as u8) << 4) | pix
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 256×256（31kHz）で、パターン n を色番号 n（1〜15）で塗りつぶし、パレットは番号そのままにする
    /// 実機のモニタでの大きさ（XM6 TypeG の表示を測った値と比べる）
    #[test]
    fn place_on_monitor() {
        // CRTC の R00〜R08 と R20、横の幅、縦の高さ、左、上（%）
        for (r, hrl, want) in [
            ([137u16, 14, 28, 124, 567, 5, 40, 552, 27], 0x316u16, [100.0f32, 100.0, 0.0, 0.0]),
            ([45, 4, 6, 38, 567, 5, 40, 552, 27], 0x110, [100.0, 100.0, 0.0, 0.0]),
            ([45, 4, 6, 38, 567, 5, 72, 520, 27], 0x110, [100.0, 88.0, 0.0, 6.0]),
            ([75, 3, 17, 57, 259, 2, 28, 252, 44], 0x101, [62.0, 88.0, 19.0, 8.0]),
            ([75, 3, 13, 61, 259, 2, 28, 252, 44], 0x101, [75.0, 88.0, 13.0, 8.0]),
            ([37, 1, 0, 32, 259, 2, 16, 256, 36], 0x100, [100.0, 94.0, 0.0, 3.0]),
            ([91, 9, 20, 77, 567, 5, 40, 552, 27], 0x11, [89.0, 100.0, 5.0, 0.0]),
            ([45, 4, 6, 38, 524, 5, 52, 500, 27], 0x110, [100.0, 88.0, 0.0, 7.0]),
        ] {
            let mut v = screen();
            v.crtc[..9].copy_from_slice(&r);
            v.crtc[20] = hrl;
            v.update_timing();
            let p = v.place();
            for (a, b) in [p[2], p[3], p[0], p[1]].iter().zip(want) {
                assert!((a * 100.0 - b).abs() < 1.6, "{:?} {:?} {:?}", r, p, want);
            }
        }
    }

    fn screen() -> Video {
        let mut v = Video::new();
        for (r, d) in [(0, 0x2D), (1, 4), (2, 6), (3, 0x26), (4, 0x237), (5, 5), (6, 0x28), (7, 0x228), (20, 0x10)] {
            v.crtc[r] = d;
        }
        v.bgr[6] = 10;
        v.bgr[7] = 0x28;
        v.bgr[4] = 0x200;
        for n in 1..16 {
            v.pcg[n * 128..(n + 1) * 128].fill(n as u8 * 0x11);
        }
        for i in 0..256 {
            v.pal[256 + i] = i as u16;
        }
        v.update_timing();
        v
    }
    fn put(v: &mut Video, n: usize, x: u16, y: u16, pat: u16, prw: u16) {
        v.spr[n * 4..n * 4 + 4].copy_from_slice(&[x, y, pat, prw]);
    }

    /// いまのレジスタで 0 ライン目を作る
    fn line(v: &mut Video) {
        v.after_load();
        v.sprite_line(0, 256);
    }

    #[test]
    fn page_switch_in_the_middle_of_a_raster() {
        // 768×512、256 色 2 画面。左は画面 0、x=512 から右は画面 1
        let mut v = Video::new();
        v.crtc[0] = 0x89;
        v.crtc[2] = 0x1C;
        v.crtc[3] = 0x7C;
        v.crtc[6] = 0x28;
        v.crtc[7] = 0x228;
        v.crtc[20] = 0x116;
        v.vc0 = 1;
        v.vc1 = 0x12E4;
        v.vc2 = 0x0003;
        v.fb_w = 768;
        v.fb_h = 512;
        v.gvram.fill(0x2211); // 画面 0 は $11、画面 1 は $22
        v.pal[0x11] = 0xF800;
        v.pal[0x22] = 0x07C0;
        v.raster = 0x28 + 1 + 100;
        v.render_raster();
        let at = |v: &Video, x: usize| v.fb[100 * FB_STRIDE + x];
        let (a, b) = (v.lut[0xF800], v.lut[0x07C0]);
        assert_eq!([at(&v, 0), at(&v, 767)], [a, a]);
        v.vc_write_at(0xE82601, 0x0C, Some(515)); // 16 ドット単位なので 512 から
        assert_eq!(at(&v, 600), a);
        v.vc_write_at(0xE82601, 0x03, Some(640));
        assert_eq!([at(&v, 511), at(&v, 512), at(&v, 700)], [a, b, b]);
        v.finish_split();
        assert_eq!([at(&v, 511), at(&v, 512), at(&v, 639), at(&v, 640), at(&v, 767)], [a, b, b, a, a]);
    }

    #[test]
    fn bg_scroll_waits_for_the_next_line() {
        let mut v = screen();
        v.latch_bg();
        v.sprite_write(0xEB0801, 5);
        assert_eq!(v.bg_reg[0], 0);
        v.latch_bg();
        assert_eq!(v.bg_reg[0], 5);
    }

    #[test]
    fn bg_change_inside_a_doubled_line() {
        let mut v = screen();
        v.update_timing();
        (v.fb_w, v.fb_h) = (256, 256);
        v.contrast = 15;
        v.build_lut();
        v.latch_sprites();
        v.vc2 = 0x40;
        v.pcg[0x4000..0x8000].fill(0); // BG のテキストは全部 0 番の模様
        v.pcg[..32].fill(0x11);
        v.pal[256] = 0;
        v.pal[257] = 0xFFFE;
        let at = |v: &Video, y: usize| v.fb[y * FB_STRIDE + 8] & 0xFF;
        let mut run = |on: [bool; 2]| {
            for (k, on) in on.into_iter().enumerate() {
                v.bgr[4] = 0x200 | on as u16;
                v.latch_bg();
                v.raster = 0x29 + 20 + k as u32;
                v.render_raster();
            }
            at(&v, 10)
        };
        let (full, none) = (run([true, true]), run([false, false]));
        assert!(full > none, "{full} {none}");
        let half = (full + none) / 2;
        assert!(run([true, false]).abs_diff(half) <= 1);
        assert!(run([false, true]).abs_diff(half) <= 1);
        // 前の行の組の設定は引きずらない
        assert_eq!(run([true, true]), full);
    }

    #[test]
    fn sprite_change_appears_on_third_line() {
        let mut v = screen();
        put(&mut v, 0, 16, 16, 1, 1);
        line(&mut v);
        v.sprite_write(0xEB0005, 2); // パターンを 2 に
        let mut seen = Vec::new();
        for y in 0..5 {
            v.latch_sprites();
            v.sprite_line(y, 256);
            seen.push(v.sp_col[0]);
        }
        assert_eq!(seen, [1, 1, 2, 2, 2]);
    }

    #[test]
    fn sprite_order_is_number() {
        let mut v = screen();
        put(&mut v, 0, 16, 16, 1, 1);
        put(&mut v, 1, 16, 16, 2, 3);
        put(&mut v, 2, 16, 16, 3, 3);
        line(&mut v);
        assert_eq!(v.sp_col[0], 1); // 優先順位が低くても、番号の小さいものが手前
        v.spr[3] = 0;
        line(&mut v);
        assert_eq!(v.sp_col[0], 2);
    }

    #[test]
    fn sprites_per_raster() {
        let mut v = screen();
        for i in 0..40 {
            // 先頭の 4 枚は画面の外。それも数に入る
            put(&mut v, i, if i < 4 { 0 } else { 16 + (i as u16 - 4) * 6 }, 16, 1, 1);
        }
        let last = |v: &mut Video, i: usize| {
            line(v);
            v.sp_op[(i - 4) * 6 + 12] & 15
        };
        assert_eq!(last(&mut v, 31), 1);
        assert_eq!(v.sp_op[27 * 6 + 16], 0); // 33 枚目からは出ない
        v.sprite_limit = false;
        line(&mut v);
        assert_eq!(v.sp_op[27 * 6 + 16], 1);
        // 優先順位 0（出さない）は数に入らない
        v.sprite_limit = true;
        for i in 0..8 {
            v.spr[i * 4 + 3] = 0;
        }
        assert_eq!(last(&mut v, 39), 1);
    }

    #[test]
    fn black_text_over_sprites() {
        // 文字の色 $0000 は、スプライトの上では黒、グラフィックの上では透明
        for (vc1, black) in [(0x24E4u16, true), (0x21E4, false)] {
            let mut v = screen();
            v.vc1 = vc1;
            v.vc2 = 0x7F;
            v.bgr[4] = 0x200 | 1;
            for i in 0..4096 {
                v.pcg[0x4000 + i * 2] = 5;
            }
            v.pal[0x50] = 0;
            v.pal[256 + 0x50] = 0x1234;
            v.pal[256] = 0x0842;
            v.pal[257] = 0;
            v.tvram.fill(0);
            v.tvram[..0x20000].fill(0xFF);
            v.after_load();
            v.compose(0, 0);
            assert_eq!(v.tx_op[0] != 0, black, "{vc1:04X}");
        }
    }

    #[test]
    fn color_behind_transparent_bg() {
        let mut v = screen();
        v.bgr[4] = 0x200 | 0x10 | 9; // BG0・BG1 とも表示。BG1 はテキスト 1
        for i in 0..4096 {
            v.pcg[0x4000 + i * 2] = 5;
        }
        line(&mut v);
        assert_eq!(v.sp_col[0], 0x50); // BG1 の色番号が 0 なら、BG0 の色番号
        for i in 0..4096 {
            v.pcg[0x6000 + i * 2] = 7;
        }
        line(&mut v);
        assert_eq!(v.sp_col[0], 0x70);
        assert_eq!(v.sp_op[0], 0);
    }

    #[test]
    fn r00_lowest_bit_is_one() {
        let mut v = screen();
        let mut t = [0; 3];
        for (i, n) in [0x2Cu8, 0x2D, 0x2E].into_iter().enumerate() {
            v.crtc_write(0xE80001, n);
            t[i] = v.line_ns;
        }
        assert_eq!(t[0], t[1]);
        assert!(t[2] > t[1]);
    }
}
