//! SCSI。MB89352 SPC と、つながっているハードディスク・CD-ROM ドライブ。
//! 外付けボード（CZ-6BS1、$EA0000）と内蔵（XVI 以降、$E96020）の両方で同じものを使う。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cdda::{CdAudio, PAUSED, PLAYING};
use crate::cdrom::{CdMedia, Track, SECTOR};

const BLOCK: usize = 512;

/// CD-ROM ドライブをつなぐ SCSI ID。ID 0 にハードディスクが無ければ ID 0、あれば ID 6 にする。
/// SCSI の ROM は、標準の起動順では ID 0 からしか起動しないので、CD から起動できるようにするため。
/// 空のときは逆に ID 6 を先に使う（`place_cd`）。
pub const CD_IDS: [usize; 2] = [0, 6];

/// MO ドライブ。ディスクが入っているかどうかは、ファイルを開いているかで見分ける。
#[derive(Default)]
pub struct MoDrive {
    /// ディスクを入れ替えた。次のコマンドにユニットアテンションを返す。
    attention: bool,
    /// 取り出しを禁止されている（PREVENT ALLOW MEDIUM REMOVAL）
    locked: bool,
}

/// MO のイメージの大きさ（128・230・540・640MB）。容量は決まっている。640MB だけ 1 ブロックが 2048 バイト
pub const MO_SIZES: [(u32, u64); 4] = [(128, 127_398_912), (230, 228_518_400), (540, 533_248_000), (640, 635_600_896)];

/// CD-ROM ドライブ。SCSI の機器としては ScsiDisk の一種として扱う。
pub struct CdDrive {
    /// 入っているディスク
    pub media: Option<CdMedia>,
    /// 論理ブロックのバイト数（2048、1024、512）。MODE SELECT で変えられる。
    block: usize,
    /// ディスクを入れ替えた。次のコマンドにユニットアテンションを返す。
    attention: bool,
    /// 入っているのが X68000 の起動ディスク（先頭が X68SCSI1。ハードディスクと同じ形式）。
    /// SCSI の ROM は CD-ROM の機器からは起動しないので、このときは書き込み禁止のディスクとして見せる。
    pub bootable: bool,
    /// 音楽トラックの再生
    pub audio: CdAudio,
}

pub struct ScsiDisk {
    pub path: PathBuf,
    file: Option<File>,
    pub blocks: u32,
    /// 1 ブロックのバイト数（ふつうは 512。SASI のディスクは 256）
    pub block: usize,
    /// SCSI バスにつないだ SASI のディスク（HDF）。SRAM の SASI フラグを立てて使う。
    pub sasi: bool,
    pub read_only: bool,
    /// CD-ROM ドライブのとき Some
    pub cd: Option<CdDrive>,
    /// MO ドライブのとき Some
    pub mo: Option<MoDrive>,
    sense_key: u8,
    sense_asc: u8,
    /// アクセスランプ用
    pub last_access: u64,
    /// 巻き戻し用の、書き込む前の中身の控え（ブロック番号、中身）。None なら控えない
    pub undo: Option<Vec<(u32, Vec<u8>)>>,
}

impl ScsiDisk {
    pub fn open(path: &Path) -> std::io::Result<ScsiDisk> {
        let (file, ro) = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(f) => (f, false),
            Err(_) => (File::open(path)?, true),
        };
        let len = file.metadata()?.len();
        Ok(ScsiDisk {
            path: path.to_path_buf(),
            file: Some(file),
            blocks: (len / BLOCK as u64) as u32,
            block: BLOCK,
            sasi: false,
            read_only: ro,
            cd: None,
            mo: None,
            sense_key: 0,
            sense_asc: 0,
            last_access: 0,
            undo: None,
        })
    }

    /// SASI 用のイメージ（HDF。1 ブロック 256 バイト）を、SCSI バスにつないだ SASI のディスクとして開く
    pub fn open_sasi(path: &Path) -> std::io::Result<ScsiDisk> {
        let mut d = Self::open(path)?;
        d.block = 256;
        d.sasi = true;
        d.blocks = (d.file.as_ref().unwrap().metadata()?.len() / 256) as u32;
        Ok(d)
    }

    /// ディスクの入っていない CD-ROM ドライブ
    pub fn cdrom() -> ScsiDisk {
        ScsiDisk {
            path: PathBuf::new(),
            file: None,
            blocks: 0,
            block: BLOCK,
            sasi: false,
            read_only: true,
            mo: None,
            cd: Some(CdDrive { media: None, block: SECTOR, attention: false, bootable: false, audio: CdAudio::default() }),
            sense_key: 0,
            sense_asc: 0,
            last_access: 0,
            undo: None,
        }
    }

    /// ディスクの入っていない MO ドライブ
    pub fn mo_drive() -> ScsiDisk {
        ScsiDisk { cd: None, mo: Some(MoDrive::default()), read_only: false, ..Self::cdrom() }
    }

    /// MO ドライブのディスクを入れ替える（None で取り出す）。`attention` は `set_cd_media` と同じ。
    pub fn set_mo_media(&mut self, path: Option<&Path>, attention: bool) -> std::io::Result<()> {
        let mut new = match path {
            Some(p) => Self::open(p)?,
            None => Self::mo_drive(),
        };
        if path.is_some() {
            let len = new.file.as_ref().map(|f| f.metadata()).transpose()?.map(|m| m.len()).unwrap_or(0);
            if len == MO_SIZES[3].1 {
                new.block = 2048;
            }
            if len == 0 || len % new.block as u64 != 0 {
                return Err(std::io::Error::other("MO のイメージの大きさではありません"));
            }
            new.blocks = (len / new.block as u64) as u32;
        }
        new.mo = Some(MoDrive { attention: attention && path.is_some(), locked: false });
        new.last_access = self.last_access;
        new.undo = self.undo.as_ref().map(|_| Vec::new());
        *self = new;
        Ok(())
    }

    /// MO ドライブに入っているディスク
    pub fn mo_path(&self) -> Option<&Path> {
        self.mo.as_ref()?;
        self.file.as_ref().map(|_| self.path.as_path())
    }

    /// CD-ROM ドライブに入っているディスク（イメージのパスか "E:"）
    pub fn cd_spec(&self) -> Option<&str> {
        self.cd.as_ref()?.media.as_ref().map(|m| m.spec.as_str())
    }

    /// CD-ROM ドライブのディスクを入れ替える（None で取り出す）。
    /// 動いている最中の入れ替えなら `attention` を立てて、ドライバに知らせる。
    pub fn set_cd_media(&mut self, mut media: Option<CdMedia>, attention: bool) {
        let Some(cd) = self.cd.as_mut() else {
            return;
        };
        // 先頭が X68SCSI1 の CD（ハードディスクと同じ形式の起動ディスク）は、そこに書いてあるブロック長の、
        // 書き込み禁止のディスクとして見せる。こうすると SCSI の ROM がそのまま起動できる。
        cd.block = SECTOR;
        cd.bootable = false;
        cd.audio = CdAudio::default();
        if let Some(m) = media.as_mut() {
            let mut head = vec![0u8; SECTOR];
            if m.read(0, 1, &mut head) && &head[..8] == b"X68SCSI1" {
                cd.bootable = true;
                cd.block = match u16::from_be_bytes([head[8], head[9]]) {
                    1024 => 1024,
                    2048 => SECTOR,
                    _ => 512,
                };
            }
        }
        self.path = media.as_ref().map(|m| PathBuf::from(&m.spec)).unwrap_or_default();
        cd.media = media;
        cd.attention = attention;
        self.sense_key = 0;
        self.sense_asc = 0;
        self.update_cd_blocks();
    }

    fn update_cd_blocks(&mut self) {
        if let Some(cd) = self.cd.as_ref() {
            self.blocks = cd.media.as_ref().map(|m| (m.sectors as u64 * (SECTOR / cd.block) as u64).min(u32::MAX as u64) as u32).unwrap_or(0);
        }
    }

    /// CD-ROM の論理ブロック `lba` から `count` 個を読む
    fn cd_read(&mut self, lba: u32, count: u32, buf: &mut Vec<u8>) -> bool {
        buf.clear();
        let Some(cd) = self.cd.as_mut() else {
            return false;
        };
        let bs = cd.block;
        let Some(m) = cd.media.as_mut() else {
            return false;
        };
        if lba as u64 + count as u64 > self.blocks as u64 {
            return false;
        }
        if bs == SECTOR {
            buf.resize(count as usize * SECTOR, 0);
            return m.read(lba, count, buf);
        }
        let start = lba as u64 * bs as u64;
        let len = count as usize * bs;
        let s0 = start / SECTOR as u64;
        let s1 = (start + len as u64).div_ceil(SECTOR as u64);
        let mut tmp = vec![0u8; (s1 - s0) as usize * SECTOR];
        if !m.read(s0 as u32, (s1 - s0) as u32, &mut tmp) {
            return false;
        }
        let off = (start - s0 * SECTOR as u64) as usize;
        buf.extend_from_slice(&tmp[off..off + len]);
        true
    }

    /// ステートに入れる分を取り出す。
    /// CD-ROM ドライブのブロック長とユニットアテンションは、形を変えないようにセンスキーの上位ビットに入れる
    /// （ビット 4〜5 がブロック長: 1=512、2=1024、3=2048。ビット 7 がユニットアテンション）。
    pub fn state(&self) -> ScsiDiskState {
        let mut key = self.sense_key & 0x0F;
        if let Some(cd) = self.cd.as_ref() {
            key |= match cd.block {
                512 => 0x10,
                1024 => 0x20,
                _ => 0x30,
            };
            if cd.attention {
                key |= 0x80;
            }
        }
        if let Some(mo) = self.mo.as_ref() {
            // MO は、ビット 7 がユニットアテンション、ビット 6 が取り出しの禁止
            key |= (mo.attention as u8) << 7 | (mo.locked as u8) << 6;
        }
        ScsiDiskState { path: self.path.to_string_lossy().into_owned(), sense_key: key, sense_asc: self.sense_asc, last_access: self.last_access }
    }

    /// ステートのものに戻す（イメージのファイルはそのまま）
    pub fn set_state(&mut self, s: &ScsiDiskState) {
        self.sense_key = s.sense_key & 0x0F;
        self.sense_asc = s.sense_asc;
        self.last_access = s.last_access;
        if self.mo.is_some() {
            // 別のディスクに替わっていたら、入れ替えたことをドライバに知らせる
            let same = self.path.to_string_lossy() == s.path.as_str();
            let ready = self.file.is_some();
            if let Some(mo) = self.mo.as_mut() {
                mo.locked = s.sense_key & 0x40 != 0 && same;
                mo.attention = if same { s.sense_key & 0x80 != 0 } else { ready };
            }
        }
        if let Some(cd) = self.cd.as_mut() {
            // 同じディスクが入っているときだけ、保存したときのブロック長に戻す
            let same = cd.media.as_ref().map(|m| m.spec.as_str()).unwrap_or("") == s.path;
            if same {
                match (s.sense_key >> 4) & 3 {
                    1 => cd.block = 512,
                    2 => cd.block = 1024,
                    3 => cd.block = SECTOR,
                    _ => {}
                }
                cd.attention = s.sense_key & 0x80 != 0;
            }
            self.update_cd_blocks();
        }
    }

    /// ステートを保存したときにはつながっていなかったディスク用。センス情報を消す。
    pub fn clear_sense(&mut self) {
        self.sense_key = 0;
        self.sense_asc = 0;
        self.last_access = 0;
    }

    /// 空のディスクイメージを作る
    pub fn create(path: &Path, megabytes: u64) -> std::io::Result<()> {
        let f = File::create(path)?;
        f.set_len(megabytes * 1024 * 1024)
    }

    fn read(&mut self, lba: u32, count: u32, buf: &mut Vec<u8>) -> bool {
        buf.clear();
        buf.resize(count as usize * self.block, 0);
        if lba as u64 + count as u64 > self.blocks as u64 {
            return false;
        }
        let Some(file) = self.file.as_mut() else {
            return false;
        };
        if file.seek(SeekFrom::Start(lba as u64 * self.block as u64)).is_err() {
            return false;
        }
        file.read_exact(buf).is_ok()
    }

    fn write(&mut self, lba: u32, data: &[u8]) -> bool {
        if self.read_only || lba as u64 + (data.len() / self.block) as u64 > self.blocks as u64 {
            return false;
        }
        if self.undo.is_some() {
            let mut old = Vec::new();
            if self.read(lba, (data.len() / self.block) as u32, &mut old) {
                if let Some(u) = self.undo.as_mut() {
                    u.push((lba, old));
                }
            }
        }
        let Some(file) = self.file.as_mut() else {
            return false;
        };
        if file.seek(SeekFrom::Start(lba as u64 * self.block as u64)).is_err() {
            return false;
        }
        file.write_all(data).is_ok()
    }
}

