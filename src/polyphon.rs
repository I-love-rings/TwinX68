//! サブ MPU ボード POLYPHON（ネオコンピュータシステム、1993 年）。
//!
//! ボードの上で、もう 1 個の MPU（68000 コアの TMP68303、16MHz）が 2MB のメモリを持って動く。本体とは
//! 双方向の FIFO（ワード単位）でつながっていて、本体がプログラムを送り込んで仕事をさせる
//! （PCM8SB.X は、PCM の合成をボードにやらせて、できあがった ADPCM データを FIFO で受け取る）。
//!
//! 仕様の出どころは、添付ソフト PCM8SB.X v0.75 のソース（本体側の手順とサブ MPU 側のプログラム）と、
//! ボードの ROM の起動プログラム（FIFO から 4096 ワードを 0 番地へ受け取って実行するローダー）の動き。
//! そこに出てこない部分（TMP68303 のタイマ、DMA、シリアル 1、受信）は作っていない。
//!
//! # 本体から見たレジスタ（$EFF800〜。ボードの ID が 0 のとき）
//!
//! ```text
//!  $EFF800〜$EFF83B（ワード）  FIFO。書くとサブ MPU へ、読むとサブ MPU から。どの番地でも同じ
//!  $EFF83D  制御。書き込み: bit7＝0 でサブ MPU をリセット・1 で解除、bit6＝割り込み許可、bit0〜2＝0→1 でサブ MPU の INT0〜INT2
//!           読み出し: bit7＝リセット解除済み、bit6＝割り込み要求なし、bit5＝FIFO に書ける、bit4＝FIFO が半分以上空き、
//!           bit3＝本体→サブの FIFO が空でない、bit2＝サブ→本体の FIFO が満杯でない、bit1＝同じく半分以下、
//!           bit0＝FIFO に読めるデータがある（POLYPHON.MAC の定義どおり、どれも負論理）
//!  $EFF83F  割り込みベクタ。書くと割り込み要求が下りる
//! ```
//!
//! 下位バイトしかつながっていないので、偶数番地のバイトアクセスはバスエラーになる（PCM8SB.X はこれでボードを見分ける）。
//! 割り込みレベルは資料が無く、4 としている。
//!
//! # サブ MPU から見たメモリ
//!
//! ```text
//!  $000000〜$7FFFFF  RAM（2MB の繰り返し）。リセット直後の最初の 8 バイトだけ ROM が見える
//!  $800001・$800003  8 ビット DAC（左・右。$80 が無音）
//!  $A00000           FIFO（ワード）
//!  $C00000〜         ROM（512KB）
//!  $FFFC00〜$FFFFFF  TMP68303 の内蔵 I/O。$FF33 の bit1＝FIFO に読めるデータがある・bit0 を 0→1 で本体へ割り込み、
//!                    $FF35 の bit3＝FIFO に書ける、$FC94 割り込みマスク、$FC96 割り込み要求（0 を書いたビットが下りる）、
//!                    $FC81〜 割り込みレベル、$FC9B ベクタの先頭、$FD89 シリアル 0 の送信データ（MIDI OUT）、
//!                    $FE8D〜$FEA7 DMA コントローラ（チャンネル 1＝FIFO→メモリ、2＝メモリ→FIFO）
//! ```
//!
//! ステートには入れない（読み込んだあとは、いまの状態のまま）。

use m68k::{Bus, BusError, Cpu, IrqAck};
use std::collections::VecDeque;

/// 本体から見える範囲
pub const BASE: u32 = 0xEFF800;
pub const SIZE: u32 = 0x80;
/// 本体への割り込みレベル
pub const IRQ_LEVEL: u8 = 4;

const RAM_SIZE: usize = 2 << 20;
/// FIFO の深さ（ワード）。片方向ごと。
const FIFO_WORDS: usize = 2048;
/// サブ MPU のクロック（Hz）
const CLOCK_HZ: u64 = 16_000_000;
/// MIDI の 1 バイト（31250bps、10 ビット）を送るのにかかるクロック数
const TX_CYCLES: i64 = (CLOCK_HZ / 3125) as i64;

