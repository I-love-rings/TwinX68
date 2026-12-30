//! X68000 のキーボード。キーリピートはキーボード側で行う。

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// 1 バイトの送信にかかる時間（2400bps、スタート・ストップ込みで 10 ビット）
const BYTE_NS: u64 = 4_166_000;

#[derive(Serialize, Deserialize)]
pub struct Keyboard {
    queue: VecDeque<u8>,
    #[serde(with = "crate::state::arr")]
    pressed: [bool; 128],
    repeat_key: Option<u8>,
    repeat_at: u64,
    delay_ns: u64,
    rate_ns: u64,
    next_send: u64,
    /// LED の状態。ビットが立っていると点灯。
    /// bit0 かな、1 ローマ字、2 コード入力、3 CAPS、4 INS、5 ひらがな、6 全角
    pub leds: u8,
}

impl Keyboard {
    pub fn new() -> Self {
        Keyboard {
            queue: VecDeque::new(),
            pressed: [false; 128],
            repeat_key: None,
            repeat_at: 0,
            delay_ns: 500_000_000,
            rate_ns: 110_000_000,
            next_send: 0,
            leds: 0,
        }
    }

    pub fn reset(&mut self) {
        // キーボードは本体のリセットでは初期化されない。押したままのキーは、リピートで送り続ける
        // （X68030 は XF3〜XF5 を押したまま起動すると互換モードになる。IPL ROM はリセットのあとでキーを見る）。
        self.queue.clear();
        if self.repeat_key.is_some_and(|k| !self.pressed[k as usize]) {
            self.repeat_key = None;
        }
        self.delay_ns = 500_000_000;
        self.rate_ns = 110_000_000;
        self.leds = 0;
    }

    pub fn key(&mut self, code: u8, down: bool, now: u64) {
        let code = code & 0x7F;
        if code == 0 || self.pressed[code as usize] == down {
            return;
        }
        self.pressed[code as usize] = down;
        if self.queue.len() < 64 {
            self.queue.push_back(if down { code } else { code | 0x80 });
        }
        if down {
            if !(0x70..=0x73).contains(&code) {
                self.repeat_key = Some(code);
                self.repeat_at = now + self.delay_ns;
            }
        } else if self.repeat_key == Some(code) {
            self.repeat_key = None;
        }
    }

    /// 押されているキー（ビット n がスキャンコード n）
    pub fn pressed_bits(&self) -> u128 {
        self.pressed.iter().enumerate().fold(0u128, |a, (i, &p)| if p { a | 1u128 << i } else { a })
    }

    pub fn release_all(&mut self, now: u64) {
        for c in 1..128u8 {
            if self.pressed[c as usize] {
                self.key(c, false, now);
            }
        }
    }

    /// ステートを読み込んだあと、キーの押し下げを、いま実際に押されている状態（`held`）に合わせる。
    /// ステートで押されていて、いまは押されていないキーは、離したことを本体へ送る（押しっぱなしを防ぐ）。
    pub fn sync_pressed(&mut self, held: &Keyboard, now: u64) {
        for c in 1..128u8 {
            let down = held.pressed[c as usize];
            if self.pressed[c as usize] != down {
                self.key(c, down, now);
            }
        }
    }

    /// 本体からのコマンド
    pub fn command(&mut self, cmd: u8) {
        if cmd & 0x80 != 0 {
            self.leds = !cmd & 0x7F;
        } else {
            match cmd & 0xF0 {
                0x60 => self.delay_ns = (200 + 100 * (cmd & 15) as u64) * 1_000_000,
                0x70 => {
                    let n = (cmd & 15) as u64;
                    self.rate_ns = (30 + 5 * n * n) * 1_000_000;
                }
                _ => {}
            }
        }
    }

    /// 送れるバイトがあれば返す。`can_send` は MFP が受け取れる状態かどうか。
    pub fn poll(&mut self, now: u64, can_send: bool) -> Option<u8> {
        if let Some(k) = self.repeat_key {
            if now >= self.repeat_at {
                self.repeat_at = now + self.rate_ns;
                if self.queue.len() < 8 {
                    self.queue.push_back(k);
                }
            }
        }
        if can_send && now >= self.next_send {
            if let Some(b) = self.queue.pop_front() {
                self.next_send = now + BYTE_NS;
                return Some(b);
            }
        }
        None
    }
}

/// ASCII 文字を、X68000 のキーコードと SHIFT の要否に直す（文字列の自動入力用）
pub fn ascii_to_key(c: char) -> Option<(u8, bool)> {
    const ROW1: &str = "qwertyuiop";
    const ROW2: &str = "asdfghjkl";
    const ROW3: &str = "zxcvbnm";
    let lower = c.to_ascii_lowercase();
    if c.is_ascii_alphabetic() {
        let code = if let Some(i) = ROW1.find(lower) {
            0x11 + i as u8
        } else if let Some(i) = ROW2.find(lower) {
            0x1E + i as u8
        } else {
            0x2A + ROW3.find(lower)? as u8
        };
        return Some((code, c.is_ascii_uppercase()));
    }
    Some(match c {
        '1'..='9' => (0x02 + (c as u8 - b'1'), false),
        '0' => (0x0B, false),
        '!' => (0x02, true),
        '"' => (0x03, true),
        '#' => (0x04, true),
        '$' => (0x05, true),
        '%' => (0x06, true),
        '&' => (0x07, true),
        '\'' => (0x08, true),
        '(' => (0x09, true),
        ')' => (0x0A, true),
        '-' => (0x0C, false),
        '=' => (0x0C, true),
        '^' => (0x0D, false),
        '~' => (0x0D, true),
        '\\' => (0x0E, false),
        '|' => (0x0E, true),
        '@' => (0x1B, false),
        '`' => (0x1B, true),
        '[' => (0x1C, false),
        '{' => (0x1C, true),
        ';' => (0x27, false),
        '+' => (0x27, true),
        ':' => (0x28, false),
        '*' => (0x28, true),
        ']' => (0x29, false),
        '}' => (0x29, true),
        ',' => (0x31, false),
        '<' => (0x31, true),
        '.' => (0x32, false),
        '>' => (0x32, true),
        '/' => (0x33, false),
        '?' => (0x33, true),
        '_' => (0x34, true),
        ' ' => (0x35, false),
        '\n' => (0x1D, false),
        '\t' => (0x10, false),
        _ => return None,
    })
}
