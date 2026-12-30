//! ま〜きゅり〜ゆにっと（Mercury-Unit）。16 ビット PCM の入出力ボード。
//!
//! 資料が手に入らなかったので、対応ソフト（PCM8PP.X など）の使い方と、公開されているエミュレータ px68k の
//! 実装を手がかりに作ってある。分かっているのは次のとおり。
//!
//! - `$ECC080`（ワード）: PCM データ。DMAC のチャンネル 2 が、ボードからの転送要求（外部要求）で 1 ワードずつ書く。
//!   ステレオのときは左・右の順。
//! - `$ECC090`（読み出し）: ビット 3 が、いま左右どちらのデータの番か（0 = 左、1 = 右）。
//!   満開製作所版（V4）は、ここへの書き込みのビット 0・1 で DMAC へ向かう信号を通す（MKMU.R が `$03` を書く）。
//! - `$ECC091`（書き込み）: 動作の設定。ビット 7 = 1 で標準の周波数、0 でその半分。
//!   ビット 5〜4 = クロック（0 = 光入力に同期（44.1kHz として扱う）、1 = 32kHz、2 = 44.1kHz、3 = 48kHz）。
//!   ビット 3 = 右を出す、ビット 2 = 左を出す、ビット 1 = ステレオ。
//! - DMAC のチャンネル 2 の PCL 端子: 左右クロック（サンプルの前半が 0、後半が 1）。
//! - `$ECC0A1`（読み出し）: 状態。上位 4 ビットは設定の上位 4 ビット。
//! - `$ECC0B1`: 割り込みベクタ（V4）。覚えるだけで、割り込みは出さない。
//! - `$ECC0C1`〜`$ECC0C7`: FM 音源（YMF288 が 2 個）。音は作っていない。書き込みは捨て、状態はいつも「空き」（0）を返す
//!   （$FF を返すと、書き込み中が消えるのを待つソフト（サンダーストーム X68030 版）が止まる）。
//!
//! 録音（光入力）は無音が入ってくるものとして扱う。

/// ボードの番地の範囲
pub const BASE: u32 = 0xECC000;
pub const END: u32 = 0xECC100;

pub struct Mercury {
    pub enabled: bool,
    /// `$ECC091` に書いた設定
    cmd: u8,
    /// `$ECC090` に書いた値（V4 の信号の入切）
    ctrl: u8,
    vector: u8,
    /// 書き込み途中のワードの上位バイト
    hi: u8,
    /// 次に書かれるワードが右か
    right: bool,
    /// 組み立て中の 1 サンプル（左・右）
    next: [i16; 2],
    /// いま出している 1 サンプル
    out: [i16; 2],
    /// 次のサンプルの時刻（ns）。ボードが切なら u64::MAX
    pub event_at: u64,
    /// いまのサンプルが始まった時刻
    frame_at: u64,
    /// 1 サンプルの長さの端数（周波数で割った余り）
    frac: u64,
}

impl Default for Mercury {
    fn default() -> Self {
        Mercury { enabled: false, cmd: 0, ctrl: 0, vector: 0xFF, hi: 0, right: false, next: [0; 2], out: [0; 2], event_at: u64::MAX, frame_at: 0, frac: 0 }
    }
}

impl Mercury {
    pub fn set_enabled(&mut self, on: bool, now: u64) {
        *self = Mercury::default();
        self.enabled = on;
        self.frame_at = now;
        self.event_at = if on { now } else { u64::MAX };
    }

    pub fn reset(&mut self, now: u64) {
        let on = self.enabled;
        self.set_enabled(on, now);
    }

    pub fn hit(&self, a: u32) -> bool {
        self.enabled && (BASE..END).contains(&a)
    }

    /// サンプリング周波数（Hz）
    pub fn rate(&self) -> u64 {
        let base = match (self.cmd >> 4) & 3 {
            1 => 32000,
            3 => 48000,
            _ => 44100,
        };
        if self.cmd & 0x80 != 0 {
            base
        } else {
            base / 2
        }
    }

    pub fn stereo(&self) -> bool {
        self.cmd & 2 != 0
    }

    /// サンプルの切れ目。組み立てたサンプルを出力へ移し、次の切れ目の時刻を決める。
    /// 戻り値は、このサンプルのためにボードが DMAC へ要求するワード数。
    pub fn clock(&mut self) -> u32 {
        self.out = self.next;
        self.right = false;
        let rate = self.rate();
        self.frac += 1_000_000_000;
        let step = self.frac / rate;
        self.frac -= step * rate;
        self.frame_at = self.event_at;
        self.event_at += step;
        if self.stereo() {
            2
        } else {
            1
        }
    }

