//! ジョイスティック。PC のゲームパッドのボタンを X68000 のコントローラのボタンへ割り当て、連射をかける。
//!
//! コントローラの種類ごとの信号の決まりは本体側（`x68k::joyport`）にある。ここでは、種類ごとのボタンの名前と、
//! パッドのボタンへの初めの割り当てを持つ。

use std::time::{Duration, Instant};
use serde::{Deserialize, Serialize};
use x68k::joyport::{PadInput, PadKind};

pub const UP: u8 = 0x01;
pub const DOWN: u8 = 0x02;
pub const LEFT: u8 = 0x04;
pub const RIGHT: u8 = 0x08;
/// キーボードで押す A・B（[`JoyState::set_key`] に渡す値）
pub const BTN_A: u8 = 0x20;
pub const BTN_B: u8 = 0x40;

/// 連射の半周期（フレーム）の上限。1 なら 1 フレームごとに押す・離すを切り替える。
pub const RAPID_FRAMES_MAX: u32 = 6;

/// 割り当てられるパッドのボタン。（設定ファイルに書く名前、表示名）
/// 並びは [`JoyPort::buttons`] と同じ。
pub const PAD_BUTTONS: [(&str, &str); 10] = [
    ("south", "下のボタン（A / ×）"),
    ("east", "右のボタン（B / ○）"),
    ("west", "左のボタン（X / □）"),
    ("north", "上のボタン（Y / △）"),
    ("l1", "L1（LB）"),
    ("r1", "R1（RB）"),
    ("l2", "L2（LT）"),
    ("r2", "R2（RT）"),
    ("select", "SELECT（BACK）"),
    ("start", "START"),
];

/// コントローラのボタン 1 つ
pub struct Btn {
    /// 設定ファイルに書く名前
    pub key: &'static str,
    /// 表示名
    pub name: &'static str,
    /// 連射を選べるか
    pub rapid: bool,
}

const fn b(key: &'static str, name: &'static str) -> Btn {
    Btn { key, name, rapid: true }
}

const fn n(key: &'static str, name: &'static str) -> Btn {
    Btn { key, name, rapid: false }
}

