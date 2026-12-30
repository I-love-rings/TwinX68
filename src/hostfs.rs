//! ホストのフォルダを Human68k のドライブとして見せる装置（WindrvXM 方式）。
//!
//! 本体側のドライバ（WindrvXM.SYS、co 氏作、CC0）は、$E9F000 を読んで装置の種類を確かめ、
//! リクエストヘッダの番地を A5 に入れて $E9F001 に 0 を書く。こちらはその場で処理を済ませ、
//! 結果をリクエストヘッダに書いて、D0 に 0（処理の番号）を返す。
//! $E9F000 にコマンド番号を書く、旧来の WINDRV 互換の呼び出しも受け付ける。
//!
//! Human68k が渡してくる構造体（ファイル名、検索バッファ、FCB）の並びは、Human68k のリモートドライブの仕様による。

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

#[link(name = "kernel32")]
extern "system" {
    fn MultiByteToWideChar(cp: u32, flags: u32, s: *const u8, n: i32, w: *mut u16, wn: i32) -> i32;
    fn WideCharToMultiByte(cp: u32, flags: u32, w: *const u16, wn: i32, s: *mut u8, n: i32, def: *const u8, used: *mut i32) -> i32;
    fn GetDiskFreeSpaceExW(dir: *const u16, avail: *mut u64, total: *mut u64, free: *mut u64) -> i32;
    fn FileTimeToLocalFileTime(ft: *const u64, local: *mut u64) -> i32;
    fn LocalFileTimeToFileTime(local: *const u64, ft: *mut u64) -> i32;
    fn FileTimeToDosDateTime(ft: *const u64, date: *mut u16, time: *mut u16) -> i32;
    fn DosDateTimeToFileTime(date: u16, time: u16, ft: *mut u64) -> i32;
}

/// 共有できるフォルダの数（＝ドライブの数）の上限
pub const HOST_SLOTS: usize = 4;

// Human68k のエラーコード
const E_INVALIDFUNC: i32 = -1;
const E_FILENOTFND: i32 = -2;
const E_DIRNOTFND: i32 = -3;
const E_NOTOPENED: i32 = -6;
const E_INVALIDPATH: i32 = -13;
const E_NOTIOCTRL: i32 = -17;
const E_LASTFILE: i32 = -18;
const E_CANTWRITE: i32 = -19;
const E_DIRALREADY: i32 = -20;
const E_CANTDELETE: i32 = -21;
const E_CANTRENAME: i32 = -22;
const E_CANTSEEK: i32 = -25;
const E_FILEEXIST: i32 = -80;

// ファイル属性
const AT_READONLY: u8 = 0x01;
const AT_HIDDEN: u8 = 0x02;
const AT_SYSTEM: u8 = 0x04;
const AT_VOLUME: u8 = 0x08;
const AT_DIRECTORY: u8 = 0x10;
const AT_ARCHIVE: u8 = 0x20;

/// 本体のメモリの読み書き
pub trait Mem {
    fn r8(&mut self, a: u32) -> u8;
    fn w8(&mut self, a: u32, v: u8);
    fn read_bytes(&mut self, a: u32, buf: &mut [u8]) {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = self.r8(a.wrapping_add(i as u32));
        }
    }
    fn write_bytes(&mut self, a: u32, buf: &[u8]) {
        for (i, b) in buf.iter().enumerate() {
            self.w8(a.wrapping_add(i as u32), *b);
        }
    }
}

fn r16(m: &mut dyn Mem, a: u32) -> u16 {
    ((m.r8(a) as u16) << 8) | m.r8(a + 1) as u16
}
fn r32(m: &mut dyn Mem, a: u32) -> u32 {
    ((r16(m, a) as u32) << 16) | r16(m, a + 2) as u32
}
fn w16(m: &mut dyn Mem, a: u32, v: u16) {
    m.w8(a, (v >> 8) as u8);
    m.w8(a + 1, v as u8);
}
fn w32(m: &mut dyn Mem, a: u32, v: u32) {
    w16(m, a, (v >> 16) as u16);
    w16(m, a + 2, v as u16);
}

fn is_lead(c: u8) -> bool {
    (0x81..=0x9F).contains(&c) || (0xE0..=0xFC).contains(&c)
}

/// 大文字と小文字を同じに扱うための変換（シフト JIS の 2 バイト目には触れない）
fn fold(b: &[u8]) -> Vec<u8> {
    let mut o = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if is_lead(c) && i + 1 < b.len() {
            o.push(c);
            o.push(b[i + 1]);
            i += 2;
        } else {
            o.push(c.to_ascii_uppercase());
            i += 1;
        }
    }
    o
}

fn sjis_to_os(b: &[u8]) -> Option<OsString> {
    if b.is_empty() {
        return Some(OsString::new());
    }
    let mut w = vec![0u16; b.len()];
    // 8 = MB_ERR_INVALID_CHARS
    let n = unsafe { MultiByteToWideChar(932, 8, b.as_ptr(), b.len() as i32, w.as_mut_ptr(), w.len() as i32) };
    if n <= 0 {
        None
    } else {
        Some(OsString::from_wide(&w[..n as usize]))
    }
}

/// シフト JIS に直す。直せない文字があるとき、`lossy` なら「_」に置き換え、そうでなければ None。
fn os_to_sjis(s: &OsStr, lossy: bool) -> Option<Vec<u8>> {
    let w: Vec<u16> = s.encode_wide().collect();
    if w.is_empty() {
        return Some(Vec::new());
    }
    let mut out = vec![0u8; w.len() * 2 + 2];
    let mut used = 0i32;
    // 0x400 = WC_NO_BEST_FIT_CHARS
    let n = unsafe { WideCharToMultiByte(932, 0x400, w.as_ptr(), w.len() as i32, out.as_mut_ptr(), out.len() as i32, b"_\0".as_ptr(), &mut used) };
    if n <= 0 || (used != 0 && !lossy) {
        return None;
    }
    out.truncate(n as usize);
    Some(out)
}

