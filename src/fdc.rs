//! μPD72065 FDC とフロッピードライブ。データは DMAC チャンネル 0 経由でやり取りする。

use crate::disk::{Disk, Sector, Track};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Command,
    /// 実行開始待ち（シーク・回転待ちのつもりの遅延）
    Pending,
    /// データ転送中
    Transfer,
    Result,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Op {
    None,
    Read,
    Write,
    Format,
}

#[derive(Serialize, Deserialize)]
pub struct Drive {
    /// ディスクの中身はステートに入れない（読み込み時に、いまのディスクか、記録したパスのものを入れる）
    #[serde(skip)]
    pub disk: Option<Disk>,
    pub cyl: u8,
    rot: usize,
    pub blink: bool,
    pub eject_lock: bool,
    /// アクセスランプ用。最後にアクセスした時刻。
    pub last_access: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Fdc {
    pub drives: [Drive; 4],
    phase: Phase,
    op: Op,
    cmd: [u8; 9],
    cmd_len: usize,
    cmd_pos: usize,
    res: [u8; 7],
    res_len: usize,
    res_pos: usize,
    buf: Vec<u8>,
    buf_pos: usize,
    us: usize,
    hd: u8,
    c: u8,
    h: u8,
    r: u8,
    n: u8,
    eot: u8,
    mt: bool,
    nd: bool,
    tc: bool,
    seek_int: [Option<u8>; 4],
    seek_done: bool,
    /// FDC 割り込み（IOC へ）
    pub irq: bool,
    /// 次にイベント処理が必要な時刻
    pub event_at: u64,
    ctrl: u8,
    select: u8,
    /// イジェクト要求などでメディアの状態が変わった（FDD 割り込み用）
    pub media_changed: bool,
    /// ポート経由でイジェクトされたドライブ（UI への通知用）
    pub ejected: [bool; 4],
    /// 入れ替えの途中で、これから入るディスクと、入る時刻。
    /// ディスクが入っているドライブへ別のディスクを入れるときは、いったん空にして少し待ってから入れる。
    /// 実機と同じく「抜けた」「入った」の 2 回の割り込みが本体に届かないと、交換に気づかないソフトがある。
    #[serde(skip)]
    pub pending: [Option<Disk>; 2],
    /// 入れてから、まだ 1 セクタも読み書きされていないディスク
    #[serde(skip)]
    fresh: [bool; 2],
    /// 本体が排出したディスクが、1 セクタも読まれないままだったとき、そのパスと書き込み禁止の状態。
    /// 書き込み禁止かどうかだけを見て排出するソフトがあるので、UI のお知らせに使う。
    #[serde(skip)]
    pub ejected_unread: [Option<(std::path::PathBuf, bool)>; 2],
    #[serde(skip)]
    pending_at: [u64; 2],
    pub motor: bool,
    /// 強制 READY（FM 音源の CT 端子）。ディスクが入っていなくても、シークの結果が正常終了になる
    #[serde(skip)]
    pub force_ready: bool,
    #[serde(skip)]
    pub trace: bool,
    #[serde(skip)]
    pub log: Vec<String>,
    /// 正常に終わったコマンドと、エラーで終わったコマンドの数（動作確認用。ステートには入れない）
    #[serde(skip)]
    pub stat_ok: u32,
    #[serde(skip)]
    pub stat_err: u32,
    /// 診断読み取り（READ DIAGNOSTIC）の途中か。ごく短い間だけの状態なので、ステートには入れない
    #[serde(skip)]
    diag: bool,
    /// 診断読み取りでたまったエラーのビット（ST1）
    #[serde(skip)]
    diag_st1: u8,
    /// 読んでいるセクタの終わりで返すエラー（ST1, ST2）。D88 の読めないセクタ用。
    #[serde(skip)]
    read_err: (u8, u8),
    /// 診断読み取りで次に読む、インデックスから数えたセクタの番号
    #[serde(skip)]
    diag_idx: usize,
    /// 比較（SCAN）コマンドの途中なら、そのコマンド番号（0x11・0x19・0x1D）。ごく短い間だけの状態
    #[serde(skip)]
    scan: u8,
    /// 比較の途中経過。0 = ここまで同じ、-1 = ディスクのほうが小さい、1 = ディスクのほうが大きい
    #[serde(skip)]
    scan_cmp: i8,
    /// 実機と同じ速さで読み書きする（設定）。切ると、待ち時間をほとんど入れない
    #[serde(skip)]
    pub real_speed: bool,
    #[serde(skip)]
    t: Timing,
    /// 巻き戻し用の、書き込む前のトラックの控え（ドライブ、シリンダ、ヘッド、中身）。None なら控えない
    #[serde(skip)]
    pub undo: Option<Vec<(usize, usize, usize, crate::disk::Track)>>,
}

/// 巻き戻し用に、書き込む前のトラックを控える。続けて同じトラックに書くときは、最初の 1 回だけでよい
fn keep_track(undo: &mut Option<Vec<(usize, usize, usize, Track)>>, us: usize, cyl: usize, hd: usize, t: &Track) {
    if let Some(u) = undo.as_mut() {
        if u.last().map(|l| (l.0, l.1, l.2)) != Some((us, cyl, hd)) {
            u.push((us, cyl, hd, t.clone()));
        }
    }
}

/// 実機と同じ速さのときに使う時刻など
#[derive(Clone, Copy)]
struct Timing {
    /// 次の 1 バイトを受け渡す時刻と、1 バイトの時間
    byte_at: u64,
    byte_ns: u64,
    /// シークの終わる時刻。無ければ u64::MAX
    seek_at: u64,
    /// ヘッドが下りたままでいる時刻
    head_until: u64,
    /// SPECIFY コマンドで決める、1 シリンダ動く時間・ヘッドを下ろす時間・上げるまでの時間
    step_ns: u64,
    load_ns: u64,
    unload_ns: u64,
}

impl Default for Timing {
    fn default() -> Self {
        Timing { byte_at: 0, byte_ns: 16_000, seek_at: u64::MAX, head_until: 0, step_ns: 3_000_000, load_ns: 0, unload_ns: 240_000_000 }
    }
}

/// トラックの始まり（インデックス）から最初のセクタまでのバイト数
const LEAD: u64 = 146;
/// セクタの始まりからデータまで（同期・ID・ギャップ・アドレスマーク）と、データの後ろの CRC
const HEAD: u64 = 60;
const CRC: u64 = 2;
/// 2HD の標準の、セクタの間のギャップ
const GAP3: u64 = 116;

/// 1 トラックの並びと速さ
struct Layout {
    /// 1 回転の時間と、1 バイトの時間
    rot_ns: u64,
    byte_ns: u64,
    /// セクタごとの、始まりの位置（インデックスからのバイト数）
    start: Vec<u64>,
}

impl Layout {
    fn new(dd: bool, sectors: &[Sector]) -> Layout {
        let sum = |gap: u64| LEAD + sectors.iter().map(|s| HEAD + s.data.len() as u64 + CRC + gap).sum::<u64>();
        // 2HD は毎分 360 回転・500kbps。1.44MB は 300 回転・500kbps、2DD は 300 回転・250kbps
        let (rot_ns, mut byte_ns) = if dd {
            (200_000_000, 32_000)
        } else if sum(20) <= 166_666_667 / 16_000 {
            (166_666_667, 16_000)
        } else {
            (200_000_000, 16_000)
        };
        let n = sectors.len().max(1) as u64;
        let cap = rot_ns / byte_ns;
        // 入りきらない並び（特殊なディスク）は、1 回転に収まるように詰める
        if sum(20) > cap {
            byte_ns = rot_ns / sum(20);
        }
        let gap = ((rot_ns / byte_ns).saturating_sub(sum(0)) / n).clamp(1, GAP3);
        let mut at = LEAD;
        let start = sectors
            .iter()
            .map(|s| {
                let p = at;
                at += HEAD + s.data.len() as u64 + CRC + gap;
                p
            })
            .collect();
        Layout { rot_ns, byte_ns, start }
    }

