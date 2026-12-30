//! ソフトごとの動かし方の表（互換モード、書き込み禁止、メモリの大きさ）。
//!
//! フロッピーイメージを、設定を変えながら自動で起動して調べた結果を、ディスクの中身の指紋
//! （[`crate::disk::Disk::content_hash`]）で引けるようにしたもの。表は `compat_db.bin`（1 件 10 バイト：
//! 指紋 8 バイト（上位から）、印 1 バイト、メモリの上限 1 バイト。指紋の順に並べてある）で、
//! 入っているのは指紋と印だけで、ソフトの名前や中身は入っていない。

/// 互換モード（XF3・XF4・XF5 を押したまま起動）で動く
pub const XF3: u8 = 0x01;
pub const XF4: u8 = 0x02;
pub const XF5: u8 = 0x04;
/// 書き込み禁止にしないと動かない
pub const WP: u8 = 0x08;
/// その互換モードでは動かないと分かっている（XF3・XF4・XF5 の順）
pub const FAIL3: u8 = 0x10;
pub const FAIL4: u8 = 0x20;
pub const FAIL5: u8 = 0x40;
/// X68030 の通常の起動で動く
pub const NORMAL: u8 = 0x80;

/// 3 バイト目（メモリの上限）の最上位ビット：X68000・XVI では動き、X68030 では通常の起動でも互換モードでも
/// 動かないと確かめたもの
const NO_030: u8 = 0x80;

static DB: &[u8] = include_bytes!("compat_db.bin");
const REC: usize = 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pub flags: u8,
    /// これより多いメモリでは動かない（MB）。0 なら制限なし。
    pub max_ram: u8,
    /// X68000・XVI でしか動かないと確かめたもの
    pub no_030: bool,
}

fn has(d: &[u8], pat: &[u8]) -> bool {
    d.windows(pat.len()).any(|w| w == pat)
}

/// IPL ROM がフロッピーから起動するときの、起動するドライブ。ドライブ 0 が空か、起動できないディスクなら（ROM が排出する）、
/// ドライブ 1 の起動できるディスクになる。
pub fn boot_drive(fdc: &mut crate::fdc::Fdc) -> usize {
    let mut ok = |d: usize| fdc.disk_mut(d).is_some_and(|k| k.bootable());
    if !ok(0) && ok(1) {
        1
    } else {
        0
    }
}

/// OS-9/X68000 のフロッピーか。起動セクタの名前か、ディレクトリの OS9Boot で見分ける。
/// OS-9/X68000 は 68000 用のカーネルなので、68030 や 68060 では動かない。
pub fn is_os9_floppy(d: &crate::disk::Disk) -> bool {
    d.tracks.iter().take(4).flat_map(|t| t.sectors.iter()).any(|s| has(&s.data, b"OS-9/X68000") || has(&s.data, b"OS9Boo"))
}

/// OS-9/X68000 のハードディスクイメージか（領域の名前が「OS9/…」か、起動プログラムの名前で見分ける）
pub fn is_os9_harddisk(path: &std::path::Path) -> bool {
    use std::io::Read;
    let mut head = vec![0u8; 0x2400];
    let n = std::fs::File::open(path).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
    let head = &head[..n];
    (n >= 0x414 && &head[0x410..0x414] == b"OS9/") || has(head, b"OS-9/X68000 IPL")
}

/// 表の件数
pub fn len() -> usize {
    DB.len() / REC
}

pub fn lookup(hash: u64) -> Option<Info> {
    lookup_in(DB, hash)
}

fn lookup_in(db: &[u8], hash: u64) -> Option<Info> {
    let key = hash.to_be_bytes();
    let (mut lo, mut hi) = (0usize, db.len() / REC);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let r = &db[mid * REC..mid * REC + REC];
        match r[..8].cmp(&key[..]) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Some(Info { flags: r[8], max_ram: r[9] & !NO_030, no_030: r[9] & NO_030 != 0 }),
        }
    }
    None
}

impl Info {
    /// X68030 で、いまの互換モード（`key` は押したままにするキーのコード。通常の起動なら None）のままでは
    /// 動かないと分かっているとき、動く互換モードのうちいちばん速いもの（XF5 → XF4 → XF3 の順）の印を返す。
    pub fn advice(&self, key: Option<u8>) -> Option<u8> {
        let ok = self.flags & (XF3 | XF4 | XF5);
        if self.flags & NORMAL != 0 || ok == 0 {
            return None;
        }
        let best = [XF5, XF4, XF3].into_iter().find(|b| ok & b != 0)?;
        let cur = match key {
            None => return Some(best),
            Some(0x57) => XF3,
            Some(0x58) => XF4,
            Some(0x59) => XF5,
            Some(_) => return None,
        };
        // いまのモードで動くか、まだ試していないなら、何も言わない
        if ok & cur != 0 || self.flags & (cur << 4) == 0 {
            return None;
        }
        Some(best)
    }
}