/// 割り込み要求レジスタのビット
const IPR_INT0: u16 = 1 << 0;
const IPR_INT1: u16 = 1 << 1;
const IPR_INT2: u16 = 1 << 2;
const IPR_TX0: u16 = 1 << 4;

/// サブ MPU のバス（メモリと内蔵 I/O、FIFO）
struct Sub {
    rom: Vec<u8>,
    ram: Vec<u8>,
    io: Vec<u8>,
    /// リセット直後、0 番地に ROM が見えている
    overlay: bool,
    /// 本体 → サブ MPU
    m2s: VecDeque<u16>,
    /// サブ MPU → 本体
    s2m: VecDeque<u16>,
    /// 本体への割り込み要求
    pending: bool,
    /// 割り込み要求レジスタ
    ipr: u16,
    /// 送信中のバイトが出終わるまでの残り（クロック）。0 以下なら送信していない。
    tx_left: i64,
    /// DAC の値（左・右）
    dac: [u8; 2],
    /// シリアル 0 から送ったバイト（MIDI OUT）
    midi: Vec<u8>,
    /// DMA の転送完了（CHSR の OPC。ビット 1＝チャンネル 1、ビット 2＝チャンネル 2）
    opc: u8,
    /// 調査用：書き込みがあった内蔵レジスタの番地と最後の値
    seen: std::collections::BTreeMap<u16, u8>,
}

impl Sub {
    fn io_r(&mut self, a: u32) -> u8 {
        let i = (a & 0x3FF) as usize;
        match a & 0xFFFF {
            // ポート 0：本体→サブの FIFO の状態（どれも負論理）。bit1＝空でない、bit2＝半分以下、bit3＝満杯でない
            0xFF33 => {
                (self.io[i] & !0x0E)
                    | if self.m2s.is_empty() { 0 } else { 2 }
                    | if self.m2s.len() <= FIFO_WORDS / 2 { 4 } else { 0 }
                    | if self.m2s.len() < FIFO_WORDS { 8 } else { 0 }
            }
            // ポート 1：サブ→本体の FIFO の状態。bit1＝空でない、bit2＝半分以下、bit3＝満杯でない
            0xFF35 => {
                (self.io[i] & !0x0E)
                    | if self.s2m.is_empty() { 0 } else { 2 }
                    | if self.s2m.len() <= FIFO_WORDS / 2 { 4 } else { 0 }
                    | if self.s2m.len() < FIFO_WORDS { 8 } else { 0 }
            }
            0xFC96 => (self.ipr >> 8) as u8,
            0xFC97 => self.ipr as u8,
            // DMA のステータス（CHSR）。下位バイトのビット 0〜2 が各チャンネルの転送完了（データシートの定義）。
            // 上位バイトにも同じビットを出す：付属ディスクの PGROT.X と PRAMDISK.SYS のサブ側プログラムは
            // `btst #1,$FE8E`・`btst #2,$FE8E` で完了を待つ。データシートではここはチャンネル 0 のエラーコードで、
            // 実機でなぜ 1 に読めるのかは分からない。この 2 つが動くように合わせてある。
            0xFE8E => self.opc & 6,
            0xFE8F => self.opc,
            // シリアル 0 のステータス：送信バッファが空なら bit0
            0xFD87 => {
                if self.tx_left <= 0 {
                    0x05
                } else {
                    0
                }
            }
            _ => self.io[i],
        }
    }

