//! CD-ROM の中身。次の 3 通りを読める。
//!
//! - ISO イメージ（1 セクタ 2048 バイト）
//! - 生のイメージ（1 セクタ 2352 バイト。BIN、CUE シートが指すファイル、CloneCD の IMG）
//!   CloneCD は CCD を指定しても、同じ名前の IMG を開く（SUB は使わない）
//! - 実ドライブ（"E:" のように指定する。Windows が ISO をマウントした仮想ドライブも同じ）
//!
//! 音楽トラックは、CUE・CCD・実ドライブの曲目の表から場所を調べて、1 セクタ 2352 バイトの音として読む（[`CdMedia::read_audio`]）。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

/// CD-ROM の 1 セクタのデータのバイト数
pub const SECTOR: usize = 2048;

/// 生のセクタ（音楽トラックはこの全部が音）のバイト数
pub const RAW_SECTOR: usize = 2352;

/// 曲目の表の 1 行
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Track {
    pub no: u8,
    /// 始まり（INDEX 01）
    pub start: u32,
    pub audio: bool,
}

/// イメージの中の、続いた 1 区切り
struct Segment {
    lba: u32,
    len: u32,
    file: usize,
    off: u64,
    raw: usize,
    skip: usize,
    audio: bool,
    /// 音の上位・下位のバイトが逆（CUE の MOTOROLA）
    swap: bool,
}

pub enum AudioRead {
    Ready,
    /// まだ読めていない（実ドライブ）
    Wait,
    Fail,
}

pub struct CdMedia {
    /// 指定されたもの。イメージのパスか、"E:" の形のドライブ名。
    pub spec: String,
    files: Vec<File>,
    segs: Vec<Segment>,
    /// 曲目の表（データのトラックも入る）
    pub tracks: Vec<Track>,
    /// ディスク全体のセクタの数（リードアウトの位置）
    pub sectors: u32,
    /// 実ドライブか
    pub physical: bool,
    /// 実ドライブの音楽トラックを先読みする係
    reader: Option<DriveReader>,
}

/// "E:" や "e:\" をドライブ文字にする。イメージのパスなら None。
pub fn drive_letter(spec: &str) -> Option<char> {
    let s = spec.trim().trim_end_matches(['\\', '/']);
    let b = s.as_bytes();
    if b.len() == 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        Some(b[0].to_ascii_uppercase() as char)
    } else {
        None
    }
}

/// 画面に出す短い名前（ファイル名か "E:"）
pub fn display_name(spec: &str) -> String {
    match drive_letter(spec) {
        Some(c) => format!("ドライブ {}:", c),
        None => Path::new(spec).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| spec.to_string()),
    }
}

impl CdMedia {
    pub fn open(spec: &str) -> Result<CdMedia, String> {
        match drive_letter(spec) {
            Some(c) => Self::open_drive(c),
            None => Self::open_image(Path::new(spec)),
        }
    }

    fn open_drive(letter: char) -> Result<CdMedia, String> {
        let name = format!("{}:", letter);
        if !list_drives().contains(&name) {
            return Err(format!("{} は CD-ROM ドライブではありません", name));
        }
        let mut file = File::open(format!(r"\\.\{}", name)).map_err(|e| format!("ドライブ {} を開けません（{}）", name, e))?;
        // 大きさは、まずドライブに聞く。だめなら ISO 9660 のボリューム記述子から取る。
        let mut bytes = device_length(&file).unwrap_or(0);
        let mut pvd = [0u8; SECTOR];
        let readable = file.seek(SeekFrom::Start(16 * SECTOR as u64)).is_ok() && file.read_exact(&mut pvd).is_ok();
        let toc = drive_toc(&file);
        if !readable && !toc.as_ref().is_some_and(|(t, _)| t.iter().any(|t| t.audio)) {
            return Err(format!("ドライブ {} のディスクを読めません（ディスクが入っていないかもしれません）", name));
        }
        if bytes == 0 && &pvd[1..6] == b"CD001" {
            bytes = u32::from_le_bytes([pvd[80], pvd[81], pvd[82], pvd[83]]) as u64 * SECTOR as u64;
        }
        let mut sectors = (bytes / SECTOR as u64).min(u32::MAX as u64) as u32;
        let mut tracks = vec![Track { no: 1, start: 0, audio: false }];
        let mut reader = None;
        if let Some((t, end)) = toc {
            // 音楽トラックがあるときだけ、曲目の表を使う（ISO をマウントした仮想ドライブなどは、いままでどおり）
            if t.iter().any(|t| t.audio) {
                sectors = end;
                tracks = t;
                reader = Some(DriveReader::new(&name));
            }
        }
        if sectors == 0 {
            return Err(format!("ドライブ {} のディスクの大きさが分かりません", name));
        }
        let segs = track_segments(&tracks, sectors, |_| (0, SECTOR, 0));
        Ok(CdMedia { spec: name, files: vec![file], segs, tracks, sectors, physical: true, reader })
    }

