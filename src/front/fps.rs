//! 画面の隅に出す FPS（本体が 1 秒に何枚の画面を作ったか）の計測。
//! モニタの描き直しの回数ではないので、早送り中や、描き直しが間に合わないときも、本体の速さが分かる。

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 数える長さ
const SPAN: Duration = Duration::from_millis(1000);
/// 表示を変える間隔（数字がちらつかないように）
const HOLD: Duration = Duration::from_millis(500);
/// 新しい画面がこれだけ来なければ、止まっているとみなす
pub const STALE: Duration = Duration::from_millis(500);

#[derive(Default)]
pub struct FpsMeter {
    /// 画面が届いた時刻と、そこまでに本体が作った枚数
    times: VecDeque<(Instant, u64)>,
    shown: f32,
    at: Option<Instant>,
}

impl FpsMeter {
    /// 新しい画面が届いた。`count` は、本体がこれまでに作った枚数
    pub fn frame(&mut self, now: Instant, count: u64) {
        self.times.push_back((now, count));
        self.trim(now);
    }

    fn trim(&mut self, now: Instant) {
        while self.times.front().is_some_and(|t| now.saturating_duration_since(t.0) > SPAN) {
            self.times.pop_front();
        }
    }

    /// 表示する値
    pub fn value(&mut self, now: Instant) -> f32 {
        if self.at.is_some_and(|t| now.saturating_duration_since(t) < HOLD) {
            return self.shown;
        }
        self.trim(now);
        self.shown = match (self.times.front(), self.times.back()) {
            (Some(&a), Some(&b)) if b.0 > a.0 && now.saturating_duration_since(b.0) < STALE => b.1.saturating_sub(a.1) as f32 / (b.0 - a.0).as_secs_f32(),
            _ => 0.0,
        };
        self.at = Some(now);
        self.shown
    }
}

/// 画面に使う日本語のフォント。（中身、コレクションの中の番号）
pub fn jp_font() -> Option<(Vec<u8>, u32)> {
    let dir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:\\Windows")).join("Fonts");
    // （ファイル名、コレクションの中で使いたい番号）
    for (name, want) in [("YuGothM.ttc", 1u32), ("meiryo.ttc", 2), ("BIZ-UDGothicR.ttc", 0), ("msgothic.ttc", 0)] {
        let Ok(bytes) = std::fs::read(dir.join(name)) else {
            continue;
        };
        // TTC なら、入っているフォントの数を見て番号を決める
        let count = if bytes.len() >= 12 && &bytes[0..4] == b"ttcf" { u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) } else { 1 };
        return Some((bytes, if want < count { want } else { 0 }));
    }
    None
}

pub fn text(v: f32) -> String {
    format!("FPS {:.1}", v)
}

/// 文字の大きさ。`h` は画面の高さ
pub fn size(h: f32) -> f32 {
    (h / 36.0).clamp(14.0, 30.0)
}

/// 文字のふちの色。どんな絵の上でも読めるように、明るい文字には黒、暗い文字には白
pub fn edge([r, g, b]: [u8; 3]) -> [u8; 3] {
    if r as u32 * 3 + g as u32 * 6 + b as u32 > 1000 {
        [0; 3]
    } else {
        [255; 3]
    }
}

/// 録画に入れる FPS の文字。同じ値のあいだは、前に描いたものを使い回す
#[derive(Default)]
pub struct Label {
    /// 読んだフォント（読めなければ None）
    font: Option<Option<FontVec>>,
    last: Option<(u32, [u8; 3], String, Option<Arc<x68k::record::Stamp>>)>,
}

impl Label {
    /// `corner` は FPS_POS の番号（0 なら出さない）
    pub fn stamp(&mut self, corner: u32, color: [u8; 3], v: f32) -> Option<Arc<x68k::record::Stamp>> {
        if corner == 0 {
            return None;
        }
        let t = text(v);
        if let Some((c, k, s, st)) = &self.last {
            if *c == corner && *k == color && *s == t {
                return st.clone();
            }
        }
        let font = self.font.get_or_insert_with(|| {
            let jp = jp_font().and_then(|(b, i)| FontVec::try_from_vec_and_index(b, i).ok());
            // 日本語のフォントが無ければ、画面と同じく egui に入っているもの
            jp.or_else(|| eframe::egui::FontDefinitions::default().font_data.get("Ubuntu-Light").and_then(|d| FontVec::try_from_vec(d.font.to_vec()).ok()))
        });
        let st = font.as_ref().and_then(|f| draw(f, &t, size(x68k::record::OUT_H as f32), color)).map(|(w, h, rgba)| Arc::new(x68k::record::Stamp { corner, w, h, rgba }));
        self.last = Some((corner, color, t, st.clone()));
        st
    }
}

