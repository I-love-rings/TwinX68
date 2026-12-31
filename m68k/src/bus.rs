//! CPU とマシン側をつなぐインターフェース。
//! この API はエミュレータ本体（`x68k` クレート）が実装するので、形を変えないこと。

/// バスエラー（/BERR）。アクセス先に何もないときにマシン側が返す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusError;

/// 割り込みアクノリッジの結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrqAck {
    /// デバイスがベクタ番号を返した。
    Vector(u8),
    /// オートベクタ（/VPA）。ベクタは 24 + レベル。
    Auto,
    /// スプリアス割り込み（ベクタ 24）。
    Spurious,
}

/// 68000 から見たバス。アドレスは CPU 側で 24 ビットにマスクして渡す。
/// `read16` / `write16` には必ず偶数アドレスが来る（奇数なら CPU がアドレスエラーにする。
/// 68EC030 モードでは、奇数番地のワードを CPU がバイト 2 回に分けてアクセスする）。
/// ロングワードは CPU が上位ワード・下位ワードの 2 回に分けてアクセスする。
pub trait Bus {
    /// DBcc が分岐した（ループを 1 回まわった）。`own` は、自分自身へ飛ぶ空ループのとき true
    #[inline]
    fn dbcc_taken(&mut self, _own: bool) {}
    fn read8(&mut self, addr: u32) -> Result<u8, BusError>;
    fn read16(&mut self, addr: u32) -> Result<u16, BusError>;
    fn write8(&mut self, addr: u32, val: u8) -> Result<(), BusError>;
    fn write16(&mut self, addr: u32, val: u16) -> Result<(), BusError>;
    /// 割り込みアクノリッジサイクル。`level` は 1〜7。
    fn irq_ack(&mut self, level: u8) -> IrqAck;
    /// RESET 命令で /RESET が出たとき。
    fn reset_out(&mut self);
    /// ユーザーモード（FC2 = 0）のバスサイクルで、この番地がバスエラーになるか。
    /// 本体の基板が FC2 を見てスーパーバイザ領域を守っている機種が実装する。既定はどこも守らない。
    /// ページテーブルの探索など、CPU が自分で行うアクセスには使わない。
    #[inline]
    fn user_denied(&mut self, _addr: u32) -> bool {
        false
    }

    // ---- コプロセッサ（68EC030 モードの F ライン命令で使う。68000 モードでは呼ばれない） ----

    /// コプロセッサ（`cpid` は 1〜7）がつながっているか。
    /// false なら、その cpID の F ライン命令は F ライン例外（ベクタ 11）になる。
    fn cop_present(&mut self, _cpid: u8) -> bool {
        false
    }
    /// コプロセッサインターフェースレジスタ（CIR）の読み出し。
    /// `reg` は CIR のオフセット（$00 応答、$02 コントロール、$04 セーブ、$06 リストア、
    /// $08 オペレーションワード、$0A コマンド、$0E コンディション、$10 オペランド、
    /// $14 レジスタセレクト、$18 命令アドレス、$1C オペランドアドレス）、`size` はバイト数（1・2・4）。
    /// 値は右詰めで、`reg` から `size` バイトをビッグエンディアンで並べたもの。
    /// オペランド CIR は左詰めなので、1・2 バイトのオペランドも `reg` = $10 から読み書きする。
    fn cop_read(&mut self, _cpid: u8, _reg: u8, _size: u8) -> u32 {
        0
    }
    /// CIR への書き込み。引数は [`Bus::cop_read`] と同じ。
    fn cop_write(&mut self, _cpid: u8, _reg: u8, _size: u8, _val: u32) {}
}
