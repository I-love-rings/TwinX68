//! Windows の MIDI 入力デバイスから届いたデータを、エミュレーションのスレッドへ渡す。

use midir::{Ignore, MidiInput, MidiInputConnection};
use std::sync::mpsc::{self, Receiver};

pub fn list_devices() -> Vec<String> {
    let Ok(m) = MidiInput::new("TwinX68") else {
        return Vec::new();
    };
    m.ports().iter().filter_map(|p| m.port_name(p).ok()).collect()
}

#[derive(Default)]
pub struct MidiIn {
    /// 持っているあいだ、デバイスを開いている
    conn: Option<(MidiInputConnection<()>, Receiver<Vec<u8>>)>,
    pub name: String,
}

impl MidiIn {
    /// 名前で開く。空の名前なら使わない。
    pub fn open(name: &str) -> Result<Self, String> {
        if name.is_empty() {
            return Ok(Self::default());
        }
        let mut m = MidiInput::new("TwinX68").map_err(|e| e.to_string())?;
        // エクスクルーシブ、MIDI クロック、アクティブセンシングも受ける
        m.ignore(Ignore::None);
        let port = m.ports().into_iter().find(|p| m.port_name(p).is_ok_and(|n| n == name)).ok_or_else(|| format!("「{}」がつながっていません", name))?;
        // 本体が止まっているあいだに溜まりすぎないよう、あふれた分は捨てる
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(4096);
        let conn = m
            .connect(&port, "twinx68-midi-in", move |_, msg, _| drop(tx.try_send(msg.to_vec())), ())
            .map_err(|e| e.to_string())?;
        Ok(MidiIn { conn: Some((conn, rx)), name: name.to_string() })
    }

    /// 届いているデータを取り出す
    pub fn take(&mut self) -> Vec<u8> {
        self.conn.as_ref().map(|(_, rx)| rx.try_iter().flatten().collect()).unwrap_or_default()
    }
}