    /// 位置 pos（バイト数）が、from から後で最初にヘッドの下へ来る時刻
    fn next(&self, from: u64, pos: u64) -> u64 {
        let (now, t) = (from % self.rot_ns, pos * self.byte_ns);
        from - now + t + if t < now { self.rot_ns } else { 0 }
    }
}

const SECTOR_DELAY: u64 = 400_000;
const SEEK_DELAY: u64 = 1_000_000;

fn cmd_len(c: u8) -> usize {
    match c & 0x1F {
        0x02 | 0x05 | 0x06 | 0x09 | 0x0C | 0x11 | 0x19 | 0x1D => 9,
        0x03 | 0x0F => 3,
        0x04 | 0x07 | 0x0A => 2,
        0x0D => 6,
        _ => 1,
    }
}

/// ステートには入れていない、コマンドの途中の値（巻き戻し用）
#[derive(Clone)]
pub(crate) struct Volatile {
    fresh: [bool; 2],
    force_ready: bool,
    diag: (bool, u8, usize),
    read_err: (u8, u8),
    scan: (u8, i8),
    stat: (u32, u32),
    t: Timing,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sectors(n: usize, size: usize) -> Vec<Sector> {
        (0..n).map(|i| Sector { r: i as u8 + 1, data: vec![0; size], ..Default::default() }).collect()
    }

    /// コマンドを 1 つ実行し、結果と、かかった時間を返す。`tc` バイトを受け渡したら終わりの合図を出す
    fn go(f: &mut Fdc, now: &mut u64, cmd: &[u8], data: &mut Vec<u8>, tc: usize) -> (Vec<u8>, u64) {
        let t0 = *now;
        for &b in cmd {
            f.write_data(b, *now);
        }
        let mut n = 0;
        for _ in 0..100_000 {
            if f.irq || matches!(f.phase, Phase::Result) || (matches!(f.phase, Phase::Command) && f.seek_int.iter().all(|s| s.is_none())) {
                break;
            }
            assert_ne!(f.event_at, u64::MAX, "止まった：{cmd:02X?}");
            *now = f.event_at.max(*now);
            f.event(*now);
            while f.drq(*now) {
                if f.op == Op::Read {
                    data.push(f.dma_read(*now));
                } else {
                    f.dma_write(data[n], *now);
                }
                n += 1;
                if n == tc {
                    f.terminal_count();
                }
                f.check_tc(*now);
            }
            f.arm_byte();
        }
        let mut res = Vec::new();
        while matches!(f.phase, Phase::Result) {
            res.push(f.read_data(*now));
        }
        (res, *now - t0)
    }

