//! ステートセーブ。本体の状態をまるごと書き出して、あとで読み戻す。
//!
//! # ファイルの形
//!
//! ```text
//!  0  マジック "X68KSTAT"（8 バイト）
//!  8  形式の版番号（u32）            … STATE_VERSION
//! 12  CRC32（u32）                   … 16 バイト目から最後までの検査用
//! 16  先頭の情報の長さ（u32）
//! 20  先頭の情報（bincode）          … 機種などの設定と、フロッピーのイメージのパス
//!     本体の展開後の長さ（u64）
//!     かたまりの数（u32）
//!     かたまりごとの「展開後の長さ（u32）、圧縮後の長さ（u32）」
//!     かたまりの中身（deflate）を順に
//! ```
//!
//! 数はすべてリトルエンディアン。本体は bincode で 1 本のバイト列にしてから、いくつかのかたまりに
//! 切って別々のスレッドで圧縮する（12MB のメモリでも待たせないため）。
//!
//! # 入れるもの・入れないもの
//!
//! 入れるのは CPU、RAM、SRAM、ビデオ、各デバイスの内部状態、時刻と予定イベント。
//! ROM、ディスクイメージの中身、デバッグ用の記録、出力バッファ、ジョイスティックやキーの
//! 「いま押されている」状態、音量は入れず、読み込み時に、いま動いている本体のものを使う。
//! それぞれの構造体で `#[serde(skip)]` にしたフィールドは、[`Machine::load_state`] の中で
//! 必ず埋め直している（足したときは、ここにも手を入れること）。
//!
//! 構造体のフィールドを足したり順番を変えたりしたら、[`STATE_VERSION`] を上げる。
//!
//! 版 2 は、版 1 の「先頭の情報」と「本体」のそれぞれの後ろに、MMU の分（[`InfoExt`]・[`BodyExt`]）を
//! 足しただけのもの。前の並びは変えていないので、版 1 のステートもそのまま読める（MMU なしとして扱う）。

use crate::bus::{Config, Model, X68k};
use crate::disk::Disk;
use crate::machine::Machine;
use crate::scsi::{ScsiDiskState, Spc};
use m68k::Cpu;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"X68KSTAT";
/// ステートの形式の版番号
pub const STATE_VERSION: u32 = 5;
/// 読める中でいちばん古い版
const STATE_VERSION_MIN: u32 = 1;
/// 展開後の本体の大きさの上限（これを超える値が書いてあったら壊れているとみなす）
const MAX_RAW: u64 = 256 << 20;
/// 圧縮するかたまりの最小の大きさ
const MIN_CHUNK: usize = 1 << 20;

const ERR_BROKEN: &str = "ステートのファイルが壊れています";
const ERR_NOT_STATE: &str = "TwinX68 のステートのファイルではありません";
const ERR_VERSION: &str = "このステートは別の版の TwinX68 で保存されたものです";

/// ステートの先頭に入っている情報
#[derive(Clone, Debug)]
pub struct StateInfo {
    /// 保存したときの機種・メモリ・クロック・拡張ボード
    pub config: Config,
    /// 保存したときにドライブ 0・1 に入っていたディスクイメージのパス
    pub fd: [Option<PathBuf>; 2],
}

/// ファイルに書く形の [`StateInfo`]。パスは文字列にしておく。
#[derive(Serialize, Deserialize)]
struct InfoRepr {
    config: Config,
    fd: [Option<String>; 2],
}

/// 版 2 で先頭の情報の後ろに足したもの
#[derive(Serialize, Deserialize, Default)]
struct InfoExt {
    mmu: bool,
}

/// 版 2 で本体の後ろに足したもの
#[derive(Serialize, Deserialize, Default)]
struct BodyExt {
    mmu: m68k::MmuState,
}

/// 版 5 で本体の後ろに足したもの。CD の音楽の再生のようす（内蔵 SCSI、SCSI ボード）
#[derive(Default, Serialize, Deserialize)]
struct BodyExt5 {
    cda: [Option<crate::cdda::CdAudio>; 2],
}

/// 版 5 の本体の後ろに足したもの。無ければ既定の値にするので、版番号は変えていない（前の版の TwinX68 は読み飛ばす）
#[derive(Serialize, Deserialize)]
struct BodyExt5b {
    /// MIDI ボードの再生カウンタ
    midi_play: (i32, u64),
}

/// 版 4 で本体の後ろに足したもの
#[derive(Serialize, Deserialize, Default)]
struct BodyExt4 {
    /// スーパーバイザ領域の設定
    sv: crate::bus::SvArea,
}

