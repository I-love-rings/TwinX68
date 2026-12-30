//! 巻き戻し。直近およそ 30 秒を、本体の時間でおよそ 0.05 秒ごとに記録しておき、好きな時点へ戻す。
//!
//! メモリは丸ごと写さない。書き込みがあったページ（4KB）だけ、書き換わる前の中身を取っておき（[`MemLog`]）、
//! 新しいほうから順に書き戻していくことで前の時点へ戻る。画面のメモリは、記録のたびに前の記録と見比べる。
//! それ以外の小さな状態は、ステート保存と同じ形でそのつど書き出す。
//! フロッピー・ハードディスクへの書き込みも、書き込む前の中身を取っておいて一緒に戻す（戻さないと、
//! 本体が覚えている FAT とディスクの中身が食い違ってしまう）。

use crate::disk::Track;
use crate::machine::Machine;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};

/// 記録しておく長さ（本体の時間）
pub const SPAN_NS: u64 = 30_000_000_000;
/// 記録の間隔
const STEP_NS: u64 = 45_000_000;
/// 記録に使うメモリの上限。超えたら古いほうから捨てる
const MAX_BYTES: usize = 768 << 20;
/// 圧縮待ちがこれより多いあいだは、新しい記録を取らない
const MAX_QUEUE: usize = 24;

const PAGE: usize = 4096;
/// 拡張ボードのメモリ（256KB）、ローカルメモリの、先頭のページ番号。メインメモリは 0 から（12MB まで）
pub const PAGE_XEL: usize = (12 << 20) / PAGE;
pub const PAGE_HI: usize = PAGE_XEL + (256 << 10) / PAGE;

/// メモリの書き換わる前の中身の控え
#[derive(Default)]
pub struct MemLog {
    /// ページごとの「もう控えたか」。記録していないあいだは、すべて 1（＝何もしない）にしておく
    pub done: Vec<u8>,
    pages: Vec<u32>,
    data: Vec<u8>,
}

impl MemLog {
    pub fn new(himem: usize) -> MemLog {
        MemLog { done: vec![1; PAGE_HI + himem / PAGE + 1], ..Default::default() }
    }

    /// 控えるのをやめる
    pub fn stop(&mut self) {
        self.done.fill(1);
        self.pages = Vec::new();
        self.data = Vec::new();
    }

    fn start(&mut self) {
        self.done.fill(0);
        self.pages.clear();
        self.data.clear();
    }

    #[cold]
    #[inline(never)]
    pub fn save(&mut self, page: usize, mem: &[u8], index: usize) {
        self.done[page] = 1;
        let at = index * PAGE;
        if at + PAGE <= mem.len() {
            self.pages.push(page as u32);
            self.data.extend_from_slice(&mem[at..at + PAGE]);
        }
    }

    /// 控えたものを取り出して、次の控えを始める
    fn take(&mut self) -> (Vec<u32>, Vec<u8>) {
        for p in &self.pages {
            self.done[*p as usize] = 0;
        }
        (std::mem::take(&mut self.pages), std::mem::take(&mut self.data))
    }
}

/// MIDI で送った音色・音量などの、いまの値。音源の側の設定は本体の状態に入っていないので、
/// 送ったものから覚えておいて、戻したときにその時点の値を送り直す（エクスクルーシブの設定までは戻さない）。
#[derive(Clone, PartialEq, Debug)]
pub struct MidiState {
    /// 0xFF はまだ送っていない
    cc: [[u8; 120]; 16],
    prog: [u8; 16],
    bend: [[u8; 2]; 16],
    /// 途中まで送ったメッセージ（ランニングステータスと、データの 1 バイトめ）
    status: u8,
    first: Option<u8>,
}

impl Default for MidiState {
    fn default() -> Self {
        MidiState { cc: [[0xFF; 120]; 16], prog: [0xFF; 16], bend: [[0xFF; 2]; 16], status: 0, first: None }
    }
}