/// コントローラの種類
pub struct Kind {
    /// 設定ファイルに書く名前
    pub key: &'static str,
    pub name: &'static str,
    pub kind: PadKind,
    /// ボタン。並びは本体側のビットの並び（`x68k::joyport` の定数）と同じ。
    /// それより後ろに、画面側で方向や軸に直すもの（XPD-1LR の右の十字、サイバースティックのスロットル）が続く。
    pub buttons: &'static [Btn],
    /// パッドのボタン（[`PAD_BUTTONS`] の並び）への初めの割り当て
    pub default: [&'static str; 10],
    /// 方向の入れ方の説明
    pub note: &'static str,
}

const NOTE_DIGITAL: &str = "方向は十字キーと左スティック";

pub const KINDS: [Kind; 13] = [
    Kind { key: "none", name: "（割り当てない）", kind: PadKind::None, buttons: &[], default: ["none"; 10], note: "何もつながっていない状態にします" },
    Kind {
        key: "atari",
        name: "ATARI 仕様",
        kind: PadKind::Atari,
        buttons: &[b("a", "A"), b("b", "B"), n("start", "START（左右同時）"), n("select", "SELECT（上下同時）")],
        default: ["a", "b", "a_rapid", "b_rapid", "none", "none", "none", "none", "select", "start"],
        note: NOTE_DIGITAL,
    },
    Kind {
        key: "six",
        name: "汎用 6 ボタン＋RUN/SELECT",
        kind: PadKind::Six,
        buttons: &[b("a", "A"), b("b", "B"), b("c", "C"), b("x", "X"), b("y", "Y"), b("z", "Z"), n("start", "RUN（左右同時）"), n("select", "SELECT（上下同時）")],
        default: ["a", "b", "x", "y", "z", "c", "none", "none", "select", "start"],
        note: NOTE_DIGITAL,
    },
    Kind {
        key: "cyber_a",
        name: "サイバースティック（アナログ）",
        kind: PadKind::CyberAnalog,
        buttons: &[b("a", "A"), b("b", "B"), b("c", "C"), b("d", "D"), b("e1", "E1"), b("e2", "E2"), n("start", "START"), n("select", "SELECT"), n("th_up", "スロットルを上へ"), n("th_down", "スロットルを下へ")],
        default: ["a", "b", "c", "d", "e1", "e2", "th_down", "th_up", "select", "start"],
        note: "スティックは左スティック（十字キーなら端まで倒した扱い）、スロットルは右スティックの上下",
    },
    Kind {
        key: "cyber_d",
        name: "サイバースティック（デジタル）",
        kind: PadKind::CyberDigital,
        buttons: &[b("a", "A"), b("b", "B"), b("c", "C"), b("d", "D"), b("e1", "E1"), b("e2", "E2"), n("start", "START（左右同時）"), n("select", "SELECT（上下同時）"), n("th_up", "スロットルを上へ"), n("th_down", "スロットルを下へ")],
        default: ["a", "b", "c", "d", "e1", "e2", "th_down", "th_up", "select", "start"],
        note: "スティックは十字キーと左スティック、スロットルは右スティックの上下",
    },
    Kind {
        key: "md3",
        name: "メガドライブ 3 ボタン＋変換器",
        kind: PadKind::Md3,
        buttons: &[b("a", "A"), b("b", "B"), b("c", "C"), n("start", "START")],
        default: ["b", "c", "a", "none", "none", "none", "none", "none", "none", "start"],
        note: NOTE_DIGITAL,
    },
    Kind {
        key: "md6",
        name: "メガドライブ 6 ボタン＋変換器",
        kind: PadKind::Md6,
        buttons: &[b("a", "A"), b("b", "B"), b("c", "C"), b("x", "X"), b("y", "Y"), b("z", "Z"), n("start", "START"), n("mode", "MODE")],
        default: ["b", "c", "a", "y", "x", "z", "none", "none", "mode", "start"],
        note: NOTE_DIGITAL,
    },
    Kind {
        key: "cpsf_sfc",
        name: "スーパーファミコン＋CPA001",
        kind: PadKind::CpsfSfc,
        buttons: &[b("a", "A"), b("b", "B"), b("x", "X"), b("y", "Y"), b("l", "L"), b("r", "R"), n("start", "START"), n("select", "SELECT")],
        default: ["b", "a", "y", "x", "l", "r", "none", "none", "select", "start"],
        note: NOTE_DIGITAL,
    },
    Kind {
        key: "cpsf_md",
        name: "メガドライブ 6 ボタン＋CPA001",
        kind: PadKind::CpsfMd,
        buttons: &[b("a", "A"), b("b", "B"), b("c", "C"), b("x", "X"), b("y", "Y"), b("z", "Z"), n("start", "START"), n("mode", "MODE")],
        default: ["b", "c", "a", "y", "x", "z", "none", "none", "mode", "start"],
        note: NOTE_DIGITAL,
    },
    Kind {
        key: "magical",
        name: "魔法パッド",
        kind: PadKind::Magical,
        buttons: &[b("a", "A"), b("b", "B"), b("c", "C"), b("d", "D"), b("l", "L"), b("r", "R")],
        default: ["a", "b", "c", "d", "l", "r", "none", "none", "none", "none"],
        note: NOTE_DIGITAL,
    },
    Kind {
        key: "xpd1lr",
        name: "XPD-1LR",
        kind: PadKind::Xpd1lr,
        buttons: &[b("a", "A"), b("b", "B"), n("r_up", "右の十字の上"), n("r_down", "右の十字の下"), n("r_left", "右の十字の左"), n("r_right", "右の十字の右")],
        default: ["r_down", "r_right", "r_left", "r_up", "a", "b", "none", "none", "none", "none"],
        note: "左の十字は十字キーと左スティック、右の十字は右スティック（と割り当てたボタン）",
    },
    Kind {
        key: "pacland",
        name: "パックランド専用コントローラ",
        kind: PadKind::Pacland,
        buttons: &[n("left", "左"), b("jump", "ジャンプ"), n("right", "右")],
        default: ["jump", "right", "left", "none", "none", "none", "none", "none", "none", "none"],
        note: "十字キーと左スティックの左右も、左・右のボタンになります",
    },
    Kind {
        key: "bm68",
        name: "BM68 専用コントローラ",
        kind: PadKind::Bm68,
        buttons: &[n("c", "鍵盤 C"), n("cs", "鍵盤 C#"), n("d", "鍵盤 D"), n("ds", "鍵盤 D#"), n("e", "鍵盤 E"), n("hihat", "HiHat")],
        default: ["d", "e", "c", "cs", "hihat", "ds", "none", "none", "none", "none"],
        note: "方向は使いません",
    },
];

/// 種類の名前から表を引く。知らない名前は ATARI 仕様。
pub fn kind_of(key: &str) -> &'static Kind {
    KINDS.iter().find(|k| k.key == key).unwrap_or(&KINDS[1])
}

/// その種類でボタンに割り当てられる働き。（設定ファイルに書く名前、表示名）
pub fn actions(kind: &Kind) -> Vec<(String, String)> {
    let mut v = vec![("none".to_string(), "なし".to_string())];
    for bt in kind.buttons {
        v.push((bt.key.to_string(), bt.name.to_string()));
    }
    for bt in kind.buttons.iter().filter(|bt| bt.rapid) {
        v.push((format!("{}_rapid", bt.key), format!("{}（連射）", bt.name)));
    }
    for (k, n) in EMU_ACTIONS {
        v.push((k.to_string(), n.to_string()));
    }
    v
}

