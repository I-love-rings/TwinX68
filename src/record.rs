//! スクリーンショットと録画。
//!
//! 録画は Windows の Media Foundation で、H.264 と AAC の MP4 にする。
//! 本体の画面は場面ごとに画素数が変わるので、動画は 4:3 の決まった大きさに引き伸ばして書く。

use crate::video::Place;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use windows::core::{Result as WinResult, GUID, HSTRING};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

/// 動画と、画面の比率に合わせたスクリーンショットの大きさ
pub const OUT_W: usize = 1024;
pub const OUT_H: usize = 768;

/// 動画に入れる音の標本化周波数
const OUT_RATE: u64 = 48_000;
/// 待たせておく画面の数。これを超えたら、その画面は捨てる（エンコードが追いつかないとき）。
const MAX_QUEUED: usize = 12;

// ---- 引き伸ばし ----

/// 1 本の軸の引き伸ばしの表。出力の 1 画素ごとに、元の画素と重み（合計 65536）を並べる。
struct Axis {
    spans: Vec<(u32, u32)>,
    taps: Vec<(u32, u32)>,
}

impl Axis {
    fn new(src: usize, dst: usize) -> Axis {
        let mut spans = Vec::with_capacity(dst);
        let mut taps = Vec::new();
        for o in 0..dst as u64 {
            // 出力の画素 o が覆う元の範囲（1/dst 単位）
            let a = o * src as u64;
            let b = (o + 1) * src as u64;
            let start = taps.len() as u32;
            let mut total = 0u32;
            let mut i = a / dst as u64;
            while i * (dst as u64) < b && (i as usize) < src {
                let lo = a.max(i * dst as u64);
                let hi = b.min((i + 1) * dst as u64);
                let w = ((hi - lo) * 65536 / (b - a)) as u32;
                taps.push((i as u32, w));
                total += w;
                i += 1;
            }
            // 丸めの端数は最後の画素に寄せる
            if let Some(t) = taps.last_mut() {
                t.1 += 65536 - total;
            }
            spans.push((start, taps.len() as u32 - start));
        }
        Axis { spans, taps }
    }
}

/// 画面を決まった大きさに引き伸ばす（面積平均。整数倍のときは、にじまない）。
pub struct Scaler {
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    x: Axis,
    y: Axis,
    tmp: Vec<u8>,
    out: Vec<u8>,
    /// 出力全体の大きさ（dw・dh は、その中で絵が占める大きさ）
    fw: usize,
    fh: usize,
}

impl Scaler {
    pub fn new(dw: usize, dh: usize) -> Scaler {
        Scaler { sw: 0, sh: 0, dw, dh, x: Axis::new(1, 1), y: Axis::new(1, 1), tmp: Vec::new(), out: Vec::new(), fw: dw, fh: dh }
    }

    /// [`Scaler::scale`] と同じだが、絵を `place` の場所に置き、まわりは黒にする。
    pub fn scale_at(&mut self, w: usize, h: usize, pix: &[u32], place: Place, out: &mut Vec<u8>) {
        let at = |p: f32, n: f32, full: usize| {
            let n = ((n * full as f32).round() as usize).clamp(1, full);
            (((p * full as f32).round() as usize).min(full - n), n)
        };
        let ((dx, dw), (dy, dh)) = (at(place[0], place[2], self.fw), at(place[1], place[3], self.fh));
        if (dw, dh) != (self.dw, self.dh) {
            (self.dw, self.dh) = (dw, dh);
            // 表を作り直させる
            self.sw = 0;
        }
        if (dw, dh) == (self.fw, self.fh) {
            return self.scale(w, h, pix, out);
        }
        let mut part = std::mem::take(&mut self.out);
        self.scale(w, h, pix, &mut part);
        out.clear();
        out.resize(self.fw * self.fh * 3, 0);
        for (y, line) in part.chunks_exact(dw * 3).enumerate() {
            let o = ((dy + y) * self.fw + dx) * 3;
            out[o..o + dw * 3].copy_from_slice(line);
        }
        self.out = part;
    }