/// 版 3 で先頭の情報の後ろに足したもの
#[derive(Serialize, Deserialize, Default)]
struct InfoExt3 {
    accel: crate::bus::Accel,
    himem_mb: u32,
}

/// 版 3 で本体の後ろに足したもの（書き出すとき）。[`BodyExt3`] と同じ並びにすること。
#[derive(Serialize)]
struct BodyExt3Ref<'a> {
    x4: m68k::Ext040,
    cpu_alt: &'a Option<Cpu>,
    alt_mmu: m68k::MmuState,
    accel: &'a crate::bus::AccelState,
}

/// 版 3 で本体の後ろに足したもの（読み込むとき）
#[derive(Deserialize)]
struct BodyExt3 {
    x4: m68k::Ext040,
    cpu_alt: Option<Cpu>,
    alt_mmu: m68k::MmuState,
    accel: crate::bus::AccelState,
}

/// 本体（書き出すとき）。[`Body`] と同じ並びにすること。
#[derive(Serialize)]
struct BodyRef<'a> {
    cpu: &'a Cpu,
    bus: &'a X68k,
    scsi_in: [Option<ScsiDiskState>; 8],
    scsi_ex: [Option<ScsiDiskState>; 8],
}

/// 本体（読み込むとき）
#[derive(Deserialize)]
struct Body {
    cpu: Cpu,
    bus: X68k,
    scsi_in: [Option<ScsiDiskState>; 8],
    scsi_ex: [Option<ScsiDiskState>; 8],
}

// ---- serde の補助 ----

/// 32 要素を超える固定長配列を、列として書いて配列に読み戻す（`#[serde(with = "crate::state::arr")]`）
pub(crate) mod arr {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer, T: Serialize, const N: usize>(a: &[T; N], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(a.iter())
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>, const N: usize>(d: D) -> Result<[T; N], D::Error> {
        let v = Vec::<T>::deserialize(d)?;
        let n = v.len();
        v.try_into().map_err(|_| D::Error::custom(format!("配列の長さが {} ではなく {} です", N, n)))
    }
}

/// `Box<[T; N]>` 用（`#[serde(with = "crate::state::boxed_arr")]`）
pub(crate) mod boxed_arr {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer, T: Serialize, const N: usize>(a: &Box<[T; N]>, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(a.iter())
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>, const N: usize>(d: D) -> Result<Box<[T; N]>, D::Error> {
        let v = Vec::<T>::deserialize(d)?.into_boxed_slice();
        let n = v.len();
        v.try_into().map_err(|_| D::Error::custom(format!("配列の長さが {} ではなく {} です", N, n)))
    }
}

/// 大きなバイト列を、1 バイトずつではなくひとかたまりで読み書きする（`Vec<u8>` 用）
pub(crate) mod bytes {
    use serde::de::{Error, SeqAccess, Visitor};
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(v)
    }

    struct V;

    impl<'de> Visitor<'de> for V {
        type Value = Vec<u8>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("バイト列")
        }
        fn visit_bytes<E: Error>(self, v: &[u8]) -> Result<Vec<u8>, E> {
            Ok(v.to_vec())
        }
        fn visit_byte_buf<E: Error>(self, v: Vec<u8>) -> Result<Vec<u8>, E> {
            Ok(v)
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
            let mut v = Vec::new();
            while let Some(b) = seq.next_element()? {
                v.push(b);
            }
            Ok(v)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        d.deserialize_byte_buf(V)
    }
}

/// [`bytes`] の `Box<[u8]>` 版
pub(crate) mod boxed_bytes {
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(v)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Box<[u8]>, D::Error> {
        super::bytes::deserialize(d).map(Vec::into_boxed_slice)
    }
}

// ---- ファイルの読み書き ----

fn crc32(data: &[u8]) -> u32 {
    let mut c = flate2::Crc::new();
    c.update(data);
    c.sum()
}

/// かたまりを別々のスレッドで圧縮する。戻り値は、かたまりごとの（展開後の長さ、圧縮したもの）。
fn compress_chunks(raw: &[u8]) -> Vec<(usize, Vec<u8>)> {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 8);
    let size = raw.len().div_ceil(threads).max(MIN_CHUNK);
    let one = |c: &[u8]| -> (usize, Vec<u8>) {
        let mut e = flate2::write::DeflateEncoder::new(Vec::with_capacity(c.len() / 8 + 64), flate2::Compression::fast());
        // Vec への書き込みは失敗しない
        e.write_all(c).expect("ステートの圧縮");
        (c.len(), e.finish().expect("ステートの圧縮"))
    };
    let chunks: Vec<&[u8]> = raw.chunks(size).collect();
    if chunks.len() <= 1 {
        return chunks.into_iter().map(one).collect();
    }
    std::thread::scope(|s| {
        let hs: Vec<_> = chunks.iter().map(|c| s.spawn(move || one(c))).collect();
        hs.into_iter().map(|h| h.join().expect("ステートの圧縮")).collect()
    })
}