/// 割り当ての名前を、もとのボタンの名前、連射か、連射を選べるかに分ける（設定画面の「連射」のチェック用）
pub fn split_rapid(kind: &Kind, act: &str) -> (String, bool, bool) {
    match action(kind, act) {
        Some((i, rapid)) => (kind.buttons[i].key.to_string(), rapid, kind.buttons[i].rapid),
        None => (act.to_string(), false, false),
    }
}

/// [`split_rapid`] の逆。連射を選べないボタンでは、連射を外す
pub fn join_rapid(kind: &Kind, base: &str, rapid: bool) -> String {
    if rapid && kind.buttons.iter().any(|bt| bt.key == base && bt.rapid) {
        format!("{}_rapid", base)
    } else {
        base.to_string()
    }
}

/// どの種類のコントローラでも割り当てられる、エミュレータの操作。並びは [`emu_buttons`] のビット
pub const EMU_ACTIONS: [(&str, &str); 8] = [
    ("emu_rewind", "巻き戻し"),
    ("emu_forward", "早送り（シークバー）"),
    ("emu_save", "ステートを保存"),
    ("emu_load", "ステートを読み込む"),
    ("emu_fast2", "早送り 2 倍（押しているあいだ）"),
    ("emu_fast4", "早送り 4 倍（押しているあいだ）"),
    ("emu_fast8", "早送り 8 倍（押しているあいだ）"),
    ("emu_fast", "早送り 無制限（押しているあいだ）"),
];
pub const EMU_REWIND: u8 = 1;
pub const EMU_FORWARD: u8 = 2;
pub const EMU_SAVE: u8 = 4;
pub const EMU_LOAD: u8 = 8;
/// 押しているあいだだけ早送りするボタンと、その速さ（倍。0 は上限なし）。速い順
pub const EMU_FAST: [(u8, f32); 4] = [(0x80, 0.0), (0x40, 8.0), (0x20, 4.0), (0x10, 2.0)];

/// エミュレータの操作のうち、押しているあいだの早送りの速さ。いくつか押していれば、いちばん速いもの
pub fn held_fast(bits: u8) -> Option<f32> {
    EMU_FAST.iter().find(|f| bits & f.0 != 0).map(|f| f.1)
}

/// 巻き戻し中に押すと再開するボタン（下・右・左・上）。PAD_BUTTONS の並びのビット
pub const FACE_BUTTONS: u16 = 0x0F;

/// 押しているボタンのうち、巻き戻しから再開するもの。エミュレータの操作を割り当てたボタンは、そちらを優先する
pub fn resume_buttons(port: &JoyPort, pressed: u16) -> u16 {
    (0..4).filter(|&i| emu_buttons(port, 1 << i) == 0).map(|i| 1 << i).sum::<u16>() & pressed & FACE_BUTTONS
}

/// 巻き戻しからの再開に使ったボタンを、本体へ渡さないようにする。
/// 巻き戻しを始めたときに押していたボタン（押しっぱなしの連射など）は、再開したあともそのまま渡す。
#[derive(Default)]
pub struct ResumeGate {
    /// 再開に使ったボタン。いったん離すまで本体へ渡さない
    mask: u16,
    /// 巻き戻しを始めたときに押していたボタン
    keep: u16,
    /// 前に見たときに押していたボタン
    last: u16,
    /// ボタンを最後に押した時刻
    down: [Option<Instant>; 16],
    /// 再開のボタンが押された
    hit: bool,
}

/// 連射を割り当てたボタンで再開し、そのままこれだけ押し続けたら、連射を始める
/// （短く押して再開しただけで、B のボムなどが出ないように）
const RESUME_HOLD: Duration = Duration::from_millis(250);
/// 1 番目のボタン（A）の連射は、続けて撃つのに使うので、ほとんど待たない
const RESUME_HOLD_A: Duration = Duration::from_millis(50);