    fn open_image(path: &Path) -> Result<CdMedia, String> {
        let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if ext == "cue" {
            return Self::open_cue(path);
        }
        // CloneCD: 中身は同じ名前の IMG（2352 バイトの生のセクタ）
        let data_path = if ext == "ccd" {
            match sibling(path, "img") {
                Some(p) => p,
                None => return Err(format!("{}: 同じ名前の IMG ファイルが見つかりません", path.display())),
            }
        } else {
            path.to_path_buf()
        };
        // BIN だけを選んだときも、同じ名前の CUE がその BIN を指していれば、曲目の表として使う
        if ext == "bin" {
            if let Some(mut m) = sibling(path, "cue").filter(|c| cue_points_to(c, path)).and_then(|c| Self::open_cue(&c).ok()) {
                m.spec = path.to_string_lossy().into_owned();
                return Ok(m);
            }
        }
        let mut file = File::open(&data_path).map_err(|e| format!("{}: {}", data_path.display(), e))?;
        let len = file.metadata().map_err(|e| format!("{}: {}", data_path.display(), e))?.len();
        let ccd = match ext.as_str() {
            "ccd" => Some(path.to_path_buf()),
            "img" => sibling(path, "ccd"),
            _ => None,
        };
        let toc = ccd.and_then(|p| std::fs::read(p).ok()).and_then(|t| parse_ccd(&String::from_utf8_lossy(&t)));
        // 先頭が同期パターンなら、2352 バイトの生のセクタ。モード 1 なら 16、モード 2 なら 24 バイト目からデータ。
        let mut head = [0u8; 16];
        let got = file.read(&mut head).unwrap_or(0);
        const SYNC: [u8; 12] = [0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0];
        let (raw, skip) = if got == 16 && head[..12] == SYNC {
            (RAW_SECTOR, if head[15] == 2 { 24 } else { 16 })
        } else if toc.as_ref().is_some_and(|t| t.first().is_some_and(|t| t.audio)) {
            (RAW_SECTOR, 0)
        } else {
            (SECTOR, 0)
        };
        let sectors = (len / raw as u64).min(u32::MAX as u64) as u32;
        if sectors == 0 {
            return Err(format!("{}: CD-ROM のイメージとしては小さすぎます", data_path.display()));
        }
        let tracks = match toc {
            Some(t) if raw == RAW_SECTOR && t.iter().all(|t| t.start < sectors) => t,
            _ => vec![Track { no: 1, start: 0, audio: false }],
        };
        let segs = track_segments(&tracks, sectors, |t| (t.start as u64 * raw as u64, raw, skip));
        Ok(CdMedia { spec: path.to_string_lossy().into_owned(), files: vec![file], segs, tracks, sectors, physical: false, reader: None })
    }

