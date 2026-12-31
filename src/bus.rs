//! X68000 本体。メモリマップ、I/O の振り分け、割り込み、DMA 転送、時間の進行。

use crate::adpcm::Adpcm;
use crate::dmac::{CcrEvent, Dmac, CCR_CNT, CSR_ACT, CSR_BTC, CSR_COC};
use crate::fdc::Fdc;
use crate::fpu::Fpu;
use crate::keyboard::Keyboard;
use crate::mfp::{Mfp, GPIP_ALARM, GPIP_CIRQ, GPIP_FMIRQ, GPIP_HSYNC, GPIP_VDISP};
use crate::midi::Midi;
use crate::opm::Opm;
use crate::rtc::Rtc;
use crate::scc::Scc;
use crate::scsi::Spc;
use crate::video::{Video, FB_STRIDE};
use m68k::{Bus, BusError, IrqAck};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Model {
    /// 初代 X68000（10MHz）
    X68000,
    /// X68000 XVI（16MHz、SCSI 内蔵）
    Xvi,
    /// X68000 Compact（16MHz、SCSI 内蔵）
    Compact,
    /// X68030（MC68EC030 25MHz、SCSI 内蔵）
    X68030,
}

impl Model {
    pub fn has_internal_scsi(self) -> bool {
        !matches!(self, Model::X68000)
    }

    /// CPU が MC68EC030 の機種
    pub fn is_030(self) -> bool {
        matches!(self, Model::X68030)
    }

    /// その機種の標準の CPU クロック（Hz）
    pub fn default_clock_hz(self) -> u32 {
        match self {
            Model::X68000 => 10_000_000,
            Model::Xvi | Model::Compact => 16_666_667,
            Model::X68030 => 25_000_000,
        }
    }
}

/// アクセラレータ（MPU を載せ替える基板）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Accel {
    #[default]
    None,
    /// Xellent30（X68000・XVI・Compact 用）。MC68000 と MC68EC030 をポートで切り替える。256KB の SRAM つき。
    Xellent30,
    /// 040turbo（X68030 用）。MC68040。
    Turbo040,
    /// 060turbo（X68030 用）。MC68060 と、$10000000 からのローカルメモリ。専用の ROM が要る。
    Turbo060,
}

impl Accel {
    /// その機種に載せられるか
    pub fn fits(self, model: Model) -> bool {
        match self {
            Accel::None => true,
            Accel::Xellent30 => !model.is_030(),
            Accel::Turbo040 | Accel::Turbo060 => model.is_030(),
        }
    }

    /// 標準の CPU クロック（Hz）。Xellent30 は本体の MPU のクロック（68030 はその 2 倍で動く）。
    pub fn default_clock_hz(self, model: Model) -> u32 {
        match self {
            Accel::Turbo060 if model.is_030() => 50_000_000,
            _ => model.default_clock_hz(),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Accel::None => "なし",
            Accel::Xellent30 => "Xellent30",
            Accel::Turbo040 => "040turbo",
            Accel::Turbo060 => "060turbo",
        }
    }
}

/// Xellent30 のポートのビット
pub const XEL_RAM_HIGH: u8 = 0x01;
pub const XEL_RAM_MAP: u8 = 0x02;
pub const XEL_MPU_030: u8 = 0x04;
/// 標準の SRAM の大きさ（$ED0000〜$ED3FFF）
pub const SRAM_SIZE: usize = 0x4000;
/// SRAM を 64KB に増設する改造をしたときの大きさ（$ED0000〜$EDFFFF）
pub const SRAM_SIZE_64K: usize = 0x1_0000;
/// Xellent30 の SRAM の大きさ
const XEL_RAM_SIZE: usize = 0x40000;
/// 060turbo のローカルメモリの先頭
const HIMEM_BASE: u32 = 0x1000_0000;

/// アクセラレータの状態。ステートでは本体の後ろへ別に書く（`state.rs`）。
#[derive(Clone, Serialize, Deserialize)]
pub struct AccelState {
    /// Xellent30 のポートの値（ビット 0: SRAM の位置、1: SRAM を割り当てる、2: MC68030）
    pub xel_port: u8,
    /// SRAM を割り当てている番地（$BC0000 か $FC0000）。割り当てていなければ $FFFFFFFF
    pub xel_base: u32,
    #[serde(with = "crate::state::bytes")]
    pub xel_ram: Vec<u8>,
    /// MPU の切り替えを頼まれた（マシン側が次の命令の前に切り替える）
    pub xel_switch: bool,
    /// Xellent30 で、いま MC68030 が動いている
    pub cpu030: bool,
    /// 060turbo のローカルメモリ
    #[serde(with = "crate::state::bytes")]
    pub himem: Vec<u8>,
}

impl Default for AccelState {
    fn default() -> Self {
        AccelState { xel_port: 0, xel_base: !0, xel_ram: Vec::new(), xel_switch: false, cpu030: false, himem: Vec::new() }
    }
}

/// CPU コアは命令ごとに 68000 相当のクロック数を返す。68030 以降は同じクロックでも少ないクロック数で
/// 命令を終えるので、機種ごとの割合（千分率）を掛ける。値は実機の測定に合わせてある。
///
/// 68030（X68030、25MHz）:
/// - IPL ROM は起動時に空ループで速さを測って $0CB8.w に入れる。実機の値は 10MHz 機で $0342、16MHz 機で $056E、
///   X68030 で $104D（電脳倶楽部 109 号「アセンブラプログラマのための資料室」）。1 ミリ秒あたりの回数で、
///   68000 では 1 回 12 クロック（DBRA の 10 クロック＋ROM のウェイト 2）、68030 では 1 回 6 クロックにあたる。
///   DBRA は 10 クロック → 6 クロックなので、キャッシュが効いているときは 600。
/// - Dhrystone は 10MHz 機 1666、X68030 のキャッシュ ON 6250・OFF 4545〜4761（電脳倶楽部 65・74・81 号）。
///   OFF は ON の 1.31〜1.38 倍の時間がかかるので 820。片方だけ ON のときは、その間の値にしてある（実測なし）。
const M68030_PERMILLE: [u64; 4] = [820, 650, 760, 600];
/// アクセスウェイト（$E8E009）がかかるアクセスの割合（千分率）。キャッシュに当たったアクセスにはかからない。
const M68030_MISS_PERMILLE: [u64; 4] = [1000, 350, 750, 100];
/// 68030 で命令キャッシュが切れているとき、DBcc で 1 回まわるのにかかるクロック数（100 分の 1 クロック単位。25MHz の 1 クロック）。
/// 分岐のたびに命令を 2 回読み直すので、上の 820（8.2 クロック）より遅い。
/// - スペースハリアーのエンディングの空ループ：実機の録画（X68030 25MHz）と合うのは 10.3 クロック
/// - `MOVE.B (A1),(A0)+` と `DBRA` を 65536×256 回：実機 14.26 秒（電脳倶楽部の測定）。この値で 13.6 秒、8.2 クロックでは 12.2 秒
/// - 同じものを互換モードの 10MHz 相当（ウェイト 10）で：実機 42.05 秒。この値で約 36 秒、これが無いと 30 秒
const M68030_DBCC_CYCLES_X100: u64 = 1030;
/// 上の値に、アクセスウェイト 1 段につき足すクロック数（命令の読み直し 2 回分。最初の 1 段は約半分）
const M68030_DBCC_WAIT_X100: u64 = 200;
/// 68040（040turbo、25MHz）は Dhrystone 25380 で 10MHz 機の 15.2 倍（電脳倶楽部 92 号）。
const M68040_CYCLE_PERMILLE: u64 = 165;
/// 68060（060turbo、50MHz）は Dhrystone 69444〜72500 で 10MHz 機の 42〜43.5 倍（電脳倶楽部 96・105・113 号）、
/// Si.r の「プロセッサパフォーマンス」で 36.2 倍（121 号）。そのあいだの 40 倍にしてある。
const M68060_CYCLE_PERMILLE: u64 = 125;
/// Xellent30 の 68030（本体の 2 倍のクロック）。メインメモリは 16 ビットバスでウェイトつきなので、X68030 ほど
/// 速くはならない。16MHz の XVI に対して、キャッシュ ON で Dhrystone 1.38 倍・stanford（int）1.96 倍・
/// SX-WINDOW の描画 1.66 倍・短いループ 2.05〜2.2 倍、キャッシュ OFF で Dhrystone 1.00 倍・短いループ 0.79 倍
/// （Oh!X 1995 年 1 月号 p.116〜117、電脳倶楽部 81・82・84・88 号）。68030 の 1 クロックに対する千分率。
const XEL030_PERMILLE: [u64; 2] = [2000, 1200];
/// X68030（とアクセラレータの 68030 以降）から VRAM・I/O をアクセスしたときにかかる時間（ピコ秒）。
/// 実機の G-RAM は MPU が速くなっても速くならない。X-BASIC で全画面の FILL を 100 回行う時間は、
/// 10MHz 機 約 22 秒、XVI 約 13 秒、X68030 約 11 秒、040turbo 約 9 秒（Oh!X 1994 年 9 月号 p.89 のグラフ）。
/// 値は X68030（25MHz、キャッシュ切）の次の実測に合わせた。
/// - スペースハリアーのエンディングの敵 1 体分：実機の録画 3.64 秒。VRAM を約 60 万回ずつ読み書きする
/// - 上の FILL：この値で 10.6 秒（400ns では 12.2 秒）
/// - 同じエンディングで画面を 8 段で消すところ：実機の録画で 1 段 約 40 ミリ秒。この値で約 43（400ns では 48）
const FAST_VRAM_PS: u64 = 310_000;
/// 同じく I/O を 1 回アクセスしたときにかかる時間（ピコ秒）
const SLOW_BUS_PS: u64 = 400_000;
/// 68000 の機種が VRAM を 1 回読み書きするのにかかるクロック数（100 分の 1 クロック単位）。テキスト VRAM の読み出しだけは
/// 下の値を使う。メインメモリの 4 クロックに、平均 1.28 クロックのウェイトが加わる（XM6 TypeG の作者 GIMONS 氏の値。
/// https://posfie.com/@rentan_org/p/E6DLBPJ に収録。機種とクロック、読み書きの別の記載はない）。
///
/// 書き込みは、次の実測とも合う。
/// - X-BASIC の全画面 FILL 100 回（IOCS.X を組み込んだ状態）が 10MHz 機で 22 秒、XVI で 13 秒になり、上の Oh!X の
///   グラフと合う。ウェイトなしでは 18 秒と 11 秒、4 クロックのウェイトでは 29 秒と 18 秒になる。
/// - スペースハリアーのエンディングの始めに、グラフィック VRAM だけに書いて画面を 8 段で消すところがある。実機の録画では
///   1 段が XVI の 10MHz で約 103 ミリ秒、22MHz 改造で約 45 ミリ秒。計算では、ウェイトなしで 90 と 40、1.28 クロックで
///   99 と 44、4 クロックで 118 と 52 ミリ秒。
const VRAM_CYCLES_X100: u64 = 528;
/// 68000 の機種がテキスト VRAM を 1 回読むのにかかるクロック数（100 分の 1 クロック単位）。資料は見つかっておらず、
/// 実機の録画から決めた。スペースハリアーのエンディングの敵の絵は、テキスト VRAM から読んでグラフィック VRAM へ書く動作を
/// 1 体につき約 60 万回くり返す。1 体分は 10MHz で 9.12 秒、22MHz で 4.02 秒で、ウェイトなしの計算（8.62 秒と 3.79 秒）
/// より、どちらも 1 回の読みと書きにつき約 7.6 クロック長い。書き込みの 1.28 クロックを引いた残りを、読み出しの分とした。
/// グラフィック VRAM の読み出しは、測れる場面がなく分からない（上の値のままにしてある）。
const TVRAM_READ_CYCLES_X100: u64 = 1030;
/// CPU クロックを上げても、VRAM の 1 回の読み書きはこれより短くならないとみなす（ピコ秒。上の値を確かめた 22MHz での時間。
/// これより速いクロックでの資料はない）
const VRAM_MIN_PS: u64 = VRAM_CYCLES_X100 * 1_000_000 / 2200;
const TVRAM_READ_MIN_PS: u64 = TVRAM_READ_CYCLES_X100 * 1_000_000 / 2200;
/// タイマをまとめて進める単位（ナノ秒）。16.7MHz の 68000 のいちばん短い命令（4 クロック＝240ns）より短くしてある。
const TICK_NS: u32 = 200;
/// DMA の 1 回の転送（バイトかワード）にかかる時間（ピコ秒）。転送は読み出しと書き込みの 2 サイクルで、
/// 10MHz の DMAC ならおよそ 10 クロックかかる。060turbo の ROM（1.6）は起動時に DMA の転送時間を測って
/// 標準に対する割合を表示するが、1 マイクロ秒でちょうど 100% になる（0.8 マイクロ秒で 125%、0.64 で 156%）。
const DMA_PS: u64 = 1_000_000;
/// FM 音源は、データを書いたあと入力クロック（4MHz）の 68 クロック分、ステータスのビット 7（ビジー）を立てる
/// （Oh!X 1999 年夏号 p.256〜257）。
const OPM_BUSY_NS: u64 = 17_000;
/// YM2151 に書いてから、BUSY が読めるようになるまでの遅れ。書いた直後の読み出しでは、まだ BUSY は立っていない。
/// 「書く → すぐ読んで BUSY なら待って書き直す」という作りのソフト（悪魔城ドラキュラの 68030 用の処理）は、
/// 書いた瞬間から BUSY が見えると、書き直しを永久に繰り返す。
const OPM_BUSY_DELAY_NS: u64 = 1_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub model: Model,
    pub ram_mb: usize,
    /// CPU クロック（Hz）
    pub clock_hz: u32,
    pub midi: bool,
    pub fpu: bool,
    /// 外付け SCSI ボード（CZ-6BS1）
    pub scsi_ext: bool,
    /// X68030 の CPU を MMU つきの MC68030 にする（ほかの機種では false）。
    /// ステートの形を変えないように、ここでは書き出さず、ステートの後ろへ別に書く。
    #[serde(skip)]
    pub mmu: bool,
    /// アクセラレータ。これもステートの後ろへ別に書く。
    #[serde(skip)]
    pub accel: Accel,
    /// 060turbo のローカルメモリ（MB）。0・16・32・64・128。
    #[serde(skip)]
    pub himem_mb: usize,
}

