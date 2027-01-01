//! X68000 エミュレータの画面（ウィンドウ、メニュー、設定）。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod front;

use eframe::egui;
use egui::text::LayoutJob;
use egui::{Align, Align2, Color32, CornerRadius, FontId, Frame, Margin, Rect, RichText, Sense, Stroke, TextFormat, TextureHandle, TextureOptions};
use front::audio::{self, AudioOut, AudioShared};
use x68k::bus::Accel;
use front::config::{self, Settings, SettingsSaver, HD_SLOTS};
use front::emu::{self, Cmd, Shared, Status};
use front::input::{self, InputShared};
use front::joy::{self, Held, PadRaw};
use front::{midi_in, midi_out};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BAR_BG: Color32 = Color32::from_rgb(24, 26, 31);
const TEXT_DIM: Color32 = Color32::from_rgb(140, 146, 160);
const TEXT: Color32 = Color32::from_rgb(222, 226, 235);
const ACCENT: Color32 = Color32::from_rgb(86, 156, 235);
const LED_OFF: Color32 = Color32::from_rgb(72, 76, 88);
const LED_GREEN: Color32 = Color32::from_rgb(84, 220, 124);
const LED_RED: Color32 = Color32::from_rgb(255, 88, 72);

const MODELS: [(&str, &str); 4] = [("x68000", "X68000"), ("xvi", "X68000 XVI"), ("compact", "X68000 Compact"), ("x68030", "X68030")];
/// 「新規…」で作る SCSI のディスクの大きさの選択肢（MB）
const NEW_SCSI_SIZES_MB: [u32; 11] = [10, 20, 40, 80, 100, 200, 300, 500, 1024, 2048, 4096];
const FD_EXTS: [&str; 9] = ["xdf", "hdm", "dim", "d88", "88d", "d68", "2hd", "img", "fs"];
const MO_EXTS: [&str; 2] = ["mos", "mo"];
const HD_EXTS: [&str; 3] = ["hds", "hdf", "hdd"];
const CD_EXTS: [&str; 5] = ["iso", "cue", "bin", "ccd", "img"];

/// CD-ROM のイメージかどうか。IMG はフロッピーのイメージにも使う拡張子なので、大きさで見分ける。
fn is_cd_image(p: &Path) -> bool {
    let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if ext == "img" {
        return std::fs::metadata(p).map(|m| m.len() > 8 << 20).unwrap_or(false);
    }
    CD_EXTS.contains(&ext.as_str())
}
/// ステートのファイルの拡張子
const STATE_EXT: &str = "x68s";

/// 落とされたファイルがフロッピーのイメージかどうか（ステート・CD-ROM・ハードディスクのどれでもないもの）
fn is_floppy_drop(p: &Path) -> bool {
    let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    ext != STATE_EXT && !is_cd_image(p) && !MO_EXTS.contains(&ext.as_str()) && !HD_EXTS.contains(&ext.as_str())
}

/// マウスカーソルの位置（画面全体が基準、egui のポイント）。
/// ファイルをドラッグしているあいだはウィンドウに位置が届かないので、Windows に聞く。
fn cursor_screen_pos(ctx: &egui::Context) -> Option<egui::Pos2> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut p = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut p) } == 0 {
        return None;
    }
    let ppp = ctx.pixels_per_point();
    Some(egui::pos2(p.x as f32 / ppp, p.y as f32 / ppp))
}

fn model_name(key: &str) -> &'static str {
    MODELS.iter().find(|(k, _)| *k == key).map(|(_, n)| *n).unwrap_or("X68000")
}

fn main() -> eframe::Result {
    let base = config::base_dir();
    install_crash_report(base.clone());
    let (mut settings, broken) = Settings::load(&base);
    let mut notices = Vec::new();
    // 書けない場所に置かれていたら、終わるときまで待たずに、始めに知らせる（結果は App::update で見る）
    let saver = SettingsSaver::new(&base);
    saver.request(&settings);
    if broken {
        notices.push(format!("設定ファイル（{}）を読めないので、初期の設定で始めました\n元のファイルは「{}」に残してあります", config::SETTINGS_FILE, config::SETTINGS_BROKEN));
    }
    // 引数にディスクイメージを書くと、ドライブ 0・1 に入れて起動する。CD-ROM のイメージは CD-ROM ドライブに入れる。
    let mut fd: [Option<PathBuf>; 2] = [None, None];
    let mut next = 0;
    let mut any_arg = false;
    for a in std::env::args_os().skip(1) {
        any_arg = true;
        let p = PathBuf::from(a);
        if is_cd_image(&p) {
            settings.cd = p.to_string_lossy().to_string();
        } else if next < 2 {
            fd[next] = Some(p);
            next += 1;
        }
    }
    // 引数が無ければ、前回の終了時に入っていたディスクを入れ直す
    if !any_arg {
        for (i, p) in settings.fd.iter().take(2).enumerate() {
            if !p.is_empty() && Path::new(p).is_file() {
                fd[i] = Some(PathBuf::from(p));
            }
        }
    }
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("TwinX68")
        .with_inner_size([config::WINDOW_SIZE[0], config::WINDOW_SIZE[1]])
        .with_min_inner_size(MIN_WINDOW)
        .with_icon(make_icon())
        // ソフトウェアキーボードのウィンドウを透明にできるように（本体のウィンドウは全面を塗るので見た目は変わらない）
        .with_transparent(true)
        .with_drag_and_drop(true);
    // 動作確認用。X68K_UI_POS=x,y で、その位置にフォーカスを取らずに開く。
    if let Some((x, y)) = std::env::var("X68K_UI_POS").ok().and_then(|v| {
        let (x, y) = v.split_once(',')?;
        Some((x.trim().parse::<f32>().ok()?, y.trim().parse::<f32>().ok()?))
    }) {
        viewport = viewport.with_position([x, y]).with_active(false);
    }
    let options = eframe::NativeOptions {
        viewport,
        vsync: true,
        // 本体の画面の色をそのまま出す（入れると、全体に明るさ 1 段分のざらつきが足される）
        dithering: false,
        ..Default::default()
    };
    let r = eframe::run_native("TwinX68", options, Box::new(move |cc| {
        let mut app = App::new(cc, base, settings, saver, fd);
        for n in notices {
            app.toast(n);
        }
        Ok(Box::new(app))
    }));
    if let Err(e) = &r {
        // 画面を作れないと、何も出ないまま終わってしまうので知らせる
        message_box(&format!("TwinX68 の画面を開けません。\nグラフィックドライバが OpenGL に対応しているか確かめてください。\n\n{}", e));
    }
    r
}

const NOT_WRITABLE: &str = "設定を保存できません\nTwinX68 を、書き込めるフォルダ（Program Files 以外）に置いてください";

/// プログラムの誤りで止まったとき、場所を crash.txt に書いて知らせる（何も言わずに固まるのを防ぐ）
fn install_crash_report(base: PathBuf) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("?").to_string();
        // 場所は、組み立てた PC のフォルダ名を出さないように、ファイル名と行だけにする
        let at = info.location().map(|l| format!("{}:{}", l.file().rsplit(['/', '\\']).next().unwrap_or(""), l.line())).unwrap_or_default();
        let why = info.payload().downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| info.payload().downcast_ref::<String>().cloned()).unwrap_or_default();
        let text = format!("TwinX68 {}\n{} / {}\n{}\n", env!("CARGO_PKG_VERSION"), name, at, why);
        let saved = std::fs::write(base.join("crash.txt"), &text).is_ok();
        // ネットワークなどの補助の処理が止まっただけなら、本体は動き続けるので記録だけにする
        if name == "main" || name == "emulator" {
            let tail = if saved { "同じ内容を crash.txt に書きました。" } else { "" };
            message_box(&format!("TwinX68 の中で誤りが起きて、止まりました。\n終了して、起動し直してください。{}\n\n{}", tail, text));
        }
    }));
}

/// Windows の標準の窓で知らせる（自分の画面を出せないとき用）
fn message_box(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let w = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    unsafe {
        MessageBoxW(std::ptr::null_mut(), w(text).as_ptr(), w("TwinX68").as_ptr(), MB_OK | MB_ICONERROR);
    }
}

/// RGBA の絵を PNG で保存する（確認用）
fn save_rgba(path: &Path, w: u32, h: u32, rgba: &[u8]) {
    if let Ok(f) = std::fs::File::create(path) {
        let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        if let Ok(mut wr) = enc.write_header() {
            let _ = wr.write_image_data(rgba);
        }
    }
}

fn make_icon() -> egui::IconData {
    // 128×128 の RGBA。ユーザーが Gemini で作った本体の画像から、背景とロゴを消したもの（build\icon と同じ絵）
    egui::IconData { rgba: include_bytes!("icon128.rgba").to_vec(), width: 128, height: 128 }
}

/// 窓の題名の左とタスクバーのアイコンを、exe に入れた大きさ別の絵（build\icon）から選んで付ける。
/// 入っていない exe（seticon.py をかける前）では何もしない（make_icon の絵のまま）。
fn set_window_icons() {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    unsafe extern "system" fn each(w: HWND, _: isize) -> i32 {
        let mut title = [0u16; 16];
        let n = GetWindowTextW(w, title.as_mut_ptr(), title.len() as i32);
        if n > 0 && String::from_utf16_lossy(&title[..n as usize]) == "TwinX68" {
            for (kind, cx, cy) in [(ICON_SMALL, SM_CXSMICON, SM_CYSMICON), (ICON_BIG, SM_CXICON, SM_CYICON)] {
                let i = LoadImageW(GetModuleHandleW(std::ptr::null()), 1 as *const u16, IMAGE_ICON, GetSystemMetrics(cx), GetSystemMetrics(cy), LR_SHARED);
                if !i.is_null() {
                    SendMessageW(w, WM_SETICON, kind as usize, i as isize);
                }
            }
        }
        1
    }
    unsafe {
        EnumThreadWindows(GetCurrentThreadId(), Some(each), 0);
    }
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some((bytes, index)) = front::fps::jp_font() {
        let mut data = egui::FontData::from_owned(bytes);
        data.index = index;
        fonts.font_data.insert("jp".to_owned(), Arc::new(data));
        fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "jp".to_owned());
        fonts.families.entry(egui::FontFamily::Monospace).or_default().push("jp".to_owned());
    }
    ctx.set_fonts(fonts);
}

fn setup_style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BAR_BG;
    v.window_fill = Color32::from_rgb(30, 32, 39);
    v.window_stroke = Stroke::new(1.0_f32, Color32::from_rgb(58, 62, 74));
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(8);
    v.extreme_bg_color = Color32::from_rgb(18, 19, 23);
    v.selection.bg_fill = Color32::from_rgb(52, 104, 176);
    v.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.hyperlink_color = ACCENT;
    v.override_text_color = Some(TEXT);
    let r = CornerRadius::same(7);
    v.widgets.noninteractive.corner_radius = r;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(52, 56, 66));
    v.widgets.inactive.corner_radius = r;
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(40, 43, 52);
    v.widgets.inactive.bg_fill = Color32::from_rgb(52, 56, 68);
    v.widgets.inactive.bg_stroke = Stroke::NONE;
    v.widgets.hovered.corner_radius = r;
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(54, 58, 71);
    v.widgets.hovered.bg_fill = Color32::from_rgb(66, 71, 86);
    v.widgets.hovered.bg_stroke = Stroke::NONE;
    v.widgets.hovered.expansion = 0.0;
    v.widgets.active.corner_radius = r;
    v.widgets.active.weak_bg_fill = Color32::from_rgb(64, 69, 84);
    v.widgets.active.bg_stroke = Stroke::NONE;
    v.widgets.active.expansion = 0.0;
    v.widgets.open.corner_radius = r;
    v.widgets.open.weak_bg_fill = Color32::from_rgb(54, 58, 71);
    v.widgets.open.bg_stroke = Stroke::NONE;
    ctx.set_visuals(v);
    ctx.style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 7.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        s.spacing.menu_margin = Margin::same(8);
        s.spacing.window_margin = Margin::same(18);
        s.spacing.slider_width = 180.0;
        s.spacing.combo_width = 180.0;
        s.spacing.interact_size.y = 26.0;
        use egui::TextStyle::*;
        s.text_styles.insert(Body, FontId::proportional(14.0));
        s.text_styles.insert(Button, FontId::proportional(14.0));
        s.text_styles.insert(Small, FontId::proportional(11.5));
        s.text_styles.insert(Heading, FontId::proportional(18.0));
    });
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
}

/// メニューから選んだあと、画面を描き終えてから実行すること（ダイアログを開くもの）
enum Action {
    OpenFd(usize),
    OpenCd,
    OpenMo,
    NewMo(u32, u64),
    NewFd(usize),
    PickHd(usize),
    PickHostDir(usize),
    NewHd(usize),
    PickBios,
    PickCapture,
    SaveStateFile,
    LoadStateFile,
}

/// ウィンドウの最小の大きさ
const MIN_WINDOW: [f32; 2] = [620.0, 420.0];
/// 設定のパネルの幅
const SETTINGS_W: f32 = 600.0;
/// 設定画面のタブ
const SETTINGS_TABS: [&str; 6] = ["本体", "拡張ボード", "ディスク", "音", "ジョイスティック", "画面と操作"];

struct App {
    base: PathBuf,
    settings: Settings,
    /// 設定画面で編集中の内容
    edit: Settings,
    show_settings: bool,
    /// 設定画面で開いているタブ（SETTINGS_TABS の番号）と、ジョイスティックのタブで見ているほう（0・1）
    settings_tab: usize,
    joy_tab: usize,
    /// MO の欄の分、窓の最小の幅を広げてあるか
    bar_wide: bool,
    /// 設定画面が別のウィンドウになっているか（できない環境では、本体のウィンドウの中に出す）
    settings_detached: bool,
    /// 設定のウィンドウにフォーカスがあるか
    settings_focused: bool,
    /// 設定のウィンドウの位置（画面の座標）。閉じても覚えておく
    settings_pos: Option<egui::Pos2>,
    /// 開いているあいだの、いまの位置（閉じるときに settings_pos へ写す。毎フレーム位置を指定し直すと、窓がひとりでに動いてしまう）
    settings_now: Option<egui::Pos2>,
    /// 設定のウィンドウを前に出す
    settings_raise: bool,
    /// 設定のウィンドウを本体の右に付けているか（最大化・全画面のときは付けない）
    settings_docked: bool,
    /// 前のフレームの設定のウィンドウの位置
    settings_prev: Option<egui::Pos2>,
    /// 本体を設定のウィンドウに合わせて動かした直後の、待ちフレーム数
    settings_wait: u8,
    /// 設定を開いたときに本体のウィンドウを広げた幅（閉じるときに戻す。広げていなければ 0）
    settings_grew: f32,
    /// ソフトウェアキーボードを出すために本体のウィンドウを下へ広げた高さ（0 なら広げていない）
    kbd_grew: f32,
    /// 最後に押した場所が設定の中だった
    settings_owns: bool,
    /// 新規に作るハードディスクの種類（true なら SASI）と、SASI の大きさ
    new_hd_sasi: bool,
    new_sasi_mb: u32,
    /// Human68k のシステムディスクが見つかったか（新規のディスクをフォーマット済みで作れるか）。設定を開いたときに調べる
    format_ready: bool,
    /// ソフトウェアキーボードの写真
    kbd_tex: Option<egui::TextureHandle>,
    /// ソフトウェアキーボードのウィンドウにフォーカスがあるか
    kbd_focused: bool,
    /// ソフトウェアキーボードを付ける位置（画面の座標。本体のウィンドウの真下）。OS から聞いたいまの位置は kbd_now に持つ
    kbd_pos: Option<egui::Pos2>,
    kbd_now: Option<egui::Pos2>,
    /// マウスで押しているキー
    kbd_down: Option<u8>,
    /// 押したままにしているキー（ビット n がスキャンコード n）と、そのうち次のキーを離したら戻すもの
    kbd_held: u128,
    kbd_oneshot: u128,
    /// 押した表示を少し残すキーと、押した時刻
    kbd_flash: Option<(u8, Instant)>,
    /// 右クリックのメニューが出ているか、どのキーの上で開いたか
    kbd_menu: bool,
    kbd_menu_key: Option<u8>,
    new_hd_mb: u32,
    midi_devices: Vec<String>,
    midi_in_devices: Vec<String>,

    tx: Sender<Cmd>,
    shared: Arc<Shared>,
    audio: Arc<AudioShared>,
    _audio_out: Option<AudioOut>,
    input: Arc<InputShared>,
    emu_thread: Option<std::thread::JoinHandle<()>>,

    status: Status,
    tex: Option<TextureHandle>,
    tex_serial: u64,
    tex_smooth: bool,
    /// 画面の隅に出す FPS と、最後に新しい画面が届いた時刻、エミュレータへ最後に伝えた場所と色
    fps: f32,
    fps_at: Option<Instant>,
    sent_fps: (u32, String),
    toasts: Vec<(String, Instant)>,
    saver: SettingsSaver,
    /// 設定ファイルに書けなかったことを知らせ済み
    save_failed: bool,
    /// エミュレータの画面を出している領域（知らせをこの中に出す）
    view_rect: Rect,
    view_extra: egui::Vec2,
    /// いまのウィンドウが合わせてある、画面の出し方（settings.dot_scale が変わったら合わせ直す）
    dot_now: u32,
    /// 絵の場所がちょうどの大きさになるまで、ウィンドウの大きさを直す残りの回数
    dot_fit: u32,
    pending: Option<Action>,

    captured: bool,
    /// 上のバーの右側（ボタンの並び）の幅。前のコマで測ったもの
    bar_right_w: f32,
    fullscreen: bool,
    /// マウスカーソルを見せているか（X68000 のマウスとして使っているあいだの分は含まない）
    cursor_shown: bool,
    /// カーソルを消すために自分で ShowCursor(FALSE) を呼んだ回数。見せるときに同じ数だけ戻す
    cursor_hides: u32,
    /// 一時停止（自分で止めたもの）と早送り
    paused: bool,
    fast: bool,
    /// エミュレータへ最後に伝えた、一時停止と速さ
    sent_pause: bool,
    sent_rate: f32,
    kbd_was_on: bool,
    gilrs: Option<gilrs::Gilrs>,
    joy: [Held; 2],
    /// エミュレータへ最後に伝えた、コントローラの種類
    sent_kind: [x68k::joyport::PadKind; 2],
    /// つながっているゲームパッドの名前（つないだ順。同じ名前には番号を足す）
    pad_names: Vec<String>,
    /// ジョイスティック 1・2 がいま使っているパッドの名前
    port_pad: [Option<String>; 2],
    /// そのパッドで押しているボタン（joy::PAD_BUTTONS の並びのビット）
    pad_pressed: [u16; 2],
    /// 巻き戻しからの再開に使ったボタンを、本体へ渡さないためのもの
    pad_gate: [joy::ResumeGate; 2],
    /// そのパッドの十字キーと左スティックの方向
    pad_dir: [u8; 2],
    /// パッドで押している、エミュレータの操作（joy::EMU_ACTIONS の並びのビット）
    pad_emu: u8,

    /// 巻き戻し中なら、見せている時点（何秒前か）と、最後にエミュレータへ伝えた時刻
    rew_pos: Option<f32>,
    rew_sent: Instant,
    /// 巻き戻しのボタンやキーで動かしているなら、その向き（1 が過去へ）と、押し始めた時刻
    rew_move: Option<(i8, Instant)>,
    /// 再開したあと、巻き戻しのボタンをいったん離すまで待つ
    rew_block: bool,
    /// 再開のキーを押した回数のうち、もう見たもの
    rew_hits: u32,
    /// エミュレータへ最後に伝えた、巻き戻しの記録をするか
    rew_told: bool,
    /// 全画面の巻き戻し中に、マウスが動いたかを見る
    rew_mouse: MouseWatch,
    /// 割り当てるキーを待っているなら、巻き戻し（true）か再開（false）か
    key_wait: Option<bool>,
    script: Option<UiScript>,
}

/// スライダーを置く。つまみや数値を押すとキーボードの的になり、← → で 1 目盛りずつ動かせる
/// （押しっぱなしで続けて動く。Tab キーで選んでも同じ）。egui のスライダーは、そのままだと Tab で選んだときしか
/// キーを受けない。
fn kb_slider(ui: &mut egui::Ui, enabled: bool, slider: egui::Slider<'_>) -> egui::Response {
    let r = ui.add_enabled(enabled, slider);
    if enabled && r.is_pointer_button_down_on() && !r.has_focus() {
        r.request_focus();
    }
    r
}

/// 動作確認用の操作の再生。環境変数 X68K_UI_SCRIPT に
/// 「ミリ秒:click:x,y;ミリ秒:move:x,y;ミリ秒:scroll:dy;ミリ秒:settings;ミリ秒:key:shift+F11;ミリ秒:size:幅,高さ;ミリ秒:fakefull;ミリ秒:shot:保存先」のように書くと、その時刻に操作する。
struct UiScript {
    start: Instant,
    steps: std::collections::VecDeque<(u64, UiStep)>,
    release: Option<egui::Pos2>,
    open_settings: bool,
    /// 全画面のつもりで描く（本当の全画面にはしない）
    fake_full: bool,
    /// ウィンドウをこの大きさにする
    resize: Option<(f32, f32)>,
    /// ファイルを落とす位置（ウィンドウの幅に対する割合）。本物のカーソルの代わりに使う。
    drop_x: Option<f32>,
    /// ファイルをウィンドウの上に持ってきているつもりで描く
    hover: Vec<PathBuf>,
    /// ウィンドウの絵の保存先（頼んだ順）
    shots: std::collections::VecDeque<PathBuf>,
    /// 設定のウィンドウを、この位置まで下へ送って描く（別のウィンドウには操作を送れないので）
    settings_scroll: Option<f32>,
    /// ソフトウェアキーボードを接続・切断する
    toggle_kbd: bool,
    /// ソフトウェアキーボードへの操作（0 押す、1 離す、2 右クリック。位置は写真の画素）
    kbd_ev: std::collections::VecDeque<(u8, f32, f32)>,
    /// 本体（0）か設定（1）のウィンドウを、この位置へ動かす（画面の座標）
    win_move: Option<(u8, f32, f32)>,
    /// 本体と設定のウィンドウの位置を標準エラーへ出す
    pos_dump: bool,
    /// パッド 1 のつもりにするボタンと方向
    pad: Option<(u16, u8)>,
}

enum UiStep {
    /// リセットする／いまの設定のまま電源を入れ直す
    Reset,
    Restart,
    Click(f32, f32),
    Move(f32, f32),
    /// 左ボタンを押す・離す（つかんで動かす操作の確認用）
    Press(f32, f32),
    Release(f32, f32),
    /// いまのポインタの位置で、縦に回す（ポイント）
    Scroll(f32),
    Settings,
    /// ソフトウェアキーボードの接続・切断と、キーボードの上での操作
    SoftKbd,
    KbdEv(u8, f32, f32),
    FakeFull,
    /// 設定のウィンドウを下へ送る（ポイント）
    SettingsScroll(f32),
    /// 設定画面のタブを開く（ジョイスティックは 4 が 1、14 が 2）
    SettingsTab(usize),
    Size(f32, f32),
    /// 本体のウィンドウ・設定のウィンドウを動かす（画面の座標）。設定のほうは、利用者がつかんで動かしたのと同じ扱い
    WinPos(f32, f32),
    SetPos(f32, f32),
    /// 2 つのウィンドウの位置を標準エラーへ出す
    PosDump,
    /// F11 か F12 を押す（Shift・Ctrl・Alt つきかどうか）
    Key(egui::Key, egui::Modifiers),
    /// クリップボードの代わりに、この文字を打ち込む
    Type(String),
    /// X68000 のキーを短く押す（キーコード）、ジョイスティック 1 のボタン（ビット、押す・離す）、マウスの左ボタン
    XKey(u8),
    JKey(u8, bool),
    MBtn(bool),
    /// 巻き戻しのキーを押す・離す、再開のキーを押す、パッド 1 のボタン（joy::PAD_BUTTONS のビット）と方向
    RewKey(bool),
    ResumeKey,
    Pad(u16, u8),
    Fd(usize, PathBuf),
    /// ファイルを落とす。横の位置（0〜1）と、「|」で区切ったパス
    Drop(f32, Vec<PathBuf>),
    /// ファイルをウィンドウの上に持ってくる（落とすまで）
    Hover(f32, Vec<PathBuf>),
    /// ウィンドウの絵（上の帯やメニューも含む）を PNG で保存する
    Shot(PathBuf),
}

