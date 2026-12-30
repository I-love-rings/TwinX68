//! フロッピーディスクイメージ。XDF / HDM（生イメージ）、DIM（ヘッダ付き）、D88（セクタごとの情報付き）を扱う。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Default)]
pub struct Sector {
    pub c: u8,
    pub h: u8,
    pub r: u8,
    pub n: u8,
    pub data: Vec<u8>,
    /// 読んだときの状態（D88 の値）。0 = 正常、$A0 = ID の CRC エラー、$B0 = データの CRC エラー、
    /// $E0 = ID が無い、$F0 = データが無い。D88 以外ではいつも 0。
    pub status: u8,
    /// 削除データ（DDAM）のセクタ
    pub deleted: bool,
    /// 記録密度（D88 の値。$00 = 倍密度、$40 = 単密度）
    pub density: u8,
}

pub const ST_ID_CRC: u8 = 0xA0;
pub const ST_DATA_CRC: u8 = 0xB0;
pub const ST_NO_ID: u8 = 0xE0;
pub const ST_NO_DATA: u8 = 0xF0;

/// D88 のヘッダの大きさ（トラックの表が 164 個のもの。160 個の古い形もある）
const D88_HEADER: usize = 0x2B0;
const D88_TRACKS: usize = 164;

#[derive(Clone, Default)]
pub struct Track {
    pub sectors: Vec<Sector>,
    /// DIM でイメージに入っているトラックかどうか
    pub present: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Media {
    /// 2HD 1024 バイト × 8 セクタ × 77 シリンダ（X68000 標準）
    Hd2,
    /// 2HS 1024 × 9
    Hs2,
    /// 2HC 512 × 15
    Hc2,
    /// 2HDE 1024 × 9
    Hde2,
    /// 2HQ 512 × 18（1.44MB）
    Hq2,
    /// 2DD 512 × 9（720KB）
    Dd9,
    /// 2DD 512 × 8（640KB）
    Dd8,
}

impl Media {
    fn spt(self) -> usize {
        match self {
            Media::Hd2 => 8,
            Media::Hs2 | Media::Hde2 | Media::Dd9 => 9,
            Media::Hc2 => 15,
            Media::Hq2 => 18,
            Media::Dd8 => 8,
        }
    }
    fn n(self) -> u8 {
        match self {
            Media::Hd2 | Media::Hs2 | Media::Hde2 => 3,
            _ => 2,
        }
    }
    fn cyls(self) -> usize {
        match self {
            Media::Hd2 | Media::Hs2 | Media::Hde2 => 77,
            _ => 80,
        }
    }
    pub fn is_2dd(self) -> bool {
        matches!(self, Media::Dd9 | Media::Dd8)
    }
    pub fn name(self) -> &'static str {
        match self {
            Media::Hd2 => "2HD",
            Media::Hs2 => "2HS",
            Media::Hc2 => "2HC",
            Media::Hde2 => "2HDE",
            Media::Hq2 => "2HQ",
            Media::Dd9 => "2DD(9)",
            Media::Dd8 => "2DD(8)",
        }
    }
    fn dim_type(self) -> u8 {
        match self {
            Media::Hd2 => 0,
            Media::Hs2 => 1,
            Media::Hc2 => 2,
            Media::Hde2 => 3,
            Media::Hq2 => 9,
            _ => 0,
        }
    }
    fn track_bytes(self) -> usize {
        self.spt() * (128usize << self.n())
    }
    /// セクタ ID。2HS と 2HDE は ID の付け方が特殊。
    fn id(self, cyl: usize, head: usize, idx: usize) -> (u8, u8, u8, u8) {
        let (c, mut h, mut r) = (cyl as u8, head as u8, idx as u8 + 1);
        match self {
            Media::Hs2 => {
                if !(cyl == 0 && head == 0 && idx == 0) {
                    r = idx as u8 + 10;
                }
            }
            Media::Hde2 => {
                if !(cyl == 0 && head == 0 && idx == 0) {
                    h |= 0x80;
                }
            }
            _ => {}
        }
        (c, h, r, self.n())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Raw,
    Dim,
    D88,
}

pub struct Disk {
    pub path: PathBuf,
    pub media: Media,
    format: Format,
    dim_header: Vec<u8>,
    /// D88 で、1 枚目のあとに続いていたデータ（複数枚を 1 つにまとめたファイル）。そのまま書き戻す。
    d88_tail: Vec<u8>,
    pub tracks: Vec<Track>,
    pub write_protect: bool,
    pub dirty: bool,
}

fn make_track(media: Media, t: usize, data: Option<&[u8]>) -> Track {
    let (cyl, head) = (t / 2, t % 2);
    let size = 128usize << media.n();
    let mut sectors = Vec::with_capacity(media.spt());
    for i in 0..media.spt() {
        let (c, h, r, n) = media.id(cyl, head, i);
        let d = match data {
            Some(b) => b[i * size..(i + 1) * size].to_vec(),
            None => vec![0xE5; size],
        };
        sectors.push(Sector { c, h, r, n, data: d, ..Default::default() });
    }
    Track { sectors, present: data.is_some() }
}

impl Disk {
    pub fn load(path: &Path) -> io::Result<Disk> {
        let data = fs::read(path)?;
        let ro = fs::metadata(path).map(|m| m.permissions().readonly()).unwrap_or(false);
        let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
        if matches!(ext.as_str(), "d88" | "88d" | "d68" | "d77") {
            return Self::load_d88(path, &data, ro);
        }
        if ext == "dim" {
            if data.len() < 256 {
                return Err(bad("DIM のヘッダがありません"));
            }
            let media = match data[0] {
                0 => Media::Hd2,
                1 => Media::Hs2,
                2 => Media::Hc2,
                3 => Media::Hde2,
                9 => Media::Hq2,
                _ => return Err(bad("対応していない DIM の種類です")),
            };
            let tb = media.track_bytes();
            let mut tracks = Vec::new();
            let mut pos = 256;
            for t in 0..170 {
                if data[1 + t] != 0 && pos + tb <= data.len() {
                    tracks.push(make_track(media, t, Some(&data[pos..pos + tb])));
                    pos += tb;
                } else {
                    tracks.push(make_track(media, t, None));
                }
            }
            return Ok(Disk {
                path: path.to_path_buf(),
                media,
                format: Format::Dim,
                dim_header: data[..256].to_vec(),
                d88_tail: Vec::new(),
                tracks,
                write_protect: ro,
                dirty: false,
            });
        }
        let media = match data.len() {
            1_261_568 => Media::Hd2,
            1_474_560 => Media::Hq2,
            1_228_800 => Media::Hc2,
            737_280 => Media::Dd9,
            655_360 => Media::Dd8,
            1_419_264 => Media::Hs2,
            _ => return Err(bad("ディスクイメージの大きさが想定外です")),
        };
        let tb = media.track_bytes();
        let tracks = (0..media.cyls() * 2).map(|t| make_track(media, t, Some(&data[t * tb..(t + 1) * tb]))).collect();
        Ok(Disk {
            path: path.to_path_buf(),
            media,
            format: Format::Raw,
            dim_header: Vec::new(),
            d88_tail: Vec::new(),
            tracks,
            write_protect: ro,
            dirty: false,
        })
    }