impl Config {
    /// 機種に合わない組み合わせを直す
    pub fn normalize(&mut self) {
        if !self.accel.fits(self.model) {
            self.accel = Accel::None;
        }
        if self.accel != Accel::Turbo060 {
            self.himem_mb = 0;
        } else {
            self.himem_mb = match self.himem_mb {
                0 => 0,
                1..=16 => 16,
                17..=32 => 32,
                33..=64 => 64,
                _ => 128,
            };
        }
        // MMU の有無を選べるのは 68030 だけ（X68030 の標準の MPU か、Xellent30 の MPU）
        if !(self.model.is_030() && self.accel == Accel::None) && self.accel != Accel::Xellent30 {
            self.mmu = false;
        }
    }

    /// MPU に内蔵の FPU がある（68040・68060）
    pub fn builtin_fpu(&self) -> bool {
        matches!(self.accel, Accel::Turbo040 | Accel::Turbo060)
    }
}

#[derive(Default)]
pub struct Roms {
    pub ipl: Vec<u8>,
    pub cg: Vec<u8>,
    pub scsi_in: Option<Vec<u8>>,
    pub scsi_ex: Option<Vec<u8>>,
    /// POLYPHON ボードの ROM（U17-EPROM.ROM）
    pub polyphon: Option<Vec<u8>>,
    /// 060turbo のときの、X68030 本体の ROM（IPLROM30.DAT と ROM30.DAT）。`stock_on` のあいだは、
    /// `ipl`・`scsi_in` と入れ替わっていて、ここには 060turbo 用の ROM が入っている。
    pub stock: Option<(Vec<u8>, Option<Vec<u8>>)>,
    pub stock_on: bool,
}

/// ステートセーブでは、`#[serde(skip)]` を付けたもの以外をそのまま書き出す。
/// `skip` にしたものは、読み込み時に `state.rs` の `load_state` が、いままで動いていた本体から引き継ぐ。
/// フィールドを足したり順番を変えたりしたら、`state.rs` の版番号を上げること。
#[derive(Serialize, Deserialize)]
pub struct X68k {
    pub cfg: Config,
    /// ホストのフォルダを見せる装置（WindrvXM）。開いているファイルなどはステートに入れない。
    #[serde(skip)]
    pub hostfs: crate::hostfs::HostFs,
    /// SASI ハードディスク（初代 X68000 の内蔵インターフェース）。つないだイメージはステートに入れない。
    #[serde(skip)]
    pub sasi: crate::sasi::Sasi,
    #[serde(with = "crate::state::bytes")]
    pub ram: Vec<u8>,
    #[serde(skip)]
    pub(crate) roms: Roms,
    #[serde(with = "crate::state::bytes")]
    pub sram: Vec<u8>,
    pub sram_dirty: bool,
    sram_we: bool,
    pub boot_overlay: bool,

    pub video: Video,
    pub mfp: Mfp,
    pub keyboard: Keyboard,
    pub rtc: Rtc,
    pub scc: Scc,
    pub dmac: Dmac,
    pub fdc: Fdc,
    pub opm: Opm,
    pub adpcm: Adpcm,
    pub midi: Midi,
    /// RS-MIDI（RS-232C の MIDI アダプタ）へ送ったバイト。MIDI ボードの分（`midi.out`）とは別にためる
    pub rs_out: Vec<u8>,
    pub fpu: Fpu,
    /// 数値演算プロセッサボード（$E9E000 の I/O 接続）として見せる。X68030 では本体のソケットに挿した扱い。
    fpu_board: bool,
    /// 内蔵 SCSI（XVI / Compact）
    pub spc_in: Spc,
    /// 外付け SCSI ボード
    pub spc_ex: Spc,

    // システムポート、PPI、IOC
    sysport: [u8; 8],
    power_seq: u8,
    pub power_off: bool,
    ppi_c: u8,
    /// ジョイスティック（押すと 0）。いま押されている状態なので、ステートには入れない。
    #[serde(skip)]
    pub joy: [u8; 2],
    /// ジョイスティックポートにつないだコントローラ（画面付きの本体が種類と押しているボタンを入れる）
    #[serde(skip)]
    pub pads: [crate::joyport::Pad; 2],
    ioc_en: u8,
    ioc_vec: u8,
    #[serde(skip)]
    in_sasi_dma: bool,
    fdd_int: bool,
    pub nmi: bool,

    // 時間
    pub now: u64,
    /// CPU の 1 クロックの長さ（ピコ秒）と、ナノ秒に満たない端数
    pub cycle_ps: u64,
    ps_rem: u64,
    /// いまの命令のバスアクセスで足された待ち時間（ピコ秒）。[`X68k::advance`] が時間に加えて 0 に戻す。
    #[serde(skip)]
    extra_ps: u64,
    /// VRAM・I/O（$C00000〜$EFFFFF）への 1 回のアクセスに足す時間と、ROM（$F00000〜）への 1 回のアクセスに足す時間
    #[serde(skip)]
    io_extra_ps: u64,
    /// DMA の 1 回の転送のあいだにかかった、スプライトの待ち時間（作業用）
    #[serde(skip)]
    sprite_ps: u64,
    #[serde(skip)]
    rom_extra_ps: u64,
    /// VRAM の 1 回のアクセスに足す時間
    #[serde(skip)]
    vram_extra_ps: u64,
    /// テキスト VRAM を 1 回読むときに足す時間
    #[serde(skip)]
    tvram_read_extra_ps: u64,
    /// DBcc で 1 回まわるごとに足す時間
    #[serde(skip)]
    dbcc_extra_ps: u64,
    /// 空ループを 10MHz の 68000 に合わせる設定（合わせるのは `Machine` 側）。このときは空ループに上の時間を足さない
    #[serde(skip)]
    pub loop_10mhz: bool,
    /// メインメモリへの近道が使える範囲（`fast_lo` から `fast_span` バイト）。[`X68k::update_fast`] が決める。
    #[serde(skip)]
    fast_lo: u32,
    #[serde(skip)]
    fast_span: u32,
    /// MFP・FM 音源・MIDI のタイマへまだ渡していない時間（ナノ秒）
    #[serde(skip)]
    tick_ns: u32,
    /// FM 音源のビジーが下りる時刻
    #[serde(skip)]
    opm_busy_until: u64,
    /// 少しずつ進めている DMA 転送（限定速度のオートリクエスト）の、次の 1 回の時刻。無ければ u64::MAX。
    /// ステートには入れない（読み込み直後は 0 なので、最初の出来事で DMAC の状態から決め直す）。
    #[serde(skip)]
    dma_bg_at: u64,
    /// ADPCM のパンを細かく切り替えて音量を作るソフトのために、音を作る合間に左右それぞれが出ていた時間を数える
    /// （pan_t＝数え終えた時刻、pan_t0＝数え始めた時刻、pan_on＝左・右が出ていた時間、pan_vt＝DMA が書いたことにする時刻）。
    #[serde(skip)]
    pan_t: u64,
    #[serde(skip)]
    pan_t0: u64,
    #[serde(skip)]
    pan_on: [u64; 2],
    #[serde(skip)]
    pan_vt: u64,
    next_event: u64,
    line_start: u64,
    ev_line: u64,
    line_phase: u8,
    vdisp: bool,
    opm_irq: bool,

    // 出力（できあがった画面と音はステートに入れない）
    #[serde(skip)]
    pub frame: Vec<u32>,
    #[serde(skip)]
    pub frame_w: usize,
    #[serde(skip)]
    pub frame_h: usize,
    /// 実機のモニタに映したときの、絵の位置と大きさ
    #[serde(skip)]
    pub frame_place: crate::video::Place,
    #[serde(skip)]
    pub frame_hf31: bool,
    #[serde(skip)]
    pub frame_done: bool,
    /// 最後に画面ができあがった時刻（録画の時刻に使う。ステートには入れない）
    pub frame_at: u64,
    /// 62.5kHz ステレオの音声（L, R の順）
    #[serde(skip)]
    pub audio: Vec<i16>,
    audio_time: u64,
    adpcm_lp: [f32; 2],
    /// ADPCM の出力の直流分（左・右）。実機ではアンプの手前のコンデンサで消えるので、ここでも引く。
    /// 無音のあいだ「無音コード $88」を流し続けるドライバ（PCM8 系）では、出力が片側へ寄ったままになる。
    #[serde(skip)]
    adpcm_dc: [f32; 2],
    /// 前に音を作ったときの、左右の出力の割合
    #[serde(skip)]
    adpcm_gain: [f32; 2],
    /// 音がとんだところをなだらかにつなぐために足している分（左・右）
    #[serde(skip)]
    adpcm_ease: [f32; 2],
    /// まだ音にしていない、ADPCM の出力の変化（古い順）
    #[serde(skip)]
    adpcm_steps: std::collections::VecDeque<AdpcmStep>,
    /// 音量は設定なので、ステートに入れない
    #[serde(skip)]
    pub opm_volume: f32,
    #[serde(skip)]
    pub adpcm_volume: f32,
    /// CD の音楽の音量（ステートには入れない）
    #[serde(skip)]
    pub cd_volume: f32,

    /// アクセラレータの状態
    #[serde(skip)]
    pub accel: AccelState,

    /// 未実装の I/O などの記録（デバッグ用）
    #[serde(skip)]
    pub trace: bool,
    #[serde(skip)]
    pub log: Vec<String>,

    /// スーパーバイザ領域の設定。ステートの形を変えないように、ここでは書き出さず、ステートの後ろへ別に書く。
    #[serde(skip)]
    pub sv: SvArea,
    /// FC2 ピンをカットした状態（X68030 の MPU か、Xellent30 のボードの 68030 の改造）。本体の基板からはいつもスーパーバイザモードに見えるので、
    /// ユーザーモードでもスーパーバイザ領域を読み書きできる。設定の項目なので、ステートには入れない。
    #[serde(skip)]
    pub fc2_cut: bool,
    /// イーサネットボード（Neptune-X）。設定の項目で、相手側（LAN）もステートに入れられないので、ステートには入れない。
    #[serde(skip)]
    pub net: crate::ne2000::Ne2000,
    /// サブ MPU ボード POLYPHON。これもステートには入れない。
    #[serde(skip)]
    pub polyphon: crate::polyphon::Polyphon,
    /// PCM ボード（Mercury-Unit）。これもステートには入れない。
    #[serde(skip)]
    pub mercury: crate::mercury::Mercury,
    /// 巻き戻し用の、メモリの書き換わる前の中身の控え
    #[serde(skip)]
    pub memlog: crate::rewind::MemLog,
}

/// [`X68k::volatile`] で取り出すもの
#[derive(Clone)]
pub(crate) struct Volatile {
    opm_busy_until: u64,
    dma_bg_at: u64,
    pan: (u64, u64, [u64; 2], u64),
    adpcm_dc: [f32; 2],
    extra_ps: u64,
    tick_ns: u32,
    fdc: crate::fdc::Volatile,
    adpcm: (bool, bool, i32),
    adpcm_soft: ([f32; 2], [f32; 2]),
    adpcm_steps: std::collections::VecDeque<AdpcmStep>,
}

/// ADPCM の出力の変化 1 回分
#[derive(Clone, Copy)]
struct AdpcmStep {
    at: u64,
    /// 変わる前と後の高さ
    prev: i32,
    out: i32,
    /// なだらかにつなぐ分（再生の始まりで、高さがとんだとき）
    jump: i32,
}

/// スーパーバイザ領域の設定。ここに入る番地と $C00000 以上は、ユーザーモードで読み書きするとバスエラーになる。
#[derive(Serialize, Deserialize, Default, Clone, Copy, PartialEq, Debug)]
pub struct SvArea {
    /// $E86001 に書いた値 n。$000000 から (n + 1) × 8KB の手前までがスーパーバイザ領域（最大 2MB）。
    pub low: u8,
    /// $EAFF81・83・85・87・89 に書いた値。順に $200000・$400000・$600000・$800000・$A00000 からの 2MB を
    /// 256KB ごとに 1 ビット（ビット 0 が番地の低いほう）で表し、1 のところがスーパーバイザ領域。
    pub hi: [u8; 5],
}

const OPM_SAMPLE_NS: u64 = 16_000;
/// ADPCM の音がとんだ分を減らしていく割合（1 サンプルごと。およそ 1.5 ミリ秒で 1/e になる）
const ADPCM_EASE: f32 = 0.98939;
/// CD の音楽を混ぜる大きさ（FM 音源とほぼ同じ大きさに聞こえるように）
const CD_GAIN: f32 = 0.6;

impl X68k {
    /// SRAM の SASI フラグ（$ED0071）と SASI のハードディスクの台数（$ED005A）を、
    /// 内蔵 SCSI につないである SASI のディスク（HDF）に合わせる（Inside X68000 p.467）。
    /// SASI のディスクが無い ID のビットは落とす（立ったままだと、SCSI のディスクや CD-ROM が使えない）。
    pub fn sync_sasi_flags(&mut self) {
        // SASI のポートにつないだディスクの台数。IPL が SRAM を初期化し直すと 0 に戻るので、足りなければ増やす。
        let native = self.sasi.disks.iter().rposition(|d| d.is_some()).map(|n| n as u8 + 1).unwrap_or(0);
        if self.sram[0x5A] < native {
            self.sram[0x5A] = native;
            self.sram_dirty = true;
        }
        if !self.spc_in.present {
            return;
        }
        let mut mask = 0u8;
        let mut count = 0u8;
        for (id, d) in self.spc_in.disks.iter().enumerate() {
            if d.as_ref().map(|d| d.sasi).unwrap_or(false) {
                mask |= 1 << id;
                count = id as u8 + 1;
            }
        }
        // $ED006F が 'V' でなければ、SCSI の設定はまだ無効。ROM が 'V' を書いたときにもう一度ここへ来る。
        if self.sram[0x6F] != b'V' {
            return;
        }
        if mask == 0 {
            if self.sram[0x71] != 0 {
                self.sram[0x71] = 0;
                self.sram_dirty = true;
            }
            return;
        }
        self.sram[0x71] = mask;
        // IPL と Human68k は、この数だけ SASI のハードディスクを探す
        if self.sram[0x5A] < count {
            self.sram[0x5A] = count;
        }
        self.sram_dirty = true;
    }