impl UiScript {
    fn from_env() -> Option<UiScript> {
        let text = std::env::var("X68K_UI_SCRIPT").ok()?;
        let mut steps = std::collections::VecDeque::new();
        for part in text.split(';') {
            let f: Vec<&str> = part.trim().split(':').collect();
            if f.len() < 2 {
                continue;
            }
            let Ok(at) = f[0].parse::<u64>() else {
                continue;
            };
            let xy = |s: &str| -> Option<(f32, f32)> {
                let (x, y) = s.split_once(',')?;
                Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
            };
            let step = match (f[1], f.get(2).and_then(|s| xy(s))) {
                ("click", Some((x, y))) => UiStep::Click(x, y),
                ("move", Some((x, y))) => UiStep::Move(x, y),
                ("press", Some((x, y))) => UiStep::Press(x, y),
                ("release", Some((x, y))) => UiStep::Release(x, y),
                ("settings", _) => UiStep::Settings,
                ("softkbd", _) => UiStep::SoftKbd,
                ("kpress", Some((x, y))) => UiStep::KbdEv(0, x, y),
                ("krelease", Some((x, y))) => UiStep::KbdEv(1, x, y),
                ("kright", Some((x, y))) => UiStep::KbdEv(2, x, y),
                ("sscroll", _) => UiStep::SettingsScroll(f.get(2).and_then(|v| v.trim().parse().ok()).unwrap_or(0.0)),
                ("tab", _) => UiStep::SettingsTab(f.get(2).and_then(|v| v.trim().parse().ok()).unwrap_or(0)),
                ("fakefull", _) => UiStep::FakeFull,
                ("size", Some((w, h))) => UiStep::Size(w, h),
                ("winpos", Some((x, y))) => UiStep::WinPos(x, y),
                ("setpos", Some((x, y))) => UiStep::SetPos(x, y),
                ("posdump", _) => UiStep::PosDump,
                ("reset", _) => UiStep::Reset,
                ("restart", _) => UiStep::Restart,
                ("key", _) => {
                    let name = f.get(2).map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
                    let mods = egui::Modifiers { shift: name.starts_with("shift+"), ctrl: name.starts_with("ctrl+"), alt: name.starts_with("alt+"), ..Default::default() };
                    match name.rsplit('+').next().unwrap_or("") {
                        "left" => UiStep::Key(egui::Key::ArrowLeft, mods),
                        "right" => UiStep::Key(egui::Key::ArrowRight, mods),
                        "f11" => UiStep::Key(egui::Key::F11, mods),
                        "f12" => UiStep::Key(egui::Key::F12, mods),
                        "enter" => UiStep::Key(egui::Key::Enter, mods),
                        _ => continue,
                    }
                }
                ("shot", _) if f.len() >= 3 => UiStep::Shot(PathBuf::from(f[2..].join(":"))),
                ("xkey", _) => match f.get(2).and_then(|v| u8::from_str_radix(v.trim(), 16).ok()) {
                    Some(c) => UiStep::XKey(c),
                    None => continue,
                },
                ("jkey", _) => match f.get(2).and_then(|v| u8::from_str_radix(v.trim(), 16).ok()) {
                    Some(b) => UiStep::JKey(b, f.get(3).map(|v| v.trim() == "1").unwrap_or(false)),
                    None => continue,
                },
                // 「fd:ドライブ:パス」＝そのドライブにディスクを入れる（排出しないまま入れ替えを待つソフト用）
                ("fd", _) if f.len() >= 4 => UiStep::Fd(f[2].trim().parse().unwrap_or(0), PathBuf::from(f[3..].join(":"))),
                ("rewkey", _) => UiStep::RewKey(f.get(2).map(|v| v.trim() == "1").unwrap_or(false)),
                ("resumekey", _) => UiStep::ResumeKey,
                ("pad", _) => UiStep::Pad(f.get(2).and_then(|v| u16::from_str_radix(v.trim(), 16).ok()).unwrap_or(0), f.get(3).and_then(|v| u8::from_str_radix(v.trim(), 16).ok()).unwrap_or(0)),
                ("mbtn", _) => UiStep::MBtn(f.get(2).map(|v| v.trim() == "1").unwrap_or(false)),
                ("type", _) => UiStep::Type(f[2..].join(":").replace("\\n", "\n")),
                ("drop", _) | ("hover", _) if f.len() >= 4 => {
                    let Ok(x) = f[2].trim().parse::<f32>() else {
                        continue;
                    };
                    let paths: Vec<PathBuf> = f[3..].join(":").split('|').map(PathBuf::from).collect();
                    if f[1] == "drop" {
                        UiStep::Drop(x, paths)
                    } else {
                        UiStep::Hover(x, paths)
                    }
                }
                ("scroll", _) => match f.get(2).and_then(|s| s.trim().parse().ok()) {
                    Some(dy) => UiStep::Scroll(dy),
                    None => continue,
                },
                _ => continue,
            };
            steps.push_back((at, step));
        }
        Some(UiScript { start: Instant::now(), steps, release: None, open_settings: false, fake_full: false, resize: None, drop_x: None, hover: Vec::new(), shots: Default::default(), settings_scroll: None, toggle_kbd: false, kbd_ev: Default::default(), win_move: None, pos_dump: false, pad: None })
    }
}

impl App {
    /// 動作確認用。環境変数 X68K_UI_POOL=パス|パス|… があれば、ドライブが空になったとき（本体が排出したとき）に、
    /// 一覧の次のディスクを入れる。最初はドライブ 0 に 1 枚目、ドライブ 1 に 2 枚目が入っているものとする。
    fn ui_pool_swap(&mut self) {
        struct Pool {
            disks: Vec<PathBuf>,
            last: [Option<usize>; 2],
            since: [Option<Instant>; 2],
            inserts: u32,
        }
        thread_local! {
            static POOL: std::cell::RefCell<Option<Pool>> = std::cell::RefCell::new(std::env::var("X68K_UI_POOL").ok().map(|v| {
                let disks: Vec<PathBuf> = v.split('|').filter(|s| !s.is_empty()).map(PathBuf::from).collect();
                let n = disks.len();
                Pool { disks, last: [if n > 0 { Some(0) } else { None }, if n > 1 { Some(1) } else { None }], since: [None, None], inserts: 0 }
            }));
        }
        let mut cmds = Vec::new();
        POOL.with(|p| {
            let mut p = p.borrow_mut();
            let Some(p) = p.as_mut() else { return };
            let n = p.disks.len();
            if n < 2 {
                return;
            }
            for d in 0..2 {
                if self.status.fd[d].path.is_some() {
                    p.since[d] = None;
                    continue;
                }
                let t = *p.since[d].get_or_insert_with(Instant::now);
                if t.elapsed() < Duration::from_millis(700) || p.inserts >= 24 {
                    continue;
                }
                let other = self.status.fd[1 - d].path.clone();
                let mut k = p.last[d].map(|k| (k + 1) % n).unwrap_or(0);
                for _ in 0..n {
                    if other.as_ref() != Some(&p.disks[k]) {
                        break;
                    }
                    k = (k + 1) % n;
                }
                if other.as_ref() == Some(&p.disks[k]) {
                    continue;
                }
                p.last[d] = Some(k);
                p.inserts += 1;
                p.since[d] = Some(Instant::now() + Duration::from_millis(1500));
                cmds.push(Cmd::InsertFd(d, p.disks[k].clone()));
            }
        });
        for c in cmds {
            self.send(c);
        }
    }

    fn new(cc: &eframe::CreationContext<'_>, base: PathBuf, settings: Settings, saver: SettingsSaver, fd: [Option<PathBuf>; 2]) -> Self {
        setup_fonts(&cc.egui_ctx);
        setup_style(&cc.egui_ctx);
        set_window_icons();

        let audio = AudioShared::new();
        audio.set_volume(settings.volume);
        let audio_out = audio::start(audio.clone());
        let shared = Shared::new(audio.clone());
        let (tx, rx) = channel();
        let input = InputShared::new();
        input.mouse_speed.store(settings.mouse_speed.to_bits(), Ordering::Relaxed);
        input.joy_keys.store(settings.joy_keys, Ordering::Relaxed);
        input.rewind_key.store(settings.rewind_key as u32, Ordering::Relaxed);
        input.resume_key.store(settings.resume_key as u32, Ordering::Relaxed);
        let rewind0 = settings.rewind;
        let sent_kind0 = [settings.joy[0].pad_kind(), settings.joy[1].pad_kind()];
        input::spawn(input.clone(), tx.clone());

        let emu_thread = {
            let shared = shared.clone();
            let ctx = cc.egui_ctx.clone();
            let settings = settings.clone();
            let base = base.clone();
            std::thread::Builder::new().name("emulator".into()).spawn(move || emu::run(rx, shared, ctx, settings, base, fd)).ok()
        };

        let mut app = App {
            base,
            edit: settings.clone(),
            settings,
            show_settings: false,
            settings_tab: 0,
            joy_tab: 0,
            bar_wide: false,
            settings_detached: false,
            settings_focused: false,
            settings_pos: None,
            settings_now: None,
            settings_docked: false,
            settings_prev: None,
            settings_wait: 0,
            settings_grew: 0.0,
            kbd_grew: 0.0,
            settings_owns: false,
            new_hd_sasi: false,
            new_sasi_mb: 40,
            format_ready: false,
            settings_raise: false,
            kbd_tex: None,
            kbd_focused: false,
            kbd_pos: None,
            kbd_now: None,
            kbd_down: None,
            kbd_held: 0,
            kbd_oneshot: 0,
            kbd_flash: None,
            kbd_menu: false,
            kbd_menu_key: None,
            new_hd_mb: 100,
            midi_devices: Vec::new(),
            midi_in_devices: Vec::new(),
            tx,
            shared,
            audio,
            _audio_out: audio_out,
            input,
            emu_thread,
            status: Status::default(),
            tex: None,
            tex_serial: 0,
            tex_smooth: true,
            fps: 0.0,
            fps_at: None,
            sent_fps: (0, String::new()),
            toasts: Vec::new(),
            saver,
            save_failed: false,
            view_rect: Rect::NOTHING,
            view_extra: egui::Vec2::ZERO,
            dot_now: 0,
            dot_fit: 0,
            pending: None,
            captured: false,
            bar_right_w: 420.0,
            fullscreen: false,
            cursor_shown: true,
            cursor_hides: 0,
            paused: false,
            fast: false,
            sent_pause: false,
            sent_rate: 1.0,
            kbd_was_on: false,
            gilrs: gilrs::Gilrs::new().ok(),
            joy: [Held::default(); 2],
            sent_kind: sent_kind0,
            pad_names: Vec::new(),
            port_pad: [None, None],
            pad_pressed: [0; 2],
            pad_gate: Default::default(),
            pad_dir: [0; 2],
            pad_emu: 0,
            rew_pos: None,
            rew_sent: Instant::now(),
            rew_move: None,
            rew_block: false,
            rew_hits: 0,
            rew_told: rewind0,
            rew_mouse: MouseWatch::default(),
            key_wait: None,
            script: UiScript::from_env(),
        };
        // 本体の最初の画面から入るように、動き出す前に頼んでおく
        if app.settings.rec_on_start {
            app.toggle_record();
        }
        app
    }

    fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }

    fn toast(&mut self, s: impl Into<String>) {
        self.toasts.push((s.into(), Instant::now()));
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    fn save_settings(&mut self) {
        self.saver.request(&self.settings);
    }

    /// 裏での保存の結果を見る。何度も出さないように、書けなくなった最初の 1 回だけ知らせる。
    fn check_saved(&mut self) {
        let failed = self.saver.failed();
        if failed && !self.save_failed {
            self.toast(NOT_WRITABLE);
        }
        self.save_failed = failed;
    }

    fn insert_fd(&mut self, drive: usize, path: PathBuf) {
        self.settings.add_recent(&path);
        self.edit.recent = self.settings.recent.clone();
        self.edit.last_dir = self.settings.last_dir.clone();
        self.save_settings();
        self.send(Cmd::InsertFd(drive, path));
    }

    /// CD-ROM を入れる。`spec` はイメージのパスか、"E:" の形のドライブ名。
    fn insert_cd(&mut self, spec: String) {
        if !self.status.cd_present {
            self.toast("CD-ROM を使うには SCSI が必要です\n初代 X68000 では、設定で SCSI ボードを有効にしてください".to_string());
            return;
        }
        if x68k::cdrom::drive_letter(&spec).is_none() {
            if let Some(dir) = Path::new(&spec).parent() {
                self.settings.last_dir = dir.to_string_lossy().to_string();
                self.edit.last_dir = self.settings.last_dir.clone();
            }
        }
        self.send(Cmd::InsertCd(spec));
    }

    /// MO のイメージを入れる
    fn insert_mo(&mut self, p: PathBuf) {
        if self.status.mo_id.is_none() {
            self.toast("MO ドライブがつながっていません\n設定の「MO ドライブ」に印を付けてください（SCSI が必要です）".to_string());
            return;
        }
        if let Some(dir) = p.parent() {
            self.settings.last_dir = dir.to_string_lossy().to_string();
            self.edit.last_dir = self.settings.last_dir.clone();
        }
        self.send(Cmd::InsertMo(p));
    }

    fn dialog(&self, title: &str) -> rfd::FileDialog {
        let mut d = rfd::FileDialog::new().set_title(title);
        let dir = if !self.settings.last_dir.is_empty() && Path::new(&self.settings.last_dir).is_dir() {
            PathBuf::from(&self.settings.last_dir)
        } else {
            let disks = self.base.join("disks");
            if disks.is_dir() { disks } else { self.base.clone() }
        };
        if dir.is_dir() {
            d = d.set_directory(dir);
        }
        d
    }

    /// フォルダを選ぶ画面。設定済みのフォルダ `cur` を開き、未設定か見つからないときは TwinX68 のフォルダを開く。
    fn folder_dialog(&self, title: &str, cur: &str) -> rfd::FileDialog {
        let set = self.base.join(cur);
        let dir = if !cur.is_empty() && set.is_dir() { set } else { self.base.clone() };
        rfd::FileDialog::new().set_title(title).set_directory(dir)
    }

    fn set_capture(&mut self, ctx: &egui::Context, on: bool) {
        if self.captured == on {
            return;
        }
        self.captured = on;
        self.input.mouse_on.store(on, Ordering::Relaxed);
        ctx.send_viewport_cmd(egui::ViewportCommand::CursorGrab(if on { egui::CursorGrab::Confined } else { egui::CursorGrab::None }));
        // 全画面でカーソルを消しているあいだは、つかむのをやめても見せない（見せるのは show_cursor の判断にまかせる）
        if on || self.cursor_shown {
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(!on));
        }
        if !on {
            self.send(Cmd::MouseButtons(false, false));
        }
    }

    /// カーソルが本当に消えているかを Windows に聞いて、出ていれば消す。egui と winit は、ウィンドウの中で
    /// マウスが動いたという知らせを受けてからしか消さないので、それだけだと全画面にしても残ることがある
    fn sync_os_cursor(&mut self, hide: bool) {
        let c = os_cursor();
        let n = cursor_step(hide, c.as_ref().is_some_and(|c| c.over), c.as_ref().is_some_and(|c| c.showing), self.cursor_hides);
        while self.cursor_hides != n {
            let more = n > self.cursor_hides;
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::ShowCursor(!more as i32) };
            if more { self.cursor_hides += 1 } else { self.cursor_hides -= 1 }
        }
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        self.fullscreen = on;
        if on && self.show_settings {
            // 全画面にするときは設定を閉じる。広げていた幅は、全画面をやめたときに戻す（settings_window）
            self.show_settings = false;
            self.settings_focused = false;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
    }

    /// 設定画面の内容で電源を入れ直す
    fn apply_restart(&mut self) {
        let mut s = self.edit.clone();
        // すぐに反映する項目は、いまの値をそのまま使う
        s.volume = self.settings.volume;
        s.fm_volume = self.settings.fm_volume;
        s.adpcm_volume = self.settings.adpcm_volume;
        s.cd_volume = self.settings.cd_volume;
        s.midi_volume = self.settings.midi_volume;
        s.smooth = self.settings.smooth;
        s.sprite_limit = self.settings.sprite_limit;
        s.adpcm_double = self.settings.adpcm_double;
        s.fd_real_speed = self.settings.fd_real_speed;
        s.auto_compat = self.settings.auto_compat;
        s.virus_check = self.settings.virus_check;
        s.virus_clean = self.settings.virus_clean;
        s.audio_hq = self.settings.audio_hq;
        s.fullscreen_aspect = self.settings.fullscreen_aspect.clone();
        s.dot_scale = self.settings.dot_scale;
        s.fps_pos = self.settings.fps_pos;
        s.fps_color = self.settings.fps_color.clone();
        s.real_size = self.settings.real_size;
        s.shot_fit = self.settings.shot_fit;
        s.rec_midi = self.settings.rec_midi.clone();
        s.rec_on_start = self.settings.rec_on_start;
        s.fast_rate = self.settings.fast_rate;
        s.pause_unfocused = self.settings.pause_unfocused;
        s.rewind = self.settings.rewind;
        s.rewind_key = self.settings.rewind_key;
        s.resume_key = self.settings.resume_key;
        s.joy_keys = self.settings.joy_keys;
        s.joy = self.settings.joy.clone();
        s.rapid_frames = self.settings.rapid_frames;
        s.mouse_speed = self.settings.mouse_speed;
        s.capture_dir = self.settings.capture_dir.clone();
        s.recent = self.settings.recent.clone();
        s.protect = self.settings.protect.clone();
        s.last_dir = self.settings.last_dir.clone();
        s.cd = self.settings.cd.clone();
        s.mo = self.settings.mo.clone();
        s.normalize();
        self.settings = s.clone();
        self.edit = s.clone();
        self.save_settings();
        self.send(Cmd::Restart(Box::new(s)));
    }

    fn run_action(&mut self, a: Action) {
        match a {
            Action::OpenFd(d) => {
                let picked = self
                    .dialog(&format!("ドライブ {} に入れるディスクイメージ", d))
                    .add_filter("ディスクイメージ", &FD_EXTS)
                    .add_filter("すべてのファイル", &["*"])
                    .pick_file();
                if let Some(p) = picked {
                    self.insert_fd(d, p);
                }
            }
            Action::OpenCd => {
                let picked = self
                    .dialog("CD-ROM のイメージ")
                    .add_filter("CD-ROM のイメージ", &CD_EXTS)
                    .add_filter("すべてのファイル", &["*"])
                    .pick_file();
                if let Some(p) = picked {
                    self.insert_cd(p.to_string_lossy().to_string());
                }
            }
            Action::OpenMo => {
                let picked = self.dialog("MO のイメージ").add_filter("MO のイメージ", &MO_EXTS).add_filter("すべてのファイル", &["*"]).pick_file();
                if let Some(p) = picked {
                    self.insert_mo(p);
                }
            }
            Action::NewMo(mb, len) => {
                let picked = self.dialog("空の MO のイメージを作る").add_filter("MO のイメージ", &["mos"]).set_file_name(format!("mo{}.mos", mb)).save_file();
                if let Some(mut p) = picked {
                    if p.extension().is_none() {
                        p.set_extension("mos");
                    }
                    let native = len != x68k::scsi::MO_SIZES[3].1; // 640 MB だけは IBM 形式（FAT16）
                    let fx = if native { self.find_format_x() } else { None };
                    match x68k::hdformat::create_mo(&p, len, fx.as_deref()) {
                        Ok(formatted) => {
                            self.insert_mo(p);
                            self.toast(if !native {
                                "フォーマット済み（IBM 形式）の MO を入れました\n使うには SUSIE などのドライバが要ります".to_string()
                            } else if formatted {
                                "フォーマット済みの MO を入れました\nリセットすると Human68k から使えます".to_string()
                            } else {
                                "未フォーマットの MO を入れました\nHuman68k 3.02 のシステムディスクが見つかりません".to_string()
                            });
                        }
                        Err(e) => self.toast(format!("ディスクイメージを作れません\n{}", e)),
                    }
                }
            }
            Action::NewFd(d) => {
                // 既定は DIM。拡張子を xdf にすれば、ヘッダなしのイメージで作る
                let picked = self.dialog("空のディスクイメージを作る").add_filter("DIM", &["dim"]).add_filter("XDF", &["xdf"]).set_file_name("new.dim").save_file();
                if let Some(mut p) = picked {
                    if p.extension().is_none() {
                        p.set_extension("dim");
                    }
                    // Human68k のシステムディスクが見つかれば、その起動セクタを写す（あとで SYS コマンドなどで起動ディスクにできる）
                    let boot = self.find_fd_boot();
                    match x68k::disk::Disk::create_blank_boot(&p, boot.as_deref()) {
                        Ok(()) => {
                            self.insert_fd(d, p);
                            if boot.is_some() {
                                self.toast("フォーマット済みの空のディスクを入れました");
                            } else {
                                self.toast("フォーマット済みの空のディスクを入れました\nHuman68k のシステムディスクが見つからないので、HUMAN.SYS を入れても起動ディスクにはなりません");
                            }
                        }
                        Err(e) => self.toast(format!("ディスクイメージを作れません\n{}", e)),
                    }
                }
            }
            Action::PickHd(id) => {
                let picked = self
                    .dialog(&format!("SCSI ID{} のハードディスクイメージ", id))
                    .add_filter("ハードディスクイメージ", &HD_EXTS)
                    .add_filter("すべてのファイル", &["*"])
                    .pick_file();
                if let Some(p) = picked {
                    self.edit.hd[id] = p.to_string_lossy().to_string();
                    self.edit.hd_off[id] = false;
                }
            }
            Action::PickHostDir(n) => {
                if let Some(p) = self.folder_dialog("Human68k から見せるフォルダ", &self.edit.host_dirs[n]).pick_folder() {
                    self.edit.host_dirs[n] = p.to_string_lossy().to_string();
                }
            }
            Action::NewHd(id) => {
                let sasi = self.new_hd_sasi;
                let (ext, label) = if sasi { ("hdf", "HDF") } else { ("hds", "HDS") };
                let picked = self.dialog("新しいハードディスクイメージを作る").add_filter(label, &[ext]).set_file_name(format!("harddisk.{}", ext)).save_file();
                if let Some(mut p) = picked {
                    // 種類は拡張子で見分けるので、選んだ種類の拡張子にそろえる
                    if !p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)) {
                        p.set_extension(ext);
                    }
                    let fx = self.find_format_x();
                    self.format_ready = fx.is_some();
                    let made = if sasi {
                        x68k::hdformat::create_sasi(&p, self.new_sasi_mb, fx.as_deref())
                    } else {
                        x68k::hdformat::create_scsi(&p, self.new_hd_mb, fx.as_deref())
                    };
                    match made {
                        Ok(formatted) => {
                            self.edit.hd[id] = p.to_string_lossy().to_string();
                            self.edit.hd_off[id] = false;
                            self.toast(if formatted {
                                "フォーマット済みのハードディスクを作りました".to_string()
                            } else {
                                "未フォーマットのハードディスクを作りました\nHuman68k 3.02 のシステムディスクが見つかりません".to_string()
                            });
                        }
                        Err(e) => self.toast(format!("ディスクイメージを作れません\n{}", e)),
                    }
                }
            }
            Action::SaveStateFile => {
                let picked = self.dialog("ステートを保存").add_filter("ステート", &[STATE_EXT]).set_file_name(format!("state.{}", STATE_EXT)).save_file();
                if let Some(mut p) = picked {
                    if p.extension().is_none() {
                        p.set_extension(STATE_EXT);
                    }
                    self.send(Cmd::SaveState(p, "ファイル".into()));
                }
            }
            Action::LoadStateFile => {
                let picked = self.dialog("ステートを読み込む").add_filter("ステート", &[STATE_EXT]).add_filter("すべてのファイル", &["*"]).pick_file();
                if let Some(p) = picked {
                    self.send(Cmd::LoadState(p, "ファイル".into()));
                }
            }
            Action::PickCapture => {
                // まだ何も撮っていないと保存先のフォルダが無いので、作ってから開く
                let dir = self.capture_dir();
                let _ = std::fs::create_dir_all(&dir);
                if let Some(p) = self.folder_dialog("スクリーンショットと録画の保存先", &dir.to_string_lossy()).pick_folder() {
                    self.settings.capture_dir = p.to_string_lossy().to_string();
                }
            }
            Action::PickBios => {
                if let Some(p) = self.folder_dialog("BIOS フォルダ", &self.edit.bios_path(&self.base).to_string_lossy()).pick_folder() {
                    self.edit.bios_dir = p.to_string_lossy().to_string();
                    if self.status.error.is_some() {
                        self.apply_restart();
                    }
                }
            }
        }
    }

    /// 設定画面のジョイスティック欄。変えたその場で反映する。
    fn joy_settings(&mut self, ui: &mut egui::Ui) {
        let accent = ui.visuals().selection.bg_fill;
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            for port in 0..2 {
                ui.selectable_value(&mut self.joy_tab, port, format!("ジョイスティック {}", port + 1));
            }
        });
        ui.add_space(4.0);
        {
            let port = self.joy_tab;
            let dev = self.settings.joy[port].device.clone();
            let dev_label = |d: &str| -> String {
                match d {
                    joy::DEV_AUTO => "自動（つないだ順）".to_string(),
                    joy::DEV_NONE => "使わない".to_string(),
                    n => n.to_string(),
                }
            };
            egui::Grid::new(("g_joy", port)).num_columns(2).spacing([18.0, 9.0]).min_col_width(110.0).show(ui, |ui| {
                ui.label("使うパッド");
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt(("joy_dev", port)).width(250.0).selected_text(ellipsis(&dev_label(&dev), 30)).show_ui(ui, |ui| {
                        let mut choices: Vec<String> = vec![joy::DEV_AUTO.to_string(), joy::DEV_NONE.to_string()];
                        choices.extend(self.pad_names.iter().cloned());
                        // 選んであるパッドがいまつながっていなくても、選択肢には残す
                        if !choices.contains(&dev) {
                            choices.push(dev.clone());
                        }
                        for c in choices {
                            ui.selectable_value(&mut self.settings.joy[port].device, c.clone(), dev_label(&c));
                        }
                    });
                });
                ui.end_row();
                ui.label("種類");
                let kind_now = joy::kind_of(&self.settings.joy[port].kind);
                egui::ComboBox::from_id_salt(("joy_kind", port)).width(250.0).height(420.0).selected_text(kind_now.name).show_ui(ui, |ui| {
                    for k in joy::KINDS.iter() {
                        if ui.selectable_label(k.key == kind_now.key, k.name).clicked() && k.key != kind_now.key {
                            // 種類を変えたら、ボタンの割り当てはその種類の初めのものにする
                            self.settings.joy[port].kind = k.key.to_string();
                            self.settings.joy[port].buttons = joy::default_buttons(k.key);
                        }
                    }
                });
                ui.end_row();
                ui.label("いまの状態");
                match &self.port_pad[port] {
                    Some(n) => ui.label(RichText::new(format!("使用中: {}", ellipsis(n, 40))).color(TEXT_DIM).size(12.5)),
                    None if dev == joy::DEV_NONE => ui.label(RichText::new("パッドは使いません").color(TEXT_DIM).size(12.5)),
                    None => ui.label(RichText::new("パッドがつながっていません").color(TEXT_DIM).size(12.5)),
                };
                ui.end_row();
            });
            section(ui, "ボタンの割り当て");
            ui.scope(|ui| {
                let kind = joy::kind_of(&self.settings.joy[port].kind);
                let acts = joy::actions(kind);
                ui.label(RichText::new(format!("{}。パッドのボタンを押すと、その行が光ります。巻き戻し・早送り・ステートは、一覧の下のほうにあります", kind.note)).color(TEXT_DIM).size(12.5));
                egui::Grid::new(("g_joy_btn", port)).num_columns(3).spacing([14.0, 6.0]).min_col_width(110.0).show(ui, |ui| {
                    for (i, (_key, name)) in joy::PAD_BUTTONS.iter().enumerate() {
                        let on = self.pad_pressed[port] & (1 << i) != 0;
                        let text = RichText::new(*name);
                        ui.label(if on { text.color(accent).strong() } else { text });
                        let act = &mut self.settings.joy[port].buttons[i];
                        let (mut cur, mut rapid, _) = joy::split_rapid(kind, act);
                        let cur_name = acts.iter().find(|(k, _)| *k == cur).map(|(_, n)| n.as_str()).unwrap_or("なし");
                        egui::ComboBox::from_id_salt(("joy_btn", port, i)).width(270.0).truncate().height(520.0).selected_text(cur_name).show_ui(ui, |ui| {
                            // 連射は、右のスイッチで選ぶ。項目が多いので、行を詰める
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.spacing_mut().button_padding.y = 2.0;
                            ui.spacing_mut().interact_size.y = 20.0;
                            for (k, n) in acts.iter().filter(|(k, _)| !joy::split_rapid(kind, k).1) {
                                ui.selectable_value(&mut cur, k.clone(), n.as_str());
                            }
                        });
                        let can = joy::split_rapid(kind, &cur).2;
                        rapid &= can;
                        if can {
                            toggle(ui, &mut rapid, "連射");
                        } else {
                            ui.label("");
                        }
                        *act = joy::join_rapid(kind, &cur, rapid);
                        ui.end_row();
                    }
                });
                if ui.small_button("初めの割り当てに戻す").clicked() {
                    self.settings.joy[port].buttons = joy::default_buttons(&self.settings.joy[port].kind);
                }
            });
        }

        section(ui, "1 と 2 に共通");
        egui::Grid::new("g_joy_rapid").num_columns(2).spacing([18.0, 9.0]).min_col_width(110.0).show(ui, |ui| {
            ui.label("連射の速さ");
            let rapid_label = |n: u32| -> String {
                // 画面の書き換え（毎秒およそ 60 回）ごとに数えるので、目安の回数
                let per_sec = 30.0 / n as f32;
                if per_sec.fract() == 0.0 {
                    format!("毎秒 約 {} 回", per_sec as u32)
                } else {
                    format!("毎秒 約 {:.1} 回", per_sec)
                }
            };
            let before = self.settings.rapid_frames;
            egui::ComboBox::from_id_salt("joy_rapid").width(150.0).selected_text(rapid_label(before)).show_ui(ui, |ui| {
                for n in 1..=joy::RAPID_FRAMES_MAX {
                    ui.selectable_value(&mut self.settings.rapid_frames, n, rapid_label(n));
                }
            });
            if self.settings.rapid_frames != before {
                self.send(Cmd::RapidFrames(self.settings.rapid_frames));
            }
            ui.end_row();
        });

        if toggle(ui, &mut self.settings.joy_keys, "キーボードをジョイスティック 1 にする").changed() {
            self.input.joy_keys.store(self.settings.joy_keys, Ordering::Relaxed);
            // 切り替えの前から押していたキーが残らないようにする
            self.send(Cmd::ReleaseKeys);
        }
        ui.label(RichText::new("方向キーが方向、Z が A、X が B、A が A の連射、S が B の連射（A・B は、その種類の 1 番目と 2 番目のボタン）").color(TEXT_DIM).size(12.5));
    }

    fn poll_gamepads(&mut self) {
        use gilrs::{Axis, Button};
        const BUTTONS: [Button; 10] = [
            Button::South,
            Button::East,
            Button::West,
            Button::North,
            Button::LeftTrigger,
            Button::RightTrigger,
            Button::LeftTrigger2,
            Button::RightTrigger2,
            Button::Select,
            Button::Start,
        ];
        let Some(g) = self.gilrs.as_mut() else {
            return;
        };
        while g.next_event().is_some() {}

        // つながっているパッド。同じ名前が 2 つ以上あれば、2 つめから番号を足して区別する。
        let mut names: Vec<String> = Vec::new();
        let mut state: Vec<PadRaw> = Vec::new();
        for (_id, pad) in g.gamepads() {
            let base = pad.name().to_string();
            let same = names.iter().filter(|n| **n == base || n.starts_with(&format!("{} #", base))).count();
            names.push(if same == 0 { base } else { format!("{} #{}", base, same + 1) });
            let mut dpad = 0u8;
            if pad.is_pressed(Button::DPadUp) {
                dpad |= joy::UP;
            }
            if pad.is_pressed(Button::DPadDown) {
                dpad |= joy::DOWN;
            }
            if pad.is_pressed(Button::DPadLeft) {
                dpad |= joy::LEFT;
            }
            if pad.is_pressed(Button::DPadRight) {
                dpad |= joy::RIGHT;
            }
            let mut pressed = 0u16;
            for (i, b) in BUTTONS.iter().enumerate() {
                if pad.is_pressed(*b) {
                    pressed |= 1 << i;
                }
            }
            let axes = [pad.value(Axis::LeftStickX), pad.value(Axis::LeftStickY), pad.value(Axis::RightStickX), pad.value(Axis::RightStickY)];
            state.push(PadRaw { dpad, pressed, axes });
        }

        // どのパッドをどちらに使うか。名前で選んだものを先に決め、「自動」は残りをつないだ順に取る。
        let mut pick: [Option<usize>; 2] = [None, None];
        let mut used = vec![false; names.len()];
        for port in 0..2 {
            let dev = self.settings.joy[port].device.as_str();
            if dev != joy::DEV_AUTO && dev != joy::DEV_NONE {
                if let Some(i) = names.iter().position(|n| n == dev) {
                    if !used[i] {
                        used[i] = true;
                        pick[port] = Some(i);
                    }
                }
            }
        }
        for port in 0..2 {
            if self.settings.joy[port].device == joy::DEV_AUTO {
                if let Some(i) = used.iter().position(|u| !u) {
                    used[i] = true;
                    pick[port] = Some(i);
                }
            }
        }

        for port in 0..2 {
            let mut raw = pick[port].map(|i| state[i]);
            if let Some((b, d)) = self.script.as_ref().and_then(|s| s.pad).filter(|_| port == 0) {
                raw = Some(joy::PadRaw { dpad: d, pressed: b, ..Default::default() });
            }
            let (held, pressed, dir) = match raw {
                Some(mut r) => {
                    let (pressed, dir) = (r.pressed, r.dpad | joy::stick_dirs(r.axes[0], r.axes[1]));
                    r.pressed = self.pad_gate[port].update(&self.settings.joy[port], pressed, self.rew_pos.is_some(), Instant::now());
                    (joy::map_pad(&self.settings.joy[port], &r), pressed, dir)
                }
                None => {
                    self.pad_gate[port] = Default::default();
                    (Held::default(), 0, 0)
                }
            };
            self.pad_dir[port] = dir;
            self.port_pad[port] = pick[port].map(|i| names[i].clone());
            self.pad_pressed[port] = pressed;
            let kind = self.settings.joy[port].pad_kind();
            if kind != self.sent_kind[port] {
                self.sent_kind[port] = kind;
                self.send(Cmd::JoyKind(port, kind));
            }
            if held != self.joy[port] {
                self.joy[port] = held;
                self.send(Cmd::Joy(port, held));
            }
        }
        self.pad_names = names;
    }

    /// いまのカーソルの位置にフロッピーを落としたときに入るドライブ。ウィンドウの左半分は 0、右半分は 1。
    fn drop_drive(&self, ctx: &egui::Context) -> usize {
        if let Some(x) = self.script.as_ref().and_then(|s| s.drop_x) {
            return (x >= 0.5) as usize;
        }
        let rect = ctx.input(|i| i.viewport().inner_rect);
        match (rect, cursor_screen_pos(ctx)) {
            (Some(r), Some(c)) => (c.x >= r.center().x) as usize,
            _ => 0,
        }
    }

    fn handle_drops(&mut self, ctx: &egui::Context) {
        let mut dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if dropped.is_empty() {
            return;
        }
        // まとめて落とすと、つかんだファイルが先頭になって順番が入れ替わることがある。
        // 名前の順に並べて、1 枚目（Disk 1、Disk A）がドライブ 0 に入るようにする。
        dropped.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default());
        // フロッピーが 1 枚だけなら、落とした場所で決める（左半分はドライブ 0、右半分はドライブ 1）
        let floppies = dropped.iter().filter(|p| is_floppy_drop(p)).count();
        let mut drive = if floppies == 1 { self.drop_drive(ctx) } else { 0 };
        for p in dropped {
            let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            if ext == STATE_EXT {
                self.send(Cmd::LoadState(p, "ステート".into()));
            } else if is_cd_image(&p) {
                self.insert_cd(p.to_string_lossy().to_string());
            } else if MO_EXTS.contains(&ext.as_str()) {
                self.insert_mo(p);
            } else if HD_EXTS.contains(&ext.as_str()) {
                if self.show_settings {
                    // 設定を開いているあいだは、設定画面の編集中の内容に足す（画面で外したディスクを元に戻さない）。
                    // 反映は、ほかの変更と同じく「適用して電源を入れ直す」で。
                    let slot = self.edit.hd.iter().position(|h| h.is_empty()).unwrap_or(0);
                    self.edit.hd[slot] = p.to_string_lossy().to_string();
                    self.edit.hd_off[slot] = false;
                    self.toast(format!("設定の ID{} に入れました。「適用して電源を入れ直す」で使えます", slot));
                    continue;
                }
                let slot = self.settings.hd.iter().position(|h| h.is_empty()).unwrap_or(0);
                self.settings.hd[slot] = p.to_string_lossy().to_string();
                self.edit.hd = self.settings.hd.clone();
                self.settings.hd_off[slot] = false;
                self.edit.hd_off = self.settings.hd_off.clone();
                self.save_settings();
                if x68k::sasi::is_sasi_image(&p) {
                    self.toast("SASI のハードディスクとして登録しました。電源を入れ直すと使えます".to_string());
                } else {
                    self.toast(format!("SCSI ID{} に登録しました。電源を入れ直すと使えます", slot));
                }
            } else if drive < 2 {
                self.insert_fd(drive, p);
                drive += 1;
            }
        }
    }

    // ---- 上のバー ----

    fn top_bar(&mut self, ctx: &egui::Context) {
        let frame = Frame::new().fill(BAR_BG).inner_margin(Margin::symmetric(10, 6));
        egui::TopBottomPanel::top("bar").frame(frame).show_separator_line(false).show(ctx, |ui| {
            if self.captured {
                ui.disable();
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                // MO の欄が増えると、いちばん狭いときに右のボタンと重なるので、そのあいだは窓の最小の幅を広げる
                let wide = self.status.mo_id.is_some();
                if wide != self.bar_wide {
                    self.bar_wide = wide;
                    let min = if wide { MIN_WINDOW[0] + 80.0 } else { MIN_WINDOW[0] };
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(min, MIN_WINDOW[1])));
                }
                let (machine, names, show_hd) = self.bar_plan(ui);
                self.machine_menu(ui, &machine);
                ui.add_space(4.0);
                for d in 0..2 {
                    self.fd_chip(ui, d, &names[d]);
                }
                if self.status.cd_present {
                    self.cd_chip(ui, &names[2]);
                }
                if self.status.mo_id.is_some() {
                    self.mo_chip(ui, &names[3]);
                }
                if show_hd {
                    let led = if self.status.hd_access { LED_RED } else { LED_GREEN };
                    let mut job = LayoutJob::default();
                    led_job(&mut job, led, "HD", "");
                    ui.add_space(6.0);
                    ui.label(job).on_hover_text("SCSI ハードディスク");
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    // 開いているときは色を付け、もう一度押すと閉じる
                    if ui.add(egui::Button::new("設定").selected(self.show_settings)).clicked() {
                        if self.show_settings {
                            self.show_settings = false;
                            self.settings_focused = false;
                        } else {
                            self.open_settings();
                        }
                    }
                    self.display_menu(ui);
                    ui.menu_button("音量", |ui| {
                        ui.set_min_width(250.0);
                        egui::Grid::new("g_quick_volume").num_columns(2).spacing([14.0, 9.0]).show(ui, |ui| {
                            ui.label("本体サウンド");
                            self.main_volume_slider(ui);
                            ui.end_row();
                            ui.label("MIDI");
                            self.midi_volume_slider(ui);
                            ui.end_row();
                        });
                    });
                    self.capture_menu(ui);
                    self.state_menu(ui);
                    // ソフトウェアキーボードの接続・切断。接続しているあいだは点灯させる
                    let on = self.settings.soft_keyboard;
                    let tip = if on { "ソフトウェアキーボードを切断する（しまう）" } else { "ソフトウェアキーボードを接続する（出す）" };
                    if ui.add(egui::Button::new("キーボード").selected(on)).on_hover_text(tip).clicked() {
                        self.set_softkbd(!on);
                    }
                    // 速さの表示が出たり消えたりしてもディスクの名前が動かないように、その分の幅をいつも空けておく
                    let buttons_w = ui.min_rect().width() + 46.0;
                    ui.add_space(6.0);
                    if let Some((name, secs)) = self.status.recording.clone() {
                        let text = RichText::new(format!("● 録画中 {}:{:02}", secs / 60, secs % 60)).color(LED_RED).size(12.5);
                        if ui.add(egui::Button::new(text).frame(false)).on_hover_text(format!("{}\n押すと録画を止めます（Ctrl+F11）", name)).clicked() {
                            self.send(Cmd::RecordStop);
                        }
                    }
                    if let Some((name, secs)) = self.status.wav.clone() {
                        let text = RichText::new(format!("● 録音中 {}:{:02}", secs / 60, secs % 60)).color(LED_RED).size(12.5);
                        if ui.add(egui::Button::new(text).frame(false)).on_hover_text(format!("{}\n押すと録音を止めます", name)).clicked() {
                            self.send(Cmd::WavStop);
                        }
                    }
                    if self.status.typing > 0 {
                        ui.label(RichText::new(format!("打ち込み中 残り {}", self.status.typing)).color(TEXT_DIM).size(12.5));
                    }
                    if self.status.paused && self.status.error.is_none() {
                        ui.label(RichText::new("一時停止中").color(ACCENT).size(12.5));
                    } else if self.sent_rate != 1.0 && self.status.error.is_none() && !self.status.power_off {
                        ui.label(RichText::new(format!("早送り {:.0}%", self.status.speed * 100.0)).color(ACCENT).size(12.5));
                    } else if self.captured {
                        ui.label(RichText::new("F12 でマウスを放す").color(TEXT_DIM).size(12.5));
                    } else if self.status.error.is_none() && !self.status.power_off {
                        let s = self.status.speed;
                        if s > 0.0 && !(0.97..=1.03).contains(&s) {
                            ui.label(RichText::new(format!("{:.0}%", s * 100.0)).color(TEXT_DIM).size(12.5)).on_hover_text("実機に対する速さ");
                        }
                    }
                    self.bar_right_w = ui.min_rect().width().max(buttons_w);
                });
            });
        });
    }

    // ---- スクリーンショットと録画 ----

    fn capture_dir(&self) -> PathBuf {
        self.settings.capture_path(&self.base)
    }

    /// いまの画面を PNG に保存する
    fn screenshot(&mut self) {
        let (w, h, place, pix) = {
            let f = match self.shared.frame.lock() {
                Ok(f) => f,
                Err(p) => p.into_inner(),
            };
            (f.w, f.h, if self.settings.real_size { f.place } else { x68k::video::FULL }, f.pix.clone())
        };
        let path = x68k::record::capture_path(&self.capture_dir(), "png");
        match x68k::record::save_png(&path, w, h, &pix, self.settings.shot_fit.then_some(place)) {
            Ok(()) => {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                self.toast(format!("スクリーンショットを保存しました\n{}", name));
            }
            Err(e) => self.toast(format!("スクリーンショットを保存できません\n{}", e)),
        }
    }

    /// 録画を始める。録画中なら止める。
    fn toggle_record(&mut self) {
        if self.status.recording.is_some() {
            self.send(Cmd::RecordStop);
        } else {
            self.send(Cmd::RecordStart(x68k::record::capture_path(&self.capture_dir(), "mp4"), x68k::loopback::Mode::parse(&self.settings.rec_midi)));
        }
    }

    fn capture_menu(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("撮影", |ui| {
            ui.set_min_width(250.0);
            let ok = self.status.error.is_none();
            if ui.add_enabled(ok, egui::Button::new("スクリーンショットを撮る").shortcut_text("Ctrl+F12")).clicked() {
                self.screenshot();
                ui.close_menu();
            }
            let label = if self.status.recording.is_some() { "録画を止める" } else { "録画を始める" };
            if ui.add_enabled(ok, egui::Button::new(label).shortcut_text("Ctrl+F11")).clicked() {
                self.toggle_record();
                ui.close_menu();
            }
            let label = if self.status.wav.is_some() { "録音を止める" } else { "録音を始める（音だけ）" };
            if ui.add_enabled(ok, egui::Button::new(label)).clicked() {
                if self.status.wav.is_some() {
                    self.send(Cmd::WavStop);
                } else {
                    self.send(Cmd::WavStart(x68k::record::capture_path(&self.capture_dir(), "wav"), x68k::loopback::Mode::parse(&self.settings.rec_midi)));
                }
                ui.close_menu();
            }
            ui.separator();
            if ui.button("保存先のフォルダを開く").clicked() {
                let dir = self.capture_dir();
                let _ = std::fs::create_dir_all(&dir);
                if std::process::Command::new("explorer.exe").arg(&dir).spawn().is_err() {
                    self.toast("フォルダを開けません");
                }
                ui.close_menu();
            }
            if ui.button("保存先のフォルダを選ぶ…").clicked() {
                self.pending = Some(Action::PickCapture);
                ui.close_menu();
            }
            ui.separator();
            ui.label(RichText::new("スクリーンショットの大きさ").color(TEXT_DIM).size(12.5));
            if ui.radio(self.settings.shot_fit, "画面の比率に合わせる（1024×768）").clicked() {
                self.settings.shot_fit = true;
            }
            if ui.radio(!self.settings.shot_fit, "本体の画素のまま").clicked() {
                self.settings.shot_fit = false;
            }
            ui.separator();
            ui.label(RichText::new("録画・録音に入れる MIDI 音源の音").color(TEXT_DIM).size(12.5));
            for (key, label) in [("auto", "MIDI 音源の音を入れる"), ("all", "PC で鳴っている音をすべて入れる"), ("off", "入れない（本体の音だけ）")] {
                if ui.radio(self.settings.rec_midi == key, label).clicked() {
                    self.settings.rec_midi = key.into();
                }
            }
        });
    }

    // ---- 一時停止、早送り、文字の打ち込み ----

    /// 巻き戻しのボタン・キーを見て、見せる時点を動かす。再開と、パッドに割り当てたステートの保存・読み込みもここで見る。
    /// `active` は、本体を操作できる状態か（前面にあって、設定画面が本体をふさいでいない）
    fn rewind_control(&mut self, ctx: &egui::Context, active: bool) {
        if self.settings.rewind != self.rew_told {
            self.rew_told = self.settings.rewind;
            self.rew_pos = None;
            self.send(Cmd::RewindOn(self.settings.rewind));
        }
        let hot = active && self.settings.rewind && self.status.error.is_none();
        self.input.hot_on.store(hot, Ordering::Relaxed);
        if !hot {
            self.input.rewind_down.store(false, Ordering::Relaxed);
        }
        // 割り当てるキーを待っているとき
        if let Some(rew) = self.key_wait {
            let id = self.input.captured.swap(0, Ordering::Relaxed) as u16;
            if id != 0 {
                self.set_rewind_key(rew, id);
                self.key_wait = None;
            } else if !self.show_settings || !ctx.input(|i| i.focused) {
                self.input.capture.store(false, Ordering::Relaxed);
                self.key_wait = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(30));
            }
        }

        // パッドのボタン。ウィンドウが後ろにあっても、パッドの操作は届く（本体へのボタンと同じ）
        if let Some((b, d)) = self.script.as_ref().and_then(|s| s.pad) {
            self.pad_pressed[0] = b;
            self.pad_dir[0] = d;
        }
        let mut bits = 0;
        let mut face_hit = false;
        for port in 0..2 {
            bits |= joy::emu_buttons(&self.settings.joy[port], self.pad_pressed[port]);
            face_hit |= self.pad_gate[port].take_hit();
        }
        let hit = bits & !std::mem::replace(&mut self.pad_emu, bits);
        let modal = self.show_settings && !self.settings_detached;
        if !modal && self.status.error.is_none() && !self.status.power_off {
            let slot = self.settings.state_slot;
            if hit & joy::EMU_SAVE != 0 {
                self.state_save_slot(slot);
                self.rew_pos = None;
            } else if hit & joy::EMU_LOAD != 0 {
                self.state_load_slot(slot);
            }
        }

        // エミュレータの側で巻き戻しが終わっていたら（リセットなど）、こちらも合わせる
        if self.rew_pos.is_some() && self.status.rew_pos.is_none() && self.rew_sent.elapsed() > Duration::from_millis(400) {
            self.rew_pos = None;
        }
        let hits = self.input.resume_hits.load(Ordering::Relaxed);
        let mut resume = hits != std::mem::replace(&mut self.rew_hits, hits) || (!modal && face_hit && self.rew_pos.is_some());
        let back = self.settings.rewind && !modal && (bits & joy::EMU_REWIND != 0 || self.input.rewind_down.load(Ordering::Relaxed));
        if !back {
            self.rew_block = false;
        }
        let mut dir = if back && !self.rew_block { 1i8 } else { 0 };
        if self.rew_pos.is_some() {
            // 巻き戻し中は、← → とパッドの左右でも動かせる。Enter でも再開できる
            let (l, r, enter) = ctx.input(|i| (i.key_down(egui::Key::ArrowLeft), i.key_down(egui::Key::ArrowRight), i.key_pressed(egui::Key::Enter) && !i.modifiers.alt));
            let pad = self.pad_dir[0] | self.pad_dir[1];
            if dir == 0 && !modal {
                let r = r && active || pad & joy::RIGHT != 0 || bits & joy::EMU_FORWARD != 0;
                dir = (l && active || pad & joy::LEFT != 0) as i8 - r as i8;
            }
            resume |= enter && active;
        }
        if resume {
            self.rewind_resume();
            return;
        }
        if dir != 0 && self.status.error.is_none() && !self.status.power_off {
            let len = self.status.rew_len;
            let since = match self.rew_move {
                Some((d, t)) if d == dir => t,
                _ => {
                    if self.rew_pos.is_none() && len < 0.1 {
                        self.rew_block = true;
                        self.toast("巻き戻せる記録が、まだありません");
                        return;
                    }
                    let t = Instant::now();
                    self.rew_move = Some((dir, t));
                    t
                }
            };
            // はじめはゆっくり、押し続けると速く
            let speed = if since.elapsed() < Duration::from_millis(1200) { 2.0 } else { 6.0 };
            let dt = ctx.input(|i| i.stable_dt).min(0.1);
            let pos = self.rew_pos.unwrap_or(0.0) + dir as f32 * speed * dt;
            self.rewind_to(pos);
        } else {
            self.rew_move = None;
        }
        if self.rew_pos.is_some() {
            // 本体が止まっていて描き直しのきっかけが来ないので、こちらで続ける
            ctx.request_repaint_after(Duration::from_millis(if dir != 0 { 0 } else { 16 }));
        }
    }

    /// 「何秒前」の画面を見せる
    fn rewind_to(&mut self, pos: f32) {
        let pos = pos.clamp(0.0, self.status.rew_len);
        // 巻き戻し中は、それだけで本体が止まる。自分で掛けた一時停止は解いておく（録画に入るように）
        self.paused = false;
        if self.rew_pos != Some(pos) {
            self.send(Cmd::RewindSeek(pos));
        }
        self.rew_pos = Some(pos);
        self.rew_sent = Instant::now();
    }

    /// 見せている時点から再開する。一時停止も解く
    fn rewind_resume(&mut self) {
        self.paused = false;
        if self.rew_pos.take().is_some() {
            self.send(Cmd::RewindResume);
            self.rew_move = None;
            self.rew_block = true;
        }
    }

    fn set_rewind_key(&mut self, rew: bool, id: u16) {
        let (a, b) = if rew { (&mut self.settings.rewind_key, &mut self.settings.resume_key) } else { (&mut self.settings.resume_key, &mut self.settings.rewind_key) };
        *a = id;
        // 同じキーを両方には割り当てない
        if id != 0 && *b == id {
            *b = 0;
        }
        self.input.rewind_key.store(self.settings.rewind_key as u32, Ordering::Relaxed);
        self.input.resume_key.store(self.settings.resume_key as u32, Ordering::Relaxed);
        self.input.rewind_down.store(false, Ordering::Relaxed);
    }

    /// 巻き戻し中だけ画面の下に重ねて出すシークバー。右の端が「いま」、左の端が 30 秒前
    fn rewind_bar(&mut self, ctx: &egui::Context) {
        if !self.settings.rewind || self.rew_pos.is_none() || self.status.error.is_some() {
            return;
        }
        let screen = ctx.screen_rect();
        let rect = Rect::from_min_max(egui::pos2(screen.left(), screen.bottom() - config::REWIND_BAR_H), screen.max);
        egui::Area::new(egui::Id::new("rewind_over")).fixed_pos(rect.min).order(egui::Order::Foreground).show(ctx, |ui| {
            ui.painter().rect_filled(rect, 0.0, BAR_BG);
            self.rewind_bar_ui(ui, rect);
        });
    }

    fn rewind_bar_ui(&mut self, ui: &mut egui::Ui, rect: Rect) {
        const SPAN: f32 = (x68k::rewind::SPAN_NS / 1_000_000_000) as f32;
        let len = self.status.rew_len.min(SPAN);
        let (left, right) = (96.0, 84.0);
        let cy = rect.center().y;
        let text = match self.rew_pos {
            Some(p) => (format!("{:.1} 秒前", p), ACCENT),
            None => ("巻き戻し".to_string(), TEXT_DIM),
        };
        ui.painter().text(egui::pos2(rect.left() + 14.0, cy), Align2::LEFT_CENTER, text.0, FontId::proportional(13.5), text.1);
        let rail = Rect::from_min_max(egui::pos2(rect.left() + left, cy - 3.0), egui::pos2(rect.right() - right, cy + 3.0));
        if rail.width() < 40.0 {
            return;
        }
        let x_of = |sec: f32| rail.right() - sec / SPAN * rail.width();
        let area = ui.interact(rail.expand2(egui::vec2(8.0, 12.0)), egui::Id::new("rewind_rail"), Sense::click_and_drag());
        let usable = len >= 0.1 && !self.status.power_off;
        if usable && area.is_pointer_button_down_on() {
            if let Some(p) = area.interact_pointer_pos() {
                self.rewind_to((rail.right() - p.x) / rail.width() * SPAN);
            }
        }
        let pos = self.rew_pos.unwrap_or(0.0).min(len);
        let p = ui.painter();
        p.rect_filled(rail, 3.0, Color32::from_rgb(36, 39, 48));
        // 記録のある範囲。見せている時点より後ろ（再開すると消える分）は暗くする
        let part = |a: f32, b: f32| Rect::from_min_max(egui::pos2(x_of(a), rail.top()), egui::pos2(x_of(b), rail.bottom()));
        if len > 0.0 {
            p.rect_filled(part(len, 0.0), 3.0, Color32::from_rgb(74, 80, 97));
            p.rect_filled(part(len, pos), 3.0, if self.rew_pos.is_some() { ACCENT } else { Color32::from_rgb(70, 108, 160) });
        }
        for s in (5..30).step_by(5) {
            let x = x_of(s as f32);
            p.line_segment([egui::pos2(x, rail.bottom() + 3.0), egui::pos2(x, rail.bottom() + if s % 10 == 0 { 8.0 } else { 6.0 })], Stroke::new(1.0_f32, Color32::from_rgb(84, 90, 106)));
        }
        let r = if area.hovered() || self.rew_pos.is_some() { 7.5 } else { 5.5 };
        p.circle_filled(egui::pos2(x_of(pos), cy), r, if usable { Color32::WHITE } else { Color32::from_gray(120) });
        // つかむ前に、そこが何秒前かを出す
        if usable && self.cursor_shown && area.hovered() && !area.is_pointer_button_down_on() {
            if let Some(h) = area.hover_pos() {
                let sec = ((rail.right() - h.x) / rail.width() * SPAN).clamp(0.0, len);
                area.clone().show_tooltip_text(format!("{:.1} 秒前", sec));
            }
        }
        let b = Rect::from_center_size(egui::pos2(rect.right() - 38.0, cy), egui::vec2(60.0, 23.0));
        let on = self.rew_pos.is_some();
        let button = egui::Button::new(RichText::new("再開").size(13.0).color(if on { Color32::WHITE } else { TEXT_DIM })).fill(if on { Color32::from_rgb(46, 108, 190) } else { Color32::from_rgb(36, 39, 48) });
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(b).layout(egui::Layout::centered_and_justified(egui::Direction::LeftToRight)));
        child.spacing_mut().button_padding = egui::vec2(4.0, 1.0);
        if child.add_enabled(on, button).clicked() {
            self.rewind_resume();
        }
    }

    /// 設定の「巻き戻し」
    fn rewind_settings(&mut self, ui: &mut egui::Ui) {
        toggle(ui, &mut self.settings.rewind, "巻き戻しを使う（巻き戻し中だけ、画面の下にシークバーを出す）");
        ui.add_enabled_ui(self.settings.rewind, |ui| {
            egui::Grid::new("g_rewind").num_columns(2).spacing([18.0, 9.0]).min_col_width(110.0).show(ui, |ui| {
                for rew in [true, false] {
                    ui.label(if rew { "巻き戻しのキー" } else { "再開のキー" });
                    let id = if rew { self.settings.rewind_key } else { self.settings.resume_key };
                    let wait = self.key_wait == Some(rew);
                    ui.horizontal(|ui| {
                        let name = if wait {
                            "キーを押してください…".to_string()
                        } else if id == 0 {
                            "なし".to_string()
                        } else {
                            input::key_name(id)
                        };
                        if ui.add(egui::Button::new(name).min_size(egui::vec2(170.0, 26.0))).on_hover_text("押してから、使いたいキーを押します").clicked() {
                            self.key_wait = if wait { None } else { Some(rew) };
                            self.input.captured.store(0, Ordering::Relaxed);
                            self.input.capture.store(!wait, Ordering::Relaxed);
                        }
                        if ui.add_enabled(id != 0, egui::Button::new("解除").small()).clicked() {
                            self.set_rewind_key(rew, 0);
                        }
                    });
                    ui.end_row();
                }
            });
        });
        ui.label(
            RichText::new("押しているあいだ戻り、離すとその場面で止まります。再開するとそこから続きます。割り当てたキーは X68000 には届きません。パッドの巻き戻し・早送りのボタンは、「ジョイスティック」のタブで選びます。再開は、巻き戻し中に下・右・左・上のボタン（A/B/X/Y、×○□△）のどれかを押します")
                .color(TEXT_DIM)
                .size(12.5),
        );
    }

    fn toggle_pause(&mut self) {
        // 巻き戻し中は、再開の操作として扱う
        if self.rew_pos.is_some() {
            self.rewind_resume();
            return;
        }
        self.paused = !self.paused;
    }

    fn toggle_fast(&mut self) {
        self.fast = !self.fast;
    }

    /// クリップボードの文字を、キーボードから打ち込む
    fn paste_text(&mut self) {
        match clipboard_text() {
            Some(t) if !t.is_empty() => self.send(Cmd::TypeText(t)),
            _ => self.toast("クリップボードに文字がありません"),
        }
    }

    // ---- 画面 ----

    fn display_menu(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("画面", |ui| {
            ui.set_min_width(230.0);
            let label = if self.fullscreen { "ウィンドウに戻す" } else { "全画面にする" };
            if ui.add(egui::Button::new(label).shortcut_text("Alt+Enter")).clicked() {
                let on = !self.fullscreen;
                self.set_fullscreen(ui.ctx(), on);
                ui.close_menu();
            }
            if ui.add_enabled(!self.fullscreen, egui::Button::new("ウィンドウを元の大きさに戻す")).clicked() {
                self.reset_window_size(ui.ctx());
                ui.close_menu();
            }
            ui.separator();
            ui.label(RichText::new("ウィンドウのときの画面").color(TEXT_DIM).size(12.5));
            for (n, name) in config::DOT_SCALES {
                if ui.radio(self.settings.dot_scale == n, name).clicked() {
                    self.settings.dot_scale = n;
                }
            }
            ui.separator();
            ui.label(RichText::new("全画面のときの画面比率").color(TEXT_DIM).size(12.5));
            for (key, name, _) in config::ASPECTS {
                if ui.radio(self.settings.fullscreen_aspect == key, name).clicked() {
                    self.settings.fullscreen_aspect = key.to_string();
                }
            }
            ui.separator();
            ui.menu_button("FPS 表示", |ui| {
                for (n, name) in config::FPS_POS {
                    if ui.radio(self.settings.fps_pos == n, name).clicked() {
                        self.settings.fps_pos = n;
                        ui.close_menu();
                    }
                }
            });
        });
    }

    /// ウィンドウを、画面の出し方に合った大きさにする（最大化していたら解除する）
    fn reset_window_size(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
        if self.settings.dot_scale > 0 {
            self.dot_fit = 30;
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(config::WINDOW_SIZE[0], config::WINDOW_SIZE[1])));
        // 設定を開いたままだと、元の大きさの中に設定が入って画面が狭くなるので、設定は閉じる
        // （幅はここで決めたので、閉じるときの「広げた分を戻す」はしない）
        self.show_settings = false;
        self.settings_focused = false;
        self.settings_grew = 0.0;
        // キーボードを出しているなら、次のコマでその分だけ広げ直す
        self.kbd_grew = 0.0;
    }

    /// 画面の出し方が変わったら、絵の場所がちょうどの大きさになるようにウィンドウを広げる・縮める。
    /// 設定やキーボードも同じウィンドウの中に並ぶので、絵の場所に足りない分だけを足す。
    fn fit_dot(&mut self, ctx: &egui::Context) {
        if self.dot_now != self.settings.dot_scale {
            self.dot_now = self.settings.dot_scale;
            self.dot_fit = 30;
        }
        let (inner, big, monitor) = ctx.input(|i| {
            let v = i.viewport();
            (v.inner_rect, v.fullscreen.unwrap_or(false) || v.maximized.unwrap_or(false), v.monitor_size)
        });
        let Some(inner) = inner else { return };
        if self.dot_fit == 0 || big || self.fullscreen || !self.view_rect.is_positive() {
            return;
        }
        self.dot_fit -= 1;
        let (ppp, v) = (ctx.pixels_per_point(), self.view_rect);
        // 絵のほか（上の帯・設定・キーボード）が使っている分。絵の場所と同じコマで測ったもの
        let extra = self.view_extra;
        let mut want = egui::vec2(config::WINDOW_SIZE[0], config::WINDOW_SIZE[1] - 40.0);
        for n in (1..=self.settings.dot_scale).rev() {
            want = egui::vec2(((v.min.x * ppp).ceil() + 768.0 * n as f32) / ppp - v.min.x, ((v.min.y * ppp).ceil() + 512.0 * n as f32) / ppp - v.min.y);
            // モニタに入りきらない倍率は使わない
            if monitor.is_none_or(|m| want.x + extra.x <= m.x && want.y + extra.y <= m.y) {
                break;
            }
        }
        let near = |a: egui::Vec2, b: egui::Vec2| (a.x - b.x).abs() * ppp < 1.0 && (a.y - b.y).abs() * ppp < 1.0;
        if near(want, v.size()) && near(want + extra, inner.size()) {
            self.dot_fit = 0;
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(want + extra));
        ctx.request_repaint();
    }

    /// 画面を置く場所。ウィンドウのときは 4:3、全画面のときは選んだ比率で、中央に置く。
    fn screen_rect(&self, avail: Rect) -> Rect {
        let aspect = if self.fullscreen {
            config::ASPECTS.iter().find(|a| a.0 == self.settings.fullscreen_aspect).map(|a| a.2).unwrap_or(4.0 / 3.0)
        } else {
            4.0 / 3.0
        };
        if aspect <= 0.0 {
            return avail;
        }
        let w = avail.width().min(avail.height() * aspect);
        Rect::from_center_size(avail.center(), egui::vec2(w, w / aspect))
    }

    // ---- ステート ----

    fn state_path(&self, slot: usize) -> PathBuf {
        self.base.join("states").join(format!("slot{}.{}", slot, STATE_EXT))
    }

    fn state_save_slot(&mut self, slot: usize) {
        if self.settings.state_slot != slot {
            self.settings.state_slot = slot;
            self.edit.state_slot = slot;
            self.save_settings();
        }
        self.send(Cmd::SaveState(self.state_path(slot), format!("スロット {} ", slot)));
    }

    fn state_load_slot(&mut self, slot: usize) {
        let path = self.state_path(slot);
        if !path.is_file() {
            self.toast(format!("スロット {} は空です", slot));
            return;
        }
        if self.settings.state_slot != slot {
            self.settings.state_slot = slot;
            self.edit.state_slot = slot;
            self.save_settings();
        }
        self.send(Cmd::LoadState(path, format!("スロット {} ", slot)));
    }

    fn state_menu(&mut self, ui: &mut egui::Ui) {
        ui.menu_button("ステート", |ui| {
            ui.set_min_width(300.0);
            egui::Grid::new("g_states").num_columns(4).spacing([12.0, 7.0]).show(ui, |ui| {
                for slot in 1..=config::STATE_SLOTS {
                    let time = std::fs::metadata(self.state_path(slot)).and_then(|m| m.modified()).ok().map(local_time_text);
                    let name = RichText::new(format!("スロット {}", slot));
                    ui.label(if slot == self.settings.state_slot { name.strong() } else { name.color(TEXT_DIM) });
                    match &time {
                        Some(t) => ui.label(t.as_str()),
                        None => ui.label(RichText::new("空き").color(TEXT_DIM)),
                    };
                    if ui.small_button("保存").clicked() {
                        self.state_save_slot(slot);
                        ui.close_menu();
                    }
                    if ui.add_enabled(time.is_some(), egui::Button::new("読み込む").small()).clicked() {
                        self.state_load_slot(slot);
                        ui.close_menu();
                    }
                    ui.end_row();
                }
            });
            ui.separator();
            if ui.button("ファイルに保存…").clicked() {
                self.pending = Some(Action::SaveStateFile);
                ui.close_menu();
            }
            if ui.button("ファイルから読み込む…").clicked() {
                self.pending = Some(Action::LoadStateFile);
                ui.close_menu();
            }
            ui.separator();
            let hint = format!("Shift+F11 でスロット {} に保存、Shift+F12 で読み込み", self.settings.state_slot);
            ui.label(RichText::new(hint).color(TEXT_DIM).size(12.5));
        });
    }

    fn machine_menu(&mut self, ui: &mut egui::Ui, name: &str) {
        ui.menu_button(RichText::new(name).strong(), |ui| {
            ui.set_min_width(190.0);
            if ui.button("リセット").clicked() {
                self.send(Cmd::Reset);
                ui.close_menu();
            }
            if ui.button("電源を入れ直す").clicked() {
                self.send(Cmd::Restart(Box::new(self.settings.clone())));
                ui.close_menu();
            }
            if ui.button("INTERRUPT スイッチ").on_hover_text("本体の INTERRUPT スイッチ（NMI）を押す").clicked() {
                self.send(Cmd::Nmi);
                ui.close_menu();
            }
            ui.separator();
            ui.menu_button("特殊キー", |ui| {
                ui.set_min_width(150.0);
                for (label, code) in [
                    ("記号入力", 0x52u8),
                    ("登録", 0x53),
                    ("HELP", 0x54),
                    ("かな", 0x5A),
                    ("ローマ字", 0x5B),
                    ("コード入力", 0x5C),
                    ("CAPS", 0x5D),
                    ("ひらがな", 0x5F),
                    ("全角", 0x60),
                    ("BREAK", 0x61),
                    ("COPY", 0x62),
                ] {
                    if ui.button(label).clicked() {
                        self.send(Cmd::KeyPulse(code));
                        ui.close_menu();
                    }
                }
            });
            let label = if self.settings.soft_keyboard { "ソフトウェアキーボードを切断する" } else { "ソフトウェアキーボードを接続する" };
            if ui.button(label).on_hover_text("キーボードの絵のウィンドウを出して、マウスでキーを押す").clicked() {
                let on = !self.settings.soft_keyboard;
                self.set_softkbd(on);
                ui.close_menu();
            }
            if ui.button("クリップボードの文字を打ち込む").on_hover_text("半角の英数字と記号、改行を、キーボードから打ったことにします").clicked() {
                self.paste_text();
                ui.close_menu();
            }
            if ui.button("マウスを使う").on_hover_text("画面をクリックしても同じ。F12 で放す").clicked() {
                let ctx = ui.ctx().clone();
                self.set_capture(&ctx, true);
                ui.close_menu();
            }
            ui.separator();
            let label = if self.paused { "再開する" } else { "一時停止する" };
            if ui.add(egui::Button::new(label).shortcut_text("Alt+F11")).clicked() {
                self.toggle_pause();
                ui.close_menu();
            }
            let label = if self.fast { "早送りをやめる" } else { "早送りする" };
            if ui.add(egui::Button::new(label).shortcut_text("Alt+F12")).clicked() {
                self.toggle_fast();
                ui.close_menu();
            }
            ui.menu_button("早送りの速さ", |ui| {
                for (rate, name) in config::FAST_RATES {
                    if ui.radio(self.settings.fast_rate == rate, name).clicked() {
                        self.settings.fast_rate = rate;
                        ui.close_menu();
                    }
                }
            });
            ui.separator();
            if ui.button("設定…").clicked() {
                self.open_settings();
                ui.close_menu();
            }
            if ui.button("終了").clicked() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
    }

    /// 上のバーに出す機種名。長い順に 3 通り（ふつう、互換モードを短く書いたもの、機種だけ）
    fn machine_labels(&self) -> [String; 3] {
        // アクセラレータを付けているときと、X68030 の互換モードのときは、機種名の後ろに出す
        let model = model_name(&self.settings.model).to_string();
        let base = match self.settings.accel() {
            Accel::None => model.clone(),
            a => format!("{} + {}", model, a.name()),
        };
        match self.status.compat_key {
            Some(code) => [format!("{}（互換 XF{}）", base, code - 0x54), format!("{} XF{}", base, code - 0x54), model],
            None => [base.clone(), base, model],
        }
    }

    /// 上のバーの左側に出すもの：機種名、ディスクの名前（FD 0・1、CD）、HD を出すかどうか。
    /// 右側のボタンと重ならないように、空いている幅に収める。ディスクの名前は、収まらないときだけ長いものから縮める。
    fn bar_plan(&self, ui: &egui::Ui) -> (String, [String; 4], bool) {
        let fd = |d: usize| self.status.fd[d].path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string());
        let cd = if self.status.cd_present { self.status.cd.as_ref().map(|s| x68k::cdrom::display_name(s)) } else { None };
        let mo = self.status.mo.as_ref().and_then(|p| Path::new(p).file_name()).map(|n| n.to_string_lossy().to_string());
        let names = [fd(0), fd(1), cd, mo];
        let shown = [true, true, self.status.cd_present, self.status.mo_id.is_some()];
        let text_w = |s: &str, font: FontId| ui.fonts(|f| f.layout_no_wrap(s.to_string(), font, TEXT).size().x);
        let width = |s: &str| text_w(s, FontId::proportional(13.5));
        let gap = ui.spacing().item_spacing.x;
        let pad = ui.spacing().button_padding.x * 2.0;
        let lamp = |label: &str| text_w("●", FontId::proportional(10.0)) + 6.0 + text_w(label, FontId::proportional(12.0));
        // 機種名とディスクの名前と HD のほかに使う幅：右側のボタン、各欄のランプと余白、「空き」
        let mut free = ui.available_width() - self.bar_right_w - gap - 4.0;
        for (i, label) in ["0", "1", "CD", "MO"].iter().enumerate() {
            if shown[i] {
                free -= lamp(label) + 8.0 + pad + gap;
                if names[i].is_none() {
                    free -= width("空き");
                }
            }
        }
        let hd = if self.status.hd_present { 6.0 + lamp("HD") + gap } else { 0.0 };
        let want: Vec<f32> = names.iter().map(|n| n.as_ref().map(|n| width(n).ceil()).unwrap_or(0.0)).collect();
        let labels = self.machine_labels();
        let button_font = egui::TextStyle::Button.resolve(ui.style());
        let limit = |label: &str| share_width(&want, free - hd - text_w(label, button_font.clone()) - pad - gap);
        // 狭くなるほど、互換モードの書き方を短く → アクセラレータの名前を省く → ディスクの名前を省く → HD を省く
        for (label, least) in [(&labels[0], 90.0), (&labels[1], 60.0), (&labels[2], 30.0)] {
            let max = limit(label);
            if max >= least {
                let short = names.map(|n| n.map(|n| shorten_name(&n, max, width)).unwrap_or_else(|| "空き".into()));
                return (label.clone(), short, self.status.hd_present);
            }
        }
        // 名前を出さないときの空き。名前の前の余白と「空き」の分も浮く
        let freed: f32 = names.iter().enumerate().filter(|(i, _)| shown[*i]).map(|(_, n)| 8.0 + if n.is_none() { width("空き") } else { 0.0 }).sum();
        let room = free + freed - text_w(&labels[2], button_font.clone()) - pad - gap;
        (labels[2].clone(), Default::default(), self.status.hd_present && room >= hd)
    }

    fn fd_chip(&mut self, ui: &mut egui::Ui, d: usize, short: &str) {
        let st = self.status.fd[d].clone();
        let name = st.path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string());
        let blink_on = (ui.input(|i| i.time) * 2.5) as i64 % 2 == 0;
        let led = match (&name, st.access) {
            (Some(_), true) => LED_RED,
            (Some(_), false) => LED_GREEN,
            (None, _) if st.blink && blink_on => LED_GREEN,
            _ => LED_OFF,
        };
        if st.blink && name.is_none() {
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        }
        let mut job = LayoutJob::default();
        led_job(&mut job, led, &d.to_string(), "");
        match &name {
            _ if short.is_empty() => {}
            Some(_) => job.append(short, 8.0, TextFormat { font_id: FontId::proportional(13.5), color: TEXT, valign: Align::Center, ..Default::default() }),
            None => job.append("空き", 8.0, TextFormat { font_id: FontId::proportional(13.5), color: TEXT_DIM, valign: Align::Center, ..Default::default() }),
        }
        let resp = ui.menu_button(egui::WidgetText::LayoutJob(job), |ui| {
            ui.set_min_width(230.0);
            if ui.button("開く…").clicked() {
                self.pending = Some(Action::OpenFd(d));
                ui.close_menu();
            }
            let recent = self.settings.recent.clone();
            ui.add_enabled_ui(!recent.is_empty(), |ui| {
                ui.menu_button("最近使ったディスク", |ui| {
                    ui.set_min_width(240.0);
                    for r in recent.iter() {
                        let p = PathBuf::from(r);
                        let n = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| r.clone());
                        // 名前は省略せずに全部出す（似た名前のディスク A・B を見分けられるように）
                        if ui.add(egui::Button::new(n).wrap_mode(egui::TextWrapMode::Extend)).on_hover_text(r).clicked() {
                            self.insert_fd(d, p);
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    if ui.button("履歴をクリアする").on_hover_text("この一覧を空にします。ディスクのファイルは消えません").clicked() {
                        self.settings.recent.clear();
                        self.edit.recent.clear();
                        self.save_settings();
                        ui.close_menu();
                    }
                });
            });
            if ui.button("空のディスクを作る…").clicked() {
                self.pending = Some(Action::NewFd(d));
                ui.close_menu();
            }
            ui.separator();
            let mut protect = st.protect;
            let tip = "入れているイメージに書き込ませません（ファイルを書き換えたくないときに）。\nイメージごとに覚えます";
            if ui.add_enabled(name.is_some(), egui::Checkbox::new(&mut protect, "書き込み禁止")).on_hover_text(tip).clicked() {
                if let Some(p) = &st.path {
                    let at = config::protect_index(&self.settings.protect, p);
                    match (protect, at) {
                        (true, None) => self.settings.protect.push(p.to_string_lossy().into_owned()),
                        (false, Some(i)) => {
                            self.settings.protect.remove(i);
                        }
                        _ => {}
                    }
                    self.save_settings();
                    self.send(Cmd::ProtectFd(d, protect));
                }
                ui.close_menu();
            }
            // 本体が中身を読まずに排出したディスクは、書き込み禁止を切り替えて入れ直せるようにする
            // （市販ソフトには、プログラムやデータのディスクが書き込み禁止でないと受け付けないものがある）
            if let (None, Some((p, was))) = (&name, &st.rejected) {
                let label = if *was { "書き込み禁止を外して入れ直す" } else { "書き込み禁止にして入れ直す" };
                let n = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                if ui.button(label).on_hover_text(format!("{}\n中身を読まずに排出されました", n)).clicked() {
                    let on = !*was;
                    let at = config::protect_index(&self.settings.protect, p);
                    match (on, at) {
                        (true, None) => self.settings.protect.push(p.to_string_lossy().into_owned()),
                        (false, Some(i)) => {
                            self.settings.protect.remove(i);
                        }
                        _ => {}
                    }
                    self.settings.add_recent(p);
                    self.edit.recent = self.settings.recent.clone();
                    self.save_settings();
                    self.send(Cmd::InsertFdProtect(d, p.clone(), on));
                    ui.close_menu();
                }
            }
            if ui.add_enabled(name.is_some(), egui::Button::new("取り出す")).clicked() {
                self.send(Cmd::EjectFd(d));
                ui.close_menu();
            }
        });
        if let Some(p) = &st.path {
            let mut tip = p.to_string_lossy().to_string();
            if st.protect {
                tip.push_str("\n（書き込み禁止）");
            }
            resp.response.on_hover_text(tip);
        } else {
            resp.response.on_hover_text(format!("フロッピードライブ {}", d));
        }
    }

    fn mo_chip(&mut self, ui: &mut egui::Ui, short: &str) {
        let path = self.status.mo.clone();
        let led = match (&path, self.status.mo_access) {
            (Some(_), true) => LED_RED,
            (Some(_), false) => LED_GREEN,
            _ => LED_OFF,
        };
        let mut job = LayoutJob::default();
        led_job(&mut job, led, "MO", "");
        if !short.is_empty() {
            let (text, color) = if path.is_some() { (short, TEXT) } else { ("空き", TEXT_DIM) };
            job.append(text, 8.0, TextFormat { font_id: FontId::proportional(13.5), color, valign: Align::Center, ..Default::default() });
        }
        let resp = ui.menu_button(egui::WidgetText::LayoutJob(job), |ui| {
            ui.set_min_width(230.0);
            if ui.button("イメージを開く…").on_hover_text("MOS").clicked() {
                self.pending = Some(Action::OpenMo);
                ui.close_menu();
            }
            ui.menu_button("空の MO を作る", |ui| {
                for (mb, len) in x68k::scsi::MO_SIZES {
                    if ui.button(format!("{} MB", mb)).clicked() {
                        self.pending = Some(Action::NewMo(mb, len));
                        ui.close_menu();
                    }
                }
            });
            ui.separator();
            if ui.add_enabled(path.is_some(), egui::Button::new("取り出す")).clicked() {
                self.send(Cmd::EjectMo);
                ui.close_menu();
            }
        });
        let mut tip = path.unwrap_or_else(|| "MO ドライブ".to_string());
        if self.status.mo_protect {
            tip.push_str("\n（書き込み禁止）");
        }
        tip.push_str(&format!("\nSCSI ID {}", self.status.mo_id.unwrap_or(0)));
        resp.response.on_hover_text(tip);
    }

    fn cd_chip(&mut self, ui: &mut egui::Ui, short: &str) {
        let spec = self.status.cd.clone();
        let led = match (&spec, self.status.cd_access) {
            (Some(_), true) => LED_RED,
            (Some(_), false) => LED_GREEN,
            _ => LED_OFF,
        };
        let mut job = LayoutJob::default();
        led_job(&mut job, led, "CD", "");
        match &spec {
            _ if short.is_empty() => {}
            Some(_) => job.append(short, 8.0, TextFormat { font_id: FontId::proportional(13.5), color: TEXT, valign: Align::Center, ..Default::default() }),
            None => job.append("空き", 8.0, TextFormat { font_id: FontId::proportional(13.5), color: TEXT_DIM, valign: Align::Center, ..Default::default() }),
        }
        let resp = ui.menu_button(egui::WidgetText::LayoutJob(job), |ui| {
            ui.set_min_width(230.0);
            if ui.button("イメージを開く…").on_hover_text("ISO、CUE、BIN").clicked() {
                self.pending = Some(Action::OpenCd);
                ui.close_menu();
            }
            // この PC の CD-ROM ドライブ（ISO をマウントした仮想ドライブも出る）
            let drives = x68k::cdrom::list_drives();
            if drives.is_empty() {
                ui.add_enabled(false, egui::Button::new("この PC に CD-ROM ドライブはありません"));
            }
            for d in drives {
                if ui.button(format!("ドライブ {} のディスクを使う", d)).clicked() {
                    self.insert_cd(d);
                    ui.close_menu();
                }
            }
            ui.separator();
            if ui.add_enabled(spec.is_some(), egui::Button::new("取り出す")).clicked() {
                self.send(Cmd::EjectCd);
                ui.close_menu();
            }
        });
        let mut tip = match &spec {
            Some(s) => s.clone(),
            None => "CD-ROM ドライブ".to_string(),
        };
        tip.push_str(&format!("\nSCSI ID {}", self.status.cd_id));
        if self.status.cd_bootable {
            tip.push_str(if self.status.cd_id == 0 { "\nX68000 の起動ディスク（フロッピーが無ければ、ここから起動します）" } else { "\nX68000 の起動ディスク" });
        }
        resp.response.on_hover_text(tip);
    }

    /// ソフトウェアキーボードを接続・切断する
    fn set_softkbd(&mut self, on: bool) {
        if !on {
            // 押したままのキーを離してから外す
            self.softkbd_release_all();
            self.kbd_focused = false;
            self.kbd_now = None;
        }
        self.settings.soft_keyboard = on;
        self.edit.soft_keyboard = on;
        self.save_settings();
    }

    fn softkbd_release_all(&mut self) {
        if let Some(c) = self.kbd_down.take() {
            self.send(Cmd::Key(c, false));
        }
        for c in 0..128u8 {
            if self.kbd_held & (1u128 << c) != 0 {
                self.send(Cmd::Key(c, false));
            }
        }
        self.kbd_held = 0;
        self.kbd_oneshot = 0;
    }

    /// ソフトウェアキーボード。本体のウィンドウの中の、画面の下のパネルに写真を出す。
    fn softkbd_window(&mut self, ctx: &egui::Context) {
        use front::softkbd as kb;
        if self.script.as_mut().map(|s| std::mem::take(&mut s.toggle_kbd)).unwrap_or(false) {
            let on = !self.settings.soft_keyboard;
            self.set_softkbd(on);
        }
        // 本体のウィンドウの中に、画面の下のパネルとして出す（1 つのウィンドウなので、ほかのウィンドウの後ろに隠れない）。
        // 出すときに本体のウィンドウをキーボードの高さだけ下へ広げ、外すときに戻すので、エミュレータの画面の大きさは変わらない。
        // 全画面のあいだは出さない（接続したままにして、戻ったらまた出す）。
        self.kbd_focused = false;
        self.kbd_now = None;
        self.kbd_pos = None;
        let (inner, big) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().fullscreen.unwrap_or(false) || i.viewport().maximized.unwrap_or(false)));
        if !self.settings.soft_keyboard {
            if self.kbd_grew > 0.0 && !big && !self.fullscreen {
                // 広げた分を戻す（最大化・全画面のあいだは待って、ふつうのウィンドウに戻ったときに戻す）
                if let Some(r) = inner {
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(r.width(), (r.height() - self.kbd_grew).max(240.0))));
                }
                self.kbd_grew = 0.0;
            }
            return;
        }
        if self.fullscreen {
            return;
        }
        let Some(inner) = inner else { return };
        // 幅は画面の幅（設定を開いているときは、その幅を除く）に合わせ、高さは写真の縦横比で決める
        let side = if self.show_settings { SETTINGS_W } else { 0.0 };
        let width = (inner.width() - side).max(320.0).round();
        let size = egui::vec2(width, (width * kb::IMG_H / kb::IMG_W).round());
        if !big {
            if self.kbd_grew == 0.0 {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(inner.width(), inner.height() + size.y)));
            }
            self.kbd_grew = size.y;
        }
        let tex = self.kbd_tex.get_or_insert_with(|| ctx.load_texture("softkbd", kb::image(), egui::TextureOptions::LINEAR)).clone();
        let (pressed, leds) = (self.status.kb_pressed, self.status.kb_leds);
        // 確認用の操作：写真の上の位置（画素）で、押す・離す・右クリック
        let fake = self.script.as_mut().and_then(|s| s.kbd_ev.pop_front());
        let mut close = false;
        let mut cmds: Vec<Cmd> = Vec::new();
        {
            egui::TopBottomPanel::bottom("softkbd_panel").exact_height(size.y).resizable(false).show_separator_line(false).frame(Frame::new().fill(Color32::BLACK)).show(ctx, |ui| {
                let rect = egui::Rect::from_min_size(ui.max_rect().min, size);
                let resp = ui.interact(rect, egui::Id::new("softkbd_area"), egui::Sense::click_and_drag());
                ui.painter().image(tex.id(), rect, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                // 押した瞬間に離しても見えるように、少しのあいだは押した表示を残す
                let mut shown = pressed;
                if let Some(c) = self.kbd_down {
                    shown |= 1u128 << c;
                }
                if let Some((c, at)) = self.kbd_flash {
                    if at.elapsed() < Duration::from_millis(160) {
                        shown |= 1u128 << c;
                    } else {
                        self.kbd_flash = None;
                    }
                }
                kb::paint_overlay(ui.painter(), rect, shown, self.kbd_held, leds);
                let (mut pos, mut prim_down, mut prim_up, mut sec_down) = ctx.input(|i| {
                    (i.pointer.interact_pos(), i.pointer.button_pressed(egui::PointerButton::Primary), i.pointer.button_released(egui::PointerButton::Primary), i.pointer.button_pressed(egui::PointerButton::Secondary))
                });
                let mut inside = resp.contains_pointer();
                if let Some((kind, x, y)) = fake {
                    pos = Some(egui::pos2(rect.left() + x * rect.width() / kb::IMG_W, rect.top() + y * rect.height() / kb::IMG_H));
                    (prim_down, prim_up, sec_down) = (kind == 0, kind == 1, kind == 2);
                    inside = true;
                }
                let key = pos.filter(|p| rect.contains(*p)).and_then(|p| kb::key_at(rect, p));
                if inside && key.is_some() {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if prim_down && inside && !self.kbd_menu {
                    match key {
                        Some(c) if self.kbd_held & (1u128 << c) != 0 => {
                            // 押したままのキーをもう一度押したら離す
                            self.kbd_held &= !(1u128 << c);
                            self.kbd_oneshot &= !(1u128 << c);
                            cmds.push(Cmd::Key(c, false));
                        }
                        Some(c) if kb::is_modifier(c) => {
                            // SHIFT・CTRL・OPT は、次のキーを離すまで押したままにする
                            self.kbd_held |= 1u128 << c;
                            self.kbd_oneshot |= 1u128 << c;
                            cmds.push(Cmd::Key(c, true));
                        }
                        Some(c) => {
                            self.kbd_down = Some(c);
                            self.kbd_flash = Some((c, Instant::now()));
                            cmds.push(Cmd::Key(c, true));
                        }
                        // キーの無いところは何もしない（位置は本体のウィンドウの真下に決まっている）
                        None => {}
                    }
                }
                if prim_up {
                    if let Some(c) = self.kbd_down.take() {
                        cmds.push(Cmd::Key(c, false));
                        // 1 回だけの SHIFT などを戻す
                        for m in 0..128u8 {
                            if self.kbd_oneshot & (1u128 << m) != 0 {
                                cmds.push(Cmd::Key(m, false));
                            }
                        }
                        self.kbd_held &= !self.kbd_oneshot;
                        self.kbd_oneshot = 0;
                    }
                }
                // 右クリックのメニュー：キーを押したままにする、全部離す、切断する
                if sec_down && inside {
                    self.kbd_menu_key = key;
                }
                if fake.is_some() && sec_down {
                    // 確認用：メニューを出さずに、押したまま・離すを切り替える
                    if let Some(c) = key {
                        self.softkbd_toggle_hold(c, &mut cmds);
                    }
                }
                let mut menu_open = false;
                resp.context_menu(|ui| {
                    menu_open = true;
                    ui.set_min_width(210.0);
                    if let Some(c) = self.kbd_menu_key {
                        let held = self.kbd_held & (1u128 << c) != 0;
                        if ui.button(if held { "このキーを離す" } else { "このキーを押したままにする" }).clicked() {
                            self.softkbd_toggle_hold(c, &mut cmds);
                            ui.close_menu();
                        }
                    }
                    if ui.add_enabled(self.kbd_held != 0, egui::Button::new("押したままのキーをすべて離す")).clicked() {
                        for c in 0..128u8 {
                            if self.kbd_held & (1u128 << c) != 0 {
                                cmds.push(Cmd::Key(c, false));
                            }
                        }
                        self.kbd_held = 0;
                        self.kbd_oneshot = 0;
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("ソフトウェアキーボードを切断する").clicked() {
                        close = true;
                        ui.close_menu();
                    }
                });
                self.kbd_menu = menu_open;
            });
        }
        for c in cmds {
            self.send(c);
        }
        if close {
            self.set_softkbd(false);
        }
    }

    /// ソフトウェアキーボードのキーを、押したまま・離すで切り替える
    fn softkbd_toggle_hold(&mut self, c: u8, cmds: &mut Vec<Cmd>) {
        let bit = 1u128 << c;
        let on = self.kbd_held & bit == 0;
        if on {
            self.kbd_held |= bit;
        } else {
            self.kbd_held &= !bit;
        }
        self.kbd_oneshot &= !bit;
        cmds.push(Cmd::Key(c, on));
    }

    /// 空のディスクに写す起動セクタを、入っているフロッピーと disks フォルダの Human68k のシステムディスクから探す
    fn find_fd_boot(&self) -> Option<Vec<u8>> {
        let mut c: Vec<PathBuf> = self.status.fd.iter().filter_map(|f| f.path.clone()).collect();
        c.push(config::base_dir().join("disks"));
        x68k::hdformat::find_fd_boot(&c)
    }

    /// 新規のハードディスクをフォーマット済みで作るための FORMAT.X を、入っているフロッピーと disks フォルダから探す
    fn find_format_x(&self) -> Option<Vec<u8>> {
        let mut c: Vec<PathBuf> = self.status.fd.iter().filter_map(|f| f.path.clone()).collect();
        c.push(config::base_dir().join("disks"));
        x68k::hdformat::find_format_x(&c)
    }

    fn open_settings(&mut self) {
        self.edit = self.settings.clone();
        self.midi_devices = midi_out::list_devices();
        self.midi_in_devices = midi_in::list_devices();
        self.show_settings = true;
        self.settings_raise = true;
        self.format_ready = self.find_format_x().is_some();
        // 開くたびに、本体の右隣から始める
        self.settings_pos = None;
        self.settings_now = None;
        self.settings_prev = None;
        self.settings_wait = 0;
    }

    // ---- 画面 ----

    fn screen(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().frame(Frame::new().fill(Color32::BLACK)).show(ctx, |ui| {
            let avail = ui.max_rect();
            if let Some(err) = self.status.error.clone() {
                self.error_view(ui, avail, &err);
                return;
            }
            let resp = ui.allocate_rect(avail, Sense::click());

            // 新しい画面が来ていたらテクスチャを差し替える
            let place;
            let ppp = ctx.pixels_per_point();
            let dot;
            {
                let f = match self.shared.frame.lock() {
                    Ok(f) => f,
                    Err(e) => e.into_inner(),
                };
                place = if self.settings.real_size { f.place } else { x68k::video::FULL };
                let scale = if self.fullscreen { 0 } else { self.settings.dot_scale };
                dot = config::dot_place(f.w, f.h, scale, [avail.min.x * ppp, avail.min.y * ppp, avail.max.x * ppp, avail.max.y * ppp]);
                let smooth = self.settings.smooth && dot.is_none();
                let changed = f.serial != self.tex_serial || self.tex_smooth != smooth;
                if changed && f.w > 0 && f.h > 0 && f.pix.len() >= f.w * f.h {
                    // 画素は R, G, B, A の順のバイト列になっている
                    let bytes = unsafe { std::slice::from_raw_parts(f.pix.as_ptr() as *const u8, f.w * f.h * 4) };
                    let img = egui::ColorImage::from_rgba_premultiplied([f.w, f.h], bytes);
                    let opts = if smooth { TextureOptions::LINEAR } else { TextureOptions::NEAREST };
                    match self.tex.as_mut() {
                        Some(t) => t.set(img, opts),
                        None => self.tex = Some(ctx.load_texture("screen", img, opts)),
                    }
                    if f.serial != self.tex_serial {
                        self.fps = f.fps;
                        self.fps_at = Some(Instant::now());
                    }
                    self.tex_serial = f.serial;
                    self.tex_smooth = smooth;
                }
            }

            self.view_rect = avail;
            self.view_extra = ui.ctx().screen_rect().size() - avail.size();
            let (rect, place) = match dot {
                Some([x, y, w, h]) => (Rect::from_min_size(egui::pos2(x / ppp, y / ppp), egui::vec2(w / ppp, h / ppp)), x68k::video::FULL),
                None => (self.screen_rect(avail), place),
            };
            if let (Some(t), false) = (self.tex.as_ref(), self.status.power_off) {
                let [x, y, w, h] = place;
                let pic = Rect::from_min_size(rect.min + rect.size() * egui::vec2(x, y), rect.size() * egui::vec2(w, h));
                ui.painter().image(t.id(), pic, Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
            }
            if let (Some(pos), false) = (self.rew_pos, self.status.power_off) {
                // 左上に、二重の三角と「何秒前」
                let p = ui.painter();
                let key = if self.settings.resume_key != 0 { input::key_name(self.settings.resume_key) } else { "Enter".into() };
                let font = FontId::proportional(20.0);
                let g = p.layout_no_wrap(format!("{:.1} 秒前", pos), font, TEXT);
                let pad = if self.port_pad.iter().any(|n| n.is_some()) { "、パッドの A/B/X/Y（×○□△）" } else { "" };
                let g2 = p.layout_no_wrap(format!("{} キー{}か「再開」で、ここから再開", key, pad), FontId::proportional(12.5), TEXT_DIM);
                let min = rect.min + egui::vec2(14.0, 14.0);
                let pill = Rect::from_min_size(min, egui::vec2((g.size().x + 60.0).max(g2.size().x + 28.0), g.size().y + g2.size().y + 20.0));
                p.rect_filled(pill, 9.0, Color32::from_rgba_unmultiplied(20, 24, 32, 205));
                let cy = min.y + 8.0 + g.size().y / 2.0;
                for k in 0..2 {
                    let x = min.x + 14.0 + k as f32 * 12.0;
                    p.add(egui::Shape::convex_polygon(vec![egui::pos2(x, cy), egui::pos2(x + 11.0, cy - 8.0), egui::pos2(x + 11.0, cy + 8.0)], ACCENT, Stroke::NONE));
                }
                let gy = g.size().y;
                p.galley(egui::pos2(min.x + 46.0, min.y + 8.0), g, TEXT);
                p.galley(egui::pos2(min.x + 14.0, min.y + 11.0 + gy), g2, TEXT_DIM);
            } else if self.status.paused && !self.status.power_off {
                let p = ui.painter();
                p.rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(20, 24, 32, 150));
                p.text(rect.center() - egui::vec2(0.0, 14.0), Align2::CENTER_CENTER, "一時停止中", FontId::proportional(20.0), TEXT);
                let hint = if self.paused { "Alt+F11 で再開します" } else { "ウィンドウを前に出すと再開します" };
                p.text(rect.center() + egui::vec2(0.0, 16.0), Align2::CENTER_CENTER, hint, FontId::proportional(13.5), TEXT_DIM);
            }
            if self.settings.fps_pos != 0 && self.rew_pos.is_none() && !self.status.power_off {
                self.draw_fps(ui.painter(), avail);
            }
            if self.status.power_off {
                let p = ui.painter();
                p.text(rect.center() - egui::vec2(0.0, 14.0), Align2::CENTER_CENTER, "電源が切れています", FontId::proportional(20.0), TEXT);
                p.text(rect.center() + egui::vec2(0.0, 16.0), Align2::CENTER_CENTER, "クリックすると電源が入ります", FontId::proportional(13.5), TEXT_DIM);
            }
            if resp.clicked() {
                if self.status.power_off {
                    self.send(Cmd::Reset);
                } else if !self.captured && self.rew_pos.is_none() {
                    self.set_capture(ctx, true);
                }
            }

            // ファイルをドラッグ中の案内
            let hovered: Option<Vec<PathBuf>> = ctx.input(|i| if i.raw.hovered_files.is_empty() { None } else { Some(i.raw.hovered_files.iter().filter_map(|f| f.path.clone()).collect()) });
            if let Some(files) = hovered {
                let p = ui.painter();
                p.rect_filled(avail, 0.0, Color32::from_rgba_unmultiplied(20, 24, 32, 200));
                let floppies = files.iter().filter(|f| is_floppy_drop(f)).count();
                if floppies == 1 || files.is_empty() {
                    // 1 枚のときは、左半分がドライブ 0、右半分がドライブ 1
                    let side = self.drop_drive(ctx);
                    let mid = avail.center().x;
                    for d in 0..2 {
                        let half = if d == 0 { Rect::from_min_max(avail.min, egui::pos2(mid, avail.max.y)) } else { Rect::from_min_max(egui::pos2(mid, avail.min.y), avail.max) };
                        let on = d == side;
                        if on {
                            p.rect_filled(half.shrink(6.0), 8.0, Color32::from_rgba_unmultiplied(86, 156, 235, 48));
                            p.rect_stroke(half.shrink(6.0), 8.0, Stroke::new(1.5_f32, ACCENT), egui::StrokeKind::Inside);
                        }
                        p.text(half.center() - egui::vec2(0.0, 12.0), Align2::CENTER_CENTER, format!("ドライブ {}", d), FontId::proportional(22.0), if on { TEXT } else { TEXT_DIM });
                        p.text(half.center() + egui::vec2(0.0, 18.0), Align2::CENTER_CENTER, if on { "ここに放すと入ります" } else { "" }, FontId::proportional(13.5), TEXT_DIM);
                    }
                } else if floppies >= 2 {
                    p.text(avail.center(), Align2::CENTER_CENTER, "ここに放すと、ドライブ 0 と 1 に入れます", FontId::proportional(20.0), TEXT);
                    p.text(avail.center() + egui::vec2(0.0, 30.0), Align2::CENTER_CENTER, "名前の順に、1 枚目がドライブ 0 に入ります", FontId::proportional(13.5), TEXT_DIM);
                } else {
                    p.text(avail.center(), Align2::CENTER_CENTER, "ここに放すと読み込みます", FontId::proportional(20.0), TEXT);
                }
                // ドラッグ中はカーソルの動きが届かないので、描き直しを続ける
                ctx.request_repaint();
            }
        });
    }

    /// 画面の隅に FPS を出す。どんな絵の上でも読めるように、黒いふちを付ける
    fn draw_fps(&self, p: &egui::Painter, area: Rect) {
        // 一時停止などで新しい画面が来なくなったら 0
        let live = self.fps_at.is_some_and(|t| t.elapsed() < front::fps::STALE);
        let text = front::fps::text(if live { self.fps } else { 0.0 });
        let color = config::parse_color(&self.settings.fps_color).unwrap_or([255; 3]);
        let [r, g, b] = color;
        let font = FontId::proportional(front::fps::size(area.height()));
        let m = 8.0;
        let (pos, align) = match self.settings.fps_pos {
            1 => (area.left_top() + egui::vec2(m, m), Align2::LEFT_TOP),
            2 => (area.right_top() + egui::vec2(-m, m), Align2::RIGHT_TOP),
            3 => (area.left_bottom() + egui::vec2(m, -m), Align2::LEFT_BOTTOM),
            _ => (area.right_bottom() - egui::vec2(m, m), Align2::RIGHT_BOTTOM),
        };
        let [er, eg, eb] = front::fps::edge(color);
        let edge = Color32::from_rgb(er, eg, eb);
        for (dx, dy) in [(-1.0, -1.0), (0.0, -1.0), (1.0, -1.0), (-1.0, 0.0), (1.0, 0.0), (-1.0, 1.0), (0.0, 1.0), (1.0, 1.0)] {
            p.text(pos + egui::vec2(dx, dy), align, &text, font.clone(), edge);
        }
        p.text(pos, align, &text, font, Color32::from_rgb(r, g, b));
    }

    fn error_view(&mut self, ui: &mut egui::Ui, avail: Rect, err: &str) {
        let w = 460.0f32.min(avail.width() - 40.0);
        let rect = Rect::from_center_size(avail.center(), egui::vec2(w, 260.0));
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(rect), |ui| {
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("起動できません").size(22.0).strong());
                ui.add_space(8.0);
                ui.label(RichText::new(err).color(TEXT_DIM));
                ui.add_space(8.0);
                ui.label(
                    RichText::new("BIOS フォルダには IPLROM.DAT（XVI は IPLROMXV.DAT、Compact は IPLROMCO.DAT）と CGROM.DAT が必要です")
                        .color(TEXT_DIM)
                        .size(12.5),
                );
                ui.add_space(14.0);
                if ui.button("BIOS フォルダを選ぶ…").clicked() {
                    self.edit = self.settings.clone();
                    self.pending = Some(Action::PickBios);
                }
                if ui.button("設定…").clicked() {
                    self.open_settings();
                }
            });
        });
    }

    // ---- 設定 ----

    /// 設定画面。本体のウィンドウの右側に並べて出す（1 つのウィンドウなので、まとめて画面を撮れる）。
    /// 開くときに本体のウィンドウを設定の幅だけ右へ広げ、閉じるときに元へ戻すので、エミュレータの画面の大きさは変わらない。
    fn settings_window(&mut self, ctx: &egui::Context) {
        const W: f32 = SETTINGS_W;
        let (inner, big) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().fullscreen.unwrap_or(false) || i.viewport().maximized.unwrap_or(false)));
        if !self.show_settings {
            self.settings_focused = false;
            if self.settings_grew > 0.0 && !big && !self.fullscreen {
                // 広げた分を戻す（最大化・全画面のあいだは待って、ふつうのウィンドウに戻ったときに戻す）
                if let Some(r) = inner {
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2((r.width() - self.settings_grew).max(320.0), r.height())));
                }
                self.settings_grew = 0.0;
            }
            return;
        }
        // 本体の操作は止めない（settings_detached は「本体の操作を止めない出し方」の印）
        self.settings_detached = true;
        if std::mem::take(&mut self.settings_raise) && self.settings_grew == 0.0 {
            if let (Some(r), false) = (inner, big) {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(r.width() + W, r.height())));
                self.settings_grew = W;
            }
        }
        let mut close = false;
        let fill = ctx.style().visuals.window_fill();
        let panel = egui::SidePanel::right("settings_panel").exact_width(W).resizable(false).frame(Frame::new().fill(fill)).show(ctx, |ui| {
            egui::TopBottomPanel::top("settings_title")
                .frame(Frame::new().fill(fill).inner_margin(egui::Margin { left: 14, right: 14, top: 8, bottom: 4 }))
                .show_separator_line(false)
                .show_inside(ui, |ui| {
                    ui.label(RichText::new("TwinX68 の設定").strong());
                    ui.add_space(4.0);
                    self.settings_tabs(ui);
                });
            egui::TopBottomPanel::bottom("settings_buttons")
                .frame(Frame::new().fill(fill).inner_margin(egui::Margin::symmetric(14, 10)))
                .show_inside(ui, |ui| self.settings_buttons(ui, &mut close));
            egui::CentralPanel::default().frame(Frame::new().fill(fill).inner_margin(egui::Margin { left: 14, right: 6, top: 6, bottom: 4 })).show_inside(ui, |ui| {
                let mut area = egui::ScrollArea::vertical().id_salt(("settings_scroll", self.settings_tab)).auto_shrink([false, false]);
                if let Some(y) = self.script.as_ref().and_then(|s| s.settings_scroll) {
                    area = area.vertical_scroll_offset(y);
                }
                area.show(ui, |ui| {
                    ui.set_width(SETTINGS_W - 40.0);
                    self.settings_body(ui);
                    ui.add_space(6.0);
                });
            });
        });
        // キー入力は、ふだんはエミュレータのもの。設定の中のスライダーや数値の欄を押して、そこにキーボードの
        // フォーカスがあるあいだだけ、設定のものにする（矢印キーでの調整や数値の打ち込みのため）。
        // スイッチやボタンを押しただけではフォーカスは移らないので、そのままエミュレータを操作できる。
        let rect = panel.response.rect;
        if let Some(p) = ctx.input(|i| if i.pointer.any_pressed() { i.pointer.interact_pos() } else { None }) {
            self.settings_owns = rect.contains(p);
        }
        self.settings_focused = self.settings_owns && ctx.memory(|m| m.focused().is_some());
        if close {
            self.show_settings = false;
            self.settings_focused = false;
        }
    }

    /// 設定画面の下の行（電源の入れ直しと「閉じる」）
    fn settings_buttons(&mut self, ui: &mut egui::Ui, close: &mut bool) {
        let changed = !self.edit.same_machine(&self.settings);
        ui.horizontal(|ui| {
            if changed {
                ui.label(RichText::new("この変更は、電源を入れ直すと反映されます").color(TEXT_DIM).size(12.5));
            }
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if ui.button("閉じる").clicked() {
                    *close = true;
                }
                let b = egui::Button::new(RichText::new("適用して電源を入れ直す").color(Color32::WHITE)).fill(if changed {
                    Color32::from_rgb(46, 108, 190)
                } else {
                    Color32::from_rgb(52, 56, 68)
                });
                if ui.add_enabled(changed, b).clicked() {
                    self.apply_restart();
                }
            });
        });
    }

    /// 本体サウンド（FM 音源と ADPCM、CD の音楽）の音量
    fn main_volume_slider(&mut self, ui: &mut egui::Ui) {
        let mut v = self.settings.volume * 100.0;
        if kb_slider(ui, true, egui::Slider::new(&mut v, 0.0..=100.0).fixed_decimals(0).suffix(" %").step_by(1.0)).changed() {
            self.settings.volume = v / 100.0;
            self.audio.set_volume(self.settings.volume);
        }
    }

    /// MIDI の音量。MIDI を出すもの（MIDI ボード・POLYPHON・RS-MIDI）がどれも切のときは動かせない。
    fn midi_volume_slider(&mut self, ui: &mut egui::Ui) {
        let on = self.settings.midi || self.settings.polyphon || self.settings.rs_midi;
        let mut v = self.settings.midi_volume * 100.0;
        let r = kb_slider(ui, on, egui::Slider::new(&mut v, 0.0..=100.0).fixed_decimals(0).suffix(" %").step_by(1.0));
        if r.changed() {
            self.settings.midi_volume = v / 100.0;
            self.send(Cmd::MidiVolume(self.settings.midi_volume));
        }
        if !on {
            r.on_disabled_hover_text("MIDI ボードを使うときに調整できます");
        }
    }

    /// 設定画面のタブの帯。選んでいるものは文字を明るくして、下に線を引く
    fn settings_tabs(&mut self, ui: &mut egui::Ui) {
        let mut pick = self.settings_tab;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            for (i, name) in SETTINGS_TABS.iter().enumerate() {
                if tab_button(ui, pick == i, name) {
                    pick = i;
                }
            }
        });
        let y = ui.min_rect().bottom();
        ui.painter().hline(ui.max_rect().x_range(), y, Stroke::new(1.0_f32, Color32::from_rgb(56, 61, 74)));
        if pick != self.settings_tab {
            self.settings_tab = pick;
            // キーの割り当て待ちのまま別のタブへ移ったら、待つのをやめる
            if self.key_wait.take().is_some() {
                self.input.capture.store(false, Ordering::Relaxed);
            }
        }
    }

    fn settings_body(&mut self, ui: &mut egui::Ui) {
        match self.settings_tab {
            0 => self.settings_machine(ui),
            1 => self.settings_boards(ui),
            2 => self.settings_disks(ui),
            3 => self.settings_audio(ui),
            4 => self.joy_settings(ui),
            _ => self.settings_screen(ui),
        }
    }

    fn settings_machine(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        egui::Grid::new("g_machine").num_columns(2).spacing([18.0, 9.0]).min_col_width(110.0).show(ui, |ui| {
            ui.label("機種");
            egui::ComboBox::from_id_salt("model").selected_text(model_name(&self.edit.model)).show_ui(ui, |ui| {
                for (k, n) in MODELS {
                    if ui.selectable_value(&mut self.edit.model, k.to_string(), n).changed() {
                        // X68030 は 4MB から
                        self.edit.ram_mb = self.edit.ram_mb.max(config::min_ram(k));
                    }
                }
            });
            ui.end_row();

            // アクセラレータ。X68000・XVI・Compact は Xellent30、X68030 は 040turbo・060turbo
            let accel = self.edit.accel();
            let choices: &[Accel] = if self.edit.model == "x68030" { &[Accel::None, Accel::Turbo040, Accel::Turbo060] } else { &[Accel::None, Accel::Xellent30] };
            ui.label("アクセラレータ");
            egui::ComboBox::from_id_salt("accel").selected_text(accel.name()).show_ui(ui, |ui| {
                for a in choices {
                    if ui.selectable_label(accel == *a, a.name()).clicked() && accel != *a {
                        self.edit.accel = config::accel_key(*a).to_string();
                        // 標準のクロックが変わるので、手で決めた値は戻す
                        self.edit.cpu_mhz = 0;
                    }
                }
            });
            ui.end_row();
            let accel = self.edit.accel();

            match accel {
                Accel::Turbo040 | Accel::Turbo060 => {
                    ui.label("CPU");
                    ui.label(if accel == Accel::Turbo040 { "MC68040（MMU・FPU 内蔵）" } else { "MC68060（MMU・FPU 内蔵）" });
                    ui.end_row();
                }
                Accel::Xellent30 => {
                    // ボードの MPU。MC68EC030 のほか、MMU つきの MC68030 に載せ替えた状態も選べる
                    ui.label("ボードの CPU");
                    let name = |mmu: bool| if mmu { "MC68030（MMU あり）" } else { "MC68EC030（MMU なし・標準）" };
                    egui::ComboBox::from_id_salt("cpu030").selected_text(name(self.edit.mmu)).show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.edit.mmu, false, name(false));
                        ui.selectable_value(&mut self.edit.mmu, true, name(true));
                    });
                    ui.end_row();
                }
                Accel::None if self.edit.model == "x68030" => {
                    // 実機の CPU は MC68EC030。MMU つきの MC68030 に載せ替えた状態も選べる
                    ui.label("CPU");
                    let name = |mmu: bool| if mmu { "MC68030（MMU あり）" } else { "MC68EC030（MMU なし・標準）" };
                    egui::ComboBox::from_id_salt("cpu030").selected_text(name(self.edit.mmu)).show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.edit.mmu, false, name(false));
                        ui.selectable_value(&mut self.edit.mmu, true, name(true));
                    });
                    ui.end_row();

                }
                Accel::None => {}
            }

            ui.label("自動互換判定");
            let was = self.settings.auto_compat;
            toggle(ui, &mut self.settings.auto_compat, "ディスクに合わせて設定する").on_hover_text(
                "入れたディスクに合わせて、互換モード・メモリの大きさ・書き込み禁止を自動で決めます。\n切ると、必要な設定を知らせるだけにします。",
            );
            ui.end_row();
            if self.settings.auto_compat != was {
                self.send(Cmd::AutoCompat(self.settings.auto_compat));
                self.save_settings();
            }

            if self.edit.model == "x68030" && accel != Accel::Xellent30 {
            // 実機では XF3〜XF5 を押したまま起動する。68030 に対応していない古いソフトのためのモード
            ui.label("互換モード").on_hover_text("68030 に対応していない古いソフトを動かすためのモードです。\n実機では XF3〜XF5 を押したまま起動します。ここで選ぶと、起動やリセットのたびに押したことにします。");
            let name = |k: &str| match k {
                "xf3" => "XF3 — X68000 と同じくらいの速さ",
                "xf4" => "XF4 — X68000 XVI と同じくらいの速さ",
                "xf5" => "XF5 — 最高速",
                _ if self.settings.auto_compat => "自動 — ディスクに合わせる",
                _ => "使わない — 通常の起動",
            };
            // 前の版の「使わない」は、自動として扱う
            if !matches!(self.edit.boot_key.as_str(), "auto" | "xf3" | "xf4" | "xf5") {
                self.edit.boot_key = "auto".into();
            }
            let cur = name(&self.edit.boot_key);
            egui::ComboBox::from_id_salt("bootkey").selected_text(cur).show_ui(ui, |ui| {
                for k in ["auto", "xf3", "xf4", "xf5"] {
                    ui.selectable_value(&mut self.edit.boot_key, k.to_string(), name(k));
                }
            });
            ui.end_row();
            // 互換モードで起動すると、IPL ROM は ROM の Human68k を立ち上げ、フロッピー（A ドライブ）から始める。
            // ハードディスクだけのときは、本体側（emu.rs の hold_boot_key）が互換モードを使わずに起動するので、そのことを知らせる。
            // 互換モードは起動のときにだけ見るので、選んだらすぐ本体へ渡す（次のリセット・電源の入れ直しから働く）
            if self.edit.boot_key != self.settings.boot_key {
                self.settings.boot_key = self.edit.boot_key.clone();
                self.send(Cmd::BootKey(self.edit.boot_key.clone()));
                self.save_settings();
            }
            ui.label("");
            let now = match self.status.compat_key {
                Some(code) => format!("いまは互換モード（XF{}）で動いています", code - 0x54),
                None => "いまは通常のモード（互換モードなし）で動いています".to_string(),
            };
            ui.label(RichText::new(format!("{}\n変更は、次のリセット・電源の入れ直しから働きます", now)).color(TEXT_DIM).size(12.0));
            ui.end_row();
            if self.edit.boot_key != "none" && self.edit.boot_key != "auto" && self.edit.hd_active().iter().any(|h| !h.is_empty()) {
                ui.label("");
                ui.label(RichText::new("フロッピーを入れずに起動したときは、互換モードを使わずに\nハードディスクから起動します").color(TEXT_DIM).size(12.0));
                ui.end_row();
            }
            }

            // 間を空ループ（CPU の空回り）で取っているソフト用。その場で効く
            ui.label("空ループの速さ");
            let name = |k: &str| match k {
                "on" => "いつも 10MHz に合わせる",
                "off" => "合わせない（実機と同じ）",
                _ => "自動 — 互換モードか、クロックを上げたとき",
            };
            egui::ComboBox::from_id_salt("waitloop").width(330.0).selected_text(name(&self.edit.wait_loop)).show_ui(ui, |ui| {
                for k in ["auto", "on", "off"] {
                    ui.selectable_value(&mut self.edit.wait_loop, k.to_string(), name(k));
                }
            });
            ui.end_row();
            if self.edit.wait_loop != self.settings.wait_loop {
                self.settings.wait_loop = self.edit.wait_loop.clone();
                self.send(Cmd::WaitLoop(self.edit.wait_loop.clone()));
                self.save_settings();
            }
            ui.label("");
            let now = if self.settings.wait_loop_on(self.status.compat_key.is_some()) { "いまは合わせています" } else { "いまは合わせていません" };
            ui.label(
                RichText::new(format!("CPU の空回りで間を取る古いソフトが、速い CPU で速くなりすぎるのを防ぎます\n（スペースハリアーのミスのあとの演出など）。ほかの処理の速さは変わりません\n{}", now))
                    .color(TEXT_DIM)
                    .size(12.0),
            );
            ui.end_row();

            if accel == Accel::Turbo060 {
                // 060turbo のボードに載せる SIMM（$10000000〜）
                ui.label("ローカルメモリ");
                let name = |mb: usize| if mb == 0 { "なし".to_string() } else { format!("{} MB", mb) };
                egui::ComboBox::from_id_salt("himem").selected_text(name(self.edit.himem_mb)).show_ui(ui, |ui| {
                    for mb in [0usize, 16, 32, 64, 128] {
                        ui.selectable_value(&mut self.edit.himem_mb, mb, name(mb));
                    }
                });
                ui.end_row();
            }

            ui.label("メモリ");
            egui::ComboBox::from_id_salt("ram").selected_text(format!("{} MB", self.edit.ram_mb)).show_ui(ui, |ui| {
                for mb in [1usize, 2, 4, 6, 8, 10, 12].into_iter().filter(|m| *m >= config::min_ram(&self.edit.model)) {
                    ui.selectable_value(&mut self.edit.ram_mb, mb, format!("{} MB", mb));
                }
            });
            ui.end_row();

            ui.label("CPU クロック");
            ui.horizontal(|ui| {
                // 0 は機種の標準（XVI・Compact は 16.7 MHz）
                let std_mhz = self.edit.accel().default_clock_hz(self.edit.model()) / 1_000_000;
                let mut v = if self.edit.cpu_mhz == 0 { std_mhz } else { self.edit.cpu_mhz };
                if kb_slider(ui, true, egui::Slider::new(&mut v, 1..=config::CPU_MHZ_MAX).suffix(" MHz").step_by(1.0)).changed() {
                    self.edit.cpu_mhz = if v == std_mhz { 0 } else { v };
                }
                if ui.add_enabled(self.edit.cpu_mhz != 0, egui::Button::new("標準に戻す").small()).clicked() {
                    self.edit.cpu_mhz = 0;
                }
            });
            // クロックは、機種とアクセラレータが動いているものと同じなら、電源を入れ直さずにその場で変える
            // （違うときは標準の値が変わるので、ほかの変更と一緒に「適用して電源を入れ直す」で反映する）
            if self.edit.cpu_mhz != self.settings.cpu_mhz && self.edit.model == self.settings.model && self.edit.accel == self.settings.accel {
                self.settings.cpu_mhz = self.edit.cpu_mhz;
                self.save_settings();
                self.send(Cmd::SetClock(self.edit.cpu_mhz));
            }
            ui.end_row();
        });

        section(ui, "BIOS の場所");
        let bios = self.edit.bios_path(&self.base);
        ui.label(RichText::new(bios.to_string_lossy()).color(TEXT_DIM).size(12.5));
        ui.horizontal(|ui| {
            if ui.small_button("フォルダを選ぶ…").clicked() {
                self.pending = Some(Action::PickBios);
            }
            if ui.add_enabled(!self.edit.bios_dir.is_empty(), egui::Button::new("既定に戻す").small()).clicked() {
                self.edit.bios_dir.clear();
            }
        });
    }

    fn settings_boards(&mut self, ui: &mut egui::Ui) {
        let is_first = self.edit.model == "x68000";
        section(ui, "音と MIDI");
        toggle(ui, &mut self.edit.midi, "MIDI ボード（CZ-6BM1）");
        toggle(ui, &mut self.edit.rs_midi, "RS-232C の MIDI アダプタ（RS-MIDI）").on_hover_text(
            "RS-232C 端子に MIDI アダプタ（または音源の PC 接続端子）をつないだ状態にします。\nRS-232C へ送ったデータを、Windows の MIDI 出力へ送ります。MIDI ボードと同時に使えます。\n対応ソフト（RCD.X の -c、Z-MUSIC の RS-232C 版など）が要ります。",
        );
        toggle(ui, &mut self.edit.polyphon, "サブ MPU ボード（POLYPHON）").on_hover_text(
            "ボードの上で別の MPU（16MHz の 68000 系）が動く拡張ボードです。対応ソフト（PCM8SB.X など）が要ります。\nBIOS フォルダにボードの ROM（U17-EPROM.ROM）を入れてください。無いときはつながりません。\nボードの MIDI OUT は、Windows の MIDI 出力へ送ります。",
        );
        toggle(ui, &mut self.edit.mercury, "PCM ボード（Mercury-Unit）").on_hover_text(
            "16 ビット PCM（最高 48kHz ステレオ）を再生する拡張ボードです。対応ソフト（PCM8PP.X など）が要ります。\n音量は ADPCM のつまみで変わります。録音（光入力）と、満開製作所版の FM 音源・256 色モードはありません。",
        );
        if self.edit.midi || self.edit.polyphon || self.edit.rs_midi {
            ui.horizontal(|ui| {
                ui.add_space(42.0);
                ui.label(if self.edit.rs_midi { "MIDI ボードの出力先" } else { "出力先" });
                let cur = if self.edit.midi_device.is_empty() {
                    self.midi_devices.first().cloned().unwrap_or_else(|| "（デバイスなし）".into())
                } else {
                    self.edit.midi_device.clone()
                };
                egui::ComboBox::from_id_salt("midi_dev").width(280.0).truncate().selected_text(cur.clone()).show_ui(ui, |ui| {
                    for n in self.midi_devices.clone() {
                        ui.selectable_value(&mut self.edit.midi_device, n.clone(), n);
                    }
                });
            });
        }
        if self.edit.rs_midi {
            // RS-MIDI の出力先。選ばなければ MIDI ボードと同じところへ送る
            ui.horizontal(|ui| {
                ui.add_space(42.0);
                ui.label("RS-MIDI の出力先");
                let cur = if self.edit.rs_midi_device.is_empty() { "MIDI ボードと同じ".to_string() } else { self.edit.rs_midi_device.clone() };
                egui::ComboBox::from_id_salt("rs_midi_dev").width(280.0).truncate().selected_text(cur.clone()).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.edit.rs_midi_device, String::new(), "MIDI ボードと同じ");
                    for n in self.midi_devices.clone() {
                        ui.selectable_value(&mut self.edit.rs_midi_device, n.clone(), n);
                    }
                });
            });
        }
        if self.edit.midi || self.edit.rs_midi {
            // MIDI の入力元。動かしたまま切り替えられる
            ui.horizontal(|ui| {
                ui.add_space(42.0);
                ui.label("MIDI の入力元").on_hover_text("PC につないだ MIDI キーボードなどの演奏を、MIDI ボードと RS-MIDI の MIDI IN で受けます。\nつないだばかりで出てこないときは、設定を開き直してください。");
                let none = "使わない";
                let cur = if self.edit.midi_in_device.is_empty() { none.to_string() } else { self.edit.midi_in_device.clone() };
                egui::ComboBox::from_id_salt("midi_in_dev").width(280.0).truncate().selected_text(cur).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.edit.midi_in_device, String::new(), none);
                    for n in self.midi_in_devices.clone() {
                        ui.selectable_value(&mut self.edit.midi_in_device, n.clone(), n);
                    }
                });
            });
            if self.edit.midi_in_device != self.settings.midi_in_device {
                self.settings.midi_in_device = self.edit.midi_in_device.clone();
                self.save_settings();
                self.send(Cmd::MidiInDevice(self.edit.midi_in_device.clone()));
            }
        }
        section(ui, "そのほか");
        toggle(ui, &mut self.edit.network, "イーサネットボード（Neptune-X）").on_hover_text(
            "NE2000 互換のイーサネットボードです。PC のネットワークへ、内蔵の中継を通して出ます。\nIP アドレスは DHCP で 10.0.2.15、ゲートウェイと DNS は 10.0.2.2 です。\n使うには X68000 側にドライバが要ります（NetBSD/x68k は標準で対応）。",
        );
        if matches!(self.edit.accel(), Accel::Turbo040 | Accel::Turbo060) {
            ui.label(RichText::new("数値演算プロセッサは MPU に内蔵しています").color(TEXT_DIM));
        } else {
            let fpu_label = if self.edit.model == "x68030" { "数値演算プロセッサ（MC68881）" } else { "数値演算プロセッサボード（CZ-6BP1）" };
            toggle(ui, &mut self.edit.fpu, fpu_label);
        }
        if is_first {
            toggle(ui, &mut self.edit.scsi, "SCSI ボード（CZ-6BS1）");
        } else {
            ui.label(RichText::new("SCSI は本体に内蔵しています").color(TEXT_DIM));
        }
        toggle(ui, &mut self.edit.sram_64k, "SRAM 64KB 改造").on_hover_text(
            "本体の SRAM を 16KB から 64KB に増設する改造をした状態にします。\nSRAM64KB 改造機用の SRAM ディスク（SRAMDISK64K.SYS）などが使えます。\n切ったままそのドライバを使うと、入れたファイルの中身が壊れます。\n増えた 48KB の中身は別のファイルに残るので、切ってからまた入れても消えません。",
        );
        let xel = self.edit.accel() == Accel::Xellent30;
        if self.edit.model == "x68030" || xel {
            // 実機の改造。本体の基板は FC2 でユーザーモードを見分けて I/O などを守っているので、切ると守りが効かなくなる
            toggle(ui, &mut self.edit.fc2_cut, if xel { "FC2 ピンカット（ボードの 68030）" } else { "FC2 ピンカット" }).on_hover_text(
                "MPU の FC2 ピンを切る改造をした状態にします。\nユーザーモードのプログラムでも、I/O・画面のメモリ・スーパーバイザ領域を読み書きできるようになります。\nNetBSD/x68k で X Window System を使うときなどに入れます。ふだんは切っておいてください。",
            );
        }

    }

    fn settings_disks(&mut self, ui: &mut egui::Ui) {
        let is_first = self.edit.model == "x68000";
        section(ui, "フロッピーディスク");
        let was = self.settings.fd_real_speed;
        toggle(ui, &mut self.settings.fd_real_speed, "実機と同じ速さで読み書きする").on_hover_text(
            "ディスクの回転とヘッドの動きにかかる時間も再現します。\n読み込み中の曲や演出が、実機と同じ長さで出ます。その分、起動や場面の切り替えは長く待ちます。\n切ると、待ち時間をほとんど入れずに読みます。ゲームの途中でも切り替えられます。",
        );
        if self.settings.fd_real_speed != was {
            self.send(Cmd::FdRealSpeed(self.settings.fd_real_speed));
        }
        let was = (self.settings.virus_check, self.settings.virus_clean);
        toggle(ui, &mut self.settings.virus_check, "ウイルスチェック").on_hover_text(
            "起動セクタに感染するウイルスがいないか、フロッピーを入れるときに調べます。\n見つけたら、入れずに知らせます。\n切っても、SRAM に入り込んだウイルスは取り除きます。",
        );
        ui.add_enabled_ui(self.settings.virus_check, |ui| {
            toggle(ui, &mut self.settings.virus_clean, "見つけたら取り除く").on_hover_text(
                "イメージファイルの起動セクタを、自作の起動セクタに書き換えてから入れます。ほかの中身は変えません。\n書き込み禁止のイメージは、ファイルを変えずに、動かすあいだだけ取り除きます。",
            );
        });
        if (self.settings.virus_check, self.settings.virus_clean) != was {
            self.send(Cmd::Virus(self.settings.virus_check, self.settings.virus_clean));
        }
        section(ui, "ハードディスク（SCSI・SASI）");
        // 初代 X68000 は SASI を内蔵しているので、SCSI ボードがなくても HDF（SASI 用）はつなげる
        let scsi_on = true;
        ui.add_enabled_ui(scsi_on, |ui| {
            egui::Grid::new("g_hd").num_columns(3).spacing([12.0, 8.0]).show(ui, |ui| {
                // ▲▼ の上に、何のボタンかを書いておく
                ui.label(RichText::new("有効").color(TEXT_DIM).size(12.0));
                ui.label("");
                ui.label(RichText::new("起動順").color(TEXT_DIM).size(12.0));
                ui.end_row();
                // 使っている欄と、その下の空き 1 つまでを出す（少なくとも 4 つ）。全部で SCSI 7 台・SASI 16 台まで
                let used = self.edit.hd.iter().rposition(|p| !p.is_empty()).map(|i| i + 1).unwrap_or(0);
                let rows = (used + 1).clamp(4, HD_SLOTS);
                let scsi_ids = self.edit.hd_scsi_ids();
                for id in 0..rows {
                    let path = self.edit.hd[id].clone();
                    // SASI 用のイメージは、上から数えた順番がドライブ番号になる。
                    // X68030 だけは、その欄の ID の SCSI につないだ SASI のディスクになる。
                    let sasi = !path.is_empty() && x68k::sasi::is_sasi_image(Path::new(&path));
                    let off = self.edit.hd_off[id];
                    ui.horizontal(|ui| {
                        // 外さずに、つないでいない状態にできる（イメージの指定は残る）
                        let mut on = !off;
                        if ui.add_enabled(!path.is_empty(), egui::Checkbox::without_text(&mut on)).on_hover_text("チェックを外すと、イメージを外さずに、つないでいない状態にします").changed() {
                            self.edit.hd_off[id] = !on;
                        }
                        if off {
                            // 無効の欄は番号を取らない
                            ui.label(RichText::new("—").color(TEXT_DIM));
                        } else if sasi && self.edit.model != "x68030" {
                            let act = self.edit.hd_active();
                            let n = act[..id].iter().filter(|p| !p.is_empty() && x68k::sasi::is_sasi_image(Path::new(p.as_str()))).count();
                            ui.label(format!("SASI {}", n));
                        } else if path.is_empty() {
                            // 番号は有効なディスクを上から数えて決まるので、空きの欄には無い
                            ui.label(RichText::new("—").color(TEXT_DIM));
                        } else if let Some(n) = scsi_ids[id] {
                            ui.label(format!("ID {}", n));
                        } else {
                            ui.label(RichText::new("ID 不足").color(LED_RED)).on_hover_text("SCSI は ID 0〜6 の 7 台までです。ほかのディスクを無効にすると、つなげます");
                        }
                    });
                    if !path.is_empty() && off {
                        let n = Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.clone());
                        ui.add_sized([170.0, 22.0], egui::Label::new(RichText::new(format!("（無効）{}", n)).color(TEXT_DIM)).halign(Align::LEFT).truncate()).on_hover_text(&path);
                    } else if path.is_empty() {
                        ui.add_sized([170.0, 22.0], egui::Label::new(RichText::new("未接続").color(TEXT_DIM)).halign(Align::LEFT));
                    } else {
                        let n = Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.clone());
                        ui.add_sized([170.0, 22.0], egui::Label::new(n).halign(Align::LEFT).truncate()).on_hover_text(&path);
                    }
                    ui.horizontal(|ui| {
                        // 起動は番号の小さいものから試すので、上下の入れ替えで起動するディスクを選べる
                        let last = self.edit.hd.len() - 1;
                        if ui.add_enabled(id > 0 && (!path.is_empty() || !self.edit.hd[id - 1].is_empty()), egui::Button::new("▲").small()).on_hover_text("1 つ上と入れ替える（いちばん上の有効なディスクから起動します）").clicked() {
                            self.edit.hd.swap(id, id - 1);
                            self.edit.hd_off.swap(id, id - 1);
                        }
                        if ui.add_enabled(id < last && id + 1 < rows && (!path.is_empty() || !self.edit.hd[id + 1].is_empty()), egui::Button::new("▼").small()).on_hover_text("1 つ下と入れ替える").clicked() {
                            self.edit.hd.swap(id, id + 1);
                            self.edit.hd_off.swap(id, id + 1);
                        }
                        if ui.small_button("選ぶ…").clicked() {
                            self.pending = Some(Action::PickHd(id));
                        }
                        if ui.small_button("新規…").clicked() {
                            self.pending = Some(Action::NewHd(id));
                        }
                        if ui.add_enabled(!path.is_empty(), egui::Button::new("外す").small()).clicked() {
                            self.edit.hd[id].clear();
                            self.edit.hd_off[id] = false;
                        }
                    });
                    ui.end_row();
                }
            });
            ui.horizontal(|ui| {
                ui.label("「新規…」で作るディスク");
                let kind = |sasi: bool| if sasi { "SASI（HDF）" } else { "SCSI（HDS）" };
                egui::ComboBox::from_id_salt("newhd_kind").width(110.0).selected_text(kind(self.new_hd_sasi)).show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.new_hd_sasi, false, kind(false));
                    ui.selectable_value(&mut self.new_hd_sasi, true, kind(true));
                });
                let name = |mb: u32| if mb >= 1024 { format!("{} GB", mb / 1024) } else { format!("{} MB", mb) };
                if self.new_hd_sasi {
                    let sizes = x68k::hdformat::SASI_SIZES_MB;
                    egui::ComboBox::from_id_salt("newhd_sasi_size").width(110.0).selected_text(name(self.new_sasi_mb)).show_ui(ui, |ui| {
                        for mb in sizes {
                            let t = if mb == sizes[sizes.len() - 1] { format!("{}（最大）", name(mb)) } else { name(mb) };
                            ui.selectable_value(&mut self.new_sasi_mb, mb, t);
                        }
                    });
                } else {
                    egui::ComboBox::from_id_salt("newhd_scsi_size").width(110.0).selected_text(name(self.new_hd_mb)).height(360.0).show_ui(ui, |ui| {
                        for mb in NEW_SCSI_SIZES_MB {
                            let t = if mb == x68k::hdformat::SCSI_MAX_MB { format!("{}（最大）", name(mb)) } else { name(mb) };
                            ui.selectable_value(&mut self.new_hd_mb, mb, t);
                        }
                    });
                }
            });
            if !self.format_ready {
                ui.label(
                    RichText::new("Human68k 3.02 のシステムディスクが見つからないので、未フォーマットで作ります。disks フォルダに置くかドライブに入れておくと、フォーマット済みで作れます")
                        .color(Color32::from_rgb(230, 170, 90))
                        .size(12.0),
                );
            }
            let sasi = if self.edit.model == "x68030" { "HDF は、その ID の SCSI につないだ SASI のディスクになります" } else { "HDF は SASI のハードディスクになり、上から順にドライブ 0、1… と番号が付きます" };
            egui::CollapsingHeader::new(RichText::new("ハードディスクの説明").color(TEXT_DIM).size(12.5)).id_salt("hd_help").show(ui, |ui| {
                for t in [
                    "いちばん上の有効なディスクから起動します。▲▼ で順番を入れ替えられます",
                    "HDS は SCSI 用（X68000 では SCSI ボードが必要）、HDF は SASI 用です",
                    sasi,
                    "SCSI は ID 0〜6 の 7 台、SASI は 15 台までつなげます。欄は使った分だけ増えます",
                    "作れる大きさは、SCSI が 10 MB〜4 GB、SASI が 10・20・40 MB です",
                    "Human68k 3.02 のシステムディスクがあれば、フォーマット済み（領域 1 つ）で作ります",
                ] {
                    ui.label(RichText::new(format!("・{}", t)).color(TEXT_DIM).size(12.0));
                }
            });
        });

        section(ui, "CD-ROM・MO");
        // CD-ROM ドライブも SCSI の機器。SCSI があるときだけつなげる
        let has_scsi = !is_first || self.edit.scsi;
        ui.add_enabled_ui(has_scsi, |ui| {
            ui.horizontal(|ui| {
                let mut on = self.edit.cd_drive && has_scsi;
                if ui.add(egui::Checkbox::new(&mut on, "CD-ROM ドライブ")).on_hover_text("印を外すと、CD-ROM ドライブをつながない状態にします").changed() {
                    self.edit.cd_drive = on;
                }
                let text = |id: i32| if (0..7).contains(&id) { format!("SCSI ID {}", id) } else { "ID は自動".to_string() };
                ui.add_enabled_ui(on, |ui| {
                    egui::ComboBox::from_id_salt("cd_scsi_id").width(120.0).selected_text(text(self.edit.cd_id)).show_ui(ui, |ui| {
                        for id in -1..7 {
                            // ハードディスクが使っている ID は選べない
                            let used = id >= 0 && self.edit.hd_scsi_ids().contains(&Some(id as usize));
                            ui.add_enabled_ui(!used, |ui| {
                                ui.selectable_value(&mut self.edit.cd_id, id, text(id));
                            });
                        }
                    });
                });
                ui.add_space(24.0);
                let mut on = self.edit.mo_drive && has_scsi;
                if ui.add(egui::Checkbox::new(&mut on, "MO ドライブ")).on_hover_text("128〜640 MB の MO のイメージ（MOS）を使えます。SCSI ID は 5（ふさがっていれば、空いているところ）です").changed() {
                    self.edit.mo_drive = on;
                }
            });
        });
        if !has_scsi {
            ui.label(RichText::new("CD-ROM ドライブと MO ドライブは、SCSI ボードを入れたときだけ使えます").color(TEXT_DIM).size(12.0));
        } else if self.edit.cd_drive && !(0..7).contains(&self.edit.cd_id) {
            ui.label(RichText::new("CD-ROM の ID が自動のときは、CD が入っていて ID 0 が空いていれば ID 0、それ以外は ID 6 になります（電源投入とリセットのときに決まります）").color(TEXT_DIM).size(12.0));
        }

        section(ui, "PC のフォルダ（WindrvXM）");
        egui::Grid::new("g_host").num_columns(3).spacing([12.0, 8.0]).show(ui, |ui| {
            // 使っている欄と、その下の空き 1 つまでを出す
            let used = self.edit.host_dirs.iter().rposition(|p| !p.is_empty()).map(|i| i + 1).unwrap_or(0);
            for n in 0..(used + 1).min(x68k::hostfs::HOST_SLOTS) {
                ui.label(format!("フォルダ {}", n + 1));
                let path = self.edit.host_dirs[n].clone();
                if path.is_empty() {
                    ui.add_sized([240.0, 22.0], egui::Label::new(RichText::new("未設定").color(TEXT_DIM)).halign(Align::LEFT));
                } else {
                    let name = Path::new(&path).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| path.clone());
                    ui.add_sized([240.0, 22.0], egui::Label::new(name).halign(Align::LEFT).truncate()).on_hover_text(&path);
                }
                ui.horizontal(|ui| {
                    if ui.small_button("選ぶ…").clicked() {
                        self.pending = Some(Action::PickHostDir(n));
                    }
                    if ui.add_enabled(!path.is_empty(), egui::Button::new("外す").small()).clicked() {
                        self.edit.host_dirs[n].clear();
                    }
                });
                ui.end_row();
            }
        });
        toggle(ui, &mut self.edit.host_read_only, "読み取り専用で見せる");
        ui.label(
            RichText::new("CONFIG.SYS に「DEVICE = \\SYS\\WindrvXM.SYS」と書くと、ここで選んだフォルダが Human68k のドライブになります")
                .color(TEXT_DIM)
                .size(12.0),
        );

    }

    fn settings_audio(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        egui::Grid::new("g_audio").num_columns(2).spacing([18.0, 9.0]).min_col_width(110.0).show(ui, |ui| {
            ui.label("本体サウンド");
            self.main_volume_slider(ui);
            ui.end_row();
            ui.label(RichText::new("　FM 音源").color(TEXT_DIM));
            let mut fm = self.settings.fm_volume * 100.0;
            let c1 = kb_slider(ui, true, egui::Slider::new(&mut fm, 0.0..=200.0).fixed_decimals(0).suffix(" %").step_by(1.0)).changed();
            ui.end_row();
            ui.label(RichText::new("　ADPCM").color(TEXT_DIM));
            let mut pcm = self.settings.adpcm_volume * 100.0;
            let c2 = kb_slider(ui, true, egui::Slider::new(&mut pcm, 0.0..=200.0).fixed_decimals(0).suffix(" %").step_by(1.0)).changed();
            ui.end_row();
            ui.label(RichText::new("　CD の音楽").color(TEXT_DIM));
            let mut cd = self.settings.cd_volume * 100.0;
            let c3 = kb_slider(ui, true, egui::Slider::new(&mut cd, 0.0..=200.0).fixed_decimals(0).suffix(" %").step_by(1.0)).changed();
            ui.end_row();
            if c1 || c2 || c3 {
                self.settings.cd_volume = cd / 100.0;
                self.settings.fm_volume = fm / 100.0;
                self.settings.adpcm_volume = pcm / 100.0;
                self.send(Cmd::Volumes(self.settings.fm_volume, self.settings.adpcm_volume, self.settings.cd_volume));
            }
            ui.label("MIDI");
            self.midi_volume_slider(ui);
            ui.end_row();
        });

        section(ui, "音質");
        let was = self.settings.audio_hq;
        egui::Grid::new("g_quality").num_columns(2).spacing([18.0, 9.0]).min_col_width(110.0).show(ui, |ui| {
            ui.label("音の変換");
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.settings.audio_hq, false, "標準");
                ui.radio_value(&mut self.settings.audio_hq, true, "高品質");
            });
            ui.end_row();
        });
        if self.settings.audio_hq != was {
            self.send(Cmd::AudioHq(self.settings.audio_hq));
        }
        let rate = self.audio.rate.load(Ordering::Relaxed);
        let to = if rate == 0 { "".to_string() } else { format!("（いまは {}kHz）", rate as f32 / 1000.0) };
        ui.label(
            RichText::new(format!(
                "本体の音（62.5kHz）を、Windows の再生デバイスの周波数{}に合わせて鳴らします。\n標準：処理が軽く、高い音が少しやわらかくなります。\n高品質：高い音まで元のまま出て、にごりも減ります。CPU を少し多く使います。\n録音と録画の音にも使います（次に始めたときから）。MIDI の音は変わりません。",
                to
            ))
            .color(TEXT_DIM)
            .size(12.0),
        );

        section(ui, "改造");
        let was = self.settings.adpcm_double;
        toggle(ui, &mut self.settings.adpcm_double, "ADPCM 倍速改造（31.2kHz）").on_hover_text(
            "ADPCM を 31.2kHz で鳴らせるように改造した本体と同じ動きにします。\n改造機用のソフト（31.2kHz パッチを当てた SCM の -2 など）を使うときだけ入れてください。\n\n入れたときの、ふつうのソフトへの影響:\n・15.6kHz、10.4kHz の音は変わりません。\n・5.2kHz、3.9kHz の音（容量を減らした声や効果音など）は、4 倍の速さで甲高く鳴ります。\n・7.8kHz の音は、ソフトの鳴らし方によって 4 倍の速さになります。",
        );
        if self.settings.adpcm_double != was {
            self.send(Cmd::AdpcmDouble(self.settings.adpcm_double));
        }
    }

    fn settings_screen(&mut self, ui: &mut egui::Ui) {
        section(ui, "画面");
        // ドットバイドットのウィンドウでは使わないので、効く場面を書き添える
        let dot = self.settings.dot_scale > 0;
        toggle(ui, &mut self.settings.smooth, if dot { "なめらかに拡大する（4:3 と全画面のときだけ）" } else { "なめらかに拡大する" });
        let was = self.settings.real_size;
        toggle(ui, &mut self.settings.real_size, if dot { "絵の幅と高さを実機のモニタに合わせる（4:3 と全画面のときだけ）" } else { "絵の幅と高さを実機のモニタに合わせる" }).on_hover_text(
            "実機のモニタと同じように、ソフトごとの画面の設定に合わせた大きさで映します。\n左右や上下に黒い余白が出るソフトがあります（ぷよぷよなど）。\n切ると、どのソフトも画面いっぱいに広げます。\nスクリーンショット（画面の比率に合わせる）と録画にも使います。",
        );
        if self.settings.real_size != was {
            self.send(Cmd::RealSize(self.settings.real_size));
        }
        let was = self.settings.sprite_limit;
        toggle(ui, &mut self.settings.sprite_limit, "スプライトを横 1 ラインに 32 枚までにする（実機と同じ）");
        if self.settings.sprite_limit != was {
            self.send(Cmd::SpriteLimit(self.settings.sprite_limit));
        }
        egui::Grid::new("g_input").num_columns(2).spacing([18.0, 9.0]).min_col_width(110.0).show(ui, |ui| {
            ui.label("ウィンドウの画面");
            let current = config::DOT_SCALES.iter().find(|d| d.0 == self.settings.dot_scale).map(|d| d.1).unwrap_or("4:3");
            egui::ComboBox::from_id_salt("c_dot").width(250.0).selected_text(current).show_ui(ui, |ui| {
                for (n, name) in config::DOT_SCALES {
                    ui.selectable_value(&mut self.settings.dot_scale, n, name);
                }
            }).response.on_hover_text(
                "ドットバイドットは、X68000 の 1 ドットをモニタの画素ちょうど 1 個（2 倍なら 2×2 個）で映します。\nくっきりしますが、実機より少し横に広く見えます。横 384・縦 256 ドット以下の画面は、さらに 2 倍にします。\nこのあいだは「なめらかに拡大する」と「絵の幅と高さを実機のモニタに合わせる」は使いません。\nウィンドウに入りきらないときは、4:3 に縮めて映します。",
            );
            ui.end_row();
            ui.label("全画面の画面比率");
            let current = config::ASPECTS.iter().find(|a| a.0 == self.settings.fullscreen_aspect).map(|a| a.1).unwrap_or("4:3");
            egui::ComboBox::from_id_salt("c_aspect").selected_text(current).show_ui(ui, |ui| {
                for (key, name, _) in config::ASPECTS {
                    ui.selectable_value(&mut self.settings.fullscreen_aspect, key.to_string(), name);
                }
            });
            ui.end_row();
            ui.label("FPS 表示");
            let current = config::FPS_POS.iter().find(|d| d.0 == self.settings.fps_pos).map(|d| d.1).unwrap_or("表示しない");
            egui::ComboBox::from_id_salt("c_fps").selected_text(current).show_ui(ui, |ui| {
                for (n, name) in config::FPS_POS {
                    ui.selectable_value(&mut self.settings.fps_pos, n, name);
                }
            }).response.on_hover_text("X68000 が 1 秒に何枚の画面を作っているかを、画面の隅に出します。\n遅れずに動いていれば、多くのゲームで 55〜61 くらいです。\n録画した動画にも入ります。スクリーンショットには入りません。");
            ui.end_row();
            if self.settings.fps_pos != 0 {
                ui.label("FPS の文字の色");
                ui.horizontal(|ui| {
                    let current = config::FPS_COLORS.iter().find(|c| c.0 == self.settings.fps_color).map(|c| c.1).unwrap_or("自由に選んだ色");
                    egui::ComboBox::from_id_salt("c_fps_color").selected_text(current).show_ui(ui, |ui| {
                        for (key, name) in config::FPS_COLORS {
                            ui.selectable_value(&mut self.settings.fps_color, key.to_string(), name);
                        }
                    });
                    let mut c = config::parse_color(&self.settings.fps_color).unwrap_or([255; 3]);
                    if ui.color_edit_button_srgb(&mut c).on_hover_text("押すと、好きな色を選べます").changed() {
                        self.settings.fps_color = config::color_text(c);
                    }
                });
                ui.end_row();
            }
        });

        section(ui, "操作");
        toggle(ui, &mut self.settings.pause_unfocused, "ウィンドウが後ろにあるあいだは一時停止する");
        egui::Grid::new("g_mouse").num_columns(2).spacing([18.0, 9.0]).min_col_width(110.0).show(ui, |ui| {
            ui.label("マウスの速さ");
            if kb_slider(ui, true, egui::Slider::new(&mut self.settings.mouse_speed, 0.2..=3.0).fixed_decimals(1).step_by(0.1)).changed() {
                self.input.mouse_speed.store(self.settings.mouse_speed.to_bits(), Ordering::Relaxed);
            }
            ui.end_row();
        });

        section(ui, "巻き戻し");
        self.rewind_settings(ui);

        // 見出しの右に、撮り方と、録画の始め方・止め方を書く
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("スクリーンショットと録画の保存先").color(ACCENT).size(12.5).strong());
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new("撮影 Ctrl+F12　録画の開始・停止 Ctrl+F11").color(TEXT_DIM).size(12.0))
                    .on_hover_text("Ctrl+F12 でスクリーンショットを撮ります。\nCtrl+F11 で録画を始め、もう一度押すと止めます。\n上の帯の「撮影」からも同じことができます。");
            });
        });
        ui.add_space(1.0);
        let cap = self.capture_dir();
        ui.label(RichText::new(cap.to_string_lossy()).color(TEXT_DIM).size(12.5));
        ui.horizontal(|ui| {
            if ui.small_button("フォルダを選ぶ…").clicked() {
                self.pending = Some(Action::PickCapture);
            }
            if ui.add_enabled(!self.settings.capture_dir.is_empty(), egui::Button::new("既定に戻す").small()).clicked() {
                self.settings.capture_dir.clear();
            }
        });
        ui.add_space(4.0);
        toggle(ui, &mut self.settings.rec_on_start, "起動時に録画を始める").on_hover_text(
            "TwinX68 を起動するたびに、自動で録画を始めます（次の起動から）。\n止めるときは Ctrl+F11 か、上の帯の「● 録画中」を押します。TwinX68 を閉じたときも、そこまでの録画が保存されます。",
        );
    }

    fn toasts(&mut self, ctx: &egui::Context) {
        self.toasts.retain(|(_, t)| t.elapsed() < Duration::from_secs(6));
        if self.toasts.is_empty() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(500));
        // エミュレータの画面の下の端に出す（キーボードを出していても、その上に見える）
        let view = if self.view_rect.is_positive() { self.view_rect } else { ctx.screen_rect() };
        let width = (view.width() - 60.0).max(200.0);
        // 画面に重ねて出している巻き戻しのバーを隠さない
        let up = if self.rew_pos.is_some() { config::REWIND_BAR_H + 6.0 } else { 14.0 };
        egui::Area::new(egui::Id::new("toasts")).pivot(Align2::CENTER_BOTTOM).fixed_pos(egui::pos2(view.center().x, view.bottom() - up)).interactable(false).order(egui::Order::Foreground).show(ctx, |ui| {
            // 幅を決めておかないと、前に出したお知らせの幅で折り返されてしまう
            ui.set_width(width);
            ui.vertical_centered(|ui| {
                for (text, _) in &self.toasts {
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(34, 37, 46, 240))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(70, 76, 92)))
                        .corner_radius(CornerRadius::same(9))
                        .inner_margin(Margin::symmetric(16, 10))
                        .show(ui, |ui| {
                            ui.label(RichText::new(text).size(13.5));
                        });
                }
            });
        });
    }
}

