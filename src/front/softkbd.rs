//! ソフトウェアキーボード。X68000 の配列のキーボードの絵（tools\softkbd.py で描く）の上で、キーをマウスで押す。

use eframe::egui::{self, Color32, Pos2, Rect};

include!("softkbd_keys.rs");

static PNG: &[u8] = include_bytes!("softkbd.png");

/// LED のあるキー：(スキャンコード, LED のビット, 緑か)。ビットは本体のキーボードの LED と同じ並び
pub const LEDS: [(u8, u8, bool); 7] = [
    (0x5A, 0, false), // かな
    (0x5B, 1, false), // ローマ字
    (0x5C, 2, false), // コード入力
    (0x5D, 3, false), // CAPS
    (0x5E, 4, false), // INS
    (0x5F, 5, true),  // ひらがな
    (0x60, 6, true),  // 全角
];

/// 押したままにできるキー（SHIFT、CTRL、OPT.1、OPT.2）
pub fn is_modifier(code: u8) -> bool {
    (0x70..=0x73).contains(&code)
}

/// 絵を読み込む（透明つき）
pub fn image() -> egui::ColorImage {
    let mut dec = png::Decoder::new(PNG);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().expect("softkbd.png");
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).expect("softkbd.png");
    let (w, h) = (info.width as usize, info.height as usize);
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => buf[..w * h * 4].to_vec(),
        png::ColorType::Rgb => buf[..w * h * 3].chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        _ => vec![0; w * h * 4],
    };
    egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba)
}

/// 窓の中の位置（rect は絵を描いた範囲）にあるキー
pub fn key_at(rect: Rect, p: Pos2) -> Option<u8> {
    let (sx, sy) = (rect.width() / IMG_W, rect.height() / IMG_H);
    let (x, y) = ((p.x - rect.left()) / sx, (p.y - rect.top()) / sy);
    KEYS.iter().find(|k| x >= k.1 && x < k.1 + k.3 && y >= k.2 && y < k.2 + k.4).map(|k| k.0)
}

/// 絵の上の範囲を、窓の中の範囲に直す
fn place(rect: Rect, k: &(u8, f32, f32, f32, f32)) -> Rect {
    let (sx, sy) = (rect.width() / IMG_W, rect.height() / IMG_H);
    Rect::from_min_size(egui::pos2(rect.left() + k.1 * sx, rect.top() + k.2 * sy), egui::vec2(k.3 * sx, k.4 * sy))
}

/// 押されているキーと LED を、絵の上に重ねて描く。
/// `pressed` は本体のキーボードの状態（ビット n がスキャンコード n）、`held` は押したままにしているキー。
pub fn paint_overlay(painter: &egui::Painter, rect: Rect, pressed: u128, held: u128, leds: u8) {
    let s = rect.width() / IMG_W;
    for k in KEYS.iter() {
        let r = place(rect, k);
        let bit = 1u128 << k.0;
        if (pressed | held) & bit != 0 {
            // 押されているキー：明るい色を重ねて、縁を光らせる。押したままのキーは色を変える
            let (fill, edge) = if held & bit != 0 {
                (Color32::from_rgba_unmultiplied(255, 190, 70, 96), Color32::from_rgb(255, 205, 110))
            } else {
                (Color32::from_rgba_unmultiplied(110, 190, 255, 104), Color32::from_rgb(150, 215, 255))
            };
            let r2 = r.shrink(1.0 * s);
            painter.rect_filled(r2, 4.0 * s, fill);
            painter.rect_stroke(r2, 4.0 * s, egui::Stroke::new((1.6 * s).max(1.0), edge), egui::StrokeKind::Inside);
        }
    }
    for (code, bit, green) in LEDS {
        if leds & (1 << bit) == 0 {
            continue;
        }
        let Some(k) = KEYS.iter().find(|k| k.0 == code) else { continue };
        let r = place(rect, k);
        // 実物と同じく、キーの手前の斜面の真ん中にある縦長の窓。点くと窓全体がその色で光り、真ん中が少し明るい
        let (w, h) = (r.width() * 0.19, r.height() * 0.30);
        // ランプは全体に少し下げる（絵の窓の位置に合わせる）
        let (dx, dy) = (0.0, 0.07 * r.height());
        let c = egui::pos2(r.center().x + dx, r.bottom() - h * 0.5 - 0.5 * s + dy);
        let (body, hot, glow) = if green {
            (Color32::from_rgb(96, 228, 60), Color32::from_rgb(190, 255, 140), Color32::from_rgb(70, 220, 40))
        } else {
            (Color32::from_rgb(250, 44, 28), Color32::from_rgb(255, 150, 110), Color32::from_rgb(255, 40, 24))
        };
        for (grow, alpha) in [(3.0, 22u8), (1.8, 44), (0.8, 80)] {
            let g = Rect::from_center_size(c, egui::vec2(w + grow * 2.0 * s, h + grow * 2.0 * s));
            painter.rect_filled(g, (1.0 + grow) * s, Color32::from_rgba_unmultiplied(glow.r(), glow.g(), glow.b(), alpha));
        }
        painter.rect_filled(Rect::from_center_size(c, egui::vec2(w, h)), 1.0 * s, body);
        // 真ん中へ向かって少しずつ明るくする
        for (k, alpha) in [(0.8, 40u8), (0.6, 50), (0.4, 60)] {
            painter.rect_filled(Rect::from_center_size(c, egui::vec2(w * k, h * k)), 1.5 * s, Color32::from_rgba_unmultiplied(hot.r(), hot.g(), hot.b(), alpha));
        }
    }
}
