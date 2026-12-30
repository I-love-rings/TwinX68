//! 新しいハードディスクイメージを、Human68k の FORMAT を済ませたのと同じ状態で作る。
//!
//! ディスクに書く起動プログラム・SCSI のデバイスドライバ・領域先頭のプログラムは SHARP のもので、
//! エミュレータには入れていない。Human68k 3.02 のシステムディスクにある FORMAT.X から、作るときに取り出す
//! （FORMAT.X が書くのと同じ中身になる）。システムディスクが見つからなければ、未フォーマットで作る。

use crate::disk::Disk;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// SCSI のイメージ（HDS）の大きさの範囲（MB）
pub const SCSI_MIN_MB: u32 = 10;
pub const SCSI_MAX_MB: u32 = 4096;
/// SCSI の領域が始まる位置（KB）
const SCSI_START: u32 = 32;
/// SASI のイメージ（HDF）で作れる大きさ（MB）
pub const SASI_SIZES_MB: [u32; 3] = [10, 20, 40];

// Human68k 3.02 の FORMAT.X（91010 バイト）の中の位置
const FORMAT_X_LEN: usize = 91010;
const FORMAT_X_FNV: u64 = 0x5750_68ea_3196_699b;
const SCSI_NAME: (usize, usize) = (30857, 35); // 「Human68K SCSI-DISK by …」
const SCSI_IPL: (usize, usize) = (35270, 995); // $400 に置く起動プログラム
const SCSI_BOOT: (usize, usize) = (36270, 709); // 領域の先頭のセクタ
const SCSI_DRIVER: (usize, usize) = (36980, 13141); // $C00 に置くデバイスドライバ
const SASI_IPL: (usize, usize) = (81240, 941); // 先頭に置く起動プログラム
const SASI_BOOT: (usize, usize) = (83412, 502); // 領域の先頭のセクタ

