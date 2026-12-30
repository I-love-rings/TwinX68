//! MIDI ボードの出力を、Windows の MIDI 出力デバイスへ流す。

use midir::MidiOutput;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

pub fn list_devices() -> Vec<String> {
    let Ok(out) = MidiOutput::new("TwinX68") else {
        return Vec::new();
    };
    out.ports().iter().filter_map(|p| out.port_name(p).ok()).collect()
}

pub struct MidiOut {
    /// 送信用スレッドへの口。デバイスへの送信は、音源側の準備ができるまで戻ってこないことがある
    /// （起動直後のソフトシンセなど）ので、エミュレーションのスレッドからは直接送らない。
    conn: Option<SyncSender<Vec<u8>>>,
    /// 送信用スレッドが終わったことの知らせ
    done: Option<Receiver<()>>,
    pub name: String,
    status: u8,
    need: usize,
    buf: Vec<u8>,
    sysex: bool,
    /// 音量（0〜1）。各チャンネルのボリューム（コントロールチェンジ 7）に掛ける。
    volume: f32,
    /// 演奏データが指定した、掛ける前のボリューム
    ch_vol: [u8; 16],
    /// 掛けたボリュームを一度でも送ったか
    scaled: bool,
    /// 音源のリセットのあと、ボリュームを送り直す時刻
    reapply_at: Option<Instant>,
    /// テスト用。送ったメッセージの記録。
    #[cfg(test)]
    sent: Vec<Vec<u8>>,
}

/// 音源を初期状態に戻すエクスクルーシブか（GM、GS、XG、MT-32）
fn is_reset(m: &[u8]) -> bool {
    if m.len() < 6 {
        return false;
    }
    match m[1] {
        // GM システムオン・オフ、GM2 システムオン
        0x7E => m[3] == 0x09,
        // ローランド
        0x41 => {
            m.len() >= 9
                && m[4] == 0x12
                && match m[3] {
                    // GS リセット、システムモードセット
                    0x42 => (m[5] == 0x40 && m[6] == 0x00 && m[7] == 0x7F) || (m[5] == 0x00 && m[6] == 0x00 && m[7] == 0x7F),
                    // MT-32 のオールパラメータリセット
                    0x16 => m[5] == 0x7F,
                    _ => false,
                }
        }
        // XG システムオン
        0x43 => m.len() >= 9 && m[3] == 0x4C && m[4] == 0x00 && m[5] == 0x00 && m[6] == 0x7E,
        _ => false,
    }
}

