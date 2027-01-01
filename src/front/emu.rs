//! エミュレーションを回すスレッド。

use super::audio::{AudioShared, Resampler};
use super::config::{model_key, protect_index, Settings};
use super::joy::{Held, JoyState};
use super::midi_in::MidiIn;
use super::midi_out::MidiOut;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x68k::bus::{Accel, Config, Model, SRAM_SIZE, SRAM_SIZE_64K};
use x68k::machine::{load_roms, state_info, Machine};
use x68k::disk::Disk;
use x68k::record::{Recorder, WavWriter};
use x68k::virus;

pub enum Cmd {
    Key(u8, bool),
    /// 押してすぐ離す
    KeyPulse(u8),
    ReleaseKeys,
    /// CPU クロックを、動かしたまま変える（MHz。0 は機種の標準）
    SetClock(u32),
    MouseMove(i32, i32),
    MouseButtons(bool, bool),
    /// ゲームパッドの状態（ポート、PPI に見せるビット列）
    Joy(usize, Held),
    /// ジョイスティックポートにつなぐコントローラの種類
    JoyKind(usize, x68k::joyport::PadKind),
    /// キーボードで押したジョイスティック 1 のボタン（ビット、連射かどうか、押した・離した）
    JoyKey(u8, bool, bool),
    /// 連射の速さ（押す・離すを切り替える間隔のフレーム数）
    RapidFrames(u32),
    InsertFd(usize, PathBuf),
    EjectFd(usize),
    /// CD-ROM を入れる（イメージのパスか、"E:" の形のドライブ名）
    InsertCd(String),
    EjectCd,
    InsertMo(PathBuf),
    EjectMo,
    Reset,
    Nmi,
    /// 設定を変えて電源を入れ直す
    Restart(Box<Settings>),
    /// 互換モードの設定を変える（次の電源投入・リセットから働く）
    BootKey(String),
    /// 空ループの速さの合わせ方
    WaitLoop(String),
    /// 横 1 ラインのスプライトを 32 枚までにするか
    SpriteLimit(bool),
    /// 絵の大きさを実機のモニタに合わせるか（録画に使う）
    RealSize(bool),
    /// FPS を出す隅（0 は出さない）と文字の色（録画に使う）
    Fps(u32, String),
    AdpcmDouble(bool),
    /// フロッピーを実機と同じ速さで読み書きするか
    FdRealSpeed(bool),
    /// ディスクに合わせて自動で設定するか（次にディスクを入れたとき・電源投入・リセットから働く）
    AutoCompat(bool),
    /// ウイルスを調べるか、見つけたら取り除くか
    Virus(bool, bool),
    /// 音の変換を高品質にするか
    AudioHq(bool),
    /// FM 音源、ADPCM、CD の音楽
    Volumes(f32, f32, f32),
    /// MIDI の音量
    MidiVolume(f32),
    /// MIDI の入力元（空なら使わない）
    MidiInDevice(String),
    /// いまの状態をファイルに書き出す（ファイル、お知らせに出す名前）
    SaveState(PathBuf, String),
    /// ファイルから状態を読み込む（ファイル、お知らせに出す名前）
    LoadState(PathBuf, String),
    /// 録画を始める（書き出す MP4 のファイル）
    /// 録画を始める。2 つめは、MIDI 音源の音の入れ方。
    RecordStart(PathBuf, x68k::loopback::Mode),
    RecordStop,
    /// 音だけの録音を始める（書き出す WAV のファイル）
    WavStart(PathBuf, x68k::loopback::Mode),
    WavStop,
    /// フロッピーの書き込み禁止を切り替える（ドライブ、禁止するか）
    ProtectFd(usize, bool),
    /// イメージ（パス）の書き込み禁止を決めてから、ドライブに入れる
    InsertFdProtect(usize, PathBuf, bool),
    /// 一時停止する・解除する
    Pause(bool),
    /// 巻き戻しの記録をするか
    RewindOn(bool),
    /// 巻き戻し中にして、「何秒前」の画面を見せる（0 なら、巻き戻す前の画面）
    RewindSeek(f32),
    /// いま見せている時点から再開する
    RewindResume,
    /// 速さの倍率（1.0 が等速、0 なら上限なし）
    Rate(f32),
    /// 文字をキーボードから打ち込む（半角の英数字と記号、改行）
    TypeText(String),
    Quit,
}

#[derive(Clone, Default)]
pub struct FdStatus {
    /// 本体が中身を読まずに排出したディスク（パスと、そのときの書き込み禁止）。ドライブが空のあいだだけ
    pub rejected: Option<(PathBuf, bool)>,
    pub path: Option<PathBuf>,
    pub access: bool,
    pub blink: bool,
    pub protect: bool,
}

#[derive(Clone, Default)]
pub struct Status {
    pub fd: [FdStatus; 2],
    pub hd_present: bool,
    pub hd_access: bool,
    /// CD-ROM ドライブがあるか（SCSI があるときだけ）と、その SCSI ID
    pub cd_present: bool,
    /// 互換モードを選んでいるが、ハードディスクから起動するので使っていない
    pub compat_off: bool,
    /// いま使っている互換モードのキー（設定で選んだもの、または自動で選んだもの）
    pub compat_key: Option<u8>,
    pub cd_id: usize,
    /// MO ドライブの SCSI ID（つないでいなければ None）と、入っているディスク
    pub mo_id: Option<usize>,
    pub mo: Option<String>,
    pub mo_access: bool,
    pub mo_protect: bool,
    /// 入っている CD（イメージのパスか "E:"）
    pub cd: Option<String>,
    pub cd_access: bool,
    /// 入っている CD が X68000 の起動ディスクか
    pub cd_bootable: bool,
    pub power_off: bool,
    /// 巻き戻せる長さ（秒）
    pub rew_len: f32,
    /// 巻き戻し中なら、いま見せている時点（何秒前か）
    pub rew_pos: Option<f32>,
    /// 起動できなかった理由（BIOS が無いなど）
    pub error: Option<String>,
    /// 画面に少しのあいだ出すお知らせ
    pub notices: Vec<String>,
    /// 実機に対する速さ（1.0 が等速）
    pub speed: f32,
    pub midi_name: String,
    /// エミュレータのスレッドが一度でも状態を書いたか
    pub ready: bool,
    /// ステートに合わせて切り替えた本体の設定（画面側が受け取って自分の設定に写す）
    pub applied: Option<Box<Settings>>,
    /// 録画中なら、書いているファイルの名前と、始めてからの秒数
    pub recording: Option<(String, u32)>,
    /// 録音中なら、同じく
    pub wav: Option<(String, u32)>,
    pub paused: bool,
    /// 速さの倍率（1.0 が等速、0 なら上限なし）
    pub rate: f32,
    /// 打ち込みの残りの文字数
    pub typing: usize,
    /// キーボードの LED（bit0 かな、1 ローマ字、2 コード入力、3 CAPS、4 INS、5 ひらがな、6 全角）
    pub kb_leds: u8,
    /// 押されているキー（ビット n がスキャンコード n）
    pub kb_pressed: u128,
}

#[derive(Default)]
pub struct FrameBuf {
    pub w: usize,
    pub h: usize,
    /// 実機のモニタに映したときの、絵の位置と大きさ
    pub place: x68k::video::Place,
    pub pix: Vec<u32>,
    pub serial: u64,
    /// 本体が 1 秒に作っている画面の枚数（間引いて届けなかったものも数える）
    pub fps: f32,
}

pub struct Shared {
    pub frame: Mutex<FrameBuf>,
    pub status: Mutex<Status>,
    pub audio: Arc<AudioShared>,
}

impl Shared {
    pub fn new(audio: Arc<AudioShared>) -> Arc<Shared> {
        Arc::new(Shared { frame: Mutex::new(FrameBuf::default()), status: Mutex::new(Status::default()), audio })
    }
}

/// 互換モードのキーを離すまでに、フロッピーの命令が済む回数（最初の 1 回より前にキーが見られることを 030・040turbo・060turbo で確認）
const BOOT_KEY_READS: u32 = 4;
/// 1 回に進める時間。MIDI の送り出しの細かさでもある。
const SLICE_NS: u64 = 2_000_000;

struct Emu {
    base: PathBuf,
    settings: Settings,
    shared: Arc<Shared>,
    ctx: eframe::egui::Context,
    machine: Option<Machine>,
    midi: MidiOut,
    /// RS-MIDI だけの出力先（MIDI ボードと別の出力先を選んだときだけ開く）
    midi_rs: MidiOut,
    midi_in: MidiIn,
    /// イーサネットボードの相手側（内蔵の中継）。ボードを入れているあいだだけ動かす。
    nat: Option<x68k::nat::Nat>,
    resampler: Resampler,
    pulses: Vec<(u64, u8)>,
    /// X68030 の互換モードで、起動のときに押したままにしているキー（離す時刻、キーコード）
    boot_hold: Option<(u64, u8, u32)>,
    /// 電源投入・リセットのあと、この時刻になっても起動できるディスクが無ければ知らせる
    no_boot_check: Option<u64>,
    compat_off: bool,
    /// いま互換モードで動いているか（起動・リセットのときに決まる）
    compat_on: bool,
    /// 自動で選んだ互換モードのキー（この起動のあいだ）
    auto_key: Option<u8>,
    notices: Vec<String>,
    /// 本体が中身を読まずに排出したディスク（ドライブごと）
    rejected: [Option<(PathBuf, bool)>; 2],
    error: Option<String>,
    /// ジョイスティック 2 本の状態（パッド、キーボード、連射）
    joy: JoyState,
    recorder: Option<Recorder>,
    /// 録画を始めてからの、本体の中の時間
    rec_ns: u64,
    /// ウイルスの見回りまでのフレーム数
    virus_tick: u32,
    wav: Option<WavWriter>,
    /// MIDI 音源の音も録るために、このアプリが鳴らしている音を取り込んでいるあいだ Some。
    /// あるあいだは、録画・録音には本体の音を直接入れず、取り込んだ音（本体の音＋MIDI）を入れる。
    loopback: Option<x68k::loopback::Loopback>,
    lb_buf: Vec<i16>,
    /// 録画の頭で捨てる、取り込んだ音の残り（取り込んだ音は遅れて届くので、その分前へ詰める）
    rec_skip: usize,
    /// 巻き戻しの記録、記録をするか、巻き戻し中なら見せている記録（中の None は、巻き戻す前の状態）
    rew: x68k::rewind::Rewind,
    rew_on: bool,
    rew_view: Option<Option<usize>>,
    /// 巻き戻し中の画面を、最後に録画へ入れた時刻
    rew_rec: Option<Instant>,
    paused: bool,
    /// 各ドライブで、知らせを出し終えたディスクの指紋（同じディスクについて何度も知らせないため）
    disk_seen: [Option<u64>; 2],
    /// 自動の書き込み禁止を、ユーザーが外したディスクの指紋
    unprotected: Vec<u64>,
    rate: f32,
    /// 打ち込む文字（キーコード、SHIFT を押すか）と、いまの文字の進み具合
    typing: VecDeque<(u8, bool)>,
    type_phase: u8,
}