impl MidiState {
    /// 送るバイト列を見て、値を覚える
    pub fn feed(&mut self, data: &[u8]) {
        for &b in data {
            if b >= 0xF8 {
                continue;
            }
            if b & 0x80 != 0 {
                self.status = if b < 0xF0 { b } else { 0 };
                self.first = None;
                continue;
            }
            let ch = (self.status & 15) as usize;
            match (self.status & 0xF0, self.first) {
                (0, _) => {}
                (0xC0, _) => self.prog[ch] = b,
                (0xD0, _) => {}
                (_, None) => self.first = Some(b),
                (k, Some(a)) => {
                    self.first = None;
                    match k {
                        // すべてのコントローラを初期値に
                        0xB0 if a == 121 => {
                            self.bend[ch] = [0xFF; 2];
                            for c in [1, 11, 64, 65, 66, 67] {
                                self.cc[ch][c] = 0xFF;
                            }
                        }
                        0xB0 if a < 120 => self.cc[ch][a as usize] = b,
                        0xE0 => self.bend[ch] = [a, b],
                        _ => {}
                    }
                }
            }
        }
    }

    /// 音源の値が `now` のとき、`self` の値へ戻すのに送るもの
    fn restore_from(&self, now: &MidiState) -> Vec<u8> {
        let mut v = Vec::new();
        for ch in 0..16u8 {
            let c = ch as usize;
            let bank = [0usize, 32].iter().any(|&k| self.cc[c][k] != now.cc[c][k]);
            for k in 0..120usize {
                // データエントリーと、その宛先の番号は、続けて送らないと意味がないので触らない
                if self.cc[c][k] == now.cc[c][k] || matches!(k, 6 | 38 | 96..=101) {
                    continue;
                }
                let val = match self.cc[c][k] {
                    0xFF => match k {
                        7 => 100,
                        10 => 64,
                        11 => 127,
                        91 => 40,
                        _ => 0,
                    },
                    x => x,
                };
                v.extend_from_slice(&[0xB0 | ch, k as u8, val]);
            }
            if self.prog[c] != now.prog[c] || (bank && self.prog[c] != 0xFF) {
                v.extend_from_slice(&[0xC0 | ch, if self.prog[c] == 0xFF { 0 } else { self.prog[c] }]);
            }
            if self.bend[c] != now.bend[c] {
                let b = if self.bend[c][0] == 0xFF { [0, 64] } else { self.bend[c] };
                v.extend_from_slice(&[0xE0 | ch, b[0], b[1]]);
            }
        }
        // 本体は、途中まで送ったところの続きから送ってくる
        if self.status != 0 {
            v.push(self.status);
            v.extend(self.first);
        }
        v
    }
}

enum Packed {
    Raw(Vec<u8>),
    Lz(Vec<u8>, usize),
}

/// 記録したかたまり。別のスレッドが、あとから圧縮したものに置き換える
#[derive(Clone)]
struct Blob(Arc<Mutex<Packed>>);

impl Blob {
    fn get(&self) -> Vec<u8> {
        match &*self.0.lock().unwrap_or_else(|e| e.into_inner()) {
            Packed::Raw(v) => v.clone(),
            Packed::Lz(z, n) => lz4_flex::block::decompress(z, *n).expect("巻き戻しの記録の展開"),
        }
    }
    fn len(&self) -> usize {
        match &*self.0.lock().unwrap_or_else(|e| e.into_inner()) {
            Packed::Raw(v) => v.len(),
            Packed::Lz(z, _) => z.len(),
        }
    }
    fn pack(&self) {
        let raw = match &mut *self.0.lock().unwrap_or_else(|e| e.into_inner()) {
            Packed::Raw(v) => std::mem::take(v),
            Packed::Lz(..) => return,
        };
        // 圧縮しているあいだは中身が空に見える。読み出す側は、先に `Rewind::settle` で終わりを待つこと
        let z = lz4_flex::block::compress(&raw);
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *g = if z.len() < raw.len() { Packed::Lz(z, raw.len()) } else { Packed::Raw(raw) };
    }
}