    fn open_cue(path: &Path) -> Result<CdMedia, String> {
        let text = std::fs::read(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let cue = parse_cue(&decode_text(&text), path)?;
        let mut files = Vec::new();
        let mut spans = Vec::new(); // 中身の始まりと長さ
        for (p, _) in &cue.files {
            let mut f = File::open(p).map_err(|e| format!("{}: {}", p.display(), e))?;
            let len = f.metadata().map_err(|e| format!("{}: {}", p.display(), e))?.len();
            let mut head = [0u8; 4];
            let wave = f.read_exact(&mut head).is_ok() && &head == b"RIFF";
            spans.push(if wave { wave_data(&mut f).ok_or_else(|| format!("{}: 44.1kHz・16 ビット・ステレオの WAV だけ使えます", p.display()))? } else { (0, len) });
            files.push(f);
        }
        let (mut segs, mut tracks) = (Vec::new(), Vec::new());
        let mut lba = 0u32;
        let mut off = 0u64;
        for (i, t) in cue.tracks.iter().enumerate() {
            let first = t.index0.unwrap_or(t.index1).min(t.index1);
            match i.checked_sub(1).map(|p| &cue.tracks[p]).filter(|p| p.file == t.file) {
                Some(p) => off += first.saturating_sub(p.index0.unwrap_or(p.index1).min(p.index1)) as u64 * p.raw as u64,
                None => off = first as u64 * t.raw as u64,
            }
            let (base, size) = spans[t.file];
            let len = match cue.tracks.get(i + 1).filter(|n| n.file == t.file) {
                Some(n) => n.index0.unwrap_or(n.index1).min(n.index1).saturating_sub(first),
                None => (size.saturating_sub(off) / t.raw as u64) as u32,
            };
            lba += t.pregap;
            tracks.push(Track { no: t.no, start: lba + (t.index1 - first), audio: t.audio });
            segs.push(Segment { lba, len, file: t.file, off: base + off, raw: t.raw, skip: t.skip, audio: t.audio, swap: cue.files[t.file].1 });
            lba += len;
        }
        if lba == 0 {
            return Err(format!("{}: CD-ROM のイメージとしては小さすぎます", path.display()));
        }
        Ok(CdMedia { spec: path.to_string_lossy().into_owned(), files, segs, tracks, sectors: lba, physical: false, reader: None })
    }

    fn segment(&self, sector: u32) -> Option<&Segment> {
        self.segs.iter().find(|s| sector >= s.lba && sector - s.lba < s.len)
    }

    /// `sector` が音楽トラックの中か
    pub fn is_audio(&self, sector: u32) -> bool {
        self.segment(sector).is_some_and(|s| s.audio)
    }

    /// 鳴らし始められる場所か（音楽トラックか、ファイルに入っていない無音の部分）
    pub fn segment_missing_or_audio(&self, sector: u32) -> bool {
        self.segment(sector).is_none_or(|s| s.audio)
    }

    /// `sector` のあるトラック
    pub fn track_at(&self, sector: u32) -> Option<&Track> {
        self.tracks.iter().rev().find(|t| t.start <= sector).or(self.tracks.first())
    }

    /// `sector` から `count` セクタ分を `out`（count × 2048 バイト）へ読む
    pub fn read(&mut self, sector: u32, count: u32, out: &mut [u8]) -> bool {
        if sector as u64 + count as u64 > self.sectors as u64 || out.len() != count as usize * SECTOR {
            return false;
        }
        let (mut at, mut out) = (sector, out);
        while !out.is_empty() {
            let Some(s) = self.segment(at).filter(|s| !s.audio) else {
                return false;
            };
            let n = (s.len - (at - s.lba)).min((out.len() / SECTOR) as u32);
            let (file, raw, pos) = (s.file, s.raw, s.off + (at - s.lba) as u64 * s.raw as u64 + s.skip as u64);
            let (chunk, rest) = out.split_at_mut(n as usize * SECTOR);
            let f = &mut self.files[file];
            if raw == SECTOR {
                if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(chunk).is_err() {
                    return false;
                }
            } else {
                for (i, c) in chunk.chunks_exact_mut(SECTOR).enumerate() {
                    if f.seek(SeekFrom::Start(pos + i as u64 * raw as u64)).is_err() || f.read_exact(c).is_err() {
                        return false;
                    }
                }
            }
            at += n;
            out = rest;
        }
        true
    }

    /// 音楽トラックの 1 セクタ（2352 バイト、44.1kHz・16 ビット・ステレオ、下位バイトが先）を読む
    pub fn read_audio(&mut self, sector: u32, out: &mut [u8]) -> AudioRead {
        let Some(s) = self.segment(sector) else {
            // CUE の PREGAP（ファイルに入っていない無音）
            out.fill(0);
            return if sector < self.sectors { AudioRead::Ready } else { AudioRead::Fail };
        };
        if !s.audio {
            return AudioRead::Fail;
        }
        if let Some(r) = &self.reader {
            return r.get(sector, self.sectors, out);
        }
        let (file, pos, swap) = (s.file, s.off + (sector - s.lba) as u64 * s.raw as u64, s.swap);
        let f = &mut self.files[file];
        if f.seek(SeekFrom::Start(pos)).is_err() || f.read_exact(out).is_err() {
            return AudioRead::Fail;
        }
        if swap {
            out.chunks_exact_mut(2).for_each(|c| c.swap(0, 1));
        }
        AudioRead::Ready
    }
}

/// 続いた 1 つの入れ物を、曲目の表のとおりに区切る。`place` はトラックの（ファイルの中の位置、1 セクタのバイト数、データの始まり）
fn track_segments(tracks: &[Track], sectors: u32, place: impl Fn(&Track) -> (u64, usize, usize)) -> Vec<Segment> {
    tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            // 先頭のトラックの手前（隠れた部分）も、先頭のトラックに入れる
            let t = if i == 0 { Track { start: 0, ..*t } } else { *t };
            let end = tracks.get(i + 1).map(|n| n.start).unwrap_or(sectors);
            let (off, raw, skip) = place(&t);
            let off = if raw == SECTOR { t.start as u64 * SECTOR as u64 } else { off };
            Segment { lba: t.start, len: end.saturating_sub(t.start), file: 0, off, raw, skip, audio: t.audio, swap: false }
        })
        .collect()
}