    pub fn new(mut cfg: Config, roms: Roms, sram: Option<Vec<u8>>) -> Self {
        cfg.normalize();
        let ram_mb = cfg.ram_mb.clamp(1, 12);
        // 64KB 分を渡されたら、SRAM を増設した本体にする
        let mut sram = sram.unwrap_or_else(|| vec![0u8; SRAM_SIZE]);
        let size = if sram.len() >= SRAM_SIZE_64K { SRAM_SIZE_64K } else { SRAM_SIZE };
        sram.resize(size, 0);
        let accel = AccelState {
            xel_ram: if cfg.accel == Accel::Xellent30 { vec![0u8; XEL_RAM_SIZE] } else { Vec::new() },
            himem: vec![0u8; cfg.himem_mb << 20],
            ..Default::default()
        };
        let has_in = cfg.model.has_internal_scsi() && roms.scsi_in.is_some();
        let has_ex = cfg.scsi_ext && roms.scsi_ex.is_some();
        let mut x = X68k {
            ram: vec![0u8; ram_mb << 20],
            roms,
            sram,
            sram_dirty: false,
            sram_we: false,
            boot_overlay: false,
            video: {
                let mut v = Video::new();
                v.osc50 = matches!(cfg.model, Model::Compact | Model::X68030);
                v
            },
            mfp: Mfp::new(),
            keyboard: Keyboard::new(),
            rtc: Rtc::new(),
            scc: Scc::new(),
            dmac: Dmac::new(),
            fdc: Fdc::new(),
            opm: Opm::new(),
            adpcm: Adpcm::new(),
            midi: Midi::new(cfg.midi),
            fpu: Fpu::new(cfg.fpu || cfg.builtin_fpu()),
            fpu_board: cfg.fpu && !cfg.model.is_030(),
            spc_in: Spc::new(has_in),
            spc_ex: Spc::new(has_ex),
            sysport: [0; 8],
            power_seq: 0,
            power_off: false,
            ppi_c: 0x0B,
            joy: [0xFF; 2],
            pads: Default::default(),
            ioc_en: 0,
            ioc_vec: 0,
            in_sasi_dma: false,
            fdd_int: false,
            nmi: false,
            now: 0,
            cycle_ps: 0,
            ps_rem: 0,
            extra_ps: 0,
            io_extra_ps: 0,
            sprite_ps: 0,
            rom_extra_ps: 0,
            vram_extra_ps: 0,
            tvram_read_extra_ps: 0,
            dbcc_extra_ps: 0,
            loop_10mhz: false,
            fast_lo: 0,
            fast_span: 0,
            tick_ns: 0,
            opm_busy_until: 0,
            next_event: 0,
            dma_bg_at: u64::MAX,
            pan_t: 0,
            pan_t0: 0,
            pan_on: [0; 2],
            pan_vt: 0,
            line_start: 0,
            ev_line: 0,
            line_phase: 0,
            vdisp: false,
            opm_irq: false,
            rs_out: Vec::new(),
            frame: Vec::new(),
            frame_w: 0,
            frame_h: 0,
            frame_place: crate::video::FULL,
            frame_hf31: true,
            frame_done: false,
            frame_at: 0,
            audio: Vec::with_capacity(4096),
            audio_time: 0,
            adpcm_lp: [0.0; 2],
            adpcm_dc: [0.0; 2],
            adpcm_gain: [0.0; 2],
            adpcm_ease: [0.0; 2],
            adpcm_steps: Default::default(),
            opm_volume: 1.0,
            adpcm_volume: 1.0,
            cd_volume: 1.0,
            accel,
            trace: false,
            log: Vec::new(),
            sv: SvArea::default(),
            fc2_cut: false,
            net: Default::default(),
            polyphon: Default::default(),
            mercury: Default::default(),
            memlog: crate::rewind::MemLog::new(cfg.himem_mb << 20),
            cfg,
            hostfs: Default::default(),
            sasi: Default::default(),
        };
        x.cfg.ram_mb = ram_mb;
        x.update_speed();
        x.update_fast();
        x
    }

    // ---- 巻き戻し用：メモリへ書き込む前に呼ぶ。そのページの控えがまだなら取る ----

    #[inline(always)]
    fn touch_ram(&mut self, a: usize) {
        if self.memlog.done[a >> 12] == 0 {
            self.memlog.save(a >> 12, &self.ram, a >> 12);
        }
    }
    #[inline(always)]
    fn touch_hi(&mut self, o: usize) {
        let p = crate::rewind::PAGE_HI + (o >> 12);
        if self.memlog.done[p] == 0 {
            self.memlog.save(p, &self.accel.himem, o >> 12);
        }
    }
    #[inline(always)]
    fn touch_xel(&mut self, o: usize) {
        let p = crate::rewind::PAGE_XEL + (o >> 12);
        if self.memlog.done[p] == 0 {
            self.memlog.save(p, &self.accel.xel_ram, o >> 12);
        }
    }

    /// ステートには入れていない、ごく短いあいだの値。巻き戻しでは、寸分たがわず続きから動かすために一緒に戻す
    pub(crate) fn volatile(&self) -> Volatile {
        Volatile {
            opm_busy_until: self.opm_busy_until,
            dma_bg_at: self.dma_bg_at,
            pan: (self.pan_t, self.pan_t0, self.pan_on, self.pan_vt),
            adpcm_dc: self.adpcm_dc,
            adpcm_soft: (self.adpcm_gain, self.adpcm_ease),
            adpcm_steps: self.adpcm_steps.clone(),
            extra_ps: self.extra_ps,
            tick_ns: self.tick_ns,
            fdc: self.fdc.volatile(),
            adpcm: self.adpcm.volatile(),
        }
    }

    pub(crate) fn set_volatile(&mut self, v: &Volatile) {
        self.opm_busy_until = v.opm_busy_until;
        self.dma_bg_at = v.dma_bg_at;
        (self.pan_t, self.pan_t0, self.pan_on, self.pan_vt) = v.pan;
        self.adpcm_dc = v.adpcm_dc;
        (self.adpcm_gain, self.adpcm_ease) = v.adpcm_soft;
        self.adpcm_steps = v.adpcm_steps.clone();
        self.extra_ps = v.extra_ps;
        self.tick_ns = v.tick_ns;
        self.fdc.set_volatile(&v.fdc);
        self.adpcm.set_volatile(v.adpcm);
    }

    /// ステートを読み込んだあと、ステートに入れていない値を作り直す
    pub(crate) fn after_load(&mut self) {
        self.update_speed();
        self.update_fast();
    }

    // ---- ステートセーブ（state.rs から使う） ----

    /// ステートから読み込んだもの（self）が、いまの本体 `cur` と入れ替えられる形かを確かめる
    pub(crate) fn check_loaded(&self, cur: &X68k) -> Result<(), String> {
        let ok = self.ram.len() == cur.ram.len()
            && self.accel.xel_ram.len() == cur.accel.xel_ram.len()
            && self.accel.himem.len() == cur.accel.himem.len()
            && self.fpu_board == cur.fpu_board
            && self.midi.enabled == cur.midi.enabled
            && self.fpu.enabled == cur.fpu.enabled
            && self.video.loaded_ok();
        if !ok {
            return Err("ステートのファイルが壊れています".to_string());
        }
        if self.sram.len() != cur.sram.len() {
            return Err("このステートを保存したときと、設定の「SRAM 64KB 改造」が違うので、読み込めません".to_string());
        }
        // SCSI の ROM があるかどうかで、コントローラの有無が変わる
        if self.spc_in.present != cur.spc_in.present || self.spc_ex.present != cur.spc_ex.present {
            return Err("このステートを保存したときと、SCSI の ROM の有無が違うので、読み込めません".to_string());
        }
        Ok(())
    }

    /// ROM はステートに入れないので、いままで動いていた本体 `old` のものを引き継ぐ
    /// 060turbo で、X68030 本体の ROM を使う（true）か、060turbo 用の ROM を使う（false）か。替わったら true を返すので、
    /// リセットすること。互換モードで使う。060turbo 用の ROM に入っている Human68k は 2.60 で、2.0x の COMMAND.X が
    /// 「この OS では使用できません」と断るが、本体の ROM の Human68k は 2.15 で、断られない。
    pub fn use_stock_rom(&mut self, on: bool) -> bool {
        let r = &mut self.roms;
        let Some(s) = r.stock.as_mut().filter(|_| r.stock_on != on) else {
            return false;
        };
        std::mem::swap(&mut r.ipl, &mut s.0);
        std::mem::swap(&mut r.scsi_in, &mut s.1);
        r.stock_on = on;
        true
    }

    pub(crate) fn stock_rom(&self) -> bool {
        self.roms.stock_on
    }

    pub(crate) fn take_roms(&mut self, old: &mut X68k) {
        std::mem::swap(&mut self.roms, &mut old.roms);
    }

    /// いま動いている MPU が 68020 以降か（コプロセッサの手順で FPU を使える）
    #[inline]
    fn cpu_has_cop(&self) -> bool {
        self.cfg.model.is_030() || self.accel.cpu030
    }

    /// Xellent30 のポートか。番地は基板の DIP スイッチで $EC0000・$EC4000・$EC8000・$ECC000（出荷時）から選び、
    /// それぞれ 16KB のどこでも同じものが見える（電脳倶楽部 87 号「短期集中 Xellent30」）。ドライバは SRAM に
    /// 書いてある番地を使うので、どの設定の SRAM でも動くように 4 か所すべてで受ける。
    #[inline]
    fn xel_port_hit(&self, a: u32) -> bool {
        self.cfg.accel == Accel::Xellent30 && a & 0xFF0000 == 0xEC0000
    }

    /// Xellent30 のポートへの書き込み
    fn xel_write(&mut self, val: u8) {
        let val = val & 7;
        let old = self.accel.xel_port;
        self.accel.xel_port = val;
        self.accel.xel_base = if val & XEL_RAM_MAP == 0 {
            !0
        } else if val & XEL_RAM_HIGH != 0 {
            0xFC0000
        } else {
            0xBC0000
        };
        self.update_fast();
        if (old ^ val) & XEL_MPU_030 != 0 {
            self.accel.xel_switch = true;
        }
    }

    /// リセットボタン・電源投入で、Xellent30 を 68000・SRAM なしへ戻す（SRAM の中身は残す）
    pub fn accel_reset(&mut self) {
        self.accel.xel_port = 0;
        self.accel.xel_base = !0;
        self.accel.xel_switch = false;
        self.update_fast();
    }

    /// Xellent30 で、動かす MPU を切り替えたあとの速さの設定
    pub fn set_xel030(&mut self, on: bool) {
        self.accel.cpu030 = on;
        self.update_speed();
    }

    /// いまの状態での 1 クロック（68000 相当）の長さ。動いている MPU、キャッシュの設定、X68030 のアクセスウェイトで変わる。
    ///
    /// X68030 のシステムポート $E8E009 の下位 4 ビットは、メインメモリへのアクセスに入れるウェイトの数。
    /// IPL ROM は、XF3 を押したまま起動すると 10、XF4 なら 4、XF5 なら 0 を書く（書き込みを記録して確かめた）。
    /// Oh!X 1993 年 5 月号 p.63 によれば、それぞれ「X68000 と同じ速さ」「X68000 XVI と同じ速さ」「最高速度」。
    /// ウェイト 0〜15 での Dhrystone の実測（キャッシュ OFF。電脳倶楽部 65 号 30SPEED）は
    /// 4761／4393／3855／3434／3092／2813／2579／2382／2213／2065／1934／1820／1719／1628／1547／1472 で、
    /// かかる時間は n=1 以上で 0.9305 + 0.1533n 倍にきれいに乗る。ここではその式を使う。
    fn cur_cycle_ps(&self) -> u64 {
        let clk = 1_000_000_000_000u64 / self.cfg.clock_hz.max(1_000_000) as u64;
        let cache = (self.sysport[5] & 3) as usize;
        match self.cfg.accel {
            Accel::Turbo040 => clk * M68040_CYCLE_PERMILLE / 1000,
            Accel::Turbo060 => clk * M68060_CYCLE_PERMILLE / 1000,
            Accel::Xellent30 if self.accel.cpu030 => clk * XEL030_PERMILLE[cache & 1] / 2000,
            Accel::None if self.cfg.model.is_030() => {
                let wait = (self.sysport[4] & 15) as u64;
                let w = if wait == 0 { 0 } else { 153 * wait - 70 };
                clk * M68030_PERMILLE[cache] * (1000 + w * M68030_MISS_PERMILLE[cache] / 1000) / 1_000_000
            }
            _ => clk,
        }
    }

    /// DBcc で 1 回まわるごとに足す時間。命令キャッシュを切った X68030 だけ。
    fn cur_dbcc_extra_ps(&self) -> u64 {
        if self.cfg.accel != Accel::None || !self.cfg.model.is_030() || self.sysport[5] & 1 != 0 {
            return 0;
        }
        let clk = 1_000_000_000_000u64 / self.cfg.clock_hz.max(1_000_000) as u64;
        let wait = (M68030_DBCC_WAIT_X100 * (self.sysport[4] & 15) as u64).saturating_sub(M68030_DBCC_WAIT_X100 / 2);
        (clk * (M68030_DBCC_CYCLES_X100 + wait) / 100).saturating_sub(10 * self.cycle_ps)
    }

