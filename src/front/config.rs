//! 設定の読み書き。実行ファイルと同じフォルダの TwinX68.toml に保存する。

use super::joy::{JoyPort, RAPID_FRAMES_MAX};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use x68k::bus::{Accel, Model};

/// ハードディスクの欄の数。SCSI は 7 台まで（有効なディスクを上から数えた番号が ID）、SASI は上から数えて 15 台まで
/// （SRAM の「SASI のハードディスクの台数」が 0〜15 なので）。
pub const HD_SLOTS: usize = 15;
/// SCSI のディスクをつなげる欄の数（ID 7 は本体）
pub const SCSI_SLOTS: usize = 7;

/// 設定ファイルの名前
pub const SETTINGS_FILE: &str = "TwinX68.toml";
/// 前の版で使っていた設定ファイルの名前（新しいものから順に）
const OLD_SETTINGS: [&str; 2] = ["x680x0.toml", "x68k.toml"];
/// 読めなかった設定ファイルの控え
pub const SETTINGS_BROKEN: &str = "TwinX68_読めなかった設定.toml";

/// ステートのスロットの数
pub const STATE_SLOTS: usize = 5;

/// 指定できる CPU クロックの上限（MHz）
pub const CPU_MHZ_MAX: u32 = 100;

/// 全画面のときに選べる画面比率（設定ファイルの値、表示名、横÷縦。0 は画面いっぱい）
pub const ASPECTS: [(&str, &str, f32); 4] = [("4:3", "4:3（標準）", 4.0 / 3.0), ("3:2", "3:2", 1.5), ("16:9", "16:9", 16.0 / 9.0), ("fill", "画面いっぱい", 0.0)];

/// ウィンドウの最初の大きさ（上の帯を除くと 960×720 で 4:3 になる）
pub const WINDOW_SIZE: [f32; 2] = [960.0, 760.0];
/// その機種で選べるいちばん小さいメモリ（MB）。X68030 は標準で 4MB 載っている
pub fn min_ram(model: &str) -> usize {
    if model == "x68030" { 4 } else { 1 }
}

/// ウィンドウでの画面の出し方（設定の値、表示名）
pub const DOT_SCALES: [(u32, &str); 3] = [(0, "4:3（標準）"), (1, "ドットバイドット（768×512）"), (2, "ドットバイドット 2 倍（1536×1024）")];

/// 画面の隅に FPS を出す場所（設定の値、表示名）
pub const FPS_POS: [(u32, &str); 5] = [(0, "表示しない"), (1, "左上"), (2, "右上"), (3, "左下"), (4, "右下")];

/// FPS の文字の色の選択肢。ほかの色は、設定の色のボタンで自由に選べる
pub const FPS_COLORS: [(&str, &str); 8] = [
    ("#FFFFFF", "白"),
    ("#FFE600", "黄"),
    ("#00FF66", "緑"),
    ("#00E5FF", "水色"),
    ("#4DA3FF", "青"),
    ("#FF8CC8", "ピンク"),
    ("#FF9A1F", "オレンジ"),
    ("#FF4040", "赤"),
];