    /// `pix`（1 画素が R・G・B・A の順のバイト）を引き伸ばして、RGB の 3 バイトずつで `out` に入れる。
    pub fn scale(&mut self, w: usize, h: usize, pix: &[u32], out: &mut Vec<u8>) {
        out.clear();
        out.resize(self.dw * self.dh * 3, 0);
        if w == 0 || h == 0 || pix.len() < w * h {
            return;
        }
        if w != self.sw || h != self.sh {
            self.sw = w;
            self.sh = h;
            self.x = Axis::new(w, self.dw);
            self.y = Axis::new(h, self.dh);
        }
        // 横
        self.tmp.clear();
        self.tmp.resize(self.dw * h * 3, 0);
        for (row, line) in self.tmp.chunks_exact_mut(self.dw * 3).enumerate() {
            let src = &pix[row * w..(row + 1) * w];
            for (o, px) in line.chunks_exact_mut(3).enumerate() {
                let (s, n) = self.x.spans[o];
                let (mut r, mut g, mut b) = (32768u32, 32768u32, 32768u32);
                for &(i, wt) in &self.x.taps[s as usize..(s + n) as usize] {
                    let p = src[i as usize];
                    r += (p & 0xFF) * wt;
                    g += ((p >> 8) & 0xFF) * wt;
                    b += ((p >> 16) & 0xFF) * wt;
                }
                px[0] = (r >> 16) as u8;
                px[1] = (g >> 16) as u8;
                px[2] = (b >> 16) as u8;
            }
        }
        // 縦
        let stride = self.dw * 3;
        let mut acc = vec![0u32; stride];
        for (o, line) in out.chunks_exact_mut(stride).enumerate() {
            let (s, n) = self.y.spans[o];
            let taps = &self.y.taps[s as usize..(s + n) as usize];
            if let [(i, _)] = taps {
                line.copy_from_slice(&self.tmp[*i as usize * stride..(*i as usize + 1) * stride]);
                continue;
            }
            acc.iter_mut().for_each(|a| *a = 32768);
            for &(i, wt) in taps {
                let src = &self.tmp[i as usize * stride..(i as usize + 1) * stride];
                for (a, &v) in acc.iter_mut().zip(src) {
                    *a += v as u32 * wt;
                }
            }
            for (d, &a) in line.iter_mut().zip(&acc) {
                *d = (a >> 16) as u8;
            }
        }
    }
}

// ---- スクリーンショット ----

/// 画面を PNG に書く。`fit` なら 4:3 の 1024×768 の中の、その場所に引き伸ばし、`None` なら本体の画素のまま。
pub fn save_png(path: &Path, w: usize, h: usize, pix: &[u32], fit: Option<Place>) -> Result<(), String> {
    if w == 0 || h == 0 || pix.len() < w * h {
        return Err("画面がまだありません".into());
    }
    let (ow, oh, rgb) = if let Some(place) = fit {
        let mut out = Vec::new();
        Scaler::new(OUT_W, OUT_H).scale_at(w, h, pix, place, &mut out);
        (OUT_W, OUT_H, out)
    } else {
        let mut out = Vec::with_capacity(w * h * 3);
        for p in &pix[..w * h] {
            out.extend_from_slice(&p.to_le_bytes()[..3]);
        }
        (w, h, out)
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), ow as u32, oh as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut wr = enc.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(&rgb).map_err(|e| e.to_string())?;
    wr.finish().map_err(|e| e.to_string())
}

/// 保存するファイルの名前を作る。「TwinX68 2026-12-24 06.14.03.png」の形で、同じ名前があれば番号を足す。
pub fn capture_path(dir: &Path, ext: &str) -> PathBuf {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let stem = format!("TwinX68 {:04}-{:02}-{:02} {:02}.{:02}.{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    let mut path = dir.join(format!("{}.{}", stem, ext));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{} ({}).{}", stem, n, ext));
        n += 1;
    }
    path
}

/// 録画の絵の隅に重ねる小さな絵（FPS の文字）
#[derive(Clone, Debug, PartialEq)]
pub struct Stamp {
    /// 置く隅。1 左上、2 右上、3 左下、4 右下
    pub corner: u32,
    pub w: usize,
    pub h: usize,
    /// 赤・緑・青・濃さ。色は濃さを掛けたもの
    pub rgba: Vec<u8>,
}

/// 隅からのすき間
const STAMP_MARGIN: usize = 8;

/// 引き伸ばしたあとの絵（赤・緑・青の順）に、隅の絵を重ねる。はみ出す分は描かない
fn draw_stamp(rgb: &mut [u8], w: usize, h: usize, s: &Stamp) {
    if s.rgba.len() < s.w * s.h * 4 || rgb.len() < w * h * 3 {
        return;
    }
    let x0 = if s.corner % 2 == 1 { STAMP_MARGIN } else { w.saturating_sub(s.w + STAMP_MARGIN) };
    let y0 = if s.corner <= 2 { STAMP_MARGIN } else { h.saturating_sub(s.h + STAMP_MARGIN) };
    for y in 0..s.h.min(h.saturating_sub(y0)) {
        for x in 0..s.w.min(w.saturating_sub(x0)) {
            let p = &s.rgba[(y * s.w + x) * 4..][..4];
            let d = &mut rgb[((y0 + y) * w + x0 + x) * 3..][..3];
            for c in 0..3 {
                d[c] = (p[c] as u32 + (d[c] as u32 * (255 - p[3] as u32) + 127) / 255).min(255) as u8;
            }
        }
    }
}