fn sibling(path: &Path, ext: &str) -> Option<PathBuf> {
    [ext.to_string(), ext.to_ascii_uppercase()].iter().map(|e| path.with_extension(e)).find(|p| p.is_file())
}

/// CUE シートの文字。UTF-8 でなければシフト JIS とみなす
fn decode_text(b: &[u8]) -> String {
    let b = b.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(b);
    match std::str::from_utf8(b) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_sjis(b),
    }
}

fn encoding_sjis(b: &[u8]) -> String {
    #[link(name = "kernel32")]
    extern "system" {
        fn MultiByteToWideChar(cp: u32, flags: u32, src: *const u8, len: i32, dst: *mut u16, cap: i32) -> i32;
    }
    let mut w = vec![0u16; b.len() + 1];
    let n = unsafe { MultiByteToWideChar(932, 0, b.as_ptr(), b.len() as i32, w.as_mut_ptr(), w.len() as i32) };
    String::from_utf16_lossy(&w[..n.max(0) as usize])
}

/// WAV の音の部分（始まり、長さ）
fn wave_data(f: &mut File) -> Option<(u64, u64)> {
    let mut at = 12u64;
    let mut ok = false;
    loop {
        let mut h = [0u8; 8];
        f.seek(SeekFrom::Start(at)).ok()?;
        f.read_exact(&mut h).ok()?;
        let n = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as u64;
        if &h[..4] == b"fmt " {
            let mut d = [0u8; 16];
            f.read_exact(&mut d).ok()?;
            ok = d[2] == 2 && u32::from_le_bytes([d[4], d[5], d[6], d[7]]) == 44100 && d[14] == 16;
        } else if &h[..4] == b"data" {
            return ok.then_some((at + 8, n));
        }
        at += 8 + n + (n & 1);
    }
}