/// Human68k のファイル名に使えるバイト列か
fn clean_name(b: &[u8]) -> bool {
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if is_lead(c) && i + 1 < b.len() {
            i += 2;
            continue;
        }
        if c <= 0x20 || c == 0x7F || b"\"*+,./:;<=>?[\\]|".contains(&c) {
            return false;
        }
        i += 1;
    }
    true
}

/// 使えない文字を「_」に置き換えて、`max` バイト以内（2 バイト文字の途中では切らない）にする
fn sanitize(b: &[u8], max: usize) -> Vec<u8> {
    let mut o = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if is_lead(c) && i + 1 < b.len() {
            if o.len() + 2 > max {
                break;
            }
            o.push(c);
            o.push(b[i + 1]);
            i += 2;
        } else {
            if o.len() + 1 > max {
                break;
            }
            o.push(if c <= 0x20 || c == 0x7F || b"\"*+,./:;<=>?[\\]|".contains(&c) { b'_' } else { c });
            i += 1;
        }
    }
    o
}

/// ホストのファイル名を、Human68k から見える名前（18 バイト＋拡張子 3 バイト）にする。
/// そのままでは見せられない名前は、先頭の部分に「~」と 4 桁の印を付けた名前にする。
fn human_name(host: &OsStr) -> (Vec<u8>, Vec<u8>) {
    if let Some(s) = os_to_sjis(host, false) {
        let (base, ext) = match s.iter().rposition(|&c| c == b'.') {
            Some(p) if p > 0 => (&s[..p], &s[p + 1..]),
            _ => (&s[..], &s[..0]),
        };
        if !base.is_empty() && base.len() <= 18 && ext.len() <= 3 && clean_name(base) && clean_name(ext) && !s.ends_with(b".") {
            return (base.to_vec(), ext.to_vec());
        }
    }
    let s = os_to_sjis(host, true).unwrap_or_else(|| b"_".to_vec());
    let (base, ext) = match s.iter().rposition(|&c| c == b'.') {
        Some(p) if p > 0 => (&s[..p], &s[p + 1..]),
        _ => (&s[..], &s[..0]),
    };
    let mut h: u32 = 0x811C_9DC5;
    for u in host.encode_wide() {
        h = (h ^ u as u32).wrapping_mul(0x0100_0193);
    }
    let mut b = sanitize(base, 13);
    if b.is_empty() {
        b.push(b'_');
    }
    b.extend_from_slice(format!("~{:04X}", h & 0xFFFF).as_bytes());
    let e = if ext.len() <= 3 && clean_name(ext) { ext.to_vec() } else { sanitize(ext, 3) };
    (b, e)
}

/// 新しく作るファイルの名前として、ホストで使えるか
fn valid_new_name(s: &OsStr) -> bool {
    let w: Vec<u16> = s.encode_wide().collect();
    if w.is_empty() || w.iter().all(|&c| c == b'.' as u16) || w.last() == Some(&(b' ' as u16)) {
        return false;
    }
    // CON・NUL・COM1 などは、Windows ではファイルではなく装置を指す（拡張子が付いていても同じ）
    let stem = String::from_utf16_lossy(&w).split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let dev = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && matches!(stem.as_bytes()[3], b'1'..=b'9'));
    if dev {
        return false;
    }
    !w.iter().any(|&c| c < 0x20 || (c < 0x80 && b"<>:\"/\\|?*".contains(&(c as u8))))
}

fn dos_time(ft: u64) -> (u16, u16) {
    let mut local = 0u64;
    let (mut date, mut time) = (0u16, 0u16);
    let ok = unsafe { FileTimeToLocalFileTime(&ft, &mut local) != 0 && FileTimeToDosDateTime(&local, &mut date, &mut time) != 0 };
    if ok {
        (date, time)
    } else {
        // 1980 年 1 月 1 日
        (0x0021, 0)
    }
}

fn set_dos_time(f: &File, date: u16, time: u16) -> bool {
    let (mut local, mut ft) = (0u64, 0u64);
    let ok = unsafe { DosDateTimeToFileTime(date, time, &mut local) != 0 && LocalFileTimeToFileTime(&local, &mut ft) != 0 };
    if !ok || ft < 116_444_736_000_000_000 {
        return false;
    }
    let t = UNIX_EPOCH + Duration::from_nanos((ft - 116_444_736_000_000_000) * 100);
    f.set_modified(t).is_ok()
}

#[derive(Clone)]
struct Entry {
    host: OsString,
    base: Vec<u8>,
    ext: Vec<u8>,
    attr: u8,
    size: u32,
    date: u16,
    time: u16,
}

impl Entry {
    fn full(&self) -> Vec<u8> {
        let mut v = self.base.clone();
        if !self.ext.is_empty() {
            v.push(b'.');
            v.extend_from_slice(&self.ext);
        }
        v
    }
}

/// Human68k が渡してくるファイル名
struct Namests {
    path: Vec<u8>,
    name: [u8; 8],
    ext: [u8; 3],
    add: [u8; 10],
}

impl Namests {
    /// リクエストヘッダの欄 `field` が指している先を読む
    fn read_at(m: &mut dyn Mem, field: u32) -> Namests {
        let a = r32(m, field);
        Self::read(m, a)
    }

