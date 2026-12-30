//! SASI ハードディスク（初代 X68000 が内蔵しているインターフェース）。
//!
//! ポート（Inside X68000 p.439）:
//!   $E96001 R/W  データ。読み書きすると REQ-ACK のハンドシェイクが自動で行われる
//!   $E96003 R    状態（bit4 MSG、bit3 C/D、bit2 I/O、bit1 BSY、bit0 REQ）
//!           W    SEL を戻す
//!   $E96005 W    リセット
//!   $E96007 W    データを出して SEL を立てる（セレクション）
//!
//! イメージ（HDF）は 256 バイトのブロックを先頭から並べたもの。ドライブ番号は「コントローラの ID × 2 + ユニット番号」。
//! データ転送フェーズでは、DMA のチャンネル 1 に転送を求める。ステータスフェーズに入ると IOC の HDD 割り込みを出す。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const SASI_BLOCK: usize = 256;
/// つなげるドライブの数（コントローラ 8 台 × ユニット 2 つ）
pub const SASI_DRIVES: usize = 16;

/// SASI 用のイメージか（SCSI 用は先頭が「X68SCSI1」。SASI 用は 256 バイト × 4 の位置に領域の表「X68K」がある）
pub fn is_sasi_image(path: &Path) -> bool {
    let mut head = [0u8; 0x404];
    let n = File::open(path).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
    if n >= 8 && &head[..8] == b"X68SCSI1" {
        return false;
    }
    if n >= 0x404 && &head[0x400..0x404] == b"X68K" {
        return true;
    }
    path.extension().map(|e| e.to_string_lossy().eq_ignore_ascii_case("hdf")).unwrap_or(false)
}

pub struct SasiDisk {
    pub path: PathBuf,
    file: File,
    pub blocks: u32,
    pub read_only: bool,
    pub last_access: u64,
    /// 巻き戻し用の、書き込む前の中身の控え（ブロック番号、中身）。None なら控えない
    pub undo: Option<Vec<(u32, Vec<u8>)>>,
}

