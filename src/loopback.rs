//! PC で鳴っている音を、Windows から取り込む（ループバック）。
//!
//! MIDI 音源の音は Windows の MIDI 出力先（ソフトウェア音源）が鳴らすので、エミュレータの中には無い。
//! 録画・録音に入れるには、鳴った音を取り込むしかない。音源によって、鳴らすプロセスが違う。
//!
//! - Microsoft GS Wavetable Synth は、MIDI を送ったプロセス（このアプリ）の音として鳴る。
//! - VirtualMIDISynth や MT-32 のエミュレータは、別のプロセス（VirtualMIDISynth.exe など）が鳴らす。
//!
//! そこで「自動」では、このアプリの音と、MIDI の出力先と名前の似たプロセスの音を、プロセス単位で取り込んで混ぜる
//! （Windows 10 の 2004 以降）。ほかのアプリの音は混ざらない。名前で見つけられない音源のために、
//! PC で鳴っている音をすべて取り込むやり方も選べる。
//!
//! 取り込んだ音には、エミュレータ自身の音（FM 音源と ADPCM）も、聞こえているとおりの音量で入っている。
//! 外付けの MIDI 音源（PC の外で鳴るもの）の音は取り込めない。

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};

use windows::core::{Interface, GUID, HRESULT, IUnknown, PROPVARIANT};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcessId, SetEvent, WaitForSingleObject};

/// 取り込む形式（48kHz、16 ビット、ステレオ）。録画・録音の出力と同じ。
pub const RATE: u64 = 48_000;
/// 取り出しを始めるまでにためておく量と、ためすぎたときに捨て始める量（フレーム数）
const PRIME: usize = 2_400;
const MAX_HELD: usize = 14_400;
/// 取り込んだ音は、本体が音を作ってから遅れて届く（音の出力の待ち行列＋Windows の出力＋取り込み＋上の PRIME）。
/// 実測で約 225 ミリ秒（本体が計算した音と、取り込んだ音を突き合わせた値。合わせたあとの残りは 100 秒間で ±2 ミリ秒）。
/// 録画では、頭のこの分を捨てて前へ詰め、絵と合わせる。
pub const DELAY_NS: u64 = 225_000_000;
/// 上の遅れを、音の数（左右で 2 つ）に直したもの
pub const DELAY_SAMPLES: usize = (DELAY_NS * RATE / 1_000_000_000) as usize * 2;

/// 録画・録音に、MIDI 音源の音をどう入れるか
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// 入れない（本体の音だけを、鳴らした音ではなく計算した音のまま録る）
    Off,
    /// このアプリの音と、MIDI の出力先と名前の似たプロセスの音
    Auto,
    /// PC で鳴っている音すべて
    All,
}

impl Mode {
    pub fn parse(s: &str) -> Mode {
        match s {
            "off" => Mode::Off,
            "all" => Mode::All,
            _ => Mode::Auto,
        }
    }
}

#[derive(Clone, Copy)]
enum Target {
    /// このプロセス（と子プロセス）の音
    Process(u32),
    /// 既定の出力先で鳴っている音すべて
    System,
}

struct Shared {
    buf: Mutex<VecDeque<i16>>,
    stop: AtomicBool,
}

/// 取り込み先 1 つ
struct Source {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// 取り出し始めたか（PRIME 分たまるまでは無音を返す）
    primed: bool,
    /// 取り出す位置の端数と、補間に使う直前の 4 つの音（左右）
    pos: f64,
    hist: [[f32; 2]; 4],
    /// たまっている量（フレーム数）をならした値。これが PRIME のあたりに保たれるように、取り出す速さを少し変える。
    fill_avg: f64,
}