    fn read(m: &mut dyn Mem, a: u32) -> Namests {
        let mut raw = [0u8; 88];
        m.read_bytes(a, &mut raw);
        let p = &raw[2..67];
        let n = p.iter().position(|&c| c == 0).unwrap_or(p.len());
        let mut s = Namests { path: p[..n].to_vec(), name: [0; 8], ext: [0; 3], add: [0; 10] };
        s.name.copy_from_slice(&raw[67..75]);
        s.ext.copy_from_slice(&raw[75..78]);
        s.add.copy_from_slice(&raw[78..88]);
        s
    }

    /// ディレクトリの名前の並び（区切りは $09。「/」「\」でも受け付ける）
    fn dirs(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut cur = Vec::new();
        let mut i = 0;
        while i < self.path.len() {
            let c = self.path[i];
            if is_lead(c) && i + 1 < self.path.len() {
                cur.push(c);
                cur.push(self.path[i + 1]);
                i += 2;
                continue;
            }
            if c == 0x09 || c == b'/' || c == b'\\' {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            } else {
                cur.push(c);
            }
            i += 1;
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    }

    /// 名前の本体（最大 18 バイト）と拡張子
    fn file(&self) -> (Vec<u8>, Vec<u8>) {
        let mut base = self.name.to_vec();
        if self.add[0] == 0 {
            while base.last() == Some(&b' ') {
                base.pop();
            }
        } else {
            let n = self.add.iter().position(|&c| c == 0).unwrap_or(10);
            base.extend_from_slice(&self.add[..n]);
        }
        let mut ext = self.ext.to_vec();
        while ext.last() == Some(&b' ') {
            ext.pop();
        }
        (base, ext)
    }

    fn has_wild(&self) -> bool {
        self.name.contains(&b'?') || self.ext.contains(&b'?') || self.add.contains(&b'?')
    }

    /// 検索の名前（「?」は任意の 1 文字）に合うか
    fn matches(&self, e: &Entry) -> bool {
        let (pb, pe) = self.file();
        let (pb, pe) = (fold(&pb), fold(&pe));
        let (eb, ee) = (fold(&e.base), fold(&e.ext));
        // 「*」は 8 文字分の「?」になって渡ってくる。そのときは 9 文字目から先を問わない。
        let loose = self.name[7] == b'?' && self.add[0] == 0;
        for i in 0..18 {
            let p = pb.get(i).copied().unwrap_or(0);
            let c = eb.get(i).copied().unwrap_or(0);
            if p == b'?' || (loose && i >= 8) {
                continue;
            }
            if p != c {
                return false;
            }
        }
        for i in 0..3 {
            let p = pe.get(i).copied().unwrap_or(0);
            let c = ee.get(i).copied().unwrap_or(0);
            if p != b'?' && p != c {
                return false;
            }
        }
        true
    }
}

/// 検索で見つけたファイルと、見かけ上のディレクトリのセクタ番号
struct Head {
    sector: u32,
    path: PathBuf,
    entry: Entry,
}

/// 覚えておく検索結果の数
const HEADS: usize = 64;
/// 見かけ上のディレクトリのセクタ番号の始まり。データのセクタ（最大で約 210 万）とは重ならない。
const DIR_SECTOR: u32 = 0x0040_0000;
/// データ領域の先頭セクタと、1 クラスタのセクタ数（`dpb` で返す値）
const DATA_SECTOR: u32 = 273;
const CLUSTER_SECTORS: u32 = 32;

impl Head {
    fn cluster(&self) -> u32 {
        2 + (self.sector - DIR_SECTOR) % 0xFF00
    }
}

struct Open {
    file: File,
    writable: bool,
}

#[derive(Default)]
pub struct HostFs {
    /// 共有するフォルダ。並び順がそのままユニット番号になる。
    roots: Vec<PathBuf>,
    pub read_only: bool,
    /// 本体からの呼び出し待ち。1 = WindrvXM 方式、2 = WINDRV 互換。命令が終わったところで本体側が処理する。
    pub pending: u8,
    pub trace: bool,
    pub log: Vec<String>,
    opens: HashMap<u32, Open>,
    finds: HashMap<u32, std::collections::VecDeque<Entry>>,
    next_find: u32,
    /// 最近の検索で見つけたファイル。セクタ単位で読まれたとき（`disk_read`）に、ディレクトリと中身を作って返す。
    heads: std::collections::VecDeque<Head>,
    cache: HashMap<PathBuf, (Instant, Arc<Vec<Entry>>)>,
}

impl HostFs {
    pub fn set_roots(&mut self, roots: Vec<PathBuf>, read_only: bool) {
        self.roots = roots.into_iter().filter(|p| p.is_dir()).take(HOST_SLOTS).collect();
        self.read_only = read_only;
        self.reset();
    }

    pub fn enabled(&self) -> bool {
        !self.roots.is_empty()
    }

    pub fn units(&self) -> usize {
        self.roots.len()
    }

    /// 本体のリセット。開いているファイルを閉じる。
    pub fn reset(&mut self) {
        self.opens.clear();
        self.finds.clear();
        self.heads.clear();
        self.cache.clear();
        self.pending = 0;
    }

    pub fn io_read(&mut self, a: u32) -> u8 {
        if a & 0xFFF == 0 {
            // 'Y' = WindrvXM 方式（現行）に対応
            0x59
        } else {
            // $E9F001: 処理はその場で終わるので、いつも「終わった」を返す
            0xFF
        }
    }

    pub fn io_write(&mut self, a: u32, v: u8) {
        match a & 0xFFF {
            0 => self.pending = 2,
            1 if v == 0 => self.pending = 1,
            _ => {}
        }
    }