struct CueTrack {
    no: u8,
    audio: bool,
    raw: usize,
    skip: usize,
    file: usize,
    index0: Option<u32>,
    index1: u32,
    pregap: u32,
}

struct Cue {
    /// ファイルと、音のバイトの並びが逆か
    files: Vec<(PathBuf, bool)>,
    tracks: Vec<CueTrack>,
}

/// "分:秒:フレーム" をセクタの数にする
fn msf(s: &str) -> Option<u32> {
    let v: Vec<u32> = s.split(':').map(|x| x.trim().parse().ok()).collect::<Option<_>>()?;
    (v.len() == 3).then(|| (v[0] * 60 + v[1]) * 75 + v[2])
}

fn parse_cue(text: &str, path: &Path) -> Result<Cue, String> {
    let mut cue = Cue { files: Vec::new(), tracks: Vec::new() };
    for line in text.lines() {
        let line = line.trim();
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.first().map(|w| w.to_ascii_uppercase()).as_deref() {
            Some("FILE") => {
                // FILE "名前" BINARY。名前に空白があるので、引用符で取り出す。
                let rest = line[4..].trim();
                let name = match rest.strip_prefix('"') {
                    Some(r) => r.split('"').next().unwrap_or(""),
                    None => words.get(1).copied().unwrap_or(""),
                };
                let p = PathBuf::from(name);
                let p = if p.is_absolute() { p } else { path.parent().unwrap_or(Path::new(".")).join(p) };
                cue.files.push((p, words.last().is_some_and(|w| w.eq_ignore_ascii_case("MOTOROLA"))));
            }
            Some("TRACK") => {
                let mode = words.get(2).map(|m| m.to_ascii_uppercase()).unwrap_or_default();
                let (raw, skip, audio) = match mode.as_str() {
                    "MODE1/2048" | "MODE2/2048" => (SECTOR, 0, false),
                    "MODE1/2352" => (RAW_SECTOR, 16, false),
                    "MODE2/2352" => (RAW_SECTOR, 24, false),
                    "MODE2/2336" => (2336, 8, false),
                    "AUDIO" => (RAW_SECTOR, 0, true),
                    _ => return Err(format!("{}: 使えない形のトラックがあります（{}）", path.display(), mode)),
                };
                if cue.files.is_empty() {
                    return Err(format!("{}: FILE の行がありません", path.display()));
                }
                let no = words.get(1).and_then(|n| n.parse().ok()).unwrap_or(cue.tracks.len() as u8 + 1);
                cue.tracks.push(CueTrack { no, audio, raw, skip, file: cue.files.len() - 1, index0: None, index1: 0, pregap: 0 });
            }
            Some("INDEX") => {
                if let (Some(t), Some(at)) = (cue.tracks.last_mut(), words.get(2).and_then(|w| msf(w))) {
                    // INDEX 00 と 01 のあいだで FILE が変わる書き方では、01 のあるファイルを使う
                    let cur = cue.files.len() - 1;
                    match words[1].parse::<u32>() {
                        Ok(0) => (t.index0, t.file) = (Some(at), cur),
                        Ok(1) => {
                            if t.file != cur {
                                (t.index0, t.file) = (None, cur);
                            }
                            t.index1 = at;
                        }
                        _ => {}
                    }
                }
            }
            Some("PREGAP") => {
                if let (Some(t), Some(n)) = (cue.tracks.last_mut(), words.get(1).and_then(|w| msf(w))) {
                    t.pregap = n;
                }
            }
            _ => {}
        }
    }
    if cue.tracks.is_empty() {
        return Err(format!("{}: トラックの記述がありません", path.display()));
    }
    Ok(cue)
}

/// CUE シートの最初のファイルが `bin` か
fn cue_points_to(cue: &Path, bin: &Path) -> bool {
    let Ok(t) = std::fs::read(cue) else {
        return false;
    };
    let same = |a: &Path| a.file_name().zip(bin.file_name()).is_some_and(|(a, b)| a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase());
    parse_cue(&decode_text(&t), cue).is_ok_and(|c| same(&c.files[0].0))
}