/// 「#RRGGBB」を色にする
pub fn parse_color(s: &str) -> Option<[u8; 3]> {
    let h = s.strip_prefix('#').filter(|h| h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let v = u32::from_str_radix(h, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

pub fn color_text(c: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

/// ドットバイドットのときに絵を置く場所（モニタの画素。左、上、幅、高さ）。`area` は使える場所（左、上、右、下）。
/// 横 384・縦 256 以下の画面は 2 倍にして、768×512 の画面と同じくらいの大きさにする。
/// 選んだ倍率で入らなければ小さい倍率にし、等倍でも入らなければ None（4:3 に縮めて出す）。
pub fn dot_place(w: usize, h: usize, scale: u32, area: [f32; 4]) -> Option<[f32; 4]> {
    if w == 0 || h == 0 {
        return None;
    }
    let (kx, ky) = (if w <= 384 { 2 } else { 1 }, if h <= 256 { 2 } else { 1 });
    // 拡大率の端数で場所が半端になるので、画素の境目にそろえる
    let (x0, y0) = ((area[0] - 0.01).ceil(), (area[1] - 0.01).ceil());
    let (aw, ah) = ((area[2] + 0.01).floor() - x0, (area[3] + 0.01).floor() - y0);
    (1..=scale).rev().find_map(|n| {
        let (pw, ph) = ((w * kx) as f32 * n as f32, (h * ky) as f32 * n as f32);
        // 端数の丸めで 1 画素だけ足りないのは、はみ出させて等倍を守る
        (pw <= aw + 1.0 && ph <= ah + 1.0).then(|| [x0 + ((aw - pw) / 2.0).floor().max(0.0), y0 + ((ah - ph) / 2.0).floor().max(0.0), pw, ph])
    })
}

/// 画面の下に出す、巻き戻しのシークバーの高さ
pub const REWIND_BAR_H: f32 = 32.0;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    /// "x68000" / "xvi" / "compact" / "x68030"
    pub model: String,
    pub ram_mb: usize,
    /// CPU クロック（MHz、1〜100）。0 なら機種の標準。
    pub cpu_mhz: u32,
    pub midi: bool,
    pub midi_device: String,
    /// RS-MIDI の出力先。空なら MIDI ボードと同じ出力先
    pub rs_midi_device: String,
    /// MIDI の入力元（MIDI ボードと RS-MIDI の受信）。空なら使わない
    pub midi_in_device: String,
    pub fpu: bool,
    /// X68030 の CPU を、MMU つきの MC68030 に載せ替える
    pub mmu: bool,
    /// MPU の FC2 ピンをカットした状態にする（ユーザーモードでも I/O やスーパーバイザ領域を読み書きできる）。
    /// X68030 と、Xellent30 をつけた機種（ボードの 68030 で動いているあいだ）で効く。
    pub fc2_cut: bool,
    /// SRAM を 64KB に増設する改造
    pub sram_64k: bool,
    /// イーサネットボード（Neptune-X）。内蔵の中継を通して、PC のネットワークへ出る。
    pub network: bool,
    /// RS-232C につないだ MIDI アダプタ（RS-MIDI）。RS-232C へ送ったデータを MIDI 出力へ送る
    pub rs_midi: bool,
    /// PCM ボード（Mercury-Unit）
    pub mercury: bool,
    /// サブ MPU ボード POLYPHON（BIOS フォルダに U17-EPROM.ROM が要る）
    pub polyphon: bool,
    /// アクセラレータ。"none" / "xellent30"（X68000・XVI・Compact）/ "040turbo" / "060turbo"（X68030）
    pub accel: String,
    /// 060turbo のローカルメモリ（MB）。0・16・32・64・128
    pub himem_mb: usize,
    /// X68030 の互換モード。起動のときに押したままにするキー。"none" / "xf3" / "xf4" / "xf5"
    pub boot_key: String,
    /// 空ループ（CPU を空回りさせる待ち）を 10MHz の速さに合わせるか。"auto"（互換モードのとき・クロックを標準より
    /// 上げたとき）/ "on" / "off"
    pub wait_loop: String,
    /// 初代 X68000 に SCSI ボード（CZ-6BS1）を挿す
    pub scsi: bool,
    /// SCSI ID 0〜 のディスクイメージ。空文字は未接続。
    pub hd: Vec<String>,
    /// ハードディスクの欄ごとの「無効」。イメージを外さずに、つないでいない状態にする
    #[serde(default)]
    pub hd_off: Vec<bool>,
    /// Human68k のドライブとして見せる、PC のフォルダ（WindrvXM）。空文字は未設定。
    pub host_dirs: Vec<String>,
    /// 上のフォルダを読み取り専用で見せる
    pub host_read_only: bool,
    pub volume: f32,
    pub fm_volume: f32,
    pub adpcm_volume: f32,
    /// CD の音楽の音量（0〜2）
    pub cd_volume: f32,
    /// MIDI の音量（0〜1）
    pub midi_volume: f32,
    pub smooth: bool,
    /// 横 1 ラインに出せるスプライトを 32 枚までにする（実機と同じ）
    pub sprite_limit: bool,
    /// ADPCM の倍速改造（31.2kHz）をした状態にする
    pub adpcm_double: bool,
    /// フロッピーを実機と同じ速さで読み書きする
    pub fd_real_speed: bool,
    /// 入れたディスクに合わせて、互換モード・メモリの大きさ・書き込み禁止を自動で決める
    pub auto_compat: bool,
    /// フロッピーを入れるときに、起動セクタのウイルスを調べる
    pub virus_check: bool,
    /// 見つけたウイルスを、イメージファイルから取り除く
    pub virus_clean: bool,
    /// 本体の音を PC の標本化周波数に変えるとき、高品質の変換を使う
    pub audio_hq: bool,
    /// 全画面のときの画面比率。"4:3" / "3:2" / "16:9" / "fill"（画面いっぱい）
    pub fullscreen_aspect: String,
    /// ウィンドウでの画面の出し方。0 は 4:3、1 はドットバイドット、2 はその 2 倍
    pub dot_scale: u32,
    /// 画面の隅に FPS を出す場所（FPS_POS の番号。0 は出さない）と、文字の色（#RRGGBB）
    pub fps_pos: u32,
    pub fps_color: String,
    /// 絵の幅と高さを、実機のモニタに映る大きさに合わせる。切ると、いつも画面いっぱいに広げる
    pub real_size: bool,
    /// スクリーンショットを画面の比率（4:3 の 1024×768）に合わせる。切ると、本体の画素のまま。
    pub shot_fit: bool,
    /// 録画・録音に MIDI 音源の音をどう入れるか。"auto"（このアプリと MIDI 音源のプロセスの音）/
    /// "all"（PC で鳴っている音すべて）/ "off"（入れない）
    pub rec_midi: String,
    /// TwinX68 を起動したときに、録画も始める
    pub rec_on_start: bool,
    /// 早送りの速さ（倍）。0 なら上限なし。
    pub fast_rate: f32,
    /// 巻き戻しの記録をする（シークバーは巻き戻し中だけ、画面の下に出す）
    pub rewind: bool,
    /// 巻き戻し・再開に使うキーボードのキー（`input::key_id` の番号。0 は割り当てなし）
    pub rewind_key: u16,
    pub resume_key: u16,
    /// ウィンドウが後ろにあるあいだ、一時停止する
    pub pause_unfocused: bool,
    /// ソフトウェアキーボードを接続しているか
    pub soft_keyboard: bool,
    /// キーボード（方向キー、Z、X）をジョイスティック 1 として使う
    pub joy_keys: bool,
    /// ジョイスティック 1・2 に使うパッドと、ボタンの割り当て
    pub joy: Vec<JoyPort>,
    /// 連射の速さ。押す・離すを切り替える間隔（フレーム）。1 がいちばん速い。
    pub rapid_frames: u32,
    pub mouse_speed: f32,
    pub recent: Vec<String>,
    /// 終了したときにドライブ 0・1 に入っていたディスク（次の起動で入れ直す）
    pub fd: Vec<String>,
    /// 書き込み禁止にして入れるフロッピーのイメージ
    pub protect: Vec<String>,
    /// CD-ROM ドライブに入っているもの。イメージ（ISO、CUE、BIN）のパスか、"E:" の形のドライブ名。空なら無し。
    pub cd: String,
    /// CD-ROM ドライブをつなぐ（SCSI があるときだけ）。切ると、Human68k からも上の帯からも見えなくなる
    pub cd_drive: bool,
    /// CD-ROM ドライブの SCSI ID（0〜6）。負の数は自動（ID 0 が空いていれば 0、ふさがっていれば 6）
    pub cd_id: i32,
    /// MO ドライブをつなぐ（SCSI があるときだけ）
    pub mo_drive: bool,
    /// MO ドライブに入っているイメージのパス。空なら無し。
    pub mo: String,
    /// ショートカットで使うステートのスロット（1〜）
    pub state_slot: usize,
    /// 空なら実行ファイルの隣の BIOS フォルダ
    pub bios_dir: String,
    /// スクリーンショット・録画・録音の保存先。空なら実行ファイルの隣の capture フォルダ
    pub capture_dir: String,
    pub last_dir: String,
}

/// 書き込み禁止の一覧の中での、このイメージの位置（大文字と小文字は区別しない）
pub fn protect_index(list: &[String], path: &Path) -> Option<usize> {
    let p = path.to_string_lossy().to_lowercase();
    list.iter().position(|x| x.to_lowercase() == p)
}

/// 早送りの速さの選択肢（倍、表示名）。0 は上限なし。
pub const FAST_RATES: [(f32, &str); 4] = [(2.0, "2 倍"), (4.0, "4 倍"), (8.0, "8 倍"), (0.0, "無制限")];

impl Default for Settings {
    fn default() -> Self {
        Settings {
            model: "x68000".into(),
            ram_mb: 2,
            cpu_mhz: 0,
            midi: false,
            midi_device: String::new(),
            rs_midi_device: String::new(),
            midi_in_device: String::new(),
            fpu: false,
            mmu: false,
            fc2_cut: false,
            sram_64k: false,
            network: false,
            rs_midi: false,
            mercury: false,
            polyphon: false,
            accel: "none".into(),
            himem_mb: 128,
            boot_key: "auto".into(),
            wait_loop: "auto".into(),
            scsi: false,
            hd: vec![String::new(); HD_SLOTS],
            hd_off: vec![false; HD_SLOTS],
            host_dirs: vec![String::new(); x68k::hostfs::HOST_SLOTS],
            host_read_only: false,
            volume: 0.8,
            fm_volume: 1.0,
            adpcm_volume: 1.0,
            cd_volume: 1.0,
            midi_volume: 1.0,
            smooth: true,
            sprite_limit: true,
            adpcm_double: false,
            fd_real_speed: false,
            auto_compat: true,
            virus_check: true,
            virus_clean: false,
            audio_hq: false,
            fullscreen_aspect: "4:3".into(),
            dot_scale: 0,
            fps_pos: 0,
            fps_color: "#FFFFFF".into(),
            real_size: true,
            shot_fit: true,
            rec_midi: "auto".into(),
            rec_on_start: false,
            fast_rate: 4.0,
            rewind: true,
            rewind_key: 0,
            resume_key: 0,
            pause_unfocused: false,
            soft_keyboard: false,
            joy_keys: false,
            joy: vec![JoyPort::default(); 2],
            rapid_frames: 2,
            mouse_speed: 1.0,
            recent: Vec::new(),
            fd: vec![String::new(); 2],
            protect: Vec::new(),
            cd: String::new(),
            cd_drive: true,
            cd_id: -1,
            mo_drive: false,
            mo: String::new(),
            state_slot: 1,
            bios_dir: String::new(),
            capture_dir: String::new(),
            last_dir: String::new(),
        }
    }
}

/// SCSI につなぐ欄（`need`）へ、上から順に ID 0、1… を割り当てる。`cd` は CD-ROM ドライブに決めてある ID（とばす）。
/// 標準の起動順の ROM は ID 0 からしか起動しないので、無効の欄や空きの欄は数えない（上の欄を無効にすれば、次のディスクが ID 0 になる）。
fn assign_scsi_ids(need: &[bool], cd: Option<usize>) -> Vec<Option<usize>> {
    let mut free = (0..SCSI_SLOTS).filter(|i| Some(*i) != cd);
    need.iter().map(|n| if *n { free.next() } else { None }).collect()
}

impl Settings {
    /// 設定を読む。読めない書き方になっていたら、初期の設定で始め、元のファイルを控えに残して true を返す。
    pub fn load(base: &Path) -> (Settings, bool) {
        // 前の名前の設定が残っていたら、新しい名前に替えて引き継ぐ
        let file = base.join(SETTINGS_FILE);
        let old = OLD_SETTINGS.iter().map(|n| base.join(n)).find(|p| p.is_file());
        let mut from = file.clone();
        if let (false, Some(old)) = (file.is_file(), old) {
            // 名前を替えられない場所なら、前の名前のまま読む
            if std::fs::rename(&old, &file).is_err() {
                from = old;
            }
        }
        let mut broken = false;
        let mut s = match std::fs::read(&from) {
            Ok(b) => {
                // メモ帳などが先頭に付ける印（BOM）は読み飛ばす
                let b = b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b);
                std::str::from_utf8(b).ok().and_then(|t| toml::from_str(t).ok()).unwrap_or_else(|| {
                    broken = true;
                    let _ = std::fs::copy(&from, base.join(SETTINGS_BROKEN));
                    Settings::default()
                })
            }
            Err(_) => Settings::default(),
        };
        s.normalize();
        (s, broken)
    }

    /// 設定をその場で書く。ディスクが遅いと終わるまで待つので、画面を描くスレッドからは SettingsSaver を使う。
    #[cfg(test)]
    pub fn save(&self, base: &Path) -> bool {
        self.text().is_some_and(|t| write_settings(base, &t))
    }

    fn text(&self) -> Option<String> {
        toml::to_string_pretty(self).ok()
    }

    pub fn normalize(&mut self) {
        if !ASPECTS.iter().any(|a| a.0 == self.fullscreen_aspect) {
            self.fullscreen_aspect = "4:3".into();
        }
        if !FPS_POS.iter().any(|p| p.0 == self.fps_pos) {
            self.fps_pos = 0;
        }
        self.fps_color = color_text(parse_color(&self.fps_color).unwrap_or([255; 3]));
        if !DOT_SCALES.iter().any(|d| d.0 == self.dot_scale) {
            self.dot_scale = 0;
        }
        if !["x68000", "xvi", "compact", "x68030"].contains(&self.model.as_str()) {
            self.model = "x68000".into();
        }
        if !FAST_RATES.iter().any(|r| r.0 == self.fast_rate) {
            self.fast_rate = 4.0;
        }
        self.ram_mb = self.ram_mb.clamp(min_ram(&self.model), 12);
        if self.cpu_mhz > CPU_MHZ_MAX {
            self.cpu_mhz = 0;
        }
        self.hd.resize(HD_SLOTS, String::new());
        self.hd_off.resize(HD_SLOTS, false);
        self.host_dirs.resize(x68k::hostfs::HOST_SLOTS, String::new());
        self.volume = self.volume.clamp(0.0, 1.0);
        self.fm_volume = self.fm_volume.clamp(0.0, 2.0);
        self.adpcm_volume = self.adpcm_volume.clamp(0.0, 2.0);
        self.cd_volume = self.cd_volume.clamp(0.0, 2.0);
        self.midi_volume = self.midi_volume.clamp(0.0, 1.0);
        if !matches!(self.rec_midi.as_str(), "auto" | "all" | "off") {
            self.rec_midi = "auto".into();
        }
        self.mouse_speed = self.mouse_speed.clamp(0.1, 4.0);
        self.recent.truncate(10);
        self.fd.resize(2, String::new());
        self.protect.truncate(200);
        self.joy.resize(2, JoyPort::default());
        for j in self.joy.iter_mut() {
            j.normalize();
        }
        self.rapid_frames = self.rapid_frames.clamp(1, RAPID_FRAMES_MAX);
        self.state_slot = self.state_slot.clamp(1, STATE_SLOTS);
    }

    pub fn model(&self) -> Model {
        match self.model.as_str() {
            "xvi" => Model::Xvi,
            "compact" => Model::Compact,
            "x68030" => Model::X68030,
            _ => Model::X68000,
        }
    }

    /// アクセラレータ。機種に合わないものは「なし」として扱う
    /// FC2 ピンカットが効くか（設定が入っていて、機種が X68030 か、Xellent30 をつけているとき）
    pub fn fc2_cut(&self) -> bool {
        self.fc2_cut && (self.model() == Model::X68030 || self.accel() == Accel::Xellent30)
    }

    pub fn accel(&self) -> Accel {
        let a = match self.accel.as_str() {
            "xellent30" => Accel::Xellent30,
            "040turbo" => Accel::Turbo040,
            "060turbo" => Accel::Turbo060,
            _ => Accel::None,
        };
        if a.fits(self.model()) {
            a
        } else {
            Accel::None
        }
    }

    /// 実際につなぐハードディスク（無効にした欄は空文字にしたもの）
    pub fn hd_active(&self) -> Vec<String> {
        self.hd.iter().enumerate().map(|(i, p)| if self.hd_off.get(i).copied().unwrap_or(false) { String::new() } else { p.clone() }).collect()
    }

    /// ハードディスクの欄ごとの SCSI の ID（つながない欄と、SASI のポートにつなぐ欄は None）。
    /// 有効なディスクだけを上から数えて、ID 0、1… とする。
    pub fn hd_scsi_ids(&self) -> Vec<Option<usize>> {
        let scsi_sasi = self.model() == Model::X68030;
        let need: Vec<bool> = self.hd_active().iter().map(|p| !p.is_empty() && (scsi_sasi || !x68k::sasi::is_sasi_image(Path::new(p)))).collect();
        assign_scsi_ids(&need, if self.cd_drive { usize::try_from(self.cd_id).ok() } else { None })
    }

    /// X68030 の互換モードで、起動のときに押したままにするキーのコード。
    /// 実機の X68030 は、XF3〜XF5 を押したまま起動すると、68030 に対応していないソフトのための互換モードになる
    /// （XF3 は X68000、XF4 は X68000 XVI と同じくらいの速さ、XF5 は最高速）。
    pub fn boot_key_code(&self) -> Option<u8> {
        // 040turbo・060turbo を付けていても、互換モードは使える（Xellent30 は X68000 系のボード）
        if self.model() != Model::X68030 || self.accel() == Accel::Xellent30 {
            return None;
        }
        match self.boot_key.as_str() {
            "xf3" => Some(0x57),
            "xf4" => Some(0x58),
            "xf5" => Some(0x59),
            _ => None,
        }
    }

    /// 互換モードを、入っているディスクに合わせて自動で選ぶか（自動互換判定を切っていれば、選ばずに通常の起動にする）
    pub fn boot_key_auto(&self) -> bool {
        // XF3〜XF5 に固定していなければ自動（前の版の「使わない」も自動として扱う）
        self.auto_compat && self.model() == Model::X68030 && self.accel() != Accel::Xellent30 && !matches!(self.boot_key.as_str(), "xf3" | "xf4" | "xf5")
    }

    /// CD-ROM ドライブの SCSI ID を自動で決めるか
    pub fn cd_auto(&self) -> bool {
        !(0..7).contains(&self.cd_id)
    }

    /// 空ループを 10MHz の速さに合わせるか（`compat` は、いま互換モードで動いているか）
    pub fn wait_loop_on(&self, compat: bool) -> bool {
        match self.wait_loop.as_str() {
            "on" => true,
            "off" => false,
            _ => compat || self.clock_hz() > self.accel().default_clock_hz(self.model()),
        }
    }

    pub fn clock_hz(&self) -> u32 {
        match self.cpu_mhz {
            0 => self.accel().default_clock_hz(self.model()),
            n => n * 1_000_000,
        }
    }

    pub fn capture_path(&self, base: &Path) -> PathBuf {
        if self.capture_dir.is_empty() {
            base.join("capture")
        } else {
            PathBuf::from(&self.capture_dir)
        }
    }

    pub fn bios_path(&self, base: &Path) -> PathBuf {
        if self.bios_dir.is_empty() {
            base.join("BIOS")
        } else {
            PathBuf::from(&self.bios_dir)
        }
    }

    /// 電源の入れ直しが要る項目だけを比べる
    pub fn same_machine(&self, o: &Settings) -> bool {
        self.model == o.model
            && self.ram_mb == o.ram_mb
            && self.cpu_mhz == o.cpu_mhz
            && self.midi == o.midi
            && self.midi_device == o.midi_device
            && self.rs_midi_device == o.rs_midi_device
            && self.fpu == o.fpu
            && self.mmu == o.mmu
            && self.fc2_cut() == o.fc2_cut()
            && self.sram_64k == o.sram_64k
            && self.network == o.network
            && self.polyphon == o.polyphon
            && self.mercury == o.mercury
            && self.rs_midi == o.rs_midi
            && self.accel == o.accel
            && self.himem_mb == o.himem_mb
            && self.scsi == o.scsi
            && self.cd_drive == o.cd_drive
            && self.cd_id == o.cd_id
            && self.mo_drive == o.mo_drive
            && self.hd_active() == o.hd_active()
            && self.host_dirs == o.host_dirs
            && self.host_read_only == o.host_read_only
            && self.bios_dir == o.bios_dir
    }

    pub fn add_recent(&mut self, path: &Path) {
        let p = path.to_string_lossy().to_string();
        self.recent.retain(|x| !x.eq_ignore_ascii_case(&p));
        self.recent.insert(0, p);
        self.recent.truncate(10);
        if let Some(d) = path.parent() {
            self.last_dir = d.to_string_lossy().to_string();
        }
    }
}

/// 設定や SRAM を置くフォルダ。ふつうは実行ファイルのあるフォルダ。
pub fn base_dir() -> PathBuf {
    let exe = std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf()));
    let cwd = std::env::current_dir().ok();
    match (exe, cwd) {
        (Some(e), Some(c)) => {
            if !e.join("BIOS").is_dir() && !e.join(SETTINGS_FILE).is_file() && !OLD_SETTINGS.iter().any(|n| e.join(n).is_file()) && c.join("BIOS").is_dir() {
                c
            } else {
                e
            }
        }
        (Some(e), None) => e,
        (None, Some(c)) => c,
        (None, None) => PathBuf::from("."),
    }
}