    /// 68030 以降の MPU が動いているか（X68030、040turbo・060turbo、Xellent30 の 68030）
    #[inline]
    fn fast_mpu(&self) -> bool {
        self.cfg.model.is_030() || self.accel.cpu030
    }

    /// 速さにかかわる値を決め直す。MPU の切り替え、キャッシュの設定、アクセスウェイトが変わったときに呼ぶ。
    /// 動かしたまま CPU クロックを変える
    pub fn set_clock_hz(&mut self, hz: u32) {
        self.cfg.clock_hz = hz.max(1_000_000);
        self.update_speed();
    }

    fn update_speed(&mut self) {
        self.cycle_ps = self.cur_cycle_ps();
        self.dbcc_extra_ps = self.cur_dbcc_extra_ps();
        if self.fast_mpu() {
            self.io_extra_ps = SLOW_BUS_PS.saturating_sub(4 * self.cycle_ps);
            self.rom_extra_ps = 0;
            self.vram_extra_ps = FAST_VRAM_PS.saturating_sub(4 * self.cycle_ps);
            self.tvram_read_extra_ps = self.vram_extra_ps;
        } else {
            // 68000 の機種の ROM は、1 回のアクセスに 1 クロックのウェイトが入る（上の $0CB8 の値から）
            self.io_extra_ps = 0;
            self.rom_extra_ps = self.cycle_ps;
            self.vram_extra_ps = (VRAM_CYCLES_X100 * self.cycle_ps / 100).max(VRAM_MIN_PS) - 4 * self.cycle_ps;
            self.tvram_read_extra_ps = (TVRAM_READ_CYCLES_X100 * self.cycle_ps / 100).max(TVRAM_READ_MIN_PS) - 4 * self.cycle_ps;
        }
    }

    /// MPU がキャッシュの設定（CACR）を書き換えた。68030 のときだけ速さに反映する。
    #[cold]
    pub fn set_cacr(&mut self, cacr: u32) {
        // ビット 0＝命令キャッシュ、ビット 8＝データキャッシュ
        let bits = if self.cfg.accel == Accel::Turbo040 || self.cfg.accel == Accel::Turbo060 { 0 } else { (cacr & 1) as u8 | ((cacr >> 7) & 2) as u8 };
        if self.sysport[5] != bits {
            self.sysport[5] = bits;
            self.update_speed();
        }
    }

    /// メインメモリへの近道が使える範囲を決め直す。リセット直後の ROM の重ね合わせと、Xellent30 の SRAM を外す。
    fn update_fast(&mut self) {
        let lo = if self.boot_overlay { 8 } else { 0 };
        let end = (self.ram.len() as u32).min(self.accel.xel_base);
        self.fast_lo = lo;
        self.fast_span = end.saturating_sub(lo);
    }

    pub fn set_boot_overlay(&mut self, on: bool) {
        self.boot_overlay = on;
        self.update_fast();
    }

    /// $01000000 以上の番地。060turbo のローカルメモリ（$10000000〜）なら、その中の位置を返す。
    /// ほかは None で、本体が下位 24 ビットだけを見る。メモリの載っていないところもバスエラーにはならない
    /// （060turbo の SIMM チェッカーは、$10000000・$11000000・$13000000… を、バスエラーに備えずに読み書きして、
    /// 同じ下位 24 ビットのメインメモリと別物かどうかで容量を調べる）。
    #[cold]
    fn hi_index(&self, addr: u32) -> Option<Result<usize, BusError>> {
        let o = addr.wrapping_sub(HIMEM_BASE) as usize;
        if o < self.accel.himem.len() {
            return Some(Ok(o));
        }
        None
    }

    /// 本体の基板が FC2 で守っているスーパーバイザ領域か。
    /// $C00000 以上（画面のメモリ、I/O、SRAM、ROM）は全部、メインメモリは [`SvArea`] で決まる範囲。
    /// アクセラレータのボードに載っているメモリ（$01000000 以上）は本体の基板を通らないので、守られない。
    #[inline]
    pub fn sv_area(&self, addr: u32) -> bool {
        if addr > 0xFFFFFF && self.hi_index(addr).is_some() {
            return false;
        }
        let a = addr & 0xFFFFFF;
        if a & 0xFC0000 == self.accel.xel_base {
            return false; // Xellent30 のボード上のメモリ
        }
        // $EC0000〜$ECFFFF（ユーザー I/O）は、ユーザーモードからも使える（X68000 テクニカルデータブック p.8）
        if a >= 0xC00000 {
            return a & 0xFF0000 != 0xEC0000;
        }
        if a < (self.sv.low as u32 + 1) << 13 {
            return true;
        }
        if a >= 0x200000 {
            let i = (a - 0x200000) >> 18;
            return self.sv.hi[(i >> 3) as usize] >> (i & 7) & 1 != 0;
        }
        false
    }

    /// リセット信号で初期化されるデバイス
    /// POLYPHON ボードをつなぐ・外す。ROM（U17-EPROM.ROM）が無ければつながらない。つながったら true。
    pub fn set_polyphon(&mut self, on: bool) -> bool {
        self.polyphon = Default::default();
        match (&self.roms.polyphon, on) {
            (Some(rom), true) => self.polyphon.attach(rom),
            _ => false,
        }
    }

    pub fn reset_devices(&mut self) {
        self.mfp.reset();
        self.scc.reset();
        self.dmac.reset();
        self.fdc.reset();
        self.opm.reset();
        self.adpcm_steps.clear();
        self.adpcm.reset();
        self.midi.reset();
        self.net.reset();
        self.polyphon.reset();
        self.mercury.reset(self.now);
        self.fpu.reset();
        self.spc_in.reset();
        self.spc_ex.reset();
        self.keyboard.reset();
        self.video.reset();
        self.hostfs.reset();
        self.sasi.reset();
        self.ioc_en = 0;
        self.fdd_int = false;
        self.sram_we = false;
        self.sysport[4] = 0;
        self.sysport[5] = 0;
        self.update_speed();
        self.tick_ns = 0;
        self.opm_busy_until = 0;
        self.opm_irq = false;
        self.mfp.set_gpip(GPIP_FMIRQ, true);
        self.ppi_c = 0x0B;
        self.update_adpcm_ctrl();
        let now = self.now;
        for p in self.pads.iter_mut() {
            p.set_pin8(false, now);
        }
    }

    fn update_adpcm_ctrl(&mut self) {
        self.adpcm.pan = self.ppi_c & 3;
        self.adpcm.rate_sel = (self.ppi_c >> 2) & 3;
        self.adpcm.clock_4m = self.opm.ct & 2 != 0;
        // もう一方の CT 端子は、FDC の強制 READY（ドライブがつながっているかを調べるのに使う）
        self.fdc.force_ready = self.opm.ct & 1 != 0;
    }

    #[allow(dead_code)]
    fn trace_io(&mut self, what: &str, addr: u32) {
        if self.trace && self.log.len() < 2000 {
            let s = format!("{} ${:06X}", what, addr);
            if self.log.last() != Some(&s) {
                self.log.push(s);
            }
        }
    }

    // ---- 割り込み ----

    #[inline]
    pub fn ipl(&self) -> u8 {
        if self.nmi {
            7
        } else if self.mfp.irq {
            6
        } else if self.scc.irq {
            5
        } else if self.midi.irq || self.polyphon.irq {
            4
        } else if self.dmac.irq {
            3
        } else if self.spc_ex.irq || self.net.irq {
            2
        } else if self.spc_in.irq || self.ioc_irq() {
            1
        } else {
            0
        }
    }

    #[inline]
    fn ioc_irq(&self) -> bool {
        (self.fdc.irq && self.ioc_en & 4 != 0) || (self.fdd_int && self.ioc_en & 2 != 0) || (self.sasi.irq && self.ioc_en & 8 != 0)
    }

    /// SASI を内蔵している機種で、ドライブがつながっているか
    #[inline]
    /// SASI のポート（$E96001〜）が応えるか。
    /// 実機で SASI を持つのは初代 X68000 だけだが、XVI と Compact でも HDF をつないだときは
    /// SASI があるものとして扱う（IPL が先に SASI を試すので、そのまま HDF から起動できる）。
    fn sasi_on(&self) -> bool {
        self.sasi.present()
    }

    fn service_sasi_dma(&mut self) {
        // 転送そのものがデータポートを読み書きするので、その中からは呼び直さない
        if self.in_sasi_dma || !self.sasi_on() {
            return;
        }
        self.in_sasi_dma = true;
        let mut guard = 0;
        while self.sasi.drq() && self.dmac.ch[1].active() && self.dmac.ch[1].ocr & 3 >= 2 && guard < 0x100000 {
            if !self.dma_step(1) {
                break;
            }
            guard += 1;
        }
        self.in_sasi_dma = false;
    }

    // ---- 時間 ----

    #[inline]
    pub fn advance(&mut self, cycles: u32) {
        let t = cycles as u64 * self.cycle_ps + self.ps_rem + self.extra_ps;
        self.extra_ps = 0;
        let ns = t / 1000;
        self.ps_rem = t % 1000;
        self.now += ns;
        if ns > 100_000 {
            // まとめて行った DMA 転送などで時間が大きく進んだ。タイマは少しずつ進める。
            self.advance_long(ns);
        } else {
            self.tick_ns += ns as u32;
        }
        // タイマは、たまった時間が TICK_NS を超えたらまとめて進める。68000（1 命令が 240ns 以上）では
        // 毎命令進むので、これまでと変わらない。速い MPU では数命令に 1 回になる。
        if self.tick_ns >= TICK_NS {
            self.flush_ticks();
        }
        if self.now >= self.next_event {
            self.run_events();
        }
    }

    /// 命令の実行とは別に、時間だけを進める（ナノ秒）
    pub fn advance_ns(&mut self, ns: u32) {
        self.now += ns as u64;
        self.tick_ns += ns;
        if self.tick_ns >= TICK_NS {
            self.flush_ticks();
        }
        if self.now >= self.next_event {
            self.run_events();
        }
    }

    #[cold]
    fn advance_long(&mut self, mut ns: u64) {
        while ns > 0 {
            let c = ns.min(10_000);
            ns -= c;
            self.tick_ns += c as u32;
            self.flush_ticks();
        }
    }

    /// たまっている時間を MFP・FM 音源・MIDI のタイマへ渡す。これらのレジスタを読み書きする前と、
    /// ラスタの処理の前、実行の区切りで呼ぶ。
    #[inline]
    pub fn flush_ticks(&mut self) {
        let ns = self.tick_ns;
        if ns == 0 {
            return;
        }
        self.tick_ns = 0;
        self.mfp.tick(ns);
        self.opm.tick(ns);
        if self.opm.irq != self.opm_irq {
            self.opm_irq = self.opm.irq;
            self.mfp.set_gpip(GPIP_FMIRQ, !self.opm_irq);
        }
        if self.midi.enabled {
            self.midi.tick(ns);
        }
        if self.scc.rsmidi {
            self.scc.tick(ns);
            if !self.scc.tx.is_empty() {
                self.rs_out.append(&mut self.scc.tx);
            }
        }
        if self.polyphon.enabled {
            self.polyphon.tick(ns, &mut self.midi.out);
        }
        if self.net.enabled {
            self.net.tick(ns as u64);
        }
    }

    /// CPU が STOP で止まっているとき、次のイベントまで時間を飛ばす
    pub fn skip_to_next_event(&mut self) -> u32 {
        if self.next_event > self.now {
            let d = (self.next_event - self.now).min(self.video.line_ns);
            (d * 1000 / self.cycle_ps).max(1) as u32
        } else {
            4
        }
    }

    fn run_events(&mut self) {
        self.flush_ticks();
        let now = self.now;
        // ディスクの 1 セクタ分などをまとめて転送すると、時間が一度に大きく進む。そのあいだの分もとばさず、
        // 本来の時刻で 1 サンプルずつ進める（とばすと、読み込み中の ADPCM がざらつく）。
        // 音は走査線の処理の中で作るので、それより先に進めておく
        let mut guard = 0;
        while now >= self.adpcm.event_at {
            guard += 1;
            // あまりに遅れたら追いかけない
            let at = if guard < 4096 { self.adpcm.event_at } else { now };
            if self.adpcm.wants_data() && self.dmac.ch[3].active() {
                self.dma_step(3);
            }
            let prev = self.adpcm.out;
            self.adpcm.clock(at);
            if self.adpcm.out != prev {
                self.adpcm_steps.push_back(AdpcmStep { at, prev, out: self.adpcm.out, jump: 0 });
            }
            if self.adpcm.has_data() && self.dmac.ch[3].active() && self.dmac.ch[3].ocr & 0x80 != 0 {
                self.dma_step(3);
            }
        }
        while now >= self.ev_line {
            self.line_event();
        }
        if now >= self.fdc.event_at {
            self.fdc.event(now);
            self.service_fdc();
        }
        if now >= self.spc_in.event_at {
            self.spc_in.event(now);
            self.service_scsi_dma();
        }
        if now >= self.mercury.event_at {
            // サンプルの切れ目ごとに、ボードが DMAC のチャンネル 2 へ転送を要求する（外部要求のときだけ応じる）
            let mut guard = 0;
            while now >= self.mercury.event_at && guard < 64 {
                for _ in 0..self.mercury.clock() {
                    if self.dmac.ch[2].active() && self.dmac.ch[2].ocr & 3 >= 2 {
                        self.dma_step(2);
                    }
                }
                guard += 1;
            }
            if now >= self.mercury.event_at {
                // 大きく遅れたら追いかけない
                self.mercury.event_at = now;
            }
        }
        if now >= self.spc_ex.event_at {
            self.spc_ex.event(now);
        }
        if now >= self.dma_bg_at {
            self.dma_bg_event();
        }
        self.next_event = self.ev_line.min(self.fdc.event_at).min(self.adpcm.event_at).min(self.spc_in.event_at).min(self.spc_ex.event_at).min(self.dma_bg_at).min(self.mercury.event_at);
    }

