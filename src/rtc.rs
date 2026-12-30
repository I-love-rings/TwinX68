//! RP5C15 リアルタイムクロック。ホストの時計をそのまま見せる。

use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize)]
pub struct Rtc {
    mode: u8,
    bank1: [u8; 16],
    /// UTC からのずれ（秒）。設定なのでステートには入れない。
    #[serde(skip)]
    pub utc_offset: i64,
    /// 時計を書き換えられたときのずれ（秒）
    adjust: i64,
    /// 確認用。Some のときは PC の時計を使わず、「この時刻（UNIX 秒）＋ 本体が動いた時間」を見せる。
    /// 同じ操作で毎回同じ結果にするためのもので、ステートには入れない。
    #[serde(skip)]
    pub fixed: Option<i64>,
    /// 本体の時刻（ナノ秒）。`fixed` のときだけ使う。読み書きのたびにバス側が入れる。
    #[serde(skip)]
    emu_ns: u64,
    /// 計時を止めているあいだの時刻（MODE のビット 3 が 0）
    #[serde(skip)]
    stopped: Option<i64>,
    /// 時計合わせの途中の桁と、最後に書かれた本体の時刻。1 桁ずつ書かれるので、途中のありえない日付（0 月など）を
    /// 直さずに覚えておき、正しい日付になったところで時計に反映する。
    #[serde(skip)]
    digits: Option<([u8; 13], u64)>,
}

struct Civil {
    year: i64,
    month: u32,
    day: u32,
    wday: u32,
    hour: u32,
    min: u32,
    sec: u32,
}