fn build(settings: &Settings, base: &Path, notices: &mut Vec<String>) -> Result<Machine, String> {
    let model = settings.model();
    let bios = settings.bios_path(base);
    if !bios.is_dir() {
        return Err(format!("BIOS フォルダが見つかりません\n{}", bios.display()));
    }
    let accel = settings.accel();
    let roms = load_roms(&bios, model, accel)?;
    let scsi_ext = settings.scsi && model == Model::X68000;
    if scsi_ext && roms.scsi_ex.is_none() {
        notices.push("SCSIEXROM.DAT が無いので、SCSI ボードは使えません".into());
    }
    if model != Model::X68000 && roms.scsi_in.is_none() {
        notices.push("SCSIINROM.DAT が無いので、内蔵 SCSI は使えません".into());
    }
    // SRAM は機種ごとに分ける。その機種のものがまだ無ければ、前の版で全機種が使っていた SRAM.DAT の内容から始める
    let read = |name: &str| std::fs::read(base.join(name)).ok().filter(|d| d.len() == 0x4000);
    let mut sram = read(sram_file(model)).or_else(|| read(sram_file(Model::X68000)));
    // SRAM にウイルスが入っていたら、取り除いてから使う
    let sram_cleaned = sram.as_mut().map(|d| virus::clean_sram(d)).unwrap_or(false);
    if sram_cleaned {
        notices.push(SRAM_VIRUS_NOTICE.into());
    }
    let cfg = Config { model, ram_mb: settings.ram_mb, clock_hz: settings.clock_hz(), midi: settings.midi, fpu: settings.fpu, scsi_ext, mmu: settings.mmu, accel, himem_mb: settings.himem_mb };
    // 増設した 48KB は別のファイルに置き、もとの 16KB のファイルの形は変えない
    if settings.sram_64k {
        let mut d = sram.unwrap_or_else(|| vec![0u8; SRAM_SIZE]);
        let ext = std::fs::read(base.join(sram_ext_file(model))).ok().filter(|e| e.len() == SRAM_SIZE_64K - SRAM_SIZE);
        d.extend(ext.unwrap_or_else(|| vec![0u8; SRAM_SIZE_64K - SRAM_SIZE]));
        sram = Some(d);
    }
    let mut m = Machine::new(cfg, roms, sram);
    if sram_cleaned {
        m.bus.sram_dirty = true;
    }
    m.bus.fc2_cut = settings.fc2_cut();
    m.bus.net.enabled = settings.network;
    m.bus.scc.rsmidi = settings.rs_midi;
    m.bus.mercury.set_enabled(settings.mercury, m.bus.now);
    if settings.polyphon && !m.bus.set_polyphon(true) {
        notices.push("U17-EPROM.ROM が BIOS フォルダに無いので、POLYPHON ボードは使えません".into());
    }
    m.bus.opm_volume = settings.fm_volume;
    m.bus.adpcm_volume = settings.adpcm_volume;
    m.bus.video.sprite_limit = settings.sprite_limit;
    m.bus.adpcm.double = settings.adpcm_double;
    m.bus.fdc.real_speed = settings.fd_real_speed;
    m.bus.cd_volume = settings.cd_volume;
    // PC のフォルダを見せる装置（WindrvXM）
    let mut host = Vec::new();
    for p in settings.host_dirs.iter().filter(|p| !p.is_empty()) {
        if Path::new(p).is_dir() {
            host.push(std::path::PathBuf::from(p));
        } else {
            notices.push(format!("共有するフォルダが見つかりません\n{}", p));
        }
    }
    m.bus.hostfs.set_roots(host, settings.host_read_only);
    // SASI 用のイメージ（HDF）は、X68000 では上から順に SASI のドライブ 0、1… としてつなぐ。
    // SCSI 内蔵の機種には SASI が無いので、その欄の ID の SCSI につないだ SASI のディスクにする。
    let hd = settings.hd_active();
    let is_sasi: Vec<bool> = hd.iter().map(|p| !p.is_empty() && x68k::sasi::is_sasi_image(Path::new(p))).collect();
    let scsi_sasi = m.sasi_on_scsi();
    let mut sasi_drive = 0;
    for (id, p) in hd.iter().enumerate() {
        if !is_sasi[id] || scsi_sasi {
            continue;
        }
        if sasi_drive >= crate::front::config::HD_SLOTS {
            continue;
        }
        match m.attach_sasi(sasi_drive, Path::new(p)) {
            Ok(()) => sasi_drive += 1,
            Err(e) => notices.push(format!("SASI のディスクをつなげません\n{}", e)),
        }
    }
    if m.bus.spc_in.present || m.bus.spc_ex.present {
        let ids = settings.hd_scsi_ids();
        for (row, p) in hd.iter().enumerate() {
            if p.is_empty() || (is_sasi[row] && !scsi_sasi) {
                continue;
            }
            let Some(id) = ids[row] else {
                notices.push(format!("SCSI の ID が空いていないので、つなげません（ID 0〜6 の 7 台まで）\n{}", p));
                continue;
            };
            if is_sasi[row] {
                if scsi_sasi {
                    if let Err(e) = m.attach_scsi_sasi(id, Path::new(p)) {
                        notices.push(format!("SASI のディスクをつなげません\n{}", e));
                    }
                }
                continue;
            }
            if let Err(e) = m.attach_scsi(id, Path::new(p)) {
                notices.push(format!("SCSI ID{} のディスクを開けません\n{}", id, e));
            }
        }
        // HDF を外したあとに SRAM の SASI フラグが残らないよう、いまの構成に合わせる
        m.sync_sasi_flags();
        // CD-ROM ドライブは、ハードディスクのあとでつなぐ（自動のときは、CD が入っていれば ID 0、空なら ID 6。下の place_cd）
        if settings.cd_drive {
            if (0..7).contains(&settings.cd_id) {
                if !m.attach_cd_drive_at(settings.cd_id as usize) {
                    notices.push(format!("SCSI ID {} はハードディスクが使っているので、CD-ROM ドライブをつなげません", settings.cd_id));
                }
            } else if m.attach_cd_drive().is_none() {
                notices.push("SCSI ID が空いていないので、CD-ROM ドライブをつなげません".into());
            }
        }
        if settings.cd_drive && m.has_cd() && !settings.cd.is_empty() {
            if let Err(e) = m.insert_cd(&settings.cd, false) {
                notices.push(format!("CD-ROM を開けません\n{}", e));
            }
        }
        if settings.cd_auto() {
            m.place_cd();
        }
        if settings.mo_drive {
            if m.attach_mo_drive().is_none() {
                notices.push("SCSI ID が空いていないので、MO ドライブをつなげません".into());
            } else if !settings.mo.is_empty() {
                if let Err(e) = m.set_mo(Some(Path::new(&settings.mo)), false) {
                    notices.push(format!("MO を開けません\n{}\n{}", settings.mo, e));
                }
            }
        }
    }
    Ok(m)
}

/// 機種ごとの SRAM のファイル（名前は XM6 TypeG と同じ）
fn sram_file(model: Model) -> &'static str {
    match model {
        Model::X68000 => "SRAM.DAT",
        Model::Xvi => "SRAMXVI.DAT",
        Model::Compact => "SRAMCMP.DAT",
        Model::X68030 => "SRAM030.DAT",
    }
}

/// SRAM を 64KB に増設したときの、増えた 48KB のファイル
fn sram_ext_file(model: Model) -> &'static str {
    match model {
        Model::X68000 => "SRAM_48K.DAT",
        Model::Xvi => "SRAMXVI_48K.DAT",
        Model::Compact => "SRAMCMP_48K.DAT",
        Model::X68030 => "SRAM030_48K.DAT",
    }
}

/// SRAM をファイルへ書く。全部書けたら true
fn save_sram(base: &Path, model: Model, sram: &[u8]) -> bool {
    let (std, ext) = sram.split_at(SRAM_SIZE);
    std::fs::write(base.join(sram_file(model)), std).is_ok() && (ext.is_empty() || std::fs::write(base.join(sram_ext_file(model)), ext).is_ok())
}

const SRAM_VIRUS_NOTICE: &str = "SRAM のウイルスを取り除きました\n起動セクタに感染するウイルスが SRAM に入っていたので、起動の設定を標準に戻しました";

/// ウイルスの検査のしかた
struct VirusOpt {
    check: bool,
    clean: bool,
    /// 書き込み禁止にしてあるイメージ（ファイルは書き換えない）
    protect: Vec<String>,
}

impl VirusOpt {
    fn new(s: &Settings) -> VirusOpt {
        VirusOpt { check: s.virus_check, clean: s.virus_check && s.virus_clean, protect: s.protect.clone() }
    }

    /// 書き込み禁止にしていなければ、イメージファイルからウイルスを取り除く。取り除けたら true
    fn clean_file(&self, path: &Path) -> bool {
        protect_index(&self.protect, path).is_none() && virus::clean_file(path).unwrap_or(false)
    }
}

const VIRUS_CLEANED: &str = "ウイルスを取り除きました";
const VIRUS_MEMORY_ONLY: &str = "ファイルは書き込み禁止なので、感染したままです（動かすあいだだけ取り除きます）";

fn virus_eject_note(name: &str, clean: bool) -> String {
    let more = if clean {
        "標準の形のディスクでないため、取り除けません"
    } else {
        "設定の「ディスク」で「見つけたら取り除く」を入れると、取り除いて使えます"
    };
    format!("ウイルスに感染したディスクなので、取り出しました\n{}\n{}", name, more)
}