impl ResumeGate {
    /// いま押しているボタンを伝える。本体へ渡してよいボタンを返す。`rewinding` は巻き戻し中か
    pub fn update(&mut self, port: &JoyPort, pressed: u16, rewinding: bool, now: Instant) -> u16 {
        let new = resume_buttons(port, pressed & !self.last);
        for i in 0..16 {
            if pressed & !self.last & (1 << i) != 0 {
                self.down[i] = Some(now);
            }
        }
        self.last = pressed;
        self.mask &= pressed;
        if rewinding {
            self.mask |= new & !self.keep;
            self.hit |= new != 0;
        } else {
            for (i, act) in port.buttons.iter().enumerate().take(PAD_BUTTONS.len()) {
                let Some((n, true)) = action(kind_of(&port.kind), act) else { continue };
                let wait = if n == 0 { RESUME_HOLD_A } else { RESUME_HOLD };
                if self.down[i].is_some_and(|t| now.duration_since(t) >= wait) {
                    self.mask &= !(1 << i);
                }
            }
            self.keep = pressed & !self.mask;
            self.hit = false;
        }
        pressed & !self.mask
    }

    /// 前に呼んでからいままでに、再開のボタンが押されたか
    pub fn take_hit(&mut self) -> bool {
        std::mem::take(&mut self.hit)
    }
}

/// 押しているボタンのうち、エミュレータの操作に割り当てたもの（ビットの並び）
pub fn emu_buttons(port: &JoyPort, pressed: u16) -> u8 {
    let mut v = 0;
    for (i, act) in port.buttons.iter().enumerate().take(PAD_BUTTONS.len()) {
        if pressed & (1 << i) != 0 {
            if let Some(n) = EMU_ACTIONS.iter().position(|a| a.0 == act) {
                v |= 1 << n;
            }
        }
    }
    v
}

/// 割り当ての名前を、ボタンの番号と連射かどうかにする
fn action(kind: &Kind, act: &str) -> Option<(usize, bool)> {
    if let Some(i) = kind.buttons.iter().position(|bt| bt.key == act) {
        return Some((i, false));
    }
    let base = act.strip_suffix("_rapid")?;
    kind.buttons.iter().position(|bt| bt.key == base && bt.rapid).map(|i| (i, true))
}

/// どのパッドを使うか：つないだ順に割り当てる
pub const DEV_AUTO: &str = "auto";
/// どのパッドを使うか：使わない
pub const DEV_NONE: &str = "none";

/// ジョイスティック 1 つ分の設定
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JoyPort {
    /// "auto"（つないだ順）、"none"（使わない）、またはパッドの名前
    pub device: String,
    /// コントローラの種類（[`KINDS`] の key）
    pub kind: String,
    /// パッドのボタンごとの働き。並びは [`PAD_BUTTONS`]。
    pub buttons: Vec<String>,
}

impl Default for JoyPort {
    fn default() -> Self {
        JoyPort { device: DEV_AUTO.into(), kind: "atari".into(), buttons: default_buttons("atari") }
    }
}

pub fn default_buttons(kind: &str) -> Vec<String> {
    kind_of(kind).default.iter().map(|s| s.to_string()).collect()
}

impl JoyPort {
    pub fn normalize(&mut self) {
        if self.device.is_empty() {
            self.device = DEV_AUTO.into();
        }
        let kind = kind_of(&self.kind);
        self.kind = kind.key.to_string();
        self.buttons.resize(PAD_BUTTONS.len(), "none".into());
        for bt in self.buttons.iter_mut() {
            if bt != "none" && action(kind, bt).is_none() && !EMU_ACTIONS.iter().any(|a| a.0 == bt.as_str()) {
                *bt = "none".into();
            }
        }
    }

    pub fn pad_kind(&self) -> PadKind {
        kind_of(&self.kind).kind
    }
}

/// パッド 1 つの、いまの状態
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PadRaw {
    /// 十字キー（UP などのビット）
    pub dpad: u8,
    /// 押しているボタン（PAD_BUTTONS の並びのビット）
    pub pressed: u16,
    /// 左スティックの左右・上下、右スティックの左右・上下（-1〜1。右と上が正）
    pub axes: [f32; 4],
}

/// 押しているボタン。どれも押すと 1。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    /// 方向
    pub dir: u8,
    /// XPD-1LR の右の十字
    pub dir2: u8,
    /// 押しっぱなしのボタン（種類ごとのボタンの並びのビット）
    pub btn: u16,
    /// 連射で押しているボタン
    pub rapid: u16,
    /// サイバースティックの軸（左右、上下、スロットル。中央は $80）
    pub ax: [u8; 3],
}

impl Default for Held {
    fn default() -> Self {
        Held { dir: 0, dir2: 0, btn: 0, rapid: 0, ax: [0x80; 3] }
    }
}

/// スティックの傾き（-1〜1）を、方向のビットにする
pub fn stick_dirs(x: f32, y: f32) -> u8 {
    let mut d = 0;
    if y > 0.5 {
        d |= UP;
    }
    if y < -0.5 {
        d |= DOWN;
    }
    if x < -0.5 {
        d |= LEFT;
    }
    if x > 0.5 {
        d |= RIGHT;
    }
    d
}