/// スイッチ（オン・オフ）とラベル
fn toggle(ui: &mut egui::Ui, on: &mut bool, label: &str) -> egui::Response {
    ui.horizontal(|ui| {
        let size = egui::vec2(34.0, 19.0);
        let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
        let text = ui.add(egui::Label::new(label).sense(Sense::click()));
        if resp.clicked() || text.clicked() {
            *on = !*on;
            resp.mark_changed();
        }
        if ui.is_rect_visible(rect) {
            let t = ui.ctx().animate_bool_responsive(resp.id, *on);
            let off = if resp.hovered() || text.hovered() { Color32::from_rgb(78, 83, 98) } else { Color32::from_rgb(62, 66, 79) };
            let bg = lerp_color(off, Color32::from_rgb(58, 122, 208), t);
            let enabled = ui.is_enabled();
            let bg = if enabled { bg } else { bg.gamma_multiply(0.5) };
            let r = rect.height() / 2.0;
            ui.painter().rect_filled(rect, r, bg);
            let x = egui::lerp((rect.left() + r)..=(rect.right() - r), t);
            let knob = if enabled { Color32::WHITE } else { Color32::from_gray(150) };
            ui.painter().circle_filled(egui::pos2(x, rect.center().y), r - 3.0, knob);
        }
        resp
    })
    .inner
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

/// 設定画面のタブ 1 つ。押されたら true
fn tab_button(ui: &mut egui::Ui, on: bool, name: &str) -> bool {
    let font = FontId::proportional(14.0);
    let w = ui.painter().layout_no_wrap(name.to_string(), font.clone(), TEXT).size().x;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w + 20.0, 30.0), Sense::click());
    if resp.hovered() && !on {
        ui.painter().rect_filled(rect.shrink2(egui::vec2(1.0, 3.0)), 5.0, Color32::from_rgb(44, 48, 59));
    }
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, name, font, if on || resp.hovered() { TEXT } else { TEXT_DIM });
    if on {
        ui.painter().rect_filled(Rect::from_min_max(egui::pos2(rect.left() + 6.0, rect.bottom() - 2.5), egui::pos2(rect.right() - 6.0, rect.bottom())), 1.0, ACCENT);
    }
    resp.clicked()
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(10.0);
    ui.label(RichText::new(title).color(ACCENT).size(12.5).strong());
    ui.add_space(1.0);
}