/// 1 かたまりを、ちょうど `out` の長さに展開する。長さが合わなければ false。
fn inflate_chunk(comp: &[u8], out: &mut [u8]) -> bool {
    let mut d = flate2::read::DeflateDecoder::new(comp);
    if d.read_exact(out).is_err() {
        return false;
    }
    // 余りがあってはいけない
    let mut one = [0u8; 1];
    matches!(d.read(&mut one), Ok(0))
}

/// 小さな読み取り用のカーソル
struct Cur<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.data.len()).ok_or_else(|| ERR_BROKEN.to_string())?;
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

/// マジック・版番号・CRC を確かめて、先頭の情報と、その後ろ（本体）の位置を返す
fn parse_header(data: &[u8]) -> Result<(InfoRepr, Cur<'_>, u32, u8), String> {
    if data.len() < 8 {
        // 空のファイルや、短すぎるもの
        return Err(if !data.is_empty() && MAGIC.starts_with(data) { ERR_BROKEN } else { ERR_NOT_STATE }.to_string());
    }
    if &data[..8] != MAGIC {
        return Err(ERR_NOT_STATE.to_string());
    }
    let mut c = Cur { data, pos: 8 };
    let version = c.u32()?;
    if !(STATE_VERSION_MIN..=STATE_VERSION).contains(&version) {
        return Err(format!("{}（形式の版 {}。この TwinX68 が読めるのは版 {} まで）", ERR_VERSION, version, STATE_VERSION));
    }
    let crc = c.u32()?;
    if crc32(&data[c.pos..]) != crc {
        return Err(ERR_BROKEN.to_string());
    }
    let n = c.u32()? as usize;
    let mut bytes = c.take(n)?;
    let mut info: InfoRepr = bincode::deserialize_from(&mut bytes).map_err(|_| ERR_BROKEN.to_string())?;
    if version >= 2 {
        let ext: InfoExt = bincode::deserialize_from(&mut bytes).map_err(|_| ERR_BROKEN.to_string())?;
        info.config.mmu = ext.mmu;
    }
    if version >= 3 {
        let ext: InfoExt3 = bincode::deserialize_from(&mut bytes).map_err(|_| ERR_BROKEN.to_string())?;
        info.config.accel = ext.accel;
        info.config.himem_mb = ext.himem_mb as usize;
    }
    let flags = bytes.first().copied().unwrap_or(0);
    Ok((info, c, version, flags))
}

fn info_from(r: &InfoRepr) -> StateInfo {
    StateInfo { config: r.config.clone(), fd: [r.fd[0].as_ref().map(PathBuf::from), r.fd[1].as_ref().map(PathBuf::from)] }
}

/// ステートのデータから、先頭の情報だけを読む（本体は展開しない）
pub fn state_info(data: &[u8]) -> Result<StateInfo, String> {
    let (info, _, _, _) = parse_header(data)?;
    Ok(info_from(&info))
}

/// 本体を展開する
fn read_body(mut c: Cur<'_>) -> Result<Vec<u8>, String> {
    let broken = || ERR_BROKEN.to_string();
    let raw_len = c.u64()?;
    if raw_len > MAX_RAW {
        return Err(broken());
    }
    let n = c.u32()? as usize;
    if n > 4096 {
        return Err(broken());
    }
    let mut lens = Vec::with_capacity(n);
    let (mut raw_sum, mut comp_sum) = (0u64, 0u64);
    for _ in 0..n {
        let r = c.u32()? as usize;
        let z = c.u32()? as usize;
        raw_sum += r as u64;
        comp_sum += z as u64;
        lens.push((r, z));
    }
    if raw_sum != raw_len || comp_sum != (c.data.len() - c.pos) as u64 {
        return Err(broken());
    }
    let mut raw = vec![0u8; raw_len as usize];
    let mut jobs: Vec<(&[u8], &mut [u8])> = Vec::with_capacity(n);
    let mut rest: &mut [u8] = &mut raw;
    for &(r, z) in &lens {
        let (head, tail) = rest.split_at_mut(r);
        rest = tail;
        jobs.push((c.take(z)?, head));
    }
    let ok = if jobs.len() <= 1 {
        jobs.into_iter().all(|(z, out)| inflate_chunk(z, out))
    } else {
        std::thread::scope(|s| {
            let hs: Vec<_> = jobs.into_iter().map(|(z, out)| s.spawn(move || inflate_chunk(z, out))).collect();
            hs.into_iter().map(|h| h.join().unwrap_or(false)).fold(true, |a, b| a && b)
        })
    };
    if !ok {
        return Err(broken());
    }
    Ok(raw)
}