/// スティックの傾き（-1〜1）を 0〜255 にする。`v` が正のとき 255 側。
fn axis8(v: f32) -> u8 {
    ((v.clamp(-1.0, 1.0) + 1.0) * 127.5).round() as u8
}

/// パッドの状態を、割り当てに従ってコントローラのボタンにする。
pub fn map_pad(port: &JoyPort, raw: &PadRaw) -> Held {
    let kind = kind_of(&port.kind);
    let [lx, ly, rx, ry] = raw.axes;
    let mut h = Held { dir: (raw.dpad | stick_dirs(lx, ly)) & 0x0F, ..Default::default() };
    for (i, act) in port.buttons.iter().enumerate().take(PAD_BUTTONS.len()) {
        if raw.pressed & (1 << i) == 0 {
            continue;
        }
        match action(kind, act) {
            Some((n, false)) => h.btn |= 1 << n,
            Some((n, true)) => h.rapid |= 1 << n,
            None => {}
        }
    }
    // 押しっぱなしのボタンが同時に押されていれば、そちらを優先する
    h.rapid &= !h.btn;
    match kind.kind {
        PadKind::Xpd1lr => {
            // ボタンの 3〜6 番目は右の十字
            h.dir2 = stick_dirs(rx, ry) | ((h.btn >> 2) & 0x0F) as u8;
            h.btn &= 0x03;
        }
        PadKind::CyberAnalog | PadKind::CyberDigital => {
            // スティック：十字キーは端まで倒した扱い。上が 0。
            let mut x = axis8(lx);
            let mut y = axis8(-ly);
            if raw.dpad & LEFT != 0 {
                x = 0x00;
            }
            if raw.dpad & RIGHT != 0 {
                x = 0xFF;
            }
            if raw.dpad & UP != 0 {
                y = 0x00;
            }
            if raw.dpad & DOWN != 0 {
                y = 0xFF;
            }
            // スロットル：ボタンの 9・10 番目で上・下いっぱい
            let mut t = axis8(-ry);
            if h.btn & (1 << 8) != 0 {
                t = 0x00;
            }
            if h.btn & (1 << 9) != 0 {
                t = 0xFF;
            }
            h.ax = [x, y, t];
            h.btn &= 0x00FF;
        }
        _ => {}
    }
    h
}

/// エミュレータ側で持つ、ジョイスティック 2 本の状態
pub struct JoyState {
    kind: [PadKind; 2],
    pad: [Held; 2],
    /// キーボードで押している分（ジョイスティック 1）。方向と BTN_A・BTN_B
    key: u8,
    key_rapid: u8,
    /// 連射の半周期（フレーム）
    rapid_frames: u32,
    /// 連射のボタンを押し始めてからのフレーム数（ポート、ボタン）
    count: [[u32; 16]; 2],
}

impl JoyState {
    pub fn new(rapid_frames: u32, kind: [PadKind; 2]) -> JoyState {
        JoyState { kind, pad: [Held::default(); 2], key: 0, key_rapid: 0, rapid_frames: rapid_frames.clamp(1, RAPID_FRAMES_MAX), count: [[0; 16]; 2] }
    }

    pub fn set_rapid_frames(&mut self, n: u32) {
        self.rapid_frames = n.clamp(1, RAPID_FRAMES_MAX);
    }

    pub fn set_kind(&mut self, port: usize, kind: PadKind) {
        if port < 2 {
            self.kind[port] = kind;
        }
    }

    pub fn set_pad(&mut self, port: usize, h: Held) {
        if port < 2 {
            self.pad[port] = h;
        }
    }

    pub fn set_key(&mut self, bit: u8, rapid: bool, down: bool) {
        let v = if rapid { &mut self.key_rapid } else { &mut self.key };
        if down {
            *v |= bit;
        } else {
            *v &= !bit;
        }
    }

    pub fn clear_keys(&mut self) {
        self.key = 0;
        self.key_rapid = 0;
    }

    /// キーボードの A・B が、その種類のどのボタンになるか
    fn key_buttons(kind: PadKind) -> (u16, u16) {
        match kind {
            PadKind::None => (0, 0),
            // ジャンプだけ
            PadKind::Pacland => (1 << 1, 0),
            _ => (1 << 0, 1 << 1),
        }
    }