/// 互換モードの印を「XF3」「XF4・XF5」のような文字にする
pub fn keys_text(mask: u8) -> String {
    let mut names = Vec::new();
    for (bit, name) in [(XF3, "XF3"), (XF4, "XF4"), (XF5, "XF5")] {
        if mask & bit != 0 {
            names.push(name);
        }
    }
    names.join("・")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_drive_skips_unbootable_disk() {
        let dir = std::env::temp_dir();
        let make = |name: &str, first: u8| {
            let p = dir.join(format!("x68k_boot_{}_{}.xdf", std::process::id(), name));
            let mut d = vec![0u8; 1261568];
            d[0] = first;
            std::fs::write(&p, d).unwrap();
            p
        };
        let (good, data) = (make("good", 0x60), make("data", 0xEB));
        // (ドライブ 0, ドライブ 1, 起動するドライブ)
        let cases = [(Some(&good), Some(&good), 0), (Some(&data), Some(&good), 1), (None, Some(&good), 1), (Some(&good), Some(&data), 0), (Some(&data), Some(&data), 0), (None, None, 0)];
        for (n, (a, b, want)) in cases.into_iter().enumerate() {
            let mut fdc = crate::fdc::Fdc::new();
            for (d, p) in [a, b].into_iter().enumerate() {
                if let Some(p) = p {
                    fdc.insert(d, crate::disk::Disk::load(p).unwrap());
                }
            }
            assert_eq!(boot_drive(&mut fdc), want, "{} 番目", n);
        }
        for p in [good, data] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn table_is_sorted() {
        assert_eq!(DB.len() % REC, 0);
        for i in 1..len() {
            assert!(DB[(i - 1) * REC..(i - 1) * REC + 8] < DB[i * REC..i * REC + 8], "{} 件目", i);
        }
    }

    #[test]
    fn finds_records() {
        let mut db = Vec::new();
        for (h, f, r) in [(5u64, XF3, 0u8), (0x1234_5678_9ABC_DEF0, WP, 2), (u64::MAX, FAIL3 | FAIL4 | FAIL5, NO_030 | 4)] {
            db.extend_from_slice(&h.to_be_bytes());
            db.extend_from_slice(&[f, r]);
        }
        assert_eq!(lookup_in(&db, 5), Some(Info { flags: XF3, max_ram: 0, no_030: false }));
        assert_eq!(lookup_in(&db, 0x1234_5678_9ABC_DEF0), Some(Info { flags: WP, max_ram: 2, no_030: false }));
        assert_eq!(lookup_in(&db, u64::MAX), Some(Info { flags: FAIL3 | FAIL4 | FAIL5, max_ram: 4, no_030: true }));
        assert_eq!(lookup_in(&db, 6), None);
        assert_eq!(lookup_in(&[], 6), None);
    }

    #[test]
    fn advises_only_when_known_to_fail() {
        let xf3 = Info { flags: XF3 | FAIL4 | FAIL5, max_ram: 0, no_030: false };
        assert_eq!(xf3.advice(None), Some(XF3));
        assert_eq!(xf3.advice(Some(0x57)), None);
        assert_eq!(xf3.advice(Some(0x59)), Some(XF3));
        // XF5 で動くものは、XF4・XF3 では試していないことがある
        let xf5 = Info { flags: XF5, max_ram: 0, no_030: false };
        assert_eq!(xf5.advice(None), Some(XF5));
        assert_eq!(xf5.advice(Some(0x57)), None);
        // 動くモードがいくつもあれば、いちばん速いもの
        let xf45 = Info { flags: FAIL3 | XF4 | XF5, max_ram: 0, no_030: false };
        assert_eq!(xf45.advice(None), Some(XF5));
        assert_eq!(xf45.advice(Some(0x57)), Some(XF5));
        assert_eq!(xf45.advice(Some(0x58)), None);
        assert_eq!(Info { flags: XF3 | XF4 | FAIL5, max_ram: 0, no_030: false }.advice(None), Some(XF4));
        assert_eq!(Info { flags: NORMAL, max_ram: 0, no_030: false }.advice(None), None);
        assert_eq!(Info { flags: FAIL3 | FAIL4 | FAIL5, max_ram: 0, no_030: false }.advice(None), None);
        assert_eq!(keys_text(XF4 | XF5), "XF4・XF5");
    }
}