fn fnv(d: &[u8]) -> u64 {
    d.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// 2HD（1024 バイト × 8 セクタ）のフロッピーのイメージを、セクタの順に並べた中身で読む
fn load_2hd(path: &Path) -> Option<Vec<u8>> {
    let d = Disk::load(path).ok()?;
    let mut img = Vec::new();
    for t in &d.tracks {
        if t.sectors.len() != 8 || t.sectors.iter().any(|s| s.data.len() != 1024) {
            return None;
        }
        for n in 1..=8u8 {
            img.extend_from_slice(&t.sectors.iter().find(|s| s.r == n)?.data);
        }
    }
    Some(img)
}

/// Human68k のシステムディスク（2HD）から、起動セクタ（HUMAN.SYS を読み込む IPL。先頭の 1024 バイト）を取り出す。
/// 空のディスクを作るときに写して、あとで HUMAN.SYS を入れれば起動できるディスクにするためのもの。
pub fn fd_boot_from_image(path: &Path) -> Option<Vec<u8>> {
    let img = load_2hd(path)?;
    if img.len() < 0x4000 || &img[3..9] != b"X68IPL" {
        return None;
    }
    // 形（1024 バイト × 1232 セクタ、FAT 2 セクタ × 2 本、ルート 192 個）が空のディスクと同じもの
    if img[0x0B..0x1C] != [0x00, 0x04, 0x01, 0x01, 0x00, 0x02, 0xC0, 0x00, 0xD0, 0x04, 0xFE, 0x02, 0x00, 0x08, 0x00, 0x02, 0x00] {
        return None;
    }
    // ルートディレクトリに HUMAN.SYS があるもの（起動できるディスク）だけ
    if !img[5 * 1024..11 * 1024].chunks_exact(32).any(|e| &e[..11] == b"HUMAN   SYS") {
        return None;
    }
    Some(img[..1024].to_vec())
}

/// 候補のイメージやフォルダから、Human68k のシステムディスクの起動セクタを探す
pub fn find_fd_boot(candidates: &[PathBuf]) -> Option<Vec<u8>> {
    find_in(candidates, fd_boot_from_image)
}

/// フロッピーのイメージから FORMAT.X（Human68k 3.02 のもの）を取り出す
pub fn format_x_from_image(path: &Path) -> Option<Vec<u8>> {
    let img = load_2hd(path)?;
    let le16 = |o: usize| img[o] as usize | (img[o + 1] as usize) << 8;
    let (bps, spc, rsv, nfat, nroot, spf) = (le16(0x0B), img[0x0D] as usize, le16(0x0E), img[0x10] as usize, le16(0x11), le16(0x16));
    if bps != 1024 || spc == 0 || nfat == 0 {
        return None;
    }
    let (fat, root) = (rsv * bps, (rsv + nfat * spf) * bps);
    let data = root + nroot * 32;
    let next = |c: usize| {
        let v = img[fat + c * 3 / 2] as usize | (img[fat + c * 3 / 2 + 1] as usize) << 8;
        if c & 1 == 1 {
            v >> 4
        } else {
            v & 0xFFF
        }
    };
    let chain = |mut c: usize, size: Option<usize>| {
        let mut out = Vec::new();
        let mut guard = 0;
        while (2..0xFF0).contains(&c) && guard < 4096 {
            let o = data + (c - 2) * spc * bps;
            if o + spc * bps > img.len() {
                break;
            }
            out.extend_from_slice(&img[o..o + spc * bps]);
            c = next(c);
            guard += 1;
        }
        if let Some(n) = size {
            out.truncate(n);
        }
        out
    };
    // 名前（8+3、空白詰め）の項目を探す。→（属性、先頭クラスタ、大きさ）
    let find = |dir: &[u8], name: &[u8; 11]| {
        dir.chunks_exact(32).find(|e| e[0] != 0xE5 && e[..11].eq_ignore_ascii_case(name)).map(|e| {
            (e[11], e[26] as usize | (e[27] as usize) << 8, e[28] as usize | (e[29] as usize) << 8 | (e[30] as usize) << 16 | (e[31] as usize) << 24)
        })
    };
    let rootdir = &img[root..data];
    let mut dirs = vec![rootdir.to_vec()];
    if let Some((attr, c, _)) = find(rootdir, b"BIN        ") {
        if attr & 0x10 != 0 {
            dirs.insert(0, chain(c, None));
        }
    }
    for dir in dirs {
        if let Some((_, c, size)) = find(&dir, b"FORMAT  X  ") {
            let f = chain(c, Some(size));
            if f.len() == FORMAT_X_LEN && fnv(&f) == FORMAT_X_FNV {
                return Some(f);
            }
        }
    }
    None
}

/// 候補のイメージやフォルダ（その下 2 段まで）から FORMAT.X を探す
pub fn find_format_x(candidates: &[PathBuf]) -> Option<Vec<u8>> {
    find_in(candidates, format_x_from_image)
}

/// 候補のイメージやフォルダ（その下 2 段まで）のフロッピーのイメージを順に見て、最初に取り出せたものを返す
fn find_in<T>(candidates: &[PathBuf], pick: impl Fn(&Path) -> Option<T>) -> Option<T> {
    fn is_image(p: &Path) -> bool {
        p.extension().is_some_and(|e| ["xdf", "dim", "hdm", "2hd", "d88"].iter().any(|x| e.eq_ignore_ascii_case(x)))
    }
    fn walk(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten().take(400) {
            let p = e.path();
            if p.is_dir() {
                if depth > 0 {
                    walk(&p, depth - 1, out);
                }
            } else if is_image(&p) {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    for c in candidates {
        if c.is_dir() {
            walk(c, 2, &mut files);
        } else if c.is_file() {
            files.push(c.clone());
        }
    }
    // 名前に Human が入っているものを先に見る
    files.sort_by_key(|p| !p.to_string_lossy().to_ascii_lowercase().contains("human"));
    files.iter().take(200).find_map(|p| pick(p))
}

fn part<'a>(f: &'a [u8], (off, len): (usize, usize)) -> &'a [u8] {
    &f[off..off + len]
}

fn put(file: &mut File, pos: u64, data: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(pos))?;
    file.write_all(data)
}

/// SCSI の領域の形。→（全体の KB、領域の開始 KB、領域の KB、セクタ/クラスタ、FAT のセクタ数）
pub fn scsi_geometry(megabytes: u32) -> (u32, u32, u32, u32, u32) {
    let total = megabytes * 1024;
    let start = SCSI_START;
    let size = (total - start) / 1024 * 1024; // 領域は 1MB 単位（FORMAT と同じ）
    let mut spc = 1;
    loop {
        let root = 16; // ルートディレクトリ 512 個
        let clusters = (size - 1 - root) / spc;
        let fat = ((clusters + 2) * 2).div_ceil(1024);
        let clusters = (size - 1 - 2 * fat - root) / spc;
        if clusters <= 65520 && fat <= 255 {
            return (total, start, size, spc, fat);
        }
        spc *= 2;
    }
}

/// SCSI のイメージ（HDS）を作る。format_x があればフォーマット済み、なければ未フォーマット。→ フォーマットしたか
pub fn create_scsi(path: &Path, megabytes: u32, format_x: Option<&[u8]>) -> io::Result<bool> {
    let megabytes = megabytes.clamp(SCSI_MIN_MB, SCSI_MAX_MB);
    let mut file = File::create(path)?;
    file.set_len(megabytes as u64 * 1024 * 1024)?;
    let Some(f) = format_x else { return Ok(false) };
    let (total, _, size, spc, fat) = scsi_geometry(megabytes);
    write_scsi(&mut file, f, total * 2 - 1, (size, spc, fat), 0xF7, 0)?;
    Ok(true)
}

/// 1 ブロックが 512 バイトの MO（128・230・540 MB）の領域の形。→（領域の KB、セクタ/クラスタ、FAT のセクタ数）
pub fn mo_geometry(len: u64) -> (u32, u32, u32) {
    let mb = ((len / 1024) as u32 - SCSI_START) / 1024; // 領域は 1MB 単位
    let mut spc = 1;
    while mb * 1024 / spc > 65520 {
        spc *= 2;
    }
    // FORMAT は、クラスタの数を 1024 個単位に切り上げて FAT の大きさを決める
    (mb * 1024, spc, mb.div_ceil(spc) * 2)
}

/// MO のイメージを作る。len は `scsi::MO_SIZES` の大きさ。format_x があればフォーマット済み、なければ未フォーマット。
/// 640 MB（1 ブロック 2048 バイト）は FORMAT が対応していないので、いつも IBM 形式（FAT16、領域の表なし）で作る。
/// → フォーマットしたか
pub fn create_mo(path: &Path, len: u64, format_x: Option<&[u8]>) -> io::Result<bool> {
    let mut file = File::create(path)?;
    file.set_len(len)?;
    if len == crate::scsi::MO_SIZES[3].1 {
        write_ibm_mo(&mut file, (len / 2048) as u32)?;
        return Ok(true);
    }
    let Some(f) = format_x else { return Ok(false) };
    write_scsi(&mut file, f, (len / 512 - 1) as u32, mo_geometry(len), 0xF6, 2)?;
    Ok(true)
}

/// 2048 バイト/セクタの FAT16 で、装置全体を 1 つの領域にする（MO の IBM 形式）。SUSIE などのドライバで読める
fn write_ibm_mo(file: &mut File, sectors: u32) -> io::Result<()> {
    const BPS: u32 = 2048;
    let (spc, root) = (8, 512 * 32 / BPS);
    let mut fat = 1;
    while ((sectors - 1 - 2 * fat - root) / spc + 2) * 2 > fat * BPS {
        fat += 1;
    }
    let mut b = vec![0u8; BPS as usize];
    b[..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
    b[3..11].copy_from_slice(b"X680x0  ");
    b[11..13].copy_from_slice(&(BPS as u16).to_le_bytes());
    b[13] = spc as u8;
    b[14] = 1; // 予約セクタ
    b[16] = 2; // FAT の数
    b[17..19].copy_from_slice(&512u16.to_le_bytes());
    b[21] = 0xF0; // メディアの印
    b[22..24].copy_from_slice(&(fat as u16).to_le_bytes());
    b[24..26].copy_from_slice(&32u16.to_le_bytes());
    b[26..28].copy_from_slice(&64u16.to_le_bytes());
    b[32..36].copy_from_slice(&sectors.to_le_bytes());
    b[38] = 0x29;
    b[43..54].copy_from_slice(b"NO NAME    ");
    b[54..62].copy_from_slice(b"FAT16   ");
    b[62..64].copy_from_slice(&[0xEB, 0xFE]); // 起動用ではない（その場で止まる）
    b[510..512].copy_from_slice(&[0x55, 0xAA]);
    put(file, 0, &b)?;
    for n in 0..2 {
        put(file, (1 + n * fat) as u64 * BPS as u64, &[0xF0, 0xFF, 0xFF, 0xFF])?;
    }
    file.flush()
}

/// SCSI の装置初期化と領域確保が書く中身。last は最後のブロック（512 バイト）の番号、
/// media はメディアの印（ハードディスク $F7、MO $F6）、kind は先頭のセクタに書く種類（ハードディスク 0、MO 2）
fn write_scsi(file: &mut File, f: &[u8], last: u32, (size, spc, fat): (u32, u32, u32), media: u8, kind: u8) -> io::Result<()> {
    let start = SCSI_START;
    let last_kb = last / 2;

    // 先頭：印、ブロックの大きさ、最後のブロックの番号、名前
    let mut head = vec![0u8; 1024];
    head[..8].copy_from_slice(b"X68SCSI1");
    head[8..10].copy_from_slice(&512u16.to_be_bytes());
    head[10..14].copy_from_slice(&last.to_be_bytes());
    head[14] = 1;
    head[15] = kind;
    head[16..16 + SCSI_NAME.1].copy_from_slice(part(f, SCSI_NAME));
    put(file, 0, &head)?;
    put(file, 0x400, part(f, SCSI_IPL))?;

    // 領域の表：領域 1 つ
    let mut table = vec![0u8; 1024];
    table[..4].copy_from_slice(b"X68K");
    table[4..8].copy_from_slice(&(start + size).to_be_bytes());
    table[8..12].copy_from_slice(&last_kb.to_be_bytes());
    table[12..16].copy_from_slice(&last_kb.to_be_bytes());
    table[16..24].copy_from_slice(b"Human68k");
    table[24..28].copy_from_slice(&start.to_be_bytes());
    table[28..32].copy_from_slice(&size.to_be_bytes());
    // 装置初期化のときの、領域が無い状態の表も、実物と同じ位置に残す
    table[0x100..0x104].copy_from_slice(b"X68K");
    table[0x104..0x108].copy_from_slice(&start.to_be_bytes());
    table[0x108..0x10C].copy_from_slice(&last_kb.to_be_bytes());
    table[0x10C..0x110].copy_from_slice(&last_kb.to_be_bytes());
    put(file, 0x800, &table)?;
    put(file, 0xC00, part(f, SCSI_DRIVER))?;

    // 領域の先頭：ディスクの形（1024 バイト/セクタ、FAT 2 本、ルート 512 個）
    let mut boot = vec![0u8; 1024];
    boot[..SCSI_BOOT.1].copy_from_slice(part(f, SCSI_BOOT));
    boot[0x12..0x14].copy_from_slice(&1024u16.to_be_bytes());
    boot[0x14] = spc as u8;
    boot[0x15] = 2;
    boot[0x16..0x18].copy_from_slice(&1u16.to_be_bytes());
    boot[0x18..0x1A].copy_from_slice(&512u16.to_be_bytes());
    boot[0x1A..0x1C].copy_from_slice(&0u16.to_be_bytes());
    boot[0x1C] = media;
    boot[0x1D] = fat as u8;
    boot[0x1E..0x22].copy_from_slice(&size.to_be_bytes());
    boot[0x22..0x26].copy_from_slice(&start.to_be_bytes());
    let base = start as u64 * 1024;
    put(file, base, &boot)?;
    for n in 0..2u64 {
        put(file, base + (1 + n * fat as u64) * 1024, &[media, 0xFF, 0xFF, 0xFF])?;
    }
    file.flush()
}

/// SASI のイメージ（HDF）を作る。megabytes は 10・20・40。→ フォーマットしたか
pub fn create_sasi(path: &Path, megabytes: u32, format_x: Option<&[u8]>) -> io::Result<bool> {
    // （全体のセクタ数、表に書く最大のセクタ数、領域のセクタ数、領域の 1024 バイト単位の大きさ、FAT のセクタ数）。セクタは 256 バイト
    let (total, max, size, sectors, fat): (u32, u32, u32, u16, u8) = match megabytes {
        40.. => (162_096, 175_296, 162_040, 40_510, 80),
        20..=39 => (81_048, 87_648, 81_000, 20_250, 40),
        _ => (40_788, 44_880, 40_750, 10_187, 20),
    };
    let start: u32 = 33;
    let mut file = File::create(path)?;
    file.set_len(total as u64 * 256)?;
    let Some(f) = format_x else { return Ok(false) };
    put(&mut file, 0, part(f, SASI_IPL))?;

    let mut table = vec![0u8; 256];
    table[..4].copy_from_slice(b"X68K");
    table[4..8].copy_from_slice(&total.to_be_bytes());
    table[8..12].copy_from_slice(&total.to_be_bytes());
    table[12..16].copy_from_slice(&max.to_be_bytes());
    table[16..24].copy_from_slice(b"Human68k");
    table[24..28].copy_from_slice(&start.to_be_bytes());
    table[28..32].copy_from_slice(&size.to_be_bytes());
    put(&mut file, 0x400, &table)?;

    // 領域の先頭：ディスクの形（1024 バイト/セクタ、1 セクタ/クラスタ、FAT 2 本、ルート 512 個、メディア $F8）
    let mut boot = vec![0u8; 1024];
    boot[..SASI_BOOT.1].copy_from_slice(part(f, SASI_BOOT));
    boot[0x1A..0x1C].copy_from_slice(&sectors.to_be_bytes());
    boot[0x1C] = 0xF8;
    boot[0x1D] = fat;
    boot[0x1E..0x22].copy_from_slice(&start.to_be_bytes());
    let base = start as u64 * 256;
    put(&mut file, base, &boot)?;
    for n in 0..2u64 {
        put(&mut file, base + (1 + n * fat as u64) * 1024, &[0xF8, 0xFF, 0xFF, 0xFF])?;
    }
    file.flush()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scsi_geometry_fits_fat16() {
        for mb in [10, 20, 40, 100, 500, 1024, 2048, 4096] {
            let (total, start, size, spc, fat) = scsi_geometry(mb);
            assert!(start + size <= total && fat <= 255 && spc.is_power_of_two());
            let clusters = (size - 1 - 2 * fat - 16) / spc;
            assert!(clusters > 4085 && clusters <= 65520, "{mb} MB: {clusters}");
            assert!((clusters + 2) * 2 <= fat * 1024);
        }
        // 4 GB は、実物の FORMAT が作る形と同じ
        assert_eq!(scsi_geometry(4096), (4_194_304, 32, 4_193_280, 64, 128));
    }

    /// Human68k 3.02 の FORMAT が、最大の容量で確保したときの形と同じ
    #[test]
    fn mo_geometry_matches_format() {
        let g = |i: usize| mo_geometry(crate::scsi::MO_SIZES[i].1);
        assert_eq!(g(0), (121 * 1024, 2, 122));
        assert_eq!(g(1), (217 * 1024, 4, 110));
        assert_eq!(g(2), (508 * 1024, 8, 128));
    }

    /// 640 MB の MO は、システムディスクがなくても FAT16 で作れる
    #[test]
    fn mo_640_is_fat16() {
        let (p, len) = (std::env::temp_dir().join("x68k_mo640_test.mos"), crate::scsi::MO_SIZES[3].1);
        assert!(create_mo(&p, len, None).unwrap());
        let (size, mut d) = (std::fs::metadata(&p).unwrap().len(), vec![0u8; 40 * 2048]);
        std::io::Read::read_exact(&mut File::open(&p).unwrap(), &mut d).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(size, len);
        assert_eq!((&d[11..14], d[22], &d[510..512]), (&[0x00, 0x08, 8][..], 38, &[0x55, 0xAA][..]));
        assert_eq!((&d[2048..2052], &d[39 * 2048..39 * 2048 + 4]), (&[0xF0, 0xFF, 0xFF, 0xFF][..], &[0xF0, 0xFF, 0xFF, 0xFF][..]));
    }

    /// システムディスクが手元にあるときだけ：作ったイメージに印と領域の表が入る
    #[test]
    fn formatted_images_have_partition() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("disks");
        let Some(f) = find_format_x(&[src]) else { return };
        let dir = std::env::temp_dir();
        let (a, b) = (dir.join("x68k_hdformat_test.hds"), dir.join("x68k_hdformat_test.hdf"));
        assert!(create_scsi(&a, 10, Some(&f)).unwrap());
        assert!(create_sasi(&b, 10, Some(&f)).unwrap());
        let (x, y) = (std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
        let _ = (std::fs::remove_file(&a), std::fs::remove_file(&b));
        assert_eq!((x.len(), y.len()), (10 * 1024 * 1024, 10_441_728));
        assert_eq!((&x[..8], &x[0x800..0x804], &x[0x8400..0x8404]), (&b"X68SCSI1"[..], &b"X68K"[..], &[0xF7, 0xFF, 0xFF, 0xFF][..]));
        assert_eq!((&y[0x400..0x404], &y[33 * 256 + 1024..33 * 256 + 1028]), (&b"X68K"[..], &[0xF8, 0xFF, 0xFF, 0xFF][..]));
    }
}