/// アクセラレータのキー（設定ファイルに書く名前）
pub fn accel_key(a: Accel) -> &'static str {
    match a {
        Accel::None => "none",
        Accel::Xellent30 => "xellent30",
        Accel::Turbo040 => "040turbo",
        Accel::Turbo060 => "060turbo",
    }
}

/// 機種のキー（設定ファイルに書く名前）
pub fn model_key(m: Model) -> &'static str {
    match m {
        Model::X68000 => "x68000",
        Model::Xvi => "xvi",
        Model::Compact => "compact",
        Model::X68030 => "x68030",
    }
}

/// 設定を書く。書いている途中で止まっても元の設定が残るように、別の名前で書いてから入れ替える。
fn write_settings(base: &Path, t: &str) -> bool {
    let (file, tmp) = (base.join(SETTINGS_FILE), base.join("TwinX68.toml.tmp"));
    if std::fs::write(&tmp, t).is_ok() && std::fs::rename(&tmp, &file).is_ok() {
        return true;
    }
    let _ = std::fs::remove_file(&tmp);
    std::fs::write(&file, t).is_ok()
}

#[derive(Default)]
struct SaveState {
    /// まだ書いていない最新の設定。続けて頼まれたら、古いほうは書かずに捨てる
    next: Option<String>,
    writing: bool,
    /// 最後に書いた結果（失敗なら true）
    failed: bool,
    quit: bool,
}