/// ある記録から次の記録までの間に変わったものの、変わる前の中身
struct Undo {
    pages: Vec<u32>,
    data: Blob,
    video_pages: Vec<u16>,
    video: Blob,
    fd: Vec<(usize, usize, usize, Track)>,
    /// （どのディスクか、ブロック番号、中身）。番号は 0〜7 が内蔵 SCSI、8〜15 が SCSI ボード、16〜 が SASI
    hd: Vec<(usize, u32, Vec<u8>)>,
}

impl Undo {
    fn bytes(&self) -> usize {
        self.data.len()
            + self.video.len()
            + self.pages.len() * 4
            + self.hd.iter().map(|h| h.2.len() + 32).sum::<usize>()
            + self.fd.iter().map(|f| f.3.sectors.iter().map(|s| s.data.len() + 48).sum::<usize>()).sum::<usize>()
    }
}

struct Snap {
    now: u64,
    rest: Blob,
    /// ステートの形には入っていない、短いあいだの値
    brief: crate::bus::Volatile,
    midi: [MidiState; 2],
    w: usize,
    h: usize,
    place: crate::video::Place,
    image: Blob,
    /// 次の記録ができたときに入る
    undo: Option<Undo>,
}

type Key = [Option<PathBuf>; 4];

pub struct Rewind {
    snaps: VecDeque<Snap>,
    armed: bool,
    /// 最後の記録のときの画面のメモリ（テキスト、グラフィック、スプライトの絵）
    video: Vec<u8>,
    /// 記録を始めたときに入っていたディスク。入れ替わったら記録を最初からにする
    key: Key,
    cfg: Option<crate::bus::Config>,
    /// 送った MIDI から分かる、音源のいまの値（MIDI ボード、RS-MIDI）。送るたびに `feed` を呼ぶこと
    pub midi: [MidiState; 2],
    tx: Sender<Blob>,
    queue: Arc<AtomicUsize>,
    /// 覚えておいた、記録全体の大きさ（圧縮が進むと減るので、ときどき数え直す）
    bytes: usize,
}

fn key_of(m: &Machine) -> Key {
    let f = &m.bus.fdc;
    std::array::from_fn(|i| if i < 2 { f.drives[i].disk.as_ref() } else { f.pending[i - 2].as_ref() }.map(|d| d.path.clone()))
}

fn u16_bytes(v: &[u16]) -> &[u8] {
    // u16 の並びをバイト列として見るだけ
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2) }
}
fn u16_bytes_mut(v: &mut [u16]) -> &mut [u8] {
    unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, v.len() * 2) }
}

impl Default for Rewind {
    fn default() -> Self {
        Self::new()
    }
}

impl Rewind {
    pub fn new() -> Rewind {
        let (tx, rx) = channel::<Blob>();
        let queue = Arc::new(AtomicUsize::new(0));
        let q = queue.clone();
        let _ = std::thread::Builder::new().name("rewind-pack".into()).spawn(move || {
            for b in rx {
                b.pack();
                q.fetch_sub(1, Ordering::AcqRel);
            }
        });
        Rewind { snaps: VecDeque::new(), armed: false, video: Vec::new(), key: Default::default(), cfg: None, midi: Default::default(), tx, queue, bytes: 0 }
    }

    fn blob(&self, v: Vec<u8>) -> Blob {
        let b = Blob(Arc::new(Mutex::new(Packed::Raw(v))));
        self.queue.fetch_add(1, Ordering::AcqRel);
        if self.tx.send(b.clone()).is_err() {
            self.queue.fetch_sub(1, Ordering::AcqRel);
        }
        b
    }