/// CloneCD の CCD から曲目の表を取り出す
fn parse_ccd(text: &str) -> Option<Vec<Track>> {
    let num = |v: &str| -> Option<i64> {
        let v = v.trim();
        match v.strip_prefix("0x").or(v.strip_prefix("0X")) {
            Some(h) => i64::from_str_radix(h, 16).ok(),
            None => v.parse().ok(),
        }
    };
    let mut out: Vec<Track> = Vec::new();
    let (mut point, mut control) = (0i64, 0i64);
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            (point, control) = (0, 0);
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let Some(v) = num(v) else {
            continue;
        };
        match k.trim().to_ascii_lowercase().as_str() {
            "point" => point = v,
            "control" => control = v,
            "plba" if (1..=99).contains(&point) => out.push(Track { no: point as u8, start: v.max(0) as u32, audio: control & 4 == 0 }),
            _ => {}
        }
    }
    out.sort_by_key(|t| t.no);
    (!out.is_empty() && out.windows(2).all(|w| w[0].start < w[1].start)).then_some(out)
}

// ---- Windows のドライブ ----

#[link(name = "kernel32")]
extern "system" {
    fn GetLogicalDrives() -> u32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn DeviceIoControl(
        device: *mut std::ffi::c_void,
        code: u32,
        in_buf: *const std::ffi::c_void,
        in_size: u32,
        out_buf: *mut std::ffi::c_void,
        out_size: u32,
        returned: *mut u32,
        overlapped: *mut std::ffi::c_void,
    ) -> i32;
}

const DRIVE_CDROM: u32 = 5;
const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;

/// この PC の CD-ROM ドライブ（"E:" の形）。ISO をマウントした仮想ドライブも入る。
pub fn list_drives() -> Vec<String> {
    let mask = unsafe { GetLogicalDrives() };
    let mut v = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root: Vec<u16> = format!("{}:\\", letter).encode_utf16().chain(std::iter::once(0)).collect();
        if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_CDROM {
            v.push(format!("{}:", letter));
        }
    }
    v
}

/// 開いたドライブの大きさ（バイト）
fn device_length(file: &File) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    let mut len: i64 = 0;
    let mut ret: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as *mut std::ffi::c_void,
            IOCTL_DISK_GET_LENGTH_INFO,
            std::ptr::null(),
            0,
            &mut len as *mut i64 as *mut std::ffi::c_void,
            std::mem::size_of::<i64>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 && len > 0 {
        Some(len as u64)
    } else {
        None
    }
}

/// 実ドライブの曲目の表と、リードアウトの位置
fn drive_toc(file: &File) -> Option<(Vec<Track>, u32)> {
    use std::os::windows::io::AsRawHandle;
    const IOCTL_CDROM_READ_TOC: u32 = 0x0002_4000;
    let mut b = [0u8; 4 + 100 * 8];
    let mut ret = 0u32;
    let ok = unsafe { DeviceIoControl(file.as_raw_handle() as *mut _, IOCTL_CDROM_READ_TOC, std::ptr::null(), 0, b.as_mut_ptr() as *mut _, b.len() as u32, &mut ret, std::ptr::null_mut()) };
    if ok == 0 || ret < 12 {
        return None;
    }
    let n = ((u16::from_be_bytes([b[0], b[1]]) as usize + 2).min(ret as usize)).saturating_sub(4) / 8;
    let (mut tracks, mut end) = (Vec::new(), None);
    for e in b[4..].chunks_exact(8).take(n) {
        let lba = ((e[5] as u32 * 60 + e[6] as u32) * 75 + e[7] as u32).saturating_sub(150);
        match e[2] {
            0xAA => end = Some(lba),
            no => tracks.push(Track { no, start: lba, audio: e[1] & 4 == 0 }),
        }
    }
    Some((tracks, end?)).filter(|(t, e)| !t.is_empty() && *e > 0)
}