/// 設定を裏のスレッドで書く。保存先のドライブが詰まって書き込みが返ってこなくても、画面は固まらない。
pub struct SettingsSaver {
    shared: Arc<(Mutex<SaveState>, Condvar)>,
}

impl SettingsSaver {
    pub fn new(base: &Path) -> Self {
        let base = base.to_path_buf();
        Self::with_writer(move |t| write_settings(&base, t))
    }

    fn with_writer(write: impl Fn(&str) -> bool + Send + 'static) -> Self {
        let shared = Arc::new((Mutex::new(SaveState::default()), Condvar::new()));
        let s = shared.clone();
        std::thread::spawn(move || {
            let (m, cv) = &*s;
            let mut g = lock(m);
            loop {
                if let Some(t) = g.next.take() {
                    g.writing = true;
                    drop(g);
                    let ok = write(&t);
                    g = lock(m);
                    g.writing = false;
                    g.failed = !ok;
                    cv.notify_all();
                } else if g.quit {
                    return;
                } else {
                    g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
            }
        });
        Self { shared }
    }

    /// 保存を頼む。待たずに戻る。
    pub fn request(&self, s: &Settings) {
        let Some(t) = s.text() else { return };
        lock(&self.shared.0).next = Some(t);
        self.shared.1.notify_all();
    }

    /// 最後の保存に失敗しているか
    pub fn failed(&self) -> bool {
        lock(&self.shared.0).failed
    }

    /// 頼んだ保存が全部終わるまで、長くても `limit` だけ待つ。終わったら true。
    pub fn finish(&self, limit: Duration) -> bool {
        let (m, cv) = &*self.shared;
        let r = cv.wait_timeout_while(lock(m), limit, |g| g.next.is_some() || g.writing);
        let (g, _) = r.unwrap_or_else(|e| e.into_inner());
        g.next.is_none() && !g.writing
    }
}

impl Drop for SettingsSaver {
    fn drop(&mut self) {
        lock(&self.shared.0).quit = true;
        self.shared.1.notify_all();
    }
}

fn lock(m: &Mutex<SaveState>) -> MutexGuard<'_, SaveState> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod dot_tests {
    use super::*;