impl MidiOut {
    pub fn closed() -> Self {
        MidiOut { conn: None, done: None, name: String::new(), status: 0, need: 0, buf: Vec::new(), sysex: false, volume: 1.0, ch_vol: [100; 16], scaled: false, reapply_at: None, #[cfg(test)] sent: Vec::new() }
    }

    /// 名前で開く。空の名前なら最初のデバイス。見つからなければ閉じたまま。
    pub fn open(name: &str) -> Result<Self, String> {
        let out = MidiOutput::new("TwinX68").map_err(|e| e.to_string())?;
        let ports = out.ports();
        if ports.is_empty() {
            return Err("MIDI 出力デバイスがありません".into());
        }
        let idx = ports.iter().position(|p| out.port_name(p).map(|n| n == name).unwrap_or(false)).unwrap_or(0);
        let real = out.port_name(&ports[idx]).unwrap_or_default();
        drop(out);
        // 開くのも送るのも専用のスレッドで行う。溜められるのは 4096 メッセージまでで、あふれた分は捨てる。
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(4096);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let spawned = std::thread::Builder::new().name("midi-out".into()).spawn(move || {
            let conn = MidiOutput::new("TwinX68").map_err(|e| e.to_string()).and_then(|out| {
                let ports = out.ports();
                match ports.get(idx) {
                    Some(p) => out.connect(p, "twinx68-midi").map_err(|e| e.to_string()),
                    None => Err("MIDI 出力デバイスがありません".into()),
                }
            });
            let mut conn = match conn {
                Ok(c) => {
                    let _ = ready_tx.send(Ok(()));
                    c
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            while let Ok(msg) = rx.recv() {
                let _ = conn.send(&msg);
            }
            drop(conn);
            let _ = done_tx.send(());
        });
        if let Err(e) = spawned {
            return Err(e.to_string());
        }
        // 開けたかどうかは少しだけ待つ。返事が来なくても先へ進む（開いたあとで、溜めた分から送られる）。
        if let Ok(Err(e)) = ready_rx.recv_timeout(Duration::from_secs(3)) {
            return Err(e);
        }
        Ok(MidiOut { conn: Some(tx), done: Some(done_rx), name: real, status: 0, need: 0, buf: Vec::new(), sysex: false, volume: 1.0, ch_vol: [100; 16], scaled: false, reapply_at: None, #[cfg(test)] sent: Vec::new() })
    }

    pub fn is_open(&self) -> bool {
        self.conn.is_some()
    }

    /// 送る先があるか（テストでは記録するだけなので常にある）
    fn live(&self) -> bool {
        self.conn.is_some() || cfg!(test)
    }

    fn send(&mut self, msg: &[u8]) {
        #[cfg(test)]
        self.sent.push(msg.to_vec());
        if let Some(c) = self.conn.as_ref() {
            let _ = c.try_send(msg.to_vec());
        }
    }

    fn flush_buf(&mut self) {
        let mut b = std::mem::take(&mut self.buf);
        if b.len() == 3 && b[0] & 0xF0 == 0xB0 && b[1] == 7 {
            // チャンネルのボリューム。元の値を覚えて、音量を掛けたものを送る。
            self.ch_vol[(b[0] & 15) as usize] = b[2];
            b[2] = self.scale(b[2]);
            if self.volume < 1.0 {
                self.scaled = true;
            }
        } else if b.first() == Some(&0xF0) && is_reset(&b) {
            // リセットでボリュームが初期値に戻るので、音源が落ち着いてから送り直す
            self.ch_vol = [100; 16];
            if self.volume < 1.0 {
                self.reapply_at = Some(Instant::now() + Duration::from_millis(120));
            }
        }
        self.send(&b);
    }

    fn scale(&self, v: u8) -> u8 {
        ((v as f32 * self.volume).round() as u8).min(127)
    }

    /// いまの音量で、全チャンネルのボリュームを送る
    fn apply_volume(&mut self) {
        for ch in 0..16u8 {
            let v = self.scale(self.ch_vol[ch as usize]);
            self.send(&[0xB0 | ch, 7, v]);
        }
        self.scaled = self.volume < 1.0;
        self.reapply_at = None;
    }

    /// 音量（0〜1）を変える
    pub fn set_volume(&mut self, v: f32) {
        let v = v.clamp(0.0, 1.0);
        if v == self.volume {
            return;
        }
        self.volume = v;
        // 100% のまま一度も絞っていなければ、何も送らない
        if self.live() && (v < 1.0 || self.scaled) {
            self.apply_volume();
        }
    }

    /// 定期的に呼ぶ。リセットのあとのボリュームの送り直し。
    pub fn tick(&mut self) {
        if let Some(t) = self.reapply_at {
            if Instant::now() >= t {
                self.apply_volume();
            }
        }
    }

    /// バイト列を MIDI メッセージに区切って送る（ランニングステータスは展開する）
    pub fn feed(&mut self, bytes: &[u8]) {
        if !self.live() {
            return;
        }
        for &b in bytes {
            if b >= 0xF8 {
                // リアルタイムメッセージはどこにでも割り込める
                self.send(&[b]);
                continue;
            }
            if self.sysex {
                if b == 0xF7 {
                    self.buf.push(b);
                    self.flush_buf();
                    self.sysex = false;
                    continue;
                } else if b & 0x80 == 0 {
                    if self.buf.len() < 65536 {
                        self.buf.push(b);
                    }
                    continue;
                }
                // ステータスが来たらエクスクルーシブは打ち切り
                self.buf.push(0xF7);
                self.flush_buf();
                self.sysex = false;
            }
            if b & 0x80 != 0 {
                self.buf.clear();
                match b {
                    0xF0 => {
                        self.sysex = true;
                        self.status = 0;
                        self.buf.push(b);
                    }
                    0xF1 | 0xF3 => {
                        self.status = b;
                        self.need = 1;
                        self.buf.push(b);
                    }
                    0xF2 => {
                        self.status = b;
                        self.need = 2;
                        self.buf.push(b);
                    }
                    0xF6 => {
                        self.status = 0;
                        self.send(&[b]);
                    }
                    0xF4 | 0xF5 | 0xF7 => self.status = 0,
                    _ => {
                        self.status = b;
                        self.need = if (0xC0..=0xDF).contains(&b) { 1 } else { 2 };
                        self.buf.push(b);
                    }
                }
            } else {
                if self.status == 0 {
                    continue;
                }
                if self.buf.is_empty() {
                    self.buf.push(self.status);
                }
                self.buf.push(b);
                if self.buf.len() == self.need + 1 {
                    self.flush_buf();
                    if self.status >= 0xF0 {
                        self.status = 0;
                    }
                }
            }
        }
    }

    /// 鳴りっぱなしを止める
    pub fn all_notes_off(&mut self) {
        if !self.live() {
            return;
        }
        if self.sysex {
            self.buf.push(0xF7);
            self.flush_buf();
            self.sysex = false;
        }
        self.buf.clear();
        for ch in 0..16u8 {
            self.send(&[0xB0 | ch, 123, 0]);
            self.send(&[0xB0 | ch, 120, 0]);
            self.send(&[0xB0 | ch, 64, 0]);
        }
    }
}

impl Drop for MidiOut {
    fn drop(&mut self) {
        self.all_notes_off();
        // 絞ったボリュームを、ほかのアプリのために元へ戻しておく
        if self.conn.is_some() && self.scaled {
            self.volume = 1.0;
            self.apply_volume();
        }
        // 口を閉じると、送信用スレッドは溜まった分を送り終えてから終わる。音源が応答しないときは待たずに抜ける。
        self.conn = None;
        if let Some(d) = self.done.take() {
            let _ = d.recv_timeout(Duration::from_millis(500));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_through_at_full_volume() {
        let mut m = MidiOut::closed();
        // ランニングステータスつきのノートオンと、ボリューム
        m.feed(&[0x90, 60, 100, 64, 90, 0xB0, 7, 100]);
        assert_eq!(m.sent, vec![vec![0x90, 60, 100], vec![0x90, 64, 90], vec![0xB0, 7, 100]]);
        // 100% のままなら、音量を設定し直しても何も送らない
        m.sent.clear();
        m.set_volume(1.0);
        assert!(m.sent.is_empty());
    }

    #[test]
    fn scales_channel_volume() {
        let mut m = MidiOut::closed();
        m.set_volume(0.5);
        // 全チャンネルに、初期値 100 の半分を送る
        assert_eq!(m.sent.len(), 16);
        assert_eq!(m.sent[0], vec![0xB0, 7, 50]);
        assert_eq!(m.sent[15], vec![0xBF, 7, 50]);
        m.sent.clear();
        // 演奏データのボリュームにも掛かる。ほかのコントロールチェンジはそのまま。
        m.feed(&[0xB3, 7, 80, 10, 64, 0x93, 60, 127]);
        assert_eq!(m.sent, vec![vec![0xB3, 7, 40], vec![0xB3, 10, 64], vec![0x93, 60, 127]]);
        // 音量を戻すと、元の値を送り直す
        m.sent.clear();
        m.set_volume(1.0);
        assert_eq!(m.sent[3], vec![0xB3, 7, 80]);
        assert_eq!(m.sent[0], vec![0xB0, 7, 100]);
    }

    #[test]
    fn reapplies_after_reset() {
        let mut m = MidiOut::closed();
        m.set_volume(0.25);
        m.feed(&[0xB0, 7, 120]);
        m.sent.clear();
        // GS リセット
        let gs = [0xF0, 0x41, 0x10, 0x42, 0x12, 0x40, 0x00, 0x7F, 0x00, 0x41, 0xF7];
        m.feed(&gs);
        assert_eq!(m.sent, vec![gs.to_vec()]);
        m.tick();
        assert_eq!(m.sent.len(), 1, "すぐには送り直さない");
        std::thread::sleep(Duration::from_millis(150));
        m.tick();
        assert_eq!(m.sent.len(), 17);
        // リセットで初期値 100 に戻っているので、その 1/4
        assert_eq!(m.sent[1], vec![0xB0, 7, 25]);
        m.sent.clear();
        m.tick();
        assert!(m.sent.is_empty());
    }

    #[test]
    fn detects_resets() {
        assert!(is_reset(&[0xF0, 0x7E, 0x7F, 0x09, 0x01, 0xF7]));
        assert!(is_reset(&[0xF0, 0x43, 0x10, 0x4C, 0x00, 0x00, 0x7E, 0x00, 0xF7]));
        assert!(is_reset(&[0xF0, 0x41, 0x10, 0x16, 0x12, 0x7F, 0x00, 0x00, 0x01, 0x00, 0xF7]));
        // GS のリバーブ設定はリセットではない
        assert!(!is_reset(&[0xF0, 0x41, 0x10, 0x42, 0x12, 0x40, 0x01, 0x30, 0x04, 0x0B, 0xF7]));
    }
}