/// 実ドライブの音楽トラックを、別のスレッドで先に読んでおく
struct DriveReader {
    shared: Arc<(Mutex<ReaderState>, Condvar)>,
}

#[derive(Default)]
struct ReaderState {
    want: Option<u32>,
    limit: u32,
    /// 読めたセクタ。空なら、読めなかった印
    have: std::collections::BTreeMap<u32, Vec<u8>>,
    stop: bool,
}

/// 先に読んでおく量（2 秒分）と、読み終わったあとも残す量（巻き戻しですぐ戻れるように）
const AHEAD: u32 = 150;
const BEHIND: u32 = 75;

impl DriveReader {
    fn new(name: &str) -> DriveReader {
        let shared: Arc<(Mutex<ReaderState>, Condvar)> = Default::default();
        let (sh, dev) = (shared.clone(), format!(r"\\.\{}", name));
        std::thread::spawn(move || {
            let Ok(file) = File::open(dev) else {
                return;
            };
            loop {
                let at = {
                    let mut s = sh.0.lock().unwrap();
                    loop {
                        if s.stop {
                            return;
                        }
                        let next = s.want.and_then(|w| (w..(w + AHEAD).min(s.limit)).find(|l| !s.have.contains_key(l)));
                        match next {
                            Some(l) => break l,
                            None => s = sh.1.wait(s).unwrap(),
                        }
                    }
                };
                let limit = sh.0.lock().unwrap().limit;
                let n = 16.min(limit - at);
                let mut buf = vec![0u8; n as usize * RAW_SECTOR];
                let ok = raw_read(&file, at, n, &mut buf);
                let mut s = sh.0.lock().unwrap();
                if ok {
                    for (i, c) in buf.chunks_exact(RAW_SECTOR).enumerate() {
                        s.have.insert(at + i as u32, c.to_vec());
                    }
                } else {
                    // まとめて読めないときは、1 つだけ試す
                    let one = raw_read(&file, at, 1, &mut buf[..RAW_SECTOR]);
                    s.have.insert(at, if one { buf[..RAW_SECTOR].to_vec() } else { Vec::new() });
                }
            }
        });
        DriveReader { shared }
    }

    fn get(&self, sector: u32, limit: u32, out: &mut [u8]) -> AudioRead {
        let mut s = self.shared.0.lock().unwrap();
        s.want = Some(sector);
        s.limit = limit;
        s.have.retain(|l, _| *l + BEHIND >= sector && *l < sector + AHEAD * 2);
        let r = match s.have.get(&sector) {
            Some(v) if v.is_empty() => AudioRead::Fail,
            Some(v) => {
                out.copy_from_slice(v);
                AudioRead::Ready
            }
            None => AudioRead::Wait,
        };
        self.shared.1.notify_one();
        r
    }
}

impl Drop for DriveReader {
    fn drop(&mut self) {
        if let Ok(mut s) = self.shared.0.lock() {
            s.stop = true;
        }
        self.shared.1.notify_one();
    }
}

