//! CD の音楽トラック（CD-DA）の再生。ドライブの中の再生回路にあたる。
//!
//! 音は 44.1kHz・16 ビット・ステレオ。本体の音（62.5kHz）を 1 つ作るたびに [`CdAudio::clock`] を呼ぶと、
//! 刻みを合わせて（441 ÷ 625）、間を直線でつないだ値を返す。

use crate::cdrom::{AudioRead, CdMedia, RAW_SECTOR};
use serde::{Deserialize, Serialize};

pub const PLAYING: u8 = 0x11;
pub const PAUSED: u8 = 0x12;
pub const DONE: u8 = 0x13;
pub const FAILED: u8 = 0x14;
pub const NONE: u8 = 0x15;

/// 1 セクタに入っている音の数（左右で 1 組）
const FRAMES: u16 = (RAW_SECTOR / 4) as u16;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CdAudio {
    /// READ SUB-CHANNEL で答える再生の状態
    pub status: u8,
    /// いまの位置と、終わりの位置（この手前まで鳴らす）
    pub lba: u32,
    pub end: u32,
    pos: u16,
    phase: u16,
    /// 直前の音と、いまの音
    prev: [i16; 2],
    cur: [i16; 2],
    /// 左右の出口に、どちらの音を出すか（ビット 0 が左、ビット 1 が右）と、その音量
    pub port: [u8; 2],
    pub vol: [u8; 2],
    #[serde(skip)]
    buf: Vec<u8>,
    #[serde(skip)]
    buf_lba: Option<u32>,
}

impl Default for CdAudio {
    fn default() -> Self {
        CdAudio { status: NONE, lba: 0, end: 0, pos: 0, phase: 0, prev: [0; 2], cur: [0; 2], port: [1, 2], vol: [0xFF; 2], buf: Vec::new(), buf_lba: None }
    }
}

impl CdAudio {
    pub fn play(&mut self, start: u32, end: u32) {
        self.lba = start;
        self.end = end;
        self.pos = 0;
        self.phase = 0;
        self.prev = [0; 2];
        self.cur = [0; 2];
        self.status = if start < end { PLAYING } else { DONE };
    }

    pub fn stop(&mut self) {
        self.status = NONE;
        self.prev = [0; 2];
        self.cur = [0; 2];
    }

    pub fn active(&self) -> bool {
        matches!(self.status, PLAYING | PAUSED)
    }

    /// 終わった・失敗したという知らせは、1 度読まれたら消える
    pub fn take_status(&mut self) -> u8 {
        let s = self.status;
        if matches!(s, DONE | FAILED) {
            self.status = NONE;
        }
        s
    }

    fn step(&mut self, media: &mut CdMedia) -> bool {
        if self.buf_lba != Some(self.lba) {
            self.buf.resize(RAW_SECTOR, 0);
            match media.read_audio(self.lba, &mut self.buf) {
                AudioRead::Ready => self.buf_lba = Some(self.lba),
                // 実ドライブの読み込み待ち。位置は進めない。
                AudioRead::Wait => return false,
                AudioRead::Fail => {
                    self.stop();
                    self.status = FAILED;
                    return false;
                }
            }
        }
        let b = &self.buf[self.pos as usize * 4..][..4];
        self.prev = self.cur;
        self.cur = [i16::from_le_bytes([b[0], b[1]]), i16::from_le_bytes([b[2], b[3]])];
        self.pos += 1;
        if self.pos >= FRAMES {
            self.pos = 0;
            self.lba += 1;
            if self.lba >= self.end {
                self.stop();
                self.status = DONE;
            }
        }
        true
    }

    /// 本体の音 1 つ分（62.5kHz）進めて、左右の値を返す
    pub fn clock(&mut self, media: &mut CdMedia) -> (f32, f32) {
        if self.status != PLAYING {
            return (0.0, 0.0);
        }
        self.phase += 441;
        if self.phase >= 625 {
            if self.step(media) {
                self.phase -= 625;
            } else {
                self.phase = 625 - 441;
                self.prev = self.cur;
            }
        }
        let t = self.phase.min(625) as f32 / 625.0;
        let s = [0, 1].map(|c| self.prev[c] as f32 + (self.cur[c] as f32 - self.prev[c] as f32) * t);
        let out = [0, 1].map(|p| {
            let l = if self.port[p] & 1 != 0 { s[0] } else { 0.0 };
            let r = if self.port[p] & 2 != 0 { s[1] } else { 0.0 };
            (l + r) * self.vol[p] as f32 / 255.0
        });
        (out[0], out[1])
    }
}