/// フロッピーを入れる。起動セクタにウイルスのいるイメージは、取り除いてから入れるか、入れずに知らせる（設定による）。
/// 入れたときに知らせることがあれば Ok(Some(…))。
fn insert_fd(m: &mut Machine, drive: usize, path: &Path, opt: &VirusOpt) -> Result<Option<String>, String> {
    let insert = |m: &mut Machine| m.insert_floppy(drive, path).map_err(|e| format!("ディスクを読めません\n{}", e));
    // いま入っているのと同じイメージかもしれないので、書き込みを先にファイルへ出してから調べる
    m.flush_disks();
    let bad = opt.check && Disk::load(path).map(|d| virus::disk_infected(&d)).unwrap_or(false);
    if !bad {
        return insert(m).map(|_| None);
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if opt.clean {
        if opt.clean_file(path) {
            return insert(m).map(|_| Some(format!("{}\n{}", VIRUS_CLEANED, name)));
        }
        // ファイルに書けないときは、入れたディスクの中身からだけ取り除く
        insert(m)?;
        if clean_drive(m, drive) {
            return Ok(Some(format!("{}\n{}\n{}", VIRUS_CLEANED, name, VIRUS_MEMORY_ONLY)));
        }
    }
    drop_drive(m, drive);
    Err(virus_eject_note(&name, opt.clean))
}

/// ドライブに入っている（入れている途中の）ディスクに、ウイルスがいるか
fn drive_infected(m: &Machine, drive: usize) -> bool {
    m.bus.fdc.drives[drive].disk.as_ref().is_some_and(virus::disk_infected) || m.bus.fdc.pending[drive].as_ref().is_some_and(virus::disk_infected)
}

/// ドライブに入っている（入れている途中の）ディスクの中身から、ウイルスを取り除く。どこにもいなくなったら true
fn clean_drive(m: &mut Machine, drive: usize) -> bool {
    if let Some(d) = m.bus.fdc.drives[drive].disk.as_mut() {
        virus::clean_disk(d);
    }
    if let Some(d) = m.bus.fdc.pending[drive].as_mut() {
        virus::clean_disk(d);
    }
    !drive_infected(m, drive)
}

/// 感染したディスクを外す。感染した中身はファイルへ出さない
fn drop_drive(m: &mut Machine, drive: usize) {
    if let Some(d) = m.bus.fdc.drives[drive].disk.as_mut() {
        if virus::disk_infected(d) {
            d.dirty = false;
        }
    }
    m.bus.fdc.pending[drive] = None;
    m.eject_floppy(drive);
}

/// 動いているあいだの見回り。SRAM にウイルスが入ったら取り除く（検査を切っていても行う。SRAM に残ると、次に電源を
/// 入れたときからほかのディスクへ広がるため）。ドライブに感染したディスクがあれば、取り除くか取り出す
/// （ステートの読み込みなど、入れるときの検査を通らない経路の分）。
fn virus_sweep(m: &mut Machine, notices: &mut Vec<String>, opt: &VirusOpt) {
    if virus::clean_sram(&mut m.bus.sram) {
        m.bus.sram_dirty = true;
        notices.push(SRAM_VIRUS_NOTICE.into());
    }
    if !opt.check {
        return;
    }
    for drive in 0..2 {
        if !drive_infected(m, drive) {
            continue;
        }
        let path = m.floppy_path(drive).unwrap_or_default();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if opt.clean && clean_drive(m, drive) {
            opt.clean_file(&path);
            let left = Disk::load(&path).map(|d| virus::disk_infected(&d)).unwrap_or(false);
            notices.push(format!("{}\nドライブ {}：{}{}", VIRUS_CLEANED, drive, name, if left { format!("\n{}", VIRUS_MEMORY_ONLY) } else { String::new() }));
            continue;
        }
        drop_drive(m, drive);
        notices.push(virus_eject_note(&format!("ドライブ {}：{}", drive, name), opt.clean));
    }
}

impl Emu {
    /// ディスクと SRAM をファイルへ書き戻す
    fn flush_files(&mut self) {
        if let Some(m) = self.machine.as_mut() {
            m.flush_disks();
            if m.bus.sram_dirty {
                if save_sram(&self.base, m.bus.cfg.model, &m.bus.sram) {
                    m.bus.sram_dirty = false;
                }
            }
        }
    }

    /// 設定に合わせて MIDI 入力を開け閉めする
    fn sync_midi_in(&mut self) {
        let want = if self.settings.midi || self.settings.rs_midi { self.settings.midi_in_device.clone() } else { String::new() };
        if self.midi_in.name != want {
            // 同じデバイスは二重に開けないので、先に閉じる
            self.midi_in = MidiIn::default();
            match MidiIn::open(&want) {
                Ok(m) => self.midi_in = m,
                Err(e) => self.notices.push(format!("MIDI 入力を開けません\n{}", e)),
            }
        }
        // 止まっているあいだに溜まった分は捨てる
        self.midi_in.take();
    }

    /// 設定に合わせて MIDI の出力と入力を開け閉めする
    fn sync_midi(&mut self) {
        self.sync_midi_in();
        // POLYPHON ボードの MIDI OUT は MIDI ボードと同じ出力先へ送る。RS-MIDI は、出力先を選んでいなければ同じところへ送る
        let rs_own = self.settings.rs_midi && !self.settings.rs_midi_device.is_empty();
        if self.settings.midi || self.settings.polyphon || (self.settings.rs_midi && !rs_own) {
            if !self.midi.is_open() || (!self.settings.midi_device.is_empty() && self.midi.name != self.settings.midi_device) {
                self.midi = MidiOut::closed();
                // RS-MIDI 用に同じ出力先を開いたままだと、二重に開くことになって失敗する。先に閉じておく（要るなら下で開き直す）
                if self.midi_rs.is_open() && (self.settings.midi_device.is_empty() || self.midi_rs.name == self.settings.midi_device) {
                    self.midi_rs = MidiOut::closed();
                }
                match MidiOut::open(&self.settings.midi_device) {
                    Ok(m) => self.midi = m,
                    Err(e) => self.notices.push(format!("MIDI 出力を開けません\n{}", e)),
                }
            }
        } else {
            self.midi = MidiOut::closed();
        }
        // RS-MIDI の出力先。MIDI ボードと同じ出力先を選んだときは、開いてあるものを使う（同じ出力先は 2 つ開けない）
        if rs_own && !(self.midi.is_open() && self.midi.name == self.settings.rs_midi_device) {
            if !self.midi_rs.is_open() || self.midi_rs.name != self.settings.rs_midi_device {
                self.midi_rs = MidiOut::closed();
                match MidiOut::open(&self.settings.rs_midi_device) {
                    Ok(m) => self.midi_rs = m,
                    Err(e) => self.notices.push(format!("RS-MIDI の出力を開けません\n{}", e)),
                }
            }
        } else {
            self.midi_rs = MidiOut::closed();
        }
        self.midi.set_volume(self.settings.midi_volume);
        self.midi_rs.set_volume(self.settings.midi_volume);
    }

    /// 鳴っている音をすべて止める（両方の出力先）
    fn midi_silence(&mut self) {
        self.midi.all_notes_off();
        self.midi_rs.all_notes_off();
    }

    /// いまの状態をファイルに書き出す
    fn state_save(&mut self, path: &Path, label: &str) {
        let Some(m) = self.machine.as_mut().filter(|m| !m.bus.power_off) else {
            self.notices.push("電源が入っていないので、保存できません".into());
            return;
        };
        // 入れ替えの途中のディスクは、入れてしまってから保存する（ステートには「入っている」と記録されるので）
        let now = m.bus.now;
        m.bus.fdc.poll_pending(now, true);
        let data = m.save_state();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // 書いている途中で落ちても前のファイルが残るように、別名で書いてから置き換える
        let tmp = path.with_extension("tmp");
        match std::fs::write(&tmp, &data).and_then(|_| std::fs::rename(&tmp, path)) {
            Ok(()) => self.notices.push(format!("{}に保存しました", label)),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                self.notices.push(format!("ステートを保存できません\n{}", e));
            }
        }
    }

    /// ファイルから状態を読み込む。機種などが違うときは、ステートに合わせて本体を作り直す。
    fn state_load(&mut self, path: &Path, label: &str) {
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(e) => {
                self.notices.push(format!("ステートを読み込めません\n{}", e));
                return;
            }
        };
        let info = match state_info(&data) {
            Ok(i) => i,
            Err(e) => {
                self.notices.push(format!("ステートを読み込めません\n{}", e));
                return;
            }
        };
        let same = self.machine.as_ref().map(|m| m.bus.cfg == info.config).unwrap_or(false);
        let result = if same {
            self.machine.as_mut().unwrap().load_state(&data)
        } else {
            // ステートを保存したときの本体に合わせる。うまくいくまで、いまの本体は残しておく。
            let c = &info.config;
            let mut s = self.settings.clone();
            s.model = model_key(c.model).to_string();
            s.ram_mb = c.ram_mb;
            s.cpu_mhz = if c.clock_hz == c.accel.default_clock_hz(c.model) { 0 } else { (c.clock_hz + 500_000) / 1_000_000 };
            s.accel = super::config::accel_key(c.accel).to_string();
            if c.accel == x68k::bus::Accel::Turbo060 {
                s.himem_mb = c.himem_mb;
            }
            s.midi = c.midi;
            s.fpu = c.fpu;
            if c.model == Model::X68030 || c.accel == x68k::bus::Accel::Xellent30 {
                s.mmu = c.mmu;
            }
            if c.model == Model::X68000 {
                s.scsi = c.scsi_ext;
            }
            self.flush_files();
            let mut notes = Vec::new();
            match build(&s, &self.base, &mut notes) {
                Ok(mut m) => match m.load_state(&data) {
                    Ok(mut n) => {
                        self.machine = Some(m);
                        self.settings = s.clone();
                        self.error = None;
                        self.sync_midi();
                        let mut st = match self.shared.status.lock() {
                            Ok(s) => s,
                            Err(e) => e.into_inner(),
                        };
                        st.applied = Some(Box::new(s));
                        drop(st);
                        notes.push("ステートに合わせて、本体の設定を切り替えました".into());
                        notes.append(&mut n);
                        Ok(notes)
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            }
        };
        match result {
            Ok(mut notes) => {
                // 読み込む前から押していたキーや鳴っていた音を残さない
                self.midi_silence();
                self.pulses.clear();
                self.boot_hold = None;
                self.no_boot_check = None;
                self.resampler.clear(&self.shared.audio);
                if let Some(m) = self.machine.as_mut() {
                    let now = m.bus.now;
                    m.bus.keyboard.release_all(now);
                    self.joy.apply(&mut m.bus);
                    m.bus.opm_volume = self.settings.fm_volume;
                    m.bus.adpcm_volume = self.settings.adpcm_volume;
                    m.bus.cd_volume = self.settings.cd_volume;
                    // 見つからなかったディスクは読み込みのお知らせに入っているので、排出のお知らせは出さない
                    m.bus.fdc.ejected = [false; 4];
                }
                self.notices.push(format!("{}を読み込みました", label));
                self.notices.append(&mut notes);
            }
            Err(e) => self.notices.push(format!("ステートを読み込めません\n{}", e)),
        }
    }

    fn power_on(&mut self, keep_fd: [Option<PathBuf>; 2]) {
        self.rew.clear();
        self.rew_view = None;
        self.flush_files();
        self.midi_silence();
        self.machine = None;
        self.pulses.clear();
        self.resampler.clear(&self.shared.audio);
        self.error = None;
        self.sync_midi();
        match build(&self.settings, &self.base, &mut self.notices) {
            Ok(mut m) => {
                for (d, p) in keep_fd.iter().enumerate() {
                    if let Some(p) = p {
                        match insert_fd(&mut m, d, p, &VirusOpt::new(&self.settings)) {
                            Ok(note) => self.notices.extend(note),
                            Err(e) => self.notices.push(e),
                        }
                    }
                }
                // 押したままのボタンを引き継ぐ
                self.joy.apply(&mut m.bus);
                self.machine = Some(m);
                self.apply_protect();
                self.hold_boot_key();
                self.check_disks();
                // OS-9/X68000 のハードディスクは、68000 の機種でしか動かない
                if self.settings.model() == Model::X68030 {
                    if let Some(p) = self.settings.hd_active().iter().filter(|p| !p.is_empty()).find(|p| x68k::compat::is_os9_harddisk(Path::new(p.as_str()))) {
                        let name = Path::new(p.as_str()).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        self.notices.push(format!("OS-9/X68000 は 68000 の機種専用です\n{}\n設定で機種を X68000・XVI・Compact にしてください", name));
                    }
                }
            }
            Err(e) => self.error = Some(e),
        }
        self.publish_status(1.0);
    }

    /// 入っているディスクを、動かし方の表（[`x68k::compat`]）と照らす。ディスクを入れたとき、電源を入れたとき、
    /// リセットしたときに呼ぶ。
    ///
    /// - メモリが多いと動かないソフト: 動く大きさに設定を変えて、電源を入れ直す
    /// - 書き込み禁止でないと動かないソフト: 書き込み禁止にする
    /// - X68030 の互換モードでないと動かないソフト: 知らせる（切り替えはしない）
    ///
    /// 自動互換判定を切っているときは、どれも知らせるだけにする。
    /// 知らせは、同じディスクがドライブに入っているあいだは 1 回だけ出す。
    fn check_disks(&mut self) {
        use x68k::compat;
        let Some(m) = self.machine.as_mut() else {
            return;
        };
        // 040turbo・060turbo を付けていても、Human68k 2.x は通常の起動では動かない
        let x68030 = self.settings.model() == Model::X68030 && self.settings.accel() != Accel::Xellent30;
        let key = self.settings.boot_key_code();
        let auto = self.settings.boot_key_auto();
        let auto_key = self.auto_key;
        // Xellent30 は電源を入れたときは 68000 で動くので、X68000 系ならアクセラレータつきでも 68000 で起動する
        let cpu68000 = self.settings.model() != Model::X68030;
        let mut ram: Option<(usize, String)> = None;
        let mut notes = Vec::new();
        // ドライブ 1 から起動することになるディスクは、互換モードでは動かない（起動のときに note_boot_drive1 で知らせる）
        let boot = compat::boot_drive(&mut m.bus.fdc);
        for d in 0..2 {
            let Some(disk) = m.bus.fdc.disk_mut(d) else {
                self.disk_seen[d] = None;
                continue;
            };
            let hash = disk.content_hash();
            let new = self.disk_seen[d] != Some(hash);
            self.disk_seen[d] = Some(hash);
            let name = disk.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let info = compat::lookup(hash);
            if let Some(i) = info {
                let max = i.max_ram as usize;
                if max > 0 && self.settings.ram_mb > max && ram.as_ref().map(|r| max < r.0).unwrap_or(true) {
                    if self.settings.auto_compat {
                        ram = Some((max, name.clone()));
                    } else if new {
                        notes.push(format!("メモリが {}MB より多いと動きません\n{}\n設定の「メモリ」で減らしてください", max, name));
                    }
                }
                if i.flags & compat::WP != 0 && !disk.write_protect && !self.settings.auto_compat {
                    if new {
                        notes.push(format!("書き込み禁止にしないと動きません\n{}\nドライブのメニューで「書き込み禁止」にしてください", name));
                    }
                } else if i.flags & compat::WP != 0 && !disk.write_protect && !self.unprotected.contains(&hash) {
                    disk.write_protect = true;
                    if new {
                        notes.push(format!("書き込み禁止で読み込みます\n{}", name));
                    }
                }
            }
            if new && d == 0 && !cpu68000 && compat::is_os9_floppy(disk) {
                notes.push(format!("OS-9/X68000 は 68000 の機種専用です\n{}\n設定で機種を X68000・XVI・Compact にしてください", name));
            }
            if new && x68030 {
                match info {
                    // XVI で動いて、X68030 では通常の起動でも互換モードでも動かないと確かめたもの
                    Some(i) if i.no_030 => {
                        notes.push(format!("X68030 では起動しません（互換モードでも同じです）\n{}\n設定で機種を X68000・XVI・Compact にしてください", name));
                    }
                    Some(i) if auto => {
                        if let Some(mask) = i.advice(None).filter(|_| d == 0 || boot == 0) {
                            notes.push(auto_note(mask, auto_key, &name));
                        }
                    }
                    None if d == 0 && auto => {
                        if disk.human_version().filter(|v| v.0 < 3).is_some() {
                            notes.push(auto_note(compat::XF5, auto_key, &name));
                        }
                    }
                    Some(i) => {
                        if let Some(mask) = i.advice(key) {
                            notes.push(format!("互換モード（{}）で動作します\n{}\n設定の「互換モード」で切り替えられます", compat::keys_text(mask), name));
                        }
                    }
                    // 表に無いディスクは、起動ドライブに入れた Human68k の版で見分ける
                    None if d == 0 && key.is_none() => {
                        if let Some((major, minor)) = disk.human_version().filter(|v| v.0 < 3) {
                            notes.push(format!(
                                "互換モードが必要です（まず XF5、だめなら XF4・XF3）\n{}\nHuman68k version {}.{:02} は、X68030 の通常の起動では動きません",
                                name, major, minor
                            ));
                        }
                    }
                    None => {}
                }
            }
        }
        self.notices.append(&mut notes);
        if let Some((mb, name)) = ram {
            // 設定を変えて、電源を入れ直す（入れ直したあと、もう一度ここへ来るが、同じディスクの知らせは出ない）
            self.settings.ram_mb = mb;
            let keep = self.fd_paths();
            self.power_on(keep);
            let mut st = match self.shared.status.lock() {
                Ok(s) => s,
                Err(e) => e.into_inner(),
            };
            st.applied = Some(Box::new(self.settings.clone()));
            drop(st);
            self.notices.push(format!("メモリ設定を {}MB に変更しました\n{}", mb, name));
        }
    }

    /// 入っているフロッピーが、X68030 の通常の起動では動かず互換モードなら動くとき、使う互換モードのキー。
    /// 動かし方の表にあればその中でいちばん速いもの、表に無ければ、ドライブ 0 の Human68k が 2.x 以前のとき XF5。
    fn needed_boot_key(&mut self) -> Option<u8> {
        use x68k::compat;
        let m = self.machine.as_mut()?;
        for d in 0..2 {
            let Some(disk) = m.bus.fdc.disk_mut(d) else {
                continue;
            };
            let mask = match compat::lookup(disk.content_hash()) {
                Some(i) => i.advice(None),
                None if d == 0 => disk.human_version().filter(|v| v.0 < 3).map(|_| compat::XF5),
                None => None,
            };
            match mask {
                Some(compat::XF5) => return Some(0x59),
                Some(compat::XF4) => return Some(0x58),
                Some(compat::XF3) => return Some(0x57),
                _ => {}
            }
        }
        None
    }

    /// X68030 で、ドライブ 1 のディスクから起動しようとしていて、それが互換モードの要るものなら、ドライブ 0 に入れるように知らせる。
    /// 互換モードは ROM の Human68k がドライブ 0 から続きを読むので、ドライブ 1 からは起動できない。通常の起動では途中で止まる。
    fn note_boot_drive1(&mut self) {
        use x68k::compat;
        if self.settings.model() != Model::X68030 || self.settings.accel() == Accel::Xellent30 {
            return;
        }
        let Some(m) = self.machine.as_mut() else { return };
        if compat::boot_drive(&mut m.bus.fdc) != 1 {
            return;
        }
        let Some(disk) = m.bus.fdc.disk_mut(1) else { return };
        let needs = match compat::lookup(disk.content_hash()) {
            Some(i) => i.advice(None).is_some(),
            None => disk.human_version().is_some_and(|v| v.0 < 3),
        };
        if needs {
            let name = disk.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            self.notices.push(format!("X68030 では、ドライブ 1 からは起動できないディスクです\n{}\nドライブ 0 に入れてリセットしてください", name));
        }
    }

    /// X68030 の互換モード：起動のときに XF3〜XF5 を押したままにする。
    /// IPL ROM がキーを見るのは起動して 2 秒あまりのところ（25MHz のとき）なので、余裕をみて 5.5 秒で離す。
    /// クロックを下げているときは、その分だけ長く押す。
    /// フロッピーを読み始めたら、キーはもう見終わっているのですぐ離す。押したままだと、060turbo のように起動が速いとき、
    /// ゲームの冒頭（ロゴや題名の文字）が「何かキーが押された」と見なされて飛ばされる。
    fn hold_boot_key(&mut self) {
        self.boot_hold = None;
        self.note_boot_drive1();
        // 起動するものが無いと、IPL ROM はディスクを待ち続ける。機種によっては何も表示しないので、少し待ってから知らせる
        self.no_boot_check = self.machine.as_ref().map(|m| m.bus.now + 8_000_000_000);
        self.compat_off = false;
        self.auto_key = None;
        if self.settings.boot_key_auto() {
            self.auto_key = self.needed_boot_key();
        }
        let code = self.settings.boot_key_code().or(self.auto_key);
        if let Some(m) = self.machine.as_mut() {
            // フロッピーが無くてハードディスクから起動するときは、下で互換モードをやめる
            let hd_only = (0..2).all(|d| m.bus.fdc.disk_mut(d).is_none()) && self.settings.hd_active().iter().any(|h| !h.is_empty());
            // 古いソフトは、間を空ループの回数で取っていることがある。互換モードのときは、それを 10MHz の速さに合わせる。
            // IPL ROM が起動のときに空ループで測る速さ（$0CB8）も同じ速さになるように、起動の前に決める。
            self.compat_on = code.is_some() && !hd_only;
            m.wait_loop = self.settings.wait_loop_on(self.compat_on);
            // 060turbo の互換モードは、本体の ROM（Human68k 2.15）で立ち上げる
            if m.bus.use_stock_rom(self.compat_on) {
                m.reset();
            }
        }
        let Some(code) = code else {
            return;
        };
        if let Some(m) = self.machine.as_mut() {
            // 互換モードで起動すると、IPL ROM は ROM の Human68k を立ち上げてフロッピーから始めるので、ハードディスクからは
            // 起動しない。フロッピーが入っていなくてハードディスクをつないでいるときは、キーを押さずにふつうに起動する。
            let no_fd = (0..2).all(|d| m.bus.fdc.disk_mut(d).is_none());
            if no_fd && self.settings.hd_active().iter().any(|h| !h.is_empty()) {
                self.notices.push("ハードディスクから起動するので、互換モードは使いません\n（互換モードはフロッピーから起動するときだけ働きます）".into());
                self.compat_off = true;
                return;
            }
            let now = m.bus.now;
            let slow = (25_000_000.0 / self.settings.clock_hz().max(1_000_000) as f64).max(1.0);
            m.bus.keyboard.key(code, true, now);
            self.boot_hold = Some((now + (5_500_000_000.0 * slow) as u64, code, m.bus.fdc.stat_ok));
        }
    }

    fn fd_paths(&self) -> [Option<PathBuf>; 2] {
        match self.machine.as_ref() {
            Some(m) => [m.floppy_path(0), m.floppy_path(1)],
            None => [None, None],
        }
    }

    fn publish_status(&mut self, speed: f32) {
        // 本体がディスクを排出したら知らせる（起動できないディスクは、起動のときに ROM が排出する）
        if let Some(m) = self.machine.as_mut() {
            for d in 0..2 {
                if std::mem::take(&mut m.bus.fdc.ejected[d]) {
                    // 中身を読まずに排出されたときは、書き込み禁止かどうかだけを見て断られている。手がかりを添える
                    let unread = m.bus.fdc.ejected_unread[d].take();
                    self.rejected[d] = unread.clone();
                    self.notices.push(match unread.map(|(_, wp)| wp) {
                        Some(false) => format!(
                            "ドライブ {} のディスクを本体が排出しました\n中身を読まずに排出されました。ドライブのメニューから、書き込み禁止にして入れ直せます",
                            d
                        ),
                        Some(true) => format!(
                            "ドライブ {} のディスクを本体が排出しました\n中身を読まずに排出されました。ドライブのメニューから、書き込み禁止を外して入れ直せます",
                            d
                        ),
                        None => format!("ドライブ {} のディスクを本体が排出しました", d),
                    });
                }
            }
        }
        let mut st = match self.shared.status.lock() {
            Ok(s) => s,
            Err(e) => e.into_inner(),
        };
        st.ready = true;
        st.error = self.error.clone();
        st.notices.append(&mut self.notices);
        st.speed = speed;
        st.midi_name = self.midi.name.clone();
        st.recording = self.recorder.as_ref().map(|r| {
            let name = r.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            (name, (self.rec_ns / 1_000_000_000) as u32)
        });
        st.wav = self.wav.as_ref().map(|w| {
            let name = w.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            (name, w.seconds() as u32)
        });
        st.paused = self.paused;
        st.rew_len = self.machine.as_ref().filter(|_| self.rew_on).map(|m| self.rew.length(m)).unwrap_or(0.0);
        st.rew_pos = self.rew_view.map(|v| match (v, self.machine.as_ref()) {
            (Some(i), Some(m)) => self.rew.back(m, i),
            _ => 0.0,
        });
        st.rate = self.rate;
        st.typing = self.typing.len();
        if let Some(m) = self.machine.as_ref() {
            st.kb_leds = m.bus.keyboard.leds;
            st.kb_pressed = m.bus.keyboard.pressed_bits();
            let now = m.bus.now;
            for d in 0..2 {
                let dr = &m.bus.fdc.drives[d];
                // 入れ替えの途中なら、これから入るディスクを表示する
                let shown = m.bus.fdc.pending[d].as_ref().or(dr.disk.as_ref());
                if shown.is_some() {
                    self.rejected[d] = None;
                }
                st.fd[d] = FdStatus {
                    rejected: self.rejected[d].clone(),
                    path: shown.map(|x| x.path.clone()),
                    access: dr.disk.is_some() && dr.last_access != 0 && now.saturating_sub(dr.last_access) < 150_000_000,
                    blink: dr.blink,
                    protect: shown.map(|x| x.write_protect).unwrap_or(false),
                };
            }
            let spc = if m.bus.spc_in.present { &m.bus.spc_in } else { &m.bus.spc_ex };
            let la = spc.last_access().max(m.bus.sasi.last_access());
            st.hd_access = la != 0 && now.saturating_sub(la) < 150_000_000;
            st.hd_present = (spc.present && spc.disks.iter().flatten().any(|d| d.cd.is_none() && d.mo.is_none())) || m.bus.sasi.present();
            st.cd_present = m.has_cd();
            st.compat_off = self.compat_off;
            st.compat_key = self.settings.boot_key_code().filter(|_| !self.compat_off).or(self.auto_key);
            st.cd_id = m.cd_id().unwrap_or(0);
            st.cd = m.cd_spec();
            let mo = m.mo();
            st.mo_id = m.mo_id();
            st.mo = mo.and_then(|d| d.mo_path()).map(|p| p.to_string_lossy().into_owned());
            st.mo_access = mo.is_some_and(|d| d.last_access != 0 && now.saturating_sub(d.last_access) < 150_000_000) && st.mo.is_some();
            st.mo_protect = mo.is_some_and(|d| d.read_only);
            st.cd_bootable = m.cd_bootable();
            let la = m.cd_last_access();
            st.cd_access = st.cd.is_some() && la != 0 && now.saturating_sub(la) < 150_000_000;
            st.power_off = m.bus.power_off;
        } else {
            st.fd = Default::default();
            st.hd_present = false;
            st.hd_access = false;
            st.cd_present = false;
            st.cd = None;
            st.mo_id = None;
            st.mo = None;
            st.mo_access = false;
            st.cd_access = false;
            st.cd_bootable = false;
            st.power_off = false;
        }
    }

    /// 録画・録音を始めるときに呼ぶ。MIDI の出力先を開いていれば、鳴っている音の取り込みを始める。
    /// 返すのは、始めたことを知らせる文に添える説明。
    fn loopback_begin(&mut self, mode: x68k::loopback::Mode) -> String {
        // 音の取り込みは出力先の名前から音源のアプリを探す。MIDI ボードの出力先を優先し、無ければ RS-MIDI の出力先を使う
        let dev = if self.midi.is_open() { self.midi.name.clone() } else { self.midi_rs.name.clone() };
        if !(self.midi.is_open() || self.midi_rs.is_open()) || mode == x68k::loopback::Mode::Off {
            return String::new();
        }
        if self.loopback.is_none() {
            match x68k::loopback::Loopback::start(mode, &dev) {
                Ok(l) => self.loopback = Some(l),
                Err(e) => {
                    self.notices.push(format!("MIDI 音源の音は入りません（本体の音だけを録ります）\n{}", e));
                    return String::new();
                }
            }
        }
        format!("\n{}", self.loopback.as_ref().map(|l| l.note.as_str()).unwrap_or(""))
    }

    fn record_start(&mut self, path: &Path, mode: x68k::loopback::Mode) {
        if self.recorder.is_some() {
            return;
        }
        if self.machine.is_none() {
            self.notices.push("本体が動いていないので、録画できません".into());
            return;
        }
        match Recorder::start(path, self.settings.audio_hq) {
            Ok(r) => {
                self.rec_ns = 0;
                self.recorder = Some(r);
                let note = self.loopback_begin(mode);
                self.rec_skip = x68k::loopback::DELAY_SAMPLES;
                self.notices.push(format!("録画を始めました{}", note));
            }
            Err(e) => self.notices.push(format!("録画を始められません\n{}", e)),
        }
    }

    fn record_stop(&mut self) {
        let Some(r) = self.recorder.take() else {
            return;
        };
        let name = r.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match r.finish() {
            Ok(s) => {
                let secs = s.seconds as u32;
                let mut text = format!("録画を保存しました（{}:{:02}）\n{}", secs / 60, secs % 60, name);
                if s.dropped > 0 {
                    text.push_str(&format!("\nPC の処理が追いつかず、{} 枚の画面を間引きました", s.dropped));
                }
                self.notices.push(text);
            }
            Err(e) => self.notices.push(format!("録画を保存できませんでした\n{}", e)),
        }
    }

    fn wav_stop(&mut self) {
        let Some(w) = self.wav.take() else {
            return;
        };
        let name = w.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match w.finish() {
            Ok(secs) => {
                let secs = secs as u32;
                self.notices.push(format!("録音を保存しました（{}:{:02}）\n{}", secs / 60, secs % 60, name));
            }
            Err(e) => self.notices.push(format!("録音を保存できませんでした\n{}", e)),
        }
    }

    /// 書き込み禁止の一覧にあるイメージが入っていたら、書き込み禁止にする
    fn apply_protect(&mut self) {
        let Some(m) = self.machine.as_mut() else {
            return;
        };
        for d in 0..m.bus.fdc.drives.len() {
            if let Some(disk) = m.bus.fdc.disk_mut(d) {
                if protect_index(&self.settings.protect, &disk.path).is_some() {
                    disk.write_protect = true;
                }
            }
        }
    }

    fn protect_fd(&mut self, drive: usize, on: bool) {
        let Some(disk) = self.machine.as_mut().and_then(|m| m.bus.fdc.disk_mut(drive)) else {
            return;
        };
        let at = protect_index(&self.settings.protect, &disk.path);
        // 自動の書き込み禁止を外したディスクは、入れ直しても自動では書き込み禁止にしない
        let hash = disk.content_hash();
        self.unprotected.retain(|&h| h != hash);
        if !on {
            self.unprotected.push(hash);
        }
        if on {
            disk.write_protect = true;
            if at.is_none() {
                self.settings.protect.push(disk.path.to_string_lossy().into_owned());
            }
        } else {
            if let Some(i) = at {
                self.settings.protect.remove(i);
            }
            if std::fs::metadata(&disk.path).map(|m| m.permissions().readonly()).unwrap_or(false) {
                self.notices.push("ファイルが読み取り専用なので、書き込み禁止のままです".into());
            } else {
                disk.write_protect = false;
            }
        }
    }

    /// 打ち込みを 1 フレーム分進める。SHIFT は、要る文字のあいだだけ押す。
    fn type_step(&mut self) {
        let Some(&(code, shift)) = self.typing.front() else {
            return;
        };
        let Some(m) = self.machine.as_mut() else {
            self.typing.clear();
            return;
        };
        let now = m.bus.now;
        let kb = &mut m.bus.keyboard;
        const SHIFT: u8 = 0x70;
        match self.type_phase {
            0 => {
                if shift {
                    kb.key(SHIFT, true, now);
                } else {
                    kb.key(code, true, now);
                    self.type_phase = 1;
                }
            }
            1 => kb.key(code, true, now),
            3 => kb.key(code, false, now),
            4 => {
                if shift {
                    kb.key(SHIFT, false, now);
                }
            }
            _ => {}
        }
        self.type_phase += 1;
        if self.type_phase >= if shift { 6 } else { 5 } {
            self.type_phase = 0;
            self.typing.pop_front();
        }
    }

    /// false を返したら終了
    /// 巻き戻し中に見せている画面を、録画に入れる。本体の時間は止まっているので、実際の時間で進める。音は無音
    fn record_rewind(&mut self) {
        let Some(last) = self.rew_rec.filter(|_| self.recorder.is_some()) else {
            self.rew_rec = Some(Instant::now());
            return;
        };
        let dt = last.elapsed();
        // 画面は毎秒 60 枚ほど
        if dt < Duration::from_millis(15) {
            return;
        }
        self.rew_rec = Some(last + dt);
        let ns = dt.as_nanos() as u64;
        // MIDI の音も録っているときは、取り込みを同じ長さだけ進める（止める前の音の終わりがここに入る）
        self.lb_buf.clear();
        let looped = match self.loopback.as_mut() {
            Some(l) => {
                l.take(ns, 1.0, &mut self.lb_buf);
                true
            }
            None => false,
        };
        let sec = self.rec_ns / 1_000_000_000;
        let mut failed = None;
        if let Some(r) = self.recorder.as_ref() {
            if looped {
                let skip = self.rec_skip.min(self.lb_buf.len());
                self.rec_skip -= skip;
                r.audio48(&self.lb_buf[skip..]);
            } else {
                // 62.5kHz（16 マイクロ秒に 1 つ）。端数が積もらないように、録画の時刻から数える
                let n = (self.rec_ns + ns) / 16_000 - self.rec_ns / 16_000;
                r.audio(&vec![0; n as usize * 2]);
            }
            self.rec_ns += ns;
            let f = match self.shared.frame.lock() {
                Ok(f) => f,
                Err(p) => p.into_inner(),
            };
            r.video(self.rec_ns, f.w, f.h, if self.settings.real_size { f.place } else { x68k::video::FULL }, &f.pix, None);
            failed = r.failure();
        }
        if let Some(err) = failed {
            self.recorder = None;
            self.notices.push(format!("録画を続けられなくなりました\n{}", err));
        }
        if self.rec_ns / 1_000_000_000 != sec {
            self.publish_status(1.0);
        }
    }

    /// 巻き戻し中にして、「何秒前」にいちばん近い記録の画面を見せる
    fn rewind_seek(&mut self, back: f32) {
        let Some(m) = self.machine.as_mut().filter(|m| self.rew_on && !m.bus.power_off) else {
            return;
        };
        if self.rew_view.is_none() {
            if self.rew.length(m) <= 0.0 {
                return;
            }
            // 押している途中のキーは離しておく
            let now = m.bus.now;
            for (_, code) in self.pulses.drain(..) {
                m.bus.keyboard.key(code, false, now);
            }
            self.typing.clear();
            self.type_phase = 0;
        }
        let i = self.rew.find(m, back.max(0.0));
        if self.rew_view != Some(i) {
            let first = self.rew_view.is_none();
            self.rew_view = Some(i);
            let img = match i {
                Some(i) => self.rew.image(i),
                None if first => None,
                None => Some((m.bus.frame_w, m.bus.frame_h, m.bus.frame_place, m.bus.frame.clone())),
            };
            if let Some((w, h, place, pix)) = img {
                let mut f = match self.shared.frame.lock() {
                    Ok(f) => f,
                    Err(p) => p.into_inner(),
                };
                f.w = w;
                f.h = h;
                f.place = place;
                f.pix = pix;
                f.serial += 1;
            }
        }
        self.publish_status(1.0);
        self.ctx.request_repaint();
    }

    /// 巻き戻しを終えて、いま見せている時点に本体を戻す。巻き戻し中でなければ何もしない
    fn rewind_finish(&mut self) {
        let Some(view) = self.rew_view.take() else {
            return;
        };
        if let (Some(i), Some(m)) = (view, self.machine.as_mut()) {
            if let Err(e) = self.rew.restore(m, i) {
                self.notices.push(format!("巻き戻しでエラーが起きました\n{}", e));
            }
            self.boot_hold = None;
            self.no_boot_check = None;
            self.joy.apply(&mut m.bus);
            self.resampler.clear(&self.shared.audio);
            // 音源の音量は、いまの設定のまま
            m.bus.audio.clear();
        }
        self.publish_status(1.0);
        self.ctx.request_repaint();
    }

    fn command(&mut self, c: Cmd) -> bool {
        if self.rew_view.is_some() {
            match c {
                // 本体に働きかける操作は、いま見せている時点に戻してから行う
                Cmd::Reset
                | Cmd::Nmi
                | Cmd::Restart(_)
                | Cmd::SaveState(..)
                | Cmd::LoadState(..)
                | Cmd::InsertFd(..)
                | Cmd::InsertFdProtect(..)
                | Cmd::ProtectFd(..)
                | Cmd::EjectFd(_)
                | Cmd::InsertCd(_)
                | Cmd::EjectCd
                | Cmd::InsertMo(_)
                | Cmd::EjectMo
                | Cmd::SetClock(_)
                | Cmd::TypeText(_)
                | Cmd::RewindOn(false) => self.rewind_finish(),
                // 巻き戻し中のキーとマウスは、本体へ渡さない（離したことだけは伝える）
                Cmd::Key(_, true) | Cmd::KeyPulse(_) | Cmd::MouseMove(..) => return true,
                _ => {}
            }
        }
        // 本体が入れ替わる・はじめからになる操作では、前の記録は使えない
        if matches!(c, Cmd::Reset | Cmd::Restart(_) | Cmd::LoadState(..)) {
            self.rew.clear();
        }
        match c {
            Cmd::RewindOn(on) => {
                self.rew_on = on;
                if !on {
                    if let Some(m) = self.machine.as_mut() {
                        self.rew.stop(m);
                    }
                }
            }
            Cmd::RewindSeek(back) => self.rewind_seek(back),
            Cmd::RewindResume => self.rewind_finish(),
            Cmd::RecordStart(path, mode) => self.record_start(&path, mode),
            Cmd::RecordStop => self.record_stop(),
            Cmd::WavStart(path, mode) => {
                if self.wav.is_none() {
                    match WavWriter::start(&path, self.settings.audio_hq) {
                        Ok(w) => {
                            self.wav = Some(w);
                            let note = self.loopback_begin(mode);
                            self.notices.push(format!("録音を始めました{}", note));
                        }
                        Err(e) => self.notices.push(format!("録音を始められません\n{}", e)),
                    }
                }
            }
            Cmd::WavStop => self.wav_stop(),
            Cmd::ProtectFd(drive, on) => self.protect_fd(drive, on),
            Cmd::InsertFdProtect(drive, path, on) => {
                let at = protect_index(&self.settings.protect, &path);
                match (on, at) {
                    (true, None) => self.settings.protect.push(path.to_string_lossy().into_owned()),
                    (false, Some(i)) => {
                        self.settings.protect.remove(i);
                    }
                    _ => {}
                }
                if let Some(m) = self.machine.as_mut() {
                    match insert_fd(m, drive, &path, &VirusOpt::new(&self.settings)) {
                        Ok(note) => {
                            self.notices.extend(note);
                            if let Some(disk) = m.bus.fdc.disk_mut(drive) {
                                let ro = std::fs::metadata(&disk.path).map(|m| m.permissions().readonly()).unwrap_or(false);
                                disk.write_protect = on || ro;
                            }
                        }
                        Err(e) => self.notices.push(e),
                    }
                }
            }
            Cmd::Pause(on) => self.paused = on,
            Cmd::Rate(r) => self.rate = if r.is_finite() && r > 0.0 { r.clamp(0.1, 16.0) } else { 0.0 },
            Cmd::TypeText(text) => {
                let Some(leds) = self.machine.as_ref().map(|m| m.bus.keyboard.leds) else {
                    return true;
                };
                // CAPS が入っていたら、英字の SHIFT を逆にする
                let caps = leds & 0x08 != 0;
                let before = self.typing.len();
                let mut skipped = 0;
                for ch in text.chars().take(8000) {
                    match ch {
                        '\r' => {}
                        '\n' => self.typing.push_back((0x1D, false)),
                        '\t' => self.typing.push_back((0x10, false)),
                        _ => match x68k::keyboard::ascii_to_key(ch) {
                            Some((code, shift)) => self.typing.push_back((code, shift != (caps && ch.is_ascii_alphabetic()))),
                            None => skipped += 1,
                        },
                    }
                }
                let n = self.typing.len() - before;
                if n > 0 && leds & 0x01 != 0 {
                    self.notices.push("かな が入っているので、かなの文字として入ります".into());
                }
                if n == 0 {
                    self.notices.push("打ち込める文字がありません\n半角の英数字と記号だけを打ち込めます".into());
                } else if skipped > 0 {
                    self.notices.push(format!("{} 文字を打ち込みます\n半角の英数字と記号でない {} 文字は飛ばしました", n, skipped));
                }
            }
            Cmd::Quit => return false,
            Cmd::BootKey(k) => self.settings.boot_key = k,
            Cmd::WaitLoop(k) => {
                self.settings.wait_loop = k;
                if let Some(m) = self.machine.as_mut() {
                    m.wait_loop = self.settings.wait_loop_on(self.compat_on);
                }
            }
            Cmd::AudioHq(on) => self.settings.audio_hq = on,
            Cmd::AdpcmDouble(on) => {
                self.settings.adpcm_double = on;
                if let Some(m) = self.machine.as_mut() {
                    m.bus.adpcm.double = on;
                }
            }
            Cmd::FdRealSpeed(on) => {
                self.settings.fd_real_speed = on;
                if let Some(m) = self.machine.as_mut() {
                    m.bus.fdc.real_speed = on;
                }
            }
            Cmd::AutoCompat(on) => self.settings.auto_compat = on,
            Cmd::Virus(check, clean) => {
                self.settings.virus_check = check;
                self.settings.virus_clean = clean;
            }
            Cmd::RealSize(on) => self.settings.real_size = on,
            Cmd::Fps(pos, color) => {
                self.settings.fps_pos = pos;
                self.settings.fps_color = color;
            }
            Cmd::SpriteLimit(on) => {
                self.settings.sprite_limit = on;
                if let Some(m) = self.machine.as_mut() {
                    m.bus.video.sprite_limit = on;
                }
            }
            Cmd::Restart(s) => {
                let keep = self.fd_paths();
                // 入っている CD は、こちらが覚えているものを引き継ぐ
                let cd = std::mem::take(&mut self.settings.cd);
                let mo = std::mem::take(&mut self.settings.mo);
                self.settings = *s;
                self.settings.cd = cd;
                self.settings.mo = mo;
                self.disk_seen = [None; 2];
                self.power_on(keep);
            }
            Cmd::SaveState(path, label) => self.state_save(&path, &label),
            Cmd::LoadState(path, label) => {
                self.state_load(&path, &label);
                self.apply_protect();
                self.publish_status(1.0);
            }
            Cmd::MidiVolume(v) => {
                self.settings.midi_volume = v;
                self.midi.set_volume(v);
                self.midi_rs.set_volume(v);
            }
            Cmd::MidiInDevice(name) => {
                self.settings.midi_in_device = name;
                self.sync_midi_in();
            }
            Cmd::Volumes(fm, pcm, cd) => {
                self.settings.fm_volume = fm;
                self.settings.cd_volume = cd;
                self.settings.adpcm_volume = pcm;
                if let Some(m) = self.machine.as_mut() {
                    m.bus.opm_volume = fm;
                    m.bus.adpcm_volume = pcm;
                    m.bus.cd_volume = cd;
                }
            }
            other => {
                let Some(m) = self.machine.as_mut() else {
                    return true;
                };
                let now = m.bus.now;
                let mut protect_now = false;
                let mut boot_key_now = false;
                match other {
                    Cmd::Key(code, down) => m.bus.keyboard.key(code, down, now),
                    Cmd::KeyPulse(code) => {
                        m.bus.keyboard.key(code, true, now);
                        self.pulses.push((now + 80_000_000, code));
                    }
                    Cmd::SetClock(mhz) => {
                        self.settings.cpu_mhz = mhz;
                        m.bus.set_clock_hz(self.settings.clock_hz());
                        m.wait_loop = self.settings.wait_loop_on(self.compat_on);
                    }
                    Cmd::ReleaseKeys => {
                        // 打ち込みの途中なら、そこでやめる
                        self.typing.clear();
                        self.type_phase = 0;
                        m.bus.keyboard.release_all(now);
                        self.pulses.clear();
                        self.joy.clear_keys();
                        self.joy.apply(&mut m.bus);
                    }
                    Cmd::MouseMove(dx, dy) => m.bus.scc.mouse_move(dx, dy),
                    Cmd::MouseButtons(l, r) => m.bus.scc.mouse_buttons(l, r),
                    Cmd::JoyKind(port, kind) => {
                        self.joy.set_kind(port, kind);
                        self.joy.apply(&mut m.bus);
                    }
                    Cmd::Joy(port, held) => {
                        self.joy.set_pad(port, held);
                        self.joy.apply(&mut m.bus);
                    }
                    Cmd::JoyKey(bit, rapid, down) => {
                        self.joy.set_key(bit, rapid, down);
                        self.joy.apply(&mut m.bus);
                    }
                    Cmd::RapidFrames(n) => self.joy.set_rapid_frames(n),
                    Cmd::InsertFd(drive, path) => {
                        // 同じファイルをもう片方に入れていたら、先に抜く
                        let other = 1 - drive;
                        if m.floppy_path(other).map(|p| same_file(&p, &path)).unwrap_or(false) {
                            m.eject_floppy(other);
                        }
                        match insert_fd(m, drive, &path, &VirusOpt::new(&self.settings)) {
                            Ok(note) => self.notices.extend(note),
                            Err(e) => self.notices.push(e),
                        }
                        protect_now = true;
                    }
                    Cmd::EjectFd(drive) => m.eject_floppy(drive),
                    Cmd::InsertCd(spec) => match m.insert_cd(&spec, true) {
                        Ok(()) => {
                            self.settings.cd = spec;
                            if m.cd_bootable() {
                                let id = if self.settings.cd_auto() { m.cd_boot_id() } else { m.cd_id() };
                                self.notices.push(if id == Some(0) {
                                    "X68000 の起動ディスクです\nフロッピーを抜いてリセットすると、この CD から起動します".to_string()
                                } else {
                                    "X68000 の起動ディスクです\nSCSI ID 0 にハードディスクがあるので、CD からは起動しません".to_string()
                                });
                            }
                        }
                        Err(e) => self.notices.push(format!("CD-ROM を開けません\n{}", e)),
                    },
                    Cmd::InsertMo(p) => {
                        // 書き込めるディスクなので、入れ替える前へは巻き戻せないようにする
                        self.rew.clear();
                        match m.set_mo(Some(&p), true) {
                            Ok(()) => self.settings.mo = p.to_string_lossy().into_owned(),
                            Err(e) => self.notices.push(format!("MO を開けません\n{}", e)),
                        }
                    }
                    Cmd::EjectMo => {
                        self.rew.clear();
                        let _ = m.set_mo(None, false);
                        self.settings.mo.clear();
                    }
                    Cmd::EjectCd => {
                        m.eject_cd();
                        self.settings.cd.clear();
                    }
                    Cmd::Reset => {
                        m.flush_disks();
                        if self.settings.cd_auto() {
                            m.place_cd();
                        }
                        m.reset();
                        self.midi_silence();
                        self.pulses.clear();
                        boot_key_now = true;
                    }
                    Cmd::Nmi => m.bus.nmi = true,
                    _ => {}
                }
                if protect_now {
                    self.apply_protect();
                    self.check_disks();
                }
                if boot_key_now {
                    self.hold_boot_key();
                    // リセットしたら、入っているディスクについてもう一度知らせる
                    self.disk_seen = [None; 2];
                    self.check_disks();
                }
            }
        }
        true
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

pub fn run(rx: Receiver<Cmd>, shared: Arc<Shared>, ctx: eframe::egui::Context, settings: Settings, base: PathBuf, fd: [Option<PathBuf>; 2]) {
    // 動作確認用。止まったときの知らせを確かめる
    if std::env::var_os("X68K_TEST_PANIC").is_some() {
        panic!("動作確認");
    }
    let rapid_frames = settings.rapid_frames;
    let rewind = settings.rewind;
    let joy_kinds = [settings.joy[0].pad_kind(), settings.joy[1].pad_kind()];
    let mut e = Emu {
        base,
        settings,
        shared,
        ctx,
        machine: None,
        midi: MidiOut::closed(),
        midi_rs: MidiOut::closed(),
        midi_in: MidiIn::default(),
        nat: None,
        joy: JoyState::new(rapid_frames, joy_kinds),
        resampler: Resampler::new(),
        pulses: Vec::new(),
        boot_hold: None,
        no_boot_check: None,
        compat_off: false,
        compat_on: false,
        auto_key: None,
        notices: Vec::new(),
        rejected: [None, None],
        error: None,
        recorder: None,
        rec_ns: 0,
        virus_tick: 0,
        wav: None,
        loopback: None,
        lb_buf: Vec::new(),
        rec_skip: 0,
        paused: false,
        rew: x68k::rewind::Rewind::new(),
        rew_on: rewind,
        rew_view: None,
        rew_rec: None,
        disk_seen: [None; 2],
        unprotected: Vec::new(),
        rate: 1.0,
        typing: VecDeque::new(),
        type_phase: 0,
    };
    e.power_on(fd);

    let mut wall0 = Instant::now();
    let mut emu_ns: u64 = 0;
    let mut meter_wall = Instant::now();
    let mut meter_emu: u64 = 0;
    let mut speed = 1.0f32;
    let mut last_save = Instant::now();
    let mut was_running = false;
    let mut rate_was = e.rate;
    let mut last_frame = Instant::now();
    let mut made = 0u64;
    let mut meter = super::fps::FpsMeter::default();
    let mut label = super::fps::Label::default();

    'main: loop {
        let running = !e.paused && e.rew_view.is_none() && e.machine.as_ref().map(|m| !m.bus.power_off).unwrap_or(false);
        if !running {
            // 止まっているあいだは、命令が来るのを待つ
            if was_running {
                e.flush_files();
                e.midi_silence();
                e.resampler.clear(&e.shared.audio);
                e.publish_status(1.0);
                e.ctx.request_repaint();
            }
            was_running = false;
            let rec = e.recorder.is_some() && e.rew_view.is_some() && !e.paused;
            if rec {
                e.record_rewind();
            } else {
                e.rew_rec = None;
            }
            match rx.recv_timeout(Duration::from_millis(if rec { 4 } else { 100 })) {
                Ok(c) => {
                    if !e.command(c) {
                        break 'main;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break 'main,
            }
            if !e.notices.is_empty() {
                e.publish_status(1.0);
                e.ctx.request_repaint();
            }
            continue;
        }
        while let Ok(c) = rx.try_recv() {
            if !e.command(c) {
                break 'main;
            }
        }
        if e.paused || e.rew_view.is_some() {
            continue;
        }
        // 動き始めたときと、速さを変えたときは、時間の基準を取り直す
        if !was_running || e.rate != rate_was {
            was_running = true;
            e.rew_rec = None;
            rate_was = e.rate;
            wall0 = Instant::now();
            emu_ns = 0;
            meter_wall = wall0;
            meter_emu = 0;
            // 止まっているあいだに弾いた分は捨てる
            e.midi_in.take();
        }
        let Some(m) = e.machine.as_mut() else {
            continue;
        };
        let input = e.midi_in.take();
        if !input.is_empty() {
            m.bus.midi.push_input(&input);
            m.bus.scc.push_input(&input);
        }

        let t0 = m.bus.now;
        let mut wav_failed = false;
        let frame_done = m.run_slice(SLICE_NS);
        let now = m.bus.now;
        emu_ns += now - t0;
        meter_emu += now - t0;

        // 互換モードのキー。途中で離されても（ウィンドウを切り替えたときなど）、時間までは押し直す
        if let Some((until, code, read0)) = e.boot_hold {
            if now >= until || m.bus.fdc.stat_ok.wrapping_sub(read0) >= BOOT_KEY_READS {
                m.bus.keyboard.key(code, false, now);
                e.boot_hold = None;
            } else {
                m.bus.keyboard.key(code, true, now);
            }
        }
        if e.no_boot_check.is_some_and(|t| now >= t) {
            e.no_boot_check = None;
            let no_fd = (0..2).all(|d| m.bus.fdc.disk_mut(d).is_none());
            let no_hd = e.settings.hd_active().iter().all(|h| h.is_empty());
            // SRAM の起動装置が標準（STD）のときだけ。ROM・RAM からの起動を選んでいるときは知らせない
            let std_boot = m.bus.sram[0x18] == 0 && m.bus.sram[0x19] == 0;
            if no_fd && no_hd && !m.cd_bootable() && std_boot {
                e.notices.push("起動できるディスクがありません\nフロッピーかハードディスクを入れてください".into());
            }
        }

        // 押してすぐ離すキー
        if !e.pulses.is_empty() {
            let kb = &mut m.bus.keyboard;
            e.pulses.retain(|&(at, code)| {
                if now >= at {
                    kb.key(code, false, now);
                    false
                } else {
                    true
                }
            });
        }

        // 録画と録音には、速さを変えていても本体の中の時間どおりに入れる
        // MIDI の音も録るときは、鳴っている音を取り込んだもの（本体の音＋MIDI）を、同じ長さだけ入れる
        if e.loopback.is_some() && e.recorder.is_none() && e.wav.is_none() {
            e.loopback = None;
        }
        let looped = match e.loopback.as_mut() {
            Some(l) => {
                e.lb_buf.clear();
                l.take(now - t0, e.rate as f64, &mut e.lb_buf);
                true
            }
            None => false,
        };
        if let Some(r) = &e.recorder {
            if looped {
                let skip = e.rec_skip.min(e.lb_buf.len());
                e.rec_skip -= skip;
                r.audio48(&e.lb_buf[skip..]);
            } else {
                r.audio(&m.bus.audio);
            }
            e.rec_ns += now - t0;
        }
        if let Some(w) = e.wav.as_mut() {
            if let Err(err) = if looped { w.push48(&e.lb_buf) } else { w.push(&m.bus.audio) } {
                e.notices.push(format!("録音を続けられなくなりました\n{}", err));
                wav_failed = true;
            }
        }

        // 音と MIDI。速さを変えているあいだは、音もその速さで鳴らす（上限なしのときは鳴らさない）。
        if e.rate > 0.0 {
            e.resampler.push(&m.bus.audio, &e.shared.audio, e.rate as f64, e.settings.audio_hq);
        }
        m.bus.audio.clear();
        if m.bus.net.enabled {
            e.nat.get_or_insert_with(x68k::nat::Nat::start).pump(&mut m.bus.net);
        } else if e.nat.is_some() {
            e.nat = None;
        }
        if !m.bus.midi.out.is_empty() {
            e.midi.feed(&m.bus.midi.out);
            e.rew.midi[0].feed(&m.bus.midi.out);
            m.bus.midi.out.clear();
        }
        if !m.bus.rs_out.is_empty() {
            e.rew.midi[1].feed(&m.bus.rs_out);
            if e.midi_rs.is_open() {
                e.midi_rs.feed(&m.bus.rs_out);
            } else {
                e.midi.feed(&m.bus.rs_out);
            }
            m.bus.rs_out.clear();
        }
        e.midi.tick();
        e.midi_rs.tick();

        if frame_done {
            made += 1;
            let at = Instant::now();
            meter.frame(at, made);
            let fps = meter.value(at);
            // 連射は、本体のフレームに合わせて押す・離すを切り替える
            e.joy.frame();
            e.joy.apply(&mut m.bus);
            if let Some(r) = &e.recorder {
                let color = super::config::parse_color(&e.settings.fps_color).unwrap_or([255; 3]);
                // 画面ができあがった時刻（スライスの終わりより少し前）
                let back = now.saturating_sub(m.bus.frame_at);
                let at = if back <= SLICE_NS * 2 { e.rec_ns.saturating_sub(back) } else { e.rec_ns };
                r.video(at, m.bus.frame_w, m.bus.frame_h, if e.settings.real_size { m.bus.frame_place } else { x68k::video::FULL }, &m.bus.frame, label.stamp(e.settings.fps_pos, color, fps));
            }
            // 上限なしで回しているときは、画面に出すのを間引く
            let show = e.rate > 0.0 || last_frame.elapsed() >= Duration::from_millis(12);
            if show {
                last_frame = Instant::now();
                let mut f = match e.shared.frame.lock() {
                    Ok(f) => f,
                    Err(p) => p.into_inner(),
                };
                f.w = m.bus.frame_w;
                f.h = m.bus.frame_h;
                f.place = m.bus.frame_place;
                f.pix.clear();
                f.pix.extend_from_slice(&m.bus.frame);
                f.serial += 1;
                f.fps = fps;
            }
            // 互換モードのキーを押しているあいだ（起動の直後）は、戻しても続きがうまくつながらないので記録しない
            if e.rew_on && e.boot_hold.is_none() {
                e.rew.tick(m);
            }
            // 0.5 秒ごとにウイルスの見回り
            e.virus_tick += 1;
            if e.virus_tick >= 30 {
                e.virus_tick = 0;
                virus_sweep(m, &mut e.notices, &VirusOpt::new(&e.settings));
            }
            e.type_step();
            if let Some(err) = e.recorder.as_ref().and_then(|r| r.failure()) {
                e.recorder = None;
                e.notices.push(format!("録画を続けられなくなりました\n{}", err));
            }
            if show {
                e.publish_status(speed);
                e.ctx.request_repaint();
            }
        }

        if wav_failed {
            e.wav_stop();
        }

        // ときどき、SRAM とディスクを書き戻す
        if last_save.elapsed() >= Duration::from_secs(2) {
            last_save = Instant::now();
            if let Some(m) = e.machine.as_ref() {
                let idle = m.bus.fdc.drives.iter().all(|d| m.bus.now.saturating_sub(d.last_access) > 1_000_000_000);
                if idle {
                    e.flush_files();
                }
            }
        }

        // 速さの計測
        let el = meter_wall.elapsed();
        if el >= Duration::from_millis(500) {
            speed = (meter_emu as f64 / el.as_nanos().max(1) as f64) as f32;
            meter_wall = Instant::now();
            meter_emu = 0;
        }

        // 実時間に合わせる（上限なしのときは待たない）
        if e.rate <= 0.0 {
            continue;
        }
        let target = wall0 + Duration::from_nanos((emu_ns as f64 / e.rate as f64) as u64);
        let nowi = Instant::now();
        if target > nowi {
            // 待つのは長くても 1 回 50 ミリ秒まで（命令にすぐ応えられるように）
            std::thread::sleep((target - nowi).min(Duration::from_millis(50)));
        } else if nowi - target > Duration::from_millis(80) {
            // 追いつけないほど遅れたら、そこから数え直す
            wall0 = nowi;
            emu_ns = 0;
        }
    }

    e.record_stop();
    e.wav_stop();
    e.flush_files();
    e.midi_silence();
}

/// 互換モードを自動で選ぶ設定のときの知らせ。もうそのモードで起動しているなら「起動しました」、
/// 動いている最中に入れたディスクなら「リセットすると切り替わります」。
fn auto_note(mask: u8, auto_key: Option<u8>, name: &str) -> String {
    use x68k::compat;
    let code = match mask {
        compat::XF5 => 0x59,
        compat::XF4 => 0x58,
        _ => 0x57,
    };
    if auto_key == Some(code) {
        format!("互換モード（{}）で起動しました\n{}", compat::keys_text(mask), name)
    } else {
        format!("互換モード（{}）で動作します\n{}\nリセットすると、自動で互換モードに切り替わります", compat::keys_text(mask), name)
    }
}
