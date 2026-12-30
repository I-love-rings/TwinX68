//! ジョイスティックポートにつなぐコントローラ。
//!
//! ポートの入力は 6 本（bit0〜3 = ピン 1〜4、bit5 = ピン 6、bit6 = ピン 7。押すと 0）しかないので、
//! ボタンの多いコントローラは、本体からの出力（ピン 8。8255 のポート C の bit4・bit5）で読む中身を切り替える。
//!
//! | 種類 | ピン 8 = L | ピン 8 = H |
//! | --- | --- | --- |
//! | ATARI 仕様 | 上下左右・A・B（START は左右同時、SELECT は上下同時） | 同じ |
//! | 汎用 6 ボタン | 上下左右・A・B（RUN は左右同時、SELECT は上下同時） | Z・Y・X・C・A・B |
//! | サイバースティック（デジタル） | 上下左右・A・B | スロットル上・下・C・D・E1・E2 |
//! | メガドライブ 3 ボタン | 上・下・0・0・A・START | 上下左右・B・C |
//! | メガドライブ 6 ボタン | 3 ボタンと同じ。切り替えを続けると 5 回目に Z・Y・X・MODE | |
//! | SFC + CPA001（CPSF） | 上下左右・A・B | R・Y・X・SELECT・L・START |
//! | MD 6 ボタン + CPA001 | 上下左右・B・C | Z・Y・X・MODE・A・START |
//! | 魔法パッド | 上下左右・C・A | 0・0・L・R・D・B |
//! | XPD-1LR | 左の十字・A・B | 右の十字・A・B |
//!
//! サイバースティック（アナログ）は、ピン 8 を H から L にすると 12 個の 4 ビットのデータを 50 マイクロ秒ごとに送る。
//! パックランド専用コントローラと BM68 専用コントローラは、ボタンを入力の線にそのままつないだもの。
//!
//! 信号の決まりは、XEiJ と XM6 の公開ソース、ktjdragon.com の「アタリ仕様ジョイスティック」の資料で確かめた。
//! メガドライブ + CPA001 の A・B・C の線と、XPD-1LR の A・B の線は資料の間で食い違いがあり、実機では確かめていない。

/// コントローラの種類
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum PadKind {
    /// つながない
    None,
    #[default]
    Atari,
    /// 汎用 6 ボタン + RUN/SELECT
    Six,
    CyberAnalog,
    CyberDigital,
    Md3,
    Md6,
    /// スーパーファミコンのパッド + CPA001（カプコン パワースティックファイターと同じ）
    CpsfSfc,
    /// メガドライブ 6 ボタンパッド + CPA001
    CpsfMd,
    Magical,
    Xpd1lr,
    Pacland,
    Bm68,
}

pub const UP: u8 = 0x01;
pub const DOWN: u8 = 0x02;
pub const LEFT: u8 = 0x04;
pub const RIGHT: u8 = 0x08;
/// ピン 6
pub const TRG_A: u8 = 0x20;
/// ピン 7
pub const TRG_B: u8 = 0x40;

/// 押しているもの。`btn` のビットの意味は種類ごとに決まっている（下の定数）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PadInput {
    /// 方向（UP などのビット。押すと 1）。XPD-1LR では左の十字
    pub dir: u8,
    /// XPD-1LR の右の十字
    pub dir2: u8,
    /// ボタン（押すと 1）
    pub btn: u16,
    /// サイバースティックの軸。左右（0 = 左）、上下（0 = 上）、スロットル（0 = 上）。中央は $80
    pub ax: [u8; 3],
}

impl Default for PadInput {
    fn default() -> Self {
        PadInput { dir: 0, dir2: 0, btn: 0, ax: [0x80; 3] }
    }
}