    /// 限定速度のオートリクエスト（OCR の REQG=00）で、1 回の転送から次の転送までの時間（ナノ秒）。
    /// DMAC は GCR の BR（バスを使ってよい割合：50%・25%・12.5%・6.25%）の分だけバスを使う。
    /// 1 回の転送にかかる時間は DMA_PS なので、平均すると DMA_PS ÷ 割合 に 1 回になる。
    fn dma_bg_period(&self) -> u64 {
        (DMA_PS / 1000) << (1 + (self.dmac.gcr() & 3))
    }

    /// 少しずつ進める DMA 転送を始める（続ける）
    fn dma_bg_arm(&mut self) {
        let at = self.now + self.dma_bg_period();
        if at < self.dma_bg_at {
            self.dma_bg_at = at;
        }
        if at < self.next_event {
            self.next_event = at;
        }
    }

    /// 少しずつ進める DMA 転送の 1 回分。チャンネル 1・2 のうち、動いている限定速度のオートリクエストを 1 回ずつ進める。
    #[cold]
    fn dma_bg_event(&mut self) {
        let period = self.dma_bg_period();
        let mut k = 0;
        loop {
            let mut any = false;
            let spent = self.extra_ps;
            for n in 1..3 {
                let c = &self.dmac.ch[n];
                if c.csr & CSR_ACT == 0 || c.ocr & 3 != 0 {
                    continue;
                }
                any = true;
                if c.active() {
                    // 8255 への書き込みは、遅れて進めていても、本来の時刻に書いたものとして数える
                    self.pan_vt = self.dma_bg_at.min(self.now);
                    self.dma_step(n);
                    self.pan_vt = 0;
                }
            }
            if !any {
                self.dma_bg_at = u64::MAX;
                return;
            }
            // 相手の都合で待たされた転送は、その分次までの間も延びる（割合は、バスを使っていた時間に対するもの）
            let busy = self.extra_ps.saturating_sub(spent) / 1000;
            self.dma_bg_at = self.dma_bg_at.saturating_add(period.max((busy as u64) << (1 + (self.dmac.gcr() & 3))));
            k += 1;
            if self.dma_bg_at > self.now {
                return;
            }
            if k >= 256 {
                // 大きく遅れた（ステートの読み込み直後など）。追いつこうとせず、いまから数え直す。
                self.dma_bg_at = self.now + period;
                return;
            }
        }
    }

    /// ADPCM の左右が出ていた時間を、いまの時刻まで数える。パンを変える前と、音を作る前に呼ぶ。
    fn pan_account(&mut self) {
        let t = if self.pan_vt != 0 { self.pan_vt } else { self.now };
        if t > self.pan_t {
            let dt = t - self.pan_t;
            if self.adpcm.pan & 1 == 0 {
                self.pan_on[0] += dt;
            }
            if self.adpcm.pan & 2 == 0 {
                self.pan_on[1] += dt;
            }
            self.pan_t = t;
        }
    }

    fn line_event(&mut self) {
        match self.line_phase {
            0 => {
                // ラスタの始まり（水平同期）
                self.video.finish_split();
                self.video.raster += 1;
                if self.video.raster >= self.video.vtotal {
                    self.video.raster = 0;
                    self.frame_end();
                }
                self.mfp.set_gpip(GPIP_HSYNC, true);
                self.mfp.set_gpip(GPIP_ALARM, self.rtc.alarm_out(self.now));
                let vd = self.video.in_vdisp();
                if vd != self.vdisp {
                    self.vdisp = vd;
                    if vd {
                        self.video.on_vdisp_start();
                    } else {
                        self.video.on_vdisp_end();
                    }
                    self.mfp.set_gpip(GPIP_VDISP, vd);
                }
                let cirq = self.video.raster_irq();
                self.mfp.set_gpip(GPIP_CIRQ, !cirq);
                self.video.on_hsync();
                self.poll_keyboard();
                self.generate_audio();
                self.fdc.poll_pending(self.now, false);
                if self.fdc.media_changed {
                    self.fdc.media_changed = false;
                    self.fdd_int = true;
                }
                self.ev_line = self.line_start + self.video.hsync_ns;
                self.line_phase = 1;
            }
            1 => {
                self.mfp.set_gpip(GPIP_HSYNC, false);
                self.ev_line = self.line_start + self.video.hstart_ns;
                self.line_phase = 2;
            }
            _ => {
                self.video.latch_bg();
                self.video.latch_sprites();
                if self.vdisp {
                    self.video.render_raster();
                }
                self.line_start += self.video.line_ns;
                self.ev_line = self.line_start;
                self.line_phase = 0;
            }
        }
    }

    /// もう描いたラスタを表示している途中なら、いま走査している位置（ドット）
    fn beam_x(&self) -> Option<usize> {
        if !self.vdisp || self.line_phase != 0 {
            return None;
        }
        // `line_start` は描いた時点で次のラスタへ進めてある。`now` は命令の始まりなので、書き込みまでの分を足す
        let start = self.line_start.checked_sub(self.video.line_ns)?;
        let now = self.now + (self.extra_ps + 4 * self.cycle_ps) / 1000;
        self.video.beam_x(now.checked_sub(start)?)
    }

    fn poll_keyboard(&mut self) {
        if let Some(cmd) = self.mfp.tx_out.take() {
            self.keyboard.command(cmd);
        }
        // $E8E007 のビット 3 が 0 のあいだ、キーボードは送れない
        let can = self.mfp.rx_ready() && self.sysport[3] & 8 != 0;
        if let Some(b) = self.keyboard.poll(self.now, can) {
            self.mfp.rx_push(b);
        }
    }

    fn frame_end(&mut self) {
        let w = self.video.fb_w;
        let h = self.video.fb_h;
        self.frame_w = w;
        self.frame_h = h;
        self.frame_place = self.video.place();
        self.frame_hf31 = self.video.hf31;
        self.frame.resize(w * h, 0xFF00_0000);
        for y in 0..h {
            self.frame[y * w..(y + 1) * w].copy_from_slice(&self.video.fb[y * FB_STRIDE..y * FB_STRIDE + w]);
        }
        self.frame_done = true;
        self.frame_at = self.now;
        self.video.step_contrast();
    }

    fn generate_audio(&mut self) {
        self.update_adpcm_ctrl();
        // 前に音を作ってからいままでに、左右それぞれが出ていた時間の割合。ふつうは 0 か 1。
        // パンを細かく切り替えて音量を作っているとき（A-JAX）は、その中間になる。
        self.pan_account();
        let span = self.now.saturating_sub(self.pan_t0);
        let gain = if span == 0 || self.pan_on[0].max(self.pan_on[1]) > span {
            [if self.adpcm.pan & 1 == 0 { 1.0 } else { 0.0 }, if self.adpcm.pan & 2 == 0 { 1.0 } else { 0.0 }]
        } else {
            [self.pan_on[0] as f32 / span as f32, self.pan_on[1] as f32 / span as f32]
        };
        self.pan_on = [0; 2];
        self.pan_t0 = self.now;
        self.pan_t = self.now;
        // 再生の始まりや左右の切り替えで音がひととびに変わると「プチッ」と鳴る。とんだ分を足しておき、
        // だんだん 0 にして、なだらかにつなぐ。新しい音そのものの形は変わらない。
        let mut out = self.adpcm_steps.front().map_or(self.adpcm.out, |s| s.prev);
        let level = out as f32 * 10.0;
        for c in 0..2 {
            self.adpcm_ease[c] += level * (self.adpcm_gain[c] - gain[c]);
        }
        self.adpcm_gain = gain;
        // 鳴っている CD の音楽
        let cd = if self.spc_in.present { self.spc_in.cd_drive() } else { self.spc_ex.cd_drive() };
        let mut cd = cd.filter(|c| c.audio.status == crate::cdda::PLAYING).and_then(|c| c.media.as_mut().map(|m| (&mut c.audio, m)));
        while self.audio_time + OPM_SAMPLE_NS <= self.now {
            self.audio_time += OPM_SAMPLE_NS;
            let (l, r) = self.opm.generate();
            // ADPCM の高さは、変わった時刻に合わせて変える
            while let Some(s) = self.adpcm_steps.front().filter(|s| s.at <= self.audio_time) {
                out = s.out;
                for c in 0..2 {
                    self.adpcm_ease[c] += s.jump as f32 * 10.0 * gain[c];
                }
                self.adpcm_steps.pop_front();
            }
            let a = out as f32 * 10.0;
            let al = a * gain[0] + self.adpcm_ease[0];
            let ar = a * gain[1] + self.adpcm_ease[1];
            self.adpcm_ease[0] *= ADPCM_EASE;
            self.adpcm_ease[1] *= ADPCM_EASE;
            self.adpcm_lp[0] += (al - self.adpcm_lp[0]) * 0.45;
            self.adpcm_lp[1] += (ar - self.adpcm_lp[1]) * 0.45;
            // 10Hz あたりから下を落とす
            self.adpcm_dc[0] += (self.adpcm_lp[0] - self.adpcm_dc[0]) * 0.001;
            self.adpcm_dc[1] += (self.adpcm_lp[1] - self.adpcm_dc[1]) * 0.001;
            let mut ml = l as f32 * 0.5 * self.opm_volume + (self.adpcm_lp[0] - self.adpcm_dc[0]) * self.adpcm_volume;
            let mut mr = r as f32 * 0.5 * self.opm_volume + (self.adpcm_lp[1] - self.adpcm_dc[1]) * self.adpcm_volume;
            if self.polyphon.enabled {
                // POLYPHON の 8 ビット DAC。ADPCM と同じつまみで音量を変える。
                let (dl, dr) = self.polyphon.dac();
                ml += dl as f32 * 96.0 * self.adpcm_volume;
                mr += dr as f32 * 96.0 * self.adpcm_volume;
            }
            if self.mercury.enabled {
                // Mercury-Unit の 16 ビット PCM。ADPCM と同じつまみで音量を変える。
                let (dl, dr) = self.mercury.dac();
                ml += dl as f32 * self.adpcm_volume;
                mr += dr as f32 * self.adpcm_volume;
            }
            if let Some((a, m)) = cd.as_mut() {
                let (dl, dr) = a.clock(m);
                ml += dl * CD_GAIN * self.cd_volume;
                mr += dr * CD_GAIN * self.cd_volume;
            }
            if self.audio.len() < 62500 * 2 {
                self.audio.push(ml.clamp(-32767.0, 32767.0) as i16);
                self.audio.push(mr.clamp(-32767.0, 32767.0) as i16);
            }
        }
    }

    // ---- DMA ----

    fn service_fdc(&mut self) {
        let mut guard = 0;
        while self.fdc.drq(self.now) && self.dmac.ch[0].active() && guard < 0x10000 {
            if !self.dma_step(0) {
                break;
            }
            guard += 1;
        }
        if self.dmac.ch[0].active() {
            self.fdc.arm_byte();
        }
        if self.fdc.event_at < self.next_event {
            self.next_event = self.fdc.event_at;
        }
    }

    fn service_scsi_dma(&mut self) {
        let mut guard = 0;
        while self.spc_in.drq() && self.dmac.ch[1].active() && self.dmac.ch[1].ocr & 3 >= 2 && guard < 0x100000 {
            if !self.dma_step(1) {
                break;
            }
            guard += 1;
        }
    }

    fn dma_load_array(&mut self, n: usize) -> bool {
        let bar = self.dmac.ch[n].bar;
        let r = (|| -> Result<(u32, u16), BusError> {
            let hi = self.read16(bar & 0xFFFFFE)? as u32;
            let lo = self.read16(bar.wrapping_add(2) & 0xFFFFFE)? as u32;
            let cnt = self.read16(bar.wrapping_add(4) & 0xFFFFFE)?;
            Ok(((hi << 16) | lo, cnt))
        })();
        match r {
            Ok((mar, mtc)) => {
                let c = &mut self.dmac.ch[n];
                c.mar = mar;
                c.mtc = mtc;
                c.bar = bar.wrapping_add(6);
                c.btc = c.btc.wrapping_sub(1);
                Self::dma_count_ok(c)
            }
            Err(_) => {
                self.dmac.ch[n].error(0x0B);
                false
            }
        }
    }

    /// 読み込んだ転送数が 0 ならカウントエラー（Inside X68000 p.42）
    fn dma_count_ok(c: &mut crate::dmac::DmaCh) -> bool {
        if c.mtc == 0 {
            c.error(0x0D);
        }
        c.mtc != 0
    }

    fn dma_load_link(&mut self, n: usize) -> bool {
        let bar = self.dmac.ch[n].bar;
        let r = (|| -> Result<(u32, u16, u32), BusError> {
            let hi = self.read16(bar & 0xFFFFFE)? as u32;
            let lo = self.read16(bar.wrapping_add(2) & 0xFFFFFE)? as u32;
            let cnt = self.read16(bar.wrapping_add(4) & 0xFFFFFE)?;
            let nh = self.read16(bar.wrapping_add(6) & 0xFFFFFE)? as u32;
            let nl = self.read16(bar.wrapping_add(8) & 0xFFFFFE)? as u32;
            Ok(((hi << 16) | lo, cnt, (nh << 16) | nl))
        })();
        match r {
            Ok((mar, mtc, next)) => {
                let c = &mut self.dmac.ch[n];
                c.mar = mar;
                c.mtc = mtc;
                c.bar = next;
                Self::dma_count_ok(c)
            }
            Err(_) => {
                self.dmac.ch[n].error(0x0B);
                false
            }
        }
    }

    /// 確認用。DMAC の 1 チャンネルの状態
    pub fn dma_debug(&self, n: usize) -> String {
        let c = &self.dmac.ch[n];
        format!("csr={:02X} ocr={:02X} scr={:02X} dcr={:02X} mtc={:04X} mar={:06X} dar={:06X} btc={:04X} bar={:06X}", c.csr, c.ocr, c.scr, c.dcr, c.mtc, c.mar, c.dar, c.btc, c.bar)
    }