    fn list(&mut self, dir: &Path) -> Option<Arc<Vec<Entry>>> {
        if let Some((t, v)) = self.cache.get(dir) {
            if t.elapsed() < Duration::from_millis(1000) {
                return Some(v.clone());
            }
        }
        let rd = fs::read_dir(dir).ok()?;
        let mut v = Vec::new();
        for e in rd.flatten() {
            let Ok(md) = e.metadata() else { continue };
            let host = e.file_name();
            let (base, ext) = human_name(&host);
            let fa = md.file_attributes();
            let mut attr = if md.is_dir() { AT_DIRECTORY } else { AT_ARCHIVE };
            if fa & 1 != 0 {
                attr |= AT_READONLY;
            }
            if fa & 2 != 0 {
                attr |= AT_HIDDEN;
            }
            if fa & 4 != 0 {
                attr |= AT_SYSTEM;
            }
            let (date, time) = dos_time(md.last_write_time());
            let size = if md.is_dir() { 0 } else { md.file_size().min(0xFFFF_FFFF) as u32 };
            v.push(Entry { host, base, ext, attr, size, date, time });
        }
        let v = Arc::new(v);
        if self.cache.len() > 64 {
            self.cache.clear();
        }
        self.cache.insert(dir.to_path_buf(), (Instant::now(), v.clone()));
        Some(v)
    }

    fn find(&mut self, dir: &Path, base: &[u8], ext: &[u8]) -> Option<Entry> {
        let list = self.list(dir)?;
        let (fb, fe) = (fold(base), fold(ext));
        if let Some(e) = list.iter().find(|e| fold(&e.base) == fb && fold(&e.ext) == fe) {
            return Some(e.clone());
        }
        // 長い名前を使えない Human68k は、名前を 8 文字までしか渡してこない
        if fb.len() == 8 {
            return list.iter().find(|e| e.base.len() > 8 && fold(&e.base)[..8] == fb[..] && fold(&e.ext) == fe).cloned();
        }
        None
    }

    fn dir_of(&mut self, unit: usize, n: &Namests) -> Option<PathBuf> {
        let mut p = self.roots.get(unit)?.clone();
        for c in n.dirs() {
            let (base, ext) = match c.iter().rposition(|&x| x == b'.') {
                Some(k) if k > 0 => (c[..k].to_vec(), c[k + 1..].to_vec()),
                _ => (c.clone(), Vec::new()),
            };
            let e = self.find(&p, &base, &ext)?;
            if e.attr & AT_DIRECTORY == 0 {
                return None;
            }
            p.push(&e.host);
        }
        Some(p)
    }

    /// 新しく作るものの、ホストでのパス
    fn new_path(dir: &Path, base: &[u8], ext: &[u8]) -> Option<PathBuf> {
        let mut s = base.to_vec();
        if !ext.is_empty() {
            s.push(b'.');
            s.extend_from_slice(ext);
        }
        let os = sjis_to_os(&s)?;
        if !valid_new_name(&os) {
            return None;
        }
        Some(dir.join(os))
    }

    fn touched(&mut self) {
        self.cache.clear();
    }

    /// リクエストヘッダ（番地 `a5`）の指示を実行して、結果を書き戻す
    pub fn exec(&mut self, m: &mut dyn Mem, a5: u32) {
        let cmd = m.r8(a5 + 2) & 0x7F;
        let unit = m.r8(a5 + 1) as usize;
        if cmd == 0x40 {
            // 初期化。ドライブの数を返す。
            self.opens.clear();
            self.finds.clear();
            self.heads.clear();
            m.w8(a5 + 13, self.roots.len() as u8);
            m.w8(a5 + 3, 0);
            m.w8(a5 + 4, 0);
            if self.trace {
                self.log.push(format!("hostfs init units={}", self.roots.len()));
            }
            return;
        }
        if unit >= self.roots.len() {
            // 無効なユニット
            m.w8(a5 + 3, 0x01);
            m.w8(a5 + 4, 0x50);
            w32(m, a5 + 18, E_INVALIDFUNC as u32);
            return;
        }
        let r = match cmd {
            0x41 => self.check_dir(m, a5, unit),
            0x42 => self.make_dir(m, a5, unit),
            0x43 => self.remove_dir(m, a5, unit),
            0x44 => self.rename(m, a5, unit),
            0x45 => self.delete(m, a5, unit),
            0x46 => self.attribute(m, a5, unit),
            0x47 => self.files(m, a5, unit),
            0x48 => self.nfiles(m, a5),
            0x49 => self.create(m, a5, unit),
            0x4A => self.open(m, a5, unit),
            0x4B => self.close(m, a5),
            0x4C => self.read(m, a5),
            0x4D => self.write(m, a5),
            0x4E => self.seek(m, a5),
            0x4F => self.timestamp(m, a5),
            0x50 => self.capacity(m, a5, unit),
            0x51 => {
                // ドライブの状態。メディアあり（と、書き込み禁止）を返す。
                m.w8(a5 + 13, if self.read_only { 0x0A } else { 0x02 });
                0
            }
            0x52 => self.dpb(m, a5),
            0x53 => self.disk_read(m, a5),
            0x54 => E_INVALIDFUNC,
            0x55 => self.ioctrl(m, a5),
            0x56 | 0x57 | 0x58 => 0,
            _ => E_INVALIDFUNC,
        };
        if self.trace {
            self.log.push(format!("hostfs cmd={:02X} unit={} -> {}", cmd, unit, r));
        }
        m.w8(a5 + 3, 0);
        m.w8(a5 + 4, 0);
        w32(m, a5 + 18, r as u32);
    }

    fn check_dir(&mut self, m: &mut dyn Mem, a5: u32, unit: usize) -> i32 {
        let n = Namests::read_at(m, a5 + 14);
        match self.dir_of(unit, &n) {
            Some(_) => 0,
            None => E_DIRNOTFND,
        }
    }