    fn io_w(&mut self, a: u32, v: u8) {
        let i = (a & 0x3FF) as usize;
        self.seen.insert(a as u16, v);
        match a & 0xFFFF {
            0xFF33 => {
                if v & 1 != 0 && self.io[i] & 1 == 0 {
                    self.pending = true;
                }
                self.io[i] = v;
            }
            // 0 を書いたビットの要求が下りる
            0xFC96 => self.ipr &= ((v as u16) << 8) | 0x00FF,
            0xFC97 => self.ipr &= 0xFF00 | v as u16,
            0xFD89 => {
                self.midi.push(v);
                self.tx_left = TX_CYCLES;
            }
            // DMA の転送数（DTCR1・DTCR2）を書くと、そのチャンネルの転送完了が下りる
            0xFE92 | 0xFE93 => {
                self.opc &= !2;
                self.io[i] = v;
            }
            0xFEA2 | 0xFEA3 => {
                self.opc &= !4;
                self.io[i] = v;
            }
            _ => self.io[i] = v,
        }
    }

    /// 割り込みの原因ごとのレベル（$FC81 から 2 バイトおきに並ぶ）
    fn level(&self, src: u32) -> u8 {
        self.io[0x81 + src as usize * 2] & 7
    }

    fn ipl(&self) -> u8 {
        let mask = ((self.io[0x94] as u16) << 8) | self.io[0x95] as u16;
        let active = self.ipr & !mask;
        let mut l = 0;
        if active & IPR_INT0 != 0 {
            l = l.max(self.level(0));
        }
        if active & IPR_INT1 != 0 {
            l = l.max(self.level(1));
        }
        if active & IPR_INT2 != 0 {
            l = l.max(self.level(2));
        }
        if active & IPR_TX0 != 0 {
            l = l.max(self.level(3));
        }
        l
    }

    /// 内蔵 DMA コントローラのチャンネル 1（FIFO → メモリ）・2（メモリ → FIFO）を 1 転送だけ進める。
    /// 転送したら true（そのあいだサブ MPU はバスを明け渡して止まる）。
    ///
    /// TMP68303 のデータシートの定義：OPCR（$FE8D）のビット 1 と CHCR（$FE90・$FEA0）のビット 1 が
    /// 両方 1 で動く。CHCR のビット 2 が向き（1＝デバイス → メモリ）、ビット 6 が 1 ならワード、
    /// ビット 8 が 1 なら番地（MAR）を進める。DTCR はバイト数で、0 になると CHSR の完了ビットが立つ。
    /// 要求（DREQ）は FIFO の空き・残りで、ある限り続けて転送する。
    /// 完了の割り込みは、割り込み要求レジスタのどのビットなのか資料に無いので出さない。
    fn dma_step(&mut self) -> bool {
        if self.io[0x28D] & 2 == 0 {
            return false;
        }
        for (ch, base) in [(1usize, 0x290usize), (2, 0x2A0)] {
            let chcr = ((self.io[base] as u16) << 8) | self.io[base + 1] as u16;
            let count = ((self.io[base + 2] as u32) << 8) | self.io[base + 3] as u32;
            if chcr & 2 == 0 || self.opc & (1 << ch) != 0 || count == 0 {
                continue;
            }
            let to_mem = chcr & 4 != 0;
            // チャンネル 1 の要求は「本体からのデータがある」、チャンネル 2 は「本体への FIFO に空きがある」
            let ready = if to_mem { !self.m2s.is_empty() } else { self.s2m.len() < FIFO_WORDS };
            if !ready {
                continue;
            }
            let word = chcr & 0x40 != 0;
            let mar = ((self.io[base + 5] as usize) << 16) | ((self.io[base + 6] as usize) << 8) | self.io[base + 7] as usize;
            let at = |k: usize| (mar + k) & (RAM_SIZE - 1);
            if to_mem {
                let w = self.m2s.pop_front().unwrap_or(0xFFFF);
                if word {
                    self.ram[at(0)] = (w >> 8) as u8;
                    self.ram[at(1)] = w as u8;
                } else {
                    self.ram[at(0)] = w as u8;
                }
            } else {
                let w = if word { ((self.ram[at(0)] as u16) << 8) | self.ram[at(1)] as u16 } else { self.ram[at(0)] as u16 };
                self.s2m.push_back(w);
            }
            let n = if word { 2 } else { 1 };
            if chcr & 0x100 != 0 {
                let m = mar + n;
                self.io[base + 5] = (m >> 16) as u8;
                self.io[base + 6] = (m >> 8) as u8;
                self.io[base + 7] = m as u8;
            }
            let left = count.saturating_sub(n as u32);
            self.io[base + 2] = (left >> 8) as u8;
            self.io[base + 3] = left as u8;
            if left == 0 {
                self.opc |= 1 << ch;
            }
            return true;
        }
        false
    }
}