    #[test]
    fn whole_multiples() {
        // 768×512 の場所に、画面モードごとに何画素で出すか
        let a = [0.0, 40.0, 768.0, 552.0];
        for (w, h, want) in [(768, 512, [0.0, 40.0, 768.0, 512.0]), (512, 512, [128.0, 40.0, 512.0, 512.0]), (256, 256, [128.0, 40.0, 512.0, 512.0]), (384, 256, [0.0, 40.0, 768.0, 512.0]), (256, 240, [128.0, 56.0, 512.0, 480.0]), (640, 480, [64.0, 56.0, 640.0, 480.0]), (512, 256, [128.0, 40.0, 512.0, 512.0])] {
            assert_eq!(dot_place(w, h, 1, a), Some(want), "{w}x{h}");
        }
        assert_eq!(dot_place(768, 512, 2, [0.0, 40.0, 1536.0, 1064.0]), Some([0.0, 40.0, 1536.0, 1024.0]));
        assert_eq!(dot_place(1024, 848, 2, [0.0, 40.0, 1536.0, 1064.0]), Some([256.0, 128.0, 1024.0, 848.0]));
    }

    #[test]
    fn too_small_or_odd() {
        // 2 倍が入らなければ等倍、等倍も入らなければ None
        assert_eq!(dot_place(768, 512, 2, [0.0, 0.0, 1000.0, 700.0]), Some([116.0, 94.0, 768.0, 512.0]));
        assert_eq!(dot_place(768, 512, 1, [0.0, 0.0, 700.0, 512.0]), None);
        assert_eq!(dot_place(1024, 848, 1, [0.0, 0.0, 768.0, 512.0]), None);
        for (w, h, n) in [(0, 512, 1), (768, 0, 1), (768, 512, 0)] {
            assert_eq!(dot_place(w, h, n, [0.0, 0.0, 800.0, 600.0]), None);
        }
        assert_eq!(dot_place(768, 512, 1, [0.0, 0.0, -5.0, f32::NAN]), None);
        // 拡大率 125% などで端数が出ても、画素の境目から始まる
        let p = dot_place(768, 512, 1, [0.0, 49.5, 768.4, 561.7]).unwrap();
        assert_eq!(p, [0.0, 50.0, 768.0, 512.0]);
        let mut s = Settings { dot_scale: 9, ..Default::default() };
        s.normalize();
        assert_eq!(s.dot_scale, 0);
    }

