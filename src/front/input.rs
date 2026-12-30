//! キーボードとマウスの入力。
//!
//! Windows の Raw Input を、専用スレッドの見えないウィンドウで受ける。
//! キーは「位置」（スキャンコード）で X68000 のキーへ対応させる。

use super::emu::Cmd;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;

pub struct InputShared {
    /// キー入力をエミュレータへ渡すか（ウィンドウが前面で、設定画面が出ていないとき）
    pub kbd_on: AtomicBool,
    /// マウスを取り込んでいるか
    pub mouse_on: AtomicBool,
    /// マウスの速さ（f32 のビット列）
    pub mouse_speed: AtomicU32,
    /// キーボードをジョイスティック 1 として使う
    pub joy_keys: AtomicBool,
    /// 巻き戻し・再開のキーを受け付けるか（設定画面が出ていても働かせないため、kbd_on とは別）
    pub hot_on: AtomicBool,
    /// 巻き戻し・再開に割り当てたキー（[`key_id`]。0 は無し）
    pub rewind_key: AtomicU32,
    pub resume_key: AtomicU32,
    /// 巻き戻しのキーを押しているか、再開のキーを押した回数
    pub rewind_down: AtomicBool,
    pub resume_hits: AtomicU32,
    /// 割り当てるキーを待っているか、そのとき押されたキー（0 はまだ）
    pub capture: AtomicBool,
    pub captured: AtomicU32,
}

/// キーの番号。スキャンコードに、E0・E1 の印を足したもの
pub fn key_id(sc: u16, e0: bool, e1: bool) -> u16 {
    (sc & 0xFF) | (e0 as u16) << 8 | (e1 as u16) << 9
}

/// 設定に出すキーの名前
#[cfg(windows)]
pub fn key_name(id: u16) -> String {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyNameTextW;
    // Pause と NumLock は、名前を引くときの番号が Raw Input のものと違う
    let (sc, ext) = match id {
        0x21D => (0x45, 0),
        0x45 => (0x45, 1),
        _ => (id as i32 & 0xFF, (id as i32 >> 8) & 1),
    };
    let mut buf = [0u16; 64];
    let n = unsafe { GetKeyNameTextW(sc << 16 | ext << 24, buf.as_mut_ptr(), buf.len() as i32) };
    if n > 0 {
        String::from_utf16_lossy(&buf[..n as usize])
    } else {
        format!("キー {:03X}", id)
    }
}
#[cfg(not(windows))]
pub fn key_name(id: u16) -> String {
    format!("キー {:03X}", id)
}

