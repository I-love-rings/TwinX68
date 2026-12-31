//! CPU とバスをまとめた 1 台分のマシン。

use crate::bus::{Accel, Config, Model, Roms, X68k, XEL_MPU_030};
use crate::disk::Disk;
use crate::cdrom::CdMedia;
use crate::scsi::{ScsiDisk, Spc};
use m68k::{Cpu, CpuType};
use std::path::{Path, PathBuf};

// ステートセーブ（実装は state.rs。`Machine::save_state` / `Machine::load_state` もそちらにある）
pub use crate::state::{state_info, StateInfo, STATE_VERSION};

pub struct Machine {
    pub cpu: Cpu,
    pub bus: X68k,
    /// Xellent30 の、いま止まっているほうの MPU（68000 が動いているあいだは 68030、その逆も）
    pub cpu_alt: Option<Cpu>,
    /// バスへ伝えた CACR の値（キャッシュの設定が変わったら速さを決め直す）
    pub(crate) cacr_seen: u32,
    /// 空ループ（自分自身へ飛ぶ DBRA）を、10MHz の 68000 と同じ速さにする。間を空ループで取っている古いソフトが、
    /// 速い MPU でも同じ間になる。
    pub wait_loop: bool,
    /// この番地を通った時刻（ns）と、そのときのスタックの先頭（戻り先）を `pass_log` に残す（調査用。0 なら何もしない）
    pub pass_pc: u32,
    pub pass_log: Vec<(u64, u32)>,
}

/// BIOS フォルダから ROM を読む
pub fn load_roms(dir: &Path, model: Model, accel: Accel) -> Result<Roms, String> {
    // 060turbo は、68060 でも動くように作り直した ROM を使う
    let turbo060 = model.is_030() && accel == Accel::Turbo060;
    let find = |names: &[&str]| -> Option<PathBuf> {
        fn walk(dir: &Path, names: &[&str], depth: u32) -> Option<PathBuf> {
            let rd = std::fs::read_dir(dir).ok()?;
            let mut subs = Vec::new();
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    subs.push(p);
                } else if let Some(n) = p.file_name().and_then(|n| n.to_str()) {
                    if names.iter().any(|x| x.eq_ignore_ascii_case(n)) {
                        return Some(p);
                    }
                }
            }
            if depth > 0 {
                for s in subs {
                    if let Some(p) = walk(&s, names, depth - 1) {
                        return Some(p);
                    }
                }
            }
            None
        }
        walk(dir, names, 2)
    };
    let ipl_names: &[&str] = match model {
        Model::X68000 => &["IPLROM.DAT"],
        Model::Xvi => &["IPLROMXV.DAT"],
        Model::Compact => &["IPLROMCO.DAT"],
        Model::X68030 if turbo060 => &["IPLROM30S.DAT"],
        Model::X68030 => &["IPLROM30.DAT"],
    };
    let ipl_path = find(ipl_names).ok_or_else(|| format!("{} が BIOS フォルダに見つかりません", ipl_names[0]))?;
    let ipl = std::fs::read(&ipl_path).map_err(|e| format!("{}: {}", ipl_path.display(), e))?;
    if ipl.len() != 0x20000 {
        return Err(format!("{} の大きさが 128KB ではありません", ipl_path.display()));
    }
    // X68030 は専用の CGROM があればそちらを使う
    let cg_path = if model.is_030() { find(&["CGROM30.DAT"]) } else { None };
    let cg_path = cg_path.or_else(|| find(&["CGROM.DAT"])).ok_or_else(|| "CGROM.DAT が BIOS フォルダに見つかりません".to_string())?;
    let cg = std::fs::read(&cg_path).map_err(|e| format!("{}: {}", cg_path.display(), e))?;
    if cg.len() != 0xC0000 {
        return Err(format!("{} の大きさが 768KB ではありません", cg_path.display()));
    }
    // $FC0000 からの ROM。X68030 は ROM30.DAT があればそれを、無ければ XVI と同じ内蔵 SCSI の ROM を使う。
    let scsi_in = if turbo060 {
        // 060turbo 用の ROM は 2 つで 1 組
        Some(find(&["ROM30S.DAT"]).ok_or_else(|| "ROM30S.DAT が BIOS フォルダに見つかりません（060turbo には IPLROM30S.DAT と ROM30S.DAT が要ります）".to_string())?)
    } else if model.is_030() {
        find(&["ROM30.DAT"])
    } else {
        None
    };
    let scsi_in = scsi_in.or_else(|| find(&["SCSIINROM.DAT"])).and_then(|p| std::fs::read(p).ok());
    // SCSI ボードの ROM には、$EA0020 から始まる形と、$EA0000 から始まる形（先頭 $20 バイトは
    // SPC のレジスタの場所なので空き）がある。「SCSIEX」の印の位置で見分けて、前者にそろえる。
    let scsi_ex = find(&["SCSIEXROM.DAT"]).and_then(|p| std::fs::read(p).ok()).map(|d| {
        if d.len() > 0x4A && &d[0x44..0x4A] == b"SCSIEX" && &d[0x24..0x2A] != b"SCSIEX" {
            d[0x20..].to_vec()
        } else {
            d
        }
    });
    let polyphon = find(&["U17-EPROM.ROM", "POLYPHON.ROM"]).and_then(|p| std::fs::read(p).ok());
    // 060turbo の互換モードで使う、X68030 本体の ROM（無ければ 060turbo 用の ROM のまま）
    let stock = if turbo060 {
        let read = |n: &str| find(&[n]).and_then(|p| std::fs::read(p).ok());
        read("IPLROM30.DAT").filter(|d| d.len() == 0x20000).map(|d| (d, read("ROM30.DAT").or_else(|| read("SCSIINROM.DAT"))))
    } else {
        None
    };
    Ok(Roms { ipl, cg, scsi_in, scsi_ex, polyphon, stock, stock_on: false })
}

/// 10MHz の 68000 が、メインメモリの「DBRA Dn,自分自身」を 1 回まわる時間（10 クロック）
const WAIT_LOOP_NS: u64 = 1_000;
/// 同じ命令が ROM にあるとき（ウェイトが 2 クロック入る）
const WAIT_LOOP_ROM_NS: u64 = 1_200;

impl Machine {
    pub fn new(mut cfg: Config, roms: Roms, sram: Option<Vec<u8>>) -> Self {
        cfg.normalize();
        let t030 = if cfg.mmu { CpuType::M68030 } else { CpuType::M68EC030 };
        let cpu = match (cfg.model.is_030(), cfg.accel) {
            (true, Accel::Turbo040) => Cpu::with_type(CpuType::M68040),
            (true, Accel::Turbo060) => Cpu::with_type(CpuType::M68060),
            (true, _) => Cpu::with_type(t030),
            _ => Cpu::new(),
        };
        let cpu_alt = (cfg.accel == Accel::Xellent30).then(|| Cpu::with_type(t030));
        let mut m = Machine { cpu, bus: X68k::new(cfg, roms, sram), cpu_alt, cacr_seen: 0, wait_loop: false, pass_pc: 0, pass_log: Vec::new() };
        m.sync_cpu();
        m.reset();
        m
    }

    /// 設定から決まる、CPU コアの動かし方（ステートに入らないもの）を入れ直す
    pub(crate) fn sync_cpu(&mut self) {
        // 060turbo のローカルメモリは 16MB より上にあるので、アドレスを 32 ビットのまま渡す
        self.cpu.set_wide(!self.bus.accel.himem.is_empty());
    }