    fn make_dir(&mut self, m: &mut dyn Mem, a5: u32, unit: usize) -> i32 {
        let n = Namests::read_at(m, a5 + 14);
        if self.read_only {
            return E_CANTWRITE;
        }
        let Some(dir) = self.dir_of(unit, &n) else { return E_INVALIDPATH };
        let (base, ext) = n.file();
        if self.find(&dir, &base, &ext).is_some() {
            return E_DIRALREADY;
        }
        let Some(p) = Self::new_path(&dir, &base, &ext) else { return E_INVALIDPATH };
        self.touched();
        match fs::create_dir(p) {
            Ok(()) => 0,
            Err(_) => E_CANTWRITE,
        }
    }

    fn remove_dir(&mut self, m: &mut dyn Mem, a5: u32, unit: usize) -> i32 {
        let n = Namests::read_at(m, a5 + 14);
        if self.read_only {
            return E_CANTWRITE;
        }
        let Some(dir) = self.dir_of(unit, &n) else { return E_DIRNOTFND };
        let (base, ext) = n.file();
        let Some(e) = self.find(&dir, &base, &ext) else { return E_DIRNOTFND };
        if e.attr & AT_DIRECTORY == 0 {
            return E_DIRNOTFND;
        }
        self.touched();
        match fs::remove_dir(dir.join(&e.host)) {
            Ok(()) => 0,
            Err(_) => E_CANTDELETE,
        }
    }

    fn rename(&mut self, m: &mut dyn Mem, a5: u32, unit: usize) -> i32 {
        let n = Namests::read_at(m, a5 + 14);
        let n2 = Namests::read_at(m, a5 + 18);
        if self.read_only {
            return E_CANTWRITE;
        }
        let Some(dir) = self.dir_of(unit, &n) else { return E_DIRNOTFND };
        let (base, ext) = n.file();
        let Some(e) = self.find(&dir, &base, &ext) else { return E_FILENOTFND };
        let Some(dir2) = self.dir_of(unit, &n2) else { return E_DIRNOTFND };
        let (base2, ext2) = n2.file();
        let from = dir.join(&e.host);
        if let Some(e2) = self.find(&dir2, &base2, &ext2) {
            // 大文字・小文字だけを変えるときは、同じものが見つかる
            if dir2.join(&e2.host) != from {
                return E_CANTRENAME;
            }
        }
        let Some(to) = Self::new_path(&dir2, &base2, &ext2) else { return E_INVALIDPATH };
        self.touched();
        match fs::rename(from, to) {
            Ok(()) => 0,
            Err(_) => E_CANTRENAME,
        }
    }

    fn delete(&mut self, m: &mut dyn Mem, a5: u32, unit: usize) -> i32 {
        let n = Namests::read_at(m, a5 + 14);
        if self.read_only {
            return E_CANTWRITE;
        }
        let Some(dir) = self.dir_of(unit, &n) else { return E_DIRNOTFND };
        let (base, ext) = n.file();
        let Some(e) = self.find(&dir, &base, &ext) else { return E_FILENOTFND };
        if e.attr & AT_DIRECTORY != 0 {
            return E_FILENOTFND;
        }
        self.touched();
        match fs::remove_file(dir.join(&e.host)) {
            Ok(()) => 0,
            Err(_) => E_CANTDELETE,
        }
    }

    fn attribute(&mut self, m: &mut dyn Mem, a5: u32, unit: usize) -> i32 {
        let n = Namests::read_at(m, a5 + 14);
        let want = m.r8(a5 + 13);
        let Some(dir) = self.dir_of(unit, &n) else { return E_DIRNOTFND };
        let (base, ext) = n.file();
        let Some(e) = self.find(&dir, &base, &ext) else { return E_FILENOTFND };
        if want == 0xFF {
            return e.attr as i32;
        }
        if self.read_only {
            return E_CANTWRITE;
        }
        // 変えられるのは「読み取り専用」だけ
        let p = dir.join(&e.host);
        if let Ok(md) = fs::metadata(&p) {
            let mut perm = md.permissions();
            let ro = want & AT_READONLY != 0;
            if perm.readonly() != ro {
                perm.set_readonly(ro);
                if fs::set_permissions(&p, perm).is_err() {
                    return E_CANTWRITE;
                }
                self.touched();
            }
        }
        ((e.attr & !AT_READONLY) | (want & AT_READONLY)) as i32
    }

    fn put_files(m: &mut dyn Mem, buf: u32, e: &Entry) {
        m.w8(buf + 21, e.attr);
        w16(m, buf + 22, e.time);
        w16(m, buf + 24, e.date);
        w32(m, buf + 26, e.size);
        let mut full = e.full();
        full.truncate(22);
        full.push(0);
        m.write_bytes(buf + 30, &full);
    }

    fn files(&mut self, m: &mut dyn Mem, a5: u32, unit: usize) -> i32 {
        let n = Namests::read_at(m, a5 + 14);
        let buf = r32(m, a5 + 18);
        let fatr = m.r8(buf);
        // 前の検索の続きが残っていれば捨てる
        let old = r32(m, buf + 2);
        self.finds.remove(&old);
        let Some(dir) = self.dir_of(unit, &n) else { return E_DIRNOTFND };
        if fatr == AT_VOLUME {
            // ボリューム名は、ルートでだけ返す
            if !n.dirs().is_empty() {
                return E_FILENOTFND;
            }
            let e = Entry { host: OsString::new(), base: b"X680x0".to_vec(), ext: Vec::new(), attr: AT_VOLUME, size: 0, date: 0x0021, time: 0 };
            w32(m, buf + 2, 0);
            Self::put_files(m, buf, &e);
            return 0;
        }
        let Some(list) = self.list(&dir) else { return E_DIRNOTFND };
        let mut hit: std::collections::VecDeque<Entry> = list.iter().filter(|e| e.attr & fatr != 0 && n.matches(e)).cloned().collect();
        let Some(first) = hit.pop_front() else { return E_FILENOTFND };
        Self::put_files(m, buf, &first);
        // 続きは、検索バッファの「ディレクトリのセクタ」の欄に入れた番号で引く（バッファを複写されても続けられる）
        self.next_find = (self.next_find + 1) & 0x3F_FFFF;
        let id = DIR_SECTOR | self.next_find;
        self.remember(id, &dir, &first);
        if !hit.is_empty() && n.has_wild() {
            if self.finds.len() >= 128 {
                if let Some(&k) = self.finds.keys().min() {
                    self.finds.remove(&k);
                }
            }
            self.finds.insert(id, hit);
        }
        w32(m, buf + 2, id);
        // 見かけ上のディレクトリのセクタでは、いつも先頭に置く
        w16(m, buf + 8, 0);
        0
    }