    fn dma_start(&mut self, n: usize) {
        if self.trace {
            let c = &self.dmac.ch[n];
            let s = format!("DMA{} start ocr={:02X} scr={:02X} dcr={:02X} mtc={:04X} mar={:06X} dar={:06X} btc={:04X} bar={:06X}", n, c.ocr, c.scr, c.dcr, c.mtc, c.mar, c.dar, c.btc, c.bar);
            if n != 3 { self.fdc.log.push(s); }
        }
        let chain = self.dmac.ch[n].ocr & 0x0C;
        let ok = match chain {
            0x08 => {
                if self.dmac.ch[n].btc == 0 {
                    self.dmac.ch[n].error(0x0F);
                    false
                } else {
                    self.dma_load_array(n)
                }
            }
            0x0C => {
                if self.dmac.ch[n].bar == 0 {
                    self.dmac.ch[n].error(0x0F);
                    false
                } else {
                    self.dma_load_link(n)
                }
            }
            _ => {
                if self.dmac.ch[n].mtc == 0 {
                    self.dmac.ch[n].error(0x0D);
                    false
                } else {
                    true
                }
            }
        };
        if ok {
            self.dmac.ch[n].csr |= CSR_ACT;
            match n {
                0 => self.service_fdc(),
                3 => {}
                _ => {
                    let reqg = self.dmac.ch[n].ocr & 3;
                    if n == 2 && reqg == 3 {
                        // 最初の 1 回だけは要求を待たずに転送する（Inside X68000 p.49）。
                        // 内蔵機器につながるチャンネルは REQG = 10 で使うので、拡張用のチャンネル 2 だけにする。
                        self.dma_step(n);
                    }
                    if reqg == 0 {
                        // 限定速度のオートリクエスト。DMAC はバスの一部しか使わず、転送のあいだも MPU は動くので、少しずつ進める。
                        // 自作 OS の PeCLS は、始めた直後に CSR の ACT が 1 かどうかで、実機かエミュレータかを見分けている。
                        // A-JAX は、輪にしたリンク配列で回しっぱなしにして、8255 のポート C（ADPCM のパン）へ書き続け、
                        // ADPCM の音量を作る。
                        self.dma_bg_arm();
                    } else if reqg == 1 {
                        // 最大速度のオートリクエスト。バスを離さないので、まとめて転送する。
                        let mut guard = 0u32;
                        while self.dmac.ch[n].active() && guard < 0x200_0000 {
                            if !self.dma_step(n) {
                                break;
                            }
                            guard += 1;
                        }
                    } else if n == 1 {
                        self.service_scsi_dma();
                        self.service_sasi_dma();
                    }
                }
            }
        }
        self.dmac.update_irq();
    }

    /// VRAM・I/O・ROM を 1 回読み書きするときに足す時間
    #[inline]
    fn access_extra_ps(&self, a: u32, read: bool) -> u64 {
        match a {
            0xF00000.. => self.rom_extra_ps,
            0xE00000..=0xE7FFFF if read => self.tvram_read_extra_ps,
            0xC00000..=0xE7FFFF => self.vram_extra_ps,
            _ => self.io_extra_ps,
        }
    }

    /// スプライトのレジスタと PCG・テキストエリアを読み書きするときの待ち時間を足す。表示の回路と時間を分け合って
    /// いるので、表示中（$EB0808 のビット 9 が 1）は長い。最悪で、レジスタが 1.8 QD、PCG が 2.8 QD
    /// （Technical Data Book p.51・54。1 QD は 31kHz で 320ns、15kHz で 800ns）。平均は、X68030 での実測
    /// （「X68030 Inside/Out」p.135。スプライトは 17〜20 ウェイトで、VRAM は 9）にも合う値にした。
    /// $EB0800〜の BG のレジスタは二段になっていて、ほとんど待たない。
    #[cold]
    fn sprite_wait(&mut self, a: u32) {
        let pcg = match a & 0xFFFF {
            0..=0x3FF => false,
            0x8000.. => true,
            _ => return,
        };
        let ps = match (self.video.sprite_busy(), pcg) {
            (true, false) => 400_000,
            (true, true) => 465_000,
            (false, false) => 275_000,
            (false, true) => 215_000,
        };
        let ps = if self.video.sprite_busy() && !self.video.hf31 { ps * 5 / 2 } else { ps };
        self.extra_ps += ps;
        self.sprite_ps += ps;
    }

    /// 1 オペランド分転送する。転送できなければ false。
    fn dma_step(&mut self, n: usize) -> bool {
        // Xellent30 のローカル SRAM は 68030 だけにつながっていて、DMAC からは見えない
        // （電脳倶楽部 86 号「短期集中 Xellent30」、95 号 loadhigh.doc）。転送のあいだは外しておく。
        let xel = self.accel.xel_base;
        let extra = self.extra_ps;
        self.sprite_ps = 0;
        if xel != !0 {
            self.accel.xel_base = !0;
            self.update_fast();
        }
        let r = self.dma_step_inner(n);
        if xel != !0 {
            self.accel.xel_base = xel;
            self.update_fast();
        }
        // 転送のあいだ MPU はバスを明け渡すので、その分時間が進む。
        // （MPU から I/O をアクセスしたときの待ち時間は、DMAC の転送にはかからないので捨てる）
        // ただし、スプライトの待ち時間は相手の側の都合なので、DMAC にもかかる。
        // 中では 1 バイトずつ動かしているが、16 ビットのポートなら 2 バイトで 1 回のアクセスになる。
        let c = &self.dmac.ch[n];
        let word = c.dcr & 8 != 0 && (c.ocr >> 4) & 3 != 0;
        self.extra_ps = extra + if word { self.sprite_ps / 2 } else { self.sprite_ps };
        if r {
            let long = (self.dmac.ch[n].ocr >> 4) & 3 == 2;
            self.extra_ps += DMA_PS * if long { 2 } else { 1 };
        }
        r
    }

    fn dma_step_inner(&mut self, n: usize) -> bool {
        let (ocr, scr, dcr, mar, dar) = {
            let c = &self.dmac.ch[n];
            (c.ocr, c.scr, c.dcr, c.mar, c.dar)
        };
        let size: u32 = match (ocr >> 4) & 3 {
            1 => 2,
            2 => 4,
            _ => 1,
        };

        let to_mem = ocr & 0x80 != 0;
        let dev_step: u32 = if dcr & 0x08 != 0 { 1 } else { 2 };
        let now = self.now;
        for i in 0..size {
            let ma = mar.wrapping_add(i) & 0xFFFFFF;
            let da = dar.wrapping_add(i * dev_step) & 0xFFFFFF;
            let r: Result<(), (BusError, u8)> = (|| {
                if to_mem {
                    let b = match n {
                        0 => self.fdc.dma_read(now),
                        _ => self.read8(da).map_err(|e| (e, 0x0A))?,
                    };
                    self.write8(ma, b).map_err(|e| (e, 0x09))?;
                } else {
                    let b = self.read8(ma).map_err(|e| (e, 0x09))?;
                    match n {
                        0 => self.fdc.dma_write(b, now),
                        3 => self.adpcm.write_data(b),
                        _ => self.write8(da, b).map_err(|e| (e, 0x0A))?,
                    }
                }
                Ok(())
            })();
            if let Err((_, code)) = r {
                self.dmac.ch[n].error(code);
                self.dmac.update_irq();
                return false;
            }
        }
        let c = &mut self.dmac.ch[n];
        match (scr >> 2) & 3 {
            1 => c.mar = c.mar.wrapping_add(size),
            2 => c.mar = c.mar.wrapping_sub(size),
            _ => {}
        }
        match scr & 3 {
            1 => c.dar = c.dar.wrapping_add(size * dev_step),
            2 => c.dar = c.dar.wrapping_sub(size * dev_step),
            _ => {}
        }
        c.mtc = c.mtc.wrapping_sub(1);
        if c.mtc == 0 {
            let chain = c.ocr & 0x0C;
            let mut done = false;
            match chain {
                0x08 => {
                    if c.btc == 0 {
                        done = true;
                    } else if !self.dma_load_array(n) {
                        self.dmac.update_irq();
                        return false;
                    }
                }
                0x0C => {
                    if c.bar == 0 {
                        done = true;
                    } else if !self.dma_load_link(n) {
                        self.dmac.update_irq();
                        return false;
                    }
                }
                _ => {
                    if c.ccr & CCR_CNT != 0 {
                        c.mar = c.bar;
                        c.mtc = c.btc;
                        c.mfc = c.bfc;
                        c.ccr &= !CCR_CNT;
                        c.csr |= CSR_BTC;
                        if !Self::dma_count_ok(c) {
                            self.dmac.update_irq();
                            return false;
                        }
                    } else {
                        done = true;
                    }
                }
            }
            if done {
                let c = &mut self.dmac.ch[n];
                c.csr &= !CSR_ACT;
                c.csr |= CSR_COC;
                if n == 0 {
                    self.fdc.terminal_count();
                }
            }
            self.dmac.update_irq();
        }
        if n == 0 {
            self.fdc.check_tc(now);
        }
        true
    }

    // ---- I/O ----

    fn sysport_read(&mut self, a: u32) -> u8 {
        match a & 0xF {
            0x1 => 0xF0 | self.video.contrast(),
            0x3 => 0xF0 | self.sysport[1],
            0x5 => self.sysport[2],
            0x7 => 0xF0 | 0x08 | (self.sysport[3] & 0x06),
            0xB => {
                // 機種（上位 4 ビット）とクロック（下位 4 ビット）。初代にはこのレジスタが無い。
                let mhz = self.cfg.clock_hz / 1_000_000;
                let clock = if mhz >= 20 {
                    0x0C
                } else if mhz >= 13 {
                    0x0E
                } else {
                    0x0F
                };
                match self.cfg.model {
                    Model::X68000 => 0xFF,
                    Model::Xvi | Model::Compact => 0xF0 | clock.max(0x0E),
                    Model::X68030 => 0xD0 | clock,
                }
            }
            0xD => self.sysport[6],
            0xF => self.sysport[7],
            _ => 0xFF,
        }
    }

    fn sysport_write(&mut self, a: u32, v: u8) {
        match a & 0xF {
            0x1 => self.video.set_contrast(v & 15),
            0x3 => self.sysport[1] = v & 0x0B,
            0x5 => self.sysport[2] = v & 0x1F,
            0x7 => {
                self.sysport[3] = v & 0x0E;
                let hrl = v & 2 != 0;
                if hrl != self.video.hrl {
                    self.video.hrl = hrl;
                    self.video.update_timing();
                }
            }
            0x9 if self.cfg.model.is_030() => {
                // X68030 のアクセスウェイト（上位 4 ビットは ROM、下位 4 ビットはメインメモリ）
                self.sysport[4] = v;
                self.update_speed();
            }
            0xD => {
                self.sysport[6] = v;
                self.sram_we = v == 0x31;
            }
            0xF => {
                self.sysport[7] = v & 15;
                // $00 → $0F → $0F と書くと電源が切れる
                self.power_seq = match (self.power_seq, v) {
                    (_, 0x00) => 1,
                    (1, 0x0F) => 2,
                    (2, 0x0F) => {
                        self.power_off = true;
                        0
                    }
                    _ => 0,
                };
            }
            _ => {}
        }
    }

    fn io_read(&mut self, a: u32) -> Result<u8, BusError> {
        self.flush_ticks();
        Ok(match (a >> 13) & 0x1F {
            0 => self.video.crtc_read(a),
            1 => self.video.vc_read(a),
            2 => {
                let mut v = self.dmac.read(a);
                if self.mercury.enabled && a == 0xE84080 {
                    // チャンネル 2 の PCL 端子には Mercury-Unit の左右クロックがつながっている（CSR のビット 0 で読める）
                    v = (v & !1) | self.mercury.pcl(self.now) as u8;
                }
                v
            }
            3 => return Err(BusError),
            4 => {
                let mut v = self.mfp.read(a);
                if a & 0x3F == 1 {
                    // GPIP の読み出しは、命令の終わり近くのバスサイクルで行われる。命令の実行中に V-DISP が
                    // 切り替わるなら、切り替わったあとの値が読める（割り込みは、その命令が終わってから入る）。
                    // アルゴスの戦士は、垂直帰線の割り込み処理が帰線期間より長いのに、主プログラムが
                    // 「V-DISP が 0 になるまで待つ」ので、これがないと待ちが終わらない。
                    let ahead = 16 * self.cycle_ps / 1000;
                    if self.line_phase == 0 && self.ev_line <= self.now + ahead {
                        let mut r = self.video.raster + 1;
                        if r >= self.video.vtotal {
                            r = 0;
                        }
                        if self.video.in_vdisp_at(r) {
                            v |= 1 << GPIP_VDISP;
                        } else {
                            v &= !(1 << GPIP_VDISP);
                        }
                    }
                }
                v
            }
            5 => {
                let now = self.now;
                self.rtc.read(a, now)
            }
            6 => 0xFF,
            7 => self.sysport_read(a),
            8 => {
                if a & 3 == 3 {
                    self.opm.read_status() | if self.now < self.opm_busy_until && self.now + OPM_BUSY_NS >= self.opm_busy_until + OPM_BUSY_DELAY_NS { 0x80 } else { 0 }
                } else {
                    0xFF
                }
            }
            9 => {
                if a & 3 == 1 {
                    self.adpcm.read_status()
                } else if a & 3 == 3 {
                    self.adpcm.read_data()
                } else {
                    0xFF
                }
            }
            10 => match a & 7 {
                1 => self.fdc.read_status(),
                3 => {
                    let now = self.now;
                    self.fdc.read_data(now)
                }
                5 => {
                    let v = self.fdc.read_drive_status();
                    if self.trace { self.fdc.log.push(format!("R $E94005 -> {:02X}", v)); }
                    v
                }
                7 => {
                    let v = self.fdc.read_drive_select();
                    if self.trace { self.fdc.log.push(format!("R $E94007 -> {:02X}", v)); }
                    v
                }
                _ => 0xFF,
            },
            11 => {
                let r = a & 0x1FFF;
                if (0x20..0x40).contains(&r) && self.spc_in.present {
                    if a & 1 != 0 {
                        let now = self.now;
                        let v = self.spc_in.read((r - 0x20) >> 1, now);
                        self.sync_scsi_event();
                        v
                    } else {
                        0xFF
                    }
                } else if r < 0x20 {
                    // SASI。ドライブがつながっていなければ、だれも応えない。
                    if a & 1 == 0 {
                        0xFF
                    } else if self.sasi_on() {
                        let now = self.now;
                        self.sasi.read(a, now)
                    } else {
                        0x00
                    }
                } else {
                    0xFF
                }
            }
            12 => self.scc.read(a),
            13 => match a & 7 {
                1 => self.joy[0] & self.pads[0].read(self.now),
                3 => self.joy[1] & self.pads[1].read(self.now),
                5 => self.ppi_c,
                _ => 0xFF,
            },
            14 => match a & 0xF {
                1 => {
                    let mut v = self.ioc_en & 0x0F;
                    if self.fdc.irq {
                        v |= 0x80;
                    }
                    if self.fdd_int {
                        v |= 0x40;
                    }
                    if self.sasi.irq {
                        v |= 0x10;
                    }
                    v
                }
                _ => 0xFF,
            },
            15 => {
                if self.fpu_board && a & 0x1FFF < 0x20 {
                    self.fpu.read(a)
                } else if a & 0x1000 != 0 && self.hostfs.enabled() {
                    // $E9F000〜: ホストのフォルダを見せる装置
                    self.hostfs.io_read(a)
                } else {
                    return Err(BusError);
                }
            }
            16 => {
                if !self.spc_ex.present {
                    return Err(BusError);
                }
                let r = a & 0x1FFF;
                if r < 0x20 {
                    if a & 1 != 0 {
                        let now = self.now;
                        let v = self.spc_ex.read(r >> 1, now);
                        self.sync_scsi_event();
                        v
                    } else {
                        0xFF
                    }
                } else {
                    // ROM ファイルの先頭が $EA0020 に当たる
                    self.roms.scsi_ex.as_ref().and_then(|rom| rom.get((r - 0x20) as usize).copied()).unwrap_or(0xFF)
                }
            }
            23 => {
                if self.midi.enabled && (0xEAFA00..0xEAFA10).contains(&a) {
                    self.midi.read(a)
                } else {
                    return Err(BusError);
                }
            }
            17..=22 => return Err(BusError),
            _ => self.video.sprite_read(a),
        })
    }