impl ScsiDisk {
    /// 巻き戻しで、控えておいた中身を書き戻す
    pub(crate) fn put_back(&mut self, lba: u32, data: &[u8]) -> bool {
        let keep = self.undo.take();
        let ok = self.write(lba, data);
        self.undo = keep;
        ok
    }
}

/// SCSI のディスクのうち、ステートに入れる分（イメージの中身は入れない）
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScsiDiskState {
    /// 保存したときのイメージのパス（照合には使わない。注意書きに出すだけ）
    pub path: String,
    sense_key: u8,
    sense_asc: u8,
    last_access: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
enum Phase {
    BusFree,
    Command,
    DataIn,
    DataOut,
    Status,
    MsgIn,
    MsgOut,
}

impl Phase {
    /// PSNS の下位 3 ビット（MSG, C/D, I/O）
    fn bits(self) -> u8 {
        match self {
            Phase::BusFree | Phase::DataOut => 0,
            Phase::DataIn => 1,
            Phase::Command => 2,
            Phase::Status => 3,
            Phase::MsgOut => 6,
            Phase::MsgIn => 7,
        }
    }
    fn is_in(self) -> bool {
        matches!(self, Phase::DataIn | Phase::Status | Phase::MsgIn)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Pending {
    None,
    Write { lba: u32 },
    Discard,
    /// CD-ROM ドライブへの MODE SELECT。受け取ったデータからブロック長を取り出す。
    ModeSelect,
}

const INTS_SELECTED: u8 = 0x80;
const INTS_DISCONNECT: u8 = 0x20;
const INTS_COMPLETE: u8 = 0x10;
const INTS_SERVICE: u8 = 0x08;
const INTS_TIMEOUT: u8 = 0x04;

#[derive(Serialize, Deserialize)]
pub struct Spc {
    pub present: bool,
    pub irq: bool,
    pub event_at: u64,
    /// つないだディスクはステートに入れない（読み込み時に、いまつながっているものを使う）
    #[serde(skip)]
    pub disks: [Option<ScsiDisk>; 8],
    #[serde(skip)]
    pub trace: bool,
    #[serde(skip)]
    pub log: Vec<String>,
    /// 手動転送で ACK を立てた時点の、バスに出ていた受信バイト。
    /// ACK を戻すまで、ターゲットは同じバイトを出し続ける（ROM は ACK を立ててから TEMP を読む）。
    #[serde(skip)]
    in_latch: Option<u8>,
    /// 相手が頼んだ長さより短く返して次の場面へ移ったあと、8 バイトのたまり場（FIFO）に残っているもの
    #[serde(skip)]
    drain: std::collections::VecDeque<u8>,
    /// たまり場が中途半端なまま、続けて様子を見に来た回数
    #[serde(skip)]
    stall: u8,

    bdid: u8,
    sctl: u8,
    scmd: u8,
    ints: u8,
    serr: u8,
    pctl: u8,
    temp: u8,
    tmod: u8,
    tc: u32,

    phase: Phase,
    target: usize,
    lun: u8,
    req: bool,
    ack: bool,
    atn: bool,
    /// MsgIn の最後のバイトを受け取った。ACK を戻したらバスフリーになる。
    release_on_ack: bool,
    xfer: bool,
    selecting: Option<(usize, bool)>,
    sel_abort: bool,

    cmd: Vec<u8>,
    msg_need: usize,
    buf: Vec<u8>,
    pos: usize,
    status: u8,
    pending: Pending,
}

fn cmd_length(op: u8) -> usize {
    match op >> 5 {
        0 => 6,
        1 | 2 => 10,
        5 => 12,
        _ => 6,
    }
}

impl Spc {
    pub fn new(present: bool) -> Self {
        Spc {
            present,
            irq: false,
            event_at: u64::MAX,
            disks: Default::default(),
            trace: false,
            log: Vec::new(),
            bdid: 7,
            sctl: 0x80,
            scmd: 0,
            ints: 0,
            serr: 0,
            pctl: 0,
            temp: 0,
            tmod: 0,
            tc: 0,
            phase: Phase::BusFree,
            target: 0,
            lun: 0,
            req: false,
            ack: false,
            atn: false,
            release_on_ack: false,
            in_latch: None,
            drain: Default::default(),
            stall: 0,
            xfer: false,
            selecting: None,
            sel_abort: false,
            cmd: Vec::new(),
            msg_need: 0,
            buf: Vec::new(),
            pos: 0,
            status: 0,
            pending: Pending::None,
        }
    }

    pub fn reset(&mut self) {
        // 鳴っている CD の音楽も止める
        for d in self.disks.iter_mut().flatten() {
            if let Some(cd) = d.cd.as_mut() {
                cd.audio = CdAudio::default();
            }
        }
        self.sctl = 0x80;
        self.scmd = 0;
        self.ints = 0;
        self.serr = 0;
        self.pctl = 0;
        self.tc = 0;
        self.bus_free();
        self.selecting = None;
        self.event_at = u64::MAX;
        self.update_irq();
    }

    /// つながっている CD-ROM ドライブ
    pub fn cd_drive(&mut self) -> Option<&mut CdDrive> {
        self.disks.iter_mut().flatten().find_map(|d| d.cd.as_mut())
    }

    fn update_irq(&mut self) {
        self.irq = self.present && self.ints != 0 && self.sctl & 0x01 != 0;
    }

    fn bus_free(&mut self) {
        self.phase = Phase::BusFree;
        self.req = false;
        self.ack = false;
        self.atn = false;
        self.xfer = false;
        self.release_on_ack = false;
        self.pending = Pending::None;
    }

    fn set_phase(&mut self, p: Phase) {
        self.phase = p;
        self.pos = 0;
        self.req = p != Phase::BusFree;
        match p {
            Phase::Command => self.cmd.clear(),
            Phase::MsgOut => {
                self.cmd.clear();
                self.msg_need = 1;
            }
            Phase::MsgIn => {
                self.buf.clear();
                self.buf.push(0);
            }
            _ => {}
        }
    }

    /// 時刻が来た（セレクションの結果）
    pub fn event(&mut self, _now: u64) {
        self.event_at = u64::MAX;
        if let Some((id, ok)) = self.selecting.take() {
            if ok {
                self.target = id;
                self.lun = 0;
                self.ints |= INTS_COMPLETE;
                let p = if self.atn { Phase::MsgOut } else { Phase::Command };
                self.set_phase(p);
            } else {
                // 応答なし。タイムアウトを知らせるが、セレクションはまだバスに出したまま。
                // タイマは TC を数え切って止まっている（TC は 0）。プログラムが TC を入れ直してから
                // INTS のタイムアウトを戻すとタイマが動き直し、TC が 0 のまま戻すとセレクションをやめる。
                self.selecting = Some((id, false));
                self.tc = 0;
                self.ints |= INTS_TIMEOUT;
            }
            self.update_irq();
        }
    }

    // ---- ターゲット側 ----

    fn in_byte(&self) -> u8 {
        match self.phase {
            Phase::DataIn | Phase::MsgIn => self.buf.get(self.pos).copied().unwrap_or(0),
            Phase::Status => self.status,
            _ => 0,
        }
    }

    /// 1 バイトのハンドシェイクが済んだ
    fn byte_done(&mut self, data: u8, now: u64) {
        match self.phase {
            Phase::MsgOut => {
                self.cmd.push(data);
                if self.cmd.len() == 2 && self.cmd[0] == 0x01 {
                    self.msg_need = 2 + data as usize;
                }
                if self.cmd.len() >= self.msg_need && !(self.cmd.len() == 1 && self.cmd[0] == 0x01) {
                    if self.cmd[0] & 0x80 != 0 {
                        self.lun = self.cmd[0] & 7;
                    }
                    self.atn = false;
                    self.set_phase(Phase::Command);
                }
            }
            Phase::Command => {
                self.cmd.push(data);
                if self.cmd.len() >= cmd_length(self.cmd[0]) {
                    self.execute(now);
                }
            }
            Phase::DataIn => {
                self.pos += 1;
                if self.pos >= self.buf.len() {
                    self.set_phase(Phase::Status);
                }
            }
            Phase::DataOut => {
                if self.pos < self.buf.len() {
                    self.buf[self.pos] = data;
                }
                self.pos += 1;
                if self.pos >= self.buf.len() {
                    self.finish_data_out();
                }
            }
            Phase::Status => self.set_phase(Phase::MsgIn),
            Phase::MsgIn => {
                self.release_on_ack = true;
                self.req = false;
            }
            Phase::BusFree => {}
        }
    }

    fn good(&mut self) {
        self.status = 0;
        self.set_phase(Phase::Status);
    }

    fn check(&mut self, key: u8, asc: u8) {
        if let Some(d) = self.disks[self.target].as_mut() {
            d.sense_key = key;
            d.sense_asc = asc;
        }
        self.status = 2;
        self.set_phase(Phase::Status);
    }

    fn data_in(&mut self, data: Vec<u8>, alloc: usize) {
        self.buf = data;
        self.buf.truncate(alloc);
        if self.buf.is_empty() {
            self.good();
        } else {
            self.status = 0;
            self.set_phase(Phase::DataIn);
        }
    }

    fn data_out(&mut self, len: usize, pending: Pending) {
        if len == 0 {
            self.good();
            return;
        }
        self.buf.clear();
        self.buf.resize(len, 0);
        self.pending = pending;
        self.status = 0;
        self.set_phase(Phase::DataOut);
    }

    fn finish_data_out(&mut self) {
        let p = std::mem::replace(&mut self.pending, Pending::None);
        match p {
            Pending::Write { lba } => {
                let buf = std::mem::take(&mut self.buf);
                let ok = self.disks[self.target].as_mut().map(|d| d.write(lba, &buf)).unwrap_or(false);
                self.buf = buf;
                if ok {
                    self.good();
                } else {
                    let ro = self.disks[self.target].as_ref().map(|d| d.read_only).unwrap_or(false);
                    if ro {
                        self.check(0x07, 0x27);
                    } else {
                        self.check(0x05, 0x21);
                    }
                }
            }
            Pending::ModeSelect => {
                // ブロックディスクリプタにブロック長が書いてあれば、それに切り替える
                let ten = self.cmd.first() == Some(&0x55);
                let (hdr, bd_len) = if ten {
                    (8, if self.buf.len() >= 8 { u16::from_be_bytes([self.buf[6], self.buf[7]]) as usize } else { 0 })
                } else {
                    (4, if self.buf.len() >= 4 { self.buf[3] as usize } else { 0 })
                };
                let mut ok = true;
                if bd_len >= 8 && self.buf.len() >= hdr + 8 {
                    let b = &self.buf[hdr..hdr + 8];
                    let len = ((b[5] as usize) << 16) | ((b[6] as usize) << 8) | b[7] as usize;
                    if let Some(d) = self.disks[self.target].as_mut() {
                        match (len, d.cd.as_mut()) {
                            (0, _) => {}
                            (512 | 1024 | 2048, Some(cd)) => {
                                cd.block = len;
                                d.update_cd_blocks();
                            }
                            _ => ok = false,
                        }
                    }
                }
                // 音楽の音量のページ
                let mut p = hdr + bd_len;
                while ok && p + 2 <= self.buf.len() {
                    let (page, len) = (self.buf[p] & 0x3F, self.buf[p + 1] as usize);
                    if page == 0x0E && len >= 14 && p + 16 <= self.buf.len() {
                        if let Some(cd) = self.disks[self.target].as_mut().and_then(|d| d.cd.as_mut()) {
                            cd.audio.port = [self.buf[p + 8] & 3, self.buf[p + 10] & 3];
                            cd.audio.vol = [self.buf[p + 9], self.buf[p + 11]];
                        }
                    }
                    p += 2 + len;
                }
                if ok {
                    self.good();
                } else {
                    self.check(0x05, 0x26);
                }
            }
            _ => self.good(),
        }
    }

    fn execute(&mut self, now: u64) {
        let c = self.cmd.clone();
        let op = c[0];
        if self.trace && self.log.len() < 4000 {
            self.log.push(format!("SCSI id{} cmd {:02X?}", self.target, c));
        }
        let lun = if self.lun != 0 { self.lun } else { c[1] >> 5 };
        let Some(disk) = self.disks[self.target].as_mut() else {
            self.status = 2;
            self.set_phase(Phase::Status);
            return;
        };
        disk.last_access = now;
        let blocks = disk.blocks;
        let bs = disk.block;
        let sasi = disk.sasi;
        if lun != 0 && op != 0x12 && op != 0x03 {
            self.check(0x05, 0x25);
            return;
        }
        // REQUEST SENSE 以外のコマンドは、前のセンス情報を消す
        if op != 0x03 {
            disk.sense_key = 0;
            disk.sense_asc = 0;
        }
        if disk.cd.is_some() {
            self.execute_cd(&c, lun);
            return;
        }
        let mo = disk.mo.is_some();
        if mo && !matches!(op, 0x03 | 0x12 | 0x1A | 0x1B | 0x15) {
            // 入れ替えの知らせは 1 回だけ。空なら「準備ができていない」
            if disk.mo.as_mut().is_some_and(|m| std::mem::take(&mut m.attention)) {
                self.check(0x06, 0x28);
                return;
            }
            if disk.file.is_none() {
                self.check(0x02, 0x3A);
                return;
            }
        }
        if mo && op == 0x1E {
            if let Some(m) = disk.mo.as_mut() {
                m.locked = c[4] & 1 != 0;
            }
            self.good();
            return;
        }
        if mo && op == 0x1B && c[4] & 3 == 2 {
            // START STOP UNIT での取り出し
            if disk.mo.as_ref().is_some_and(|m| m.locked) {
                self.check(0x05, 0x53);
            } else {
                let _ = disk.set_mo_media(None, false);
                self.good();
            }
            return;
        }
        if sasi {
            // SASI のディスクは SCSI より前の規格なので、INQUIRY などには応えない。
            // センスは 4 バイト（Inside X68000 p.441）、$C2 はドライブの形の設定（データ 10 バイト）。
            match op {
                0x03 => {
                    let key = disk.sense_key;
                    disk.sense_key = 0;
                    disk.sense_asc = 0;
                    let code = if key == 0 { 0 } else { 0x20 };
                    self.data_in(vec![code, 0, 0, 0], 4);
                    return;
                }
                0x06 => {
                    self.good();
                    return;
                }
                0xC2 => {
                    self.data_out(10, Pending::Discard);
                    return;
                }
                0x12 | 0x15 | 0x1A | 0x25 | 0x28 | 0x2A | 0x2E => {
                    self.check(0x05, 0x20);
                    return;
                }
                _ => {}
            }
        }
        match op {
            0x00 | 0x01 | 0x0B | 0x1B | 0x1E | 0x2B | 0x2F | 0x35 | 0x04 | 0x07 => {
                if op == 0x07 {
                    // REASSIGN BLOCKS はリストを受け取って捨てる
                    self.data_out(4, Pending::Discard);
                } else {
                    self.good();
                }
            }
            0x03 => {
                let (key, asc) = (disk.sense_key, disk.sense_asc);
                disk.sense_key = 0;
                disk.sense_asc = 0;
                let alloc = if c[4] == 0 { 4 } else { c[4] as usize };
                let mut d = vec![0u8; 18];
                d[0] = 0x70;
                d[2] = if lun != 0 { 0x05 } else { key };
                d[7] = 10;
                d[12] = if lun != 0 { 0x25 } else { asc };
                self.data_in(d, alloc);
            }
            0x08 | 0x28 => {
                let (lba, n) = if op == 0x08 {
                    let lba = (((c[1] & 0x1F) as u32) << 16) | ((c[2] as u32) << 8) | c[3] as u32;
                    (lba, if c[4] == 0 { 256 } else { c[4] as u32 })
                } else {
                    (u32::from_be_bytes([c[2], c[3], c[4], c[5]]), u16::from_be_bytes([c[7], c[8]]) as u32)
                };
                if n == 0 {
                    self.good();
                    return;
                }
                let mut buf = std::mem::take(&mut self.buf);
                let ok = self.disks[self.target].as_mut().unwrap().read(lba, n, &mut buf);
                if ok {
                    let len = buf.len();
                    self.data_in(buf, len);
                } else {
                    self.buf = buf;
                    self.check(0x05, 0x21);
                }
            }
            0x0A | 0x2A | 0x2E => {
                let (lba, n) = if op == 0x0A {
                    let lba = (((c[1] & 0x1F) as u32) << 16) | ((c[2] as u32) << 8) | c[3] as u32;
                    (lba, if c[4] == 0 { 256 } else { c[4] as u32 })
                } else {
                    (u32::from_be_bytes([c[2], c[3], c[4], c[5]]), u16::from_be_bytes([c[7], c[8]]) as u32)
                };
                if lba as u64 + n as u64 > blocks as u64 {
                    self.check(0x05, 0x21);
                } else if self.disks[self.target].as_ref().unwrap().read_only {
                    self.check(0x07, 0x27);
                } else {
                    self.data_out(n as usize * bs, Pending::Write { lba });
                }
            }
            0x12 => {
                let alloc = c[4] as usize;
                let mut d = vec![0u8; 36];
                d[0] = if lun != 0 { 0x7F } else if mo { 0x07 } else { 0x00 };
                d[1] = if mo { 0x80 } else { 0 }; // 取り外せる
                d[2] = 0x02;
                d[3] = 0x02;
                d[4] = 31;
                d[8..16].copy_from_slice(b"X68k    ");
                d[16..32].copy_from_slice(if mo { b"Virtual SCSI MO " } else { b"Virtual SCSI HDD" });
                d[32..36].copy_from_slice(b"1.00");
                self.data_in(d, alloc);
            }
            0x15 => self.data_out(c[4] as usize, Pending::Discard),
            0x1A => {
                let alloc = c[4] as usize;
                let page = c[2] & 0x3F;
                let mut d = vec![0u8; 4];
                d[2] = if self.disks[self.target].as_ref().is_some_and(|d| d.read_only) { 0x80 } else { 0 }; // 書き込み禁止
                d[3] = 8;
                // ブロックディスクリプタ
                d.extend_from_slice(&[0, (blocks >> 16) as u8, (blocks >> 8) as u8, blocks as u8, 0, 0, (bs >> 8) as u8, bs as u8]);
                let heads = 8u32;
                let spt = 25u32;
                let cyls = (blocks / (heads * spt)).max(1);
                if page == 0x03 || page == 0x3F {
                    let mut p = vec![0u8; 24];
                    p[0] = 0x03;
                    p[1] = 22;
                    p[3] = 8;
                    p[10] = (spt >> 8) as u8;
                    p[11] = spt as u8;
                    p[12] = (bs >> 8) as u8;
                    p[13] = bs as u8;
                    p[20] = if mo { 0xA0 } else { 0x80 };
                    d.extend_from_slice(&p);
                }
                if mo && (page == 0x06 || page == 0x3F) {
                    d.extend_from_slice(&[0x06, 2, 0, 0]); // 光ディスク。書き換え済みのブロックは知らせない
                }
                if page == 0x04 || page == 0x3F {
                    let mut p = vec![0u8; 24];
                    p[0] = 0x04;
                    p[1] = 22;
                    p[2] = (cyls >> 16) as u8;
                    p[3] = (cyls >> 8) as u8;
                    p[4] = cyls as u8;
                    p[5] = heads as u8;
                    d.extend_from_slice(&p);
                }
                d[0] = (d.len() - 1) as u8;
                self.data_in(d, alloc);
            }
            0x25 => {
                let last = blocks.saturating_sub(1);
                let mut d = Vec::with_capacity(8);
                d.extend_from_slice(&last.to_be_bytes());
                d.extend_from_slice(&(bs as u32).to_be_bytes());
                self.data_in(d, 8);
            }
            _ => self.check(0x05, 0x20),
        }
    }

    fn cd_audio(&mut self) -> &mut CdAudio {
        &mut self.disks[self.target].as_mut().unwrap().cd.as_mut().unwrap().audio
    }

    fn cd_media(&self) -> Option<&CdMedia> {
        self.disks[self.target].as_ref()?.cd.as_ref()?.media.as_ref()
    }

    /// CD-ROM ドライブのコマンド
    fn execute_cd(&mut self, c: &[u8], lun: u8) {
        let op = c[0];
        let t = self.target;
        let (has_media, sectors, block, blocks, bootable) = {
            let d = self.disks[t].as_ref().unwrap();
            let cd = d.cd.as_ref().unwrap();
            (cd.media.is_some(), cd.media.as_ref().map(|m| m.sectors).unwrap_or(0), cd.block, d.blocks, cd.bootable)
        };
        // 番地を LBA か MSF（分・秒・フレーム）で返す
        let addr = |lba: u32, msf: bool| -> [u8; 4] {
            if msf {
                let f = lba + 150;
                [0, (f / 4500) as u8, (f / 75 % 60) as u8, (f % 75) as u8]
            } else {
                lba.to_be_bytes()
            }
        };
        // INQUIRY と REQUEST SENSE は、ディスクが無くても、入れ替えた直後でも答える
        match op {
            0x12 => {
                let alloc = c[4] as usize;
                let mut d = vec![0u8; 36];
                // 起動ディスクが入っているあいだは、取り外しのできるディスク装置として答える
                d[0] = if lun != 0 { 0x7F } else if bootable { 0x00 } else { 0x05 };
                d[1] = 0x80;
                d[2] = 0x02;
                d[3] = 0x02;
                d[4] = 31;
                d[8..16].copy_from_slice(b"X68k    ");
                d[16..32].copy_from_slice(b"Virtual CD-ROM  ");
                d[32..36].copy_from_slice(b"1.00");
                self.data_in(d, alloc);
                return;
            }
            0x03 => {
                let d = self.disks[t].as_mut().unwrap();
                let (key, asc) = (d.sense_key, d.sense_asc);
                d.sense_key = 0;
                d.sense_asc = 0;
                let alloc = if c[4] == 0 { 4 } else { c[4] as usize };
                let mut s = vec![0u8; 18];
                s[0] = 0x70;
                s[2] = if lun != 0 { 0x05 } else { key };
                s[7] = 10;
                s[12] = if lun != 0 { 0x25 } else { asc };
                self.data_in(s, alloc);
                return;
            }
            _ => {}
        }
        // ディスクを入れ替えたあとの最初のコマンドには、ユニットアテンションを返す
        {
            let cd = self.disks[t].as_mut().unwrap().cd.as_mut().unwrap();
            if cd.attention {
                cd.attention = false;
                self.check(0x06, 0x28);
                return;
            }
        }
        // ディスクが無くても受け付けるコマンド
        match op {
            0x1B | 0x1E => {
                // START STOP UNIT は、回転を続ける指示（Start=1）でも、鳴っている音楽を終わらせる。
                // CDDRV.SYS・SUSIE.X は、音楽の停止にこの形を使う。トレイを閉じる指示（LoEj=1・Start=1）だけは何も変えない
                if op == 0x1B && c[4] & 3 != 3 {
                    self.cd_audio().stop();
                }
                self.good();
                return;
            }
            0x15 | 0x55 => {
                let len = if op == 0x15 { c[4] as usize } else { u16::from_be_bytes([c[7], c[8]]) as usize };
                self.data_out(len, Pending::ModeSelect);
                return;
            }
            0x1A | 0x5A => {
                let ten = op == 0x5A;
                let alloc = if ten { u16::from_be_bytes([c[7], c[8]]) as usize } else { c[4] as usize };
                let page = c[2] & 0x3F;
                if !matches!(page, 0x00 | 0x01 | 0x0D | 0x0E | 0x3F) {
                    // 無いページは断る（途中までのデータを返すと、頼んだ長さがそろうまで待つソフトが止まる）
                    self.check(0x05, 0x24);
                    return;
                }
                let mut d = if ten { vec![0u8; 8] } else { vec![0u8; 4] };
                if c[1] & 0x08 == 0 {
                    // ブロックディスクリプタ
                    d.extend_from_slice(&[0, (blocks >> 16) as u8, (blocks >> 8) as u8, blocks as u8, 0, (block >> 16) as u8, (block >> 8) as u8, block as u8]);
                    if ten {
                        d[7] = 8;
                    } else {
                        d[3] = 8;
                    }
                }
                if page == 0x01 || page == 0x3F {
                    d.extend_from_slice(&[0x01, 6, 0, 3, 0, 0, 0, 0]);
                }
                if page == 0x0D || page == 0x3F {
                    d.extend_from_slice(&[0x0D, 6, 0, 0x0D, 0, 60, 0, 75]);
                }
                if page == 0x0E || page == 0x3F {
                    let a = self.cd_audio();
                    let (p, v) = (a.port, a.vol);
                    d.extend_from_slice(&[0x0E, 14, 0x04, 0, 0, 0, 0, 0, p[0], v[0], p[1], v[1], 0, 0, 0, 0]);
                }
                if ten {
                    let n = (d.len() - 2) as u16;
                    d[0] = (n >> 8) as u8;
                    d[1] = n as u8;
                } else {
                    d[0] = (d.len() - 1) as u8;
                }
                self.data_in(d, alloc);
                return;
            }
            _ => {}
        }
        if !has_media {
            // ディスクが入っていない
            self.check(0x02, 0x3A);
            return;
        }
        match op {
            0x00 | 0x2F | 0x35 => self.good(),
            // シークと停止。鳴っている音楽は止まる
            0x01 | 0x0B | 0x2B | 0x4E => {
                self.cd_audio().stop();
                self.good();
            }
            0x4B => {
                // PAUSE/RESUME
                let a = self.cd_audio();
                match (a.status, c[8] & 1) {
                    (PLAYING | PAUSED, r) => {
                        a.status = if r != 0 { PLAYING } else { PAUSED };
                        self.good();
                    }
                    _ => self.check(0x05, 0x2C),
                }
            }
            0x08 | 0x28 | 0xA8 => {
                let (lba, n) = match op {
                    0x08 => {
                        let lba = (((c[1] & 0x1F) as u32) << 16) | ((c[2] as u32) << 8) | c[3] as u32;
                        (lba, if c[4] == 0 { 256 } else { c[4] as u32 })
                    }
                    0x28 => (u32::from_be_bytes([c[2], c[3], c[4], c[5]]), u16::from_be_bytes([c[7], c[8]]) as u32),
                    _ => (u32::from_be_bytes([c[2], c[3], c[4], c[5]]), u32::from_be_bytes([c[6], c[7], c[8], c[9]])),
                };
                if n == 0 {
                    self.good();
                    return;
                }
                if lba as u64 + n as u64 > blocks as u64 || n > 0x10000 {
                    self.check(0x05, 0x21);
                    return;
                }
                // データを読むと、音楽は止まる。音楽トラックはデータとしては読めない
                self.cd_audio().stop();
                let at = (lba as u64 * block as u64 / SECTOR as u64) as u32;
                if self.cd_media().is_some_and(|m| m.is_audio(at)) {
                    self.check(0x05, 0x64);
                    return;
                }
                let mut buf = std::mem::take(&mut self.buf);
                let ok = self.disks[t].as_mut().unwrap().cd_read(lba, n, &mut buf);
                if ok {
                    let len = buf.len();
                    self.data_in(buf, len);
                } else {
                    // 読めなかった（実ドライブのディスクを抜いた、傷がある、など）
                    self.buf = buf;
                    self.check(0x03, 0x11);
                }
            }
            0x0A | 0x2A | 0x2E | 0x04 | 0x07 => self.check(0x07, 0x27),
            0x25 => {
                let mut d = Vec::with_capacity(8);
                d.extend_from_slice(&blocks.saturating_sub(1).to_be_bytes());
                d.extend_from_slice(&(block as u32).to_be_bytes());
                self.data_in(d, 8);
            }
            0x43 => {
                // READ TOC
                let msf = c[1] & 0x02 != 0;
                let format = if c[2] & 0x0F != 0 { c[2] & 0x0F } else { c[9] >> 6 };
                let start = c[6];
                let alloc = u16::from_be_bytes([c[7], c[8]]) as usize;
                let tracks = self.cd_media().map(|m| m.tracks.clone()).unwrap_or_default();
                let (first, last) = (tracks.first().map_or(1, |t| t.no), tracks.last().map_or(1, |t| t.no));
                let ctl = |audio: bool| if audio { 0x10 } else { 0x14 };
                let mut d = vec![0u8, 0, first, last];
                match format {
                    0 => {
                        if start > last && start != 0xAA {
                            self.check(0x05, 0x24);
                            return;
                        }
                        for t in tracks.iter().filter(|t| t.no >= start) {
                            d.extend_from_slice(&[0, ctl(t.audio), t.no, 0]);
                            d.extend_from_slice(&addr(t.start, msf));
                        }
                        d.extend_from_slice(&[0, ctl(tracks.last().is_some_and(|t| t.audio)), 0xAA, 0]);
                        d.extend_from_slice(&addr(sectors, msf));
                    }
                    1 => {
                        // セッションの情報（1 つだけ）
                        (d[2], d[3]) = (1, 1);
                        d.extend_from_slice(&[0, ctl(tracks.first().is_some_and(|t| t.audio)), first, 0]);
                        d.extend_from_slice(&addr(tracks.first().map_or(0, |t| t.start), msf));
                    }
                    _ => {
                        self.check(0x05, 0x24);
                        return;
                    }
                }
                let n = (d.len() - 2) as u16;
                d[0] = (n >> 8) as u8;
                d[1] = n as u8;
                self.data_in(d, alloc);
            }
            0x42 => {
                // READ SUB-CHANNEL
                let msf = c[1] & 0x02 != 0;
                let alloc = u16::from_be_bytes([c[7], c[8]]) as usize;
                let status = self.cd_audio().take_status();
                let lba = self.cd_audio().lba;
                let mut d = vec![0u8, status, 0, 0];
                if c[2] & 0x40 != 0 {
                    match c[3] {
                        0x01 => {
                            let t = self.cd_media().and_then(|m| m.track_at(lba).copied()).unwrap_or(Track { no: 1, start: 0, audio: false });
                            // 曲の始まりからの位置。曲の前のすきま（INDEX 0）では、始まりまでの残り
                            let (index, rel) = if lba >= t.start { (1, lba - t.start) } else { (0, t.start - lba) };
                            d.extend_from_slice(&[0x01, if t.audio { 0x10 } else { 0x14 }, t.no, index]);
                            d.extend_from_slice(&addr(lba, msf));
                            // 相対位置の分・秒・フレームには、先頭の 2 秒を足さない
                            d.extend_from_slice(&if msf { [0, (rel / 4500) as u8, (rel / 75 % 60) as u8, (rel % 75) as u8] } else { rel.to_be_bytes() });
                        }
                        // カタログ番号と ISRC は無い
                        0x02 | 0x03 => {
                            d.extend_from_slice(&[c[3], if c[3] == 3 { 0x14 } else { 0 }, if c[3] == 3 { c[6] } else { 0 }, 0]);
                            d.resize(24, 0);
                        }
                        _ => {
                            self.check(0x05, 0x24);
                            return;
                        }
                    }
                }
                let n = (d.len() - 4) as u16;
                d[2] = (n >> 8) as u8;
                d[3] = n as u8;
                self.data_in(d, alloc);
            }
            0x44 => {
                // READ HEADER。モード 1 のデータ。
                let msf = c[1] & 0x02 != 0;
                let lba = u32::from_be_bytes([c[2], c[3], c[4], c[5]]);
                let alloc = u16::from_be_bytes([c[7], c[8]]) as usize;
                let mut d = vec![1u8, 0, 0, 0];
                d.extend_from_slice(&addr(lba, msf));
                self.data_in(d, alloc);
            }
            0x45 | 0x47 | 0x48 | 0x49 | 0xA5 => {
                // 音楽の再生。始まりと終わりの指定のしかたが 5 通りある
                let be = |i: usize| u32::from_be_bytes([c[i], c[i + 1], c[i + 2], c[i + 3]]);
                let msf = |i: usize| ((c[i] as u32 * 60 + c[i + 1] as u32) * 75 + c[i + 2] as u32).saturating_sub(150);
                let here = self.cd_audio().lba;
                let tracks = self.cd_media().map(|m| m.tracks.clone()).unwrap_or_default();
                let range = match op {
                    0x45 | 0xA5 => {
                        let start = if be(2) == u32::MAX { here } else { be(2) };
                        let n = if op == 0x45 { u16::from_be_bytes([c[7], c[8]]) as u32 } else { be(6) };
                        Some((start, start.saturating_add(n)))
                    }
                    0x47 => Some((if c[3..6] == [0xFF; 3] { here } else { msf(3) }, msf(6))),
                    0x48 => {
                        // 終わりのトラックは、最後のトラックより大きければ、ディスクの終わりまで
                        let end = tracks.iter().find(|t| t.no > c[7]).map_or(sectors, |t| t.start);
                        tracks.iter().find(|t| t.no == c[4]).map(|t| (t.start, end))
                    }
                    _ => tracks.iter().find(|t| t.no == c[6]).map(|t| {
                        let start = (t.start as i64 + be(2) as i32 as i64).max(0) as u32;
                        (start, start.saturating_add(u16::from_be_bytes([c[7], c[8]]) as u32))
                    }),
                };
                match range {
                    // 長さが 0 なら、何も鳴らさずに正常に終わる
                    Some((a, b)) if a == b => {
                        self.cd_audio().stop();
                        self.cd_audio().lba = a;
                        self.good();
                    }
                    Some((a, b)) if a < b && a < sectors => {
                        if self.cd_media().is_some_and(|m| m.segment_missing_or_audio(a)) {
                            self.cd_audio().play(a, b.min(sectors));
                            self.good();
                        } else {
                            self.check(0x05, 0x64);
                        }
                    }
                    _ => self.check(0x05, if range.is_none() { 0x24 } else { 0x21 }),
                }
            }
            _ => self.check(0x05, 0x20),
        }
    }

    // ---- レジスタ ----

    fn connected(&self) -> bool {
        self.phase != Phase::BusFree
    }

    fn in_ready(&self) -> bool {
        self.xfer && self.phase.is_in() && self.req && self.phase.bits() == self.pctl & 7
    }

    fn out_ready(&self) -> bool {
        self.xfer && !self.phase.is_in() && self.connected() && self.req && self.phase.bits() == self.pctl & 7
    }

    /// DMA 転送を求めているか（内蔵 SCSI を DMAC チャンネル 1 で動かす場合）
    pub fn drq(&self) -> bool {
        self.in_ready() || self.out_ready()
    }

    fn xfer_step(&mut self, data: u8, now: u64) {
        let before = self.phase;
        self.byte_done(data, now);
        self.tc = self.tc.wrapping_sub(1) & 0xFF_FFFF;
        if self.release_on_ack {
            // MsgIn は ACK を立てたまま止まる。ソフトが ACK を戻すとバスフリーになる。
            self.ack = true;
        }
        if self.tc == 0 {
            self.xfer = false;
            self.ints |= INTS_COMPLETE;
        } else if self.phase != before {
            self.xfer = false;
            self.ints |= INTS_SERVICE;
        }
        self.update_irq();
    }

    pub fn read(&mut self, reg: u32, now: u64) -> u8 {
        let v = self.read_inner(reg, now);
        if self.trace && self.log.len() < 4000 && reg & 15 != 10 {
            const N: [&str; 16] = ["BDID", "SCTL", "SCMD", "TMOD", "INTS", "PSNS", "SSTS", "SERR", "PCTL", "MBC", "DREG", "TEMP", "TCH", "TCM", "TCL", "?"];
            let l = format!("SCSI r {}={:02X}", N[(reg & 15) as usize], v);
            // 同じ読み出しの繰り返しは 1 行にまとめる
            let n = self.log.len();
            if self.log.last().map(|x| x.starts_with(&l)).unwrap_or(false) {
                let last = self.log.last_mut().unwrap();
                if !last.ends_with('*') {
                    last.push('*');
                }
            } else if n >= 2 && self.log[n - 2].starts_with(&l) && self.log[n - 1].starts_with("SCSI r ") {
                // 2 つのレジスタを交互に読む待ちも 1 組にまとめる
                let prev = &mut self.log[n - 2];
                if !prev.ends_with('*') {
                    prev.push('*');
                }
            } else {
                self.log.push(l);
            }
        }
        v
    }

    fn read_inner(&mut self, reg: u32, now: u64) -> u8 {
        match reg & 15 {
            0 => 1 << (self.bdid & 7),
            1 => self.sctl,
            2 => self.scmd,
            3 => self.tmod,
            4 => self.ints,
            5 => {
                let mut v = self.phase.bits();
                if self.connected() {
                    v |= 0x08;
                }
                if self.selecting.is_some() {
                    v |= 0x10;
                }
                if self.atn {
                    v |= 0x20;
                }
                if self.ack {
                    v |= 0x40;
                }
                if self.req && !self.ack {
                    v |= 0x80;
                }
                v
            }
            6 => {
                let mut v = 0;
                // セレクションに入った時点で「イニシエータとして接続中」になる
                // （アービトレーションに勝ったことを ROM がここで見る）
                if self.connected() || self.selecting.is_some() {
                    v |= 0x80;
                }
                if self.selecting.is_some() || self.xfer {
                    v |= 0x20;
                }
                if self.xfer {
                    v |= 0x10;
                }
                if self.tc == 0 {
                    v |= 0x04;
                }
                // DREG の状態。受信ならデータがあれば「空でない」、送信ならいつでも「満杯でない」。
                if !self.drain.is_empty() {
                    // 残りを読み終わるまでは「空でない」
                } else if !self.in_ready() {
                    v |= 0x01;
                } else {
                    // 受信中は、8 バイトの FIFO がいっぱいになるだけのデータが残っていれば「満杯」。
                    // X68030 の ROM（ROM30）は、まとまった長さを読むときにこのビットを待つ。
                    let left = match self.phase {
                        Phase::DataIn => self.buf.len().saturating_sub(self.pos),
                        _ => 1,
                    };
                    if left.min(self.tc as usize) >= 8 {
                        v |= 0x02;
                    } else if self.phase == Phase::DataIn && (left as u32) < self.tc {
                        // 残りが 8 バイトに足りず、頼まれた長さにも届かない。相手はもう全部を出し終えて次の場面へ移っているので、
                        // 「サービス要求」で知らせる。1 バイトずつ読むソフトの邪魔をしないよう、読まずに待ち続けているときだけ。
                        self.stall += 1;
                        if self.stall >= 4 {
                            self.stall = 0;
                            self.drain = self.buf[self.pos..].iter().copied().collect();
                            self.pos = self.buf.len();
                            self.tc -= left as u32;
                            self.set_phase(Phase::Status);
                            self.xfer = false;
                            self.ints |= INTS_SERVICE;
                            self.update_irq();
                        }
                    }
                }
                v
            }
            7 => self.serr,
            8 => self.pctl,
            9 => (self.tc & 0x0F) as u8,
            10 => {
                self.stall = 0;
                if let Some(v) = self.drain.pop_front() {
                    v
                } else if self.in_ready() {
                    let v = self.in_byte();
                    self.xfer_step(0, now);
                    v
                } else {
                    0
                }
            }
            11 => {
                if let Some(v) = self.in_latch {
                    v
                } else if self.phase.is_in() {
                    self.in_byte()
                } else {
                    self.temp
                }
            }
            12 => (self.tc >> 16) as u8,
            13 => (self.tc >> 8) as u8,
            14 => self.tc as u8,
            _ => 0xFF,
        }
    }

    pub fn write(&mut self, reg: u32, val: u8, now: u64) {
        if self.trace && self.log.len() < 4000 && reg & 15 != 10 {
            const N: [&str; 16] = ["BDID", "SCTL", "SCMD", "TMOD", "INTS", "PSNS", "SSTS", "SERR", "PCTL", "MBC", "DREG", "TEMP", "TCH", "TCM", "TCL", "?"];
            self.log.push(format!("SCSI w {}={:02X}", N[(reg & 15) as usize], val));
        }
        match reg & 15 {
            0 => self.bdid = val & 7,
            1 => {
                self.sctl = val;
                if val & 0x80 != 0 {
                    // リセット＆ディセーブル
                    self.ints = 0;
                    self.serr = 0;
                    self.xfer = false;
                    self.selecting = None;
                    self.event_at = u64::MAX;
                    self.bus_free();
                }
                self.update_irq();
            }
            2 => self.command(val, now),
            3 => self.tmod = val,
            4 => {
                self.ints &= !val;
                if val & INTS_TIMEOUT != 0 && self.selecting.is_some() && self.event_at == u64::MAX {
                    if self.sel_abort || self.tc == 0 {
                        // 中止の待ち時間も過ぎたか、TC を入れ直さずに戻した。バスを放す。
                        self.selecting = None;
                        self.sel_abort = false;
                    } else {
                        // タイマの再起動（実機は (N*256+15)*2 クロック。ここでは短くする）
                        // TEMP を 0 にしてからの再起動は、セレクションの中止。
                        self.sel_abort = self.temp == 0;
                        self.event_at = now + 200_000;
                    }
                }
                self.update_irq();
            }
            5 => {}
            8 => self.pctl = val,
            10 => {
                if self.out_ready() {
                    self.xfer_step(val, now);
                }
            }
            11 => self.temp = val,
            12 => self.tc = (self.tc & 0x00FFFF) | ((val as u32) << 16),
            13 => self.tc = (self.tc & 0xFF00FF) | ((val as u32) << 8),
            14 => self.tc = (self.tc & 0xFFFF00) | val as u32,
            _ => {}
        }
    }

    fn command(&mut self, val: u8, now: u64) {
        let old = self.scmd;
        self.scmd = val;
        if val & 0x10 != 0 {
            // RST 出力。バス上の全デバイスがリセットされる。
            if old & 0x10 == 0 {
                self.bus_free();
                self.selecting = None;
                self.event_at = u64::MAX;
            }
            return;
        }
        match val >> 5 {
            0 => {
                // バスリリース
                if self.connected() {
                    self.bus_free();
                }
                self.selecting = None;
            }
            1 => {
                // セレクト。TEMP に自分と相手の ID ビットが入っている。
                if self.connected() {
                    return;
                }
                let own = 1u8 << (self.bdid & 7);
                let t = self.temp & !own;
                let id = if t != 0 && t & (t - 1) == 0 { Some(t.trailing_zeros() as usize) } else { None };
                let ok = id.map(|i| self.disks[i].is_some()).unwrap_or(false);
                self.selecting = Some((id.unwrap_or(0), ok));
                self.sel_abort = false;
                if self.trace && self.log.len() < 4000 {
                    self.log.push(format!("SCSI select temp={:02X} id={:?} ok={}", self.temp, id, ok));
                }
                self.event_at = now + if ok { 100_000 } else { 2_000_000 };
            }
            2 => self.atn = false,
            3 => self.atn = true,
            4 => {
                // 転送開始
                if !self.connected() {
                    return;
                }
                if self.phase.bits() != self.pctl & 7 {
                    self.ints |= INTS_SERVICE;
                    self.update_irq();
                    return;
                }
                self.xfer = true;
                self.drain.clear();
                self.stall = 0;
                if self.tc == 0 {
                    self.xfer = false;
                    self.ints |= INTS_COMPLETE;
                    self.update_irq();
                }
            }
            5 => self.xfer = false,
            6 => {
                // ACK を戻す
                self.ack = false;
                self.in_latch = None;
                if self.release_on_ack {
                    self.bus_free();
                    self.ints |= INTS_DISCONNECT;
                    self.update_irq();
                }
            }
            _ => {
                // ACK を立てる（手動ハンドシェイク）
                if self.connected() && self.req && !self.ack {
                    self.ack = true;
                    self.in_latch = if self.phase.is_in() { Some(self.in_byte()) } else { None };
                    let d = self.temp;
                    self.byte_done(d, now);
                }
            }
        }
    }
}

impl Spc {
    pub fn insert(&mut self, id: usize, disk: ScsiDisk) {
        self.disks[id] = Some(disk);
    }

    pub fn remove(&mut self, id: usize) {
        self.disks[id] = None;
    }

    /// 空の CD-ROM ドライブをつなぐ。ハードディスクをつなぎ終えてから呼ぶ。つないだ ID を返す。
    pub fn attach_cd_drive(&mut self) -> Option<usize> {
        if !self.present {
            return None;
        }
        if let Some(id) = self.cd_id() {
            return Some(id);
        }
        let id = CD_IDS.into_iter().chain((1..6).rev()).find(|&id| self.disks[id].is_none())?;
        self.disks[id] = Some(ScsiDisk::cdrom());
        Some(id)
    }

    /// 起動の前に、CD-ROM ドライブの ID を決め直すとしたら、どこになるか。
    /// CD が入っていれば ID 0（そこから起動できる）、空なら ID 6 を先に選ぶ。空のドライブが ID 0 にあると、
    /// X68030 の ROM は準備ができるのを待ち続けて、あとからフロッピーを入れても起動しない。
    pub fn cd_boot_id(&self) -> Option<usize> {
        let cur = self.cd_id()?;
        let full = self.disks[cur].as_ref().and_then(|d| d.cd_spec()).is_some();
        let ids: [usize; 7] = if full { [CD_IDS[0], CD_IDS[1], 5, 4, 3, 2, 1] } else { [CD_IDS[1], 5, 4, 3, 2, 1, CD_IDS[0]] };
        ids.into_iter().find(|&id| id == cur || self.disks[id].is_none())
    }

    /// CD-ROM ドライブを `cd_boot_id` の ID へつなぎ替える（ID が自動のとき、電源投入とリセットの前に呼ぶ）
    pub fn place_cd(&mut self) {
        if let (Some(cur), Some(id)) = (self.cd_id(), self.cd_boot_id()) {
            if cur != id {
                self.disks[id] = self.disks[cur].take();
            }
        }
    }

    /// 空の CD-ROM ドライブを、指定の ID につなぐ。その ID がふさがっていれば false。
    pub fn attach_cd_drive_at(&mut self, id: usize) -> bool {
        if !self.present || id >= 7 || self.disks[id].is_some() {
            return false;
        }
        self.disks[id] = Some(ScsiDisk::cdrom());
        true
    }

    /// 空の MO ドライブをつなぐ。ほかの機器をつなぎ終えてから呼ぶ。ID は 5 から下へ、空いているところ。
    pub fn attach_mo_drive(&mut self) -> Option<usize> {
        if !self.present {
            return None;
        }
        let id = [5, 4, 3, 2, 1, 6, 0].into_iter().find(|&id| self.disks[id].is_none())?;
        self.disks[id] = Some(ScsiDisk::mo_drive());
        Some(id)
    }

    /// MO ドライブの SCSI ID
    pub fn mo_id(&self) -> Option<usize> {
        self.disks.iter().position(|d| d.as_ref().is_some_and(|d| d.mo.is_some()))
    }

    /// CD-ROM ドライブの SCSI ID
    pub fn cd_id(&self) -> Option<usize> {
        self.disks.iter().position(|d| d.as_ref().map(|d| d.cd.is_some()).unwrap_or(false))
    }

    /// つながっている CD-ROM ドライブ
    pub fn cd(&self) -> Option<&ScsiDisk> {
        self.disks.iter().flatten().find(|d| d.cd.is_some())
    }

    pub fn cd_mut(&mut self) -> Option<&mut ScsiDisk> {
        self.disks.iter_mut().flatten().find(|d| d.cd.is_some())
    }

    /// コマンドの途中（バスフリーでない）か。確認用。
    pub fn busy(&self) -> bool {
        self.connected() || self.selecting.is_some()
    }

    /// ハードディスクのアクセスランプ用
    pub fn last_access(&self) -> u64 {
        self.disks.iter().flatten().filter(|d| d.cd.is_none() && d.mo.is_none()).map(|d| d.last_access).max().unwrap_or(0)
    }

    #[allow(dead_code)]
    fn unused(&self) -> u8 {
        INTS_SELECTED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// テスト用のイメージを作る。セクタ n の中身は、先頭 4 バイトが n（ビッグエンディアン）、残りは n の下位 8 ビット。
    fn sector_data(n: u32) -> Vec<u8> {
        let mut v = vec![n as u8; SECTOR];
        v[..4].copy_from_slice(&n.to_be_bytes());
        v
    }

    fn temp_file(name: &str, data: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join("x680x0-test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("{}-{}", std::process::id(), name));
        std::fs::write(&p, data).unwrap();
        p
    }

    fn iso(sectors: u32) -> Vec<u8> {
        (0..sectors).flat_map(sector_data).collect()
    }

    fn spc_with(path: &Path) -> Spc {
        let mut spc = Spc::new(true);
        assert_eq!(spc.attach_cd_drive(), Some(0));
        let media = CdMedia::open(&path.to_string_lossy()).unwrap();
        spc.cd_mut().unwrap().set_cd_media(Some(media), false);
        spc
    }

    /// コマンドを 1 つ実行して、ステータスと、返ってきたデータを得る
    fn run(spc: &mut Spc, cmd: &[u8]) -> (u8, Vec<u8>) {
        spc.target = 0;
        spc.lun = 0;
        spc.cmd = cmd.to_vec();
        spc.execute(0);
        let data = if spc.phase == Phase::DataIn { spc.buf.clone() } else { Vec::new() };
        (spc.status, data)
    }

    /// データを送るコマンドを実行する
    fn run_out(spc: &mut Spc, cmd: &[u8], data: &[u8]) -> u8 {
        spc.target = 0;
        spc.lun = 0;
        spc.cmd = cmd.to_vec();
        spc.execute(0);
        assert_eq!(spc.phase, Phase::DataOut);
        spc.buf.copy_from_slice(data);
        spc.finish_data_out();
        spc.status
    }

    fn sense(spc: &mut Spc) -> (u8, u8) {
        let (_, d) = run(spc, &[0x03, 0, 0, 0, 18, 0]);
        (d[2], d[12])
    }

    #[test]
    fn mo_drive() {
        let a = temp_file("mo_a.mos", &vec![0x11; 512 * 100]);
        let b = temp_file("mo_b.mos", &vec![0x22; 512 * 200]);
        let mut spc = Spc::new(true);
        spc.insert(0, ScsiDisk::open(&a).unwrap());
        spc.remove(0);
        for id in 1..7 {
            spc.insert(id, ScsiDisk::cdrom());
        }
        assert_eq!(spc.attach_mo_drive(), Some(0)); // 試験の道具が ID 0 を見るので、そこだけ空けておいた
        assert_eq!(run(&mut spc, &[0, 0, 0, 0, 0, 0]).0, 2);
        assert_eq!(sense(&mut spc), (0x02, 0x3A)); // 空
        let (s, d) = run(&mut spc, &[0x12, 0, 0, 0, 36, 0]);
        assert_eq!((s, d[0], d[1]), (0, 0x07, 0x80));
        let put = |spc: &mut Spc, p: &Path| spc.disks[0].as_mut().unwrap().set_mo_media(Some(p), true).unwrap();
        put(&mut spc, &a);
        assert_eq!(run(&mut spc, &[0, 0, 0, 0, 0, 0]).0, 2);
        assert_eq!(sense(&mut spc), (0x06, 0x28)); // 入れ替えた
        assert_eq!(run(&mut spc, &[0, 0, 0, 0, 0, 0]).0, 0);
        let (_, d) = run(&mut spc, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(d, [0, 0, 0, 99, 0, 0, 2, 0]);
        assert_eq!(run_out(&mut spc, &[0x0A, 0, 0, 3, 1, 0], &[0x55; 512]), 0);
        assert_eq!(run(&mut spc, &[0x08, 0, 0, 3, 1, 0]).1, [0x55; 512]);
        run(&mut spc, &[0x1E, 0, 0, 0, 1, 0]); // 取り出しの禁止
        assert_eq!(run(&mut spc, &[0x1B, 0, 0, 0, 2, 0]).0, 2);
        assert_eq!(sense(&mut spc), (0x05, 0x53));
        run(&mut spc, &[0x1E, 0, 0, 0, 0, 0]);
        assert_eq!(run(&mut spc, &[0x1B, 0, 0, 0, 2, 0]).0, 0);
        assert!(spc.disks[0].as_ref().unwrap().mo_path().is_none());
        put(&mut spc, &b);
        let _ = run(&mut spc, &[0, 0, 0, 0, 0, 0]);
        assert_eq!(run(&mut spc, &[0x08, 0, 0, 150, 1, 0]).1, [0x22; 512]);
    }

    #[test]
    fn cd_iso_commands() {
        let p = temp_file("a.iso", &iso(40));
        let mut spc = spc_with(&p);
        // 種類は CD-ROM、取り外しできる
        let (st, d) = run(&mut spc, &[0x12, 0, 0, 0, 36, 0]);
        assert_eq!((st, d[0], d[1]), (0, 0x05, 0x80));
        assert_eq!(run(&mut spc, &[0x00, 0, 0, 0, 0, 0]).0, 0);
        // 容量は 40 ブロック、1 ブロック 2048 バイト
        let (_, d) = run(&mut spc, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(d, [0, 0, 0, 39, 0, 0, 8, 0]);
        // READ(10) でセクタ 7 から 2 つ
        let (st, d) = run(&mut spc, &[0x28, 0, 0, 0, 0, 7, 0, 0, 2, 0]);
        assert_eq!(st, 0);
        assert_eq!(d, [sector_data(7), sector_data(8)].concat());
        // READ(6)
        let (_, d) = run(&mut spc, &[0x08, 0, 0, 39, 1, 0]);
        assert_eq!(d, sector_data(39));
        // 範囲の外はエラー
        assert_eq!(run(&mut spc, &[0x28, 0, 0, 0, 0, 39, 0, 0, 2, 0]).0, 2);
        assert_eq!(sense(&mut spc), (0x05, 0x21));
        // 書き込みはできない
        assert_eq!(run(&mut spc, &[0x2A, 0, 0, 0, 0, 0, 0, 0, 1, 0]).0, 2);
        assert_eq!(sense(&mut spc), (0x07, 0x27));
        // TOC: トラック 1 がデータで LBA 0 から、リードアウトが LBA 40
        let (st, d) = run(&mut spc, &[0x43, 0, 0, 0, 0, 0, 0, 0, 100, 0]);
        assert_eq!(st, 0);
        assert_eq!(d, [0, 18, 1, 1, 0, 0x14, 1, 0, 0, 0, 0, 0, 0, 0x14, 0xAA, 0, 0, 0, 0, 40]);
        // MSF で。LBA 0 は 0 分 2 秒 0 フレーム
        let (_, d) = run(&mut spc, &[0x43, 2, 0, 0, 0, 0, 0, 0, 100, 0]);
        assert_eq!(d[8..12], [0, 0, 2, 0]);
        // 音楽の再生はできない
        assert_eq!(run(&mut spc, &[0x45, 0, 0, 0, 0, 0, 0, 0, 10, 0]).0, 2);
        let _ = std::fs::remove_file(p);
    }

    /// 音を `n` 秒分作って、左の値を集める
    fn listen(spc: &mut Spc, n: f32) -> Vec<f32> {
        let cd = spc.cd_drive().unwrap();
        let m = cd.media.as_mut().unwrap();
        (0..(62500.0 * n) as usize).map(|_| cd.audio.clock(m).0).collect()
    }

    /// 頼んだ長さより短い返事：たまり場の残りを待っているソフトに、場面が変わったことを知らせる
    #[test]
    fn short_reply_raises_service() {
        let p = temp_file("short.iso", &iso(4));
        let mut spc = spc_with(&p);
        run(&mut spc, &[0x03, 0, 0, 0, 26, 0]);
        spc.pctl = 1;
        spc.tc = 26;
        spc.xfer = true;
        let mut got = Vec::new();
        for _ in 0..100 {
            if spc.read(4, 0) & INTS_SERVICE != 0 {
                break;
            }
            if spc.read(6, 0) & 2 != 0 {
                (0..8).for_each(|_| got.push(spc.read(10, 0)));
            }
        }
        assert_eq!((got.len(), spc.ints & INTS_SERVICE, spc.tc), (16, INTS_SERVICE, 8));
        while spc.read(6, 0) & 1 == 0 {
            got.push(spc.read(10, 0));
        }
        assert_eq!((got.len(), got[0], spc.phase), (18, 0x70, Phase::Status));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn cd_audio_commands() {
        // トラック 1 はデータ 20 セクタ、トラック 2・3 は音 75 セクタ（1 秒）ずつ。音の大きさは 1000 と 2000
        let mut bin = vec![0u8; 170 * 2352];
        for (i, s) in bin.chunks_exact_mut(2352).enumerate().skip(20) {
            let v: i16 = if i < 95 { 1000 } else { 2000 };
            s.chunks_exact_mut(2).for_each(|c| c.copy_from_slice(&v.to_le_bytes()));
        }
        let b = temp_file("cda.bin", &bin);
        let cue = format!("FILE \"{}\" BINARY\n TRACK 01 MODE1/2352\n INDEX 01 00:00:00\n TRACK 02 AUDIO\n INDEX 01 00:00:20\n TRACK 03 AUDIO\n INDEX 01 00:01:20\n", b.file_name().unwrap().to_string_lossy());
        let c = temp_file("cda.cue", cue.as_bytes());
        let mut spc = spc_with(&c);
        // 曲目の表：3 トラックとリードアウト
        let (_, d) = run(&mut spc, &[0x43, 0, 0, 0, 0, 0, 0, 0, 100, 0]);
        assert_eq!(d[..4], [0, 34, 1, 3]);
        assert_eq!(d[12..20], [0, 0x10, 2, 0, 0, 0, 0, 20]);
        assert_eq!(d[28..36], [0, 0x10, 0xAA, 0, 0, 0, 0, 170]);
        let sub = |spc: &mut Spc| run(spc, &[0x42, 0, 0x40, 1, 0, 0, 0, 0, 16, 0]).1;
        assert_eq!(sub(&mut spc)[1], 0x15);
        // トラック 2 だけを鳴らす。1 秒で終わる
        assert_eq!(run(&mut spc, &[0x48, 0, 0, 0, 2, 1, 0, 2, 1, 0]).0, 0);
        let v = listen(&mut spc, 0.5);
        assert!(v[100..].iter().all(|x| (x - 1000.0).abs() < 1.0));
        let d = sub(&mut spc);
        assert_eq!((d[1], d[6], d[7]), (0x11, 2, 1));
        let (abs, rel) = (d[11] as i32, d[15] as i32);
        assert!((abs - 57).abs() <= 1 && abs - rel == 20, "{} {}", abs, rel);
        // 一時停止して、続きから
        assert_eq!(run(&mut spc, &[0x4B, 0, 0, 0, 0, 0, 0, 0, 0, 0]).0, 0);
        assert!(listen(&mut spc, 1.0).iter().all(|x| *x == 0.0));
        assert_eq!((sub(&mut spc)[1], sub(&mut spc)[11] as i32), (0x12, abs));
        assert_eq!(run(&mut spc, &[0x4B, 0, 0, 0, 0, 0, 0, 0, 1, 0]).0, 0);
        listen(&mut spc, 0.52);
        assert_eq!((sub(&mut spc)[1], sub(&mut spc)[1]), (0x13, 0x15));
        // START STOP UNIT：回転の停止（0）・開始（1）・取り出し（2）で止まり、再開はできない。一時停止中も同じ。トレイを閉じる指示（3）と、取り出しの禁止・許可では止まらない
        for (cmd, paused, after) in [([0x1B, 0, 0, 0, 0, 0], false, 0x15), ([0x1B, 0, 0, 0, 1, 0], false, 0x15), ([0x1B, 1, 0, 0, 1, 0], true, 0x15), ([0x1B, 0, 0, 0, 2, 0], false, 0x15), ([0x1B, 0, 0, 0, 3, 0], false, 0x11), ([0x1E, 0, 0, 0, 1, 0], false, 0x11), ([0x1E, 0, 0, 0, 0, 0], true, 0x12)] {
            assert_eq!(run(&mut spc, &[0x48, 0, 0, 0, 2, 1, 0, 3, 1, 0]).0, 0);
            listen(&mut spc, 0.2);
            if paused {
                assert_eq!(run(&mut spc, &[0x4B, 0, 0, 0, 0, 0, 0, 0, 0, 0]).0, 0);
            }
            assert_eq!(run(&mut spc, &cmd).0, 0);
            assert_eq!(sub(&mut spc)[1], after, "{:02X?}", cmd);
            if after == 0x15 {
                assert!(listen(&mut spc, 0.2).iter().all(|x| *x == 0.0));
                assert_eq!(run(&mut spc, &[0x4B, 0, 0, 0, 0, 0, 0, 0, 1, 0]).0, 2);
            }
        }
        // 鳴っていないときに送っても、エラーにならず、次の再生もできる
        assert_eq!(run(&mut spc, &[0x4E, 0, 0, 0, 0, 0, 0, 0, 0, 0]).0, 0);
        assert_eq!(run(&mut spc, &[0x1B, 0, 0, 0, 1, 0]).0, 0);
        assert_eq!(sub(&mut spc)[1], 0x15);
        // MSF で、2 つのトラックにまたがって
        assert_eq!(run(&mut spc, &[0x47, 0, 0, 0, 3, 18, 0, 3, 22, 0]).0, 0);
        let v = listen(&mut spc, 4.0 / 75.0);
        assert!(v[100] == 1000.0 && v[v.len() - 100] == 2000.0);
        // 音量のページを半分にする
        let mut page = vec![0u8; 4 + 16];
        page[4..].copy_from_slice(&[0x0E, 14, 4, 0, 0, 0, 0, 0, 1, 51, 2, 0xFF, 0, 0, 0, 0]);
        assert_eq!(run_out(&mut spc, &[0x15, 0x10, 0, 0, 20, 0], &page), 0);
        assert_eq!(run(&mut spc, &[0x1A, 0, 0x0E, 0, 40, 0]).1[12..], [0x0E, 14, 4, 0, 0, 0, 0, 0, 1, 51, 2, 0xFF, 0, 0, 0, 0]);
        assert_eq!(run(&mut spc, &[0x45, 0, 0, 0, 0, 100, 0, 0, 10, 0]).0, 0);
        assert!((listen(&mut spc, 0.05)[1000] - 400.0).abs() < 1.0);
        // データを読むと止まる。音楽トラックはデータとして読めず、データのトラックは鳴らせない
        assert_eq!(run(&mut spc, &[0x28, 0, 0, 0, 0, 3, 0, 0, 1, 0]).0, 0);
        assert_eq!(sub(&mut spc)[1], 0x15);
        assert_eq!(run(&mut spc, &[0x28, 0, 0, 0, 0, 30, 0, 0, 1, 0]).0, 2);
        assert_eq!(sense(&mut spc), (0x05, 0x64));
        assert_eq!(run(&mut spc, &[0x45, 0, 0, 0, 0, 0, 0, 0, 10, 0]).0, 2);
        let _ = std::fs::remove_file(c);
        let _ = std::fs::remove_file(b);
    }

    /// 本物のイメージの各トラックを鳴らし、イメージの中の音と比べる（X68K_TEST_CDDA にイメージのパス）
    #[test]
    #[ignore]
    fn cd_audio_real_image() {
        let p = std::env::var("X68K_TEST_CDDA").expect("X68K_TEST_CDDA");
        let mut spc = spc_with(std::path::Path::new(&p));
        let cd = spc.cd_drive().unwrap();
        let m = cd.media.as_mut().unwrap();
        println!("{} トラック、{} セクタ", m.tracks.len(), m.sectors);
        for t in m.tracks.clone().iter().filter(|t| t.audio) {
            let mut raw = vec![0u8; 2352];
            let mut src = Vec::new();
            for l in 0..75 {
                assert!(matches!(m.read_audio(t.start + 750 + l, &mut raw), crate::cdrom::AudioRead::Ready));
                src.extend(raw.chunks_exact(4).map(|c| i16::from_le_bytes([c[0], c[1]]) as f64));
            }
            cd.audio.play(t.start + 750, t.start + 825);
            let out: Vec<f64> = (0..62500).map(|_| cd.audio.clock(m).0 as f64).collect();
            // 同じ時刻の元の音（1 つ分の遅れを除く）との差を、音の大きさで割る
            let (mut e, mut pw) = (0.0, 0.0);
            for (i, o) in out.iter().enumerate().skip(10).take(62000) {
                let x = (i + 1) as f64 * 441.0 / 625.0 - 2.0;
                let (k, f) = (x.max(0.0) as usize, x.max(0.0).fract());
                let want = src[k] * (1.0 - f) + src[k + 1] * f;
                e += (o - want).powi(2);
                pw += want * want;
            }
            println!("トラック {} LBA {} 大きさ {:.0} 差 {:.4}", t.no, t.start, (pw / 62000.0).sqrt(), (e / pw.max(1.0)).sqrt());
        }
    }

    #[test]
    fn cd_block_size_by_mode_select() {
        let p = temp_file("b.iso", &iso(10));
        let mut spc = spc_with(&p);
        // ブロック長を 512 バイトにする
        let mut data = vec![0u8; 12];
        data[3] = 8;
        data[10] = 2;
        assert_eq!(run_out(&mut spc, &[0x15, 0x10, 0, 0, 12, 0], &data), 0);
        let (_, d) = run(&mut spc, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(d, [0, 0, 0, 39, 0, 0, 2, 0]);
        // ブロック 5〜7 は、セクタ 1 の 512 バイト目から 1536 バイト
        let (st, d) = run(&mut spc, &[0x28, 0, 0, 0, 0, 5, 0, 0, 3, 0]);
        assert_eq!(st, 0);
        assert_eq!(d, sector_data(1)[512..]);
        // MODE SENSE にも出る
        let (_, d) = run(&mut spc, &[0x1A, 0, 0x3F, 0, 255, 0]);
        assert_eq!(d[3], 8);
        assert_eq!(d[9..12], [0, 2, 0]);
        // 使えない長さは断る
        data[10] = 3;
        assert_eq!(run_out(&mut spc, &[0x15, 0x10, 0, 0, 12, 0], &data), 2);
        // ステートに入れて戻すと、ブロック長も戻る
        let saved = spc.cd().unwrap().state();
        data[10] = 8;
        assert_eq!(run_out(&mut spc, &[0x15, 0x10, 0, 0, 12, 0], &data), 0);
        spc.cd_mut().unwrap().set_state(&saved);
        let (_, d) = run(&mut spc, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(d, [0, 0, 0, 39, 0, 0, 2, 0]);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn cd_boot_disk_looks_like_a_disk() {
        // 先頭が X68SCSI1 で、ブロック長 512 と書いてある
        let mut img = iso(8);
        img[..10].copy_from_slice(b"X68SCSI1\x02\x00");
        let p = temp_file("boot.iso", &img);
        let mut spc = spc_with(&p);
        let (_, d) = run(&mut spc, &[0x12, 0, 0, 0, 1, 0]);
        assert_eq!(d, [0x00]);
        let (_, d) = run(&mut spc, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(d, [0, 0, 0, 31, 0, 0, 2, 0]);
        let (_, d) = run(&mut spc, &[0x08, 0, 0, 2, 2, 0]);
        assert_eq!(d, img[1024..2048]);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn cd_media_change() {
        let p = temp_file("c.iso", &iso(4));
        let mut spc = Spc::new(true);
        spc.attach_cd_drive();
        // ディスクが無い
        assert_eq!(run(&mut spc, &[0x00, 0, 0, 0, 0, 0]).0, 2);
        assert_eq!(sense(&mut spc), (0x02, 0x3A));
        // 動いている最中に入れると、最初のコマンドにユニットアテンションが返る
        let media = CdMedia::open(&p.to_string_lossy()).unwrap();
        spc.cd_mut().unwrap().set_cd_media(Some(media), true);
        assert_eq!(run(&mut spc, &[0x00, 0, 0, 0, 0, 0]).0, 2);
        assert_eq!(sense(&mut spc), (0x06, 0x28));
        assert_eq!(run(&mut spc, &[0x00, 0, 0, 0, 0, 0]).0, 0);
        // 取り出す
        spc.cd_mut().unwrap().set_cd_media(None, true);
        assert_eq!(run(&mut spc, &[0x00, 0, 0, 0, 0, 0]).0, 2);
        assert_eq!(sense(&mut spc), (0x06, 0x28));
        assert_eq!(run(&mut spc, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]).0, 2);
        assert_eq!(sense(&mut spc), (0x02, 0x3A));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn cd_raw_and_cue() {
        // 2352 バイトの生のセクタ（モード 1）。同期パターン、ヘッダ 4 バイトのあとにデータ。
        let mut raw = Vec::new();
        for n in 0..6u32 {
            raw.extend_from_slice(&[0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0]);
            raw.extend_from_slice(&[0, 2, n as u8, 1]);
            raw.extend_from_slice(&sector_data(n));
            raw.extend_from_slice(&[0xEE; 288]);
        }
        let bin = temp_file("d.bin", &raw);
        let mut spc = spc_with(&bin);
        let (_, d) = run(&mut spc, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(d, [0, 0, 0, 5, 0, 0, 8, 0]);
        let (_, d) = run(&mut spc, &[0x28, 0, 0, 0, 0, 3, 0, 0, 2, 0]);
        assert_eq!(d, [sector_data(3), sector_data(4)].concat());
        // CUE シートから
        let name = bin.file_name().unwrap().to_string_lossy().to_string();
        let cue = temp_file("d.cue", format!("FILE \"{}\" BINARY\r\n  TRACK 01 MODE1/2352\r\n    INDEX 01 00:00:00\r\n", name).as_bytes());
        let mut spc = spc_with(&cue);
        let (_, d) = run(&mut spc, &[0x28, 0, 0, 0, 0, 5, 0, 0, 1, 0]);
        assert_eq!(d, sector_data(5));
        let _ = std::fs::remove_file(bin);
        let _ = std::fs::remove_file(cue);
    }

    #[test]
    fn empty_cd_drive_leaves_id_0() {
        let p = temp_file("place.iso", &iso(4));
        let mut spc = Spc::new(true);
        spc.attach_cd_drive();
        // 空なら ID 6、CD を入れたら ID 0、取り出したらまた ID 6
        spc.place_cd();
        assert_eq!(spc.cd_id(), Some(6));
        spc.cd_mut().unwrap().set_cd_media(Some(CdMedia::open(&p.to_string_lossy()).unwrap()), false);
        assert_eq!(spc.cd_id(), Some(6));
        spc.place_cd();
        assert_eq!(spc.cd_id(), Some(0));
        assert_eq!(run(&mut spc, &[0x00, 0, 0, 0, 0, 0]).0, 0);
        spc.cd_mut().unwrap().set_cd_media(None, false);
        spc.place_cd();
        assert_eq!(spc.cd_id(), Some(6));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn cd_drive_takes_id_6_when_id_0_is_used() {
        let p = temp_file("hd.hds", &vec![0u8; 4096]);
        let mut spc = Spc::new(true);
        spc.insert(0, ScsiDisk::open(&p).unwrap());
        assert_eq!(spc.attach_cd_drive(), Some(6));
        assert_eq!(spc.cd_id(), Some(6));
        // ハードディスクのほうは、今までどおりディスク装置
        let (_, d) = run(&mut spc, &[0x12, 0, 0, 0, 36, 0]);
        assert_eq!(d[0], 0x00);
        assert_eq!(&d[16..32], b"Virtual SCSI HDD");
        drop(spc);
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod undo_tests {
    use super::*;

    /// 巻き戻し用の控えを新しい順に書き戻すと、書き込む前の中身に戻る（同じ所に 2 回書いた場合も）
    #[test]
    fn writes_can_be_undone() {
        let p = std::env::temp_dir().join(format!("x68k-undo-{}.hds", std::process::id()));
        ScsiDisk::create(&p, 1).unwrap();
        let mut d = ScsiDisk::open(&p).unwrap();
        assert!(d.write(5, &[1u8; 1024]));
        let before = std::fs::read(&p).unwrap();
        d.undo = Some(Vec::new());
        assert!(d.write(6, &[2u8; 512]));
        assert!(d.write(4, &[3u8; 2048]));
        assert!(d.write(2047, &[4u8; 512]));
        // 範囲の外への書き込みは断られ、控えにも残らない
        assert!(!d.write(2047, &[4u8; 1024]));
        let log = d.undo.replace(Vec::new()).unwrap();
        assert_eq!(log.len(), 3);
        assert_ne!(std::fs::read(&p).unwrap(), before);
        for (lba, old) in log.iter().rev() {
            assert!(d.put_back(*lba, old));
        }
        assert_eq!(std::fs::read(&p).unwrap(), before);
        assert_eq!(d.undo.as_ref().unwrap().len(), 0);
        drop(d);
        let _ = std::fs::remove_file(&p);
    }
}