    /// Xellent30 の MPU の切り替え。ポートのビット 2 が変わった命令の直後に呼ぶ。
    /// 68030 へ替えるときは、68000 をその場で止めて、68030 を RAM の $0・$4 のベクタから始める。
    /// 68000 へ戻すときは、止めたところから続ける。
    #[cold]
    fn xel_switch(&mut self) {
        self.bus.accel.xel_switch = false;
        let want = self.bus.accel.xel_port & XEL_MPU_030 != 0;
        if want == self.bus.accel.cpu030 {
            return;
        }
        let Some(alt) = self.cpu_alt.as_mut() else {
            return;
        };
        std::mem::swap(&mut self.cpu, alt);
        self.bus.set_xel030(want);
        if want {
            self.cpu.reset(&mut self.bus);
        }
    }

    /// リセットボタン
    pub fn reset(&mut self) {
        // Xellent30 は 68000 へ戻る
        if self.bus.accel.cpu030 {
            if let Some(alt) = self.cpu_alt.as_mut() {
                std::mem::swap(&mut self.cpu, alt);
            }
            self.bus.set_xel030(false);
        }
        self.bus.accel_reset();
        self.bus.reset_devices();
        self.bus.sv = Default::default();
        self.bus.power_off = false;
        self.bus.set_boot_overlay(true);
        self.cpu.reset(&mut self.bus);
        self.bus.set_boot_overlay(false);
    }

    /// 1 フレーム分実行する
    pub fn run_frame(&mut self) {
        self.bus.frame_done = false;
        // 画面が止まっていても戻ってこられるように、上限を決めておく
        let limit = self.bus.now + 40_000_000;
        while !self.bus.frame_done && self.bus.now < limit {
            self.step_once();
        }
        self.bus.flush_ticks();
    }

    /// 1 命令（止まっているときは次の出来事まで）進める。
    #[inline]
    fn step_once(&mut self) {
        let ipl = self.bus.ipl();
        let (pc, t0) = (self.cpu.pc, self.bus.now);
        // 奇数の番地なら「trap #6 / dc.w 0」（速さをそろえる受け口の呼び出し）を通ったとき
        let hit = self.pass_pc != 0
            && if self.pass_pc & 1 == 0 {
                pc == self.pass_pc
            } else {
                pc < 0xC0_0000 && [0x4E, 0x46, (self.pass_pc >> 9) as u8 & 0x7F, (self.pass_pc >> 1) as u8].iter().enumerate().all(|(k, b)| m68k::Bus::read8(&mut self.bus, pc + k as u32).ok() == Some(*b))
            };
        if hit {
            let sp = self.cpu.a[7];
            let ret = (0..4).fold(0, |v, k| v << 8 | m68k::Bus::read8(&mut self.bus, sp.wrapping_add(k)).unwrap_or(0) as u32);
            self.pass_log.push((t0, ret));
        }
        self.bus.loop_10mhz = self.wait_loop;
        let c = if self.cpu.stopped && ipl == 0 {
            self.bus.skip_to_next_event()
        } else {
            self.cpu.step(&mut self.bus, ipl)
        };
        self.bus.advance(c);
        // 自分自身へ飛ぶ命令（空ループの DBRA）は、10MHz の 68000 より速くは回さない
        if self.wait_loop && self.cpu.pc == pc && !self.cpu.stopped {
            let d = self.bus.now - t0;
            let want = if (0xFC_0000..0x100_0000).contains(&pc) { WAIT_LOOP_ROM_NS } else { WAIT_LOOP_NS };
            if d < want {
                self.bus.advance_ns((want - d) as u32);
            }
        }
        if self.cpu.cacr != self.cacr_seen {
            self.cacr_seen = self.cpu.cacr;
            self.bus.set_cacr(self.cpu.cacr);
        }
        if self.bus.hostfs.pending != 0 {
            self.hostfs_call();
        }
        if self.bus.accel.xel_switch {
            self.xel_switch();
        }
    }

    /// ホストのフォルダを見せる装置への呼び出し。ドライバがポートに書いた命令が終わったところで処理する。
    /// リクエストヘッダの番地は A5。D0 には 0（WindrvXM 方式では処理の番号、WINDRV 互換ではエラーなし）を返す。
    #[cold]
    fn hostfs_call(&mut self) {
        self.bus.hostfs.pending = 0;
        let a5 = self.cpu.a[5];
        let mut h = std::mem::take(&mut self.bus.hostfs);
        // ドライバの渡す番地は論理アドレス。060turbo.sys などを組み込むと、ドライバもバッファも 16MB より上の
        // ローカルメモリに置かれ、MMU も有効になるので、MPU と同じ変換を通して読み書きする
        let mut mem = LogicalMem { cpu: &mut self.cpu, bus: &mut self.bus, page: !0, phys: 0, wr: false };
        h.exec(&mut mem, a5);
        self.bus.hostfs = h;
        self.cpu.d[0] = 0;
    }

    /// 指定した時間分実行する。その間に 1 画面ができあがったら true を返す。
    pub fn run_slice(&mut self, ns: u64) -> bool {
        self.bus.frame_done = false;
        let limit = self.bus.now + ns;
        while self.bus.now < limit {
            self.step_once();
        }
        self.bus.flush_ticks();
        self.bus.frame_done
    }