// ---- 録画 ----

enum Msg {
    Video { t_ns: u64, w: usize, h: usize, place: Place, pix: Vec<u32>, stamp: Option<Arc<Stamp>> },
    Audio(Vec<i16>),
    /// 取り込んだ音（48kHz。変換せずにそのまま書く）
    Audio48(Vec<i16>),
    Stop,
}

#[derive(Default)]
struct RecShared {
    /// 待っている画面の数
    queued: AtomicUsize,
    /// 捨てた画面の数
    dropped: AtomicU32,
    /// 書いた画面の数
    frames: AtomicU64,
    failed: AtomicBool,
    error: Mutex<Option<String>>,
}

/// 録画の結果
#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub frames: u64,
    pub dropped: u32,
    pub seconds: f64,
}

pub struct Recorder {
    tx: Sender<Msg>,
    thread: Option<std::thread::JoinHandle<Result<Summary, String>>>,
    shared: Arc<RecShared>,
    pub path: PathBuf,
}

impl Recorder {
    /// 録画を始める。`hq` は、音を高品質の変換で 48kHz にするか。エンコーダが使えないときは、その理由を返す。
    pub fn start(path: &Path, hq: bool) -> Result<Recorder, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let (tx, rx) = channel::<Msg>();
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let shared = Arc::new(RecShared::default());
        let sh = shared.clone();
        let p = path.to_path_buf();
        let thread = std::thread::Builder::new()
            .name("record".into())
            .spawn(move || {
                let r = encode_thread(&p, hq, rx, ready_tx, &sh);
                if let Err(e) = &r {
                    sh.failed.store(true, Ordering::Relaxed);
                    if let Ok(mut g) = sh.error.lock() {
                        *g = Some(e.clone());
                    }
                }
                r
            })
            .map_err(|e| e.to_string())?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Recorder { tx, thread: Some(thread), shared, path: path.to_path_buf() }),
            Ok(Err(e)) => {
                let _ = thread.join();
                let _ = std::fs::remove_file(path);
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err("録画の準備に失敗しました".into())
            }
        }
    }

    /// 画面を 1 枚渡す。`t_ns` は録画を始めてからの、本体の中の時間。
    pub fn video(&self, t_ns: u64, w: usize, h: usize, place: Place, pix: &[u32], stamp: Option<Arc<Stamp>>) {
        if w == 0 || h == 0 || pix.len() < w * h {
            return;
        }
        if self.shared.queued.load(Ordering::Relaxed) >= MAX_QUEUED {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.shared.queued.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(Msg::Video { t_ns, w, h, place, pix: pix[..w * h].to_vec(), stamp });
    }

    /// エンコードが追いつくまで待つ（実機より速く回す確認用ツールで、画面を捨てないために使う）
    pub fn wait(&self) {
        while self.shared.queued.load(Ordering::Relaxed) >= MAX_QUEUED && !self.shared.failed.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// 音を渡す（62.5kHz、ステレオ、左右の順）
    pub fn audio(&self, samples: &[i16]) {
        if !samples.is_empty() {
            let _ = self.tx.send(Msg::Audio(samples.to_vec()));
        }
    }

    /// 取り込んだ音を渡す（48kHz、ステレオ、左右の順）。[`Recorder::audio`] の代わりに使う。
    pub fn audio48(&self, samples: &[i16]) {
        if !samples.is_empty() {
            let _ = self.tx.send(Msg::Audio48(samples.to_vec()));
        }
    }

    /// 途中で書けなくなっていたら、その理由
    pub fn failure(&self) -> Option<String> {
        if !self.shared.failed.load(Ordering::Relaxed) {
            return None;
        }
        Some(self.shared.error.lock().ok().and_then(|g| g.clone()).unwrap_or_else(|| "録画を続けられません".into()))
    }

    pub fn dropped(&self) -> u32 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    /// 録画を終えて、ファイルを閉じる。
    pub fn finish(mut self) -> Result<Summary, String> {
        let _ = self.tx.send(Msg::Stop);
        match self.thread.take().map(|t| t.join()) {
            Some(Ok(r)) => r,
            _ => Err("録画の終了に失敗しました".into()),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = self.tx.send(Msg::Stop);
            let _ = t.join();
        }
    }
}

fn err_text(what: &str, e: windows::core::Error) -> String {
    format!("{}（{:08X} {}）", what, e.code().0 as u32, e.message().to_string().trim())
}

struct MfSession;

impl MfSession {
    fn start() -> Result<MfSession, String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                CoUninitialize();
                return Err(err_text("Media Foundation を使えません", e));
            }
        }
        Ok(MfSession)
    }
}