    /// 検索で見つけたファイルを、セクタ番号 `sector` のディレクトリにあるものとして覚える
    fn remember(&mut self, sector: u32, dir: &Path, e: &Entry) {
        self.heads.retain(|h| h.sector != sector);
        if self.heads.len() >= HEADS {
            self.heads.pop_front();
        }
        self.heads.push_back(Head { sector, path: dir.join(&e.host), entry: e.clone() });
    }

    /// セクタ単位の読み込み。本物のセクタは無いので、最近検索したファイルについてだけ、ディレクトリの 1 セクタと
    /// 最初のクラスタの中身を作って返す。圧縮したまま読む常駐プログラム（lzdsys）が、元の大きさを調べるのに使う。
    fn disk_read(&mut self, m: &mut dyn Mem, a5: u32) -> i32 {
        let addr = r32(m, a5 + 14);
        let count = r32(m, a5 + 18);
        let sector = r32(m, a5 + 22);
        if self.trace {
            self.log.push(format!("hostfs sector={:X} count={} addr={:X}", sector, count, addr));
        }
        if count != 1 {
            return E_INVALIDFUNC;
        }
        let mut buf = [0u8; 1024];
        if let Some(h) = self.heads.iter().find(|h| h.sector == sector) {
            let e = &h.entry;
            buf[..11].fill(b' ');
            let k = e.base.len().min(8);
            buf[..k].copy_from_slice(&e.base[..k]);
            let x = e.ext.len().min(3);
            buf[8..8 + x].copy_from_slice(&e.ext[..x]);
            buf[11] = e.attr;
            if e.base.len() > 8 {
                // 9 文字目から後ろは、Human68k の決まりで $0C に置く
                let k = (e.base.len() - 8).min(10);
                buf[12..12 + k].copy_from_slice(&e.base[8..8 + k]);
            }
            buf[22..24].copy_from_slice(&e.time.to_le_bytes());
            buf[24..26].copy_from_slice(&e.date.to_le_bytes());
            buf[26..28].copy_from_slice(&(h.cluster() as u16).to_le_bytes());
            buf[28..32].copy_from_slice(&e.size.to_le_bytes());
            m.write_bytes(addr, &buf);
            return 0;
        }
        let Some(rel) = sector.checked_sub(DATA_SECTOR) else { return E_INVALIDFUNC };
        let (cluster, at) = (rel / CLUSTER_SECTORS + 2, rel % CLUSTER_SECTORS);
        let Some(h) = self.heads.iter().rev().find(|h| h.cluster() == cluster && h.entry.attr & AT_DIRECTORY == 0) else {
            return E_INVALIDFUNC;
        };
        let Ok(mut f) = File::open(&h.path) else { return E_INVALIDFUNC };
        if f.seek(SeekFrom::Start(at as u64 * 1024)).is_err() {
            return E_INVALIDFUNC;
        }
        let mut got = 0;
        while let Ok(k) = f.read(&mut buf[got..]) {
            if k == 0 {
                break;
            }
            got += k;
        }
        m.write_bytes(addr, &buf);
        0
    }

    fn nfiles(&mut self, m: &mut dyn Mem, a5: u32) -> i32 {
        let buf = r32(m, a5 + 18);
        let id = r32(m, buf + 2);
        let Some(q) = self.finds.get_mut(&id) else { return E_LASTFILE };
        let Some(e) = q.pop_front() else {
            self.finds.remove(&id);
            return E_LASTFILE;
        };
        if q.is_empty() {
            self.finds.remove(&id);
        }
        if let Some(h) = self.heads.iter_mut().find(|h| h.sector == id) {
            h.path.set_file_name(&e.host);
            h.entry = e.clone();
        }
        Self::put_files(m, buf, &e);
        0
    }

    fn put_fcb(m: &mut dyn Mem, fcb: u32, f: &File) {
        if let Ok(md) = f.metadata() {
            let (date, time) = dos_time(md.last_write_time());
            w16(m, fcb + 58, time);
            w16(m, fcb + 60, date);
            w32(m, fcb + 64, md.file_size().min(0xFFFF_FFFF) as u32);
        }
    }

    fn create(&mut self, m: &mut dyn Mem, a5: u32, unit: usize) -> i32 {
        let n = Namests::read_at(m, a5 + 14);
        let fcb = r32(m, a5 + 22);
        let attr = m.r8(a5 + 13);
        let force = r32(m, a5 + 18) != 0;
        if self.read_only || attr & (AT_VOLUME | AT_DIRECTORY) != 0 {
            return E_CANTWRITE;
        }
        let Some(dir) = self.dir_of(unit, &n) else { return E_DIRNOTFND };
        let (base, ext) = n.file();
        let path = match self.find(&dir, &base, &ext) {
            Some(e) => {
                if e.attr & AT_DIRECTORY != 0 {
                    return E_CANTWRITE;
                }
                if !force {
                    return E_FILEEXIST;
                }
                dir.join(&e.host)
            }
            None => match Self::new_path(&dir, &base, &ext) {
                Some(p) => p,
                None => return E_INVALIDPATH,
            },
        };
        self.touched();
        match OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path) {
            Ok(f) => {
                Self::put_fcb(m, fcb, &f);
                self.opens.insert(fcb, Open { file: f, writable: true });
                0
            }
            Err(_) => E_CANTWRITE,
        }
    }