    fn sync_scsi_event(&mut self) {
        let e = self.spc_in.event_at.min(self.spc_ex.event_at);
        if e < self.next_event {
            self.next_event = e;
        }
    }

    fn io_write(&mut self, a: u32, v: u8) -> Result<(), BusError> {
        self.flush_ticks();
        match (a >> 13) & 0x1F {
            0 => {
                self.video.crtc_write(a, v);
                // ラスタ割り込みの行（R9）を書き換えると、割り込みの信号もその場で変わる。
                // 割り込みの中で次の行を指定して 1 行ごとに割り込ませるソフトでは、ここで信号がいったん戻らないと
                // 次の行の割り込みが起きない（スーパーハングオンの道路）。ワードの下位バイトが書かれたときに見直す。
                if a & 0x7FF < 0x400 && a & 0x3F == 0x13 {
                    let cirq = self.video.raster_irq();
                    self.mfp.set_gpip(GPIP_CIRQ, !cirq);
                }
            }
            1 => {
                let x = if a & 0x1C00 != 0 { self.beam_x() } else { None };
                self.video.vc_write_at(a, v, x);
            }
            2 => {
                let (n, ev) = self.dmac.write(a, v);
                match ev {
                    CcrEvent::Start => self.dma_start(n),
                    CcrEvent::Abort => {
                        if n == 0 {
                            let now = self.now;
                            self.fdc.terminal_count();
                            self.fdc.check_tc(now);
                        }
                    }
                    CcrEvent::None => {}
                }
            }
            3 => {
                // スーパーバイザ領域の設定（書き込み専用）
                if a & 1 != 0 {
                    self.sv.low = v;
                }
            }
            4 => self.mfp.write(a, v),
            5 => {
                let now = self.now;
                self.rtc.write(a, v, now)
            }
            6 => {}
            7 => self.sysport_write(a, v),
            8 => match a & 3 {
                1 => self.opm.write_addr(v),
                3 => {
                    // 書き込みの時点までの音を先に作っておく（ラスタの途中で音量を書き換えて PCM を鳴らす曲のため）
                    self.generate_audio();
                    // ここまでの時間を先に進めてから書く（タイマーのあふれと、印を消す書き込みの順を実機と同じにする）
                    self.flush_ticks();
                    self.opm.write_data(v);
                    // 割り込みの線の変化はすぐ MFP に伝える。時間を進めるときにまとめて見ると、印を消した直後に次のあふれが来たとき
                    // 「下がったまま」に見えて、立ち下がり（次の割り込み）を取りこぼす
                    if self.opm.irq != self.opm_irq {
                        self.opm_irq = self.opm.irq;
                        self.mfp.set_gpip(GPIP_FMIRQ, !self.opm_irq);
                    }
                    self.opm_busy_until = self.now + OPM_BUSY_NS;
                    self.update_adpcm_ctrl();
                }
                _ => {}
            },
            9 => match a & 3 {
                1 => {
                    let now = self.now;
                    self.update_adpcm_ctrl();
                    self.adpcm.write_command(v, now);
                    let jump = self.adpcm.take_jump();
                    if jump != 0 {
                        self.adpcm_steps.push_back(AdpcmStep { at: now, prev: jump, out: self.adpcm.out, jump });
                    }
                    if self.adpcm.event_at < self.next_event {
                        self.next_event = self.adpcm.event_at;
                    }
                }
                3 => self.adpcm.write_data(v),
                _ => {}
            },
            10 => {
                let now = self.now;
                match a & 7 {
                    1 => self.fdc.write_aux(v),
                    3 => {
                        self.fdc.write_data(v, now);
                        if self.fdc.event_at < self.next_event {
                            self.next_event = self.fdc.event_at;
                        }
                    }
                    5 => {
                        if self.trace { self.fdc.log.push(format!("W $E94005 <- {:02X}", v)); }
                        self.fdc.write_drive_ctrl(v)
                    }
                    7 => {
                        if self.trace { self.fdc.log.push(format!("W $E94007 <- {:02X}", v)); }
                        self.fdc.write_drive_select(v)
                    }
                    _ => {}
                }
            }
            11 => {
                let r = a & 0x1FFF;
                if (0x20..0x40).contains(&r) && self.spc_in.present && a & 1 != 0 {
                    let now = self.now;
                    self.spc_in.write((r - 0x20) >> 1, v, now);
                    self.sync_scsi_event();
                    self.service_scsi_dma();
                } else if r < 0x20 && a & 1 != 0 && self.sasi_on() {
                    let now = self.now;
                    self.sasi.write(a, v, now);
                    // データ転送フェーズに入ったら、待っている DMA を進める
                    self.service_sasi_dma();
                }
            }
            12 => self.scc.write(a, v),
            13 => {
                self.pan_account();
                match a & 7 {
                    5 => self.ppi_c = v,
                    7 => {
                        if v & 0x80 != 0 {
                            // モード設定。ポート C の出力はすべて 0 になる（Inside X68000 p.259）
                            self.ppi_c = 0;
                        } else {
                            let bit = 1u8 << ((v >> 1) & 7);
                            if v & 1 != 0 {
                                self.ppi_c |= bit;
                            } else {
                                self.ppi_c &= !bit;
                            }
                        }
                    }
                    _ => {}
                }
                self.update_adpcm_ctrl();
                // ジョイスティックのピン 8（ポート 1 は bit4、ポート 2 は bit5）
                let now = self.now;
                self.pads[0].set_pin8(self.ppi_c & 0x10 != 0, now);
                self.pads[1].set_pin8(self.ppi_c & 0x20 != 0, now);
            }
            14 => match a & 0xF {
                1 => self.ioc_en = v & 0x0F,
                3 => self.ioc_vec = v & 0xFC,
                _ => {}
            },
            15 => {
                if self.fpu_board && a & 0x1FFF < 0x20 {
                    self.fpu.write(a, v);
                } else if a & 0x1000 != 0 && self.hostfs.enabled() {
                    self.hostfs.io_write(a, v);
                } else {
                    return Err(BusError);
                }
            }
            16 => {
                if !self.spc_ex.present {
                    return Err(BusError);
                }
                let r = a & 0x1FFF;
                if r < 0x20 && a & 1 != 0 {
                    let now = self.now;
                    self.spc_ex.write(r >> 1, v, now);
                    self.sync_scsi_event();
                }
            }
            23 => {
                if self.midi.enabled && (0xEAFA00..0xEAFA10).contains(&a) {
                    self.midi.write(a, v);
                } else if (0xEAFF81..=0xEAFF89).contains(&a) && a & 1 != 0 {
                    // 2MB より上のスーパーバイザ領域の設定（256KB ごとに 1 ビット）。書き込み専用で、読むと
                    // バスエラー（電脳倶楽部 110 号 ASMDAT06、116 号 scd060.doc）。
                    self.sv.hi[((a - 0xEAFF81) >> 1) as usize] = v;
                } else {
                    return Err(BusError);
                }
            }
            17..=22 => return Err(BusError),
            _ => self.video.sprite_write(a, v),
        }
        Ok(())
    }

    #[inline]
    fn rom_read(&self, a: u32) -> u8 {
        if a >= 0xFE0000 {
            self.roms.ipl[(a - 0xFE0000) as usize]
        } else if a >= 0xFC0000 {
            if self.cfg.model.has_internal_scsi() {
                match &self.roms.scsi_in {
                    Some(rom) => rom.get((a - 0xFC0000) as usize).copied().unwrap_or(0xFF),
                    None => 0xFF,
                }
            } else {
                self.roms.ipl[(a & 0x1FFFF) as usize]
            }
        } else {
            self.roms.cg[(a - 0xF00000) as usize]
        }
    }

    /// $EDxxxx に SRAM があるか。標準の 16KB なら $ED4000 から先には何もなく、読み書きするとバスエラーになる
    /// （SRAM の ROM 起動アドレスを $ED4000 にして「ROM から起動しない」ようにする使い方がある）
    #[inline]
    fn sram_hit(&self, a: u32) -> bool {
        ((a & 0xFFFF) as usize) < self.sram.len()
    }

    #[inline]
    fn sram_read(&self, a: u32) -> u8 {
        let o = (a & 0xFFFF) as usize;
        // メモリサイズは、実際に積んでいる量をいつも見せる
        if (8..12).contains(&o) {
            let size = (self.cfg.ram_mb as u32) << 20;
            return (size >> (8 * (11 - o))) as u8;
        }
        // SCSI があるとき、ROM 起動アドレスが SCSI ROM の入口を指していなければ指させる。
        // （実機では SWITCH.X で設定する項目。フロッピーが無ければ SCSI から起動する）
        if (12..16).contains(&o) {
            let base = if self.spc_in.present {
                0x00FC_0000u32
            } else if self.spc_ex.present {
                0x00EA_0020
            } else {
                // SCSI が無いのに、SRAM が SCSI ROM の入口を指したままになっていることがある
                // （SCSI つきの機種で初期化した SRAM を、SCSI なしの構成で使ったとき）。
                // そのまま飛ぶとバスエラーになるので、ROM 起動なしになる値を返す。IPL ROM の既定値の $BFFFFC は、
                // メモリが 12MB だと読めてしまって暴走するので、必ずバスエラーになる番地にする。
                let cur = u32::from_be_bytes([self.sram[12], self.sram[13], self.sram[14], self.sram[15]]);
                if (0x00FC_0000..0x00FC_0020).contains(&cur) || (0x00EA_0020..0x00EA_0040).contains(&cur) {
                    return (0x00EE_0000u32 >> (8 * (15 - o))) as u8;
                }
                return self.sram[o];
            };
            let cur = u32::from_be_bytes([self.sram[12], self.sram[13], self.sram[14], self.sram[15]]);
            let v = if cur >= base && cur < base + 0x20 && cur & 3 == 0 { cur } else { base };
            return (v >> (8 * (15 - o))) as u8;
        }
        self.sram[o]
    }
}

/// ホストのフォルダを見せる装置から、本体のメモリを読み書きする
impl crate::hostfs::Mem for X68k {
    fn r8(&mut self, a: u32) -> u8 {
        Bus::read8(self, a & 0x00FF_FFFF).unwrap_or(0xFF)
    }
    fn w8(&mut self, a: u32, v: u8) {
        let _ = Bus::write8(self, a & 0x00FF_FFFF, v);
    }
    fn read_bytes(&mut self, a: u32, buf: &mut [u8]) {
        let a = (a & 0x00FF_FFFF) as usize;
        if a + buf.len() <= self.ram.len() {
            buf.copy_from_slice(&self.ram[a..a + buf.len()]);
        } else {
            for (i, b) in buf.iter_mut().enumerate() {
                *b = self.r8((a + i) as u32);
            }
        }
    }
    fn write_bytes(&mut self, a: u32, buf: &[u8]) {
        let a = (a & 0x00FF_FFFF) as usize;
        if a + buf.len() <= self.ram.len() {
            let mut p = a;
            while p < a + buf.len() {
                self.touch_ram(p);
                p = (p | 0xFFF) + 1;
            }
            self.ram[a..a + buf.len()].copy_from_slice(buf);
        } else {
            for (i, b) in buf.iter().enumerate() {
                self.w8((a + i) as u32, *b);
            }
        }
    }
}