impl Bus for Sub {
    fn read8(&mut self, addr: u32) -> Result<u8, BusError> {
        let a = addr & 0xFFFFFF;
        Ok(match a >> 20 {
            0x0..=0x7 => {
                if self.overlay && a < 8 {
                    self.rom[a as usize]
                } else {
                    self.ram[a as usize & (RAM_SIZE - 1)]
                }
            }
            0xC | 0xD => self.rom[a as usize & (self.rom.len() - 1)],
            0xF if a >= 0xFFFC00 => self.io_r(a),
            _ => 0xFF,
        })
    }

    fn read16(&mut self, addr: u32) -> Result<u16, BusError> {
        let a = addr & 0xFFFFFE;
        if a >> 20 == 0xA || a >> 20 == 0xB {
            return Ok(self.m2s.pop_front().unwrap_or(0xFFFF));
        }
        Ok(((self.read8(a)? as u16) << 8) | self.read8(a + 1)? as u16)
    }

    fn write8(&mut self, addr: u32, val: u8) -> Result<(), BusError> {
        let a = addr & 0xFFFFFF;
        match a >> 20 {
            0x0..=0x7 => self.ram[a as usize & (RAM_SIZE - 1)] = val,
            0x8 | 0x9 => match a & 3 {
                1 => self.dac[0] = val,
                3 => self.dac[1] = val,
                _ => {}
            },
            0xF if a >= 0xFFFC00 => self.io_w(a, val),
            _ => {}
        }
        Ok(())
    }

    fn write16(&mut self, addr: u32, val: u16) -> Result<(), BusError> {
        let a = addr & 0xFFFFFE;
        if a >> 20 == 0xA || a >> 20 == 0xB {
            if self.s2m.len() < FIFO_WORDS {
                self.s2m.push_back(val);
            }
            return Ok(());
        }
        self.write8(a, (val >> 8) as u8)?;
        self.write8(a + 1, val as u8)
    }

    fn irq_ack(&mut self, level: u8) -> IrqAck {
        let mask = ((self.io[0x94] as u16) << 8) | self.io[0x95] as u16;
        let active = self.ipr & !mask;
        // ベクタは「先頭（$FC9B の上位 3 ビット）＋原因の番号」。外部割り込み 0〜2 が 0〜2、シリアル 0 の送信が 8。
        let base = self.io[0x9B] & 0xE0;
        if active & IPR_TX0 != 0 && self.level(3) == level {
            self.ipr &= !IPR_TX0;
            IrqAck::Vector(base + 8)
        } else if active & IPR_INT0 != 0 && self.level(0) == level {
            self.ipr &= !IPR_INT0;
            IrqAck::Vector(base)
        } else if active & IPR_INT1 != 0 && self.level(1) == level {
            self.ipr &= !IPR_INT1;
            IrqAck::Vector(base + 1)
        } else if active & IPR_INT2 != 0 && self.level(2) == level {
            self.ipr &= !IPR_INT2;
            IrqAck::Vector(base + 2)
        } else {
            IrqAck::Spurious
        }
    }

    fn reset_out(&mut self) {}
}

pub struct Polyphon {
    pub enabled: bool,
    /// 本体への割り込み（要求があり、許可されている）
    pub irq: bool,
    cpu: Cpu,
    sub: Sub,
    /// 制御レジスタに書いた値
    ctrl: u8,
    vector: u8,
    /// サブ MPU へまだ渡していない時間（1/1000 クロック単位）
    /// サブ MPU へ渡す時間の貯め（1 クロック＝1_000_000）。使いすぎた分は負で持ち越す
    acc: i64,
}