    fn open(&mut self, m: &mut dyn Mem, a5: u32, unit: usize) -> i32 {
        let n = Namests::read_at(m, a5 + 14);
        let fcb = r32(m, a5 + 22);
        // 開き方は FCB の $0E の 1 バイト（0 = 読む、1 = 書く、2 = 読み書き）。$0F は別の値
        let mode = m.r8(fcb + 14) & 0x0F;
        let Some(dir) = self.dir_of(unit, &n) else { return E_DIRNOTFND };
        let (base, ext) = n.file();
        let Some(e) = self.find(&dir, &base, &ext) else { return E_FILENOTFND };
        if e.attr & AT_DIRECTORY != 0 {
            return E_FILENOTFND;
        }
        let path = dir.join(&e.host);
        // 書き込みで開けないもの（読み取り専用）は、読むだけで開く。書こうとしたときにエラーを返す。
        let mut writable = mode != 0 && !self.read_only;
        let mut f = None;
        if writable {
            f = OpenOptions::new().read(true).write(true).open(&path).ok();
        }
        if f.is_none() {
            writable = false;
            f = File::open(&path).ok();
        }
        let Some(f) = f else { return E_FILENOTFND };
        Self::put_fcb(m, fcb, &f);
        self.opens.insert(fcb, Open { file: f, writable });
        0
    }

    fn close(&mut self, m: &mut dyn Mem, a5: u32) -> i32 {
        let fcb = r32(m, a5 + 22);
        if let Some(o) = self.opens.remove(&fcb) {
            if o.writable {
                let _ = o.file.sync_data();
                self.touched();
            }
        }
        0
    }