impl Source {
    fn start(target: Target) -> Result<Source, String> {
        let shared = Arc::new(Shared { buf: Mutex::new(VecDeque::new()), stop: AtomicBool::new(false) });
        let sh = shared.clone();
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let thread = std::thread::Builder::new()
            .name("loopback".into())
            .spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                match open(target) {
                    Ok((client, capture, event)) => {
                        let _ = ready_tx.send(Ok(()));
                        run(&capture, event, &sh);
                        let _ = client.Stop();
                        let _ = CloseHandle(event);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
                CoUninitialize();
            })
            .map_err(|e| e.to_string())?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Source { shared, thread: Some(thread), primed: false, pos: 0.0, hist: [[0.0; 2]; 4], fill_avg: PRIME as f64 }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err("音の取り込みを始められません".into()),
        }
    }

    /// `acc`（左右の順。長さは フレーム数×2）に、取り込んだ音を足す。足りない分は足さない（無音）。
    /// `speed` は本体を動かしている速さ（1.0 が等速）。速さを変えているあいだは、鳴っている音もその速さなので、
    /// 本体の中の時間に合うように引き伸ばす（縮める）。
    ///
    /// 取り込みは PC の時計で進み、取り出しは本体の中の時間で進むので、放っておくと、たまっている量が
    /// 少しずつずれていく（PC が重くて本体が遅れたときは一気に増える）。たまっている量はそのまま音の遅れに
    /// なるので、PRIME のあたりに保たれるように、取り出す速さを最大 1% だけ変える。
    fn add(&mut self, speed: f64, acc: &mut [i32]) {
        let frames = acc.len() / 2;
        let mut buf = match self.shared.buf.lock() {
            Ok(b) => b,
            Err(p) => p.into_inner(),
        };
        // ためすぎ（一時停止していたあとなど）は、古いほうを捨てる
        if buf.len() / 2 > MAX_HELD {
            let drop = buf.len() - PRIME * 2;
            buf.drain(..drop);
            self.fill_avg = PRIME as f64;
        }
        if speed <= 0.0 {
            // 上限なしで回しているあいだは、合わせようがないので入れない
            buf.clear();
            self.primed = false;
            return;
        }
        if !self.primed {
            if buf.len() / 2 < PRIME {
                return;
            }
            self.primed = true;
            self.fill_avg = (buf.len() / 2) as f64;
        }
        self.fill_avg += ((buf.len() / 2) as f64 - self.fill_avg) * 0.01;
        let adj = 1.0 + ((self.fill_avg - PRIME as f64) / PRIME as f64).clamp(-1.0, 1.0) * 0.01;
        // 早送りのあいだは、PC の 1 秒分の音で、本体の中の何秒分かを埋める
        let step = adj / speed.clamp(0.1, 16.0);
        for f in 0..frames {
            self.pos += step;
            while self.pos >= 1.0 {
                let next = match (buf.pop_front(), buf.pop_front()) {
                    (Some(l), Some(r)) => [l as f32, r as f32],
                    _ => {
                        // 使い切った。次にたまるまで待つ。
                        self.primed = false;
                        [0.0; 2]
                    }
                };
                self.hist = [self.hist[1], self.hist[2], self.hist[3], next];
                self.pos -= 1.0;
            }
            // 4 点の補間（エルミート）。hist[1] と hist[2] のあいだを取る。
            let t = self.pos as f32;
            for c in 0..2 {
                let (y0, y1, y2, y3) = (self.hist[0][c], self.hist[1][c], self.hist[2][c], self.hist[3][c]);
                let c1 = 0.5 * (y2 - y0);
                let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
                let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
                acc[f * 2 + c] += (((c3 * t + c2) * t + c1) * t + y1).round() as i32;
            }
            if !self.primed {
                break;
            }
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 取り込んだ音をまとめて、本体の中の時間に合わせて取り出す
pub struct Loopback {
    sources: Vec<Source>,
    /// 取り出すフレーム数の端数（ナノ秒 × RATE を 10 億で割った余り）
    rem: u64,
    acc: Vec<i32>,
    /// 何を取り込んでいるかの説明（録画を始めたときの知らせに添える）
    pub note: String,
}

impl Loopback {
    /// 取り込みを始める。`midi_device` は MIDI の出力先の名前。使えないとき（古い Windows など）は理由を返す。
    pub fn start(mode: Mode, midi_device: &str) -> Result<Loopback, String> {
        let mut sources = Vec::new();
        let note;
        match mode {
            Mode::Off => return Err("MIDI 音源の音は入れない設定です".into()),
            Mode::All => {
                sources.push(Source::start(Target::System)?);
                note = "PC で鳴っている音をすべて録ります（MIDI 音源の音も入ります）".to_string();
            }
            Mode::Auto => {
                sources.push(Source::start(Target::Process(unsafe { GetCurrentProcessId() }))?);
                let mut names: Vec<String> = Vec::new();
                if !in_process_synth(midi_device) {
                    for (pid, name) in audio_processes() {
                        if resembles(midi_device, &name) {
                            if let Ok(s) = Source::start(Target::Process(pid)) {
                                sources.push(s);
                                if !names.contains(&name) {
                                    names.push(name);
                                }
                            }
                        }
                    }
                }
                note = if !names.is_empty() {
                    format!("MIDI 音源（{}）の音も入ります", names.join("、"))
                } else if in_process_synth(midi_device) {
                    "MIDI 音源の音も入ります".to_string()
                } else {
                    "MIDI 音源の音も入ります\n（入らないときは「撮影」で「PC で鳴っている音をすべて入れる」を選んでください）".to_string()
                };
            }
        }
        Ok(Loopback { sources, rem: 0, acc: Vec::new(), note })
    }

    /// 本体の中の時間 `dt_ns` 分の音を `out` に足す（左右の順）。足りない分は無音で埋める。
    pub fn take(&mut self, dt_ns: u64, speed: f64, out: &mut Vec<i16>) {
        let t = dt_ns * RATE + self.rem;
        let frames = (t / 1_000_000_000) as usize;
        self.rem = t % 1_000_000_000;
        self.acc.clear();
        self.acc.resize(frames * 2, 0);
        for s in &mut self.sources {
            s.add(speed, &mut self.acc);
        }
        out.extend(self.acc.iter().map(|&v| v.clamp(-32768, 32767) as i16));
    }
}

/// MIDI を送ったプロセスの中で鳴る音源か
fn in_process_synth(device: &str) -> bool {
    device.contains("Microsoft GS")
}

/// MIDI の出力先の名前と、実行ファイルの名前が似ているか。
/// 英数字だけにして、どの音源の名前にもある語（midi、synth など）を除いてから比べ、4 文字以上が共通なら似ているとする。
fn resembles(device: &str, exe: &str) -> bool {
    let norm = |s: &str| -> Vec<char> {
        let mut t: String = s.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
        for w in ["synthesizer", "synth", "midi", "emulator", "wavetable", "microsoft", "driver", "mapper", "port"] {
            t = t.replace(w, " ");
        }
        t.chars().collect()
    };
    let exe = exe.strip_suffix(".exe").or_else(|| exe.strip_suffix(".EXE")).unwrap_or(exe);
    // CoolSoft MIDIMapper は、VirtualMIDISynth へ回すための出力先
    if device.contains("CoolSoft") && exe.to_ascii_lowercase().contains("virtualmidisynth") {
        return true;
    }
    let (a, b) = (norm(device), norm(exe));
    const N: usize = 4;
    if a.len() < N || b.len() < N {
        return false;
    }
    a.windows(N).filter(|w| !w.contains(&' ')).any(|w| b.windows(N).any(|x| x == w))
}

unsafe fn run(capture: &IAudioCaptureClient, event: HANDLE, sh: &Shared) {
    while !sh.stop.load(Ordering::Relaxed) {
        // 知らせが来なくても、ときどき見に行く
        let _ = WaitForSingleObject(event, 20);
        loop {
            match capture.GetNextPacketSize() {
                Ok(n) if n > 0 => {}
                _ => break,
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            if capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() {
                break;
            }
            let n = frames as usize * 2;
            {
                let mut buf = match sh.buf.lock() {
                    Ok(b) => b,
                    Err(p) => p.into_inner(),
                };
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    buf.extend(std::iter::repeat(0).take(n));
                } else {
                    buf.extend(std::slice::from_raw_parts(data as *const i16, n).iter().copied());
                }
                // だれも取り出していないときに、際限なくためない
                let cap = RATE as usize * 2 * 2;
                if buf.len() > cap {
                    let drop = buf.len() - cap;
                    buf.drain(..drop);
                }
            }
            let _ = capture.ReleaseBuffer(frames);
        }
    }
}

unsafe fn open(target: Target) -> Result<(IAudioClient, IAudioCaptureClient, HANDLE), String> {
    let err = |what: &str, e: windows::core::Error| format!("{}（{}）", what, e.message());
    let mut flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    let client: IAudioClient = match target {
        Target::Process(pid) => open_process(pid)?,
        Target::System => {
            // 出力先の形式から、こちらの形式へ変換してもらう
            flags |= AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            (|| -> windows::core::Result<IAudioClient> {
                let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                en.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)
            })()
            .map_err(|e| err("音の出力先を開けません", e))?
        }
    };
    let fmt = WAVEFORMATEX { wFormatTag: 1, nChannels: 2, nSamplesPerSec: RATE as u32, nAvgBytesPerSec: RATE as u32 * 4, nBlockAlign: 4, wBitsPerSample: 16, cbSize: 0 };
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &fmt, None).map_err(|e| err("音の取り込みの形式を設定できません", e))?;
    let capture: IAudioCaptureClient = client.GetService().map_err(|e| err("音の取り込みを開けません", e))?;
    let event = CreateEventW(None, false, false, None).map_err(|e| err("イベントを作れません", e))?;
    client.SetEventHandle(event).map_err(|e| err("音の取り込みを開けません", e))?;
    client.Start().map_err(|e| err("音の取り込みを始められません", e))?;
    Ok((client, capture, event))
}