    /// 圧縮が終わるのを待つ（読み出す前に呼ぶ）
    fn settle(&self) {
        while self.queue.load(Ordering::Acquire) > 0 {
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.snaps.is_empty()
    }
    pub fn count(&self) -> usize {
        self.snaps.len()
    }
    pub fn bytes(&self) -> usize {
        self.snaps.iter().map(|s| s.rest.len() + s.image.len() + s.undo.as_ref().map(|u| u.bytes()).unwrap_or(0)).sum()
    }

    /// 記録をすべて捨てる。本体を作り直したとき、ステートを読み込んだとき、リセットしたときに呼ぶ
    pub fn clear(&mut self) {
        self.snaps.clear();
        self.armed = false;
        self.bytes = 0;
    }

    /// 記録をやめて、本体側の控えも止める
    pub fn stop(&mut self, m: &mut Machine) {
        self.clear();
        m.bus.memlog.stop();
        m.bus.fdc.undo = None;
        for i in 0..HD_ALL {
            if let Some(u) = hd_undo(m, i) {
                *u = None;
            }
        }
    }

    /// 控えを始める（いまの状態を起点にする）
    fn arm(&mut self, m: &mut Machine) {
        m.bus.memlog.start();
        m.bus.fdc.undo = Some(Vec::new());
        for i in 0..HD_ALL {
            if let Some(u) = hd_undo(m, i) {
                *u = Some(Vec::new());
            }
        }
        let v = &m.bus.video;
        self.video.clear();
        self.video.extend_from_slice(&v.tvram);
        self.video.extend_from_slice(u16_bytes(&v.gvram));
        self.video.extend_from_slice(&v.pcg);
        self.armed = true;
    }

    /// ディスクの入れ替えなどで、記録が使えなくなっていないか
    fn valid(&self, m: &Machine) -> bool {
        self.armed && self.key == key_of(m) && self.cfg.as_ref() == Some(&m.bus.cfg)
    }

    /// 1 画面ができるたびに呼ぶ。前の記録から [`STEP_NS`] たっていれば記録する
    pub fn tick(&mut self, m: &mut Machine) {
        let now = m.bus.now;
        let since = self.snaps.back().map(|s| now.saturating_sub(s.now)).unwrap_or(u64::MAX);
        if self.armed && since < STEP_NS {
            return;
        }
        // ディスクの入れ替えの途中や、SASI のやり取りの途中は、うまく戻せないので少し待つ
        if m.bus.fdc.pending.iter().any(|p| p.is_some()) || (!m.bus.sasi.idle() && since < 40 * STEP_NS) {
            return;
        }
        if self.queue.load(Ordering::Acquire) > MAX_QUEUE {
            return;
        }
        if !self.valid(m) {
            self.clear();
            self.key = key_of(m);
            self.cfg = Some(m.bus.cfg.clone());
            self.arm(m);
        } else {
            let u = self.take_undo(m);
            if let Some(s) = self.snaps.back_mut() {
                s.undo = Some(u);
            }
        }
        let rest = self.blob(m.snapshot_rest());
        let b = &m.bus;
        let (w, h) = (b.frame_w, b.frame_h);
        let mut img = Vec::with_capacity(b.frame.len() * 4);
        for p in &b.frame {
            img.extend_from_slice(&p.to_le_bytes());
        }
        let image = self.blob(img);
        self.snaps.push_back(Snap { now, rest, brief: m.bus.volatile(), midi: self.midi.clone(), w, h, place: b.frame_place, image, undo: None });
        while self.snaps.len() > 1 && now.saturating_sub(self.snaps[0].now) > SPAN_NS + STEP_NS / 2 {
            self.snaps.pop_front();
        }
        // 大きさを数えるのは 1 秒に 1 回ほどで足りる
        if self.snaps.len() % 20 == 0 || self.bytes > MAX_BYTES / 2 {
            self.bytes = self.bytes();
            while self.bytes > MAX_BYTES && self.snaps.len() > 1 {
                self.snaps.pop_front();
                self.bytes = self.bytes();
            }
        }
    }

    /// 前の記録からいままでに変わったものを取り出し、次の控えを始める
    fn take_undo(&mut self, m: &mut Machine) -> Undo {
        let (pages, data) = m.bus.memlog.take();
        let v = &m.bus.video;
        let mut video_pages = Vec::new();
        let mut old = Vec::new();
        let mut base = 0;
        for mem in [&v.tvram[..], u16_bytes(&v.gvram), &v.pcg[..]] {
            for (i, c) in mem.chunks(PAGE).enumerate() {
                let at = base + i * PAGE;
                let s = &mut self.video[at..at + PAGE];
                if s != c {
                    video_pages.push((at / PAGE) as u16);
                    old.extend_from_slice(s);
                    s.copy_from_slice(c);
                }
            }
            base += mem.len();
        }
        let fd = m.bus.fdc.undo.replace(Vec::new()).unwrap_or_default();
        let mut hd = Vec::new();
        for i in 0..HD_ALL {
            if let Some(u) = hd_undo(m, i) {
                hd.extend(u.replace(Vec::new()).unwrap_or_default().into_iter().map(|(lba, d)| (i, lba, d)));
            }
        }
        Undo { pages, data: self.blob(data), video_pages, video: self.blob(old), fd, hd }
    }

    /// 記録の長さ（秒）。いまの時刻から、いちばん古い記録まで
    pub fn length(&self, m: &Machine) -> f32 {
        if !self.valid(m) {
            return 0.0;
        }
        self.snaps.front().map(|s| self.back_of(m, s)).unwrap_or(0.0)
    }

    fn back_of(&self, m: &Machine, s: &Snap) -> f32 {
        m.bus.now.saturating_sub(s.now) as f32 / 1e9
    }

    /// 「何秒前」にいちばん近い記録。いまの状態のほうが近ければ None
    pub fn find(&self, m: &Machine, back: f32) -> Option<usize> {
        if !self.valid(m) {
            return None;
        }
        let mut best = (back.abs(), None);
        for (i, s) in self.snaps.iter().enumerate() {
            let d = (self.back_of(m, s) - back).abs();
            if d < best.0 {
                best = (d, Some(i));
            }
        }
        best.1
    }

    /// その記録が何秒前か
    pub fn back(&self, m: &Machine, i: usize) -> f32 {
        self.snaps.get(i).map(|s| self.back_of(m, s)).unwrap_or(0.0)
    }

    /// その記録の画面
    pub fn image(&self, i: usize) -> Option<(usize, usize, crate::video::Place, Vec<u32>)> {
        self.settle();
        let s = self.snaps.get(i)?;
        Some((s.w, s.h, s.place, s.image.get().chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()))
    }

    /// その記録の時点へ戻す。それより後の記録は捨てる
    pub fn restore(&mut self, m: &mut Machine, i: usize) -> Result<(), String> {
        if !self.valid(m) || i >= self.snaps.len() {
            return Err("巻き戻しの記録がありません".into());
        }
        // 最後の記録から後に変わった分
        let u = self.take_undo(m);
        if let Some(s) = self.snaps.back_mut() {
            s.undo = Some(u);
        }
        self.settle();
        // 戻すための書き込みは控えない
        m.bus.memlog.stop();
        m.bus.fdc.undo = None;
        let mut failed = false;
        while self.snaps.len() > i {
            let Some(mut s) = self.snaps.pop_back() else { break };
            if let Some(u) = s.undo.take() {
                failed |= !apply(m, &u);
            }
            if self.snaps.len() == i {
                let r = m.restore_rest(&s.rest.get());
                m.bus.set_volatile(&s.brief);
                for (out, k) in [(&mut m.bus.midi.out, 0), (&mut m.bus.rs_out, 1)] {
                    out.extend(s.midi[k].restore_from(&self.midi[k]));
                }
                // 画面は、記録したときのものにしておく
                let img = s.image.get();
                let b = &mut m.bus;
                b.frame.clear();
                b.frame.extend(img.chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])));
                b.frame_w = s.w;
                b.frame_h = s.h;
                b.frame_place = s.place;
                for y in 0..s.h {
                    b.video.fb[y * crate::video::FB_STRIDE..y * crate::video::FB_STRIDE + s.w].copy_from_slice(&b.frame[y * s.w..(y + 1) * s.w]);
                }
                self.snaps.push_back(s);
                self.arm(m);
                r?;
                break;
            }
        }
        if failed {
            return Err("ハードディスクの一部を元に戻せませんでした".into());
        }
        Ok(())
    }
}