    /// DMAC のチャンネル 2 の PCL 端子へ出している左右クロック。サンプルの前半が 0、後半が 1。
    /// PCM8PP.X は、設定を書く前に、これが 1 になってから 0 に戻るのを待つ。
    pub fn pcl(&self, now: u64) -> bool {
        let half = self.event_at.saturating_sub(self.frame_at) / 2;
        now >= self.frame_at + half
    }

    /// いまの出力（左・右）
    pub fn dac(&self) -> (i32, i32) {
        (self.out[0] as i32, self.out[1] as i32)
    }

    pub fn read(&mut self, a: u32, now: u64) -> u8 {
        match a & 0xF1 {
            // PCM データ（録音）。無音
            0x80 | 0x81 | 0x00 | 0x01 => 0,
            // 左右のどちらの番か。ステレオでは、サンプルの前半が左、後半が右
            0x90 | 0x10 => {
                let half = (self.event_at.saturating_sub(self.frame_at)) / 2;
                let right = self.right || (self.stereo() && now >= self.frame_at + half);
                ((right as u8) << 3) | (self.ctrl & 3)
            }
            0x91 | 0x11 => 0,
            0xA1 | 0x21 => (self.cmd & 0xF0) | 0x0F,
            0xB1 => self.vector,
            // FM 音源の状態。音は作っていないが、「書き込み中」（ビット 7）を立てたままにすると、空くのを待つソフトが先へ進めないので、いつも空きを返す
            0xC1 => 0,
            _ => 0xFF,
        }
    }

    pub fn write(&mut self, a: u32, v: u8) {
        match a & 0xF1 {
            0x80 | 0x00 => self.hi = v,
            0x81 | 0x01 => {
                let w = ((self.hi as u16) << 8 | v as u16) as i16;
                if self.stereo() {
                    let ch = self.right as usize;
                    let on = self.cmd & if ch == 0 { 4 } else { 8 } != 0;
                    self.next[ch] = if on { w } else { 0 };
                    self.right = !self.right;
                } else {
                    self.next[0] = if self.cmd & 4 != 0 { w } else { 0 };
                    self.next[1] = if self.cmd & 8 != 0 { w } else { 0 };
                }
            }
            0x90 | 0x10 => self.ctrl = v,
            0x91 | 0x11 => self.cmd = v,
            0xB1 => self.vector = v,
            _ => {}
        }
    }

    /// 確認用
    pub fn debug(&self) -> String {
        format!("cmd={:02X} ctrl={:02X} rate={} stereo={} out={:?}", self.cmd, self.ctrl, self.rate(), self.stereo(), self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 設定で周波数とステレオが変わり、書いたワードが次のサンプルの切れ目で出力になる。
    #[test]
    fn rate_and_output() {
        let mut m = Mercury::default();
        m.set_enabled(true, 0);
        assert!(m.hit(0xECC080) && !m.hit(0xECC100));
        assert_eq!(m.read(0xECC0C1, 0) & 0x80, 0);
        assert_eq!(m.read(0xECC0C5, 0) & 0x80, 0);
        m.write(0xECC091, 0xAE); // 44.1kHz、左右とも出す、ステレオ
        assert_eq!(m.rate(), 44100);
        assert!(m.stereo());
        assert_eq!(m.clock(), 2);
        m.write(0xECC080, 0x12);
        m.write(0xECC081, 0x34);
        assert_eq!(m.read(0xECC090, m.frame_at) & 8, 8, "左を書いたら次は右の番");
        m.write(0xECC080, 0xFF);
        m.write(0xECC081, 0xFE);
        assert_eq!(m.dac(), (0, 0));
        m.clock();
        assert_eq!(m.dac(), (0x1234, -2));
        m.write(0xECC091, 0x1C); // 32kHz の半分、モノラル
        assert_eq!(m.rate(), 16000);
        assert_eq!(m.clock(), 1);
        m.write(0xECC080, 0x01);
        m.write(0xECC081, 0x00);
        m.clock();
        assert_eq!(m.dac(), (0x100, 0x100));
        assert_eq!(m.read(0xECC0A1, 0), 0x1F);
    }

    /// 44.1kHz で 1 秒進めると、ちょうど 44100 サンプルになる（端数を持ち越す）。
    #[test]
    fn timing() {
        let mut m = Mercury::default();
        m.set_enabled(true, 0);
        m.write(0xECC091, 0xA0);
        let mut n = 0;
        while m.event_at < 1_000_000_000 {
            m.clock();
            n += 1;
        }
        assert_eq!(n, 44100);
    }
}