// ボタンの番号（PadInput::btn のビット位置）
// ATARI 仕様
pub const AT_A: u16 = 1 << 0;
pub const AT_B: u16 = 1 << 1;
pub const AT_START: u16 = 1 << 2;
pub const AT_SELECT: u16 = 1 << 3;
// 汎用 6 ボタン、メガドライブ 6 ボタン、MD + CPA001（7 番目は RUN / START、8 番目は SELECT / MODE）
pub const B6_A: u16 = 1 << 0;
pub const B6_B: u16 = 1 << 1;
pub const B6_C: u16 = 1 << 2;
pub const B6_X: u16 = 1 << 3;
pub const B6_Y: u16 = 1 << 4;
pub const B6_Z: u16 = 1 << 5;
pub const B6_START: u16 = 1 << 6;
pub const B6_MODE: u16 = 1 << 7;
// サイバースティック
pub const CY_A: u16 = 1 << 0;
pub const CY_B: u16 = 1 << 1;
pub const CY_C: u16 = 1 << 2;
pub const CY_D: u16 = 1 << 3;
pub const CY_E1: u16 = 1 << 4;
pub const CY_E2: u16 = 1 << 5;
pub const CY_START: u16 = 1 << 6;
pub const CY_SELECT: u16 = 1 << 7;
// メガドライブ 3 ボタン
pub const M3_A: u16 = 1 << 0;
pub const M3_B: u16 = 1 << 1;
pub const M3_C: u16 = 1 << 2;
pub const M3_START: u16 = 1 << 3;
// SFC + CPA001
pub const SF_A: u16 = 1 << 0;
pub const SF_B: u16 = 1 << 1;
pub const SF_X: u16 = 1 << 2;
pub const SF_Y: u16 = 1 << 3;
pub const SF_L: u16 = 1 << 4;
pub const SF_R: u16 = 1 << 5;
pub const SF_START: u16 = 1 << 6;
pub const SF_SELECT: u16 = 1 << 7;
// 魔法パッド
pub const MG_A: u16 = 1 << 0;
pub const MG_B: u16 = 1 << 1;
pub const MG_C: u16 = 1 << 2;
pub const MG_D: u16 = 1 << 3;
pub const MG_L: u16 = 1 << 4;
pub const MG_R: u16 = 1 << 5;
// XPD-1LR
pub const LR_A: u16 = 1 << 0;
pub const LR_B: u16 = 1 << 1;
// パックランド専用コントローラ
pub const PL_LEFT: u16 = 1 << 0;
pub const PL_JUMP: u16 = 1 << 1;
pub const PL_RIGHT: u16 = 1 << 2;
// BM68 専用コントローラ
pub const BM_C: u16 = 1 << 0;
pub const BM_CS: u16 = 1 << 1;
pub const BM_D: u16 = 1 << 2;
pub const BM_DS: u16 = 1 << 3;
pub const BM_E: u16 = 1 << 4;
pub const BM_HIHAT: u16 = 1 << 5;

/// サイバースティックが 4 ビットのデータを 1 つ送る時間
const CYBER_STEP_NS: u64 = 50_000;
/// メガドライブ 6 ボタンパッドが、切り替えの回数を数え直すまでの時間
const MD6_TIMEOUT_NS: u64 = 1_500_000;

/// ポート 1 つにつないだコントローラ
#[derive(Clone, Copy, Debug, Default)]
pub struct Pad {
    pub kind: PadKind,
    pub input: PadInput,
    /// ピン 8 の状態
    pin8: bool,
    /// メガドライブ 6 ボタン：ピン 8 を切り替えた回数（偶奇はピン 8 と同じ）
    page: u8,
    /// ピン 8 が最後に変わった時刻
    changed_at: u64,
    /// サイバースティック：送信を始めた時刻
    req_at: Option<u64>,
}

/// 逆向きの同時押しは無かったことにする（ボタンによる同時押しの合図と区別するため）
fn dirs(d: u8) -> u8 {
    let mut v = d & 0x0F;
    if v & (UP | DOWN) == (UP | DOWN) {
        v &= !(UP | DOWN);
    }
    if v & (LEFT | RIGHT) == (LEFT | RIGHT) {
        v &= !(LEFT | RIGHT);
    }
    v
}

/// `btn` のうち `mask` が押されていれば `bits` を返す
fn on(btn: u16, mask: u16, bits: u8) -> u8 {
    if btn & mask != 0 {
        bits
    } else {
        0
    }
}