fn raw_read(file: &File, lba: u32, count: u32, out: &mut [u8]) -> bool {
    use std::os::windows::io::AsRawHandle;
    const IOCTL_CDROM_RAW_READ: u32 = 0x0002_403E;
    #[repr(C)]
    struct Info {
        offset: i64,
        count: u32,
        mode: u32,
    }
    let info = Info { offset: lba as i64 * SECTOR as i64, count, mode: 2 };
    let mut ret = 0u32;
    let ok = unsafe {
        DeviceIoControl(file.as_raw_handle() as *mut _, IOCTL_CDROM_RAW_READ, &info as *const Info as *const _, std::mem::size_of::<Info>() as u32, out.as_mut_ptr() as *mut _, out.len() as u32, &mut ret, std::ptr::null_mut())
    };
    ok != 0 && ret as usize == out.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cue_with_audio_tracks() {
        let dir = std::env::temp_dir().join(format!("x68k_cue_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // データ 200 セクタ、無音 150（INDEX 00）、音 100、別の音 50
        let mut bin = vec![0u8; 500 * RAW_SECTOR];
        for (i, s) in bin.chunks_exact_mut(RAW_SECTOR).enumerate() {
            s.fill(i as u8);
        }
        std::fs::write(dir.join("a.bin"), &bin).unwrap();
        std::fs::write(dir.join("a.cue"), "FILE \"a.bin\" BINARY\r\n TRACK 01 MODE1/2352\r\n  INDEX 01 00:00:00\r\n TRACK 02 AUDIO\r\n  INDEX 00 00:02:50\r\n  INDEX 01 00:04:50\r\n TRACK 03 AUDIO\r\n  INDEX 01 00:06:00\r\n").unwrap();
        for name in ["a.cue", "a.bin"] {
            let mut m = CdMedia::open(&dir.join(name).to_string_lossy()).unwrap();
            assert_eq!(m.sectors, 500);
            assert_eq!(m.tracks, vec![Track { no: 1, start: 0, audio: false }, Track { no: 2, start: 350, audio: true }, Track { no: 3, start: 450, audio: true }]);
            let mut d = vec![0u8; SECTOR * 2];
            assert!(m.read(198, 2, &mut d) && d[0] == 198 && d[SECTOR] == 199);
            assert!(!m.read(199, 2, &mut d));
            let mut a = vec![0u8; RAW_SECTOR];
            assert!(matches!(m.read_audio(350, &mut a), AudioRead::Ready) && a[0] == 350u32 as u8);
            assert!(matches!(m.read_audio(100, &mut a), AudioRead::Fail));
            assert_eq!(m.track_at(449).unwrap().no, 2);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ccd_table() {
        let t = parse_ccd("[Entry 0]\nPoint=0xa2\nControl=0x04\nPLBA=900\n[Entry 1]\nPoint=0x01\nControl=0x04\nPLBA=0\n[Entry 2]\nPoint=0x02\nControl=0x00\nPLBA=300\n").unwrap();
        assert_eq!(t, vec![Track { no: 1, start: 0, audio: false }, Track { no: 2, start: 300, audio: true }]);
    }

    #[test]
    fn drive_spec() {
        assert_eq!(drive_letter("e:"), Some('E'));
        assert_eq!(drive_letter("E:\\"), Some('E'));
        assert_eq!(drive_letter("E:\\disc.iso"), None);
        assert_eq!(drive_letter("disc.iso"), None);
    }

    /// 実ドライブ（ISO をマウントした仮想ドライブでもよい）から読んだ中身が、元のイメージと同じか。
    /// X68K_TEST_CD_DRIVE に "G:"、X68K_TEST_CD_IMAGE に元の ISO を指定して、--ignored を付けて走らせる。
    #[test]
    #[ignore]
    fn physical_drive_matches_image() {
        let drive = std::env::var("X68K_TEST_CD_DRIVE").expect("X68K_TEST_CD_DRIVE");
        let image = std::env::var("X68K_TEST_CD_IMAGE").expect("X68K_TEST_CD_IMAGE");
        assert!(list_drives().contains(&drive));
        let data = std::fs::read(&image).unwrap();
        let mut m = CdMedia::open(&drive).unwrap();
        assert!(m.physical);
        assert_eq!(m.sectors as usize, data.len() / SECTOR);
        for (s, n) in [(0u32, 1u32), (16, 2), (20, 5), (m.sectors - 3, 3), (1, 64)] {
            let mut buf = vec![0u8; n as usize * SECTOR];
            assert!(m.read(s, n, &mut buf), "sector {} x{}", s, n);
            assert_eq!(buf, data[s as usize * SECTOR..][..n as usize * SECTOR], "sector {} x{}", s, n);
        }
        let mut buf = vec![0u8; SECTOR];
        assert!(!m.read(m.sectors, 1, &mut buf));
    }
}