/// 文字を、ふち付きで描く。（幅、高さ、赤・緑・青・濃さ）
fn draw(font: &FontVec, t: &str, size: f32, color: [u8; 3]) -> Option<(usize, usize, Vec<u8>)> {
    let em = font.units_per_em()?;
    let f = font.as_scaled(PxScale::from(size * font.height_unscaled() / em));
    let wide: f32 = t.chars().map(|c| f.h_advance(f.glyph_id(c))).sum();
    let (w, h) = (wide.ceil() as usize + 4, f.height().ceil() as usize + 4);
    let mut a = vec![0f32; w * h];
    let mut x = 2.0;
    for c in t.chars() {
        let id = f.glyph_id(c);
        let g = id.with_scale_and_position(f.scale(), ab_glyph::point(x, 2.0 + f.ascent()));
        x += f.h_advance(id);
        if let Some(o) = font.outline_glyph(g) {
            let b = o.px_bounds();
            o.draw(|gx, gy, v| {
                let (px, py) = (b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32);
                if px >= 0 && py >= 0 && (px as usize) < w && (py as usize) < h {
                    let d = &mut a[py as usize * w + px as usize];
                    *d = (*d + v).min(1.0);
                }
            });
        }
    }
    let e = edge(color);
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let v = a[y * w + x];
            // ふちは、まわり 1 画素の中でいちばん濃いところ
            let mut n = 0f32;
            for yy in y.saturating_sub(1)..(y + 2).min(h) {
                for xx in x.saturating_sub(1)..(x + 2).min(w) {
                    n = n.max(a[yy * w + xx]);
                }
            }
            let n = n * (1.0 - v);
            for c in 0..3 {
                out.push((color[c] as f32 * v + e[c] as f32 * n).round() as u8);
            }
            out.push(((v + n) * 255.0).round() as u8);
        }
    }
    Some((w, h, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_for_recording() {
        let mut l = Label::default();
        assert!(l.stamp(0, [255; 3], 55.5).is_none());
        let a = l.stamp(4, [255, 230, 0], 55.46).unwrap();
        assert!(a.corner == 4 && a.w > 60 && a.w < 160 && a.h > 18 && a.h < 50 && a.rgba.len() == a.w * a.h * 4, "{} {}", a.w, a.h);
        // 文字の色とふちの色がある。色は濃さを超えない
        assert!(a.rgba.chunks(4).any(|p| p == [255, 230, 0, 255]) && a.rgba.chunks(4).any(|p| p == [0, 0, 0, 255]));
        assert!(a.rgba.chunks(4).all(|p| p[..3].iter().all(|&c| c as u16 <= p[3] as u16 + 1)));
        // 同じ値なら使い回し、値・色・場所が変われば描き直す
        assert!(Arc::ptr_eq(&a, &l.stamp(4, [255, 230, 0], 55.48).unwrap()));
        assert!(l.stamp(4, [255, 230, 0], 20.0).unwrap().rgba != a.rgba);
        assert_eq!(l.stamp(1, [0, 0, 160], 20.0).unwrap().corner, 1);
        assert_eq!((edge([0, 0, 160]), edge([255; 3])), ([255; 3], [0; 3]));
        // 大きな値や 0 でも落ちない
        for v in [0.0, 9999.9, f32::MAX, f32::NAN] {
            assert!(l.stamp(2, [255; 3], v).is_some());
        }
    }

    fn run(m: &mut FpsMeter, t: &mut Instant, step_us: u64, n: usize) -> f32 {
        run_by(m, t, step_us, n, 1)
    }

    /// 1 回に `by` 枚ずつ進む（早送りで、描き直しより速く画面ができるとき）
    fn run_by(m: &mut FpsMeter, t: &mut Instant, step_us: u64, n: usize, by: u64) -> f32 {
        let mut v = 0.0;
        let mut c = m.times.back().map_or(0, |x| x.1);
        for _ in 0..n {
            *t += Duration::from_micros(step_us);
            c += by;
            m.frame(*t, c);
            v = m.value(*t);
        }
        v
    }

    #[test]
    fn measures_and_follows_changes() {
        let (mut m, mut t) = (FpsMeter::default(), Instant::now());
        // まだ 1 枚も出していない
        assert_eq!(m.value(t), 0.0);
        // 31kHz の画面（約 55.5 枚）
        let v = run(&mut m, &mut t, 18_030, 120);
        assert!((v - 55.46).abs() < 0.2, "{v}");
        // 遅くなったら、1 秒半のうちに追いつく
        let v = run(&mut m, &mut t, 50_000, 30);
        assert!((v - 20.0).abs() < 0.3, "{v}");
        // 4 倍の早送り。描き直しは約 60 回でも、できた枚数を数える
        let v = run_by(&mut m, &mut t, 18_030, 120, 4);
        assert!((v - 221.9).abs() < 1.0, "{v}");
    }

    #[test]
    fn stops_and_restarts() {
        let (mut m, mut t) = (FpsMeter::default(), Instant::now());
        run(&mut m, &mut t, 18_030, 120);
        // 一時停止したら 0 になり、再開しても、止まっていた時間に引きずられない
        t += Duration::from_secs(5);
        assert_eq!(m.value(t), 0.0);
        let v = run(&mut m, &mut t, 18_030, 60);
        assert!((v - 55.46).abs() < 0.3, "{v}");
    }

    #[test]
    fn same_time_frames_do_not_divide_by_zero() {
        let (mut m, t) = (FpsMeter::default(), Instant::now());
        m.frame(t, 1);
        m.frame(t, 2);
        assert_eq!(m.value(t), 0.0);
        // 時計が戻ったように見えても落ちない
        m.frame(t - Duration::from_millis(1).min(t.elapsed()), 0);
        assert!(m.value(t + Duration::from_secs(1)).is_finite());
    }
}