impl Pad {
    pub fn set_kind(&mut self, kind: PadKind) {
        if self.kind != kind {
            self.kind = kind;
            self.page = self.pin8 as u8;
            self.req_at = None;
        }
    }

    /// ピン 8 が変わった
    pub fn set_pin8(&mut self, level: bool, now: u64) {
        if level == self.pin8 {
            return;
        }
        self.pin8 = level;
        // メガドライブ 6 ボタン：間が空いたら数え直す
        if now.saturating_sub(self.changed_at) > MD6_TIMEOUT_NS {
            self.page = level as u8;
        } else {
            self.page = if self.page >= 6 { 1 } else { self.page + 1 };
        }
        self.changed_at = now;
        // サイバースティック：H から L で送信を始める
        if !level {
            self.req_at = Some(now);
        }
    }

    /// ポートを読んだときの値（押すと 0）
    pub fn read(&mut self, now: u64) -> u8 {
        let i = self.input;
        let d = dirs(i.dir);
        let b = i.btn;
        let h = self.pin8;
        let pressed: u8 = match self.kind {
            PadKind::None => 0,
            PadKind::Atari => d | on(b, AT_A, TRG_A) | on(b, AT_B, TRG_B) | on(b, AT_START, LEFT | RIGHT) | on(b, AT_SELECT, UP | DOWN),
            PadKind::Six => {
                if h {
                    on(b, B6_Z, 0x01) | on(b, B6_Y, 0x02) | on(b, B6_X, 0x04) | on(b, B6_C, 0x08) | on(b, B6_A, TRG_A) | on(b, B6_B, TRG_B)
                } else {
                    d | on(b, B6_A, TRG_A) | on(b, B6_B, TRG_B) | on(b, B6_START, LEFT | RIGHT) | on(b, B6_MODE, UP | DOWN)
                }
            }
            PadKind::CyberDigital => {
                if h {
                    let up = i.ax[2] < 0x40;
                    let down = i.ax[2] > 0xC0;
                    (up as u8) | ((down as u8) << 1) | on(b, CY_C, 0x04) | on(b, CY_D, 0x08) | on(b, CY_E1, TRG_A) | on(b, CY_E2, TRG_B)
                } else {
                    d | on(b, CY_A, TRG_A) | on(b, CY_B, TRG_B) | on(b, CY_START, LEFT | RIGHT) | on(b, CY_SELECT, UP | DOWN)
                }
            }
            PadKind::CyberAnalog => return self.read_cyber(now),
            PadKind::Md3 => {
                if h {
                    d | on(b, M3_B, TRG_A) | on(b, M3_C, TRG_B)
                } else {
                    (d & (UP | DOWN)) | LEFT | RIGHT | on(b, M3_A, TRG_A) | on(b, M3_START, TRG_B)
                }
            }
            PadKind::Md6 => {
                if now.saturating_sub(self.changed_at) > MD6_TIMEOUT_NS {
                    self.page = h as u8;
                }
                let low = on(b, B6_A, TRG_A) | on(b, B6_START, TRG_B);
                let high = on(b, B6_B, TRG_A) | on(b, B6_C, TRG_B);
                match self.page {
                    0 | 2 => (d & (UP | DOWN)) | LEFT | RIGHT | low,
                    4 => 0x0F | low,
                    5 => on(b, B6_Z, 0x01) | on(b, B6_Y, 0x02) | on(b, B6_X, 0x04) | on(b, B6_MODE, 0x08) | high,
                    6 => low,
                    _ => d | high,
                }
            }
            PadKind::CpsfSfc => {
                if h {
                    on(b, SF_R, 0x01) | on(b, SF_Y, 0x02) | on(b, SF_X, 0x04) | on(b, SF_SELECT, 0x08) | on(b, SF_L, TRG_A) | on(b, SF_START, TRG_B)
                } else {
                    d | on(b, SF_A, TRG_A) | on(b, SF_B, TRG_B)
                }
            }
            PadKind::CpsfMd => {
                if h {
                    on(b, B6_Z, 0x01) | on(b, B6_Y, 0x02) | on(b, B6_X, 0x04) | on(b, B6_MODE, 0x08) | on(b, B6_A, TRG_A) | on(b, B6_START, TRG_B)
                } else {
                    d | on(b, B6_B, TRG_A) | on(b, B6_C, TRG_B)
                }
            }
            PadKind::Magical => {
                if h {
                    UP | DOWN | on(b, MG_L, 0x04) | on(b, MG_R, 0x08) | on(b, MG_D, TRG_A) | on(b, MG_B, TRG_B)
                } else {
                    d | on(b, MG_C, TRG_A) | on(b, MG_A, TRG_B)
                }
            }
            PadKind::Xpd1lr => (if h { dirs(i.dir2) } else { d }) | on(b, LR_A, TRG_A) | on(b, LR_B, TRG_B),
            PadKind::Pacland => (d & (LEFT | RIGHT)) | on(b, PL_LEFT, LEFT) | on(b, PL_RIGHT, RIGHT) | on(b, PL_JUMP, TRG_A),
            PadKind::Bm68 => on(b, BM_C, 0x08) | on(b, BM_CS, 0x04) | on(b, BM_D, TRG_B) | on(b, BM_DS, TRG_A) | on(b, BM_E, 0x02) | on(b, BM_HIHAT, 0x01),
        };
        !pressed
    }