    pub fn insert_floppy(&mut self, drive: usize, path: &Path) -> Result<(), String> {
        // いま入っているディスクへの書き込みを先にファイルへ出す（同じイメージを入れ直すときに、古い中身を読まないように）
        self.flush_disks();
        let disk = Disk::load(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let now = self.bus.now;
        self.bus.fdc.swap(drive, disk, now);
        Ok(())
    }

    pub fn eject_floppy(&mut self, drive: usize) {
        self.bus.fdc.eject(drive);
    }

    pub fn floppy_path(&self, drive: usize) -> Option<PathBuf> {
        if let Some(Some(d)) = self.bus.fdc.pending.get(drive) {
            return Some(d.path.clone());
        }
        self.bus.fdc.drives[drive].disk.as_ref().map(|d| d.path.clone())
    }

    pub fn flush_disks(&mut self) {
        for d in self.bus.fdc.drives.iter_mut() {
            if let Some(disk) = d.disk.as_mut() {
                let _ = disk.flush();
            }
        }
        for disk in self.bus.fdc.pending.iter_mut().flatten() {
            let _ = disk.flush();
        }
    }

    fn spc(&self) -> &Spc {
        if self.bus.spc_in.present {
            &self.bus.spc_in
        } else {
            &self.bus.spc_ex
        }
    }

    fn spc_mut(&mut self) -> &mut Spc {
        if self.bus.spc_in.present {
            &mut self.bus.spc_in
        } else {
            &mut self.bus.spc_ex
        }
    }

    /// CD-ROM ドライブをつなぐ（SCSI があるときだけ）。ハードディスクをつなぎ終えてから呼ぶ。
    /// ID 0 が空いていれば ID 0、ふさがっていれば ID 6 になる。
    pub fn attach_cd_drive(&mut self) -> Option<usize> {
        self.spc_mut().attach_cd_drive()
    }

    /// CD-ROM ドライブを、指定の SCSI ID につなぐ。SCSI が無いか、その ID がふさがっていれば false。
    pub fn attach_cd_drive_at(&mut self, id: usize) -> bool {
        self.spc_mut().attach_cd_drive_at(id)
    }

    /// ID が自動の CD-ROM ドライブを、CD が入っていれば ID 0、空なら ID 6 へつなぎ替える。起動の前に呼ぶ
    pub fn place_cd(&mut self) {
        self.spc_mut().place_cd()
    }

    /// 次に `place_cd` をしたときの、CD-ROM ドライブの SCSI ID
    pub fn cd_boot_id(&self) -> Option<usize> {
        self.spc().cd_boot_id()
    }

    /// CD-ROM ドライブの SCSI ID
    pub fn cd_id(&self) -> Option<usize> {
        self.spc().cd_id()
    }

    /// CD-ROM ドライブがあるか
    pub fn has_cd(&self) -> bool {
        self.spc().present && self.spc().cd().is_some()
    }

    /// CD-ROM ドライブに入っているディスク（イメージのパスか "E:"）
    pub fn cd_spec(&self) -> Option<String> {
        self.spc().cd().and_then(|d| d.cd_spec()).map(|s| s.to_string())
    }

    /// 入っている CD が X68000 の起動ディスクか
    pub fn cd_bootable(&self) -> bool {
        self.spc().cd().and_then(|d| d.cd.as_ref()).map(|c| c.bootable).unwrap_or(false)
    }

    /// CD-ROM ドライブのアクセスランプ用
    pub fn cd_last_access(&self) -> u64 {
        self.spc().cd().map(|d| d.last_access).unwrap_or(0)
    }

    /// CD-ROM を入れる。`spec` はイメージ（ISO、BIN、CUE）のパスか、"E:" の形のドライブ名。
    /// 動いている最中に入れ替えるときは `hot` を立てる（ドライバに入れ替えを知らせる）。
    pub fn insert_cd(&mut self, spec: &str, hot: bool) -> Result<(), String> {
        if !self.has_cd() {
            return Err("CD-ROM ドライブがありません（SCSI が必要です）".into());
        }
        let media = CdMedia::open(spec)?;
        if let Some(d) = self.spc_mut().cd_mut() {
            d.set_cd_media(Some(media), hot);
        }
        Ok(())
    }

    pub fn eject_cd(&mut self) {
        if let Some(d) = self.spc_mut().cd_mut() {
            d.set_cd_media(None, true);
        }
    }

    /// MO ドライブをつなぐ（SCSI があるときだけ）。ハードディスクと CD-ROM ドライブのあとで呼ぶ。
    pub fn attach_mo_drive(&mut self) -> Option<usize> {
        self.spc_mut().attach_mo_drive()
    }

    /// MO ドライブの SCSI ID
    pub fn mo_id(&self) -> Option<usize> {
        self.spc().mo_id().filter(|_| self.spc().present)
    }

    /// MO ドライブ
    pub fn mo(&self) -> Option<&ScsiDisk> {
        self.spc().disks[self.mo_id()?].as_ref()
    }

    /// MO のディスクを入れ替える（None で取り出す）。動いている最中なら `hot` を立てる。
    pub fn set_mo(&mut self, path: Option<&Path>, hot: bool) -> Result<(), String> {
        let id = self.mo_id().ok_or("MO ドライブがありません")?;
        let d = self.spc_mut().disks[id].as_mut().ok_or("MO ドライブがありません")?;
        d.set_mo_media(path, hot).map_err(|e| e.to_string())
    }

    /// SASI 用のイメージ（HDF）を、SCSI につないだ SASI のディスクとして扱う機種か。
    /// X68030 の ROM は SASI のポートを使わないので、実機と同じく SCSI の端子につなぐ形にする。
    /// X68000・XVI・Compact は SASI のポートにつなぐ（XVI と Compact の実機には無いが、IPL は SASI から起動できる）。
    pub fn sasi_on_scsi(&self) -> bool {
        self.bus.cfg.model.is_030()
    }

    /// SASI のハードディスクをつなぐ。`drive` は 0〜15。
    /// IPL と Human68k は SRAM にあるドライブ数分しか探さないので、足りなければ増やす。
    pub fn attach_sasi(&mut self, drive: usize, path: &Path) -> Result<(), String> {
        if self.sasi_on_scsi() {
            return self.attach_scsi_sasi(drive, path);
        }
        let disk = crate::sasi::SasiDisk::open(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        self.bus.sasi.insert(drive, disk);
        self.bus.sync_sasi_flags();
        Ok(())
    }

    pub fn attach_scsi(&mut self, id: usize, path: &Path) -> Result<(), String> {
        if self.cd_id() == Some(id) {
            return Err(format!("SCSI ID {} は CD-ROM ドライブが使っています", id));
        }
        let disk = ScsiDisk::open(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        if self.bus.spc_in.present {
            self.bus.spc_in.insert(id, disk);
        } else {
            self.bus.spc_ex.insert(id, disk);
        }
        self.sync_sasi_flags();
        Ok(())
    }

    /// SASI 用のイメージ（HDF）を、内蔵 SCSI の ID `id` につないだ SASI のディスクとして取り付ける。
    /// SRAM の SASI フラグ（$ED0071）の、その ID のビットを立てる（Inside X68000 p.467）。
    pub fn attach_scsi_sasi(&mut self, id: usize, path: &Path) -> Result<(), String> {
        if !self.bus.spc_in.present {
            return Err("内蔵 SCSI が使えないので、SASI 用のイメージをつなげません".to_string());
        }
        if id >= 7 {
            return Err(format!("SCSI ID {} にはつなげません", id));
        }
        if self.cd_id() == Some(id) {
            return Err(format!("SCSI ID {} は CD-ROM ドライブが使っています", id));
        }
        let disk = ScsiDisk::open_sasi(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        self.bus.spc_in.insert(id, disk);
        self.sync_sasi_flags();
        Ok(())
    }

    /// SRAM の SASI フラグを、いまつながっているディスクに合わせる
    pub fn sync_sasi_flags(&mut self) {
        self.bus.sync_sasi_flags();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use m68k::Bus;

    /// 中身が空の ROM で本体を作る。リセットベクタは SSP=$2000、PC=$FF0100。
    fn machine(model: Model, accel: Accel, himem_mb: usize, code: &[u16]) -> Machine {
        let mut ipl = vec![0u8; 0x20000];
        ipl[0x10000..0x10008].copy_from_slice(&[0, 0, 0x20, 0, 0, 0xFF, 0x01, 0x00]);
        for (i, w) in code.iter().enumerate() {
            ipl[0x10100 + i * 2..0x10102 + i * 2].copy_from_slice(&w.to_be_bytes());
        }
        let roms = Roms { ipl, cg: vec![0u8; 0xC0000], scsi_in: None, scsi_ex: None, polyphon: None, stock: None, stock_on: false };
        let cfg = Config { model, ram_mb: 2, clock_hz: model.default_clock_hz(), midi: false, fpu: false, scsi_ext: false, mmu: false, accel, himem_mb };
        Machine::new(cfg, roms, None)
    }

    fn poke(m: &mut Machine, addr: u32, words: &[u16]) {
        for (i, w) in words.iter().enumerate() {
            m.bus.write16(addr + i as u32 * 2, *w).unwrap();
        }
    }

    #[test]
    fn supervisor_area_and_fc2_cut() {
        let mut m = machine(Model::X68030, Accel::None, 0, &[0x60FE]);
        // 電源を入れた直後は、先頭の 8KB と $C00000 以上がスーパーバイザ領域
        assert!(m.bus.user_denied(0x1FFF) && !m.bus.user_denied(0x2000));
        assert!(m.bus.user_denied(0xC00000) && m.bus.user_denied(0xE8E001) && m.bus.user_denied(0xFF0000));
        // $E86001 に n を書くと、先頭から (n + 1) × 8KB まで
        m.bus.write8(0xE86001, 0x0F).unwrap();
        assert!(m.bus.user_denied(0x1FFFF) && !m.bus.user_denied(0x20000));
        // $EAFF83 のビット 1 は $440000〜$47FFFF
        m.bus.write8(0xEAFF83, 0x02).unwrap();
        assert!(!m.bus.user_denied(0x43FFFF) && m.bus.user_denied(0x440000) && m.bus.user_denied(0x47FFFF) && !m.bus.user_denied(0x480000));
        // ステートに入り、読み込むと戻る
        let st = m.save_state();
        m.bus.write8(0xE86001, 0).unwrap();
        m.bus.write8(0xEAFF83, 0).unwrap();
        assert!(!m.bus.user_denied(0x2000) && !m.bus.user_denied(0x440000));
        m.load_state(&st).unwrap();
        assert!(m.bus.user_denied(0x1FFFF) && m.bus.user_denied(0x440000));
        // FC2 ピンをカットすると、どこも断らない。ステートを読み込んでも設定は変わらない
        m.bus.fc2_cut = true;
        assert!(!m.bus.user_denied(0) && !m.bus.user_denied(0xE8E001) && !m.bus.user_denied(0x440000));
        m.load_state(&st).unwrap();
        assert!(m.bus.fc2_cut && !m.bus.user_denied(0xE8E001));
        // リセットボタンで領域の設定は消える
        m.bus.fc2_cut = false;
        m.reset();
        assert!(m.bus.user_denied(0x1FFF) && !m.bus.user_denied(0x2000) && !m.bus.user_denied(0x440000));

        // Xellent30：切るのはボードの 68030 のピンなので、68000 で動いているあいだは保護が効いたまま
        let mut x = machine(Model::Xvi, Accel::Xellent30, 0, &[0x60FE]);
        x.bus.fc2_cut = true;
        assert!(x.bus.user_denied(0xE8E001));
        x.bus.set_xel030(true);
        assert!(!x.bus.user_denied(0xE8E001) && !x.bus.user_denied(0));
        x.bus.set_xel030(false);
        assert!(x.bus.user_denied(0xE8E001));
    }

    #[test]
    fn xellent30_switches_mpu() {
        // 68000 側：ポートに $04 を書いて 68030 へ。戻ってきたら D0 に 1 を入れる。
        let mut m = machine(Model::Xvi, Accel::Xellent30, 0, &[0x13FC, 0x0004, 0x00EC, 0x0001, 0x7001, 0x60FE]);
        // 68030 側：RAM の $0・$4 のベクタから始まる。EXTB.L（68020 以降の命令）を通ってから 68000 へ戻す。
        poke(&mut m, 0, &[0x0000, 0x8000, 0x0000, 0x1000]);
        poke(&mut m, 0x1000, &[0x72FE, 0x49C1, 0x13FC, 0x0000, 0x00EC, 0x0001, 0x7403, 0x60FE]);
        assert!(m.cpu_alt.is_some());
        assert!(!m.bus.accel.cpu030);
        let slow = m.bus.cycle_ps;
        m.step_once();
        assert!(m.bus.accel.cpu030, "68030 に替わる");
        assert_eq!(m.bus.cycle_ps, slow, "キャッシュ OFF の 68030 は、メインメモリの上では 68000 と変わらない");
        m.bus.set_cacr(1);
        assert!(m.bus.cycle_ps < slow, "キャッシュ ON なら 68030 のほうが速い");
        m.bus.set_cacr(0);
        assert_eq!((m.cpu.pc, m.cpu.a[7]), (0x1000, 0x8000));
        assert_eq!(m.bus.read8(0xEC2001).unwrap(), 4, "窓のどこからでも読める");
        assert_eq!(m.bus.read8(0xECC001).unwrap(), 4, "出荷時の番地（$ECC000）でも読める");
        m.step_once();
        m.step_once();
        assert_eq!(m.cpu.d[1], 0xFFFF_FFFE);
        m.step_once();
        assert!(!m.bus.accel.cpu030, "68000 に戻る");
        assert_eq!(m.bus.cycle_ps, slow);
        m.step_once();
        assert_eq!(m.cpu.d[0] & 0xFF, 1, "68000 は止めたところの続きから動く");
        assert_eq!(m.cpu.d[2] & 0xFF, 0, "68030 は止まったまま");
        // リセットボタンで、68030 が動いていても 68000 に戻る
        m.bus.write8(0xEC0001, 4).unwrap();
        m.xel_switch();
        assert!(m.bus.accel.cpu030);
        m.reset();
        assert!(!m.bus.accel.cpu030);
        assert_eq!(m.cpu.pc, 0xFF0100);
        assert_eq!(m.bus.read8(0xEC0001).unwrap(), 0);
    }

    /// ディスクの読み込みなどで時間が一度に大きく進んでも、鳴っている ADPCM は 1 サンプルもとばない
    #[test]
    fn adpcm_survives_long_stall() {
        let run = |us: u32| {
            let mut m = machine(Model::X68000, Accel::None, 0, &[0x60FE]);
            let b = &mut m.bus;
            for i in 0..2000u32 {
                b.write8(0x10000 + i, (i.wrapping_mul(0x9E37_79B1) >> 24) as u8).unwrap();
            }
            b.write8(0xE9A005, 0x08).unwrap(); // 15.6kHz、左右とも鳴らす
            for (r, v) in [(4u32, 0x80u8), (5, 0x32), (6, 0x04), (0x29, 0x05)] {
                b.write8(0xE840C0 + r, v).unwrap();
            }
            b.write16(0xE840CA, 2000).unwrap();
            b.write16(0xE840CC, 0x0001).unwrap();
            b.write16(0xE840CE, 0x0000).unwrap();
            b.write16(0xE840D4, 0x00E9).unwrap();
            b.write16(0xE840D6, 0x2003).unwrap();
            b.write8(0xE840C7, 0x80).unwrap();
            b.write8(0xE92001, 0x02).unwrap();
            for _ in 0..200_000 / us {
                b.advance_ns(us * 1000);
            }
            (b.read16(0xE840CA).unwrap(), std::mem::take(&mut b.audio))
        };
        let (left, fine) = run(4);
        assert!((436..=440).contains(&left), "128us に 1 バイト：{left}");
        assert!(fine.iter().any(|v| v.abs() > 1000));
        for us in [100, 1000, 5000] {
            let (n, coarse) = run(us);
            assert!(n.abs_diff(left) <= 1, "{us}us ずつ：{n} {left}");
            let len = fine.len().min(coarse.len());
            assert!(len > 20_000);
            let bad = (0..len).filter(|&i| (fine[i] - coarse[i]).abs() > 40).count();
            assert_eq!(bad, 0, "{us}us ずつ");
        }
    }

    /// SRAM は標準で 16KB で、その先はバスエラー。64KB 分を渡すと、$EDFFFF まで読み書きできる
    #[test]
    fn sram_64k_mod() {
        for (size, big) in [(0x4000usize, false), (0x1_0000, true)] {
            let cfg = Config { model: Model::X68000, ram_mb: 1, clock_hz: 10_000_000, midi: false, fpu: false, scsi_ext: false, mmu: false, accel: Accel::None, himem_mb: 0 };
            let mut b = X68k::new(cfg, Roms::default(), Some(vec![0u8; size]));
            assert_eq!(b.write8(0xED4000, 0x12).is_ok(), big);
            b.write8(0xE8E00D, 0x31).unwrap();
            b.write8(0xED3FFF, 0x34).unwrap();
            assert_eq!(b.write8(0xED4000, 0x56).is_ok(), big);
            assert_eq!(b.write16(0xEDFFFE, 0x789A).is_ok(), big);
            assert_eq!(b.write16(0xED4000, 0x5600).is_ok(), big);
            assert_eq!(b.read8(0xED3FFF).unwrap(), 0x34);
            assert_eq!(b.read8(0xED4000).ok(), big.then_some(0x56));
            assert_eq!(b.read16(0xED4000).ok(), big.then_some(0x5600));
            assert_eq!(b.read16(0xEDFFFE).ok(), big.then_some(0x789A));
            assert!(b.read16(0xED3FFE).is_ok());
            b.write8(0xE8E00D, 0).unwrap();
            assert_eq!(b.write8(0xEDFFFF, 0).is_ok(), big);
            assert_eq!(b.read8(0xEDFFFF).ok(), big.then_some(0x9A));
        }
    }

    #[test]
    fn xellent30_sram_mapping() {
        let mut m = machine(Model::X68000, Accel::Xellent30, 0, &[0x60FE]);
        assert!(m.bus.read8(0xBC0000).is_err(), "割り当てる前は何もない");
        m.bus.write8(0xEC0001, 0x02).unwrap();
        m.bus.write16(0xBC0010, 0xABCD).unwrap();
        m.bus.write8(0xBFFFFF, 0x5A).unwrap();
        assert_eq!(m.bus.read16(0xBC0010).unwrap(), 0xABCD);
        // $FC0000 へ移しても同じ中身が見える
        m.bus.write8(0xEC0001, 0x03).unwrap();
        assert_eq!(m.bus.read16(0xFC0010).unwrap(), 0xABCD);
        assert_eq!(m.bus.read8(0xFFFFFF).unwrap(), 0x5A);
        assert!(m.bus.read8(0xBC0010).is_err());
        // 外すと、$FC0000 は元の ROM に戻る
        m.bus.write8(0xEC0001, 0x00).unwrap();
        assert_eq!(m.bus.read8(0xFF0003).unwrap(), 0);
        assert_eq!(m.bus.read16(0xFF0100).unwrap(), 0x60FE);
        // アクセラレータなしの本体には、ポートが無い
        let mut n = machine(Model::X68000, Accel::None, 0, &[0x60FE]);
        assert!(n.bus.read8(0xEC0001).is_err());
        assert!(n.bus.write8(0xEC0001, 4).is_err());
        assert!(n.cpu_alt.is_none());
    }

    #[test]
    fn joystick_pin8_selects_data() {
        use crate::joyport::*;
        let mut m = machine(Model::X68000, Accel::None, 0, &[0x60FE]);
        m.bus.pads[0].set_kind(PadKind::Md3);
        m.bus.pads[0].input = PadInput { dir: LEFT, btn: M3_A | M3_C, ..Default::default() };
        m.bus.pads[1].set_kind(PadKind::CpsfSfc);
        m.bus.pads[1].input = PadInput { btn: SF_X | SF_B, ..Default::default() };
        // ピン 8 が L：メガドライブは上下・A・START（左右のビットは 0）、CPSF は方向と A・B
        assert_eq!(m.bus.read8(0xE9A001).unwrap(), !(LEFT | RIGHT | TRG_A));
        assert_eq!(m.bus.read8(0xE9A003).unwrap(), !TRG_B);
        // ポート C の bit4 でポート 1 のピン 8 を H に
        m.bus.write8(0xE9A005, 0x1B).unwrap();
        assert_eq!(m.bus.read8(0xE9A001).unwrap(), !(LEFT | TRG_B));
        assert_eq!(m.bus.read8(0xE9A003).unwrap(), !TRG_B);
        // ビット操作で bit5（ポート 2 のピン 8）を H に
        m.bus.write8(0xE9A007, 0x0B).unwrap();
        assert_eq!(m.bus.read8(0xE9A003).unwrap(), !0x04);
        // 自動実行が直接入れる値（押すと 0）とは、どちらかが押していれば押した扱い
        m.bus.joy[1] = !UP;
        assert_eq!(m.bus.read8(0xE9A003).unwrap(), !(0x04 | UP));
    }

    #[test]
    fn limited_rate_dma_runs_in_background() {
        // A-JAX の使い方：チャンネル 2 を、輪になったリンク配列・限定速度のオートリクエストで回しっぱなしにして、
        // 8255 の制御ポート（$E9A007）へ書き続ける。一度にまとめて済ませようとすると終わらず、時計が大きく飛ぶ。
        fn w32(m: &mut Machine, a: u32, v: u32) {
            m.bus.write16(a, (v >> 16) as u16).unwrap();
            m.bus.write16(a + 2, v as u16).unwrap();
        }
        let mut m = machine(Model::X68000, Accel::None, 0, &[0x60FE]);
        w32(&mut m, 0x2000, 0x3000); // 配列の 1 件目：番地
        m.bus.write16(0x2004, 4).unwrap(); //                 個数
        w32(&mut m, 0x2006, 0x2000); //             次（自分自身）
        w32(&mut m, 0x3000, 0x0100_0100); // PC0 を 1・0・1・0
        m.bus.write8(0xE840FF, 3).unwrap(); // GCR：バスの 6.25%
        m.bus.write8(0xE84084, 0x00).unwrap(); // DCR
        m.bus.write8(0xE84085, 0x0C).unwrap(); // OCR：メモリ→デバイス、バイト、リンク配列、限定速度のオートリクエスト
        m.bus.write8(0xE84086, 0x04).unwrap(); // SCR：メモリ側だけ進める
        w32(&mut m, 0xE84094, 0xE9A007); // DAR
        w32(&mut m, 0xE8409C, 0x2000); // BAR
        let t0 = m.bus.now;
        m.bus.write8(0xE84087, 0x80).unwrap(); // 開始
        m.step_once();
        assert!(m.bus.now - t0 < 100_000, "始めただけで時計が飛ばない");
        assert!(m.bus.dmac.ch[2].active());
        // 16 マイクロ秒に 1 回のはず。1 ミリ秒で 60 回あまり
        let mar0 = m.bus.dmac.ch[2].mar;
        assert!((0x3000..0x3004).contains(&mar0));
        while m.bus.now - t0 < 1_000_000 {
            m.step_once();
        }
        assert!(m.bus.dmac.ch[2].active(), "終わらない");
        assert!((0x3000..0x3004).contains(&m.bus.dmac.ch[2].mar));
        // 中断すると止まる
        m.bus.write8(0xE84087, 0x10).unwrap();
        assert!(!m.bus.dmac.ch[2].active());
        let mar = m.bus.dmac.ch[2].mar;
        for _ in 0..200 {
            m.step_once();
        }
        assert_eq!(m.bus.dmac.ch[2].mar, mar);
        // 終わりのある転送も、始めた直後はまだ動いていて（PeCLS はここで実機かどうかを見分ける）、少しずつ進んで終わる
        m.bus.write8(0xE84080, 0xFF).unwrap(); // CSR を消す
        w32(&mut m, 0x2006, 0);
        w32(&mut m, 0xE8409C, 0x2000);
        let t1 = m.bus.now;
        m.bus.write8(0xE84087, 0x80).unwrap();
        assert_eq!(m.bus.read8(0xE84080).unwrap() & 0x88, 0x08, "ACT が 1、COC が 0");
        while m.bus.dmac.ch[2].active() && m.bus.now - t1 < 1_000_000 {
            m.step_once();
        }
        assert_eq!(m.bus.read8(0xE84080).unwrap() & 0x88, 0x80, "ACT が 0、COC が 1");
        assert_eq!(m.bus.dmac.ch[2].mar, 0x3004);
        assert!((50_000..80_000).contains(&(m.bus.now - t1)), "16 マイクロ秒ごとに 4 回：{}", m.bus.now - t1);
        // 最大速度なら、始めたその場で済む
        m.bus.write8(0xE84080, 0xFF).unwrap();
        m.bus.write8(0xE84085, 0x0D).unwrap();
        w32(&mut m, 0xE8409C, 0x2000);
        m.bus.write8(0xE84087, 0x80).unwrap();
        assert!(!m.bus.dmac.ch[2].active());
    }

    #[test]
    fn x68030_access_wait_slows_down() {
        // $E8E009 に 10 → 4 → 0 と書く（IPL ROM が XF3・XF4・XF5 で書く値）
        let code = [0x13FC, 0x000A, 0x00E8, 0xE009, 0x13FC, 0x0004, 0x00E8, 0xE009, 0x13FC, 0x0000, 0x00E8, 0xE009, 0x60FE];
        let mut m = machine(Model::X68030, Accel::None, 0, &code);
        let fast = m.bus.cycle_ps;
        assert_eq!(fast, 32_800, "キャッシュ OFF の 25MHz");
        m.step_once();
        assert_eq!(m.bus.cycle_ps, 80_688, "10MHz の 68000（100ns）より少し速い");
        m.step_once();
        assert_eq!(m.bus.cycle_ps, 50_577, "16.7MHz の 68000（60ns）より少し速い");
        m.step_once();
        assert_eq!(m.bus.cycle_ps, fast);
        // リセットでも元に戻る
        m.bus.write8(0xE8E009, 10).unwrap();
        assert_eq!(m.bus.cycle_ps, 80_688);
        m.reset();
        assert_eq!(m.bus.cycle_ps, fast);
        // キャッシュを ON にすると速くなり、ウェイトの効きは小さくなる
        m.bus.set_cacr(0x2101);
        assert_eq!(m.bus.cycle_ps, 24_000);
        m.bus.write8(0xE8E009, 10).unwrap();
        assert_eq!(m.bus.cycle_ps, 27_504);
        m.reset();
        // ほかの機種にはこのレジスタが無い
        let mut x = machine(Model::Xvi, Accel::None, 0, &code);
        let c = x.bus.cycle_ps;
        x.step_once();
        assert_eq!(x.bus.cycle_ps, c);
    }

    #[test]
    fn turbo060_local_memory() {
        let mut m = machine(Model::X68030, Accel::Turbo060, 16, &[0x60FE]);
        assert_eq!(m.bus.accel.himem.len(), 16 << 20);
        m.bus.write16(0x1000_0000, 0x1234).unwrap();
        m.bus.write8(0x10FF_FFFF, 0x77).unwrap();
        m.bus.write16(0x0000_0000, 0x5555).unwrap();
        assert_eq!(m.bus.read16(0x1000_0000).unwrap(), 0x1234);
        assert_eq!(m.bus.read8(0x10FF_FFFF).unwrap(), 0x77);
        // 載っていないところは、本体が下位 24 ビットだけを見る
        assert_eq!(m.bus.read16(0x1100_0000).unwrap(), 0x5555);
        // CPU からも 32 ビットの番地で届く：MOVE.W $10000000,D0
        poke(&mut m, 0x1000, &[0x3039, 0x1000, 0x0000]);
        m.cpu.pc = 0x1000;
        m.step_once();
        assert_eq!(m.cpu.d[0] & 0xFFFF, 0x1234);
        // 機種に合わないアクセラレータは外れる
        let n = machine(Model::Xvi, Accel::Turbo060, 16, &[0x60FE]);
        assert_eq!(n.bus.cfg.accel, Accel::None);
        assert!(n.bus.accel.himem.is_empty());
    }

    #[test]
    fn accel_state_round_trip() {
        // 060turbo：ローカルメモリと MMU のレジスタ
        let mut m = machine(Model::X68030, Accel::Turbo060, 16, &[0x60FE]);
        m.bus.write16(0x1012_3456, 0xBEEF).unwrap();
        let mut x = m.cpu.ext040_state();
        x.urp = 0x1000_0200;
        x.dtt0 = 0x00FF_E040;
        m.cpu.set_ext040_state(x);
        let data = m.save_state();
        let info = state_info(&data).unwrap();
        assert_eq!((info.config.accel, info.config.himem_mb), (Accel::Turbo060, 16));
        let mut n = machine(Model::X68030, Accel::Turbo060, 16, &[0x60FE]);
        n.load_state(&data).unwrap();
        assert_eq!(n.bus.read16(0x1012_3456).unwrap(), 0xBEEF);
        let y = n.cpu.ext040_state();
        assert_eq!((y.urp, y.dtt0), (0x1000_0200, 0x00FF_E040));
        // 構成の違う本体には読み込めない
        let mut o = machine(Model::X68030, Accel::Turbo040, 0, &[0x60FE]);
        assert!(o.load_state(&data).is_err());

        // Xellent30：68030 が動いている途中
        let mut m = machine(Model::Xvi, Accel::Xellent30, 0, &[0x13FC, 0x0007, 0x00EC, 0x0001, 0x7001, 0x60FE]);
        poke(&mut m, 0, &[0x0000, 0x8000, 0x0000, 0x1000]);
        poke(&mut m, 0x1000, &[0x7203, 0x60FE]);
        m.step_once();
        m.step_once();
        m.bus.write16(0xFC0000, 0x4321).unwrap();
        assert!(m.bus.accel.cpu030);
        let data = m.save_state();
        let mut n = machine(Model::Xvi, Accel::Xellent30, 0, &[0x13FC, 0x0007, 0x00EC, 0x0001, 0x7001, 0x60FE]);
        n.load_state(&data).unwrap();
        assert!(n.bus.accel.cpu030);
        assert_eq!(n.bus.cycle_ps, m.bus.cycle_ps);
        assert_eq!(n.cpu.d[1] & 0xFF, 3);
        assert_eq!(n.bus.read16(0xFC0000).unwrap(), 0x4321);
        assert_eq!(n.cpu_alt.as_ref().unwrap().pc, m.cpu_alt.as_ref().unwrap().pc);
        // 68000 へ戻すと、止めたところの続きから動く
        n.bus.write8(0xEC0001, 0).unwrap();
        n.xel_switch();
        n.step_once();
        assert_eq!(n.cpu.d[0] & 0xFF, 1);
    }

    #[test]
    fn wait_loop_runs_at_10mhz() {
        // move.w #999,d0 / dbra d0,* / bra *
        let code = [0x303C, 999, 0x51C8, 0xFFFE, 0x60FE];
        let time = |model, accel, on: bool| {
            let mut m = machine(model, accel, 0, &code);
            m.wait_loop = on;
            let end = m.cpu.pc + 8;
            let t = m.bus.now;
            while m.cpu.pc != end {
                m.step_once();
            }
            (m.bus.now - t) / 1000
        };
        let base = time(Model::X68000, Accel::None, false);
        assert!((1150..1250).contains(&base), "{}", base);
        assert!(time(Model::X68030, Accel::Turbo060, false) < base / 8);
        for (m, a) in [(Model::X68000, Accel::None), (Model::X68030, Accel::None), (Model::X68030, Accel::Turbo040), (Model::X68030, Accel::Turbo060)] {
            let t = time(m, a, true);
            assert!(t.abs_diff(base) <= base / 20, "{:?} {} {}", a, t, base);
        }
    }

    #[test]
    fn dbra_is_slow_without_cache_on_030() {
        // move.w #999,d0 / dbra d0,* / bra *
        let code = [0x303C, 999, 0x51C8, 0xFFFE, 0x60FE];
        // 1 回あたりのナノ秒
        let time = |wait: u8, cacr: u32, own: bool| {
            let mut m = machine(Model::X68030, Accel::None, 0, &code);
            m.wait_loop = own;
            m.bus.write8(0xE8E009, wait).unwrap();
            m.bus.set_cacr(cacr);
            let end = m.cpu.pc + 8;
            let t = m.bus.now;
            while m.cpu.pc != end {
                m.step_once();
            }
            (m.bus.now - t) / 1000
        };
        let t = time(0, 0, false);
        assert!((408..418).contains(&t), "{} キャッシュ切：10.3 クロック", t);
        let t = time(0, 0x2101, false);
        assert!((238..245).contains(&t), "{} キャッシュ入：6 クロック", t);
        let t = time(10, 0, false);
        assert!((1160..1190).contains(&t), "{} 10MHz 相当のウェイト", t);
        let t = time(10, 0, true);
        assert!((1190..1210).contains(&t), "{} ROM の空ループ（12 クロック）を 10MHz に合わせる設定が優先", t);
    }

    #[test]
    fn stock_rom_for_060() {
        let mut m = machine(Model::X68030, Accel::Turbo060, 0, &[0x60FE]);
        assert!(!m.bus.use_stock_rom(true), "本体の ROM が無ければ、そのまま");
        let mut ipl = vec![0u8; 0x20000];
        ipl[0x10000..0x10008].copy_from_slice(&[0, 0, 0x20, 0, 0, 0xFF, 0x02, 0x00]);
        m.bus.roms.stock = Some((ipl, None));
        let st060 = m.save_state();
        assert!(m.bus.use_stock_rom(true) && !m.bus.use_stock_rom(true));
        m.reset();
        assert_eq!(m.cpu.pc, 0xFF0200);
        // どちらの ROM で動いていたかは、ステートに入る
        let st = m.save_state();
        m.load_state(&st060).unwrap();
        assert!(!m.bus.roms.stock_on);
        assert_eq!(m.bus.read16(0xFF0006).unwrap(), 0x0100);
        m.load_state(&st).unwrap();
        assert!(m.bus.roms.stock_on);
        assert_eq!(m.bus.read16(0xFF0006).unwrap(), 0x0200);
    }

    /// X68000 テクニカルデータブックと Inside X68000 に合わせた動作
    #[test]
    fn user_io_is_user_area() {
        let mut m = machine(Model::Xvi, Accel::None, 0, &[0x60FE]);
        assert!(!m.bus.user_denied(0xEC0000) && !m.bus.user_denied(0xECFFFF));
        assert!(m.bus.user_denied(0xEBFFFF) && m.bus.user_denied(0xED0000));
    }

    fn dma_regs(m: &mut Machine, ch: u32, dcr: u8, ocr: u8, scr: u8, mtc: u16, mar: u32, dar: u32) -> u32 {
        let b = 0xE84000 + ch * 0x40;
        m.bus.write8(b, 0xFF).unwrap();
        for (o, v) in [(4, dcr), (5, ocr), (6, scr)] {
            m.bus.write8(b + o, v).unwrap();
        }
        m.bus.write16(b + 0x0A, mtc).unwrap();
        for (o, v) in [(0x0C, mar), (0x14, dar)] {
            m.bus.write16(b + o, (v >> 16) as u16).unwrap();
            m.bus.write16(b + o + 2, v as u16).unwrap();
        }
        b
    }

    #[test]
    fn dmac_zero_count_in_chain_is_error() {
        let mut m = machine(Model::Xvi, Accel::None, 0, &[0x60FE]);
        poke(&mut m, 0x4000, &[0x0000, 0x5000, 2, 0x0000, 0x5000, 0]); // 2 つ目の転送数が 0
        let b = dma_regs(&mut m, 2, 0x08, 0x18, 0x05, 0, 0, 0x6000);
        m.bus.write16(b + 0x1A, 2).unwrap();
        m.bus.write16(b + 0x1C, 0).unwrap();
        m.bus.write16(b + 0x1E, 0x4000).unwrap();
        m.bus.write8(b + 7, 0x80).unwrap();
        for _ in 0..100 {
            m.step_once(); // 限定速度なので、少しずつ進む
        }
        assert_eq!(m.bus.read8(b).unwrap() & 0x98, 0x90, "COC と ERR が立ち、ACT は消える");
        assert_eq!(m.bus.read8(b + 1).unwrap(), 0x0D);
        assert_eq!(m.bus.read16(b + 0x0A).unwrap(), 0, "65536 回転送しない");
    }

    #[test]
    fn dmac_first_transfer_is_automatic() {
        let mut m = machine(Model::Xvi, Accel::None, 0, &[0x60FE]);
        poke(&mut m, 0x5000, &[0x1234, 0x5678]);
        let b = dma_regs(&mut m, 2, 0x08, 0x13, 0x05, 2, 0x5000, 0x6000);
        m.bus.write8(b + 7, 0x80).unwrap();
        assert_eq!((m.bus.read16(0x6000).unwrap(), m.bus.read16(0x6002).unwrap()), (0x1234, 0));
        assert_eq!(m.bus.read16(b + 0x0A).unwrap(), 1);
    }

    #[test]
    fn adpcm_status_and_recording() {
        let mut m = machine(Model::Xvi, Accel::None, 0, &[0x60FE]);
        assert_eq!(m.bus.read8(0xE92001).unwrap(), 0xC0);
        // 録音：装置 → メモリ、外部要求で 100 バイト
        let b = dma_regs(&mut m, 3, 0x80, 0x82, 0x04, 100, 0x5000, 0xE92003);
        m.bus.write8(b + 7, 0x80).unwrap();
        m.bus.write8(0xE92001, 4).unwrap();
        for _ in 0..3 {
            m.run_frame();
        }
        assert_eq!(m.bus.read8(b).unwrap() & 0x98, 0x80, "転送が終わる");
        assert_eq!(m.bus.read8(0x5063).unwrap(), 0x80);
        m.bus.write8(0xE92001, 1).unwrap();
        m.bus.write8(0xE92001, 2).unwrap();
        assert_eq!(m.bus.read8(0xE92001).unwrap(), 0x40, "再生中");
    }

    #[test]
    fn mfp_pulse_width_and_tx_end() {
        let mut m = machine(Model::Xvi, Accel::None, 0, &[0x60FE]);
        m.bus.write8(0xE8802D, 0).unwrap();
        assert_eq!(m.bus.read8(0xE8802D).unwrap() & 0x90, 0x90);
        m.bus.write8(0xE8802D, 1).unwrap();
        assert_eq!(m.bus.read8(0xE8802D).unwrap() & 0x90, 0x80);
        // タイマ B の入力は L 固定なので、AER のビット 3 が 0 のときだけ数える
        m.bus.write8(0xE88021, 200).unwrap();
        m.bus.write8(0xE8801B, 0x0F).unwrap();
        m.run_slice(1_000_000);
        let n = m.bus.read8(0xE88021).unwrap();
        assert!((178..=182).contains(&n), "÷200（50µs）で 1ms に 20 回：{}", n);
        m.bus.write8(0xE88003, 0x08).unwrap();
        m.run_slice(1_000_000);
        assert!(n - m.bus.read8(0xE88021).unwrap() <= 1, "入力のレベルが合わないときは止まる");
    }

    #[test]
    fn fdc_software_reset_port() {
        let mut m = machine(Model::Xvi, Accel::None, 0, &[0x60FE]);
        m.bus.write8(0xE94003, 0x08).unwrap(); // 割り込みが無いので、結果待ちになる
        assert_eq!(m.bus.read8(0xE94001).unwrap() & 0xD0, 0xD0);
        m.bus.write8(0xE94001, 0x36).unwrap();
        assert_eq!(m.bus.read8(0xE94001).unwrap(), 0x80);
        m.bus.write8(0xE94001, 0x34).unwrap();
        assert_eq!(m.bus.read8(0xE94003).unwrap(), 0x80);
        assert_eq!(m.bus.read8(0xE94001).unwrap(), 0x80);
    }

    #[test]
    fn ppi_mode_set_clears_port_c() {
        let mut m = machine(Model::Xvi, Accel::None, 0, &[0x60FE]);
        m.bus.write8(0xE9A005, 0x0B).unwrap();
        m.bus.write8(0xE9A007, 0x92).unwrap();
        assert_eq!(m.bus.read8(0xE9A005).unwrap(), 0);
    }

    /// 512×512 の画面にして、グラフィック・テキスト・パレットを置き、(0, 0) と (8, 0) の色を返す
    fn screen(vc0: u16, vc1: u16, vc2: u16, setup: &dyn Fn(&mut Machine)) -> (u32, u32) {
        let mut m = machine(Model::Xvi, Accel::None, 0, &[0x60FE]);
        for (i, v) in [0x5B, 9, 0x11, 0x51, 0x237, 5, 0x28, 0x228, 0x1B].iter().enumerate() {
            m.bus.write16(0xE80000 + i as u32 * 2, *v).unwrap();
        }
        m.bus.write16(0xE80028, 0x15 | (vc0 << 8)).unwrap();
        m.bus.write8(0xE8E001, 15).unwrap();
        m.bus.write16(0xE82400, vc0).unwrap();
        m.bus.write16(0xE82500, vc1).unwrap();
        m.bus.write16(0xE82600, vc2).unwrap();
        setup(&mut m);
        for _ in 0..3 {
            m.run_frame();
        }
        (m.bus.video.fb[0], m.bus.video.fb[8])
    }

    #[test]
    fn half_tone_modes() {
        const GREEN: u16 = 0xF800;
        const RED: u16 = 0x07C0;
        let setup = |m: &mut Machine| {
            m.bus.write16(0xE82000 + 4, GREEN).unwrap(); // グラフィックの 2・3 番（3 番は半透明の領域）
            m.bus.write16(0xE82000 + 6, GREEN).unwrap();
            m.bus.write16(0xE82200, 0).unwrap();
            m.bus.write16(0xE82202, RED).unwrap();
            m.bus.write16(0xC00000, 3).unwrap();
            m.bus.write16(0xC00010, 3).unwrap();
            m.bus.write8(0xE00000, 0x80).unwrap(); // テキストは (0, 0) だけ
        };
        // 重ね合わせなしの色
        let (_, green) = screen(0, 0x24E4, 0x0021, &setup);
        let (red, _) = screen(0, 0x21E4, 0x0021, &setup);
        assert_ne!(green, red);
        // グラフィックが手前：テキストと混ざる
        let (a, _) = screen(0, 0x24E4, 0x1D21, &setup);
        assert!(a != green && a != red);
        // テキストが手前：混ざらず、そのまま上に重なる
        let (b, _) = screen(0, 0x21E4, 0x1D21, &setup);
        assert_eq!(b, red);
        // AH：グラフィック全体がテキストパレット 0 番（黒）と混ざって暗くなる
        let (_, c) = screen(0, 0x24E4, 0x4021, &setup);
        assert!(c != green && c != 0, "{:X}", c);
        assert!(c & 0xFF00 < green & 0xFF00 && c & 0xFF00 > 0);
    }

    #[test]
    fn graphic_block_selection() {
        // 65536 色。上位 4 ビットのブロック（#3）だけ横に 8 ドットずらす
        let setup = |m: &mut Machine| {
            for i in 0..256u32 {
                let hi = (i & 0xFE) as u16;
                m.bus.write16(0xE82000 + i * 2, (hi << 8) | hi | 1).unwrap();
            }
            m.bus.write16(0xC00010, 0xF000).unwrap();
        };
        let (a, b) = screen(3, 0x24E4, 0x000F, &setup);
        assert_ne!(a, b);
        let (c, d) = screen(3, 0x24E4, 0x000F, &|m| {
            setup(m);
            m.bus.write16(0xE80024, 8).unwrap();
        });
        assert_eq!((c, d), (b, a));
    }
}

/// 装置のエミュレーションが、ドライバの渡した論理アドレスでメモリを読み書きするための窓口。
/// 4KB のページごとに MMU の変換を引き、同じページが続くあいだは覚えておく。
struct LogicalMem<'a> {
    cpu: &'a mut m68k::Cpu,
    bus: &'a mut X68k,
    page: u32,
    phys: u32,
    wr: bool,
}

impl LogicalMem<'_> {
    fn phys(&mut self, a: u32, write: bool) -> Option<u32> {
        if a >> 12 != self.page || (write && !self.wr) {
            let p = self.cpu.logical_to_physical(self.bus, a, write)?;
            self.page = a >> 12;
            self.phys = p & !0xFFF;
            self.wr = write;
        }
        Some(self.phys | (a & 0xFFF))
    }
}

impl crate::hostfs::Mem for LogicalMem<'_> {
    fn r8(&mut self, a: u32) -> u8 {
        match self.phys(a, false) {
            Some(p) => m68k::Bus::read8(self.bus, p).unwrap_or(0xFF),
            None => 0xFF,
        }
    }
    fn w8(&mut self, a: u32, v: u8) {
        if let Some(p) = self.phys(a, true) {
            let _ = m68k::Bus::write8(self.bus, p, v);
        }
    }
}