/// ランプ（●）と短いラベル
fn led_job(job: &mut LayoutJob, led: Color32, label: &str, _unused: &str) {
    job.append("●", 0.0, TextFormat { font_id: FontId::proportional(10.0), color: led, valign: Align::Center, ..Default::default() });
    job.append(label, 6.0, TextFormat { font_id: FontId::proportional(12.0), color: TEXT_DIM, valign: Align::Center, ..Default::default() });
}

/// ファイルの日時を「月/日 時:分」（PC の現地時刻）で返す
/// クリップボードの文字（無ければ None）
fn clipboard_text() -> Option<String> {
    use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        OpenClipboard(HWND(0)).ok()?;
        let mut out = None;
        if let Ok(h) = GetClipboardData(CF_UNICODETEXT) {
            let h: HANDLE = h;
            let g = HGLOBAL(h.0 as *mut core::ffi::c_void);
            let p = GlobalLock(g) as *const u16;
            if !p.is_null() {
                let max = GlobalSize(g) / 2;
                let mut n = 0;
                while n < max && *p.add(n) != 0 {
                    n += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                let _ = GlobalUnlock(g);
            }
        }
        let _ = CloseClipboard();
        out
    }
}

fn local_time_text(t: std::time::SystemTime) -> String {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let Ok(d) = t.duration_since(std::time::UNIX_EPOCH) else {
        return String::new();
    };
    // 1601 年からの 100 ナノ秒単位
    let ticks = d.as_secs() * 10_000_000 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    unsafe {
        let mut utc: SYSTEMTIME = std::mem::zeroed();
        let mut loc: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToSystemTime(&ft, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut loc) == 0 {
            return String::new();
        }
        format!("{}/{} {:02}:{:02}", loc.wMonth, loc.wDay, loc.wHour, loc.wMinute)
    }
}