impl Drop for MfSession {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

unsafe fn video_type(sub: &GUID) -> WinResult<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, sub)?;
    t.SetUINT64(&MF_MT_FRAME_SIZE, pack(OUT_W as u32, OUT_H as u32))?;
    t.SetUINT64(&MF_MT_FRAME_RATE, pack(60, 1))?;
    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    Ok(t)
}

unsafe fn audio_type(sub: &GUID) -> WinResult<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    t.SetGUID(&MF_MT_SUBTYPE, sub)?;
    t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, OUT_RATE as u32)?;
    t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
    Ok(t)
}

struct Writer {
    writer: IMFSinkWriter,
    video: u32,
    audio: u32,
}

impl Writer {
    unsafe fn open(path: &Path) -> Result<Writer, String> {
        let url = HSTRING::from(path.as_os_str());
        let writer = MFCreateSinkWriterFromURL(&url, None, None).map_err(|e| err_text("動画のファイルを作れません", e))?;

        // 画面：H.264。品質を決めて、動きに合わせてビットレートを変える（止まった画面では小さくなる）。
        let build_video = |quality: bool| -> WinResult<u32> {
            let out = video_type(&MFVideoFormat_H264)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, 8_000_000)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            let idx = writer.AddStream(&out)?;
            let inp = video_type(&MFVideoFormat_NV12)?;
            inp.SetUINT32(&MF_MT_DEFAULT_STRIDE, OUT_W as u32)?;
            if quality {
                let mut params: Option<IMFAttributes> = None;
                MFCreateAttributes(&mut params, 2)?;
                if let Some(p) = &params {
                    p.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_Quality.0 as u32)?;
                    p.SetUINT32(&CODECAPI_AVEncCommonQuality, 78)?;
                }
                writer.SetInputMediaType(idx, &inp, params.as_ref())?;
            } else {
                writer.SetInputMediaType(idx, &inp, None)?;
            }
            Ok(idx)
        };
        let video = match build_video(true) {
            Ok(i) => i,
            Err(e) => return Err(err_text("H.264 のエンコーダを使えません", e)),
        };

        // 音：AAC（48kHz、ステレオ、192kbps）
        let build_audio = || -> WinResult<u32> {
            let out = audio_type(&MFAudioFormat_AAC)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
            let idx = writer.AddStream(&out)?;
            let inp = audio_type(&MFAudioFormat_PCM)?;
            inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            inp.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, OUT_RATE as u32 * 4)?;
            inp.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
            writer.SetInputMediaType(idx, &inp, None)?;
            Ok(idx)
        };
        let audio = build_audio().map_err(|e| err_text("AAC のエンコーダを使えません", e))?;

        writer.BeginWriting().map_err(|e| err_text("録画を始められません", e))?;
        Ok(Writer { writer, video, audio })
    }

    unsafe fn write(&self, stream: u32, data: &[u8], time: i64, duration: i64) -> WinResult<()> {
        let buf = MFCreateMemoryBuffer(data.len() as u32)?;
        let mut p = std::ptr::null_mut();
        buf.Lock(&mut p, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        buf.Unlock()?;
        buf.SetCurrentLength(data.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(duration.max(1))?;
        self.writer.WriteSample(stream, &sample)
    }
}

/// RGB（3 バイトずつ）を NV12（BT.709、16〜235）にする。
fn rgb_to_nv12(rgb: &[u8], w: usize, h: usize, out: &mut Vec<u8>) {
    out.clear();
    out.resize(w * h * 3 / 2, 0);
    let (ys, uvs) = out.split_at_mut(w * h);
    for (y, px) in ys.iter_mut().zip(rgb.chunks_exact(3)) {
        let (r, g, b) = (px[0] as i32, px[1] as i32, px[2] as i32);
        *y = ((47 * r + 157 * g + 16 * b + 128) >> 8) as u8 + 16;
    }
    for cy in 0..h / 2 {
        let r0 = &rgb[cy * 2 * w * 3..];
        let r1 = &rgb[(cy * 2 + 1) * w * 3..];
        let line = &mut uvs[cy * w..(cy + 1) * w];
        for cx in 0..w / 2 {
            let i = cx * 6;
            let r = r0[i] as i32 + r0[i + 3] as i32 + r1[i] as i32 + r1[i + 3] as i32;
            let g = r0[i + 1] as i32 + r0[i + 4] as i32 + r1[i + 1] as i32 + r1[i + 4] as i32;
            let b = r0[i + 2] as i32 + r0[i + 5] as i32 + r1[i + 2] as i32 + r1[i + 5] as i32;
            // 4 画素の合計なので、さらに 2 ビット下げる
            line[cx * 2] = (((-26 * r - 86 * g + 112 * b + 512) >> 10) + 128).clamp(0, 255) as u8;
            line[cx * 2 + 1] = (((112 * r - 102 * g - 10 * b + 512) >> 10) + 128).clamp(0, 255) as u8;
        }
    }
}

/// 62.5kHz を 48kHz にする。
struct AudioConv {
    conv: crate::resample::Resampler,
    hq: bool,
}

impl AudioConv {
    fn new(hq: bool) -> AudioConv {
        AudioConv { conv: crate::resample::Resampler::new(), hq }
    }

    fn push(&mut self, input: &[i16], out: &mut Vec<u8>) {
        self.conv.push(input, OUT_RATE as f64, 1.0, 1.0, self.hq, |v| {
            for x in v {
                out.extend_from_slice(&(x.round().clamp(-32768.0, 32767.0) as i16).to_le_bytes());
            }
        });
    }
}

// ---- 録音 ----

/// 音だけを WAV（48kHz、16 ビット、ステレオ）に書く。
pub struct WavWriter {
    file: std::io::BufWriter<std::fs::File>,
    conv: AudioConv,
    buf: Vec<u8>,
    bytes: u64,
    pub path: PathBuf,
}

impl WavWriter {
    pub fn start(path: &Path, hq: bool) -> Result<WavWriter, String> {
        use std::io::Write;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let mut file = std::io::BufWriter::new(std::fs::File::create(path).map_err(|e| e.to_string())?);
        file.write_all(&wav_header(0)).map_err(|e| e.to_string())?;
        Ok(WavWriter { file, conv: AudioConv::new(hq), buf: Vec::new(), bytes: 0, path: path.to_path_buf() })
    }

    /// 音を足す（62.5kHz、ステレオ、左右の順）
    pub fn push(&mut self, samples: &[i16]) -> Result<(), String> {
        use std::io::Write;
        self.buf.clear();
        self.conv.push(samples, &mut self.buf);
        // WAV の大きさの上限（4GB）の手前でやめる
        if self.bytes + self.buf.len() as u64 > 0xFFF0_0000 {
            return Err("ファイルが 4GB に届きました".into());
        }
        self.file.write_all(&self.buf).map_err(|e| e.to_string())?;
        self.bytes += self.buf.len() as u64;
        Ok(())
    }

    /// 取り込んだ音を足す（48kHz、ステレオ、左右の順）。[`WavWriter::push`] の代わりに使う。
    pub fn push48(&mut self, samples: &[i16]) -> Result<(), String> {
        use std::io::Write;
        if self.bytes + samples.len() as u64 * 2 > 0xFFF0_0000 {
            return Err("ファイルが 4GB に届きました".into());
        }
        self.buf.clear();
        self.buf.extend(samples.iter().flat_map(|v| v.to_le_bytes()));
        self.file.write_all(&self.buf).map_err(|e| e.to_string())?;
        self.bytes += self.buf.len() as u64;
        Ok(())
    }

    pub fn seconds(&self) -> f64 {
        self.bytes as f64 / (OUT_RATE * 4) as f64
    }

    /// 頭の大きさの欄を書き直して閉じる。録った長さ（秒）を返す。
    pub fn finish(mut self) -> Result<f64, String> {
        use std::io::{Seek, SeekFrom, Write};
        let secs = self.seconds();
        self.file.flush().map_err(|e| e.to_string())?;
        let f = self.file.get_mut();
        f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        f.write_all(&wav_header(self.bytes as u32)).map_err(|e| e.to_string())?;
        Ok(secs)
    }
}

fn wav_header(data: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&2u16.to_le_bytes());
    h[24..28].copy_from_slice(&(OUT_RATE as u32).to_le_bytes());
    h[28..32].copy_from_slice(&(OUT_RATE as u32 * 4).to_le_bytes());
    h[32..34].copy_from_slice(&4u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data.to_le_bytes());
    h
}