    #[test]
    fn fps_settings() {
        assert_eq!(parse_color("#FF8000"), Some([255, 128, 0]));
        assert_eq!(parse_color("#ff80ab").map(color_text), Some("#FF80AB".into()));
        for bad in ["", "#", "FF8000", "#FF80", "#FF80000", "#GG0000", "#+10000", "#あい", "白"] {
            assert_eq!(parse_color(bad), None, "{bad}");
        }
        assert!(FPS_COLORS.iter().all(|c| parse_color(c.0).map(color_text).as_deref() == Some(c.0)));
        let mut s = Settings { fps_pos: 5, fps_color: "赤".into(), ..Default::default() };
        s.normalize();
        assert_eq!((s.fps_pos, s.fps_color.as_str()), (0, "#FFFFFF"));
        let mut s = Settings { fps_pos: 4, fps_color: "#00ff66".into(), ..Default::default() };
        s.normalize();
        assert_eq!((s.fps_pos, s.fps_color.as_str()), (4, "#00FF66"));
    }
}

#[cfg(test)]
mod ram_tests {
    use super::*;

    #[test]
    fn x68030_has_at_least_4mb() {
        let ram = |model: &str, ram_mb: usize| {
            let mut s = Settings { model: model.into(), ram_mb, ..Default::default() };
            s.normalize();
            s.ram_mb
        };
        for (n, want) in [(0, 4), (1, 4), (2, 4), (3, 4), (4, 4), (6, 6), (12, 12), (99, 12)] {
            assert_eq!(ram("x68030", n), want, "{n}");
        }
        for m in ["x68000", "xvi", "compact", "知らない機種"] {
            for (n, want) in [(0, 1), (1, 1), (2, 2), (4, 4), (99, 12)] {
                assert_eq!(ram(m, n), want, "{m} {n}");
            }
        }
        // アクセラレータを付けても同じ
        let mut s = Settings { model: "x68030".into(), accel: "060turbo".into(), ram_mb: 2, ..Default::default() };
        s.normalize();
        assert_eq!(s.ram_mb, 4);
    }
}