    /// サイバースティック（アナログ）。bit6 = ACK（送っているあいだは 0）、bit5 = L/H（偶数番目が 0）、bit0〜3 = データ。
    fn read_cyber(&mut self, now: u64) -> u8 {
        let Some(t0) = self.req_at else {
            return 0xFF;
        };
        let k = now.saturating_sub(t0) / CYBER_STEP_NS;
        if k >= 12 {
            self.req_at = None;
            return 0xFF;
        }
        let i = self.input;
        let b = i.btn;
        // ボタンは押すと 0
        let nib = |m3: u16, m2: u16, m1: u16, m0: u16| -> u8 { 0x0F & !(on(b, m3, 8) | on(b, m2, 4) | on(b, m1, 2) | on(b, m0, 1)) };
        let data = match k {
            0 => nib(CY_A, CY_B, CY_C, CY_D),
            1 => nib(CY_E1, CY_E2, CY_START, CY_SELECT),
            2 => i.ax[1] >> 4,
            3 => i.ax[0] >> 4,
            4 => i.ax[2] >> 4,
            5 => 0x8,
            6 => i.ax[1] & 0x0F,
            7 => i.ax[0] & 0x0F,
            8 => i.ax[2] & 0x0F,
            9 => 0x0,
            // A・B と A'・B'（同じボタン）
            10 => nib(CY_A, CY_B, CY_A, CY_B),
            _ => 0x0F,
        };
        0x90 | (((k & 1) as u8) << 5) | data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(kind: PadKind, dir: u8, btn: u16) -> Pad {
        Pad { kind, input: PadInput { dir, btn, ..Default::default() }, ..Default::default() }
    }

    #[test]
    fn atari() {
        let mut p = pad(PadKind::Atari, UP | RIGHT, AT_A);
        assert_eq!(p.read(0), !(UP | RIGHT | TRG_A));
        p.input = PadInput { btn: AT_START | AT_B, ..Default::default() };
        assert_eq!(p.read(0), !(LEFT | RIGHT | TRG_B));
        // ピン 8 を変えても同じ
        p.set_pin8(true, 10);
        assert_eq!(p.read(20), !(LEFT | RIGHT | TRG_B));
        assert_eq!(pad(PadKind::None, UP, AT_A).read(0), 0xFF);
    }

    #[test]
    fn md3_and_cpsf() {
        let mut p = pad(PadKind::Md3, LEFT, M3_A | M3_C);
        assert_eq!(p.read(0), !(LEFT | RIGHT | TRG_A));
        p.set_pin8(true, 1);
        assert_eq!(p.read(2), !(LEFT | TRG_B));

        let mut p = pad(PadKind::CpsfSfc, DOWN, SF_A | SF_X | SF_START | SF_R);
        assert_eq!(p.read(0), !(DOWN | TRG_A));
        p.set_pin8(true, 1);
        assert_eq!(p.read(2), !(0x01 | 0x04 | TRG_B));

        let mut p = pad(PadKind::Magical, UP, MG_A | MG_D | MG_L);
        assert_eq!(p.read(0), !(UP | TRG_B));
        p.set_pin8(true, 1);
        assert_eq!(p.read(2), !(UP | DOWN | 0x04 | TRG_A));
    }

    #[test]
    fn md6_pages() {
        let mut p = pad(PadKind::Md6, UP | LEFT, B6_A | B6_C | B6_X | B6_MODE);
        let mut t = 10_000_000;
        // H・L を 0.1 ミリ秒ごとに切り替える
        let mut seen = Vec::new();
        for n in 0..8 {
            p.set_pin8(n % 2 == 0, t);
            seen.push(p.read(t + 1000));
            t += 100_000;
        }
        assert_eq!(seen[0], !(UP | LEFT | TRG_B)); // H: 上下左右・B・C
        assert_eq!(seen[1], !(UP | LEFT | RIGHT | TRG_A)); // L: 上下・A・START
        assert_eq!(seen[2], seen[0]);
        assert_eq!(seen[3], !(0x0F | TRG_A)); // L: 下 4 ビットが全部 0
        assert_eq!(seen[4], !(0x04 | 0x08 | TRG_B)); // H: Z・Y・X・MODE
        assert_eq!(seen[5], !TRG_A); // L: 下 4 ビットが全部 1
        assert_eq!(seen[6], seen[0]);
        // 間が空くと最初から
        p.set_pin8(true, t + 5_000_000);
        p.set_pin8(false, t + 5_100_000);
        assert_eq!(p.read(t + 5_100_100), !(UP | LEFT | RIGHT | TRG_A));
    }

    #[test]
    fn cyber_analog() {
        let mut p = pad(PadKind::CyberAnalog, 0, CY_B | CY_E1);
        p.input.ax = [0x12, 0xAB, 0xF0];
        assert_eq!(p.read(0), 0xFF);
        p.set_pin8(true, 1000);
        assert_eq!(p.read(2000), 0xFF);
        p.set_pin8(false, 10_000);
        let at = |k: u64| 10_000 + k * 50_000 + 10_000;
        assert_eq!(p.read(at(0)), 0x90 | 0x0B); // B を押している
        assert_eq!(p.read(at(1)), 0xB0 | 0x07); // E1
        assert_eq!(p.read(at(2)), 0x90 | 0x0A); // 上下の上位
        assert_eq!(p.read(at(3)), 0xB0 | 0x01); // 左右の上位
        assert_eq!(p.read(at(4)), 0x90 | 0x0F); // スロットルの上位
        assert_eq!(p.read(at(6)), 0x90 | 0x0B);
        assert_eq!(p.read(at(7)), 0xB0 | 0x02);
        assert_eq!(p.read(at(8)), 0x90 | 0x00);
        assert_eq!(p.read(at(10)), 0x90 | 0x0A);
        assert_eq!(p.read(at(11)), 0xBF);
        assert_eq!(p.read(at(12)), 0xFF);
    }

    #[test]
    fn xpd_and_others() {
        let mut p = pad(PadKind::Xpd1lr, LEFT, LR_B);
        p.input.dir2 = DOWN;
        assert_eq!(p.read(0), !(LEFT | TRG_B));
        p.set_pin8(true, 1);
        assert_eq!(p.read(2), !(DOWN | TRG_B));
        assert_eq!(pad(PadKind::Pacland, UP | RIGHT, PL_JUMP | PL_LEFT).read(0), !(LEFT | RIGHT | TRG_A));
        assert_eq!(pad(PadKind::Bm68, UP, BM_C | BM_D | BM_HIHAT).read(0), !(0x08 | TRG_B | 0x01));
    }
}