fn encode_thread(path: &Path, hq: bool, rx: Receiver<Msg>, ready: Sender<Result<(), String>>, shared: &RecShared) -> Result<Summary, String> {
    let session = match MfSession::start() {
        Ok(s) => s,
        Err(e) => {
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
    };
    let w = match unsafe { Writer::open(path) } {
        Ok(w) => w,
        Err(e) => {
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
    };
    let _ = ready.send(Ok(()));

    let fail = |e: windows::core::Error| err_text("動画を書けません", e);
    let mut scaler = Scaler::new(OUT_W, OUT_H);
    let mut rgb = Vec::new();
    // 1 枚分をためておいて、次の画面が来たときに「次までの長さ」を付けて書く
    let mut held: Option<(i64, Vec<u8>)> = None;
    let mut conv = AudioConv::new(hq);
    let mut pcm: Vec<u8> = Vec::new();
    let mut audio_frames: u64 = 0;
    let mut frames: u64 = 0;
    let mut last_t: i64 = 0;
    // 1 回に書く音の長さ（約 21 ミリ秒）
    const CHUNK: usize = 1024 * 4;

    let ticks = |n: u64| (n * 10_000_000 / OUT_RATE) as i64;
    let mut result = Ok(());
    'outer: loop {
        let msg = match rx.recv() {
            Ok(m) => m,
            Err(_) => break,
        };
        match msg {
            Msg::Video { t_ns, w: sw, h: sh, place, pix, stamp } => {
                shared.queued.fetch_sub(1, Ordering::Relaxed);
                // 最初の 1 枚は 0 から始める
                let t = if held.is_none() && frames == 0 { 0 } else { (t_ns / 100) as i64 };
                if let Some((pt, nv12)) = held.take() {
                    if t <= pt {
                        // 時間が進んでいない画面は、新しいほうだけを使う
                        held = Some((pt, nv12));
                    } else {
                        if let Err(e) = unsafe { w.write(w.video, &nv12, pt, t - pt) } {
                            result = Err(fail(e));
                            break 'outer;
                        }
                        frames += 1;
                        shared.frames.store(frames, Ordering::Relaxed);
                    }
                }
                scaler.scale_at(sw, sh, &pix, place, &mut rgb);
                if let Some(s) = &stamp {
                    draw_stamp(&mut rgb, OUT_W, OUT_H, s);
                }
                let mut nv12 = held.take().map(|h| h.1).unwrap_or_default();
                rgb_to_nv12(&rgb, OUT_W, OUT_H, &mut nv12);
                let at = held.as_ref().map(|h| h.0).unwrap_or(t).max(last_t);
                last_t = at;
                held = Some((at, nv12));
            }
            m @ (Msg::Audio(_) | Msg::Audio48(_)) => {
                match m {
                    Msg::Audio(samples) => conv.push(&samples, &mut pcm),
                    Msg::Audio48(samples) => pcm.extend(samples.iter().flat_map(|v| v.to_le_bytes())),
                    _ => {}
                }
                while pcm.len() >= CHUNK {
                    let n = (CHUNK / 4) as u64;
                    let t0 = ticks(audio_frames);
                    if let Err(e) = unsafe { w.write(w.audio, &pcm[..CHUNK], t0, ticks(audio_frames + n) - t0) } {
                        result = Err(fail(e));
                        break 'outer;
                    }
                    audio_frames += n;
                    pcm.drain(..CHUNK);
                }
            }
            Msg::Stop => break,
        }
    }

    // 残りを書いて閉じる
    if result.is_ok() {
        let end = ticks(audio_frames + (pcm.len() / 4) as u64);
        if let Some((pt, nv12)) = held.take() {
            let dur = (end - pt).clamp(166_667, 10_000_000);
            match unsafe { w.write(w.video, &nv12, pt, dur) } {
                Ok(()) => frames += 1,
                Err(e) => result = Err(fail(e)),
            }
        }
        if result.is_ok() && pcm.len() >= 4 {
            let n = (pcm.len() / 4) as u64;
            let t0 = ticks(audio_frames);
            if let Err(e) = unsafe { w.write(w.audio, &pcm[..n as usize * 4], t0, ticks(audio_frames + n) - t0) } {
                result = Err(fail(e));
            }
            audio_frames += n;
        }
    }
    let fin = unsafe { w.writer.Finalize() };
    drop(w);
    drop(session);
    result?;
    fin.map_err(|e| err_text("動画のファイルを閉じられません", e))?;
    Ok(Summary { frames, dropped: shared.dropped.load(Ordering::Relaxed), seconds: audio_frames as f64 / OUT_RATE as f64 })
}

// ---- 確認用：書いた動画を読み直す ----

/// 動画の中身（確認用）
#[derive(Debug, Default)]
pub struct Probe {
    pub width: u32,
    pub height: u32,
    /// 100 ナノ秒単位の長さ
    pub duration: i64,
    pub video_frames: u64,
    /// 各画面の時刻（100 ナノ秒単位）
    pub video_times: Vec<i64>,
    pub audio_samples: u64,
    pub audio_rate: u32,
    pub audio_peak: i32,
}

/// 動画を最後まで読んで、画面の数や音の長さを数える。`grab` 番目の画面を RGBA で返す。
pub fn probe(path: &Path, grab: Option<u64>) -> Result<(Probe, Option<Vec<u8>>), String> {
    let _session = MfSession::start()?;
    unsafe { probe_inner(path, grab).map_err(|e| err_text("動画を読めません", e)) }
}

unsafe fn probe_inner(path: &Path, grab: Option<u64>) -> WinResult<(Probe, Option<Vec<u8>>)> {
    let mut attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut attrs, 1)?;
    if let Some(a) = &attrs {
        a.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
    }
    let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), attrs.as_ref())?;
    let vs = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let aus = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
    let mut p = Probe::default();

    let vt = MFCreateMediaType()?;
    vt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    vt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
    reader.SetCurrentMediaType(vs, None, &vt)?;
    let cur = reader.GetCurrentMediaType(vs)?;
    let size = cur.GetUINT64(&MF_MT_FRAME_SIZE)?;
    p.width = (size >> 32) as u32;
    p.height = size as u32;
    let stride = cur.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or(p.width as i32 * 4);

    let at = MFCreateMediaType()?;
    at.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    at.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
    let has_audio = reader.SetCurrentMediaType(aus, None, &at).is_ok();
    if has_audio {
        let cur = reader.GetCurrentMediaType(aus)?;
        p.audio_rate = cur.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?;
    }

    let mut grabbed = None;
    loop {
        let mut flags = 0u32;
        let mut time = 0i64;
        let mut sample: Option<IMFSample> = None;
        reader.ReadSample(vs, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
        let Some(s) = sample else {
            continue;
        };
        if grab == Some(p.video_frames) {
            let buf = s.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(ptr, len as usize);
            let (w, h) = (p.width as usize, p.height as usize);
            let row = stride.unsigned_abs() as usize;
            let mut out = Vec::with_capacity(w * h * 4);
            for y in 0..h {
                let sy = if stride < 0 { h - 1 - y } else { y };
                for px in data[sy * row..sy * row + w * 4].chunks_exact(4) {
                    out.extend_from_slice(&[px[2], px[1], px[0], 255]);
                }
            }
            buf.Unlock()?;
            grabbed = Some(out);
        }
        p.video_times.push(time);
        p.video_frames += 1;
        p.duration = p.duration.max(time + s.GetSampleDuration().unwrap_or(0));
    }
    // 確認用。X68K_PROBE_WAV にファイル名を入れると、動画の音を WAV に取り出す。
    let wav_path = std::env::var("X68K_PROBE_WAV").ok();
    let mut wav: Option<Vec<u8>> = wav_path.as_ref().map(|_| Vec::new());
    if has_audio {
        loop {
            let mut flags = 0u32;
            let mut sample: Option<IMFSample> = None;
            reader.ReadSample(aus, 0, None, Some(&mut flags), None, Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            let Some(s) = sample else {
                continue;
            };
            let buf = s.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(ptr, len as usize);
            if let Some(w) = wav.as_mut() {
                w.extend_from_slice(data);
            }
            for v in data.chunks_exact(2) {
                p.audio_peak = p.audio_peak.max((i16::from_le_bytes([v[0], v[1]]) as i32).abs());
            }
            p.audio_samples += len as u64 / 4;
            buf.Unlock()?;
        }
    }
    if let (Some(path), Some(data)) = (wav_path, wav) {
        let mut out = wav_header(data.len() as u32).to_vec();
        out.extend_from_slice(&data);
        let _ = std::fs::write(path, out);
    }
    Ok((p, grabbed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_corners() {
        // 2×1 の絵：塗りつぶしの赤と、半分の濃さの白
        let s = |corner| Stamp { corner, w: 2, h: 1, rgba: vec![255, 0, 0, 255, 128, 128, 128, 128] };
        let (w, h) = (40, 30);
        for (corner, x, y) in [(1, 8, 8), (2, 30, 8), (3, 8, 21), (4, 30, 21)] {
            let mut rgb = vec![100u8; w * h * 3];
            draw_stamp(&mut rgb, w, h, &s(corner));
            let at = |x: usize, y: usize| &rgb[(y * w + x) * 3..][..3];
            assert_eq!(at(x, y), [255, 0, 0], "{corner}");
            assert_eq!(at(x + 1, y), [178; 3], "{corner}");
            assert_eq!(rgb.iter().filter(|&&v| v != 100).count(), 6, "{corner}");
        }
        // 絵より大きい、中身が足りない、大きさ 0 でも落ちない
        let mut rgb = vec![0u8; 10 * 4 * 3];
        draw_stamp(&mut rgb, 10, 4, &Stamp { corner: 4, w: 50, h: 50, rgba: vec![255; 50 * 50 * 4] });
        assert!(rgb.iter().all(|&v| v == 255));
        draw_stamp(&mut rgb, 10, 4, &Stamp { corner: 1, w: 9, h: 9, rgba: vec![] });
        draw_stamp(&mut [], 0, 0, &s(1));
    }

    #[test]
    fn scale_integer_is_exact() {
        // 256×256 → 1024×768 は横 4 倍・縦 3 倍。にじまずに、同じ色の四角になる。
        let (w, h) = (256usize, 256usize);
        let pix: Vec<u32> = (0..w * h).map(|i| ((i % w) as u32) | ((i / w) as u32) << 8 | 0xFF40_0000).collect();
        let mut out = Vec::new();
        Scaler::new(OUT_W, OUT_H).scale(w, h, &pix, &mut out);
        for y in 0..OUT_H {
            for x in 0..OUT_W {
                let o = &out[(y * OUT_W + x) * 3..][..3];
                assert_eq!(o, [(x / 4) as u8, (y / 3) as u8, 0x40], "{},{}", x, y);
            }
        }
    }

    #[test]
    fn scale_into_place() {
        let mut s = Scaler::new(OUT_W, OUT_H);
        let mut out = Vec::new();
        let pix = vec![0xFF_FF_FF_FFu32; 320 * 224];
        // 途中で場所や大きさが変わっても、その場所だけに描く
        for p in [[0.25f32, 0.125, 0.5, 0.75], crate::video::FULL, [0.0, 0.5, 0.75, 0.5], [0.25, 0.125, 0.5, 0.75]] {
            s.scale_at(320, 224, &pix, p, &mut out);
            assert_eq!(out.len(), OUT_W * OUT_H * 3);
            for y in 0..OUT_H {
                for x in 0..OUT_W {
                    let (fx, fy) = (x as f32 / OUT_W as f32, y as f32 / OUT_H as f32);
                    let inside = fx >= p[0] && fx < p[0] + p[2] && fy >= p[1] && fy < p[1] + p[3];
                    assert_eq!(out[(y * OUT_W + x) * 3], if inside { 255 } else { 0 }, "{:?} {} {}", p, x, y);
                }
            }
        }
    }

    #[test]
    fn scale_keeps_flat_colors() {
        // どんな倍率でも、単色は単色のまま（重みの合計が 1 になっている）
        for (w, h) in [(768usize, 512usize), (512, 240), (384, 256), (1024, 1024), (640, 480)] {
            let pix = vec![0xFF_C8_64_FFu32; w * h];
            let mut out = Vec::new();
            Scaler::new(OUT_W, OUT_H).scale(w, h, &pix, &mut out);
            assert!(out.chunks_exact(3).all(|p| p == [0xFF, 0x64, 0xC8]), "{}x{}", w, h);
        }
    }

    #[test]
    fn wav_file() {
        let dir = std::env::temp_dir().join("x680x0-test");
        let path = dir.join(format!("wav-{}.wav", std::process::id()));
        let mut w = WavWriter::start(&path, true).unwrap();
        // 1 秒分の 1kHz（62.5kHz で 62500 組）
        let src: Vec<i16> = (0..62_500).flat_map(|i| {
            let v = ((i as f64 * 1000.0 * std::f64::consts::TAU / 62_500.0).sin() * 10000.0) as i16;
            [v, -v]
        }).collect();
        for part in src.chunks(250) {
            w.push(part).unwrap();
        }
        let secs = w.finish().unwrap();
        assert!((secs - 1.0).abs() < 0.001, "{}", secs);
        let data = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(&data[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize, data.len() - 8);
        assert_eq!(u32::from_le_bytes(data[40..44].try_into().unwrap()) as usize, data.len() - 44);
        assert_eq!(u32::from_le_bytes(data[24..28].try_into().unwrap()), 48_000);
        // 左右は逆の符号で、振幅は元とほぼ同じ
        let pcm: Vec<i16> = data[44..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        let peak = pcm.chunks_exact(2).skip(100).map(|p| p[0].abs()).max().unwrap();
        assert!((9000..=10100).contains(&peak), "{}", peak);
        assert!(pcm.chunks_exact(2).skip(100).all(|p| (p[0] as i32 + p[1] as i32).abs() <= 1));
        // 1kHz なら、符号の変わり目は 1 秒に約 2000 回（出始めの、0 と -1 を行き来するごく小さな波は数えない）
        let zc = pcm.chunks_exact(2).skip(100).map(|p| p[0]).collect::<Vec<_>>().windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
        assert!((1990..=2010).contains(&zc), "{}", zc);
    }

    #[test]
    fn nv12_levels() {
        let mut out = Vec::new();
        rgb_to_nv12(&[255u8; 4 * 2 * 3], 4, 2, &mut out);
        assert_eq!(out, [235, 235, 235, 235, 235, 235, 235, 235, 128, 128, 128, 128]);
        rgb_to_nv12(&[0u8; 4 * 2 * 3], 4, 2, &mut out);
        assert_eq!(out, [16, 16, 16, 16, 16, 16, 16, 16, 128, 128, 128, 128]);
        let red: Vec<u8> = [255u8, 0, 0].repeat(8);
        rgb_to_nv12(&red, 4, 2, &mut out);
        assert_eq!(&out[..8], [63; 8]);
        assert_eq!(&out[8..], [102, 240, 102, 240]);
    }
}