/// 巻き戻し・再開のキーと、割り当て待ちの処理。使ったキーなら true（本体へは渡さない）。
/// `resume` は再開のキーを押しているか（押しっぱなしの繰り返しを数えないため）。
pub fn hot_key(sh: &InputShared, resume: &mut bool, id: u32, down: bool) -> bool {
    if sh.capture.load(Ordering::Relaxed) {
        if down && can_assign(id as u16) {
            sh.captured.store(id, Ordering::Relaxed);
            sh.capture.store(false, Ordering::Relaxed);
        }
        return true;
    }
    let hot = sh.hot_on.load(Ordering::Relaxed);
    if id == sh.rewind_key.load(Ordering::Relaxed) {
        // 離したことは、いつでも受け取る（押しっぱなしのまま残さない）
        sh.rewind_down.store(down && hot, Ordering::Relaxed);
        return true;
    }
    if id == sh.resume_key.load(Ordering::Relaxed) {
        if down && hot && !*resume {
            sh.resume_hits.fetch_add(1, Ordering::Relaxed);
        }
        *resume = down;
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewind_keys() {
        let sh = InputShared::new();
        let mut r = false;
        // 割り当てなし（0）のときは、どのキーも横取りしない
        sh.hot_on.store(true, Ordering::Relaxed);
        assert!(!hot_key(&sh, &mut r, 0x46, true));
        // 割り当て待ち。F11 は選べない
        sh.capture.store(true, Ordering::Relaxed);
        assert!(hot_key(&sh, &mut r, 0x57, true));
        assert_eq!(sh.captured.load(Ordering::Relaxed), 0);
        assert!(hot_key(&sh, &mut r, 0x149, true));
        assert_eq!(sh.captured.load(Ordering::Relaxed), 0x149);
        assert!(!sh.capture.load(Ordering::Relaxed));
        sh.rewind_key.store(0x149, Ordering::Relaxed);
        sh.resume_key.store(0x151, Ordering::Relaxed);
        assert!(hot_key(&sh, &mut r, 0x149, true));
        assert!(sh.rewind_down.load(Ordering::Relaxed));
        // ウィンドウが後ろに回っても、離したことは届く
        sh.hot_on.store(false, Ordering::Relaxed);
        assert!(hot_key(&sh, &mut r, 0x149, false));
        assert!(!sh.rewind_down.load(Ordering::Relaxed));
        sh.hot_on.store(true, Ordering::Relaxed);
        // 押しっぱなしの繰り返しは 1 回と数える
        for d in [true, true, true, false, true] {
            assert!(hot_key(&sh, &mut r, 0x151, d));
        }
        assert_eq!(sh.resume_hits.load(Ordering::Relaxed), 2);
        assert!(!hot_key(&sh, &mut r, 0x1C, true));
    }
}

/// F11・F12（エミュレータの操作）と Windows キーは割り当てられない
pub fn can_assign(id: u16) -> bool {
    !matches!(id, 0 | 0x57 | 0x58 | 0x15B | 0x15C)
}

/// キーボードをジョイスティックにするときの割り当て。（押したボタンのビット、連射かどうか）を返す。
/// 方向キーが方向、Z が A ボタン、X が B ボタン、A が A の連射、S が B の連射。
pub fn joy_key(sc: u16, e0: bool) -> Option<(u8, bool)> {
    Some(match (sc, e0) {
        (0x48, true) => (0x01, false),  // ↑
        (0x50, true) => (0x02, false),  // ↓
        (0x4B, true) => (0x04, false),  // ←
        (0x4D, true) => (0x08, false),  // →
        (0x2C, false) => (0x20, false), // Z
        (0x2D, false) => (0x40, false), // X
        (0x1E, false) => (0x20, true),  // A
        (0x1F, false) => (0x40, true),  // S
        _ => return None,
    })
}

impl InputShared {
    pub fn new() -> Arc<InputShared> {
        Arc::new(InputShared {
            kbd_on: AtomicBool::new(false),
            mouse_on: AtomicBool::new(false),
            mouse_speed: AtomicU32::new(1.0f32.to_bits()),
            joy_keys: AtomicBool::new(false),
            hot_on: AtomicBool::new(false),
            rewind_key: AtomicU32::new(0),
            resume_key: AtomicU32::new(0),
            rewind_down: AtomicBool::new(false),
            resume_hits: AtomicU32::new(0),
            capture: AtomicBool::new(false),
            captured: AtomicU32::new(0),
        })
    }
}

/// PC のスキャンコード（セット 1）から X68000 のキーコードへ
pub fn map_key(sc: u16, e0: bool) -> Option<u8> {
    if e0 {
        return Some(match sc {
            0x1C => 0x4E, // テンキーの Enter
            0x1D => 0x72, // 右 Ctrl → OPT.1
            0x35 => 0x40, // テンキーの /
            // PrintScreen（0x37）は COPY にしない（下の VK_SNAPSHOT と同じ理由）
            0x38 => 0x59, // 右 Alt → XF5
            0x46 => 0x61, // Ctrl+Pause → BREAK
            0x47 => 0x36, // Home → HOME
            0x48 => 0x3C, // ↑
            0x49 => 0x39, // PageUp → ROLL DOWN
            0x4B => 0x3B, // ←
            0x4D => 0x3D, // →
            0x4F => 0x3A, // End → UNDO
            0x50 => 0x3E, // ↓
            0x51 => 0x38, // PageDown → ROLL UP
            0x52 => 0x5E, // Insert → INS
            0x53 => 0x37, // Delete → DEL
            0x5D => 0x73, // アプリケーションキー → OPT.2
            _ => return None,
        });
    }
    Some(match sc {
        0x01 => 0x01,          // ESC
        0x02..=0x0B => sc as u8, // 1〜0
        0x0C => 0x0C,          // -
        0x0D => 0x0D,          // ^
        0x7D => 0x0E,          // ¥
        0x0E => 0x0F,          // BS
        0x0F => 0x10,          // TAB
        0x10..=0x19 => sc as u8 + 1, // Q〜P
        0x1A => 0x1B,          // @
        0x1B => 0x1C,          // [
        0x1C => 0x1D,          // Enter
        0x1D => 0x71,          // 左 Ctrl → CTRL
        0x1E..=0x26 => sc as u8, // A〜L
        0x27 => 0x27,          // ;
        0x28 => 0x28,          // :
        0x29 => 0x60,          // 半角/全角 → 全角
        0x2A | 0x36 => 0x70,   // Shift
        0x2B => 0x29,          // ]
        0x2C..=0x32 => sc as u8 - 2, // Z〜M
        0x33 => 0x31,          // ,
        0x34 => 0x32,          // .
        0x35 => 0x33,          // /
        0x73 => 0x34,          // ろ（_）
        0x39 => 0x35,          // スペース
        0x37 => 0x41,          // テンキーの *
        0x38 => 0x55,          // 左 Alt → XF1
        0x7B => 0x56,          // 無変換 → XF2
        0x79 => 0x57,          // 変換 → XF3
        0x70 => 0x58,          // カタカナひらがな → XF4
        0x3A => 0x5D,          // CapsLock → CAPS
        0x3B..=0x44 => sc as u8 - 0x3B + 0x63, // F1〜F10
        0x45 => 0x3F,          // NumLock → CLR
        0x46 => 0x54,          // ScrollLock → HELP
        0x47 => 0x43,          // テンキー 7
        0x48 => 0x44,
        0x49 => 0x45,
        0x4A => 0x42,          // テンキーの -
        0x4B => 0x47,
        0x4C => 0x48,
        0x4D => 0x49,
        0x4E => 0x46,          // テンキーの +
        0x4F => 0x4B,
        0x50 => 0x4C,
        0x51 => 0x4D,
        0x52 => 0x4F,          // テンキー 0
        0x53 => 0x51,          // テンキーの .
        _ => return None,
    })
}

#[cfg(windows)]
pub fn spawn(shared: Arc<InputShared>, tx: Sender<Cmd>) {
    std::thread::Builder::new()
        .name("raw-input".into())
        .spawn(move || unsafe { win::run(shared, tx) })
        .ok();
}

#[cfg(not(windows))]
pub fn spawn(_shared: Arc<InputShared>, _tx: Sender<Cmd>) {}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEKEYBOARD,
        RIM_TYPEMOUSE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW, HWND_MESSAGE, MSG, WM_INPUT, WNDCLASSW,
    };

    const VK_PAUSE: u16 = 0x13;
    const VK_SNAPSHOT: u16 = 0x2C;
    const VK_NUMLOCK: u16 = 0x90;

    struct State {
        shared: Arc<InputShared>,
        tx: Sender<Cmd>,
        fx: f32,
        fy: f32,
        left: bool,
        right: bool,
        /// 再開のキーを押しているか（押しっぱなしの繰り返しを数えないため）
        resume: bool,
        /// Alt を押しているか。Alt+Enter（全画面の切り替え）の Enter を本体へ渡さないため
        alt: bool,
        eat_enter: bool,
    }

    pub unsafe fn run(shared: Arc<InputShared>, tx: Sender<Cmd>) {
        let class: Vec<u16> = "TwinX68RawInput\0".encode_utf16().collect();
        let hinst = GetModuleHandleW(null());
        let mut wc: WNDCLASSW = zeroed();
        wc.lpfnWndProc = Some(DefWindowProcW);
        wc.hInstance = hinst;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), hinst, null());
        if hwnd.is_null() {
            return;
        }
        let devs = [
            RAWINPUTDEVICE { usUsagePage: 1, usUsage: 6, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd },
            RAWINPUTDEVICE { usUsagePage: 1, usUsage: 2, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd },
        ];
        if RegisterRawInputDevices(devs.as_ptr(), 2, size_of::<RAWINPUTDEVICE>() as u32) == 0 {
            return;
        }
        let mut st = State { shared, tx, fx: 0.0, fy: 0.0, left: false, right: false, resume: false, alt: false, eat_enter: false };
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.message == WM_INPUT {
                if !handle(&mut st, msg.lParam as HRAWINPUT) {
                    break;
                }
            }
            DispatchMessageW(&msg);
        }
    }

    /// 送り先がなくなったら false
    unsafe fn handle(st: &mut State, h: HRAWINPUT) -> bool {
        let mut ri: RAWINPUT = zeroed();
        let mut size = size_of::<RAWINPUT>() as u32;
        let n = GetRawInputData(h, RID_INPUT, &mut ri as *mut RAWINPUT as *mut c_void, &mut size, size_of::<RAWINPUTHEADER>() as u32);
        if n == u32::MAX || n == 0 {
            return true;
        }
        if ri.header.dwType == RIM_TYPEKEYBOARD {
            let k = ri.data.keyboard;
            let flags = k.Flags as u16;
            let down = flags & 1 == 0;
            let e0 = flags & 2 != 0;
            let e1 = flags & 4 != 0;
            let vk = k.VKey;
            let sc = k.MakeCode;
            if vk == 0xFF {
                // 見せかけのキー（PrintScreen に付く Shift など）
                return true;
            }
            // Alt+Enter は全画面の切り替え。Alt を先に離しても、Enter を離したことまで本体へ渡さない
            if sc == 0x38 && !e1 {
                st.alt = down;
            }
            if sc == 0x1C && !e1 && !st.shared.capture.load(Ordering::Relaxed) && (st.eat_enter || (down && st.alt)) {
                st.eat_enter = down;
                return true;
            }
            // 切り替え系のキー（押した・離したが正しく来ない）は、割り当てには使えない
            if !(0xF0..=0xF6).contains(&vk) {
                let id = key_id(sc, e0, e1) as u32;
                if hot_key(&st.shared, &mut st.resume, id, down) {
                    return true;
                }
            }
            if !st.shared.kbd_on.load(Ordering::Relaxed) {
                return true;
            }
            // 日本語キーボードの切り替え系のキーは「押した」しか来ないことがあるので、短く押したことにする
            if (0xF0..=0xF6).contains(&vk) {
                if down {
                    let code = match sc {
                        0x3A => 0x5D,
                        0x70 => 0x58,
                        _ => 0x60,
                    };
                    return st.tx.send(Cmd::KeyPulse(code)).is_ok();
                }
                return true;
            }
            let code = if vk == VK_PAUSE {
                Some(0x61)
            } else if vk == VK_NUMLOCK {
                Some(0x3F)
            } else if vk == VK_SNAPSHOT {
                // 画面を撮るためのキーなので、本体へは渡さない。COPY キーになると、プリンタへの画面の印刷が始まり、
                // 起動中なら「Error $7009」で止まる。COPY は画面の上のキーボードから押せる
                None
            } else if e1 {
                None
            } else {
                if st.shared.joy_keys.load(Ordering::Relaxed) {
                    if let Some((bit, rapid)) = joy_key(sc, e0) {
                        return st.tx.send(Cmd::JoyKey(bit, rapid, down)).is_ok();
                    }
                }
                map_key(sc, e0)
            };
            if let Some(c) = code {
                return st.tx.send(Cmd::Key(c, down)).is_ok();
            }
        } else if ri.header.dwType == RIM_TYPEMOUSE {
            if !st.shared.mouse_on.load(Ordering::Relaxed) {
                st.left = false;
                st.right = false;
                st.fx = 0.0;
                st.fy = 0.0;
                return true;
            }
            let m = ri.data.mouse;
            // 相対移動だけを使う（タブレットなどの絶対座標は無視）
            if (m.usFlags as u16) & 1 == 0 && (m.lLastX != 0 || m.lLastY != 0) {
                let speed = f32::from_bits(st.shared.mouse_speed.load(Ordering::Relaxed));
                st.fx += m.lLastX as f32 * speed;
                st.fy += m.lLastY as f32 * speed;
                let dx = st.fx.trunc();
                let dy = st.fy.trunc();
                st.fx -= dx;
                st.fy -= dy;
                if dx != 0.0 || dy != 0.0 {
                    if st.tx.send(Cmd::MouseMove(dx as i32, dy as i32)).is_err() {
                        return false;
                    }
                }
            }
            let bf = m.Anonymous.Anonymous.usButtonFlags;
            if bf & 0x0F != 0 {
                if bf & 0x01 != 0 {
                    st.left = true;
                }
                if bf & 0x02 != 0 {
                    st.left = false;
                }
                if bf & 0x04 != 0 {
                    st.right = true;
                }
                if bf & 0x08 != 0 {
                    st.right = false;
                }
                return st.tx.send(Cmd::MouseButtons(st.left, st.right)).is_ok();
            }
        }
        true
    }
}