/// メインメモリと 060turbo のローカルメモリ以外へのアクセス（[`Bus`] の実装から呼ぶ）。
/// `wait` が true なら、VRAM・I/O・ROM へのアクセスにかかる時間を足す（ワードをバイト 2 回に分けるときは最初だけ）。
impl X68k {
    #[inline(never)]
    fn read8_slow(&mut self, addr: u32, wait: bool) -> Result<u8, BusError> {
        if addr > 0xFFFFFF {
            if let Some(r) = self.hi_index(addr) {
                return r.map(|o| self.accel.himem[o]);
            }
        }
        let a = addr & 0xFFFFFF;
        if a & 0xFC0000 == self.accel.xel_base {
            return Ok(self.accel.xel_ram[(a & 0x3FFFF) as usize]);
        }
        if (a as usize) < self.ram.len() {
            if self.boot_overlay && a < 8 {
                return Ok(self.roms.ipl[0x10000 + a as usize]);
            }
            return Ok(self.ram[a as usize]);
        }
        if wait && a >= 0xC00000 {
            self.extra_ps += self.access_extra_ps(a, true);
            if a & 0xFF0000 == 0xEB0000 {
                self.sprite_wait(a);
            }
        }
        match a >> 16 {
            0x00..=0xBF => Err(BusError),
            0xC0..=0xDF => {
                let w = self.video.gvram_read16(a & !1);
                Ok(if a & 1 == 0 { (w >> 8) as u8 } else { w as u8 })
            }
            0xE0..=0xE7 => Ok(self.video.tvram_read(a)),
            0xE8..=0xEB => self.io_read(a),
            0xEC => {
                if self.xel_port_hit(a) {
                    Ok(self.accel.xel_port)
                } else if self.net.hit(a) {
                    Ok(self.net.read(a))
                } else if self.mercury.hit(a) {
                    Ok(self.mercury.read(a, self.now))
                } else {
                    Err(BusError)
                }
            }
            0xED if self.sram_hit(a) => Ok(self.sram_read(a)),
            0xEF if self.polyphon.hit(a) => {
                self.flush_ticks();
                self.polyphon.read8(a)
            }
            0xED..=0xEF => Err(BusError),
            _ => Ok(self.rom_read(a)),
        }
    }

    #[inline(never)]
    fn read16_slow(&mut self, addr: u32, wait: bool) -> Result<u16, BusError> {
        if addr > 0xFFFFFF {
            if let Some(r) = self.hi_index(addr & !1) {
                return r.map(|o| ((self.accel.himem[o] as u16) << 8) | self.accel.himem[o + 1] as u16);
            }
        }
        let a = addr & 0xFFFFFE;
        if a & 0xFC0000 == self.accel.xel_base {
            let i = (a & 0x3FFFF) as usize;
            return Ok(((self.accel.xel_ram[i] as u16) << 8) | self.accel.xel_ram[i + 1] as u16);
        }
        if (a as usize) < self.ram.len() {
            if self.boot_overlay && a < 8 {
                let i = 0x10000 + a as usize;
                return Ok(((self.roms.ipl[i] as u16) << 8) | self.roms.ipl[i + 1] as u16);
            }
            let i = a as usize;
            return Ok(((self.ram[i] as u16) << 8) | self.ram[i + 1] as u16);
        }
        if wait && a >= 0xC00000 {
            self.extra_ps += self.access_extra_ps(a, true);
            if a & 0xFF0000 == 0xEB0000 {
                self.sprite_wait(a);
            }
        }
        match a >> 16 {
            0x00..=0xBF => Err(BusError),
            0xC0..=0xDF => Ok(self.video.gvram_read16(a)),
            0xE0..=0xE7 => Ok(((self.video.tvram_read(a) as u16) << 8) | self.video.tvram_read(a + 1) as u16),
            0xE8..=0xEB => {
                let h = self.io_read(a)?;
                let l = self.io_read(a + 1)?;
                Ok(((h as u16) << 8) | l as u16)
            }
            0xEC => {
                if self.xel_port_hit(a) {
                    Ok(self.accel.xel_port as u16)
                } else if self.net.hit(a) {
                    // 偶数番地のバイトが先（データポートのワードは、この順でバイト列になる）
                    let h = self.net.read(a);
                    let l = self.net.read(a + 1);
                    Ok(((h as u16) << 8) | l as u16)
                } else if self.mercury.hit(a) {
                    let h = self.mercury.read(a, self.now);
                    let l = self.mercury.read(a + 1, self.now);
                    Ok(((h as u16) << 8) | l as u16)
                } else {
                    Err(BusError)
                }
            }
            0xED if self.sram_hit(a) => Ok(((self.sram_read(a) as u16) << 8) | self.sram_read(a + 1) as u16),
            0xEF if self.polyphon.hit(a) => {
                self.flush_ticks();
                self.polyphon.read16(a)
            }
            0xED..=0xEF => Err(BusError),
            _ => Ok(((self.rom_read(a) as u16) << 8) | self.rom_read(a + 1) as u16),
        }
    }

    #[inline(never)]
    fn write8_slow(&mut self, addr: u32, val: u8, wait: bool) -> Result<(), BusError> {
        if addr > 0xFFFFFF {
            if let Some(r) = self.hi_index(addr) {
                return r.map(|o| {
                    self.touch_hi(o);
                    self.accel.himem[o] = val;
                });
            }
        }
        let a = addr & 0xFFFFFF;
        if a & 0xFC0000 == self.accel.xel_base {
            self.touch_xel((a & 0x3FFFF) as usize);
            self.accel.xel_ram[(a & 0x3FFFF) as usize] = val;
            return Ok(());
        }
        if (a as usize) < self.ram.len() {
            self.touch_ram(a as usize);
            self.ram[a as usize] = val;
            return Ok(());
        }
        if wait && a >= 0xC00000 {
            self.extra_ps += self.access_extra_ps(a, false);
            if a & 0xFF0000 == 0xEB0000 {
                self.sprite_wait(a);
            }
        }
        match a >> 16 {
            0x00..=0xBF => Err(BusError),
            0xC0..=0xDF => {
                if a & 1 == 0 {
                    self.video.gvram_write16(a, (val as u16) << 8, true, false);
                } else {
                    self.video.gvram_write16(a & !1, val as u16, false, true);
                }
                Ok(())
            }
            0xE0..=0xE7 => {
                self.video.tvram_write(a, val);
                Ok(())
            }
            0xE8..=0xEB => self.io_write(a, val),
            0xEC => {
                if self.xel_port_hit(a) {
                    self.xel_write(val);
                    Ok(())
                } else if self.net.hit(a) {
                    // 送信にかかる時間を、命令を受けた時点から数える
                    self.flush_ticks();
                    self.net.write(a, val);
                    Ok(())
                } else if self.mercury.hit(a) {
                    self.mercury.write(a, val);
                    Ok(())
                } else {
                    Err(BusError)
                }
            }
            0xED if self.sram_hit(a) => {
                let o = (a & 0xFFFF) as usize;
                if self.sram_we && self.sram[o] != val {
                    self.sram[o] = val;
                    self.sram_dirty = true;
                    // IPL が SRAM を初期化し直しても、SCSI につないだ SASI のディスクの設定は残す
                    if o == 0x5A || (0x6F..=0x71).contains(&o) {
                        self.sync_sasi_flags();
                    }
                }
                Ok(())
            }
            0xEF if self.polyphon.hit(a) => {
                self.flush_ticks();
                self.polyphon.write8(a, val)
            }
            0xED..=0xEF => Err(BusError),
            _ => Ok(()),
        }
    }

    #[inline(never)]
    fn write16_slow(&mut self, addr: u32, val: u16, wait: bool) -> Result<(), BusError> {
        if addr > 0xFFFFFF {
            if let Some(r) = self.hi_index(addr & !1) {
                return r.map(|o| {
                    self.touch_hi(o);
                    self.accel.himem[o] = (val >> 8) as u8;
                    self.accel.himem[o + 1] = val as u8;
                });
            }
        }
        let a = addr & 0xFFFFFE;
        if a & 0xFC0000 == self.accel.xel_base {
            let i = (a & 0x3FFFF) as usize;
            self.touch_xel(i);
            self.accel.xel_ram[i] = (val >> 8) as u8;
            self.accel.xel_ram[i + 1] = val as u8;
            return Ok(());
        }
        if (a as usize) < self.ram.len() {
            let i = a as usize;
            self.touch_ram(i);
            self.ram[i] = (val >> 8) as u8;
            self.ram[i + 1] = val as u8;
            return Ok(());
        }
        if wait && a >= 0xC00000 {
            self.extra_ps += self.access_extra_ps(a, false);
            if a & 0xFF0000 == 0xEB0000 {
                self.sprite_wait(a);
            }
        }
        match a >> 16 {
            0xC0..=0xDF => {
                self.video.gvram_write16(a, val, true, true);
                Ok(())
            }
            0xE0..=0xE7 => {
                self.video.tvram_write(a, (val >> 8) as u8);
                self.video.tvram_write(a + 1, val as u8);
                Ok(())
            }
            0xEC if self.xel_port_hit(a) => {
                self.xel_write(val as u8);
                Ok(())
            }
            0xEF if self.polyphon.hit(a) => {
                self.flush_ticks();
                self.polyphon.write16(a, val)
            }
            _ => {
                self.write8_slow(a, (val >> 8) as u8, false)?;
                self.write8_slow(a + 1, val as u8, false)
            }
        }
    }
}

impl Bus for X68k {
    #[inline]
    fn dbcc_taken(&mut self, own: bool) {
        if !(own && self.loop_10mhz) {
            self.extra_ps += self.dbcc_extra_ps;
        }
    }

    /// ユーザーモードのアクセスを断る番地か。FC2 ピンをカットしてあれば、どこも断らない。
    /// Xellent30 で切るのはボードの 68030 のピンなので、本体の 68000 で動いているあいだは効かない。
    #[inline]
    fn user_denied(&mut self, addr: u32) -> bool {
        if self.fc2_cut && (self.cfg.accel != Accel::Xellent30 || self.accel.cpu030) {
            return false;
        }
        self.sv_area(addr)
    }

    #[inline]
    fn read8(&mut self, addr: u32) -> Result<u8, BusError> {
        if addr.wrapping_sub(self.fast_lo) < self.fast_span {
            return Ok(self.ram[addr as usize]);
        }
        let o = addr.wrapping_sub(HIMEM_BASE) as usize;
        if o < self.accel.himem.len() {
            return Ok(self.accel.himem[o]);
        }
        self.read8_slow(addr, true)
    }

    #[inline]
    fn read16(&mut self, addr: u32) -> Result<u16, BusError> {
        let a = addr & !1;
        if a.wrapping_sub(self.fast_lo) < self.fast_span {
            let b = &self.ram[a as usize..a as usize + 2];
            return Ok(u16::from_be_bytes([b[0], b[1]]));
        }
        let o = a.wrapping_sub(HIMEM_BASE) as usize;
        if o < self.accel.himem.len() {
            let b = &self.accel.himem[o..o + 2];
            return Ok(u16::from_be_bytes([b[0], b[1]]));
        }
        self.read16_slow(addr, true)
    }

    #[inline]
    fn write8(&mut self, addr: u32, val: u8) -> Result<(), BusError> {
        if addr.wrapping_sub(self.fast_lo) < self.fast_span {
            self.touch_ram(addr as usize);
            self.ram[addr as usize] = val;
            return Ok(());
        }
        let o = addr.wrapping_sub(HIMEM_BASE) as usize;
        if o < self.accel.himem.len() {
            self.touch_hi(o);
            self.accel.himem[o] = val;
            return Ok(());
        }
        self.write8_slow(addr, val, true)
    }

    #[inline]
    fn write16(&mut self, addr: u32, val: u16) -> Result<(), BusError> {
        let a = addr & !1;
        if a.wrapping_sub(self.fast_lo) < self.fast_span {
            self.touch_ram(a as usize);
            self.ram[a as usize..a as usize + 2].copy_from_slice(&val.to_be_bytes());
            return Ok(());
        }
        let o = a.wrapping_sub(HIMEM_BASE) as usize;
        if o < self.accel.himem.len() {
            self.touch_hi(o);
            self.accel.himem[o..o + 2].copy_from_slice(&val.to_be_bytes());
            return Ok(());
        }
        self.write16_slow(addr, val, true)
    }

    fn irq_ack(&mut self, level: u8) -> IrqAck {
        match level {
            7 => {
                self.nmi = false;
                IrqAck::Auto
            }
            6 => match self.mfp.ack() {
                Some(v) => IrqAck::Vector(v),
                None => IrqAck::Spurious,
            },
            5 => IrqAck::Vector(self.scc.ack()),
            4 => IrqAck::Vector(if self.midi.irq { self.midi.ack() } else { self.polyphon.ack() }),
            3 => match self.dmac.ack() {
                Some(v) => IrqAck::Vector(v),
                None => IrqAck::Spurious,
            },
            2 => IrqAck::Vector(if self.spc_ex.irq { 0xF6 } else { crate::ne2000::VECTOR }),
            1 => {
                if self.spc_in.irq {
                    IrqAck::Vector(0x6C)
                } else if self.fdc.irq && self.ioc_en & 4 != 0 {
                    IrqAck::Vector(self.ioc_vec)
                } else if self.fdd_int && self.ioc_en & 2 != 0 {
                    self.fdd_int = false;
                    IrqAck::Vector(self.ioc_vec | 1)
                } else if self.sasi.irq && self.ioc_en & 8 != 0 {
                    IrqAck::Vector(self.ioc_vec | 2)
                } else {
                    IrqAck::Spurious
                }
            }
            _ => IrqAck::Spurious,
        }
    }

    fn reset_out(&mut self) {
        self.reset_devices();
    }

    // X68030 のソケットに挿したコプロセッサ（ID 1）

    fn cop_present(&mut self, cpid: u8) -> bool {
        cpid == 1 && self.fpu.enabled && self.cpu_has_cop()
    }

    fn cop_read(&mut self, _cpid: u8, reg: u8, size: u8) -> u32 {
        let mut v = 0u32;
        for i in 0..size {
            v = (v << 8) | self.fpu.read((reg + i) as u32) as u32;
        }
        v
    }

    fn cop_write(&mut self, _cpid: u8, reg: u8, size: u8, val: u32) {
        for i in 0..size {
            let sh = 8 * (size - 1 - i) as u32;
            self.fpu.write((reg + i) as u32, (val >> sh) as u8);
        }
    }
}