    /// どちらの速さでも同じ結果になり、実機と同じ速さなら、かかる時間も回転に合う
    #[test]
    fn both_speeds_same_result() {
        let path = std::env::temp_dir().join(format!("fdc-{}.xdf", std::process::id()));
        Disk::create_blank(&path).unwrap();
        for real in [false, true] {
            let mut f = Fdc::new();
            f.real_speed = real;
            f.insert(0, Disk::load(&path).unwrap());
            f.insert(1, Disk::load(&path).unwrap());
            let (mut now, mut none) = (5_000_000_000, Vec::new());
            go(&mut f, &mut now, &[0x03, 0xD0, 0x10], &mut none, 0);
            // 2 台を続けてシーク。遅いほうに合わせて 1 度に終わる
            f.write_data(0x0F, now);
            f.write_data(1, now);
            f.write_data(2, now);
            let (_, t) = go(&mut f, &mut now, &[0x0F, 0, 40], &mut none, 0);
            assert_eq!(t, if real { 120_000_000 } else { SEEK_DELAY });
            assert_eq!(go(&mut f, &mut now, &[0x08], &mut none, 0).0, [0x20, 40]);
            assert_eq!(go(&mut f, &mut now, &[0x08], &mut none, 0).0, [0x21, 2]);
            // 8 セクタを書いて読み返す
            let mut w: Vec<u8> = (0..8192u32).map(|i| (i * 7 + i / 256) as u8).collect();
            let (r, t) = go(&mut f, &mut now, &[0x45, 0, 40, 0, 1, 3, 8, 0x35, 0xFF], &mut w, 8192);
            assert_eq!(r[..3], [0, 0, 0]);
            assert!(!real || (150_000_000..370_000_000).contains(&t), "{t}");
            let mut d = Vec::new();
            let (r, t) = go(&mut f, &mut now, &[0x46, 0, 40, 0, 1, 3, 8, 0x35, 0xFF], &mut d, 8192);
            assert_eq!((&r[..3], d == w), (&[0u8, 0, 0][..], true));
            assert!(!real || (150_000_000..340_000_000).contains(&t), "{t}");
            // 無いセクタは、エラーで終わる（インデックスを 2 回見るまで）
            let (r, t) = go(&mut f, &mut now, &[0x46, 0, 40, 0, 9, 3, 9, 0x35, 0xFF], &mut d, 1024);
            assert_eq!(r[..2], [0x40, 0x04]);
            assert!(!real || (166_000_000..352_000_000).contains(&t), "{t}");
            // ID を続けて読むと、順に出てくる
            let ids: Vec<u8> = (0..9).map(|_| go(&mut f, &mut now, &[0x4A, 0], &mut none, 0).0[5]).collect();
            assert!(ids.windows(2).all(|w| w[1] == w[0] % 8 + 1), "{ids:?}");
            // フォーマットは 1 周かかる
            let mut id: Vec<u8> = (1..=8u8).flat_map(|r| [40, 0, r, 3]).collect();
            let (r, t) = go(&mut f, &mut now, &[0x4D, 0, 3, 8, 0x74, 0xE5], &mut id, 32);
            assert_eq!(r[..3], [0, 0, 0]);
            assert!(!real || (160_000_000..352_000_000).contains(&t), "{t}");
            let mut d = Vec::new();
            go(&mut f, &mut now, &[0x46, 0, 40, 0, 3, 3, 3, 0x35, 0xFF], &mut d, 1024);
            assert_eq!(d, vec![0xE5; 1024]);
            // 途中で切り替えても止まらない
            f.real_speed = !real;
            let mut d = Vec::new();
            assert_eq!(go(&mut f, &mut now, &[0x46, 0, 40, 0, 1, 3, 8, 0x35, 0xFF], &mut d, 8192).0[..3], [0, 0, 0]);
            // テストのイメージには書き戻さない
            for d in 0..2 {
                f.drives[d].disk.as_mut().unwrap().dirty = false;
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    /// 2HD・1.44MB・2DD の並びが 1 回転に収まり、次に来る時刻が正しい
    #[test]
    fn layout_fits_one_turn() {
        for (dd, n, size, rot, byte) in [(false, 8, 1024, 166_666_667, 16_000), (false, 9, 1024, 166_666_667, 16_000), (false, 15, 512, 166_666_667, 16_000), (false, 18, 512, 200_000_000, 16_000), (true, 9, 512, 200_000_000, 32_000)] {
            let l = Layout::new(dd, &sectors(n, size));
            assert_eq!((l.rot_ns, l.byte_ns), (rot, byte), "{n}x{size}");
            let end = l.start[n - 1] + HEAD + size as u64 + CRC;
            assert!(end * l.byte_ns <= l.rot_ns, "{n}x{size}");
            assert!(l.start.windows(2).all(|w| w[1] >= w[0] + HEAD + size as u64 + CRC));
            for from in [0, 1_000_000, 5 * rot + 123_456] {
                let t = l.next(from, l.start[1]);
                assert!(t >= from && t < from + rot && t % rot == l.start[1] * byte);
            }
        }
        // 1 周に入りきらない並びも、詰めて 1 周に収める
        let l = Layout::new(false, &sectors(20, 1024));
        assert!((l.start[19] + HEAD + 1024 + CRC) * l.byte_ns <= l.rot_ns);
    }
}

impl Fdc {
    pub(crate) fn volatile(&self) -> Volatile {
        Volatile {
            fresh: self.fresh,
            force_ready: self.force_ready,
            diag: (self.diag, self.diag_st1, self.diag_idx),
            read_err: self.read_err,
            scan: (self.scan, self.scan_cmp),
            stat: (self.stat_ok, self.stat_err),
            t: self.t,
        }
    }
    pub(crate) fn set_volatile(&mut self, v: &Volatile) {
        self.fresh = v.fresh;
        self.force_ready = v.force_ready;
        (self.diag, self.diag_st1, self.diag_idx) = v.diag;
        self.read_err = v.read_err;
        (self.scan, self.scan_cmp) = v.scan;
        (self.stat_ok, self.stat_err) = v.stat;
        self.t = v.t;
    }

    pub fn new() -> Self {
        let d = || Drive { disk: None, cyl: 0, rot: 0, blink: false, eject_lock: false, last_access: 0 };
        Fdc {
            drives: [d(), d(), d(), d()],
            phase: Phase::Command,
            op: Op::None,
            cmd: [0; 9],
            cmd_len: 0,
            cmd_pos: 0,
            res: [0; 7],
            res_len: 0,
            res_pos: 0,
            buf: Vec::new(),
            buf_pos: 0,
            us: 0,
            hd: 0,
            c: 0,
            h: 0,
            r: 0,
            n: 0,
            eot: 0,
            mt: false,
            nd: false,
            tc: false,
            seek_int: [None; 4],
            seek_done: false,
            irq: false,
            event_at: u64::MAX,
            ctrl: 0,
            select: 0,
            media_changed: false,
            ejected: [false; 4],
            pending: [None, None],
            fresh: [false; 2],
            ejected_unread: [None, None],
            pending_at: [0; 2],
            motor: false,
            force_ready: false,
            trace: false,
            log: Vec::new(),
            stat_ok: 0,
            stat_err: 0,
            diag: false,
            diag_st1: 0,
            read_err: (0, 0),
            diag_idx: 0,
            scan: 0,
            scan_cmp: 0,
            real_speed: false,
            t: Timing::default(),
            undo: None,
        }
    }

    // ---- 実機と同じ速さ ----

    /// いまのヘッドの下のトラックの並び
    fn layout(&self) -> Layout {
        let d = &self.drives[self.us & 3];
        let none: &[Sector] = &[];
        let (dd, s) = d.disk.as_ref().map_or((false, none), |k| (k.media.is_2dd(), k.track(d.cyl as usize, self.hd as usize).map_or(none, |t| &t.sectors[..])));
        Layout::new(dd, s)
    }

    /// 受け取ったコマンドが、次に何かをする時刻（目当てのセクタのデータがヘッドの下に来る時刻など）
    fn unit_at(&mut self, now: u64) -> u64 {
        if !self.real_speed || !self.ready(self.us) {
            return now + SECTOR_DELAY;
        }
        // ヘッドが上がっていれば、下ろす時間がかかる
        let from = if now > self.t.head_until { now + self.t.load_ns } else { now };
        let l = self.layout();
        self.t.byte_ns = l.byte_ns;
        // 見つからないときは、インデックスを 2 回見るまで探す
        let missing = l.next(from, 0) + l.rot_ns;
        let at = match self.cmd[0] & 0x1F {
            // ID の読み出し：次に来る ID の終わり
            0x0A => l.start.iter().map(|&p| l.next(from + 1, p + 22)).min().unwrap_or(missing),
            // フォーマット：インデックスから 1 周
            0x0D => {
                self.t.byte_ns = l.rot_ns / (self.cmd[3] as u64 * 4).max(1);
                l.next(from, 0)
            }
            // 診断読み取り：インデックスから順に
            0x02 => match l.start.get(self.diag_idx) {
                Some(&p) if self.diag_idx == 0 => l.next(from, p) + HEAD * l.byte_ns,
                _ if !l.start.is_empty() => from + (CRC + GAP3 + HEAD) * l.byte_ns,
                _ => missing,
            },
            _ => match self.find_sector() {
                Some(i) => l.next(from, l.start[i]) + HEAD * l.byte_ns,
                None => missing,
            },
        };
        self.t.head_until = at + l.rot_ns + self.t.unload_ns;
        at
    }

    /// シークの終わりを待っているあいだは、その時刻に起こしてもらう
    fn arm_seek(&mut self) {
        if self.t.seek_at != u64::MAX && matches!(self.phase, Phase::Command | Phase::Result) {
            self.event_at = self.event_at.min(self.t.seek_at);
        }
    }

    pub fn reset(&mut self) {
        self.phase = Phase::Command;
        self.op = Op::None;
        self.cmd_pos = 0;
        self.res_len = 0;
        self.seek_int = [None; 4];
        self.seek_done = false;
        self.irq = false;
        self.event_at = u64::MAX;
        self.t.seek_at = u64::MAX;
        self.tc = false;
    }

    pub fn insert(&mut self, drive: usize, disk: Disk) {
        self.drives[drive].disk = Some(disk);
        self.drives[drive].rot = 0;
        self.media_changed = true;
        if drive < 2 {
            self.fresh[drive] = true;
        }
    }

    /// ディスクを入れ替える。ドライブが空ならすぐに入れ、入っていれば抜いてから 0.8 秒後に入れる
    pub fn swap(&mut self, drive: usize, disk: Disk, now: u64) {
        let had = self.drives[drive].disk.is_some() || (drive < 2 && self.pending[drive].is_some());
        self.eject(drive);
        if had && drive < 2 {
            self.pending[drive] = Some(disk);
            self.pending_at[drive] = now + 800_000_000;
        } else {
            self.insert(drive, disk);
        }
    }

    /// 入れ替えの途中のディスクを、時刻になったら（force なら今すぐ）入れる
    pub fn poll_pending(&mut self, now: u64, force: bool) {
        for d in 0..2 {
            if self.pending[d].is_some() && (force || now >= self.pending_at[d]) {
                let disk = self.pending[d].take().unwrap();
                self.insert(d, disk);
            }
        }
    }

    /// ドライブのディスク。入れ替えの途中なら、これから入るディスク
    pub fn disk_mut(&mut self, drive: usize) -> Option<&mut Disk> {
        if drive < 2 && self.pending[drive].is_some() {
            return self.pending[drive].as_mut();
        }
        self.drives.get_mut(drive).and_then(|d| d.disk.as_mut())
    }

    pub fn eject(&mut self, drive: usize) -> Option<Disk> {
        if drive < 2 {
            if let Some(mut disk) = self.pending[drive].take() {
                let _ = disk.flush();
            }
        }
        let d = self.drives[drive].disk.take();
        if let Some(mut disk) = d {
            let _ = disk.flush();
            self.media_changed = true;
            return Some(disk);
        }
        None
    }

    fn ready(&self, us: usize) -> bool {
        us < 2 && self.drives[us].disk.is_some()
    }

    // ---- ポート ----

    pub fn read_status(&self) -> u8 {
        // シーク中のドライブは、センスインタラプトステータスで結果を引き取るまでビジーのまま
        let mut busy = 0u8;
        for (i, s) in self.seek_int.iter().enumerate() {
            if s.is_some() {
                busy |= 1 << i;
            }
        }
        busy | match self.phase {
            Phase::Command => {
                if self.cmd_pos > 0 {
                    0x90
                } else {
                    0x80
                }
            }
            Phase::Pending => 0x10,
            Phase::Transfer => {
                if self.nd {
                    if self.op == Op::Read {
                        0xF0
                    } else {
                        0xB0
                    }
                } else {
                    0x10
                }
            }
            Phase::Result => 0xD0,
        }
    }

    pub fn read_data(&mut self, now: u64) -> u8 {
        match self.phase {
            Phase::Result => {
                let v = self.res[self.res_pos];
                self.res_pos += 1;
                self.irq = self.seek_done && self.seek_int.iter().any(|s| s.is_some());
                if self.res_pos >= self.res_len {
                    self.phase = Phase::Command;
                    self.cmd_pos = 0;
                }
                self.arm_seek();
                v
            }
            Phase::Transfer if self.nd && self.op == Op::Read => {
                let v = self.dma_read(now);
                self.irq = self.phase == Phase::Transfer || self.phase == Phase::Result;
                v
            }
            _ => 0xFF,
        }
    }

    pub fn write_data(&mut self, val: u8, now: u64) {
        match self.phase {
            Phase::Command => {
                if self.cmd_pos == 0 {
                    self.cmd_len = cmd_len(val);
                }
                self.cmd[self.cmd_pos] = val;
                self.cmd_pos += 1;
                if self.cmd_pos >= self.cmd_len {
                    self.cmd_pos = 0;
                    self.execute(now);
                    self.arm_seek();
                }
            }
            Phase::Transfer if self.nd && self.op != Op::Read => {
                self.dma_write(val, now);
            }
            _ => {}
        }
    }

    /// $E94001 への書き込み。スタンバイとソフトウェアリセットの専用口で、転送中や結果待ちのときも効く
    /// （Inside X68000 p.390・421）。
    pub fn write_aux(&mut self, val: u8) {
        match val {
            0x36 => self.reset(),
            0x34 if self.phase == Phase::Command && self.cmd_pos == 0 => self.result1(0x80),
            _ => {}
        }
    }

    /// $E94005 の読み出し。選択中ドライブにディスクが入っていれば bit7。
    pub fn read_drive_status(&self) -> u8 {
        let mut v = 0;
        for d in 0..2 {
            if self.ctrl & (1 << d) != 0 && self.drives[d].disk.is_some() {
                v |= 0x80;
            }
        }
        v
    }

    /// $E94005 への書き込み。ドライブ選択ビットが 1→0 になったときに、
    /// それまで出ていた制御ビット（点滅・イジェクト禁止・イジェクト）が効く。
    pub fn write_drive_ctrl(&mut self, val: u8) {
        let old = self.ctrl;
        for d in 0..2 {
            let m = 1u8 << d;
            if old & m != 0 && val & m == 0 {
                self.drives[d].blink = old & 0x80 != 0;
                self.drives[d].eject_lock = old & 0x40 != 0;
                if old & 0x20 != 0 && self.drives[d].disk.is_some() {
                    if let Some(mut disk) = self.drives[d].disk.take() {
                        let _ = disk.flush();
                        self.ejected_unread[d] = if self.fresh[d] { Some((disk.path.clone(), disk.write_protect)) } else { None };
                    }
                    self.ejected[d] = true;
                    self.media_changed = true;
                }
            }
        }
        self.ctrl = val;
    }

    pub fn write_drive_select(&mut self, val: u8) {
        self.select = val;
        self.motor = val & 0x80 != 0;
    }

    pub fn read_drive_select(&self) -> u8 {
        let d = (self.select & 3) as usize;
        if self.ready(d) {
            0x80
        } else {
            0
        }
    }

    // ---- コマンド ----

    fn st0(&self) -> u8 {
        (self.hd << 2) | self.us as u8
    }

    fn result7(&mut self, st0: u8, st1: u8, st2: u8) {
        self.diag = false;
        self.scan = 0;
        self.res = [st0 | self.st0(), st1, st2, self.c, self.h, self.r, self.n];
        if self.us < 2 {
            self.fresh[self.us] = false;
        }
        if st0 & 0xC0 != 0 {
            self.stat_err += 1;
        } else {
            self.stat_ok += 1;
        }
        if self.trace && self.log.len() < 100000 {
            self.log.push(format!("FDC res {:02X?} pos={}", self.res, self.buf_pos));
        }
        self.res_len = 7;
        self.res_pos = 0;
        self.phase = Phase::Result;
        self.op = Op::None;
        self.irq = true;
        self.event_at = u64::MAX;
    }

    fn result1(&mut self, v: u8) {
        if self.trace && self.log.len() < 100000 {
            self.log.push(format!("FDC res1 {:02X}", v));
        }
        self.res[0] = v;
        self.res_len = 1;
        self.res_pos = 0;
        self.phase = Phase::Result;
    }

    fn execute(&mut self, now: u64) {
        if self.trace && self.log.len() < 100000 {
            self.log.push(format!("FDC cmd {:02X?} t={}us", &self.cmd[..self.cmd_len], now / 1000));
        }
        let c = self.cmd[0];
        let op = c & 0x1F;
        match op {
            0x03 => {
                self.nd = self.cmd[2] & 1 != 0;
                self.t.step_ns = (16 - (self.cmd[1] >> 4) as u64) * 1_000_000;
                // 0 は 16 とみなす
                self.t.unload_ns = (((self.cmd[1] & 15) as u64 + 15) % 16 + 1) * 16_000_000;
                self.t.load_ns = (self.cmd[2] >> 1) as u64 * 2_000_000;
            }
            0x04 => {
                let us = (self.cmd[1] & 3) as usize;
                let mut v = (self.cmd[1] & 7) | 0x08;
                if us < 2 {
                    if self.drives[us].cyl == 0 {
                        v |= 0x10;
                    }
                    if let Some(d) = &self.drives[us].disk {
                        v |= 0x20;
                        if d.write_protect {
                            v |= 0x40;
                        }
                    }
                } else {
                    v |= 0x80;
                }
                self.result1(v);
            }
            0x07 | 0x0F => {
                let us = (self.cmd[1] & 3) as usize;
                let ncn = if op == 0x07 { 0 } else { self.cmd[2] };
                let mut steps = 0;
                if us < 2 {
                    steps = self.drives[us].cyl.abs_diff(ncn.min(84)) as u64;
                    self.drives[us].cyl = ncn.min(84);
                }
                // つながっていないドライブ（2・3）は、トラック 0 の信号が返らないので装置異常（EC）で終わる。
                // 本体はこれでドライブの台数を数える。ここを「空のドライブ」と同じ答えにすると 4 台あることになり、
                // RAM ディスクなどのドライブ名が後ろへずれる（C: が RAM ディスクだと決めているソフトが動かない）。
                let st = if us >= 2 {
                    0x78
                } else if self.ready(us) || self.force_ready {
                    0x20
                } else {
                    0x68
                } | us as u8;
                self.seek_int[us] = Some(st);
                self.phase = Phase::Command;
                // 完了割り込みは少し後に出す
                self.event_at = now + SEEK_DELAY;
                if self.real_speed && us < 2 {
                    // 2 台を同時に動かしているときは、遅いほうに合わせる
                    let before = if self.t.seek_at == u64::MAX { 0 } else { self.t.seek_at };
                    self.t.seek_at = before.max(now + (steps * self.t.step_ns).max(SEEK_DELAY));
                    self.event_at = self.t.seek_at;
                    if steps > 0 {
                        // 動いたあとは、ヘッドが落ち着くまで読めない（次の読み書きで、ヘッドを下ろす時間を待つ）
                        self.t.head_until = 0;
                    }
                }
            }
            0x08 => {
                // シーク完了の割り込みが出ているドライブの結果を返す
                let done = if self.seek_done { (0..4).find(|&i| self.seek_int[i].is_some()) } else { None };
                match done {
                    Some(us) => {
                        let st = self.seek_int[us].take().unwrap();
                        self.res[0] = st;
                        self.res[1] = if us < 2 { self.drives[us].cyl } else { 0 };
                        self.res_len = 2;
                        self.res_pos = 0;
                        self.phase = Phase::Result;
                        if self.seek_int.iter().all(|s| s.is_none()) {
                            self.seek_done = false;
                            self.irq = false;
                        }
                        if self.trace && self.log.len() < 100000 {
                            self.log.push(format!("FDC sense {:02X} {:02X}", self.res[0], self.res[1]));
                        }
                    }
                    None => self.result1(0x80),
                }
            }
            0x05 | 0x06 | 0x09 | 0x0C | 0x02 | 0x11 | 0x19 | 0x1D => {
                self.mt = c & 0x80 != 0;
                self.us = (self.cmd[1] & 3) as usize;
                self.hd = (self.cmd[1] >> 2) & 1;
                self.c = self.cmd[2];
                self.h = self.cmd[3];
                self.r = self.cmd[4];
                self.n = self.cmd[5];
                self.eot = self.cmd[6];
                // 比較（SCAN）は、ディスクのデータとメモリから送られてくるデータを比べる。データの向きは書き込みと同じ
                self.scan = if matches!(op, 0x11 | 0x19 | 0x1D) { op } else { 0 };
                self.scan_cmp = 0;
                self.op = if op == 0x05 || op == 0x09 || self.scan != 0 { Op::Write } else { Op::Read };
                self.diag = op == 0x02;
                self.diag_st1 = 0;
                self.diag_idx = 0;
                self.tc = false;
                self.phase = Phase::Pending;
                self.event_at = self.unit_at(now);
            }
            0x0A if self.real_speed => {
                self.us = (self.cmd[1] & 3) as usize;
                self.hd = (self.cmd[1] >> 2) & 1;
                self.phase = Phase::Pending;
                self.event_at = self.unit_at(now);
            }
            0x0A => {
                self.us = (self.cmd[1] & 3) as usize;
                self.hd = (self.cmd[1] >> 2) & 1;
                self.read_id(None);
            }
            0x0D => {
                self.us = (self.cmd[1] & 3) as usize;
                self.hd = (self.cmd[1] >> 2) & 1;
                self.n = self.cmd[2];
                self.op = Op::Format;
                self.tc = false;
                self.phase = Phase::Pending;
                self.event_at = self.unit_at(now);
            }
            0x14 | 0x15 | 0x16 => {
                // μPD72065 のスタンバイ／ソフトウェアリセット。結果はない。
                if op == 0x16 {
                    self.reset();
                } else if op == 0x14 {
                    // RESET STANDBY だけは、無効なコマンドと同じ $80 を返す（Inside X68000 p.420）
                    self.result1(0x80);
                }
            }
            _ => self.result1(0x80),
        }
    }

    /// ID の読み出し。`near` は、いまヘッドの下にあるセクタの番号（実機と同じ速さのとき）
    fn read_id(&mut self, near: Option<usize>) {
        if !self.ready(self.us) {
            self.result7(0x48, 0, 0);
            return;
        }
        let us = self.us;
        let (cyl, hd) = (self.drives[us].cyl as usize, self.hd as usize);
        let rot = near.unwrap_or(self.drives[us].rot);
        let id = self.drives[us].disk.as_ref().and_then(|d| d.track(cyl, hd)).and_then(|t| {
            if t.sectors.is_empty() {
                None
            } else {
                let s = &t.sectors[rot % t.sectors.len()];
                Some((s.c, s.h, s.r, s.n))
            }
        });
        self.drives[us].rot = rot.wrapping_add(1);
        match id {
            Some((c, h, r, n)) => {
                self.c = c;
                self.h = h;
                self.r = r;
                self.n = n;
                self.result7(0, 0, 0);
            }
            None => self.result7(0x40, 0x01, 0),
        }
    }

    /// 時刻が来たときの処理
    pub fn event(&mut self, now: u64) {
        self.event_at = u64::MAX;
        match self.phase {
            Phase::Command | Phase::Result => {
                if self.t.seek_at != u64::MAX && now < self.t.seek_at {
                    self.arm_seek();
                    return;
                }
                self.t.seek_at = u64::MAX;
                if self.seek_int.iter().any(|s| s.is_some()) {
                    self.seek_done = true;
                    self.irq = true;
                }
            }
            Phase::Pending if self.cmd[0] & 0x1F == 0x0A => {
                let l = self.layout();
                // ID の終わり（始まりから 22 バイト）が、いま通り過ぎたもの
                let pos = now % l.rot_ns / l.byte_ns;
                let near = (0..l.start.len()).min_by_key(|&i| pos.abs_diff(l.start[i] + 22));
                self.read_id(near);
            }
            Phase::Pending => {
                self.begin_sector(now);
                if self.phase == Phase::Transfer {
                    self.t.byte_at = now + self.t.byte_ns;
                }
            }
            Phase::Transfer => {}
        }
        self.arm_seek();
    }

    fn find_sector(&self) -> Option<usize> {
        let d = self.drives[self.us].disk.as_ref()?;
        let t = d.track(self.drives[self.us].cyl as usize, self.hd as usize)?;
        // ID が読めないセクタ（D88 の状態 $E0）は、無いものとして扱う
        t.sectors.iter().position(|s| s.status != crate::disk::ST_NO_ID && s.c == self.c && s.h == self.h && s.r == self.r && s.n == self.n)
    }

    fn begin_sector(&mut self, now: u64) {
        let us = self.us;
        if !self.ready(us) {
            self.result7(0x48, 0, 0);
            return;
        }
        self.drives[us].last_access = now;
        if self.diag {
            self.begin_diag();
            return;
        }
        if self.scan != 0 {
            // 比べる相手のセクタを読んでおく
            match self.find_sector() {
                Some(i) => {
                    let d = self.drives[us].disk.as_ref().unwrap();
                    let t = d.track(self.drives[us].cyl as usize, self.hd as usize).unwrap();
                    self.buf.clear();
                    self.buf.extend_from_slice(&t.sectors[i].data);
                    self.buf_pos = 0;
                    self.scan_cmp = 0;
                    self.phase = Phase::Transfer;
                    if self.nd {
                        self.irq = true;
                    }
                }
                None => self.result7(0x40, 0x04, 0),
            }
            return;
        }
        match self.op {
            Op::Read => match self.find_sector() {
                Some(i) => {
                    // 読めないセクタ（D88 に記録されている状態）
                    let (status, deleted) = {
                        let d = self.drives[us].disk.as_ref().unwrap();
                        let s = &d.track(self.drives[us].cyl as usize, self.hd as usize).unwrap().sectors[i];
                        (s.status, s.deleted)
                    };
                    self.read_err = (0, 0);
                    match status {
                        crate::disk::ST_ID_CRC => {
                            // ID の CRC エラー。データは読まれない。
                            self.result7(0x40, 0x20, 0);
                            return;
                        }
                        crate::disk::ST_NO_DATA => {
                            // データのアドレスマークが無い
                            self.result7(0x40, 0x01, 0x01);
                            return;
                        }
                        // データの CRC エラー。データは転送され、セクタの終わりでエラーになる。
                        crate::disk::ST_DATA_CRC => self.read_err = (0x20, 0x20),
                        _ => {}
                    }
                    // 削除データのセクタを普通の読み出しで読んだ（またはその逆）ときは、そのセクタで終わって CM が立つ
                    if deleted != (self.cmd[0] & 0x1F == 0x0C) {
                        if self.cmd[0] & 0x20 != 0 {
                            // SK = 1：そのセクタを飛ばして次へ進む（Inside X68000 p.403）
                            self.read_err = (0, 0);
                            self.next_sector(now, false);
                            return;
                        }
                        self.read_err.1 |= 0x40;
                    }
                    let d = self.drives[us].disk.as_ref().unwrap();
                    let t = d.track(self.drives[us].cyl as usize, self.hd as usize).unwrap();
                    self.buf.clear();
                    self.buf.extend_from_slice(&t.sectors[i].data);
                    self.buf_pos = 0;
                    self.phase = Phase::Transfer;
                    if self.nd {
                        self.irq = true;
                    }
                }
                None => self.result7(0x40, 0x04, 0),
            },
            Op::Write => {
                if self.drives[us].disk.as_ref().unwrap().write_protect {
                    self.result7(0x40, 0x02, 0);
                    return;
                }
                match self.find_sector() {
                    Some(_) => {
                        self.buf.clear();
                        self.buf.resize(128usize << (self.n & 7), 0);
                        self.buf_pos = 0;
                        self.phase = Phase::Transfer;
                        if self.nd {
                            self.irq = true;
                        }
                    }
                    None => self.result7(0x40, 0x04, 0),
                }
            }
            Op::Format => {
                if self.drives[us].disk.as_ref().unwrap().write_protect {
                    self.result7(0x40, 0x02, 0);
                    return;
                }
                let sc = self.cmd[3] as usize;
                if sc == 0 {
                    self.finish_format();
                    return;
                }
                self.buf.clear();
                self.buf.resize(sc * 4, 0);
                self.buf_pos = 0;
                self.phase = Phase::Transfer;
            }
            Op::None => {}
        }
    }

    /// 診断読み取り（READ DIAGNOSTIC）の 1 セクタ分を用意する。
    ///
    /// ID が合うセクタを探さず、インデックスの直後から並んでいる順に、コマンドで指定された長さだけ読む。
    /// ID が指定と違えば ND、長さが違えば CRC が合わないので DE が立つが、コマンドは最後まで続き、正常終了になる。
    /// ID の比較にセクタ番号（R）は使わない。並んでいる順に読むので、R は合わないのがふつうだからである。
    /// 2 つのソフトの期待から決めた：エメラルドドラゴンは N=1 で読んで DE+ND を期待し（R は合っている）、
    /// MUSIC STUDIO PRO-68K は R=2〜4・N=3 で先頭のセクタを読んで ND が立たないことを期待する
    /// （立つと「このディスクはフォーマットされていません」と出し、OK でディスクを初期化してしまう）。
    /// 標準の 1024 バイトのディスクを N=1 で読ませて、返るエラーでディスクの形式を確かめるソフトがある
    /// （グロディアのゲームは ST0 が正常終了、ST1 が DE+ND であることを見ている）。
    fn begin_diag(&mut self) {
        let us = self.us;
        let want = 128usize << (self.n & 7);
        let (c, h, n) = (self.c, self.h, self.n);
        let idx = self.diag_idx;
        let mut st1 = 0u8;
        let mut data: Vec<u8> = Vec::with_capacity(want);
        let found = {
            let d = self.drives[us].disk.as_ref().unwrap();
            match d.track(self.drives[us].cyl as usize, self.hd as usize) {
                Some(t) if !t.sectors.is_empty() => {
                    let s = &t.sectors[idx % t.sectors.len()];
                    if !(s.c == c && s.h == h && s.n == n) {
                        st1 |= 0x04;
                    }
                    if s.n != n || s.status == crate::disk::ST_DATA_CRC {
                        st1 |= 0x20;
                    }
                    data.extend_from_slice(&s.data[..want.min(s.data.len())]);
                    true
                }
                _ => false,
            }
        };
        if !found {
            // フォーマットされていないトラック
            self.result7(0x40, 0x01, 0);
            return;
        }
        // 実際のセクタより長く読ませたときは、後ろはギャップの値で埋める
        data.resize(want, 0x4E);
        self.diag_st1 |= st1;
        self.buf = data;
        self.buf_pos = 0;
        self.phase = Phase::Transfer;
        if self.nd {
            self.irq = true;
        }
    }

    /// 診断読み取りの 1 セクタ分が終わった（または打ち切られた）
    fn finish_diag(&mut self, now: u64) {
        let full = self.buf_pos >= self.buf.len();
        let tc = self.tc;
        self.tc = false;
        let st1 = self.diag_st1;
        let st2 = if st1 & 0x20 != 0 { 0x20 } else { 0 };
        if tc || self.r == self.eot {
            if full {
                self.r = self.r.wrapping_add(1);
            }
            self.diag = false;
            self.result7(0, st1, st2);
        } else {
            self.r = self.r.wrapping_add(1);
            self.diag_idx += 1;
            self.phase = Phase::Pending;
            self.event_at = self.unit_at(now);
        }
    }

    /// 比較（SCAN EQUAL／LOW OR EQUAL／HIGH OR EQUAL）の 1 セクタ分が終わった。
    ///
    /// 条件に合うセクタが見つかればそこで終わり（同じだったときは ST2 の SH が立つ）。最後のセクタまで合わなければ
    /// ST2 の SN が立つ。Human68k は VERIFY ON のとき、書き込んだあとにこれで確かめる。
    fn finish_scan(&mut self, now: u64) {
        let tc = self.tc;
        self.tc = false;
        let hit = match self.scan {
            0x11 => self.scan_cmp == 0,
            0x19 => self.scan_cmp <= 0,
            _ => self.scan_cmp >= 0,
        };
        if hit {
            self.result7(0, 0, if self.scan_cmp == 0 { 0x08 } else { 0 });
        } else if tc || self.r == self.eot {
            self.result7(0, 0, 0x04);
        } else {
            let step = if self.cmd[8] == 2 { 2 } else { 1 };
            self.r = self.r.wrapping_add(step);
            self.phase = Phase::Pending;
            self.event_at = self.unit_at(now);
        }
    }

    /// DMA 転送を求めているか
    pub fn drq(&self, now: u64) -> bool {
        self.phase == Phase::Transfer && !self.nd && (!self.real_speed || now >= self.t.byte_at)
    }

    /// 1 バイトずつ送っている途中なら、次のバイトの時刻に起こしてもらう
    pub fn arm_byte(&mut self) {
        if self.real_speed && self.phase == Phase::Transfer && !self.nd {
            self.event_at = self.t.byte_at;
        }
    }

    /// DMAC からターミナルカウントが来た
    pub fn terminal_count(&mut self) {
        self.tc = true;
    }

    /// デバイス → メモリ
    pub fn dma_read(&mut self, now: u64) -> u8 {
        if self.phase != Phase::Transfer || self.op != Op::Read {
            return 0xFF;
        }
        let v = self.buf[self.buf_pos];
        self.buf_pos += 1;
        self.t.byte_at += self.t.byte_ns;
        self.after_byte(now);
        v
    }

    /// メモリ → デバイス
    pub fn dma_write(&mut self, val: u8, now: u64) {
        if self.phase != Phase::Transfer || self.op == Op::Read {
            return;
        }
        if self.scan != 0 {
            // 比較。どちらかが 0xFF のバイトは比べない。最初に違ったバイトで大小が決まる
            let disk = self.buf[self.buf_pos];
            if self.scan_cmp == 0 && val != 0xFF && disk != 0xFF && val != disk {
                self.scan_cmp = if disk < val { -1 } else { 1 };
            }
        } else {
            self.buf[self.buf_pos] = val;
        }
        self.buf_pos += 1;
        self.t.byte_at += self.t.byte_ns;
        self.after_byte(now);
    }

    /// DMA で 1 バイト転送するたびに、DMAC の後始末が済んでから呼ぶ。
    /// ターミナルカウントは最後のバイトと同時に届くので、セクタの終わりの判断はここでする。
    pub fn check_tc(&mut self, now: u64) {
        if self.phase == Phase::Transfer && !self.nd && (self.tc || self.buf_pos >= self.buf.len()) {
            self.finish_unit(now);
            self.arm_seek();
        }
    }

    fn after_byte(&mut self, now: u64) {
        if self.nd && (self.tc || self.buf_pos >= self.buf.len()) {
            self.finish_unit(now);
        }
    }

    fn finish_unit(&mut self, now: u64) {
        if self.diag {
            self.finish_diag(now);
            return;
        }
        if self.scan != 0 {
            self.finish_scan(now);
            return;
        }
        let full = self.buf_pos >= self.buf.len();
        match self.op {
            Op::Write => {
                // 途中で打ち切られたセクタは、残りを 0 で埋めて書く
                if self.buf_pos > 0 {
                    self.commit_sector();
                }
            }
            Op::Format => {
                if full {
                    self.finish_format();
                } else {
                    self.result7(0x40, 0, 0);
                }
                return;
            }
            _ => {}
        }
        if self.op == Op::Read && self.read_err != (0, 0) && full {
            let (st1, st2) = std::mem::take(&mut self.read_err);
            self.tc = false;
            if st1 == 0 {
                // CM だけのときは正常終了の扱い
                self.r = self.r.wrapping_add(1);
            }
            self.result7(if st1 != 0 { 0x40 } else { 0 }, st1, st2);
            return;
        }
        let whole = full;
        let tc = self.tc;
        self.tc = false;
        if tc && !whole {
            // セクタの途中で終了。ID は進めない。
            self.result7(0, 0, 0);
            return;
        }
        self.next_sector(now, tc);
    }

    /// 次のセクタへ進む。`tc` なら、ID だけ進めて終わる。
    fn next_sector(&mut self, now: u64, tc: bool) {
        let mut end_of_cyl = false;
        if self.r == self.eot {
            if self.mt && self.hd == 0 {
                self.hd = 1;
                self.h = 1;
                self.r = 1;
            } else {
                end_of_cyl = true;
            }
        } else {
            self.r = self.r.wrapping_add(1);
        }
        if tc {
            if end_of_cyl {
                self.c = self.c.wrapping_add(1);
                self.r = 1;
            }
            self.result7(0, 0, 0);
        } else if end_of_cyl {
            self.c = self.c.wrapping_add(1);
            self.r = 1;
            self.result7(0x40, 0x80, 0);
        } else {
            self.phase = Phase::Pending;
            self.event_at = self.unit_at(now);
        }
    }

    fn commit_sector(&mut self) {
        let us = self.us;
        if let Some(i) = self.find_sector() {
            let cyl = self.drives[us].cyl as usize;
            let hd = self.hd as usize;
            let buf = std::mem::take(&mut self.buf);
            let deleted = self.cmd[0] & 0x1F == 0x09;
            if let Some(d) = self.drives[us].disk.as_mut() {
                if let Some(t) = d.track_mut(cyl, hd) {
                    keep_track(&mut self.undo, us, cyl, hd, t);
                    let s = &mut t.sectors[i];
                    let n = buf.len().min(s.data.len());
                    s.data[..n].copy_from_slice(&buf[..n]);
                    // 書き直したセクタは正常に読める
                    s.status = 0;
                    s.deleted = deleted;
                    t.present = true;
                }
                d.dirty = true;
            }
            self.buf = buf;
        }
    }

    fn finish_format(&mut self) {
        let us = self.us;
        let cyl = self.drives[us].cyl as usize;
        let hd = self.hd as usize;
        let n = self.cmd[2] & 7;
        let fill = self.cmd[5];
        let size = 128usize << n;
        let sectors: Vec<Sector> = self
            .buf
            .chunks_exact(4)
            .map(|id| Sector { c: id[0], h: id[1], r: id[2], n: id[3], data: vec![fill; size], ..Default::default() })
            .collect();
        if let Some(d) = self.drives[us].disk.as_mut() {
            if let Some(t) = d.track_mut(cyl, hd) {
                keep_track(&mut self.undo, us, cyl, hd, t);
                *t = Track { sectors, present: true };
                d.dirty = true;
            }
        }
        if let Some(last) = self.buf.chunks_exact(4).last() {
            self.c = last[0];
            self.h = last[1];
            self.r = last[2];
            self.n = last[3];
        }
        self.result7(0, 0, 0);
    }
}