/// 幅 `free` を分け合うときの、1 つ分の上限。短いものは縮めず、余りを長いものへ回す。
fn share_width(want: &[f32], free: f32) -> f32 {
    let mut w: Vec<f32> = want.iter().copied().filter(|x| *x > 0.0).collect();
    w.sort_by(f32::total_cmp);
    let mut left = free;
    for (i, x) in w.iter().enumerate() {
        let each = left / (w.len() - i) as f32;
        if *x > each {
            return each;
        }
        left -= x;
    }
    // 全部そのまま入る。名前が 1 つも無いときは、足りないかどうかだけを返す
    if left < 0.0 { left } else { f32::INFINITY }
}

/// ディスクの名前を幅 `max` に収める。似た名前のディスクを見分けられるように、終わりの「（ディスクA）」などは残して途中を省く。
fn shorten_name(name: &str, max: f32, width: impl Fn(&str) -> f32) -> String {
    if width(name) <= max {
        return name.to_string();
    }
    // まず拡張子を省く
    let stem = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 5 => &name[..i],
        _ => name,
    };
    if width(stem) <= max {
        return stem.to_string();
    }
    let tail = if stem.ends_with(')') { stem.rfind('(').map(|i| &stem[i..]).unwrap_or("") } else { "" };
    let head: Vec<char> = stem[..stem.len() - tail.len()].trim_end().chars().collect();
    // 「（システムディスク）」が入らなければ「（システム）」、それも入らなければ省く
    let brief = tail.replace("ディスク", "");
    let brief = if brief.chars().count() > 2 { brief.as_str() } else { "" };
    for (tail, least) in [(tail, 3), (brief, 3), (brief, 1), ("", 1)] {
        for n in (least..=head.len()).rev() {
            let s = format!("{}…{}", head[..n].iter().collect::<String>().trim_end(), tail);
            if width(&s) <= max {
                return s;
            }
        }
    }
    "…".to_string()
}