/// あるプロセス（と子プロセス）の音を取り込むクライアントを開く
unsafe fn open_process(pid: u32) -> Result<IAudioClient, String> {
    let err = |what: &str, e: windows::core::Error| format!("{}（{}）", what, e.message());
    let done = CreateEventW(None, false, false, None).map_err(|e| err("イベントを作れません", e))?;
    // 完了の通知を受ける COM オブジェクト。使い終わっても解放しない（1 回につき数十バイト）。
    let handler = Box::into_raw(Box::new(Handler { vtbl: &HANDLER_VTBL, event: done }));
    let handler = IActivateAudioInterfaceCompletionHandler::from_raw(handler as *mut c_void);

    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS { TargetProcessId: pid, ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE },
        },
    };
    // PROPVARIANT（VT_BLOB）を手で組み立てる
    let pv = RawPropVariant { vt: 65, r1: 0, r2: 0, r3: 0, size: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32, data: &params as *const _ as *const u8 };
    let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&pv as *const RawPropVariant as *const PROPVARIANT), &handler)
        .map_err(|e| err("この Windows では、アプリの音の取り込みが使えません", e))?;
    if WaitForSingleObject(done, 5000) != WAIT_OBJECT_0 {
        let _ = CloseHandle(done);
        return Err("音の取り込みの準備が終わりません".into());
    }
    let _ = CloseHandle(done);
    let mut hr = HRESULT(0);
    let mut unk: Option<IUnknown> = None;
    op.GetActivateResult(&mut hr, &mut unk).map_err(|e| err("音の取り込みを開けません", e))?;
    hr.ok().map_err(|e| err("音の取り込みを開けません", e))?;
    unk.ok_or("音の取り込みを開けません")?.cast().map_err(|e| err("音の取り込みを開けません", e))
}