// ---- 説明の文 ----

fn model_name(m: Model) -> &'static str {
    match m {
        Model::X68000 => "X68000",
        Model::Xvi => "X68000 XVI",
        Model::Compact => "X68000 Compact",
        Model::X68030 => "X68030",
    }
}

fn clock_text(hz: u32) -> String {
    let t = format!("{:.1}", hz as f64 / 1e6);
    format!("{}MHz", t.strip_suffix(".0").unwrap_or(&t))
}

/// 「X68030・12MB・25MHz・数値演算プロセッサあり」のような説明
fn describe(c: &Config) -> String {
    let mut s = format!("{}・{}MB・{}", model_name(c.model), c.ram_mb, clock_text(c.clock_hz));
    if c.fpu {
        s += "・数値演算プロセッサあり";
    }
    if c.mmu {
        s += "・MMU あり";
    }
    if c.accel != crate::bus::Accel::None {
        s += "・";
        s += c.accel.name();
        if c.himem_mb > 0 {
            s += &format!("（ローカルメモリ {}MB）", c.himem_mb);
        }
    }
    if c.midi {
        s += "・MIDI ボードあり";
    }
    if c.scsi_ext {
        s += "・SCSI ボードあり";
    }
    s
}

/// 設定のどこが違うか
fn config_diff(state: &Config, cur: &Config) -> Vec<&'static str> {
    let mut v = Vec::new();
    if state.model != cur.model {
        v.push("機種");
    }
    if state.ram_mb != cur.ram_mb {
        v.push("メモリ");
    }
    if state.clock_hz != cur.clock_hz {
        v.push("CPU クロック");
    }
    if state.fpu != cur.fpu {
        v.push("数値演算プロセッサ");
    }
    if state.mmu != cur.mmu {
        v.push("CPU（MMU の有無）");
    }
    if state.accel != cur.accel {
        v.push("アクセラレータ");
    }
    if state.himem_mb != cur.himem_mb {
        v.push("ローカルメモリ");
    }
    if state.midi != cur.midi {
        v.push("MIDI ボード");
    }
    if state.scsi_ext != cur.scsi_ext {
        v.push("SCSI ボード");
    }
    v
}

fn config_error(state: &Config, cur: &Config) -> String {
    format!(
        "このステートは {} のものです。いまの本体（{}）とは、{}が違うので、読み込めません",
        describe(state),
        describe(cur),
        config_diff(state, cur).join("・")
    )
}

/// 同じファイルを指しているとみなせるか（大文字小文字と、区切りの / と \ の違いは無視する）
fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").to_lowercase();
    norm(a) == norm(b)
}

fn scsi_states(spc: &Spc) -> [Option<ScsiDiskState>; 8] {
    std::array::from_fn(|i| spc.disks[i].as_ref().map(|d| d.state()))
}

/// 巻き戻しの記録には入れない、大きなメモリ
struct Big {
    ram: Vec<u8>,
    xel: Vec<u8>,
    himem: Vec<u8>,
    tvram: Box<[u8]>,
    gvram: Box<[u16]>,
    pcg: Box<[u8]>,
    fb: Box<[u32]>,
}