    /// D88 を読む。複数枚が入っているファイルは 1 枚目を使う。
    fn load_d88(path: &Path, data: &[u8], ro: bool) -> io::Result<Disk> {
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
        if data.len() < 0x2A0 {
            return Err(bad("D88 のヘッダがありません"));
        }
        let le32 = |o: usize| u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]]) as usize;
        let le16 = |o: usize| u16::from_le_bytes([data[o], data[o + 1]]) as usize;
        let size = le32(0x1C);
        if size < 0x2A0 || size > data.len() {
            return Err(bad("D88 のヘッダにある大きさが、ファイルと合いません"));
        }
        // トラックの表は、いちばん手前のトラックの位置までで終わる（160 個の古い形と 164 個の形がある）
        let mut table_end = D88_HEADER.min(size);
        for t in 0..D88_TRACKS {
            let o = 0x20 + t * 4;
            if o + 4 > table_end {
                break;
            }
            let p = le32(o);
            if p >= 0x2A0 && p < table_end {
                table_end = p;
            }
        }
        let count = (table_end - 0x20) / 4;
        let mut tracks = Vec::with_capacity(D88_TRACKS);
        for t in 0..D88_TRACKS {
            let mut sectors = Vec::new();
            let mut p = if t < count { le32(0x20 + t * 4) } else { 0 };
            if p != 0 && p + 16 <= size {
                let total = le16(p + 4).clamp(1, 255);
                for _ in 0..total {
                    if p + 16 > size {
                        break;
                    }
                    let len = le16(p + 14);
                    if p + 16 + len > size {
                        break;
                    }
                    sectors.push(Sector {
                        c: data[p],
                        h: data[p + 1],
                        r: data[p + 2],
                        n: data[p + 3],
                        density: data[p + 6],
                        deleted: data[p + 7] != 0,
                        status: data[p + 8],
                        data: data[p + 16..p + 16 + len].to_vec(),
                    });
                    p += 16 + len;
                }
            }
            let present = !sectors.is_empty();
            tracks.push(Track { sectors, present });
        }
        // 書き戻すときの生イメージ用の形は使わないが、種類はトラック 0 の並びから決めておく
        let first = tracks.iter().find(|t| !t.sectors.is_empty());
        let (n, spt) = first.map(|t| (t.sectors[0].n, t.sectors.len())).unwrap_or((3, 8));
        let media = if data[0x1B] == 0x20 {
            match (n, spt) {
                (3, 9) => Media::Hs2,
                (3, _) => Media::Hd2,
                (_, 18) => Media::Hq2,
                (2, _) => Media::Hc2,
                _ => Media::Hd2,
            }
        } else if spt == 8 {
            Media::Dd8
        } else {
            Media::Dd9
        };
        Ok(Disk {
            path: path.to_path_buf(),
            media,
            format: Format::D88,
            dim_header: data[..0x20].to_vec(),
            d88_tail: data[size..].to_vec(),
            tracks,
            write_protect: ro || data[0x1A] != 0,
            dirty: false,
        })
    }

    /// いまの内容を DIM の形にする。返すのは（ファイルの中身、種類の名前、並べ直したトラックの数）。
    ///
    /// DIM は「どのトラックも同じ大きさのセクタが決まった数だけ並ぶ」ディスクしか表せない。D88 にしか書けない
    /// 情報（セクタ長の混在、標準と違う ID、エラーや削除マークのついたセクタ、途中の未フォーマットのトラック）が
    /// あるときは、理由を返して変換しない。
    pub fn to_dim(&self) -> Result<(Vec<u8>, &'static str, usize), String> {
        if self.media.is_2dd() {
            return Err("2DD は DIM で表せません".into());
        }
        let cands: &[Media] = if self.format == Format::D88 { &[Media::Hd2, Media::Hs2, Media::Hde2, Media::Hc2, Media::Hq2] } else { std::slice::from_ref(&self.media) };
        let used = |t: &Track| t.present && !t.sectors.is_empty();
        let Some(last) = self.tracks.iter().rposition(used) else {
            return Err("トラックが 1 本もありません".into());
        };
        if last >= 170 {
            return Err("トラックが 170 本を超えています".into());
        }
        let mut why = String::new();
        'media: for &m in cands {
            let size = 128usize << m.n();
            let mut out = vec![0u8; 256];
            let mut reordered = 0;
            for (t, track) in self.tracks.iter().enumerate().take(last + 1) {
                if !used(track) {
                    if self.format != Format::D88 {
                        continue;
                    }
                    why = format!("トラック {t} が未フォーマットです");
                    continue 'media;
                }
                if track.sectors.len() != m.spt() {
                    if why.is_empty() || t > 0 {
                        why = format!("トラック {t} のセクタ数が {} 個です（{} は {} 個）", track.sectors.len(), m.name(), m.spt());
                    }
                    continue 'media;
                }
                let mut in_order = true;
                for i in 0..m.spt() {
                    let id = m.id(t / 2, t % 2, i);
                    let Some(k) = track.sectors.iter().position(|s| (s.c, s.h, s.r, s.n) == id) else {
                        if why.is_empty() || t > 0 {
                            why = format!("トラック {t} に ID C={} H={} R={} N={} のセクタがありません（{} の並びではない）", id.0, id.1, id.2, id.3, m.name());
                        }
                        continue 'media;
                    };
                    let sec = &track.sectors[k];
                    if sec.status != 0 || sec.deleted || sec.density != 0 || sec.data.len() != size {
                        why = format!("トラック {t} の R={} のセクタにエラー・削除マークなどの情報があります", id.2);
                        continue 'media;
                    }
                    in_order &= k == i;
                    out.extend_from_slice(&sec.data);
                }
                reordered += !in_order as usize;
                out[1 + t] = 1;
            }
            out[0] = m.dim_type();
            out[0xAB..0xAB + 13].copy_from_slice(b"DIFC HEADER  ");
            // 標準のシリンダ数（2HD は 77、ほかは 80）を超えるトラックがあるときの印
            let std_tracks = if m == Media::Hd2 { 154 } else { 160 };
            out[0xFF] = (last >= std_tracks) as u8;
            return Ok((out, m.name(), reordered));
        }
        Err(why)
    }

    /// 2 つのイメージの中身（セクタの ID とデータ）が同じかどうか。セクタの並び順の違いは見ない。
    pub fn same_content(&self, other: &Disk) -> bool {
        fn used(t: Option<&Track>) -> Option<&Vec<Sector>> {
            t.filter(|t| t.present && !t.sectors.is_empty()).map(|t| &t.sectors)
        }
        (0..self.tracks.len().max(other.tracks.len())).all(|t| match (used(self.tracks.get(t)), used(other.tracks.get(t))) {
            (None, None) => true,
            (Some(a), Some(b)) => a.len() == b.len() && a.iter().all(|x| b.iter().any(|y| (x.c, x.h, x.r, x.n) == (y.c, y.h, y.r, y.n) && x.data == y.data)),
            _ => false,
        })
    }

    /// 中身の指紋（64 ビットの FNV-1a）。イメージの形式やセクタの並び順が違っても、中身が同じなら同じ値になる。
    /// 1 種類の値で埋まったセクタ（使っていないところ）は数えないので、トラックが省かれた DIM と、
    /// 全部のトラックを持つ XDF・HDM でも同じ値になる。
    pub fn content_hash(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mut eat = |b: &[u8]| {
            for &x in b {
                h ^= x as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        for (t, tr) in self.tracks.iter().enumerate() {
            if !tr.present {
                continue;
            }
            let mut order: Vec<&Sector> = tr.sectors.iter().filter(|s| s.data.first().map(|&f| s.data.iter().any(|&x| x != f)).unwrap_or(false)).collect();
            order.sort_by_key(|s| (s.c, s.h, s.r, s.n));
            for s in order {
                eat(&(t as u16).to_le_bytes());
                eat(&[s.c, s.h, s.r, s.n]);
                eat(&s.data);
            }
        }
        h
    }

    /// 起動セクタがあるか（先頭の 1 バイトが $60＝BRA 命令）。無いディスクは、IPL ROM が排出して次のドライブを試す。
    pub fn bootable(&self) -> bool {
        let first = self.tracks.first().and_then(|t| t.sectors.iter().min_by_key(|s| s.r));
        first.and_then(|s| s.data.first()) == Some(&0x60)
    }

    /// 起動ディスクに入っている Human68k の版（3.02 なら (3, 2)）。
    /// ルートディレクトリに HUMAN.SYS があり、起動メッセージ（「Human68k for X68000 … version 2.03」）が
    /// 見つかったときだけ返す。
    pub fn human_version(&self) -> Option<(u8, u8)> {
        let mut img: Vec<u8> = Vec::new();
        for tr in &self.tracks {
            let mut order: Vec<&Sector> = tr.sectors.iter().collect();
            order.sort_by_key(|s| s.r);
            for s in order {
                img.extend_from_slice(&s.data);
            }
        }
        // ルートディレクトリ（先頭の 16KB のどこか）に HUMAN.SYS の登録があるか（小文字の human.sys もある）
        let head = &img[..img.len().min(0x4000)];
        if !head.chunks_exact(32).any(|e| e[..11].eq_ignore_ascii_case(b"HUMAN   SYS")) {
            return None;
        }
        const KEY: &[u8] = b"Human68k for X680";
        const VER: &[u8] = b"version ";
        let mut at = 0;
        while let Some(i) = img[at..].windows(KEY.len()).position(|w| w == KEY) {
            let start = at + i;
            let tail = &img[start..img.len().min(start + 48)];
            if let Some(v) = tail.windows(VER.len()).position(|w| w == VER) {
                let d = &tail[v + VER.len()..];
                if d.len() >= 4 && d[0].is_ascii_digit() && d[1] == b'.' && d[2].is_ascii_digit() && d[3].is_ascii_digit() {
                    return Some((d[0] - b'0', (d[2] - b'0') * 10 + (d[3] - b'0')));
                }
            }
            at = start + KEY.len();
        }
        None
    }

    /// 2HD の空のディスクイメージを作る。Human68k の FORMAT を済ませたのと同じ状態（空き 1221K）にしてある。
    /// 拡張子が dim なら DIM（256 バイトのヘッダつき）、それ以外はヘッダなし（xdf）。
    pub fn create_blank(path: &Path) -> io::Result<()> {
        Self::create_blank_boot(path, None)
    }

    /// 空のディスクイメージを作る。`boot` に Human68k のシステムディスクの起動セクタ（1024 バイト）を渡すと、それを先頭に置く。
    /// 実機の FORMAT が作るディスクと同じで、あとから HUMAN.SYS を入れれば（SYS コマンドなど）起動できるようになる。
    /// 渡さなければ「システムの入っていないディスクです」と出すだけの自前の起動セクタになり、HUMAN.SYS を入れても起動できない。
    pub fn create_blank_boot(path: &Path, boot: Option<&[u8]>) -> io::Result<()> {
        let dim = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("dim"));
        let mut img = Self::blank_image(dim);
        let off = if dim { 256 } else { 0 };
        if let Some(b) = boot.filter(|b| b.len() == 1024 && b[0x0B..0x1C] == img[off + 0x0B..off + 0x1C]) {
            img[off..off + 1024].copy_from_slice(b);
        }
        fs::write(path, img)
    }

    fn blank_image(dim: bool) -> Vec<u8> {
        const SEC: usize = 1024;
        let mut body = vec![0xE5u8; 1_261_568];
        // 先頭のセクタ：分岐、名前、ディスクの形（1024 バイト × 1232 セクタ、FAT 2 セクタ × 2 本、ルート 192 個、メディア $FE）
        let boot = &mut body[..SEC];
        boot.fill(0);
        boot[..0x0B].copy_from_slice(&[0x60, 0x3C, 0x90, b'X', b'6', b'8', b'I', b'P', b'L', b'3', b'0']);
        boot[0x0B..0x1C].copy_from_slice(&[0x00, 0x04, 0x01, 0x01, 0x00, 0x02, 0xC0, 0x00, 0xD0, 0x04, 0xFE, 0x02, 0x00, 0x08, 0x00, 0x02, 0x00]);
        boot[0x2B..0x3E].copy_from_slice(b"           FAT12   ");
        // このディスクから起動しようとしたときのための、自前の短いプログラム（文字を出して止まる）：
        //   lea msg(pc),a1 / moveq #$21,d0 (_B_PRINT) / trap #15 / bra.s *
        boot[0x3E..0x48].copy_from_slice(&[0x43, 0xFA, 0x00, 0x08, 0x70, 0x21, 0x4E, 0x4F, 0x60, 0xFE]);
        // 「システムの入っていないディスクです」（シフト JIS）
        let msg: [u8; 34] = [
            0x83, 0x56, 0x83, 0x58, 0x83, 0x65, 0x83, 0x80, 0x82, 0xCC, 0x93, 0xFC, 0x82, 0xC1, 0x82, 0xC4, 0x82, 0xA2, 0x82, 0xC8, 0x82, 0xA2, 0x83, 0x66, 0x83, 0x42, 0x83, 0x58, 0x83, 0x4E, 0x82,
            0xC5, 0x82, 0xB7,
        ];
        boot[0x48..0x48 + msg.len()].copy_from_slice(&msg);
        // FAT（2 本）とルートディレクトリを空にする
        body[SEC..11 * SEC].fill(0);
        for fat in [SEC, 3 * SEC] {
            body[fat..fat + 3].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
        }
        let mut out = Vec::with_capacity(256 + body.len());
        if dim {
            // 種類は 2HD（0）。154 本のトラックすべてに「データあり」の印を付ける
            let mut h = [0u8; 256];
            h[1..1 + 154].fill(1);
            h[0xAB..0xAB + 13].copy_from_slice(b"DIFC HEADER  ");
            out.extend_from_slice(&h);
        }
        out.extend_from_slice(&body);
        out
    }

    pub fn track(&self, cyl: usize, head: usize) -> Option<&Track> {
        self.tracks.get(cyl * 2 + head)
    }

    pub fn track_mut(&mut self, cyl: usize, head: usize) -> Option<&mut Track> {
        self.tracks.get_mut(cyl * 2 + head)
    }

    pub fn max_cyl(&self) -> usize {
        self.tracks.len() / 2
    }

    /// 変更があればファイルへ書き戻す
    pub fn flush(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if self.format == Format::D88 {
            let out = self.d88_bytes();
            fs::write(&self.path, out)?;
            self.dirty = false;
            return Ok(());
        }
        let tb = self.media.track_bytes();
        let size = 128usize << self.media.n();
        let mut out = Vec::new();
        let track_bytes = |t: &Track, out: &mut Vec<u8>| {
            let mut buf = vec![0xE5u8; tb];
            for (i, s) in t.sectors.iter().enumerate().take(tb / size) {
                let n = s.data.len().min(size);
                buf[i * size..i * size + n].copy_from_slice(&s.data[..n]);
            }
            out.extend_from_slice(&buf);
        };
        match self.format {
            Format::Raw => {
                for t in &self.tracks {
                    track_bytes(t, &mut out);
                }
            }
            Format::D88 => {}
            Format::Dim => {
                let mut h = self.dim_header.clone();
                h[0] = self.media.dim_type();
                for (i, t) in self.tracks.iter().enumerate().take(170) {
                    h[1 + i] = t.present as u8;
                }
                out.extend_from_slice(&h);
                for t in self.tracks.iter().take(170) {
                    if t.present {
                        track_bytes(t, &mut out);
                    }
                }
            }
        }
        fs::write(&self.path, out)?;
        self.dirty = false;
        Ok(())
    }

    /// いまの内容を D88 の形にする
    fn d88_bytes(&self) -> Vec<u8> {
        let mut out = vec![0u8; D88_HEADER];
        out[..0x20].copy_from_slice(&self.dim_header[..0x20]);
        for (t, track) in self.tracks.iter().enumerate().take(D88_TRACKS) {
            if track.sectors.is_empty() {
                continue;
            }
            let pos = out.len() as u32;
            out[0x20 + t * 4..0x24 + t * 4].copy_from_slice(&pos.to_le_bytes());
            let total = track.sectors.len() as u16;
            for s in &track.sectors {
                let mut h = [0u8; 16];
                h[0] = s.c;
                h[1] = s.h;
                h[2] = s.r;
                h[3] = s.n;
                h[4..6].copy_from_slice(&total.to_le_bytes());
                h[6] = s.density;
                h[7] = if s.deleted { 0x10 } else { 0 };
                h[8] = s.status;
                h[14..16].copy_from_slice(&(s.data.len() as u16).to_le_bytes());
                out.extend_from_slice(&h);
                out.extend_from_slice(&s.data);
            }
        }
        let size = out.len() as u32;
        out[0x1C..0x20].copy_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&self.d88_tail);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        let mut out = vec![0u8; D88_HEADER];
        out[..4].copy_from_slice(b"TEST");
        out[0x1B] = 0x20;
        for t in 0..4usize {
            let pos = out.len() as u32;
            out[0x20 + t * 4..0x24 + t * 4].copy_from_slice(&pos.to_le_bytes());
            for r in 1..=8u8 {
                let mut h = [0u8; 16];
                h[0] = (t / 2) as u8;
                h[1] = (t % 2) as u8;
                h[2] = r;
                h[3] = 3;
                h[4] = 8;
                if t == 3 && r == 5 {
                    h[8] = ST_DATA_CRC;
                }
                if t == 2 && r == 2 {
                    h[7] = 0x10;
                }
                h[14..16].copy_from_slice(&1024u16.to_le_bytes());
                out.extend_from_slice(&h);
                out.extend(std::iter::repeat(t as u8 * 16 + r).take(1024));
            }
        }
        let size = out.len() as u32;
        out[0x1C..0x20].copy_from_slice(&size.to_le_bytes());
        out
    }

    #[test]
    fn d88_round_trip() {
        let data = sample();
        let d = Disk::load_d88(Path::new("x.d88"), &data, false).unwrap();
        assert!(d.media == Media::Hd2);
        assert_eq!(d.tracks.len(), D88_TRACKS);
        assert_eq!(d.track(1, 1).unwrap().sectors[4].status, ST_DATA_CRC);
        assert!(d.track(1, 0).unwrap().sectors[1].deleted);
        assert_eq!(d.track(0, 1).unwrap().sectors[7].data[0], 16 + 8);
        assert!(d.track(2, 0).unwrap().sectors.is_empty());
        assert_eq!(d.d88_bytes(), data);
    }

    #[test]
    fn blank_dim_loads_as_2hd() {
        // 空の DIM は、読み込むと 2HD の 77 シリンダ × 2 面 × 8 セクタになり、書き戻しても同じ中身になる
        let dir = std::env::temp_dir().join(format!("x68k_blank_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("new.dim");
        Disk::create_blank(&p).unwrap();
        let d = Disk::load(&p).unwrap();
        assert!(d.format == Format::Dim);
        assert!(d.media == Media::Hd2);
        assert_eq!(d.tracks.iter().filter(|t| t.present && t.sectors.len() == 8).count(), 154);
        // 先頭はディスクの形の情報、FAT は空（先頭 3 バイトだけ）、ルートは空、データの領域は 0xE5
        let sec = |n: usize| &d.tracks[n / 8].sectors[n % 8].data;
        assert_eq!(&sec(0)[..0x1C], &[0x60, 0x3C, 0x90, b'X', b'6', b'8', b'I', b'P', b'L', b'3', b'0', 0, 4, 1, 1, 0, 2, 0xC0, 0, 0xD0, 4, 0xFE, 2, 0, 8, 0, 2, 0]);
        for fat in [1, 3] {
            assert_eq!(&sec(fat)[..4], &[0xFE, 0xFF, 0xFF, 0]);
            assert!(sec(fat)[3..].iter().chain(sec(fat + 1).iter()).all(|&b| b == 0));
        }
        assert!((5..11).all(|n| sec(n).iter().all(|&b| b == 0)));
        assert!((11..1232).all(|n| sec(n).len() == 1024 && sec(n).iter().all(|&b| b == 0xE5)));
        let (dim, media, _) = d.to_dim().unwrap();
        assert_eq!(media, "2HD");
        assert_eq!(dim, std::fs::read(&p).unwrap());
        // 拡張子が xdf なら、ヘッダなしの 1,261,568 バイト
        let x = dir.join("new.xdf");
        Disk::create_blank(&x).unwrap();
        assert_eq!(std::fs::metadata(&x).unwrap().len(), 1_261_568);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn d88_to_dim() {
        // エラーや削除マークのついたセクタがあると、DIM では表せない
        let data = sample();
        let d = Disk::load_d88(Path::new("x.d88"), &data, false).unwrap();
        assert!(d.to_dim().is_err());
        // 印を外し、セクタの並びを 1 か所入れ替えたもの
        let mut d = d;
        d.tracks[3].sectors[4].status = 0;
        d.tracks[2].sectors[1].deleted = false;
        d.tracks[1].sectors.swap(0, 7);
        let (dim, media, reordered) = d.to_dim().unwrap();
        assert_eq!((media, reordered), ("2HD", 1));
        assert_eq!(dim.len(), 256 + 4 * 8 * 1024);
        assert_eq!(&dim[..6], &[0, 1, 1, 1, 1, 0]);
        assert_eq!(&dim[0xAB..0xAB + 13], b"DIFC HEADER  ");
        assert_eq!(dim[0xFF], 0);
        // 中身は番号順に並ぶ
        assert_eq!(dim[256], 1);
        assert_eq!(dim[256 + 8 * 1024], 16 + 1);
        assert_eq!(dim[256 + 8 * 1024 + 7 * 1024], 16 + 8);
        // セクタの数が違うトラックがあると表せない
        d.tracks[0].sectors.pop();
        assert!(d.to_dim().is_err());
    }

    #[test]
    fn d88_keeps_following_disks() {
        let mut data = sample();
        let second = sample();
        data.extend_from_slice(&second);
        let d = Disk::load_d88(Path::new("x.d88"), &data, false).unwrap();
        assert_eq!(d.d88_tail, second);
        assert_eq!(d.d88_bytes(), data);
    }
}