    fn held(&self, port: usize) -> Held {
        let mut h = self.pad[port];
        if port == 0 {
            let (a, b) = Self::key_buttons(self.kind[0]);
            let pick = |bits: u8| -> u16 { (if bits & BTN_A != 0 { a } else { 0 }) | (if bits & BTN_B != 0 { b } else { 0 }) };
            h.dir |= self.key & 0x0F;
            h.btn |= pick(self.key);
            h.rapid |= pick(self.key_rapid);
            h.rapid &= !h.btn;
            // サイバースティックは、キーボードの方向でスティックを端まで倒す
            if matches!(self.kind[0], PadKind::CyberAnalog | PadKind::CyberDigital) {
                if self.key & LEFT != 0 {
                    h.ax[0] = 0x00;
                }
                if self.key & RIGHT != 0 {
                    h.ax[0] = 0xFF;
                }
                if self.key & UP != 0 {
                    h.ax[1] = 0x00;
                }
                if self.key & DOWN != 0 {
                    h.ax[1] = 0xFF;
                }
            }
        }
        h
    }

    /// 1 フレーム進める
    pub fn frame(&mut self) {
        for port in 0..2 {
            let h = self.held(port);
            for i in 0..16 {
                if h.rapid & (1 << i) != 0 {
                    self.count[port][i] = self.count[port][i].wrapping_add(1);
                } else {
                    self.count[port][i] = 0;
                }
            }
        }
    }

    /// 本体のコントローラに伝える、いま押しているもの
    pub fn input(&self, port: usize) -> PadInput {
        let h = self.held(port);
        let mut btn = h.btn;
        for i in 0..16 {
            // 押した直後は押した状態から始める
            if h.rapid & (1 << i) != 0 && (self.count[port][i] / self.rapid_frames) % 2 == 0 {
                btn |= 1 << i;
            }
        }
        PadInput { dir: h.dir, dir2: h.dir2, btn, ax: h.ax }
    }