fn ellipsis(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", head)
    }
}

impl eframe::App for App {
    /// ソフトウェアキーボードのウィンドウの、写真の外側を透明にする（本体と設定のウィンドウは全面を塗っている）
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.check_saved();
        // エミュレータ側の状態を受け取る
        {
            let mut st = match self.shared.status.lock() {
                Ok(s) => s,
                Err(e) => e.into_inner(),
            };
            let notices = std::mem::take(&mut st.notices);
            let applied = st.applied.take();
            self.status = st.clone();
            drop(st);
            for n in notices {
                self.toast(n);
            }
            // ステートに合わせて本体が切り替わったら、設定にも写す
            if let Some(a) = applied {
                for s in [&mut self.settings, &mut self.edit] {
                    s.model = a.model.clone();
                    s.ram_mb = a.ram_mb;
                    s.cpu_mhz = a.cpu_mhz;
                    s.midi = a.midi;
                    s.fpu = a.fpu;
                    s.scsi = a.scsi;
                }
                self.save_settings();
            }
            // 入っているディスクを覚えておく（次の起動で入れ直す）
            if self.status.ready && self.status.error.is_none() {
                let cur: Vec<String> = self.status.fd.iter().map(|f| f.path.as_ref().map(|p| p.to_string_lossy().to_string()).unwrap_or_default()).collect();
                if cur != self.settings.fd {
                    self.settings.fd = cur.clone();
                    self.edit.fd = cur;
                    self.save_settings();
                }
                // MO と CD-ROM も同じ（ドライブが無い構成のときは、前の値を残しておく）
                if self.status.mo_id.is_some() {
                    let mo = self.status.mo.clone().unwrap_or_default();
                    if mo != self.settings.mo {
                        self.settings.mo = mo.clone();
                        self.edit.mo = mo;
                        self.save_settings();
                    }
                }
                if self.status.cd_present {
                    let cd = self.status.cd.clone().unwrap_or_default();
                    if cd != self.settings.cd {
                        self.settings.cd = cd.clone();
                        self.edit.cd = cd;
                        self.save_settings();
                    }
                }
            }
        }