    fn read(&mut self, m: &mut dyn Mem, a5: u32) -> i32 {
        let fcb = r32(m, a5 + 22);
        let addr = r32(m, a5 + 14);
        let size = r32(m, a5 + 18).min(0x00FF_FFFF) as usize;
        let pos = r32(m, fcb + 6);
        let Some(o) = self.opens.get_mut(&fcb) else { return E_NOTOPENED };
        if o.file.seek(SeekFrom::Start(pos as u64)).is_err() {
            return E_CANTSEEK;
        }
        let mut buf = vec![0u8; size];
        let mut got = 0;
        while got < size {
            match o.file.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(_) => break,
            }
        }
        m.write_bytes(addr, &buf[..got]);
        w32(m, fcb + 6, pos + got as u32);
        got as i32
    }

    fn write(&mut self, m: &mut dyn Mem, a5: u32) -> i32 {
        let fcb = r32(m, a5 + 22);
        let addr = r32(m, a5 + 14);
        let size = r32(m, a5 + 18).min(0x00FF_FFFF) as usize;
        let pos = r32(m, fcb + 6);
        let Some(o) = self.opens.get_mut(&fcb) else { return E_NOTOPENED };
        if !o.writable {
            return E_CANTWRITE;
        }
        if size == 0 {
            // 0 バイトの書き込みは、いまの位置でファイルを切る（または延ばす）
            if o.file.set_len(pos as u64).is_err() {
                return E_CANTWRITE;
            }
            w32(m, fcb + 64, pos);
            return 0;
        }
        let mut buf = vec![0u8; size];
        m.read_bytes(addr, &mut buf);
        if o.file.seek(SeekFrom::Start(pos as u64)).is_err() {
            return E_CANTSEEK;
        }
        if o.file.write_all(&buf).is_err() {
            return E_CANTWRITE;
        }
        let end = pos + size as u32;
        w32(m, fcb + 6, end);
        if end > r32(m, fcb + 64) {
            w32(m, fcb + 64, end);
        }
        size as i32
    }

    fn seek(&mut self, m: &mut dyn Mem, a5: u32) -> i32 {
        let fcb = r32(m, a5 + 22);
        let mode = m.r8(a5 + 13);
        let off = r32(m, a5 + 18) as i32 as i64;
        let Some(o) = self.opens.get(&fcb) else { return E_NOTOPENED };
        let size = o.file.metadata().map(|md| md.file_size()).unwrap_or(0).min(0x7FFF_FFFF) as i64;
        let base = match mode {
            0 => 0,
            1 => r32(m, fcb + 6) as i64,
            2 => size,
            _ => return E_CANTSEEK,
        };
        let new = base + off;
        if new < 0 || new > size {
            return E_CANTSEEK;
        }
        w32(m, fcb + 6, new as u32);
        new as i32
    }

    fn timestamp(&mut self, m: &mut dyn Mem, a5: u32) -> i32 {
        let fcb = r32(m, a5 + 22);
        let v = r32(m, a5 + 18);
        let Some(o) = self.opens.get(&fcb) else { return E_NOTOPENED };
        if v == 0 {
            let (date, time) = o.file.metadata().map(|md| dos_time(md.last_write_time())).unwrap_or((0x0021, 0));
            return (((date as u32) << 16) | time as u32) as i32;
        }
        if !o.writable {
            return E_CANTWRITE;
        }
        if set_dos_time(&o.file, (v >> 16) as u16, v as u16) {
            w16(m, fcb + 58, v as u16);
            w16(m, fcb + 60, (v >> 16) as u16);
            self.touched();
            0
        } else {
            E_CANTWRITE
        }
    }

    fn capacity(&mut self, m: &mut dyn Mem, a5: u32, unit: usize) -> i32 {
        let buf = r32(m, a5 + 14);
        let mut w: Vec<u16> = self.roots[unit].as_os_str().encode_wide().collect();
        w.push(0);
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
            avail = 0;
            total = 0;
        }
        // 1 クラスタ = 1024 バイト × 32 セクタ。16 ビットに収まる範囲（約 2GB）で頭打ちにする。
        const CL: u64 = 1024 * 32;
        let tc = (total / CL).min(0xFFFF);
        let fc = (avail / CL).min(tc);
        w16(m, buf, fc as u16);
        w16(m, buf + 2, tc as u16);
        w16(m, buf + 4, 32);
        w16(m, buf + 6, 1024);
        (fc * CL).min(0x7FFF_FFFF) as i32
    }

    fn dpb(&mut self, m: &mut dyn Mem, a5: u32) -> i32 {
        let buf = r32(m, a5 + 14);
        w16(m, buf, 1024); // 1 セクタのバイト数
        m.w8(buf + 2, 31); // 1 クラスタのセクタ数 − 1
        m.w8(buf + 3, 5); // クラスタ→セクタのシフト数
        w16(m, buf + 4, 1); // FAT の先頭セクタ
        m.w8(buf + 6, 2); // FAT の数
        m.w8(buf + 7, 128); // FAT のセクタ数
        w16(m, buf + 8, 512); // ルートに入るファイルの数
        w16(m, buf + 10, DATA_SECTOR as u16); // データ領域の先頭セクタ
        w16(m, buf + 12, 0xFFFF); // 総クラスタ数 + 1
        w16(m, buf + 14, 257); // ルートディレクトリの先頭セクタ
        m.w8(buf + 20, 0xF3); // メディアバイト（リモートドライブ）
        0
    }

    fn ioctrl(&mut self, m: &mut dyn Mem, a5: u32) -> i32 {
        let param = r32(m, a5 + 14);
        let func = r16(m, a5 + 18) as i16;
        match func {
            0 => {
                // メディアバイト
                w16(m, param, 0xF300);
                0
            }
            1 => {
                w32(m, param, 0xFFFF_FFFF);
                0
            }
            2 => {
                self.touched();
                0
            }
            -1 => {
                m.write_bytes(param, b"WindrvXM");
                0
            }
            _ => E_NOTIOCTRL,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Ram(Vec<u8>);
    impl Mem for Ram {
        fn r8(&mut self, a: u32) -> u8 {
            self.0[a as usize]
        }
        fn w8(&mut self, a: u32, v: u8) {
            self.0[a as usize] = v;
        }
    }

    /// lzdsys と同じ手順（検索 → ディレクトリのセクタ → 中身の先頭）で、ファイルの先頭が読める
    #[test]
    fn device_names_are_refused() {
        for (n, ok) in [("CON", false), ("nul.txt", false), ("COM1.DAT", false), ("LPT9", false), ("AUX .X", false), ("COM10", true), ("CONFIG.SYS", true), ("COMMAND.X", true), ("..", false), ("A:B", false), ("A\\B", false)] {
            assert_eq!(valid_new_name(OsStr::new(n)), ok, "{}", n);
        }
    }

    #[test]
    fn read_head_by_sector() {
        let dir = std::env::temp_dir().join(format!("x68k_hostfs_sector_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("AAA.TXT"), b"first").unwrap();
        fs::write(dir.join("BBB.TXT"), b"LZDH second").unwrap();
        let mut h = HostFs::default();
        h.set_roots(vec![dir.clone()], true);
        let mut m = Ram(vec![0; 0x4000]);
        let (req, name, buf, sec) = (0x100, 0x200, 0x400, 0x1000);
        let call = |h: &mut HostFs, m: &mut Ram, cmd: u8, a: u32, b: u32, c: u32| {
            m.w8(req + 2, cmd);
            w32(m, req + 14, a);
            w32(m, req + 18, b);
            w32(m, req + 22, c);
            h.exec(m, req);
            r32(m, req + 18) as i32
        };
        m.write_bytes(name + 2, &[9, 0]);
        m.write_bytes(name + 67, b"????????TXT");
        m.w8(buf, 0x20);
        for (cmd, want) in [(0x47, &b"first"[..]), (0x48, b"LZDH second")] {
            assert_eq!(call(&mut h, &mut m, cmd, name, buf, 0), 0);
            let s = r32(&mut m, buf + 2);
            assert_eq!(call(&mut h, &mut m, 0x53, sec, 1, s), 0);
            let at = sec + r16(&mut m, buf + 8) as u32;
            let cluster = m.r8(at + 26) as u32 | (m.r8(at + 27) as u32) << 8;
            assert_eq!(m.r8(at + 28) as usize, want.len());
            // クラスタ → セクタの計算は、`dpb` の答えから
            assert_eq!(call(&mut h, &mut m, 0x52, 0x800, 0, 0), 0);
            let s = (cluster - 2) * (m.r8(0x802) as u32 + 1) + r16(&mut m, 0x80A) as u32;
            assert_eq!(call(&mut h, &mut m, 0x53, sec, 1, s), 0);
            assert_eq!(&m.0[sec as usize..sec as usize + want.len()], want);
        }
        assert_eq!(call(&mut h, &mut m, 0x48, name, buf, 0), E_LASTFILE);
        // 検索していないセクタは読めない
        assert_eq!(call(&mut h, &mut m, 0x53, sec, 1, 5), E_INVALIDFUNC);
        let _ = fs::remove_dir_all(&dir);
    }
}