    /// 本体に、コントローラの種類と押しているものを伝える
    pub fn apply(&self, bus: &mut x68k::bus::X68k) {
        for port in 0..2 {
            bus.pads[port].set_kind(self.kind[port]);
            bus.pads[port].input = self.input(port);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x68k::joyport as jp;

    fn port(kind: &str) -> JoyPort {
        JoyPort { device: DEV_AUTO.into(), kind: kind.into(), buttons: default_buttons(kind) }
    }

    /// 巻き戻し中に押したボタンは再開だけに使い、始める前から押していたボタンは再開したあとも届く
    #[test]
    fn resume_keeps_held_buttons() {
        let p = port("atari");
        let t = Instant::now();
        let at = |ms: u64| t + Duration::from_millis(ms);
        let mut g = ResumeGate::default();
        assert_eq!(g.update(&p, 4, false, at(0)), 4);
        // 押したまま巻き戻し、下のボタンで再開
        assert_eq!(g.update(&p, 4, true, at(100)), 4);
        assert!(!g.take_hit());
        assert_eq!(g.update(&p, 5, true, at(2000)), 4);
        assert!(g.take_hit());
        assert_eq!(g.update(&p, 5, false, at(2020)), 4);
        assert_eq!(g.update(&p, 4, false, at(2100)), 4);
        assert_eq!(g.update(&p, 5, false, at(2200)), 5);
        // 離してすぐに押し直しても再開になり、そのまま届く
        let mut g = ResumeGate::default();
        g.update(&p, 4, false, at(0));
        g.update(&p, 0, true, at(1000));
        assert_eq!(g.update(&p, 4, true, at(1050)), 4);
        assert!(g.take_hit());
        assert_eq!(g.update(&p, 4, false, at(1070)), 4);
        // しばらく離してから押し直せば、そのボタンでも再開できる
        let mut g = ResumeGate::default();
        g.update(&p, 4, false, at(0));
        g.update(&p, 0, true, at(1000));
        assert_eq!(g.update(&p, 4, true, at(2000)), 4);
        assert!(g.take_hit());
        // 巻き戻し中に初めて押したボタンは、離すまで届かない
        let mut g = ResumeGate::default();
        g.update(&p, 0, false, at(0));
        assert_eq!(g.update(&p, 8, true, at(1000)), 0);
        assert!(g.take_hit());
        assert_eq!(g.update(&p, 8, false, at(1020)), 0);
        // 連射のボタンは、押し続けると届く。ふつうのボタンは離すまで届かない
        assert_eq!(g.update(&p, 8, false, at(1240)), 0);
        assert_eq!(g.update(&p, 8, false, at(1260)), 8);
        let mut a = ResumeGate::default();
        a.update(&p, 0, false, at(0));
        a.update(&p, 4, true, at(1000));
        assert_eq!(a.update(&p, 4, false, at(1040)), 0);
        assert_eq!(a.update(&p, 4, false, at(1060)), 4);
        let mut n = ResumeGate::default();
        n.update(&p, 0, false, at(0));
        n.update(&p, 2, true, at(1000));
        assert_eq!(n.update(&p, 2, false, at(3000)), 0);
        g.update(&p, 0, false, at(1100));
        assert_eq!(g.update(&p, 8, false, at(1200)), 8);
    }

    fn raw(dpad: u8, pressed: u16) -> PadRaw {
        PadRaw { dpad, pressed, axes: [0.0; 4] }
    }

    #[test]
    fn tables_are_consistent() {
        for k in KINDS.iter() {
            assert!(k.buttons.len() <= 10, "{}", k.key);
            for d in k.default.iter() {
                assert!(*d == "none" || action(k, d).is_some(), "{} {}", k.key, d);
            }
        }
        assert_eq!(kind_of("xyz").key, "atari");
    }

    /// 「連射」のチェックの付け外しと、サイバースティックの A〜E2 の連射
    #[test]
    fn rapid_checkbox() {
        for key in ["cyber_a", "cyber_d"] {
            let k = kind_of(key);
            for (i, n) in ["a", "b", "c", "d", "e1", "e2"].iter().enumerate() {
                let act = join_rapid(k, n, true);
                assert_eq!(split_rapid(k, &act), (n.to_string(), true, true));
                assert_eq!(split_rapid(k, n), (n.to_string(), false, true));
                let mut p = port(key);
                p.buttons[i] = act;
                p.normalize();
                let h = map_pad(&p, &raw(0, 1 << i));
                assert_eq!((h.btn, h.rapid), (0, 1 << i), "{key} {n}");
                // 2 コマごとに、押す・離すを切り替える
                let mut j = JoyState::new(2, [k.kind, PadKind::None]);
                j.set_pad(0, h);
                let v: Vec<bool> = (0..8).map(|_| { let b = j.input(0).btn & (1 << i) != 0; j.frame(); b }).collect();
                assert_eq!(v, [true, true, false, false, true, true, false, false], "{key} {n}");
            }
            // 連射を選べないもの、知らないもの、エミュレータの操作
            for n in ["start", "th_up", "none", "emu_fast2", "xyz", ""] {
                assert_eq!(join_rapid(k, n, true), n);
                assert_eq!(split_rapid(k, n), (n.to_string(), false, false));
            }
        }
    }

    #[test]
    fn emulator_actions() {
        let mut p = port("six");
        p.buttons[6] = "emu_rewind".into();
        p.buttons[7] = "emu_resume".into(); // 前の版にあった割り当て
        p.buttons[4] = "emu_save".into();
        p.buttons[5] = "emu_load".into();
        // 設定を読み直しても消えない
        p.normalize();
        assert_eq!(emu_buttons(&p, 1 << 6), EMU_REWIND);
        assert_eq!(p.buttons[7], "none");
        assert_eq!(emu_buttons(&p, 1 << 7 | 1), 0);
        assert_eq!(resume_buttons(&p, 0x3FF), 0x0F);
        assert_eq!(emu_buttons(&p, 1 << 4 | 1 << 5), EMU_SAVE | EMU_LOAD);
        p.buttons[3] = "emu_forward".into();
        p.normalize();
        assert_eq!(emu_buttons(&p, 1 << 3), EMU_FORWARD);
        assert_eq!(resume_buttons(&p, 0x3FF), 0x07);
        // 本体のボタンにはならない
        assert_eq!(map_pad(&p, &raw(0, 1 << 6 | 1 << 4)), Held::default());
        // 押しているあいだの早送り。いくつか押していれば、いちばん速いもの
        for (i, a) in ["emu_fast2", "emu_fast4", "emu_fast8", "emu_fast"].iter().enumerate() {
            p.buttons[i] = a.to_string();
        }
        p.normalize();
        let f = |v: u16| held_fast(emu_buttons(&p, v));
        assert_eq!([f(1), f(2), f(4), f(8)], [Some(2.0), Some(4.0), Some(8.0), Some(0.0)]);
        assert_eq!([f(0), f(3), f(7), f(15), f(1 << 4 | 1 << 6)], [None, Some(4.0), Some(8.0), Some(0.0), None]);
        assert_eq!(map_pad(&p, &raw(0, 15)), Held::default());
        assert_eq!(resume_buttons(&p, 0x3FF), 0);
        // どの種類でも選べる
        for k in KINDS.iter() {
            assert!(EMU_ACTIONS.iter().all(|a| actions(k).iter().any(|x| x.0 == a.0)), "{}", k.key);
        }
    }

    #[test]
    fn default_mapping() {
        let p = port("atari");
        // 下のボタンが A、右が B
        let h = map_pad(&p, &raw(UP, 0b01));
        assert_eq!((h.dir, h.btn, h.rapid), (UP, jp::AT_A, 0));
        assert_eq!(map_pad(&p, &raw(0, 0b10)).btn, jp::AT_B);
        // 左が A 連射、上が B 連射
        let h = map_pad(&p, &raw(RIGHT, 0b0100));
        assert_eq!((h.dir, h.btn, h.rapid), (RIGHT, 0, jp::AT_A));
        assert_eq!(map_pad(&p, &raw(0, 0b1000)).rapid, jp::AT_B);
        assert_eq!(map_pad(&p, &raw(0, 1 << 9)).btn, jp::AT_START);
        assert_eq!(map_pad(&p, &raw(0, 1 << 8)).btn, jp::AT_SELECT);
        // 割り当てのないボタンは何もしない
        assert_eq!(map_pad(&p, &raw(0, 0b1111_0000)), Held::default());
        // 左スティックも方向になる
        assert_eq!(map_pad(&p, &PadRaw { dpad: 0, pressed: 0, axes: [-1.0, 1.0, 0.0, 0.0] }).dir, LEFT | UP);
    }

    #[test]
    fn hold_wins_over_rapid() {
        let mut p = port("atari");
        p.buttons[1] = "a_rapid".into();
        let h = map_pad(&p, &raw(0, 0b11));
        assert_eq!((h.btn, h.rapid), (jp::AT_A, 0));
    }

    #[test]
    fn normalize_fixes_bad_values() {
        let mut p = JoyPort { device: String::new(), kind: "md6".into(), buttons: vec!["a".into(), "xyz".into(), "z_rapid".into(), "start_rapid".into()] };
        p.normalize();
        assert_eq!(p.device, DEV_AUTO);
        assert_eq!(p.buttons.len(), PAD_BUTTONS.len());
        assert_eq!(p.buttons[..4], ["a", "none", "z_rapid", "none"]);
        let mut p = JoyPort { kind: "???".into(), ..Default::default() };
        p.normalize();
        assert_eq!(p.kind, "atari");
    }

    #[test]
    fn special_kinds() {
        // XPD-1LR：右スティックと割り当てたボタンが右の十字
        let p = port("xpd1lr");
        let h = map_pad(&p, &PadRaw { dpad: LEFT, pressed: 0b0001 | 1 << 4, axes: [0.0, 0.0, 1.0, 0.0] });
        assert_eq!((h.dir, h.dir2, h.btn), (LEFT, DOWN | RIGHT, jp::LR_A));
        // サイバースティック：左スティックが軸、R2 でスロットルを上いっぱい
        let p = port("cyber_a");
        let h = map_pad(&p, &PadRaw { dpad: 0, pressed: 1 << 7 | 1 << 4, axes: [1.0, 1.0, 0.0, 0.0] });
        assert_eq!(h.ax, [0xFF, 0x00, 0x00]);
        assert_eq!(h.btn, jp::CY_E1);
        let h = map_pad(&p, &PadRaw { dpad: DOWN, pressed: 0, axes: [0.0; 4] });
        assert_eq!(h.ax, [0x80, 0xFF, 0x80]);
    }

    #[test]
    fn rapid_toggles_every_n_frames() {
        let mut j = JoyState::new(2, [PadKind::Atari; 2]);
        j.set_pad(0, Held { dir: LEFT, rapid: jp::AT_A, ..Default::default() });
        let mut seq = Vec::new();
        for _ in 0..8 {
            seq.push(j.input(0).btn & jp::AT_A != 0);
            j.frame();
        }
        // 2 フレーム押して 2 フレーム離す。方向は押したまま。
        assert_eq!(seq, [true, true, false, false, true, true, false, false]);
        assert_eq!(j.input(0).dir, LEFT);
        // もう片方のポートには出ない
        assert_eq!(j.input(1), PadInput::default());
        // 離して押し直すと、押した状態から始まる
        j.frame();
        j.frame();
        assert!(j.input(0).btn & jp::AT_A == 0);
        j.set_pad(0, Held::default());
        j.frame();
        j.set_pad(0, Held { rapid: jp::AT_A, ..Default::default() });
        assert!(j.input(0).btn & jp::AT_A != 0);
    }

    #[test]
    fn keyboard_goes_to_port_1() {
        let mut j = JoyState::new(3, [PadKind::Atari, PadKind::Atari]);
        j.set_key(UP, false, true);
        j.set_key(BTN_B, true, true);
        assert_eq!((j.input(0).dir, j.input(0).btn), (UP, jp::AT_B));
        assert_eq!(j.input(1), PadInput::default());
        j.set_key(UP, false, false);
        assert_eq!(j.input(0).dir, 0);
        j.clear_keys();
        assert_eq!(j.input(0), PadInput::default());
        // パックランドでは、A のキーがジャンプ
        j.set_kind(0, PadKind::Pacland);
        j.set_key(BTN_A, false, true);
        assert_eq!(j.input(0).btn, jp::PL_JUMP);
    }
}