impl Default for Polyphon {
    fn default() -> Self {
        Self::new()
    }
}

impl Polyphon {
    pub fn new() -> Self {
        Polyphon {
            enabled: false,
            irq: false,
            cpu: Cpu::new(),
            sub: Sub {
                rom: Vec::new(),
                ram: Vec::new(),
                io: vec![0; 0x400],
                overlay: false,
                m2s: VecDeque::new(),
                s2m: VecDeque::new(),
                pending: false,
                ipr: 0,
                tx_left: 0,
                dac: [0x80; 2],
                midi: Vec::new(),
                seen: Default::default(),
                opc: 0,
            },
            ctrl: 0,
            vector: 0xFF,
            acc: 0,
        }
    }

    /// ROM（U17 の EPROM、512KB）を渡してボードをつなぐ。バイトが 2 つずつ入れ替わったダンプは直して使う。
    /// 大きさが合わなければつながない。
    pub fn attach(&mut self, rom: &[u8]) -> bool {
        if rom.len() < 0x400 || !rom.len().is_power_of_two() {
            return false;
        }
        let mut rom = rom.to_vec();
        // 先頭はスタックの初期値 $00800000。入れ替わっていると $80 が 2 バイト目ではなく先頭に来る。
        if rom[0] == 0x80 && rom[1] == 0x00 {
            for c in rom.chunks_exact_mut(2) {
                c.swap(0, 1);
            }
        }
        self.sub.rom = rom;
        self.sub.ram = vec![0; RAM_SIZE];
        self.enabled = true;
        self.reset();
        true
    }

    /// 本体のリセット。サブ MPU はリセットされたまま止まる。
    pub fn reset(&mut self) {
        self.ctrl = 0;
        self.vector = 0xFF;
        self.hold_reset();
    }

    fn hold_reset(&mut self) {
        self.sub.m2s.clear();
        self.sub.s2m.clear();
        self.sub.pending = false;
        self.sub.ipr = 0;
        self.sub.tx_left = 0;
        self.sub.opc = 0;
        self.sub.dac = [0x80; 2];
        self.sub.io.fill(0);
        self.acc = 0;
        self.irq = false;
    }

    #[inline]
    pub fn hit(&self, a: u32) -> bool {
        self.enabled && (BASE..BASE + SIZE).contains(&a)
    }

    fn update_irq(&mut self) {
        self.irq = self.sub.pending && self.ctrl & 0x40 != 0;
    }

    fn running(&self) -> bool {
        self.enabled && self.ctrl & 0x80 != 0
    }

    fn status(&self) -> u8 {
        let mut v = self.ctrl & 0x80;
        if !self.sub.pending {
            v |= 0x40;
        }
        if self.sub.m2s.len() < FIFO_WORDS {
            v |= 0x20;
        }
        if self.sub.m2s.len() <= FIFO_WORDS / 2 {
            v |= 0x10;
        }
        // 本体→サブの FIFO が空でない（bit3）、サブ→本体の FIFO が満杯でない（bit2）・半分以下（bit1）。
        // どのビットも負論理で、POLYPHON.MAC（ROM の IPL のソースに付属）の定義に合わせてある。
        if !self.sub.m2s.is_empty() {
            v |= 0x08;
        }
        if self.sub.s2m.len() < FIFO_WORDS {
            v |= 0x04;
        }
        if self.sub.s2m.len() <= FIFO_WORDS / 2 {
            v |= 0x02;
        }
        if !self.sub.s2m.is_empty() {
            v |= 0x01;
        }
        v
    }

    /// 本体からのバイトの読み出し。偶数番地はつながっていない（バスエラー）。
    pub fn read8(&mut self, a: u32) -> Result<u8, BusError> {
        if a & 1 == 0 {
            return Err(BusError);
        }
        Ok(match a & 0x3F {
            0x3D => self.status(),
            0x3F => self.vector,
            _ => 0xFF,
        })
    }