#[cfg(test)]
mod saver_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    fn named(n: u32) -> Settings {
        Settings { rapid_frames: n as _, ..Default::default() }
    }

    #[test]
    fn stuck_drive_does_not_block_and_last_request_wins() {
        // 書き込みが返ってこないドライブ：合図を送るまで 1 回目の書き込みを止めておく
        let (go, wait) = mpsc::channel::<()>();
        let done = Arc::new(Mutex::new(Vec::new()));
        let d = done.clone();
        let s = SettingsSaver::with_writer(move |t| {
            let _ = wait.recv();
            d.lock().unwrap().push(t.to_string());
            true
        });
        let t0 = Instant::now();
        for n in 1..=5 {
            s.request(&named(n));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!s.failed());
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(!s.finish(Duration::from_millis(50))); // 詰まっていても、決めた時間で戻る
        go.send(()).unwrap();
        go.send(()).unwrap();
        assert!(s.finish(Duration::from_secs(5)));
        // 1 回目と、たまった中でいちばん新しい 1 回だけを書く
        assert_eq!(*done.lock().unwrap(), vec![named(1).text().unwrap(), named(5).text().unwrap()]);
    }

    #[test]
    fn failure_is_reported_and_cleared() {
        let ok = Arc::new(Mutex::new(false));
        let o = ok.clone();
        let s = SettingsSaver::with_writer(move |_| *o.lock().unwrap());
        assert!(s.finish(Duration::ZERO)); // 何も頼んでいなければ、すぐ終わる
        s.request(&named(1));
        assert!(s.finish(Duration::from_secs(5)) && s.failed());
        *ok.lock().unwrap() = true;
        s.request(&named(1));
        assert!(s.finish(Duration::from_secs(5)) && !s.failed());
    }

    #[test]
    fn real_files() {
        let dir = std::env::temp_dir().join(format!("twinx68_saver_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = SettingsSaver::new(&dir);
        s.request(&named(7));
        assert!(s.finish(Duration::from_secs(5)) && !s.failed());
        assert_eq!(std::fs::read_to_string(dir.join(SETTINGS_FILE)).unwrap(), named(7).text().unwrap());
        assert!(!dir.join("TwinX68.toml.tmp").exists());
        // 無いフォルダには書けない
        let bad = SettingsSaver::new(&dir.join("無い"));
        bad.request(&named(7));
        assert!(bad.finish(Duration::from_secs(5)) && bad.failed());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod hd_id_tests {
    use super::assign_scsi_ids;

    #[test]
    fn active_rows_take_ids_from_zero() {
        // 上の欄が無効・空きでも、最初の有効なディスクが ID 0 になる
        let mut need = vec![false; 15];
        need[5] = true;
        assert_eq!(assign_scsi_ids(&need, None)[5], Some(0));
        // 2 台目からは続きの番号。CD-ROM に決めてある ID は避ける
        need[7] = true;
        need[9] = true;
        let ids = assign_scsi_ids(&need, Some(1));
        assert_eq!((ids[0], ids[5], ids[7], ids[9]), (None, Some(0), Some(2), Some(3)));
        // 7 台を超えた分はつなげない
        let ids = assign_scsi_ids(&[true; 8], None);
        assert_eq!((ids[6], ids[7]), (Some(6), None));
    }
}