/// 変わる前の中身を書き戻す。ハードディスクに書けなかったら false
fn apply(m: &mut Machine, u: &Undo) -> bool {
    let data = u.data.get();
    let b = &mut m.bus;
    for (p, src) in u.pages.iter().zip(data.chunks_exact(PAGE)) {
        let p = *p as usize;
        let (mem, i) = if p >= PAGE_HI {
            (&mut b.accel.himem, p - PAGE_HI)
        } else if p >= PAGE_XEL {
            (&mut b.accel.xel_ram, p - PAGE_XEL)
        } else {
            (&mut b.ram, p)
        };
        mem[i * PAGE..(i + 1) * PAGE].copy_from_slice(src);
    }
    let old = u.video.get();
    let v = &mut b.video;
    let (t, g) = (v.tvram.len(), v.gvram.len() * 2);
    for (p, src) in u.video_pages.iter().zip(old.chunks_exact(PAGE)) {
        let at = *p as usize * PAGE;
        let (mem, at) = if at < t {
            (&mut v.tvram[..], at)
        } else if at < t + g {
            (u16_bytes_mut(&mut v.gvram), at - t)
        } else {
            (&mut v.pcg[..], at - t - g)
        };
        mem[at..at + PAGE].copy_from_slice(src);
    }
    for (d, cyl, hd, track) in u.fd.iter().rev() {
        if let Some(disk) = b.fdc.drives[*d].disk.as_mut() {
            if let Some(t) = disk.track_mut(*cyl, *hd) {
                *t = track.clone();
                disk.dirty = true;
            }
        }
    }
    let mut ok = true;
    for (i, lba, d) in u.hd.iter().rev() {
        ok &= match *i {
            0..=7 => b.spc_in.disks[*i].as_mut().map(|x| x.put_back(*lba, d)),
            8..=15 => b.spc_ex.disks[*i - 8].as_mut().map(|x| x.put_back(*lba, d)),
            _ => b.sasi.disks[*i - 16].as_mut().map(|x| x.put_back(*lba, d)),
        }
        .unwrap_or(false);
    }
    ok
}