#[repr(C)]
struct RawPropVariant {
    vt: u16,
    r1: u16,
    r2: u16,
    r3: u16,
    size: u32,
    data: *const u8,
}

// ---- IActivateAudioInterfaceCompletionHandler を手で実装する ----
// （windows クレートの implement 機能は、追加のクレートが要るので使わない）

#[repr(C)]
struct HandlerVtbl {
    query_interface: unsafe extern "system" fn(*mut Handler, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut Handler) -> u32,
    release: unsafe extern "system" fn(*mut Handler) -> u32,
    activate_completed: unsafe extern "system" fn(*mut Handler, *mut c_void) -> HRESULT,
}

#[repr(C)]
struct Handler {
    vtbl: *const HandlerVtbl,
    event: HANDLE,
}

static HANDLER_VTBL: HandlerVtbl = HandlerVtbl { query_interface: handler_qi, add_ref: handler_ref, release: handler_ref, activate_completed: handler_done };

const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_C000_000000000046);
/// どのスレッドから呼んでもよいことを示す印。これに応えないと、準備が失敗する。
const IID_IAGILEOBJECT: GUID = GUID::from_u128(0x94EA2B94_E9CC_49E0_C0FF_EE64CA8F5B90);

unsafe extern "system" fn handler_qi(this: *mut Handler, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return HRESULT(0x80004003u32 as i32); // E_POINTER
    }
    if *iid == IID_IUNKNOWN || *iid == IID_IAGILEOBJECT || *iid == IActivateAudioInterfaceCompletionHandler::IID {
        *out = this as *mut c_void;
        HRESULT(0)
    } else {
        *out = std::ptr::null_mut();
        HRESULT(0x80004002u32 as i32) // E_NOINTERFACE
    }
}

/// 解放しないので、参照の数は数えない
unsafe extern "system" fn handler_ref(_this: *mut Handler) -> u32 {
    1
}

unsafe extern "system" fn handler_done(this: *mut Handler, _op: *mut c_void) -> HRESULT {
    let _ = SetEvent((*this).event);
    HRESULT(0)
}