fn civil(t: i64) -> Civil {
    let days = t.div_euclid(86400);
    let s = t.rem_euclid(86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    Civil {
        year: y,
        month: m as u32,
        day: d as u32,
        wday: ((days + 4).rem_euclid(7)) as u32,
        hour: (s / 3600) as u32,
        min: ((s / 60) % 60) as u32,
        sec: (s % 60) as u32,
    }
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

impl Rtc {
    pub fn new() -> Self {
        let mut bank1 = [0u8; 16];
        bank1[10] = 1; // 24 時間制
        Rtc { mode: 8, bank1, utc_offset: 9 * 3600, adjust: 0, fixed: None, emu_ns: 0, stopped: None, digits: None }
    }

    fn now(&self) -> i64 {
        self.stopped.unwrap_or_else(|| self.running())
    }

    /// 時計を `t` に合わせる
    fn set(&mut self, t: i64) {
        if self.stopped.is_some() {
            self.stopped = Some(t);
        } else {
            self.adjust += t - self.running();
        }
    }

    fn running(&self) -> i64 {
        let t = match self.fixed {
            Some(base) => base + (self.emu_ns / 1_000_000_000) as i64,
            None => SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0),
        };
        t + self.utc_offset + self.adjust
    }

    /// ALARM 端子の状態（true = H）。1Hz・16Hz のパルスを出す設定のときは、本体の時刻に合わせて上下する。
    /// ソフトが CPU の速さを測るのに使う（MFP の GPIP0 につながっている）。
    pub fn alarm_out(&self, now_ns: u64) -> bool {
        let on = self.bank1[15];
        let low = (on & 8 != 0 && (now_ns / 500_000_000) & 1 == 1) || (on & 4 != 0 && (now_ns / 31_250_000) & 1 == 1);
        !low
    }

    /// `now_ns` は本体の時刻
    pub fn read(&mut self, addr: u32, now_ns: u64) -> u8 {
        self.emu_ns = now_ns;
        if addr & 1 == 0 {
            return 0xFF;
        }
        // データは 4 ビットで、上位 4 ビットはいつも 1 で読める（秒の 1 の位が 9 なら $F9。
        // Oh!X 1992 年 9 月号 p.55）
        let r = ((addr >> 1) & 15) as usize;
        if r == 13 {
            return self.mode | 0xF0;
        }
        if r >= 14 {
            return 0xF0;
        }
        if self.mode & 1 != 0 {
            if r == 11 {
                return 0xF0 | (civil(self.now()).year & 3) as u8;
            }
            return 0xF0 | (self.bank1[r] & 15);
        }
        self.digits = None;
        self.digit(r) | 0xF0
    }

    /// いまの時刻の 1 桁
    fn digit(&self, r: usize) -> u8 {
        let c = civil(self.now());
        let yy = ((c.year - 1980).rem_euclid(100)) as u32;
        let h24 = self.bank1[10] & 1 != 0;
        let (h1, h10) = if h24 {
            (c.hour % 10, c.hour / 10)
        } else {
            let h = c.hour % 12;
            (h % 10, h / 10 + if c.hour >= 12 { 2 } else { 0 })
        };
        (match r {
            0 => c.sec % 10,
            1 => c.sec / 10,
            2 => c.min % 10,
            3 => c.min / 10,
            4 => h1,
            5 => h10,
            6 => c.wday,
            7 => c.day % 10,
            8 => c.day / 10,
            9 => c.month % 10,
            10 => c.month / 10,
            11 => yy % 10,
            _ => yy / 10,
        }) as u8
    }

    pub fn write(&mut self, addr: u32, val: u8, now_ns: u64) {
        self.emu_ns = now_ns;
        if addr & 1 == 0 {
            return;
        }
        let r = ((addr >> 1) & 15) as usize;
        let val = val & 15;
        if r == 13 {
            if val & 8 == 0 {
                if self.stopped.is_none() {
                    self.stopped = Some(self.now());
                }
            } else if let Some(t) = self.stopped.take() {
                // 止めているあいだの桁上げは 1 回分だけ覚えている（Inside X68000 p.150〜157）
                let late = self.running() - t;
                if !(0..=1).contains(&late) {
                    self.adjust -= late;
                }
            }
            self.mode = val;
            return;
        }
        if r == 15 {
            // リセットレジスタ。ビット 3 が 0 なら 1Hz、ビット 2 が 0 なら 16Hz のパルスを ALARM 端子に出す。
            // 「出す」を 1 にして、使っていない bank1[15] に覚える（ステートの形を変えないため）
            self.bank1[15] = !val & 0x0C;
            return;
        }
        if r >= 14 {
            return;
        }
        if self.mode & 1 != 0 {
            if r == 1 && val & 1 != 0 {
                // アジャスト：秒を 0 にする。30 秒以上なら次の分へ繰り上げる
                let t = self.now();
                let sec = t.rem_euclid(60);
                self.set(t - sec + if sec >= 30 { 60 } else { 0 });
                return;
            }
            self.bank1[r] = val;
            return;
        }
        if r == 6 {
            return; // 曜日は日付から決まる
        }
        // 時計合わせ。書かれた桁を覚えて、日付として正しくなったら反映する。
        let mut d = match self.digits {
            Some((d, at)) if now_ns.saturating_sub(at) < 1_000_000_000 => d,
            _ => std::array::from_fn(|i| self.digit(i)),
        };
        d[r] = val & [15, 7, 15, 7, 15, 3, 7, 15, 3, 15, 1, 15, 15][r];
        self.digits = Some((d, now_ns));
        let two = |lo: usize| d[lo] as i64 + d[lo + 1] as i64 * 10;
        let (sec, min, day, month, yy) = (two(0), two(2), two(7), two(9), two(11));
        let hour = if self.bank1[10] & 1 != 0 {
            two(4)
        } else {
            // 12 時間制。10 時間の桁のビット 1 が午後
            d[4] as i64 + (d[5] & 1) as i64 * 10 + if d[5] & 2 != 0 { 12 } else { 0 }
        };
        if sec > 59 || min > 59 || hour > 23 || !(1..=12).contains(&month) || day < 1 || yy > 99 {
            return;
        }
        let t = days_from_civil(1980 + yy, month as u32, day as u32) * 86400;
        if civil(t).month as i64 != month {
            return; // 2 月 31 日など
        }
        self.set(t + hour * 3600 + min * 60 + sec);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u32 = 0xE8A000;

    fn rtc() -> Rtc {
        let mut r = Rtc::new();
        r.fixed = Some(1_000_000_000); // 2001-09-09 01:46:40 UTC
        r.utc_offset = 0;
        r
    }

    fn put(r: &mut Rtc, reg: u32, v: u8, ns: u64) {
        r.write(BASE + reg * 2 + 1, v, ns);
    }

    fn get(r: &mut Rtc, reg: u32, ns: u64) -> u8 {
        r.read(BASE + reg * 2 + 1, ns) & 15
    }

    #[test]
    fn low_digit_first() {
        // 9 月 9 日から 10 月 10 日へ、下の桁から書く
        let mut r = rtc();
        for (reg, v) in [(7, 0), (8, 1), (9, 0), (10, 1)] {
            put(&mut r, reg, v, 0);
        }
        assert_eq!((get(&mut r, 8, 0), get(&mut r, 7, 0), get(&mut r, 10, 0), get(&mut r, 9, 0)), (1, 0, 1, 0));
        assert_eq!((get(&mut r, 5, 0), get(&mut r, 4, 0)), (0, 1));
    }

    #[test]
    fn stop_and_adjust() {
        let mut r = rtc();
        put(&mut r, 13, 0, 0);
        assert_eq!(get(&mut r, 0, 5_000_000_000), 0); // 40 秒のまま
        put(&mut r, 13, 9, 5_000_000_000);
        put(&mut r, 1, 1, 5_000_000_000); // 40 秒 → 次の分の 0 秒
        put(&mut r, 13, 8, 5_000_000_000);
        assert_eq!((get(&mut r, 1, 5_000_000_000), get(&mut r, 2, 5_000_000_000)), (0, 7));
        assert_eq!(get(&mut r, 0, 8_000_000_000), 3);
    }
}