impl Machine {
    /// 状態を 1 本のバイト列に並べる（圧縮する前のもの）
    fn raw_body(&self) -> Vec<u8> {
        let body = BodyRef { cpu: &self.cpu, bus: &self.bus, scsi_in: scsi_states(&self.bus.spc_in), scsi_ex: scsi_states(&self.bus.spc_ex) };
        let mut raw = Vec::with_capacity(self.bus.ram.len() + self.bus.accel.himem.len() + (8 << 20));
        bincode::serialize_into(&mut raw, &body).expect("ステートの書き出し");
        bincode::serialize_into(&mut raw, &BodyExt { mmu: self.cpu.mmu_state() }).expect("ステートの書き出し");
        let ext3 = BodyExt3Ref {
            x4: self.cpu.ext040_state(),
            cpu_alt: &self.cpu_alt,
            alt_mmu: self.cpu_alt.as_ref().map(|c| c.mmu_state()).unwrap_or_default(),
            accel: &self.bus.accel,
        };
        bincode::serialize_into(&mut raw, &ext3).expect("ステートの書き出し");
        bincode::serialize_into(&mut raw, &BodyExt4 { sv: self.bus.sv }).expect("ステートの書き出し");
        let cda = [&self.bus.spc_in, &self.bus.spc_ex].map(|s| s.disks.iter().flatten().find_map(|d| d.cd.as_ref()).map(|c| c.audio.clone()));
        bincode::serialize_into(&mut raw, &BodyExt5 { cda }).expect("ステートの書き出し");
        bincode::serialize_into(&mut raw, &BodyExt5b { midi_play: self.bus.midi.play_state() }).expect("ステートの書き出し");
        raw
    }

    /// 動作確認用：圧縮する前の状態
    pub fn debug_raw(&self) -> Vec<u8> {
        self.raw_body()
    }

    /// 巻き戻し用に、大きなメモリ（本体・拡張・ローカルのメモリ、画面のメモリ、描いた絵）を除いた状態を並べる
    pub(crate) fn snapshot_rest(&mut self) -> Vec<u8> {
        let big = self.take_big();
        let raw = self.raw_body();
        self.put_big(big);
        raw
    }

    fn take_big(&mut self) -> Big {
        let b = &mut self.bus;
        Big {
            ram: std::mem::take(&mut b.ram),
            xel: std::mem::take(&mut b.accel.xel_ram),
            himem: std::mem::take(&mut b.accel.himem),
            tvram: std::mem::take(&mut b.video.tvram),
            gvram: std::mem::take(&mut b.video.gvram),
            pcg: std::mem::take(&mut b.video.pcg),
            fb: std::mem::take(&mut b.video.fb),
        }
    }

    fn put_big(&mut self, g: Big) {
        let b = &mut self.bus;
        b.ram = g.ram;
        b.accel.xel_ram = g.xel;
        b.accel.himem = g.himem;
        b.video.tvram = g.tvram;
        b.video.gvram = g.gvram;
        b.video.pcg = g.pcg;
        b.video.fb = g.fb;
    }

    /// [`Machine::snapshot_rest`] で並べたものへ戻す。大きなメモリは、いま入っているものをそのまま使う
    /// （呼ぶ側が、先にその時点の中身へ戻しておく）。
    pub(crate) fn restore_rest(&mut self, raw: &[u8]) -> Result<(), String> {
        let cfg = self.bus.cfg.clone();
        let fd = [0, 1].map(|i| self.floppy_path(i).map(|p| p.to_string_lossy().into_owned()));
        let flags = self.bus.stock_rom() as u8 | (self.wait_loop as u8) << 1;
        self.install(raw, STATE_VERSION, flags, &cfg, &fd, true).map(|_| ())
    }