        self.ui_pool_swap();
        self.fit_dot(ctx);
        if self.script.as_mut().map(|s| std::mem::take(&mut s.open_settings)).unwrap_or(false) {
            self.open_settings();
        }
        if self.script.as_mut().map(|s| std::mem::take(&mut s.fake_full)).unwrap_or(false) {
            self.fullscreen = true;
        }
        if let Some((w, h)) = self.script.as_mut().and_then(|s| s.resize.take()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(w, h)));
        }
        if let Some((_, x, y)) = self.script.as_mut().and_then(|s| s.win_move.take_if(|m| m.0 == 0)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
        }
        if self.script.as_mut().map(|s| std::mem::take(&mut s.pos_dump)).unwrap_or(false) {
            let o = ctx.input(|i| i.viewport().outer_rect);
            let i = ctx.input(|i| i.viewport().inner_rect);
            eprintln!("POS カーソル={} 消した回数={} 本体={:?} 内側={:?} 設定={:?} 付けている={} キーボード={:?}", self.cursor_shown, self.cursor_hides, o.map(|o| (o.min.x, o.min.y, o.width(), o.height())), i.map(|i| (i.min.x, i.max.y)), self.settings_now.map(|p| (p.x, p.y)), self.settings_docked, self.kbd_now.map(|p| (p.x, p.y)));
        }

        // ショートカット
        let (f11, f12, shift, focused) = ctx.input(|i| (i.key_pressed(egui::Key::F11), i.key_pressed(egui::Key::F12), i.modifiers.shift, i.focused));
        let (ctrl, alt) = ctx.input(|i| (i.modifiers.ctrl, i.modifiers.alt));
        // 設定画面が本体のウィンドウの中に出ているあいだだけ、本体の操作を止める
        let modal = self.show_settings && !self.settings_detached;
        if ctrl && (f11 || f12) {
            // Ctrl+F11 で録画の開始・停止、Ctrl+F12 でスクリーンショット
            if self.status.error.is_none() {
                if f11 {
                    self.toggle_record();
                } else {
                    self.screenshot();
                }
            }
        } else if alt && (f11 || f12) {
            // Alt+F11 で一時停止、Alt+F12 で早送り
            if f11 {
                self.toggle_pause();
            } else {
                self.toggle_fast();
            }
        } else if shift && (f11 || f12) {
            // Shift+F11 でステートを保存、Shift+F12 で読み込み
            if !modal && self.status.error.is_none() {
                let slot = self.settings.state_slot;
                if f11 {
                    self.state_save_slot(slot);
                } else {
                    self.state_load_slot(slot);
                }
            }
        } else {
            if f12 && self.status.error.is_none() {
                let on = !self.captured;
                self.set_capture(ctx, on);
            }
        }
        // Alt+Enter で全画面の切り替え
        if alt && !ctrl && ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::Enter, pressed: true, repeat: false, .. }))) {
            let on = !self.fullscreen;
            self.set_fullscreen(ctx, on);
        }
        if (!focused || modal || self.status.error.is_some()) && self.captured {
            self.set_capture(ctx, false);
        }

        // 一時停止と速さを、変わったときだけ伝える
        let pause = self.paused || (self.settings.pause_unfocused && !focused && !self.settings_focused && !self.kbd_focused);
        if pause != self.sent_pause {
            self.sent_pause = pause;
            self.send(Cmd::Pause(pause));
        }

        self.poll_gamepads();
        self.rewind_control(ctx, (focused || self.kbd_focused) && !modal && !self.settings_focused);

        // 録画に入れる FPS の場所と色
        if (self.settings.fps_pos, &self.settings.fps_color) != (self.sent_fps.0, &self.sent_fps.1) {
            self.sent_fps = (self.settings.fps_pos, self.settings.fps_color.clone());
            self.send(Cmd::Fps(self.settings.fps_pos, self.settings.fps_color.clone()));
        }

        // 速さ。パッドの早送りのボタンは、押しているあいだだけ効く（Alt+F12 の早送りより優先する）
        let held = joy::held_fast(self.pad_emu).filter(|_| !modal);
        let rate = held.unwrap_or(if self.fast { self.settings.fast_rate } else { 1.0 });
        if rate != self.sent_rate {
            self.sent_rate = rate;
            self.send(Cmd::Rate(rate));
        }

        // キー入力をエミュレータへ渡すかどうか
        // （動作確認の操作を再生しているあいだは、実キーボードの入力を渡さない）
        let kbd_on = (focused || self.kbd_focused) && !modal && !self.settings_focused && self.status.error.is_none() && self.script.is_none() && self.rew_pos.is_none();
        self.input.kbd_on.store(kbd_on, Ordering::Relaxed);
        if self.kbd_was_on && !kbd_on {
            self.send(Cmd::ReleaseKeys);
            // 本体側で全部のキーを離すので、ソフトウェアキーボードの押したままの表示も消す
            self.kbd_down = None;
            self.kbd_held = 0;
            self.kbd_oneshot = 0;
        }
        self.kbd_was_on = kbd_on;

        self.handle_drops(ctx);

        // 全画面のときは、マウスを上の端へ持っていったときだけバーを出す
        let show_bar = if self.fullscreen {
            // 全画面に切り替えた直後は、egui の持つ位置が前のウィンドウでの位置のままなので、本物の位置も見る
            let real = os_cursor().is_none_or(|c| !c.over || c.y / ctx.pixels_per_point() < 44.0);
            !self.captured && (real && ctx.input(|i| i.pointer.hover_pos().map(|p| p.y < 44.0).unwrap_or(false)) || ctx.memory(|m| m.any_popup_open()))
        } else {
            true
        };
        if show_bar {
            self.top_bar(ctx);
        }
        // 設定は右側のパネルなので、画面（残り全部を使う）より先に置く
        self.settings_window(ctx);
        // キーボードは画面の下のパネルなので、画面より先に置く
        self.softkbd_window(ctx);
        self.rewind_bar(ctx);
        self.screen(ctx);
        self.toasts(ctx);

        // 全画面のときはマウスカーソルを消す。マウスで操作するものが出ているあいだだけ見せる
        // 巻き戻しはボタンやキーでもするので、マウスを動かしたあとの少しのあいだだけ見せる（シークバーを動かせるように）
        let held = ctx.input(|i| i.pointer.any_down());
        let seek = self.rew_mouse.update(self.fullscreen && self.rew_pos.is_some(), cursor_screen_pos(ctx).filter(|_| os_cursor().is_none_or(|c| c.over)), held, Instant::now());
        let operable = show_bar || self.show_settings || seek || self.status.error.is_some();
        self.cursor_shown = show_cursor(self.fullscreen, operable);
        if !self.cursor_shown || self.captured {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }
        self.sync_os_cursor(!self.cursor_shown);

        // ボタンなどにキーボードのフォーカスを残さない（キーはエミュレータのもの。設定の中を操作しているあいだは残す）
        if !modal && !self.settings_focused {
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }

        if let Some(a) = self.pending.take() {
            self.run_action(a);
        }

        // 設定のうち、すぐ反映する項目が変わっていたら保存する
        if !self.show_settings && (self.edit.volume != self.settings.volume
            || self.edit.fm_volume != self.settings.fm_volume
            || self.edit.adpcm_volume != self.settings.adpcm_volume
            || self.edit.cd_volume != self.settings.cd_volume
            || self.edit.midi_volume != self.settings.midi_volume
            || self.edit.smooth != self.settings.smooth
            || self.edit.sprite_limit != self.settings.sprite_limit
            || self.edit.adpcm_double != self.settings.adpcm_double
            || self.edit.fd_real_speed != self.settings.fd_real_speed
            || self.edit.auto_compat != self.settings.auto_compat
            || self.edit.virus_check != self.settings.virus_check
            || self.edit.virus_clean != self.settings.virus_clean
            || self.edit.audio_hq != self.settings.audio_hq
            || self.edit.fullscreen_aspect != self.settings.fullscreen_aspect
            || self.edit.dot_scale != self.settings.dot_scale
            || self.edit.fps_pos != self.settings.fps_pos
            || self.edit.fps_color != self.settings.fps_color
            || self.edit.real_size != self.settings.real_size
            || self.edit.shot_fit != self.settings.shot_fit
            || self.edit.rec_midi != self.settings.rec_midi
            || self.edit.rec_on_start != self.settings.rec_on_start
            || self.edit.fast_rate != self.settings.fast_rate
            || self.edit.pause_unfocused != self.settings.pause_unfocused
            || self.edit.rewind != self.settings.rewind
            || self.edit.rewind_key != self.settings.rewind_key
            || self.edit.resume_key != self.settings.resume_key
            || self.edit.joy_keys != self.settings.joy_keys
            || self.edit.joy != self.settings.joy
            || self.edit.rapid_frames != self.settings.rapid_frames
            || self.edit.mouse_speed != self.settings.mouse_speed
            || self.edit.capture_dir != self.settings.capture_dir)
        {
            self.edit.capture_dir = self.settings.capture_dir.clone();
            self.edit.volume = self.settings.volume;
            self.edit.fm_volume = self.settings.fm_volume;
            self.edit.adpcm_volume = self.settings.adpcm_volume;
            self.edit.cd_volume = self.settings.cd_volume;
            self.edit.midi_volume = self.settings.midi_volume;
            self.edit.smooth = self.settings.smooth;
            self.edit.sprite_limit = self.settings.sprite_limit;
            self.edit.adpcm_double = self.settings.adpcm_double;
            self.edit.fd_real_speed = self.settings.fd_real_speed;
            self.edit.auto_compat = self.settings.auto_compat;
            self.edit.virus_check = self.settings.virus_check;
            self.edit.virus_clean = self.settings.virus_clean;
            self.edit.audio_hq = self.settings.audio_hq;
            self.edit.fullscreen_aspect = self.settings.fullscreen_aspect.clone();
            self.edit.dot_scale = self.settings.dot_scale;
            self.edit.fps_pos = self.settings.fps_pos;
            self.edit.fps_color = self.settings.fps_color.clone();
            self.edit.real_size = self.settings.real_size;
            self.edit.shot_fit = self.settings.shot_fit;
            self.edit.rec_midi = self.settings.rec_midi.clone();
            self.edit.rec_on_start = self.settings.rec_on_start;
            self.edit.fast_rate = self.settings.fast_rate;
            self.edit.pause_unfocused = self.settings.pause_unfocused;
            self.edit.rewind = self.settings.rewind;
            self.edit.rewind_key = self.settings.rewind_key;
            self.edit.resume_key = self.settings.resume_key;
            self.edit.joy_keys = self.settings.joy_keys;
            self.edit.joy = self.settings.joy.clone();
            self.edit.rapid_frames = self.settings.rapid_frames;
            self.edit.mouse_speed = self.settings.mouse_speed;
            self.save_settings();
        }

        // エミュレータが止まっているときも、ときどき描き直す
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let Some(sc) = self.script.as_mut() else {
            return;
        };
        // 確認用のウィンドウはフォーカスを取らずに開くので、キー操作を試せるように、フォーカスがあることにする
        raw.focused = true;
        if let Some(pos) = sc.release.take() {
            raw.events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() });
        }
        for ev in &raw.events {
            if let egui::Event::Screenshot { image, .. } = ev {
                if let Some(path) = sc.shots.pop_front() {
                    save_rgba(&path, image.width() as u32, image.height() as u32, image.as_raw());
                }
            }
        }
        let t = sc.start.elapsed().as_millis() as u64;
        while sc.steps.front().map(|(at, _)| *at <= t).unwrap_or(false) {
            let (_, step) = sc.steps.pop_front().unwrap();
            match step {
                UiStep::Click(x, y) => {
                    let pos = egui::pos2(x, y);
                    raw.events.push(egui::Event::PointerMoved(pos));
                    raw.events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() });
                    sc.release = Some(pos);
                    break;
                }
                UiStep::Move(x, y) => raw.events.push(egui::Event::PointerMoved(egui::pos2(x, y))),
                UiStep::Press(x, y) | UiStep::Release(x, y) => {
                    let pos = egui::pos2(x, y);
                    let pressed = matches!(step, UiStep::Press(..));
                    raw.events.push(egui::Event::PointerMoved(pos));
                    raw.events.push(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() });
                    break;
                }
                UiStep::Scroll(dy) => raw.events.push(egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, dy), modifiers: Default::default() }),
                UiStep::Settings => sc.open_settings = true,
                UiStep::SoftKbd => sc.toggle_kbd = true,
                UiStep::KbdEv(k, x, y) => sc.kbd_ev.push_back((k, x, y)),
                UiStep::Shot(path) => {
                    sc.shots.push_back(path);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
                }
                UiStep::FakeFull => sc.fake_full = true,
                UiStep::SettingsScroll(y) => sc.settings_scroll = Some(y),
                UiStep::SettingsTab(n) => {
                    self.settings_tab = n % 10;
                    self.joy_tab = (n / 10).min(1);
                }
                UiStep::Size(w, h) => sc.resize = Some((w, h)),
                UiStep::WinPos(x, y) => sc.win_move = Some((0, x, y)),
                UiStep::SetPos(x, y) => sc.win_move = Some((1, x, y)),
                UiStep::PosDump => sc.pos_dump = true,
                UiStep::Reset => {
                    let _ = self.tx.send(Cmd::Reset);
                }
                UiStep::Restart => {
                    let _ = self.tx.send(Cmd::Restart(Box::new(self.settings.clone())));
                }
                UiStep::Type(text) => {
                    let _ = self.tx.send(Cmd::TypeText(text));
                }
                UiStep::XKey(c) => {
                    let _ = self.tx.send(Cmd::KeyPulse(c));
                }
                UiStep::JKey(b, down) => {
                    let _ = self.tx.send(Cmd::JoyKey(b, false, down));
                }
                UiStep::Fd(d, path) => {
                    let _ = self.tx.send(Cmd::InsertFd(d, path));
                }
                UiStep::RewKey(down) => self.input.rewind_down.store(down, Ordering::Relaxed),
                UiStep::ResumeKey => {
                    self.input.resume_hits.fetch_add(1, Ordering::Relaxed);
                }
                UiStep::Pad(b, d) => sc.pad = Some((b, d)),
                UiStep::MBtn(down) => {
                    let _ = self.tx.send(Cmd::MouseButtons(down, false));
                }
                UiStep::Drop(x, paths) => {
                    sc.drop_x = Some(x);
                    sc.hover.clear();
                    for p in paths {
                        raw.dropped_files.push(egui::DroppedFile { path: Some(p), ..Default::default() });
                    }
                }
                UiStep::Hover(x, paths) => {
                    sc.drop_x = Some(x);
                    sc.hover = paths;
                }
                UiStep::Key(key, modifiers) => {
                    raw.modifiers = modifiers;
                    raw.events.push(egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers });
                    raw.events.push(egui::Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers });
                    break;
                }
            }
        }
        for p in &sc.hover {
            raw.hovered_files.push(egui::HoveredFile { path: Some(p.clone()), ..Default::default() });
        }
        if !sc.steps.is_empty() || sc.release.is_some() {
            ctx.request_repaint();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.input.kbd_on.store(false, Ordering::Relaxed);
        self.input.mouse_on.store(false, Ordering::Relaxed);
        self.send(Cmd::Quit);
        if let Some(h) = self.emu_thread.take() {
            let _ = h.join();
        }
        self.save_settings();
        // ふだんは一瞬で終わる。ドライブが詰まっていたら、あきらめて閉じる（元の設定は残る）
        self.saver.finish(Duration::from_secs(5));
    }
}

/// 本物のマウスカーソルの様子。over＝自分のウィンドウの中にある、y＝その中での縦の位置（ピクセル）、showing＝見えている
struct OsCursor {
    over: bool,
    y: f32,
    showing: bool,
}

fn os_cursor() -> Option<OsCursor> {
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let mut i: CURSORINFO = std::mem::zeroed();
        i.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut i) == 0 {
            return None;
        }
        let w = WindowFromPoint(i.ptScreenPos);
        let mut p = i.ptScreenPos;
        let over = !w.is_null() && GetWindowThreadProcessId(w, std::ptr::null_mut()) == GetCurrentThreadId() && ScreenToClient(w, &mut p) != 0;
        Some(OsCursor { over, y: p.y as f32, showing: i.flags & CURSOR_SHOWING != 0 })
    }
}

/// 自分で消した回数を、次にいくつにするか。消したいのに自分のウィンドウの上で見えていれば 1 つ増やし、消さなくてよければ 0 に戻す
fn cursor_step(hide: bool, over: bool, showing: bool, now: u32) -> u32 {
    if !hide || !over {
        0
    } else if showing && now < 8 {
        now + 1
    } else {
        now
    }
}

/// 巻き戻し中に、マウスが使われているかを見る。動かすか押すかしてから SHOW のあいだは使われているとみなす
#[derive(Default)]
struct MouseWatch {
    /// 最後に動いたと見なした位置
    at: Option<egui::Pos2>,
    /// 最後に使われた時刻
    used: Option<Instant>,
}

impl MouseWatch {
    const SHOW: Duration = Duration::from_secs(2);
    /// これより小さい動きは、机の揺れなどとして数えない
    const STEP: f32 = 4.0;

    /// `on` は全画面の巻き戻し中か。始まったときの位置から動くまでは、使われていないとみなす
    fn update(&mut self, on: bool, pos: Option<egui::Pos2>, held: bool, now: Instant) -> bool {
        if !on {
            *self = Self::default();
            return false;
        }
        if let Some(p) = pos {
            let a = *self.at.get_or_insert(p);
            if a.distance(p) >= Self::STEP {
                self.at = Some(p);
                self.used = Some(now);
            }
        }
        if held {
            self.used = Some(now);
        }
        self.used.is_some_and(|t| now.saturating_duration_since(t) < Self::SHOW)
    }
}

/// マウスカーソルを見せるか。全画面のときは、マウスで操作するものが出ているあいだだけ見せる
fn show_cursor(fullscreen: bool, operable: bool) -> bool {
    !fullscreen || operable
}

#[cfg(test)]
mod chip_tests {
    use super::{cursor_step, share_width, shorten_name, show_cursor, MouseWatch};
    use std::time::{Duration, Instant};

    #[test]
    fn cursor_hides_only_in_fullscreen() {
        assert!(show_cursor(false, false) && show_cursor(false, true) && show_cursor(true, true));
        assert!(!show_cursor(true, false));
    }

    #[test]
    fn cursor_appears_in_rewind_only_when_the_mouse_is_used() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let at = |x: f32| Some(eframe::egui::pos2(x, 500.0));
        let mut w = MouseWatch::default();
        assert!(!w.update(true, at(100.0), false, t)); // ボタンで巻き戻しただけ
        assert!(!w.update(true, at(103.0), false, ms(10))); // わずかな揺れ
        assert!(!w.update(true, at(100.0), false, ms(20)));
        assert!(w.update(true, at(104.0), false, ms(30))); // 動かした
        assert!(w.update(true, at(104.0), false, ms(2029)));
        assert!(!w.update(true, at(104.0), false, ms(2030))); // 止めて 2 秒
        assert!(w.update(true, at(104.0), true, ms(3000))); // 押しているあいだは出したまま
        assert!(w.update(true, at(104.0), true, ms(9000)));
        assert!(!w.update(false, at(104.0), false, ms(9001))); // 再開したらすぐ消す
        assert!(!w.update(true, at(300.0), false, ms(9002))); // ゲーム中に動かした分は数えない
        assert!(!w.update(true, None, false, ms(9003))); // 位置が分からない
    }

    #[test]
    fn os_cursor_is_hidden_until_it_really_disappears() {
        assert_eq!(cursor_step(true, true, true, 0), 1); // 見えていれば消す
        assert_eq!(cursor_step(true, true, true, 1), 2); // まだ見えていれば、もう一度
        assert_eq!(cursor_step(true, true, false, 2), 2); // 消えたらそのまま
        assert_eq!(cursor_step(true, true, true, 8), 8); // 消えなくても際限なく呼ばない
        assert_eq!(cursor_step(true, false, true, 2), 0); // ほかのウィンドウの上では戻す
        assert_eq!(cursor_step(false, true, false, 3), 0); // 見せるときは全部戻す
        assert_eq!(cursor_step(false, true, true, 0), 0);
    }

    #[test]
    fn names_keep_the_disk_label() {
        let w = |s: &str| s.chars().count() as f32;
        let a = "New 3D ゴルフシミュレーション (システムディスク).dim";
        assert_eq!(shorten_name(a, 99.0, w), a);
        assert_eq!(shorten_name(a, 18.0, w), "New 3D…(システムディスク)");
        assert_eq!(shorten_name(a, 13.0, w), "New 3D…(システム)");
        assert_eq!(shorten_name("New 3D ゴルフ (コースディスク1).dim", 10.0, w), "New…(コース1)");
        assert_eq!(shorten_name(a, 6.0, w), "New 3…");
        assert_eq!(shorten_name("イース (ディスクA).dim", 12.0, w), "イース (ディスクA)");
        assert_eq!(shorten_name("a.dim", 0.0, w), "…");
    }

    #[test]
    fn short_names_give_their_room_to_long_ones() {
        assert_eq!(share_width(&[50.0, 300.0, 0.0], 250.0), 200.0);
        assert_eq!(share_width(&[300.0, 300.0], 200.0), 100.0);
        assert!(share_width(&[50.0, 60.0], 250.0).is_infinite());
        assert!(share_width(&[0.0, 0.0], 5.0).is_infinite());
        assert!(share_width(&[0.0, 0.0], -5.0) < 0.0);
    }
}