impl SasiDisk {
    pub fn open(path: &Path) -> std::io::Result<SasiDisk> {
        let (file, ro) = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(f) => (f, false),
            Err(_) => (File::open(path)?, true),
        };
        let len = file.metadata()?.len();
        Ok(SasiDisk { path: path.to_path_buf(), file, blocks: (len / SASI_BLOCK as u64).min(0x1F_FFFF) as u32, read_only: ro, last_access: 0, undo: None })
    }

    fn write(&mut self, lba: u32, data: &[u8]) -> bool {
        let at = SeekFrom::Start(lba as u64 * SASI_BLOCK as u64);
        if let Some(u) = self.undo.as_mut() {
            let mut old = vec![0u8; data.len()];
            if self.file.seek(at).is_ok() && self.file.read_exact(&mut old).is_ok() {
                u.push((lba, old));
            }
        }
        self.file.seek(at).is_ok() && self.file.write_all(data).is_ok()
    }

    /// 巻き戻しで、控えておいた中身を書き戻す
    pub(crate) fn put_back(&mut self, lba: u32, data: &[u8]) -> bool {
        let keep = self.undo.take();
        let ok = self.write(lba, data);
        self.undo = keep;
        ok
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Phase {
    #[default]
    BusFree,
    /// セレクションに応えたところ（SEL が立っているあいだ）。BSY だけが立つ。
    Selected,
    Command,
    DataIn,
    DataOut,
    Status,
    Message,
}

#[derive(Default)]
pub struct Sasi {
    pub disks: [Option<SasiDisk>; SASI_DRIVES],
    phase: Phase,
    /// 選ばれているコントローラの ID
    ctrl: usize,
    cmd: Vec<u8>,
    buf: Vec<u8>,
    pos: usize,
    status: u8,
    /// REQUEST SENSE STATUS で返す 4 バイト
    sense: [u8; 4],
    /// データを受け取り終えたら書き込む先（ドライブ、ブロック番号）
    write_to: Option<(usize, u32)>,
    /// IOC の HDD 割り込み
    pub irq: bool,
    pub trace: bool,
    /// ポートの読み書きも 1 つずつ記録する
    pub trace_io: bool,
    pub log: Vec<String>,
}

impl Sasi {
    pub fn present(&self) -> bool {
        self.disks.iter().any(|d| d.is_some())
    }

    pub fn count(&self) -> usize {
        self.disks.iter().filter(|d| d.is_some()).count()
    }

    pub fn insert(&mut self, drive: usize, disk: SasiDisk) {
        if drive < SASI_DRIVES {
            self.disks[drive] = Some(disk);
        }
    }

    /// コマンドのやり取りをしていないか
    pub fn idle(&self) -> bool {
        self.phase == Phase::BusFree && !self.irq
    }

    pub fn reset(&mut self) {
        self.phase = Phase::BusFree;
        self.cmd.clear();
        self.buf.clear();
        self.pos = 0;
        self.write_to = None;
        self.irq = false;
    }

    /// DMA のチャンネル 1 に転送を求めているか。
    /// 要求は REQ が立つと出るので、データ転送フェーズだけでなくコマンドフェーズでも出る
    /// （Inside X68000 p.439。OS-9 のドライバはコマンドの 6 バイトも DMA で送る）。
    pub fn drq(&self) -> bool {
        matches!(self.phase, Phase::Command | Phase::DataIn | Phase::DataOut)
    }

    fn in_data(&self) -> bool {
        matches!(self.phase, Phase::DataIn | Phase::DataOut)
    }

    /// いちばん最近のアクセスの時刻（アクセスランプ用）
    pub fn last_access(&self) -> u64 {
        self.disks.iter().flatten().map(|d| d.last_access).max().unwrap_or(0)
    }

    pub fn read(&mut self, a: u32, now: u64) -> u8 {
        let data_phase = self.in_data();
        let v = self.read_inner(a, now);
        if self.trace_io && !data_phase {
            self.note(format!("SASI r {}={:02X}", a & 7, v));
        }
        v
    }

    /// 記録に 1 行足す。同じ行の繰り返しは 1 行にまとめる。
    fn note(&mut self, l: String) {
        if self.log.len() >= 4000 {
            return;
        }
        if self.log.last().map(|x| x.starts_with(&l)).unwrap_or(false) {
            let last = self.log.last_mut().unwrap();
            if !last.ends_with('*') {
                last.push('*');
            }
        } else {
            self.log.push(l);
        }
    }

    fn read_inner(&mut self, a: u32, _now: u64) -> u8 {
        match a & 7 {
            1 => {
                let v = match self.phase {
                    Phase::DataIn => {
                        let v = self.buf.get(self.pos).copied().unwrap_or(0);
                        self.pos += 1;
                        if self.pos >= self.buf.len() {
                            self.to_status();
                        }
                        v
                    }
                    Phase::Status => {
                        self.irq = false;
                        self.phase = Phase::Message;
                        self.status
                    }
                    Phase::Message => {
                        // メッセージを渡し終えると、バスを放す
                        self.phase = Phase::BusFree;
                        0
                    }
                    _ => 0,
                };
                v
            }
            3 => match self.phase {
                Phase::BusFree => 0x00,
                Phase::Selected => 0x02,
                Phase::Command => 0x0B,
                Phase::DataIn => 0x07,
                Phase::DataOut => 0x03,
                Phase::Status => 0x0F,
                Phase::Message => 0x1F,
            },
            _ => 0xFF,
        }
    }

    pub fn write(&mut self, a: u32, v: u8, now: u64) {
        if self.trace_io && !self.in_data() {
            self.note(format!("SASI w {}={:02X}", a & 7, v));
        }
        match a & 7 {
            1 => match self.phase {
                Phase::Command => {
                    self.cmd.push(v);
                    // クラス 1（$20〜$3F）は 10 バイト、ほかは 6 バイト
                    let need = if (0x20..0x40).contains(&self.cmd[0]) { 10 } else { 6 };
                    if self.cmd.len() >= need {
                        self.execute(now);
                    }
                }
                Phase::DataOut => {
                    if self.pos < self.buf.len() {
                        self.buf[self.pos] = v;
                    }
                    self.pos += 1;
                    if self.pos >= self.buf.len() {
                        self.finish_out(now);
                    }
                }
                _ => {}
            },
            3 => {
                // SEL を戻す。ここからコマンドフェーズで、REQ が立つ（Inside X68000 p.437 の図 4）。
                // OS-9 のドライバは、SEL を戻すまでは状態が BSY だけ（$02）であることを待つ。
                if self.phase == Phase::Selected {
                    self.phase = Phase::Command;
                }
            }
            5 => self.reset(),
            7 => {
                // セレクション。データのビットがコントローラの ID。つながっていなければ BSY は立たない。
                if self.phase == Phase::BusFree && v != 0 {
                    let id = v.trailing_zeros() as usize;
                    if self.disks[id * 2].is_some() || self.disks[id * 2 + 1].is_some() {
                        self.ctrl = id;
                        self.cmd.clear();
                        self.phase = Phase::Selected;
                        if self.trace && self.log.len() < 4000 {
                            self.log.push(format!("SASI select id={}", id));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn to_status(&mut self) {
        self.phase = Phase::Status;
        self.irq = true;
    }

    fn good(&mut self, lun: usize) {
        self.status = (lun as u8) << 5;
        self.to_status();
    }

    fn error(&mut self, lun: usize, code: u8, lba: u32) {
        self.sense = [code, ((lun as u8) << 5) | ((lba >> 16) & 0x1F) as u8, (lba >> 8) as u8, lba as u8];
        self.status = ((lun as u8) << 5) | 0x02;
        self.to_status();
    }

    fn execute(&mut self, now: u64) {
        let c = self.cmd.clone();
        let lun = (c[1] >> 5) as usize;
        let drive = self.ctrl * 2 + lun;
        if self.trace && self.log.len() < 4000 {
            self.log.push(format!("SASI id{} cmd {:02X?}", self.ctrl, c));
        }
        self.write_to = None;
        if c[0] == 0x03 {
            // エラーの内容の引き取り。渡したら消える。
            self.buf = self.sense.to_vec();
            self.sense = [0, (lun as u8) << 5, 0, 0];
            self.pos = 0;
            self.status = (lun as u8) << 5;
            self.phase = Phase::DataIn;
            return;
        }
        let blocks = match (lun < 2).then(|| self.disks[drive].as_mut()).flatten() {
            Some(d) => {
                d.last_access = now;
                d.blocks
            }
            None => {
                // つながっていないユニット
                self.error(lun, 0x04, 0);
                return;
            }
        };
        let lba = (((c[1] & 0x1F) as u32) << 16) | ((c[2] as u32) << 8) | c[3] as u32;
        let count = if c[4] == 0 { 256 } else { c[4] as u32 };
        match c[0] {
            // TEST DRIVE READY、RECALIBRATE、FORMAT 系
            0x00 | 0x01 | 0x04 | 0x06 | 0x07 => self.good(lun),
            0x08 => {
                if lba + count > blocks {
                    self.error(lun, 0xA1, lba);
                    return;
                }
                let mut buf = vec![0u8; count as usize * SASI_BLOCK];
                let d = self.disks[drive].as_mut().unwrap();
                let ok = d.file.seek(SeekFrom::Start(lba as u64 * SASI_BLOCK as u64)).is_ok() && d.file.read_exact(&mut buf).is_ok();
                if !ok {
                    self.error(lun, 0x91, lba);
                    return;
                }
                self.buf = buf;
                self.pos = 0;
                self.status = (lun as u8) << 5;
                self.phase = Phase::DataIn;
            }
            0x0A => {
                if lba + count > blocks {
                    self.error(lun, 0xA1, lba);
                    return;
                }
                if self.disks[drive].as_ref().unwrap().read_only {
                    self.error(lun, 0x03, lba);
                    return;
                }
                self.buf = vec![0u8; count as usize * SASI_BLOCK];
                self.pos = 0;
                self.write_to = Some((drive, lba));
                self.status = (lun as u8) << 5;
                self.phase = Phase::DataOut;
            }
            0x0B => {
                if lba >= blocks {
                    self.error(lun, 0xA1, lba);
                } else {
                    self.good(lun);
                }
            }
            // ドライブの形（シリンダ数など）の設定。データを受け取るだけ。
            0x0E | 0xC2 => {
                self.buf = vec![0u8; if c[0] == 0x0E { 4 } else { 10 }];
                self.pos = 0;
                self.status = (lun as u8) << 5;
                self.phase = Phase::DataOut;
            }
            _ => self.error(lun, 0x20, 0),
        }
    }

    fn finish_out(&mut self, now: u64) {
        let lun = (self.status >> 5) as usize;
        if let Some((drive, lba)) = self.write_to.take() {
            let buf = std::mem::take(&mut self.buf);
            let ok = match self.disks[drive].as_mut() {
                Some(d) => {
                    d.last_access = now;
                    d.write(lba, &buf)
                }
                None => false,
            };
            if !ok {
                self.error(lun, 0x03, lba);
                return;
            }
        }
        self.to_status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(name: &str, blocks: usize) -> SasiDisk {
        let dir = std::env::var("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
        let p = dir.join(name);
        let mut data = vec![0u8; blocks * SASI_BLOCK];
        for (i, b) in data.chunks_mut(SASI_BLOCK).enumerate() {
            b.fill(i as u8);
        }
        std::fs::write(&p, data).unwrap();
        SasiDisk::open(&p).unwrap()
    }

    fn command(s: &mut Sasi, c: [u8; 6]) {
        s.write(7, 0x01, 0);
        assert_eq!(s.read(3, 0), 0x02);
        s.write(3, 0, 0);
        assert_eq!(s.read(3, 0), 0x0B);
        for b in c {
            s.write(1, b, 0);
        }
    }

    fn finish(s: &mut Sasi) -> u8 {
        assert_eq!(s.read(3, 0), 0x0F);
        assert!(s.irq);
        let st = s.read(1, 0);
        assert_eq!(s.read(3, 0), 0x1F);
        s.read(1, 0);
        assert_eq!(s.read(3, 0), 0x00);
        st
    }

    #[test]
    fn read_write_and_sense() {
        let mut s = Sasi::default();
        // だれもいない ID は応えない
        s.write(7, 0x01, 0);
        assert_eq!(s.read(3, 0), 0x00);
        s.insert(0, disk("sasi_test.hdf", 64));
        command(&mut s, [0, 0, 0, 0, 0, 0]);
        assert_eq!(finish(&mut s), 0);
        // 読む
        command(&mut s, [8, 0, 0, 5, 2, 0]);
        assert_eq!(s.read(3, 0), 0x07);
        assert!(s.drq());
        let got: Vec<u8> = (0..512).map(|_| s.read(1, 0)).collect();
        assert!(got[..256].iter().all(|&b| b == 5) && got[256..].iter().all(|&b| b == 6));
        assert_eq!(finish(&mut s), 0);
        // 書いて読み直す
        command(&mut s, [0x0A, 0, 0, 9, 1, 0]);
        assert_eq!(s.read(3, 0), 0x03);
        for i in 0..256 {
            s.write(1, i as u8, 0);
        }
        assert_eq!(finish(&mut s), 0);
        command(&mut s, [8, 0, 0, 9, 1, 0]);
        let got: Vec<u8> = (0..256).map(|_| s.read(1, 0)).collect();
        assert!(got.iter().enumerate().all(|(i, &b)| b == i as u8));
        assert_eq!(finish(&mut s), 0);
        // 範囲の外はエラーになり、内容を引き取れる
        command(&mut s, [8, 0, 0, 64, 1, 0]);
        assert_eq!(finish(&mut s), 2);
        command(&mut s, [3, 0, 0, 0, 0, 0]);
        let sense: Vec<u8> = (0..4).map(|_| s.read(1, 0)).collect();
        assert_eq!(sense, vec![0xA1, 0, 0, 64]);
        assert_eq!(finish(&mut s), 0);
        // つながっていないユニット
        command(&mut s, [0, 0x20, 0, 0, 0, 0]);
        assert_eq!(finish(&mut s), 0x22);
    }
}