/// 音を鳴らしているほかのプロセス（番号と、実行ファイルの名前）。既定の出力先のものだけ。
pub fn audio_processes() -> Vec<(u32, String)> {
    use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
    let mut found: Vec<(u32, String)> = Vec::new();
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let list = (|| -> windows::core::Result<Vec<u32>> {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None)?;
            let sessions = mgr.GetSessionEnumerator()?;
            let mut pids = Vec::new();
            for i in 0..sessions.GetCount()? {
                let c: IAudioSessionControl2 = sessions.GetSession(i)?.cast()?;
                if let Ok(pid) = c.GetProcessId() {
                    pids.push(pid);
                }
            }
            Ok(pids)
        })();
        let me = GetCurrentProcessId();
        for pid in list.unwrap_or_default() {
            if pid == 0 || pid == me || found.iter().any(|f| f.0 == pid) {
                continue;
            }
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                continue;
            };
            let mut name = [0u16; 1024];
            let mut len = name.len() as u32;
            if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(name.as_mut_ptr()), &mut len).is_ok() {
                let full = String::from_utf16_lossy(&name[..len as usize]);
                let file = full.rsplit(['\\', '/']).next().unwrap_or("").to_string();
                found.push((pid, file));
            }
            let _ = CloseHandle(h);
        }
        if init {
            CoUninitialize();
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn matches_synth_processes() {
        assert!(resembles("VirtualMIDISynth #1", "VirtualMIDISynth.exe"));
        assert!(resembles("CoolSoft MIDIMapper", "VirtualMIDISynth.exe"));
        assert!(resembles("MT-32 Synth Emulator", "mt32emu-qt.exe"));
        assert!(!resembles("VirtualMIDISynth #1", "firefox.exe"));
        assert!(!resembles("VirtualMIDISynth #1", "steam.exe"));
        assert!(!resembles("MT-32 Synth Emulator", "TwinX68.exe"));
        assert!(!resembles("MT-32 Synth Emulator", "VirtualMIDISynth.exe"));
        assert!(!resembles("Microsoft GS Wavetable Synth", "VirtualMIDISynth.exe"));
        assert!(resembles("loopMIDI Port", "loopMIDI.exe"));
        assert!(in_process_synth("Microsoft GS Wavetable Synth"));
    }

    /// 実際に MIDI を鳴らして、取り込めるかを見る（音が出るので、ふだんは走らせない）。
    /// `X68K_TEST_MIDI` に出力先の名前（一部でよい）、`X68K_TEST_MODE` に all を入れると、それで試す。
    #[test]
    #[ignore]
    fn captures_midi() {
        let want = std::env::var("X68K_TEST_MIDI").unwrap_or_default();
        let mode = Mode::parse(&std::env::var("X68K_TEST_MODE").unwrap_or_default());
        let out = midir::MidiOutput::new("x680x0-test").unwrap();
        let ports = out.ports();
        let port = ports.iter().find(|p| out.port_name(p).map(|n| n.contains(&want)).unwrap_or(false)).expect("出力先がありません");
        let name = out.port_name(port).unwrap();
        let mut conn = out.connect(port, "x680x0-test").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        for (pid, name) in audio_processes() {
            println!("音を鳴らすプロセス: {} {}", pid, name);
        }
        let mut lb = Loopback::start(mode, &name).unwrap();
        println!("出力先: {} / {:?} / 取り込み先 {} 個 / {}", name, mode, lb.sources.len(), lb.note);
        std::thread::sleep(Duration::from_millis(500));
        let mut buf = Vec::new();
        lb.take(500_000_000, 1.0, &mut buf);
        buf.clear();
        let t0 = Instant::now();
        // MT-32 は 2〜9 チャンネルで鳴る
        let ch: u8 = std::env::var("X68K_TEST_CH").ok().and_then(|v| v.parse().ok()).unwrap_or(1) - 1;
        conn.send(&[0x90 | ch, 60, 50]).unwrap();
        let mut taken = 0u64;
        while t0.elapsed() < Duration::from_millis(1500) {
            if t0.elapsed() > Duration::from_millis(700) {
                let _ = conn.send(&[0x80 | ch, 60, 0]);
            }
            std::thread::sleep(Duration::from_millis(2));
            let now = t0.elapsed().as_nanos() as u64;
            lb.take(now - taken, 1.0, &mut buf);
            taken = now;
        }
        let peak = buf.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
        let first = buf.chunks(2).position(|s| s[0].unsigned_abs() > 8 || s[1].unsigned_abs() > 8);
        println!("取り出した長さ {:.3} 秒、最大 {}、最初の音まで {:?} ミリ秒", buf.len() as f64 / 2.0 / RATE as f64, peak, first.map(|f| f as u64 * 1000 / RATE));
        assert!(peak > 50, "MIDI の音が取り込めていません");
    }
}