const HD_ALL: usize = 16 + crate::sasi::SASI_DRIVES;

fn hd_undo(m: &mut Machine, i: usize) -> Option<&mut Option<Vec<(u32, Vec<u8>)>>> {
    let b = &mut m.bus;
    match i {
        0..=7 => b.spc_in.disks[i].as_mut().map(|d| &mut d.undo),
        8..=15 => b.spc_ex.disks[i - 8].as_mut().map(|d| &mut d.undo),
        _ => b.sasi.disks[i - 16].as_mut().map(|d| &mut d.undo),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_values_come_back() {
        let mut a = MidiState::default();
        // 音色 5、音量 90、パン 30。最後は、ノートオンの 1 バイトめまで送ったところ
        a.feed(&[0xC0, 5, 0xB0, 7, 90, 10, 30, 0xE1, 0, 80, 0xF0, 0x41, 7, 0xF7, 0x90, 60]);
        let mut b = a.clone();
        b.feed(&[100, 0xC0, 9, 0xB0, 7, 20, 0, 3, 11, 50, 0xE1, 0, 64, 0xC5, 7]);
        assert_ne!(a, b);
        let v = a.restore_from(&b);
        let mut c = b.clone();
        c.feed(&v);
        assert_eq!((c.prog[0], c.cc[0][7], c.cc[0][10], c.cc[0][0], c.cc[0][11], c.bend[1]), (5, 90, 30, 0, 127, [0, 80]));
        assert_eq!((c.prog[5], c.status, c.first), (0, 0x90, Some(60)));
        // 変わっていなければ、続きのつなぎだけ
        assert_eq!(a.restore_from(&a), vec![0x90, 60]);
    }
}