    /// いまの状態を書き出す
    pub fn save_state(&self) -> Vec<u8> {
        let info = InfoRepr { config: self.bus.cfg.clone(), fd: [0, 1].map(|i| self.floppy_path(i).map(|p| p.to_string_lossy().into_owned())) };
        // どの型も bincode で書けるものだけなので、失敗しない
        let mut info_bytes = bincode::serialize(&info).expect("ステートの書き出し");
        bincode::serialize_into(&mut info_bytes, &InfoExt { mmu: self.bus.cfg.mmu }).expect("ステートの書き出し");
        bincode::serialize_into(&mut info_bytes, &InfoExt3 { accel: self.bus.cfg.accel, himem_mb: self.bus.cfg.himem_mb as u32 }).expect("ステートの書き出し");
        // 060turbo で本体の ROM を使っているか（互換モード）。後ろに足すだけなので、前の版の TwinX68 でも読める
        // ビット 1 は、空ループを 10MHz の速さに合わせているか
        info_bytes.push(self.bus.stock_rom() as u8 | (self.wait_loop as u8) << 1);
        let raw = self.raw_body();
        let chunks = compress_chunks(&raw);

        let total: usize = chunks.iter().map(|(_, z)| z.len()).sum();
        let mut out = Vec::with_capacity(64 + info_bytes.len() + chunks.len() * 8 + total);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&STATE_VERSION.to_le_bytes());
        out.extend_from_slice(&[0; 4]); // CRC はあとで入れる
        out.extend_from_slice(&(info_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&info_bytes);
        out.extend_from_slice(&(raw.len() as u64).to_le_bytes());
        out.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
        for (r, z) in &chunks {
            out.extend_from_slice(&(*r as u32).to_le_bytes());
            out.extend_from_slice(&(z.len() as u32).to_le_bytes());
        }
        for (_, z) in &chunks {
            out.extend_from_slice(z);
        }
        let crc = crc32(&out[16..]);
        out[12..16].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// 状態を読み込む。成功したら、利用者に伝える注意書き（日本語、0 個以上）を返す。
    /// 失敗したら Err(日本語の説明) を返し、そのとき本体の状態は読み込み前のまま変えない。
    ///
    /// ステートの設定（[`StateInfo::config`]）が、いまの本体と同じでなければ読み込まない。
    /// 違うときは、先に [`state_info`] で調べて本体を作り直してから呼ぶこと。
    ///
    /// フロッピーは、ステートに記録されたパスのものに入れ替わることがある。
    /// 読み込んだあとは [`Machine::floppy_path`] で、何が入っているかを確かめること。
    pub fn load_state(&mut self, data: &[u8]) -> Result<Vec<String>, String> {
        // ここから「入れ替え」までは、失敗したらそのまま戻る（本体には触らない）
        let (info, cur, version, flags) = parse_header(data)?;
        if info.config != self.bus.cfg {
            return Err(config_error(&info.config, &self.bus.cfg));
        }
        let raw = read_body(cur)?;
        self.install(&raw, version, flags, &info.config, &info.fd, false)
    }

    /// 並べた状態（`raw`）を本体に入れる。`keep_big` なら、大きなメモリは `raw` に入っていないので、いまのものを引き継ぐ
    fn install(&mut self, raw: &[u8], version: u32, flags: u8, cfg: &crate::bus::Config, fd: &[Option<String>; 2], keep_big: bool) -> Result<Vec<String>, String> {
        // 本体、版 2 からは MMU の分、版 3 からはアクセラレータの分が、この順に並んでいる
        let mut rd: &[u8] = raw;
        let body: Body = bincode::deserialize_from(&mut rd).map_err(|_| ERR_BROKEN.to_string())?;
        let ext: BodyExt = if version >= 2 { bincode::deserialize_from(&mut rd).map_err(|_| ERR_BROKEN.to_string())? } else { BodyExt::default() };
        let ext3: Option<BodyExt3> = if version >= 3 { Some(bincode::deserialize_from(&mut rd).map_err(|_| ERR_BROKEN.to_string())?) } else { None };
        // 版 3 までのステートにはスーパーバイザ領域の設定が無い。いちばん狭い設定（先頭の 8KB だけ）にしておく
        let ext4: BodyExt4 = if version >= 4 { bincode::deserialize_from(&mut rd).map_err(|_| ERR_BROKEN.to_string())? } else { BodyExt4::default() };
        let mut ext5: BodyExt5 = if version >= 5 { bincode::deserialize_from(&mut rd).map_err(|_| ERR_BROKEN.to_string())? } else { BodyExt5::default() };
        let Body { mut cpu, bus: mut nb, scsi_in, scsi_ex } = body;
        nb.sv = ext4.sv;
        if version >= 5 && !rd.is_empty() {
            let e: BodyExt5b = bincode::deserialize_from(&mut rd).map_err(|_| ERR_BROKEN.to_string())?;
            nb.midi.set_play_state(e.midi_play);
        }
        // 本体の中の設定には MMU の有無とアクセラレータが入っていないので、先頭の情報のものを写す
        nb.cfg.mmu = cfg.mmu;
        nb.cfg.accel = cfg.accel;
        nb.cfg.himem_mb = cfg.himem_mb;
        cpu.set_mmu_state(ext.mmu);
        let mut cpu_alt = None;
        if let Some(e) = ext3 {
            cpu.set_ext040_state(e.x4);
            nb.accel = e.accel;
            cpu_alt = e.cpu_alt;
            if let Some(c) = cpu_alt.as_mut() {
                c.set_mmu_state(e.alt_mmu);
            }
        }
        if cpu_alt.is_some() != self.cpu_alt.is_some() {
            return Err(ERR_BROKEN.to_string());
        }
        if nb.cfg != self.bus.cfg {
            return Err(ERR_BROKEN.to_string());
        }
        if keep_big {
            // ここから先は失敗しない
            let g = self.take_big();
            let b = &mut nb;
            b.ram = g.ram;
            b.accel.xel_ram = g.xel;
            b.accel.himem = g.himem;
            b.video.tvram = g.tvram;
            b.video.gvram = g.gvram;
            b.video.pcg = g.pcg;
            b.video.fb = g.fb;
        } else {
            nb.check_loaded(&self.bus)?;
        }
        nb.after_load();

        // 入れ替え。ここから先は失敗しない。
        let mut notes = Vec::new();
        let mut old = std::mem::replace(&mut self.bus, nb);
        self.cpu = cpu;
        self.cpu_alt = cpu_alt;
        // 次の命令のあとで、キャッシュの設定をバスへ伝え直す
        self.cacr_seen = !self.cpu.cacr;
        self.sync_cpu();
        let bus = &mut self.bus;
        let now = bus.now;

        // ステートに入れていないものを、いままでの本体から引き継ぐ
        bus.take_roms(&mut old);
        bus.use_stock_rom(flags & 1 != 0);
        self.wait_loop = flags & 2 != 0;
        bus.joy = old.joy;
        bus.pads = old.pads;
        bus.opm_volume = old.opm_volume;
        bus.adpcm_volume = old.adpcm_volume;
        bus.cd_volume = old.cd_volume;
        bus.trace = old.trace;
        // 巻き戻し用の控えは、いったん止める（続けるなら、呼んだ側が始め直す）
        bus.memlog = std::mem::take(&mut old.memlog);
        bus.memlog.stop();
        bus.fc2_cut = old.fc2_cut;
        bus.net = std::mem::take(&mut old.net);
        bus.polyphon = std::mem::take(&mut old.polyphon);
        bus.mercury = std::mem::take(&mut old.mercury);
        // 時刻はステートのものに変わるので、サンプルの刻みを合わせ直す
        let on = bus.mercury.enabled;
        bus.mercury.set_enabled(on, bus.now);
        bus.hostfs = std::mem::take(&mut old.hostfs);
        // SASI のディスクは、いまつながっているものをそのまま使う。やり取りの途中だったコマンドは捨てる。
        bus.sasi = std::mem::take(&mut old.sasi);
        bus.sasi.reset();
        bus.log = std::mem::take(&mut old.log);
        // 画面は、次の 1 枚ができあがるまで前のまま
        bus.frame = std::mem::take(&mut old.frame);
        bus.frame_w = old.frame_w;
        bus.frame_h = old.frame_h;
        bus.frame_place = old.frame_place;
        bus.frame_hf31 = old.frame_hf31;
        bus.frame_done = old.frame_done;
        // まだ取り出されていない音と MIDI の送信データは、そのまま残す
        bus.audio = std::mem::take(&mut old.audio);
        bus.midi.out = std::mem::take(&mut old.midi.out);
        if bus.midi.enabled {
            // いま鳴っている音は、ステートの続きでは誰も止めないので、ここで止めておく
            for ch in 0..16u8 {
                bus.midi.out.extend_from_slice(&[0xB0 | ch, 123, 0, 0xB0 | ch, 120, 0]);
            }
        }
        bus.fdc.trace = old.fdc.trace;
        bus.fdc.log = std::mem::take(&mut old.fdc.log);
        bus.fpu.trace = old.fpu.trace;
        bus.fpu.log = std::mem::take(&mut old.fpu.log);
        bus.spc_in.trace = old.spc_in.trace;
        bus.spc_in.log = std::mem::take(&mut old.spc_in.log);
        bus.spc_ex.trace = old.spc_ex.trace;
        bus.spc_ex.log = std::mem::take(&mut old.spc_ex.log);
        // 時計は、いまの PC の時計（と、いまの設定）に従う。本体側で合わせ直したずれはステートのもの。
        bus.rtc.utc_offset = old.rtc.utc_offset;
        bus.rtc.fixed = old.rtc.fixed;
        // マウスのボタンとキーは、いま実際に押されている状態にする
        bus.scc.inherit_buttons(&old.scc);
        bus.scc.rsmidi = old.scc.rsmidi;
        bus.keyboard.sync_pressed(&old.keyboard, now);
        // SRAM の中身が変わったら、ファイルへの書き戻しが要る
        bus.sram_dirty = bus.sram_dirty || old.sram_dirty || bus.sram != old.sram;
        // 状態から作り直せるもの
        bus.video.osc50 = old.video.osc50;
        bus.video.sprite_limit = old.video.sprite_limit;
        bus.adpcm.double = old.adpcm.double;
        bus.fdc.real_speed = old.fdc.real_speed;
        bus.video.after_load();

        // フロッピー。記録と同じパスのディスクが入っていれば、それ（メモリ上の内容）を使う。
        let mut pool: Vec<(usize, Disk)> = Vec::new();
        for (i, d) in old.fdc.drives.iter_mut().enumerate() {
            if let Some(disk) = d.disk.take() {
                pool.push((i, disk));
            }
        }
        let had: Vec<usize> = pool.iter().map(|(i, _)| *i).collect();
        // 入れ替えの途中だったディスクも候補に入れる（使わなければ書き戻して外す）
        for i in 0..2 {
            if let Some(disk) = old.fdc.pending[i].take() {
                pool.push((i, disk));
            }
        }
        let mut want: [Option<PathBuf>; 4] = Default::default();
        want[0] = fd[0].as_ref().map(PathBuf::from);
        want[1] = fd[1].as_ref().map(PathBuf::from);
        // 同じドライブに入っているものを先に当てて、次にほかのドライブのものを探す
        for pass in 0..2 {
            for i in 0..4 {
                if bus.fdc.drives[i].disk.is_some() {
                    continue;
                }
                let Some(p) = want[i].as_ref() else { continue };
                let found = pool.iter().position(|(from, d)| (pass == 1 || *from == i) && same_path(&d.path, p));
                if let Some(k) = found {
                    bus.fdc.drives[i].disk = Some(pool.swap_remove(k).1);
                }
            }
        }
        // 使わなかったディスクは、書き戻してから外す
        for (i, mut disk) in pool {
            if disk.flush().is_err() {
                notes.push(format!("ドライブ {} に入っていたディスク {} を書き戻せませんでした", i, disk.path.display()));
            }
        }
        for i in 0..4 {
            if bus.fdc.drives[i].disk.is_some() {
                continue;
            }
            let Some(p) = want[i].as_ref() else { continue };
            match Disk::load(p) {
                Ok(d) => bus.fdc.drives[i].disk = Some(d),
                Err(_) => {
                    notes.push(format!("ドライブ {} のディスク {} が見つからないので、空にしました", i, p.display()));
                    // ステートではディスクが入っていたので、抜かれたことを本体に知らせる
                    bus.fdc.media_changed = true;
                }
            }
        }
        // 画面側への「イジェクトされた」の通知。読み込みで空になったドライブだけ立てる。
        for i in 0..4 {
            bus.fdc.ejected[i] = had.contains(&i) && bus.fdc.drives[i].disk.is_none();
        }

        // SCSI のディスクは、いまつながっているものをそのまま使う
        let [cda_in, cda_ex] = &mut ext5.cda;
        for (spc, o, saved, name, cda) in [(&mut bus.spc_in, &mut old.spc_in, &scsi_in, "内蔵 SCSI", cda_in), (&mut bus.spc_ex, &mut old.spc_ex, &scsi_ex, "SCSI ボード", cda_ex)] {
            spc.disks = std::mem::take(&mut o.disks);
            for id in 0..8 {
                match (spc.disks[id].as_mut(), saved[id].as_ref()) {
                    (Some(d), Some(s)) => {
                        if d.cd.is_some() && d.cd_spec().unwrap_or("") != s.path {
                            notes.push(if s.path.is_empty() {
                                "ステートを保存したときには、CD-ROM は入っていませんでした".to_string()
                            } else {
                                format!("CD-ROM が、ステートを保存したときのもの（{}）と違います", s.path)
                            });
                        }
                        if d.mo.is_some() && d.mo_path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default() != s.path {
                            notes.push("MO のディスクが、ステートを保存したときと違います".to_string());
                        }
                        let same = d.cd_spec().unwrap_or("") == s.path;
                        d.set_state(s);
                        if let Some(cd) = d.cd.as_mut() {
                            // CD の音楽は、同じディスクのときだけ続きから鳴らす
                            cd.audio = cda.take().filter(|_| same).unwrap_or_default();
                        }
                    }
                    (Some(d), None) => d.clear_sense(),
                    (None, Some(s)) if s.path.is_empty() => {}
                    (None, Some(s)) => {
                        notes.push(format!("{} の ID {} にディスク（{}）がつながっていません。ステートを保存したときにはつながっていました", name, id, s.path))
                    }
                    (None, None) => {}
                }
            }
        }
        Ok(notes)
    }
}