    pub fn read16(&mut self, a: u32) -> Result<u16, BusError> {
        Ok(match a & 0x3E {
            0x3C => 0xFF00 | self.status() as u16,
            0x3E => 0xFF00 | self.vector as u16,
            _ => self.sub.s2m.pop_front().unwrap_or(0xFFFF),
        })
    }

    pub fn write8(&mut self, a: u32, v: u8) -> Result<(), BusError> {
        if a & 1 == 0 {
            return Err(BusError);
        }
        match a & 0x3F {
            0x3D => {
                let old = self.ctrl;
                self.ctrl = v;
                if v & 0x80 == 0 {
                    self.hold_reset();
                } else if old & 0x80 == 0 {
                    // リセット解除。ROM の先頭からスタックと開始番地を読む。
                    self.sub.overlay = true;
                    self.cpu = Cpu::new();
                    self.cpu.reset(&mut self.sub);
                    self.sub.overlay = false;
                }
                // ビット 0〜2 の 0→1 で、サブ MPU の INT0〜INT2
                for (bit, irq) in [(1u8, IPR_INT0), (2, IPR_INT1), (4, IPR_INT2)] {
                    if v & bit != 0 && old & bit == 0 {
                        self.sub.ipr |= irq;
                    }
                }
                self.update_irq();
            }
            0x3F => {
                self.vector = v;
                self.sub.pending = false;
                self.update_irq();
            }
            _ => {}
        }
        Ok(())
    }

    pub fn write16(&mut self, a: u32, v: u16) -> Result<(), BusError> {
        match a & 0x3E {
            0x3C | 0x3E => self.write8(a | 1, v as u8),
            _ => {
                if self.sub.m2s.len() < FIFO_WORDS {
                    self.sub.m2s.push_back(v);
                }
                Ok(())
            }
        }
    }

    /// 割り込みアクノリッジ。ベクタを返す。
    pub fn ack(&mut self) -> u8 {
        self.vector
    }

    /// 本体の時間が `ns` ナノ秒進んだ分だけ、サブ MPU を動かす。シリアルから出た MIDI のバイトを `midi` へ足す。
    pub fn tick(&mut self, ns: u32, midi: &mut Vec<u8>) {
        if !self.running() {
            return;
        }
        self.acc += (ns as u64 * (CLOCK_HZ / 1000)) as i64;
        // 1 クロックは 1_000_000 単位
        // 貯めが残っているあいだ動かす。1 命令が貯めより長いときは、足りない分を負で持ち越して次回から引く
        // （切り捨てると、本体の時間の刻みが細かいほどサブ MPU が速く回ってしまう）
        while self.acc > 0 {
            let ipl = self.sub.ipl();
            // DMA が転送しているあいだは、サブ MPU はバスを明け渡して止まる
            let c = if self.sub.dma_step() {
                4
            } else if self.cpu.stopped && ipl == 0 {
                4
            } else {
                self.cpu.step(&mut self.sub, ipl).max(2)
            };
            self.acc -= c as i64 * 1_000_000;
            if self.sub.tx_left > 0 {
                self.sub.tx_left -= c as i64;
                if self.sub.tx_left <= 0 {
                    self.sub.ipr |= IPR_TX0;
                }
            }
        }
        if !self.sub.midi.is_empty() {
            midi.append(&mut self.sub.midi);
        }
        self.update_irq();
    }

    /// DAC の出力（左・右。-128〜127）
    pub fn dac(&self) -> (i32, i32) {
        (self.sub.dac[0] as i32 - 128, self.sub.dac[1] as i32 - 128)
    }

    /// 調査用：サブ MPU の PC と、FIFO にたまっている数（本体→サブ、サブ→本体）
    pub fn debug(&self) -> String {
        let regs: Vec<String> = self.sub.seen.iter().map(|(a, v)| format!("{:04X}={:02X}", a, v)).collect();
        let code: Vec<String> = (0..24u32).map(|k| format!("{:02X}", self.sub.ram[((self.cpu.pc.wrapping_sub(8).wrapping_add(k)) & 0x1F_FFFF) as usize])).collect();
        format!(
            "sub pc={:06X} sr={:04X} m2s={} s2m={} pending={} ipr={:04X} code[pc-8..]={} regs: {}",
            self.cpu.pc, self.cpu.sr, self.sub.m2s.len(), self.sub.s2m.len(), self.sub.pending, self.sub.ipr, code.join(""), regs.join(" ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ROM の代わりに、FIFO から読んだワードに 1 を足して返し、本体へ割り込みを上げる小さなプログラムを動かす
    fn board() -> Polyphon {
        let mut rom = vec![0u8; 0x400];
        rom[0..4].copy_from_slice(&0x0080_0000u32.to_be_bytes());
        rom[4..8].copy_from_slice(&0x00C0_0020u32.to_be_bytes());
        let code: [u16; 16] = [
            0x43F9, 0x00A0, 0x0000, // lea $A00000,a1
            0x0838, 0x0001, 0xFF33, // btst #1,$FF33.w
            0x67F8, //                 beq  *-6
            0x3011, //                 move.w (a1),d0
            0x5240, //                 addq.w #1,d0
            0x3280, //                 move.w d0,(a1)
            0x11FC, 0x0001, 0xFF33, // move.b #1,$FF33.w
            0x4238, 0xFF33, //         clr.b $FF33.w
            0x60E6, //                 bra  （btst へ）
        ];
        for (i, w) in code.iter().enumerate() {
            rom[0x20 + i * 2..0x22 + i * 2].copy_from_slice(&w.to_be_bytes());
        }
        let mut p = Polyphon::new();
        assert!(p.attach(&rom));
        p
    }

    #[test]
    fn byte_access_to_even_address_is_bus_error() {
        let mut p = board();
        assert!(p.read8(BASE + 0x3C).is_err());
        assert!(p.read16(BASE + 0x3C).is_ok());
        assert!(p.read8(BASE + 0x3D).is_ok());
    }

    #[test]
    fn fifo_round_trip_and_interrupt() {
        let mut p = board();
        let mut midi = Vec::new();
        // リセット中は動かない
        p.tick(100_000, &mut midi);
        assert_eq!(p.status() & 0x80, 0);
        p.write8(BASE + 0x3D, 0x80).unwrap();
        assert_eq!(p.status() & 0xE1, 0xE0);
        p.write16(BASE, 0x1233).unwrap();
        p.tick(100_000, &mut midi);
        // 返事が届き、割り込み要求が上がる（bit6 が下りる）。許可するまで本体には伝わらない。
        assert_eq!(p.status() & 0x41, 0x01);
        assert!(!p.irq);
        p.write8(BASE + 0x3D, 0xC0).unwrap();
        assert!(p.irq);
        assert_eq!(p.read16(BASE).unwrap(), 0x1234);
        assert_eq!(p.status() & 0x01, 0);
        // ベクタを書くと要求が下りる
        p.write8(BASE + 0x3F, 0xF8).unwrap();
        assert!(!p.irq);
        assert_eq!(p.ack(), 0xF8);
        // リセットすると FIFO は空になる
        p.write16(BASE, 1).unwrap();
        p.write8(BASE + 0x3D, 0x00).unwrap();
        p.write8(BASE + 0x3D, 0x80).unwrap();
        p.tick(100_000, &mut midi);
        assert_eq!(p.status() & 0x01, 0);
    }

    #[test]
    fn swapped_rom_dump_is_fixed() {
        let mut rom = vec![0u8; 0x400];
        rom[0..8].copy_from_slice(&[0x80, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x20, 0x00]);
        let mut p = Polyphon::new();
        assert!(p.attach(&rom));
        assert_eq!(&p.sub.rom[0..8], &[0x00, 0x80, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x20]);
    }
}
