//! 画面なしで動かして確かめるための実行ファイル。
//! 使い方: headless <BIOS フォルダ> <出力 PNG> [--frames N] [--model x68000|xvi|compact] [--fd0 path] [--hd path]
//!                  [--trace] [--keys "フレーム:コード,..."] [--shots N]
//!
//! ステートセーブの確認用:
//!   --save-state "フレーム:パス"  そのフレームの終わり（0 なら実行前）にステートを書き出す。複数指定できる。
//!   --load-state パス             起動後すぐに読み込んでから実行を始める（読み込み後のフレーム数は 0 から数える）
//!   --pre-frames N                --load-state の前に、いまの設定のまま N フレーム動かしておく（フレーム数には数えない）
//!   --pre-type "フレーム:文字列"  --pre-frames のあいだに打つキー
//!   --wav-skip N                  --wav に、最初の N フレームの音を入れない
//!   --rtc UNIX秒                  時計を PC からではなく「この時刻 + 本体が動いた時間」にする（毎回同じ結果にするため）
//!   --state-info パス             ステートの先頭の情報（機種などの設定と、フロッピーのパス）を表示する
//!   --state-bench N               実行後に、ステートの保存と読み込みを N 回ずつ行って時間を出す
//!   --state-bench-fill            その前に、メモリを乱数で埋める（圧縮が効かない、いちばん遅い場合を見る）

use std::path::{Path, PathBuf};
use x68k::bus::{Config, Model};
use x68k::machine::{load_roms, Machine};

fn save_png(path: &Path, w: usize, h: usize, px: &[u32]) {
    if w == 0 || h == 0 {
        eprintln!("画面サイズが 0 です");
        return;
    }
    let file = std::fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().unwrap();
    let mut bytes = Vec::with_capacity(w * h * 4);
    for p in px {
        bytes.extend_from_slice(&p.to_le_bytes());
    }
    wr.write_image_data(&bytes).unwrap();
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> isize;
    fn SuspendThread(h: isize) -> u32;
    fn ResumeThread(h: isize) -> u32;
    fn GetThreadContext(h: isize, ctx: *mut u8) -> i32;
    fn GetModuleHandleW(name: *const u16) -> usize;
}

#[repr(C, align(16))]
struct Ctx([u8; 1232]);

/// 計測用：主スレッドの命令ポインタを一定間隔で拾って、番地ごとの回数をファイルに出す（環境変数 X68K_RIP に出力先）。
/// シンボルを残してビルドした実行ファイルと突き合わせると、どの関数で時間を使っているかが分かる。
fn rip_sampler(out: String) {
    let tid = unsafe { GetCurrentThreadId() };
    std::thread::spawn(move || unsafe {
        let h = OpenThread(0x0002 | 0x0008 | 0x0040, 0, tid);
        let base = GetModuleHandleW(std::ptr::null());
        let mut hist: std::collections::HashMap<u64, u32> = std::collections::HashMap::new();
        let mut n = 0u64;
        let t0 = std::time::Instant::now();
        let mut last = 0u64;
        loop {
            std::thread::sleep(std::time::Duration::from_micros(300));
            let mut c = Ctx([0; 1232]);
            c.0[0x30..0x34].copy_from_slice(&0x0010_0001u32.to_le_bytes());
            SuspendThread(h);
            let ok = GetThreadContext(h, c.0.as_mut_ptr());
            ResumeThread(h);
            if ok != 0 {
                let rip = u64::from_le_bytes(c.0[0xF8..0x100].try_into().unwrap());
                *hist.entry(rip.wrapping_sub(base as u64)).or_insert(0) += 1;
                n += 1;
            }
            let el = t0.elapsed().as_secs();
            if el != last {
                last = el;
                let mut v: Vec<_> = hist.iter().collect();
                v.sort();
                let mut t = format!("samples {}\n", n);
                for (a, k) in v {
                    t.push_str(&format!("{:x} {}\n", a, k));
                }
                let _ = std::fs::write(&out, t);
            }
        }
    });
}

fn main() {
    if let Ok(p) = std::env::var("X68K_RIP") {
        rip_sampler(p);
    }
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 3 && args[1] == "--probe" {
        // 録画した動画の確認。「--probe 動画 [画面の番号 出力.png]」
        let grab = args.get(3).and_then(|s| s.parse::<u64>().ok());
        match x68k::record::probe(Path::new(&args[2]), grab) {
            Ok((p, img)) => {
                let gaps: Vec<i64> = p.video_times.windows(2).map(|w| w[1] - w[0]).collect();
                let (min, max) = (gaps.iter().min().copied().unwrap_or(0), gaps.iter().max().copied().unwrap_or(0));
                println!(
                    "probe: {}x{} 長さ {:.3} 秒、画面 {} 枚（間隔 {:.2}〜{:.2} ミリ秒）、音 {} サンプル（{} Hz、{:.3} 秒、最大 {}）",
                    p.width,
                    p.height,
                    p.duration as f64 / 1e7,
                    p.video_frames,
                    min as f64 / 1e4,
                    max as f64 / 1e4,
                    p.audio_samples,
                    p.audio_rate,
                    p.audio_samples as f64 / p.audio_rate.max(1) as f64,
                    p.audio_peak
                );
                if let (Some(img), Some(out)) = (img, args.get(4)) {
                    let px: Vec<u32> = img.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
                    save_png(Path::new(out), p.width as usize, p.height as usize, &px);
                }
            }
            Err(e) => println!("probe: {}", e),
        }
        return;
    }
    if args.len() < 3 {
        eprintln!("usage: headless <bios dir> <out.png> [options]");
        return;
    }
    let bios = PathBuf::from(&args[1]);
    let out = PathBuf::from(&args[2]);
    let mut frames = 300u32;
    let mut stock_rom = false;
    let mut wait_loop = false;
    let mut sprite_limit = true;
    let mut adpcm_double = false;
    let mut fd_real = false;
    let mut sram_64k = false;
    let (mut score_log, mut score_hash) = (false, 0u64);
    let mut pass_pc = 0u32;
    let mut model = Model::X68000;
    let mut clock_mhz = 0u32;
    let mut dumps: Vec<(u32, u32)> = Vec::new();
    let mut sram_pokes: Vec<(u64, usize, u8)> = Vec::new();
    let mut joys: Vec<(u32, usize, u8)> = Vec::new();
    let mut cybers: Vec<(u32, [u8; 3], u16)> = Vec::new();
    let mut ejects: Vec<(u32, usize)> = Vec::new();
    let mut resets: Vec<u32> = Vec::new();
    let mut cd_id: Option<usize> = None;
    let mut fdlog_from: Option<u32> = None;
    let mut pool: std::collections::VecDeque<PathBuf> = std::collections::VecDeque::new();
    let mut autoswap = false;
    let mut no_auto_wp = false;
    let mut manual_inserts: Vec<(u32, usize, usize)> = Vec::new();
    let mut boot_dev: Option<(u32, u16)> = None;
    let mut pchist: (usize, u32) = (0, 0);
    let mut pchist_from = 0u32;
    let mut brk: Vec<u32> = Vec::new();
    let mut exclog = false;
    // --peek 番地,バイト数（16 進。番地に sp と書くとそのときの A7）：--brk に当たった瞬間のメモリを残す
    let mut peeks: Vec<(u32, u32)> = Vec::new();
    let mut wp = [false; 2];
    let mut auto_input: Option<u32> = None;
    let mut summary: Option<PathBuf> = None;
    let mut mice: Vec<(u32, i32, i32)> = Vec::new();
    let mut midi_ins: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut mbtns: Vec<(u32, u8)> = Vec::new();
    let mut fd0: Option<PathBuf> = None;
    let mut fd1: Option<PathBuf> = None;
    let mut hd: Option<PathBuf> = None;
    let mut hd_id = 0usize;
    let mut sram_file: Option<Vec<u8>> = None;
    let mut cd: Option<String> = None;
    let mut scsi_log = false;
    let mut trace = false;
    let mut regs = false;
    let mut fdlog = false;
    let mut keys: Vec<(u32, u8, bool)> = Vec::new();
    let mut boot_key: Option<(u8, u32)> = None;
    let mut boot_auto = false;
    let mut fhash: Option<PathBuf> = None;
    let mut shots = 0u32;
    let mut mo: Option<PathBuf> = None;
    let mut ram = 4usize;
    let mut scsi_ext = false;
    let mut hostfs: Vec<PathBuf> = Vec::new();
    let mut hostfs_ro = false;
    let mut fpu = false;
    let mut mmu = false;
    let mut fc2_cut = false;
    let mut net = false;
    let mut polyphon = false;
    let mut rsmidi = false;
    let mut mercury = false;
    let mut accel = x68k::bus::Accel::None;
    let mut himem: usize = 0;
    let mut rewind_test = 0.0f64;
    let mut rewind_files: Vec<String> = Vec::new();
    let mut midi = false;
    let mut wav: Option<PathBuf> = None;
    let mut record: Option<(u32, PathBuf)> = None;
    let mut fit_shot: Option<PathBuf> = None;
    let mut save_states: Vec<(u32, PathBuf)> = Vec::new();
    let mut load_state: Option<PathBuf> = None;
    let mut pre_frames = 0u32;
    let mut pre_keys: Vec<(u32, u8, bool)> = Vec::new();
    let mut wav_skip = 0u32;
    let mut rtc_fixed: Option<i64> = None;
    let mut state_bench = 0u32;
    let mut state_bench_fill = false;
    // "フレーム:文字列" を、キーの押し・離しの予定にする。\n は Enter。
    fn type_keys(arg: &str, keys: &mut Vec<(u32, u8, bool)>) {
        let (f, text) = arg.split_once(':').unwrap();
        let mut f: u32 = f.parse().unwrap();
        let text = text.replace("\\n", "\n");
        for ch in text.chars() {
            // U+E000 ＋キーコードの文字は、そのキーをそのまま押す（ESC やファンクションキーなど）
            let raw = (ch as u32).checked_sub(0xE000).filter(|&c| c < 0x80).map(|c| (c as u8, false));
            if let Some((code, shift)) = raw.or_else(|| x68k::keyboard::ascii_to_key(ch)) {
                if shift {
                    keys.push((f, 0x70, true));
                }
                keys.push((f + 1, code, true));
                keys.push((f + 4, code, false));
                if shift {
                    keys.push((f + 5, 0x70, false));
                }
            }
            f += 7;
        }
    }
    let mut i = 3;
    while i < args.len() {
        match args[i].as_str() {
            "--frames" => {
                frames = args[i + 1].parse().unwrap();
                i += 1;
            }
            "--model" => {
                model = match args[i + 1].as_str() {
                    "xvi" => Model::Xvi,
                    "compact" => Model::Compact,
                    "x68030" => Model::X68030,
                    _ => Model::X68000,
                };
                i += 1;
            }
            "--fd0" => {
                fd0 = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--fd1" => {
                fd1 = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--pool" => {
                // 自動の入れ替えで使う、ドライブに入っていないディスク（何度でも指定できる）
                pool.push_back(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--wp" => {
                // 「ドライブ番号」。そのドライブのディスクを書き込み禁止にする（自動の入れ替えで入れたものにも効く）
                if let Ok(d) = args[i + 1].parse::<usize>() {
                    wp[d & 1] = true;
                }
                i += 1;
            }
            "--exclog" => {
                // 例外（バス・アドレス・不正命令・0 除算・A ライン・形式エラーなど）を、起きたフレームと番地つきで最後に出す
                exclog = true;
            }
            "--peek" => {
                if let Some(v) = args.get(i + 1) {
                    let mut it = v.split(',');
                    let a = it.next().unwrap_or("0");
                    let a = if a == "sp" { 0xFFFF_FFFF } else { u32::from_str_radix(a, 16).unwrap_or(0) };
                    let n = it.next().and_then(|x| u32::from_str_radix(x, 16).ok()).unwrap_or(16);
                    peeks.push((a, n));
                }
                i += 1;
            }
            "--brk" => {
                // 番地（16 進、コンマ区切り）を通る直前のレジスタを記録する。--pchist と一緒に使う
                i += 1;
                if let Some(v) = args.get(i) {
                    brk = v.split(',').filter_map(|x| u32::from_str_radix(x, 16).ok()).collect();
                }
            }
            "--pchist" => {
                // 「件数,ベクタ」。そのベクタの例外が起きるまでの命令のアドレスを、終了時に出す（ベクタ 0 なら最後まで）
                // 3 つ目に「開始フレーム」を書くと、そのフレームより前の例外では止めない（起動時の正常なバスエラーを飛ばす）
                let v: Vec<&str> = args[i + 1].split(',').collect();
                if v.len() >= 2 {
                    pchist = (v[0].parse().unwrap_or(0), v[1].parse().unwrap_or(0));
                    pchist_from = v.get(2).and_then(|x| x.parse().ok()).unwrap_or(0);
                }
                i += 1;
            }
            "--insert" => {
                // 「フレーム:ドライブ:番号」。そのフレームで、ドライブのディスクを番号（1 から）のものに差し替える
                let v: Vec<&str> = args[i + 1].split(':').collect();
                if v.len() == 3 {
                    manual_inserts.push((v[0].parse().unwrap_or(0), v[1].parse().unwrap_or(0), v[2].parse().unwrap_or(0)));
                }
                i += 1;
            }
            "--boot" => {
                // 「フレーム:値」。そのフレームで SRAM の起動装置（$ED0018。16 進 4 桁、8000 なら SASI の HD0）を書き換えてリセットする
                let v: Vec<&str> = args[i + 1].split(':').collect();
                if v.len() == 2 {
                    boot_dev = Some((v[0].parse().unwrap_or(0), u16::from_str_radix(v[1], 16).unwrap_or(0)));
                }
                i += 1;
            }
            "--autoswap" => autoswap = true,
            // 読まずに排出されても、書き込み禁止を切り替えて入れ直さない（切り替えが要るかを確かめるとき）
            "--no-auto-wp" => no_auto_wp = true,
            "--auto-input" => {
                // このフレームから、ボタンとキーを順番に押していく
                auto_input = args[i + 1].parse().ok();
                i += 1;
            }
            "--summary" => {
                summary = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--cd-id" => {
                // CD ドライブの SCSI の ID。8 なら付けない
                cd_id = args[i + 1].parse().ok();
                i += 1;
            }
            "--reset-at" => {
                // 「フレーム,フレーム…」。その時点で本体の「リセット」と同じことをする（メモリの中身は残る）
                resets = args[i + 1].split(',').filter_map(|v| v.parse().ok()).collect();
                i += 1;
            }
            "--eject" => {
                // 「フレーム:ドライブ」。その時点でフロッピーを抜く。
                let (f, d) = args[i + 1].split_once(':').unwrap();
                ejects.push((f.parse().unwrap(), d.parse().unwrap()));
                i += 1;
            }
            "--hd" => {
                hd = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--cd" => {
                // CD-ROM のイメージ（ISO、BIN、CUE）か、"E:" の形のドライブ名
                cd = Some(args[i + 1].clone());
                i += 1;
            }
            "--mo" => {
                // MO のイメージ。無いファイルなら空のドライブ
                mo = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--scsilog" => scsi_log = true,
            "--hd-id" => {
                // --hd をつなぐ SCSI の ID（SASI のポートならドライブの番号）
                hd_id = args[i + 1].parse().unwrap_or(0);
                i += 1;
            }
            "--sram-file" => {
                // この SRAM の中身で始める（書き戻さない）
                sram_file = std::fs::read(&args[i + 1]).ok();
                i += 1;
            }
            "--record" => {
                // 「フレーム:ファイル」。その時点から最後まで録画する。
                if let Some((f, p)) = args[i + 1].split_once(':') {
                    record = Some((f.parse().unwrap_or(0), PathBuf::from(p)));
                }
                i += 1;
            }
            "--fit-shot" => {
                // 最後の画面を、4:3 に引き伸ばしたスクリーンショットとしても書く
                fit_shot = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--ram" => {
                ram = args[i + 1].parse().unwrap();
                i += 1;
            }
            "--wav" => {
                wav = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--sram" => {
                // 「フレーム:番地:値」（番地と値は 16 進）。その時点で SRAM の 1 バイトを書き換えてリセットする。
                let v: Vec<&str> = args[i + 1].split(':').collect();
                sram_pokes.push((v[0].parse().unwrap(), usize::from_str_radix(v[1], 16).unwrap(), u8::from_str_radix(v[2], 16).unwrap()));
                i += 1;
            }
            "--dump" => {
                // 終了時にメモリを 16 進で出す。「アドレス,バイト数」（16 進）
                if let Some((a, n)) = args[i + 1].split_once(',') {
                    dumps.push((u32::from_str_radix(a, 16).unwrap_or(0), u32::from_str_radix(n, 16).unwrap_or(0)));
                }
                i += 1;
            }
            "--cyber" => {
                // 「フレーム:左右,上下,スロットル,ボタン」（16 進）。ポート 1 をサイバースティック（アナログ）にして、その時点から状態を変える。
                let (f, rest) = args[i + 1].split_once(':').unwrap();
                let v: Vec<u16> = rest.split(',').map(|s| u16::from_str_radix(s, 16).unwrap()).collect();
                cybers.push((f.parse().unwrap(), [v[0] as u8, v[1] as u8, v[2] as u8], v[3]));
                i += 1;
            }
            "--joy" => {
                // 「フレーム:ポート,16進」。その時点からジョイスティックの状態（押すと 0）を変える。
                let (f, rest) = args[i + 1].split_once(':').unwrap();
                let (port, v) = rest.split_once(',').unwrap();
                joys.push((f.parse().unwrap(), port.parse().unwrap(), u8::from_str_radix(v, 16).unwrap()));
                i += 1;
            }
            "--mouse" => {
                // 「フレーム:dx,dy」。その時点でマウスを動かす。
                let (f, rest) = args[i + 1].split_once(':').unwrap();
                let (dx, dy) = rest.split_once(',').unwrap();
                mice.push((f.parse().unwrap(), dx.parse().unwrap(), dy.parse().unwrap()));
                i += 1;
            }
            "--mbtn" => {
                // 「フレーム:ボタン」。その時点からマウスのボタンの状態を変える（1 = 左、2 = 右、3 = 両方、0 = 離す）。
                let (f, b) = args[i + 1].split_once(':').unwrap();
                mbtns.push((f.parse().unwrap(), b.parse().unwrap()));
                i += 1;
            }
            "--clock" => {
                clock_mhz = args[i + 1].parse().unwrap_or(0);
                i += 1;
            }
            "--trace" => trace = true,
            "--regs" => regs = true,
            "--fdlog-from" => {
                // このフレームから FDC の記録を取り始める（それまでの分は捨てる）
                fdlog_from = args[i + 1].parse().ok();
                i += 1;
            }
            "--fdlog" => fdlog = true,
            "--scsi" => scsi_ext = true,
            "--hostfs" => {
                // ホストのフォルダを Human68k のドライブとして見せる（WindrvXM）。複数指定できる。
                hostfs.push(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--hostfs-ro" => hostfs_ro = true,
            "--fpu" => fpu = true,
            "--mmu" => mmu = true,
            // FC2 ピンをカットした状態（ユーザーモードでもスーパーバイザ領域を読み書きできる）
            // 060turbo で、互換モードのときと同じく X68030 本体の ROM を使う
            "--stock-rom" => stock_rom = true,
            // 空ループを 10MHz の速さに合わせる
            "--wait-loop" => wait_loop = true,
            // スプライトの枚数の制限（1 ラスタ 32 枚）を外す
            "--no-sprite-limit" => sprite_limit = false,
            "--adpcm-double" => adpcm_double = true,
            "--fd-real" => fd_real = true,
            "--sram64k" => sram_64k = true,
            "--score-log" => score_log = true,
            "--pass-log" => {
                // この番地（16 進）を通った時刻を、マイクロ秒で終了時に出す
                pass_pc = u32::from_str_radix(&args[i + 1], 16).unwrap_or(0);
                i += 1;
            }
            "--fc2cut" => fc2_cut = true,
            // イーサネットボード（Neptune-X）と内蔵の中継
            "--net" => net = true,
            // サブ MPU ボード POLYPHON（BIOS フォルダの U17-EPROM.ROM が要る）
            "--polyphon" => polyphon = true,
            "--rsmidi" => rsmidi = true,
            "--mercury" => mercury = true,
            "--accel" => {
                // xellent30（X68000・XVI・Compact）、040turbo・060turbo（X68030）
                accel = match args[i + 1].as_str() {
                    "xellent30" => x68k::bus::Accel::Xellent30,
                    "040turbo" => x68k::bus::Accel::Turbo040,
                    "060turbo" => x68k::bus::Accel::Turbo060,
                    _ => x68k::bus::Accel::None,
                };
                i += 1;
            }
            // 巻き戻しの確認で、中身も比べるファイル（つないだハードディスクのイメージなど）
            "--rewind-file" => {
                rewind_files.push(args[i + 1].clone());
                i += 1;
            }
            "--rewind-test" => {
                rewind_test = args[i + 1].parse().unwrap_or(0.0);
                i += 1;
            }
            "--himem" => {
                // 060turbo のローカルメモリ（MB）
                himem = args[i + 1].parse().unwrap_or(0);
                i += 1;
            }
            "--midi" => midi = true,
            "--midi-in" => {
                // 「フレーム:16 進」。その時点で MIDI IN（MIDI ボードと RS-MIDI）へデータを流す
                let (f, d) = args[i + 1].split_once(':').unwrap();
                midi_ins.push((f.parse().unwrap(), (0..d.len() / 2).map(|k| u8::from_str_radix(&d[k * 2..k * 2 + 2], 16).unwrap()).collect()));
                i += 1;
            }
            "--shots" => {
                shots = args[i + 1].parse().unwrap();
                i += 1;
            }
            "--type" => {
                // "フレーム:文字列"。\n は Enter。複数指定できる。
                type_keys(&args[i + 1], &mut keys);
                i += 1;
            }
            "--pre-type" => {
                type_keys(&args[i + 1], &mut pre_keys);
                i += 1;
            }
            "--save-state" => {
                let (f, p) = args[i + 1].split_once(':').unwrap();
                save_states.push((f.parse().unwrap(), PathBuf::from(p)));
                i += 1;
            }
            "--load-state" => {
                load_state = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--pre-frames" => {
                pre_frames = args[i + 1].parse().unwrap();
                i += 1;
            }
            "--wav-skip" => {
                wav_skip = args[i + 1].parse().unwrap();
                i += 1;
            }
            "--rtc" => {
                rtc_fixed = args[i + 1].parse().ok();
                i += 1;
            }
            "--state-bench" => {
                state_bench = args[i + 1].parse().unwrap();
                i += 1;
            }
            "--state-bench-fill" => state_bench_fill = true,
            "--cd-info" => {
                // CD のイメージを開き、大きさと ISO 9660 のボリューム名、先頭と末尾のセクタが読めるかを表示する
                match x68k::cdrom::CdMedia::open(&args[i + 1]) {
                    Ok(mut cd) => {
                        let blocks = cd.sectors;
                        let mut b = vec![0u8; 2048];
                        let pvd = cd.read(16, 1, &mut b);
                        let iso = pvd && &b[1..6] == b"CD001";
                        let vol = String::from_utf8_lossy(&b[40..72]).trim().to_string();
                        let size = u32::from_le_bytes([b[80], b[81], b[82], b[83]]);
                        let mut z = vec![0u8; 2048];
                        let first = cd.read(0, 1, &mut z);
                        let boot = &z[0..8] == b"X68SCSI1";
                        let last = cd.read(blocks.saturating_sub(1), 1, &mut z);
                        // ISO 9660 の中身の最後のセクタ（イメージの末尾に余白があることがある）
                        let last_iso = iso && size > 0 && cd.read(size - 1, 1, &mut z);
                        println!("cd-info: blocks={} iso9660={} volume={:?} volsize={} first={} last={} last_iso={} boot={}", blocks, iso, vol, size, first, last, last_iso, boot);
                    }
                    Err(e) => println!("cd-info: error {}", e),
                }
                i += 1;
            }
            "--state-info" => {
                // ステートの先頭の情報だけを表示する
                match std::fs::read(&args[i + 1]).map_err(|e| e.to_string()).and_then(|d| x68k::machine::state_info(&d)) {
                    Ok(info) => println!("state-info: {:?} fd0={:?} fd1={:?}", info.config, info.fd[0], info.fd[1]),
                    Err(e) => println!("state-info: {}", e),
                }
                i += 1;
            }
            // 互換モードのキー（16 進）を、起動からディスクの命令が N 回済むまで押したままにする：--boot-key 59:N
            "--boot-key" if args[i + 1] == "auto" => {
                // 画面のある本体の「互換モード：自動」と同じ決め方（下で、入れたディスクから決める）
                boot_auto = true;
                i += 1;
            }
            "--fhash" => {
                // 1 コマごとの画面の指紋と、6 コマごとの小さな絵を書き出す（機種どうしの進み方を比べる試験用）
                fhash = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--boot-key" => {
                let (c, n) = args[i + 1].split_once(':').unwrap();
                boot_key = Some((u8::from_str_radix(c, 16).unwrap(), n.parse().unwrap()));
                i += 1;
            }
            "--keys" => {
                // "フレーム:コード[:押している長さ]" をカンマ区切りで。長さを省くと 4 フレーム後に離す。
                for part in args[i + 1].split(',') {
                    let mut it = part.split(':');
                    let f: u32 = it.next().unwrap().parse().unwrap();
                    let c = u8::from_str_radix(it.next().unwrap(), 16).unwrap();
                    let len: u32 = it.next().and_then(|v| v.parse().ok()).unwrap_or(4);
                    keys.push((f, c, true));
                    keys.push((f + len, c, false));
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    let roms = match load_roms(&bios, model, accel) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{}", e);
            return;
        }
    };
    let clock = if clock_mhz == 0 { accel.default_clock_hz(model) } else { clock_mhz * 1_000_000 };
    let cfg = Config { model, ram_mb: ram, clock_hz: clock, midi, fpu, scsi_ext, mmu, accel, himem_mb: himem };
    // 環境変数 X68K_SRAM に SRAM のファイルを指定すると、その中身で始める（動作確認用）
    let sram0 = std::env::var("X68K_SRAM").ok().and_then(|p| std::fs::read(p).ok()).filter(|d| d.len() == 0x4000);
    let mut sram = sram_file.or(sram0);
    if sram_64k {
        sram.get_or_insert_with(Vec::new).resize(x68k::bus::SRAM_SIZE_64K, 0);
    }
    let mut m = Machine::new(cfg, roms, sram);
    m.wait_loop = wait_loop;
    m.bus.video.sprite_limit = sprite_limit;
    m.bus.adpcm.double = adpcm_double;
    m.bus.fdc.real_speed = fd_real;
    if stock_rom && m.bus.use_stock_rom(true) {
        m.reset();
    }
    m.bus.fc2_cut = fc2_cut && (model == Model::X68030 || accel == x68k::bus::Accel::Xellent30);
    m.bus.net.enabled = net;
    m.bus.scc.rsmidi = rsmidi;
    m.bus.mercury.set_enabled(mercury, m.bus.now);
    let mercury_dbg = mercury;
    if polyphon && !m.bus.set_polyphon(true) {
        eprintln!("U17-EPROM.ROM が無いので、POLYPHON ボードは使えません");
    }
    let nat = net.then(x68k::nat::Nat::start);
    m.bus.rtc.fixed = rtc_fixed;
    if !hostfs.is_empty() {
        m.bus.hostfs.set_roots(hostfs, hostfs_ro);
        m.bus.hostfs.trace = true;
    }
    m.bus.trace = trace;
    m.bus.fdc.trace = trace || fdlog;
    m.bus.fpu.trace = trace;
    m.bus.spc_in.trace = trace || scsi_log;
    m.bus.spc_ex.trace = trace || scsi_log;
    if let Some(p) = fd0 {
        if let Err(e) = m.insert_floppy(0, &p) {
            eprintln!("{}", e);
        }
    }
    if let Some(p) = fd1 {
        if let Err(e) = m.insert_floppy(1, &p) {
            eprintln!("{}", e);
        }
    }
    if boot_auto && model == Model::X68030 {
        use x68k::compat;
        let mut key = None;
        for d in 0..2 {
            let Some(disk) = m.bus.fdc.disk_mut(d) else { continue };
            let mask = match compat::lookup(disk.content_hash()) {
                Some(i) => i.advice(None),
                None if d == 0 => disk.human_version().filter(|v| v.0 < 3).map(|_| compat::XF5),
                None => None,
            };
            key = match mask {
                Some(compat::XF5) => Some(0x59),
                Some(compat::XF4) => Some(0x58),
                Some(compat::XF3) => Some(0x57),
                _ => None,
            };
            if key.is_some() {
                break;
            }
        }
        println!("boot-key auto: {:02X?}", key);
        boot_key = key.map(|k| (k, 4));
        m.wait_loop = key.is_some();
        if m.bus.use_stock_rom(key.is_some()) {
            m.reset();
        }
    }
    if let Some(p) = hd {
        // SASI 用のイメージ（HDF）は SASI のドライブ 0 に、それ以外は SCSI の ID 0 につなぐ
        let r = if x68k::sasi::is_sasi_image(&p) { m.attach_sasi(hd_id, &p) } else { m.attach_scsi(hd_id, &p) };
        if let Err(e) = r {
            eprintln!("{}", e);
        }
        m.bus.sasi.trace = trace || scsi_log;
    }
    match cd_id {
        None => {
            m.attach_cd_drive();
        }
        // CD なし
        Some(8) => {}
        Some(n) => {
            m.attach_cd_drive_at(n);
        }
    }
    if let Some(spec) = cd {
        if let Err(e) = m.insert_cd(&spec, false) {
            eprintln!("{}", e);
        }
    }
    if cd_id.is_none() {
        m.place_cd();
    }
    if let Some(p) = mo {
        eprintln!("mo: ID {:?}", m.attach_mo_drive());
        if p.is_file() {
            if let Err(e) = m.set_mo(Some(&p), false) {
                eprintln!("mo: {}", e);
            }
        }
    }
    // ステートを読み込む前に、別の状態にしておく（古い状態が残らないことの確認用）
    for f in 0..pre_frames {
        for &(kf, code, down) in &pre_keys {
            if kf == f {
                let now = m.bus.now;
                m.bus.keyboard.key(code, down, now);
            }
        }
        m.run_frame();
        m.bus.audio.clear();
        m.bus.midi.out.clear();
        if let Some(n) = &nat {
            n.pump(&mut m.bus.net);
        }
    }
    if pre_frames > 0 {
        println!("pre: {} frames, pc={:06X}, fd0={:?}", pre_frames, m.cpu.pc, m.floppy_path(0));
    }
    if let Some(p) = &load_state {
        match std::fs::read(p) {
            Ok(data) => {
                let t = std::time::Instant::now();
                match m.load_state(&data) {
                    Ok(notes) => {
                        println!("load-state: {} ({} バイト) を {:.1}ms で読み込みました", p.display(), data.len(), t.elapsed().as_secs_f64() * 1e3);
                        for n in notes {
                            println!("load-state: 注意: {}", n);
                        }
                        println!("load-state: 読み込み後のドライブ 0 = {:?}、ドライブ 1 = {:?}", m.floppy_path(0), m.floppy_path(1));
                    }
                    Err(e) => println!("load-state: 読み込めません: {}", e),
                }
            }
            Err(e) => println!("load-state: {}: {}", p.display(), e),
        }
        // 読み込み時に足される MIDI の消音は、数に入れない
        m.bus.midi.out.clear();
    }
    let save_at = |m: &Machine, f: u32| {
        for (at, p) in &save_states {
            if *at == f {
                let t = std::time::Instant::now();
                let data = m.save_state();
                let ms = t.elapsed().as_secs_f64() * 1e3;
                match std::fs::write(p, &data) {
                    Ok(()) => println!(
                        "save-state: フレーム {} で {} に {} バイト（保存 {:.1}ms）{}{}{}{}",
                        f,
                        p.display(),
                        data.len(),
                        ms,
                        if m.bus.fdc.event_at != u64::MAX { " [FDC 動作中]" } else { "" },
                        if m.bus.dmac.ch[0].active() { " [FD の DMA 転送中]" } else { "" },
                        if m.bus.spc_in.busy() || m.bus.spc_ex.busy() { " [SCSI コマンドの途中]" } else { "" },
                        if m.bus.adpcm.playing { " [ADPCM 再生中]" } else { "" },
                    ),
                    Err(e) => println!("save-state: {}: {}", p.display(), e),
                }
            }
        }
    };
    for d in 0..2 {
        if wp[d] {
            if let Some(disk) = m.bus.fdc.disk_mut(d) {
                disk.write_protect = true;
            }
        }
    }
    m.cpu.exc_log_on = exclog;
    m.pass_pc = pass_pc;
    if pchist.0 > 0 {
        m.cpu.hist = vec![0; pchist.0];
        m.cpu.hist_stop = if pchist_from > 0 { 0 } else { pchist.1 };
        m.cpu.brk_pc = brk.clone();
        m.cpu.brk_peek = peeks.clone();
    }
    // 自動の入れ替えのための記録
    fn disk_label(p: &Path) -> String {
        p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
    // 全部のディスク（--fd0、--fd1、--pool の順）と、各ドライブに入っているものの番号
    let mut all_disks: Vec<PathBuf> = Vec::new();
    let mut in_drive: [Option<usize>; 2] = [None, None];
    for d in 0..2 {
        if let Some(p) = m.floppy_path(d) {
            in_drive[d] = Some(all_disks.len());
            all_disks.push(p);
        }
    }
    all_disks.extend(pool.iter().cloned());
    let mut last_in: [Option<usize>; 2] = in_drive;
    let mut disk_wp: Vec<bool> = vec![false; all_disks.len()];
    let mut wp_tried: Vec<bool> = vec![false; all_disks.len()];
    let mut ins_frame: [u32; 2] = [0; 2];
    let mut ins_stat: [u32; 2] = [0; 2];

    let mut swap_at: [Option<u32>; 2] = [None, None];
    let mut swap_log: Vec<String> = Vec::new();
    let mut inserts = 0u32;
    let mut stall_hash = 0u64;
    let mut stall_since = 0u32;
    let mut stall_swaps = 0u32;
    let mut exc_boot = [0u32; 16];
    let mut shot_hashes: Vec<u64> = Vec::new();
    let mut fh_prev: Vec<u32> = Vec::new();
    let (mut fh_log, mut fh_small): (Vec<u8>, Vec<u8>) = (Vec::new(), Vec::new());
    save_at(&m, 0);
    let t0 = std::time::Instant::now();
    let now0 = m.bus.now;
    let gv_log: (u32, u32) = std::env::var("X68_GVLOG").ok().and_then(|v| { let mut it = v.split(',').filter_map(|x| x.parse().ok()); Some((it.next()?, it.next()?)) }).unwrap_or((0, 0));
    let mut frame_no: u32 = 0;
    let mut slow_log: u32 = if std::env::var_os("X68_SLOWLOG").is_some() { 12 } else { 0 };
    let mut audio: Vec<i16> = Vec::new();
    let mut midi_bytes = 0usize;
    let mut recorder: Option<x68k::record::Recorder> = None;
    let mut rec_t0 = 0u64;
    // メモリを 16 進で出す（--dump）
    fn dump_mem(m: &mut Machine, dumps: &[(u32, u32)]) {
        use m68k::Bus;
        for &(a, n) in dumps {
            for row in (0..n).step_by(16) {
                let mut line = format!("{:06X}:", a + row);
                for o in row..(row + 16).min(n) {
                    line += &match m.bus.read8(a + o) {
                        Ok(v) => format!(" {:02X}", v),
                        Err(_) => " --".to_string(),
                    };
                }
                println!("{}", line);
            }
        }
    }
    let mut dumped_at_freeze = false;
    for f in 0..frames {
        m.cpu.dbg_frame = f as u32;
        if pchist.0 > 0 && pchist_from > 0 && f == pchist_from {
            m.cpu.hist_stop = pchist.1;
        }
        if m.cpu.hist_frozen && !dumped_at_freeze {
            // --pchist の例外で履歴が止まったら、その時点のメモリを書き出す（あとで上書きされる前に）
            dumped_at_freeze = true;
            println!("FROZEN frame={}", f);
            dump_mem(&mut m, &dumps);
        }
        for (_, d) in midi_ins.iter().filter(|x| x.0 == f) {
            m.bus.midi.push_input(d);
            m.bus.scc.push_input(d);
        }
        for &(at, dx, dy) in &mice {
            if at == f {
                m.bus.scc.mouse_move(dx, dy);
            }
        }
        if fdlog_from == Some(f) {
            m.bus.fdc.log.clear();
            m.bus.fdc.trace = true;
            m.bus.trace = true;
            fdlog = true;
        }
        if resets.contains(&f) {
            m.flush_disks();
            if cd_id.is_none() {
                m.place_cd();
            }
            m.reset();
        }
        for &(at, d) in &ejects {
            if at == f && d < 2 {
                m.bus.fdc.eject(d);
            }
        }
        // フレーム指定の差し替え。入っているディスクは抜いて、指定の番号（1 から）のディスクを入れる
        if sram_pokes.iter().any(|p| p.0 == f as u64) {
            for &(at, off, v) in &sram_pokes {
                if at == f as u64 {
                    m.bus.sram[off & 0x3FFF] = v;
                }
            }
            m.reset();
        }
        if let Some((at, dev)) = boot_dev {
            if f == at {
                m.bus.sram[0x18] = (dev >> 8) as u8;
                m.bus.sram[0x19] = dev as u8;
                m.reset();
            }
        }
        for &(at, d, k) in &manual_inserts {
            if at == f && d < 2 && k >= 1 && k <= all_disks.len() {
                // 同じディスクがもう片方に入っていたら、そちらから抜く
                if in_drive[1 - d] == Some(k - 1) {
                    m.bus.fdc.eject(1 - d);
                    in_drive[1 - d] = None;
                }
                let path = all_disks[k - 1].clone();
                match m.insert_floppy(d, &path) {
                    Ok(()) => {
                        if wp[d] || disk_wp[k - 1] {
                            if let Some(disk) = m.bus.fdc.disk_mut(d) {
                                disk.write_protect = true;
                            }
                        }
                        ins_frame[d] = f + 45;
                        ins_stat[d] = m.bus.fdc.stat_ok + m.bus.fdc.stat_err;
                        swap_log.push(format!("{}:手動:{}:{}", f, d, disk_label(&path)));
                        in_drive[d] = Some(k - 1);
                        last_in[d] = Some(k - 1);
                    }
                    Err(e) => swap_log.push(format!("{}:手動失敗:{}:{}", f, d, e)),
                }
            }
        }
        if autoswap {
            // 本体がディスクを排出したら、少し待って「そのドライブに入っていたディスクの次の番号」を入れる。
            // もう片方のドライブに入っている（入れる予定の）ディスクは飛ばす
            for d in 0..2 {
                if std::mem::take(&mut m.bus.fdc.ejected[d]) {
                    let was = in_drive[d].take();
                    swap_log.push(format!("{}:排出:{}:{}", f, d, was.map(|k| disk_label(&all_disks[k])).unwrap_or_default()));
                    swap_at[d] = Some(f + 90);
                    // 入れてすぐ、1 セクタも読まずに排出されたときは、書き込み禁止かどうかを見ているソフトとみなして、
                    // 同じディスクの書き込み禁止を切り替えてもう一度入れる（ディスクごとに 1 回だけ）
                    if let Some(k) = was {
                        let n = all_disks.len();
                        if f.saturating_sub(ins_frame[d]) <= 180 && m.bus.fdc.stat_ok + m.bus.fdc.stat_err == ins_stat[d] && !wp_tried[k] && !no_auto_wp {
                            wp_tried[k] = true;
                            disk_wp[k] = !disk_wp[k];
                            last_in[d] = Some((k + n - 1) % n);
                            swap_log.push(format!("{}:書禁{}:{}:{}", f, if disk_wp[k] { "入" } else { "切" }, d, disk_label(&all_disks[k])));
                        }
                    }
                }
            }
            for d in 0..2 {
                if swap_at[d] == Some(f) {
                    swap_at[d] = None;
                    // 起動できないディスクしかないときに、入れては出されるのを繰り返さない
                    inserts += 1;
                    if inserts > 24 || all_disks.is_empty() {
                        continue;
                    }
                    let n = all_disks.len();
                    let k = last_in[d].map(|k| (k + 1) % n).unwrap_or(0);
                    if in_drive[1 - d] == Some(k) && n > 1 {
                        // 次のディスクがもう片方のドライブに入っている。人がやるように、そちらから抜いてこちらへ移し、
                        // 空いたほうにはその次のディスクを入れる
                        m.bus.fdc.eject(1 - d);
                        m.bus.fdc.ejected[1 - d] = false;
                        in_drive[1 - d] = None;
                        last_in[1 - d] = Some(k);
                        swap_at[1 - d] = Some(f + 30);
                        swap_log.push(format!("{}:移動:{}→{}:{}", f, 1 - d, d, disk_label(&all_disks[k])));
                    }
                    let path = all_disks[k].clone();
                    match m.insert_floppy(d, &path) {
                        Ok(()) => {
                            if wp[d] || disk_wp[k] {
                                if let Some(disk) = m.bus.fdc.disk_mut(d) {
                                    disk.write_protect = true;
                                }
                            }
                            ins_frame[d] = f;
                            ins_stat[d] = m.bus.fdc.stat_ok + m.bus.fdc.stat_err;
                            swap_log.push(format!("{}:挿入:{}:{}", f, d, disk_label(&path)));
                            in_drive[d] = Some(k);
                            last_in[d] = Some(k);
                        }
                        Err(e) => swap_log.push(format!("{}:挿入失敗:{}:{}", f, d, e)),
                    }
                }
            }
        }
        if autoswap && auto_input.map(|s| f >= s).unwrap_or(false) && all_disks.len() > 2 && f % 60 == 0 {
            // ボタンやキーを押しても 20 秒画面が変わらないときは、ディスクの入れ替えを待っているものとみなして、
            // ドライブ 1（ときどきドライブ 0）のディスクを次の番号のものに替えてみる
            let mut h = 0xcbf29ce484222325u64;
            for px in m.bus.frame.iter().take(m.bus.frame_w * m.bus.frame_h) {
                h = (h ^ *px as u64).wrapping_mul(0x100000001b3);
            }
            if h != stall_hash {
                stall_hash = h;
                stall_since = f;
            } else if f - stall_since >= 1200 && stall_swaps < 40 && swap_at[0].is_none() && swap_at[1].is_none() {
                stall_since = f;
                stall_swaps += 1;
                let n = all_disks.len();
                let d = if stall_swaps % (n as u32) == 0 { 0 } else { 1 };
                let mut k = last_in[d].map(|k| (k + 1) % n).unwrap_or(0);
                if in_drive[1 - d] == Some(k) {
                    k = (k + 1) % n;
                }
                let path = all_disks[k].clone();
                if m.insert_floppy(d, &path).is_ok() {
                    if wp[d] || disk_wp[k] {
                        if let Some(disk) = m.bus.fdc.disk_mut(d) {
                            disk.write_protect = true;
                        }
                    }
                    ins_frame[d] = f + 45;
                    ins_stat[d] = m.bus.fdc.stat_ok + m.bus.fdc.stat_err;
                    swap_log.push(format!("{}:停滞:{}:{}", f, d, disk_label(&path)));
                    in_drive[d] = Some(k);
                    last_in[d] = Some(k);
                }
            }
        }
        if let Some(start) = auto_input {
            // 3 秒ごとに、トリガー A、リターン、スペース、トリガー B、マウスの左ボタンの順で 8 フレームずつ押す
            if f >= start {
                let t = f - start;
                let (slot, ph) = ((t / 180) % 5, t % 180);
                if ph == 0 || ph == 8 {
                    let down = ph == 0;
                    let now = m.bus.now;
                    match slot {
                        0 => m.bus.joy[0] = if down { 0xDF } else { 0xFF },
                        1 => m.bus.keyboard.key(0x1D, down, now),
                        2 => m.bus.keyboard.key(0x35, down, now),
                        3 => m.bus.joy[0] = if down { 0xBF } else { 0xFF },
                        _ => m.bus.scc.mouse_buttons(down, false),
                    }
                }
            }
        }
        if f == 600 {
            exc_boot = m.cpu.exc_counts;
        }
        if trace && f % 50 == 0 {
            println!("SCC f={} {}", f, m.bus.scc.debug());
        }
        for &(at, b) in &mbtns {
            if at == f {
                m.bus.scc.mouse_buttons(b & 1 != 0, b & 2 != 0);
            }
        }
        for &(at, ax, btn) in &cybers {
            if at == f {
                m.bus.pads[0].set_kind(x68k::joyport::PadKind::CyberAnalog);
                m.bus.pads[0].input = x68k::joyport::PadInput { dir: 0, dir2: 0, btn, ax };
            }
        }
        for &(at, port, v) in &joys {
            if at == f && port < 2 {
                m.bus.joy[port] = v;
            }
        }
        if let Some((code, n)) = boot_key {
            let done = m.bus.fdc.stat_ok >= n;
            let now = m.bus.now;
            m.bus.keyboard.key(code, !done, now);
            if done {
                println!("互換モードのキーを離した：フレーム {}", f);
                boot_key = None;
            }
        }
        for &(kf, code, down) in &keys {
            if kf == f {
                let now = m.bus.now;
                m.bus.keyboard.key(code, down, now);
            }
        }
        if let Some((at, p)) = &record {
            if *at == f {
                match x68k::record::Recorder::start(p, true) {
                    Ok(r) => {
                        rec_t0 = m.bus.now;
                        recorder = Some(r);
                    }
                    Err(e) => println!("record: 始められません: {}", e),
                }
            }
        }
        let slow_t0 = m.bus.now;
        m.run_frame();
        if let Some(n) = &nat {
            n.pump(&mut m.bus.net);
        }
        // グラフィック画面の中身の移り変わりを見る（環境変数 X68_GVLOG に「開始,終了」のコマ番号。調査用）
        if frame_no >= gv_log.0 && frame_no < gv_log.1 {
            let v = &m.bus.video;
            let nz = v.gvram.iter().filter(|&&x| x != 0).count();
            let nz8 = v.gvram.iter().filter(|&&x| x & 0xFF != 0).count();
            println!("gv: {} r20={:04X} r21={:04X} op={:02X} nz={} nz8={} pc={:06X}", frame_no, v.crtc[20], v.crtc[21], v.op, nz, nz8, m.cpu.pc);
            let bbox = |mask: u16| {
                let (mut x0, mut y0, mut x1, mut y1) = (511usize, 511usize, 0usize, 0usize);
                for (i, &w) in v.gvram.iter().enumerate() {
                    if w & mask != 0 {
                        let (x, y) = (i & 511, i >> 9);
                        x0 = x0.min(x); x1 = x1.max(x); y0 = y0.min(y); y1 = y1.max(y);
                    }
                }
                (x0, y0, x1, y1)
            };
            println!("    scroll={:?} lo={:?} hi={:?}", &v.crtc[12..20], bbox(0x00FF), bbox(0xFF00));
        }
        frame_no += 1;
        // 1 コマが 0.1 秒を超えたら知らせる（環境変数 X68_SLOWLOG を付けたとき。時計だけが進みすぎる不具合の調査用）
        if slow_log > 0 && m.bus.now - slow_t0 > 100_000_000 {
            slow_log -= 1;
            println!("slow: {:.3}s pc={:06X} sr={:04X} stopped={} line_ns={} vtotal={} cycle_ps={}", (m.bus.now - slow_t0) as f64 / 1e9, m.cpu.pc, m.cpu.sr, m.cpu.stopped, m.bus.video.line_ns, m.bus.video.vtotal, m.bus.cycle_ps);
            for n in 1..3 {
                let c = &m.bus.dmac.ch[n];
                println!("  dma{} csr={:02X} cer={:02X} dcr={:02X} ocr={:02X} scr={:02X} ccr={:02X} mtc={:04X} mar={:06X} dar={:06X} btc={:04X} bar={:06X}", n, c.csr, c.cer, c.dcr, c.ocr, c.scr, c.ccr, c.mtc, c.mar, c.dar, c.btc, c.bar);
            }
        }
        if let Some(r) = &recorder {
            r.audio(&m.bus.audio);
            r.wait();
            r.video(m.bus.now - rec_t0, m.bus.frame_w, m.bus.frame_h, m.bus.frame_place, &m.bus.frame, None);
            if let Some(e) = r.failure() {
                println!("record: {}", e);
                recorder = None;
            }
        }
        if wav.is_some() && f >= wav_skip {
            audio.extend_from_slice(&m.bus.audio);
        }
        m.bus.audio.clear();
        // RS-MIDI の分も、ここでは MIDI ボードの分とまとめて数える
        let mut rs = std::mem::take(&mut m.bus.rs_out);
        m.bus.midi.out.append(&mut rs);
        midi_bytes += m.bus.midi.out.len();
        if trace && !m.bus.midi.out.is_empty() {
            let hex: Vec<String> = m.bus.midi.out.iter().map(|b| format!("{:02X}", b)).collect();
            println!("MIDI out (frame {}): {}", f, hex.join(" "));
        }
        m.bus.midi.out.clear();
        if score_log {
            // 画面の右上（得点の表示など）が変わったコマを記録する
            let (w, h) = (m.bus.frame_w, m.bus.frame_h);
            let mut k = 0xcbf29ce484222325u64;
            for y in 0..h * 11 / 100 {
                for x in w * 66 / 100..w {
                    k = (k ^ m.bus.frame[y * w + x] as u64).wrapping_mul(0x100000001b3);
                }
            }
            if k != score_hash {
                score_hash = k;
                println!("右上が変わった {} {}", f + 1, m.bus.now / 1_000_000);
            }
        }
        if fhash.is_some() {
            // 1 件：指紋 8 バイト、変わった画素の割合（1 万分の 1）2 バイト。6 コマごとに 32×24 の明るさ 768 バイトを別の並びへ
            let (w, h) = (m.bus.frame_w, m.bus.frame_h);
            let px = &m.bus.frame[..w * h];
            let mut hh = 0xcbf29ce484222325u64;
            for p in px {
                hh = (hh ^ *p as u64).wrapping_mul(0x100000001b3);
            }
            let diff = if fh_prev.len() == px.len() { px.iter().zip(&fh_prev).filter(|(a, b)| a != b).count() * 10000 / px.len().max(1) } else { 10000 };
            fh_log.extend_from_slice(&hh.to_le_bytes());
            fh_log.extend_from_slice(&(diff as u16).to_le_bytes());
            fh_prev.clear();
            fh_prev.extend_from_slice(px);
            if f % 6 == 5 {
                for y in 0..24 {
                    for x in 0..32 {
                        let (mut t, mut n) = (0u32, 0u32);
                        for yy in (y * h / 24..(y + 1) * h / 24).step_by(2) {
                            for xx in (x * w / 32..(x + 1) * w / 32).step_by(2) {
                                let p = px[yy * w + xx];
                                t += ((p >> 16 & 255) * 3 + (p >> 8 & 255) * 6 + (p & 255)) / 10;
                                n += 1;
                            }
                        }
                        fh_small.push(if n > 0 { (t / n) as u8 } else { 0 });
                    }
                }
            }
        }
        if shots > 0 && f % shots == shots - 1 {
            // 同じ画面が続いているかを見るための、画面のハッシュ
            let mut h = 0xcbf29ce484222325u64;
            for px in m.bus.frame.iter().take(m.bus.frame_w * m.bus.frame_h) {
                h = (h ^ *px as u64).wrapping_mul(0x100000001b3);
            }
            shot_hashes.push(h);
            let p = out.with_file_name(format!("{}_{:05}.png", out.file_stem().unwrap().to_string_lossy(), f + 1));
            save_png(&p, m.bus.frame_w, m.bus.frame_h, &m.bus.frame);
        }
        save_at(&m, f + 1);
    }
    let el = t0.elapsed().as_secs_f64();
    if let Some(p) = &fhash {
        let mut v = (fh_log.len() as u32 / 10).to_le_bytes().to_vec();
        v.extend_from_slice(&fh_log);
        v.extend_from_slice(&fh_small);
        std::fs::write(p, v).unwrap();
    }
    if let Some(r) = recorder.take() {
        let t = std::time::Instant::now();
        match r.finish() {
            Ok(s) => println!("record: 画面 {} 枚（捨てた数 {}）、音 {:.3} 秒、閉じるのに {:.2} 秒", s.frames, s.dropped, s.seconds, t.elapsed().as_secs_f64()),
            Err(e) => println!("record: {}", e),
        }
    }
    save_png(&out, m.bus.frame_w, m.bus.frame_h, &m.bus.frame);
    if let Some(p) = &fit_shot {
        if let Err(e) = x68k::record::save_png(p, m.bus.frame_w, m.bus.frame_h, &m.bus.frame, Some(m.bus.frame_place)) {
            println!("fit-shot: {}", e);
        }
    }
    // 環境変数 X68K_SRAM_OUT に、終わったときの SRAM を書き出す（動作確認用）
    if let Ok(p) = std::env::var("X68K_SRAM_OUT") {
        let _ = std::fs::write(p, &m.bus.sram);
    }
    println!(
        "{} frames, {:.2}s emulated in {:.2}s ({:.1}x), screen {}x{}, pc={:06X} sr={:04X} stopped={} halted={} midi_out={}",
        frames,
        (m.bus.now - now0) as f64 / 1e9,
        el,
        (m.bus.now - now0) as f64 / 1e9 / el,
        m.bus.frame_w,
        m.bus.frame_h,
        m.cpu.pc,
        m.cpu.sr,
        m.cpu.stopped,
        m.cpu.halted,
        midi_bytes
    );
    let skip = m.bus.fdc.log.len().saturating_sub(if fdlog { 100000 } else { 0 });
    for l in m.bus.fdc.log.iter().skip(skip) {
        println!("{}", l);
    }
    for l in m.bus.spc_in.log.iter().chain(m.bus.spc_ex.log.iter()) {
        println!("{}", l);
    }
    for l in m.bus.sasi.log.iter().take(4000) {
        println!("{}", l);
    }
    for l in m.bus.hostfs.log.iter().take(400) {
        println!("{}", l);
    }
    for l in m.bus.fpu.log.iter().take(120) {
        println!("{}", l);
    }
    for l in &m.bus.log {
        println!("{}", l);
    }
    if let Some(p) = wav {
        let mut d = Vec::new();
        let n = (audio.len() * 2) as u32;
        d.extend_from_slice(b"RIFF");
        d.extend_from_slice(&(36 + n).to_le_bytes());
        d.extend_from_slice(b"WAVEfmt ");
        d.extend_from_slice(&16u32.to_le_bytes());
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&2u16.to_le_bytes());
        d.extend_from_slice(&62500u32.to_le_bytes());
        d.extend_from_slice(&(62500u32 * 4).to_le_bytes());
        d.extend_from_slice(&4u16.to_le_bytes());
        d.extend_from_slice(&16u16.to_le_bytes());
        d.extend_from_slice(b"data");
        d.extend_from_slice(&n.to_le_bytes());
        for s in &audio {
            d.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(p, d).unwrap();
    }
    if !dumped_at_freeze {
        dump_mem(&mut m, &dumps);
    }
    if mercury_dbg {
        println!("mercury: {} dma2: {}", m.bus.mercury.debug(), m.bus.dma_debug(2));
    }
    if polyphon {
        println!("polyphon: {}", m.bus.polyphon.debug());
    }
    for (t, ret) in &m.pass_log {
        println!("PASS {} {:06X}", t / 1000, ret);
    }
    if pchist.0 > 0 {
        let n = m.cpu.hist.len();
        let cnt = m.cpu.hist_pos.min(n);
        for (pc, d, a, sr) in &m.cpu.brk_log {
            println!("BRK {:06X} sr={:04X} d={:08X?} a={:08X?}", pc, sr, d, a);
        }
        for (pc, a, v) in &m.cpu.brk_mem {
            let hex: Vec<String> = v.iter().map(|b| format!("{:02X}", b)).collect();
            println!("PEEK {:06X} {:06X}: {}", pc, a, hex.join(" "));
        }
        println!("pchist: 止まった={} 件数={}", m.cpu.hist_frozen, cnt);
        for k in 0..cnt {
            println!("PC {:06X}", m.cpu.hist[(m.cpu.hist_pos - cnt + k) % n]);
        }
        println!("regs: d={:08X?} a={:08X?} sr={:04X} pc={:08X}", m.cpu.d, m.cpu.a, m.cpu.sr, m.cpu.pc);
    }
    if let Some(p) = &summary {
        // 動作確認のまとめ（1 行 1 項目の「名前=値」）
        let n = m.bus.frame_w * m.bus.frame_h;
        let first = m.bus.frame.first().copied().unwrap_or(0);
        let flat = n == 0 || m.bus.frame.iter().take(n).all(|px| *px == first);
        let mut colors = std::collections::HashSet::new();
        for px in m.bus.frame.iter().take(n) {
            if colors.len() > 64 {
                break;
            }
            colors.insert(*px);
        }
if exclog {
            // 同じ (ベクタ, 番地) は最初の 1 回と回数だけ出す
            let mut seen: Vec<(u32, u32, u32, u32, u32)> = Vec::new();
            for &(fr, v, pc, ad) in &m.cpu.exc_log {
                if let Some(e) = seen.iter_mut().find(|e| e.1 == v && e.2 == pc) {
                    e.4 += 1;
                } else {
                    seen.push((fr, v, pc, ad, 1));
                }
            }
            for (fr, v, pc, ad, n) in seen.iter().take(40) {
                println!("EXC frame={} vec={} pc={:06X} addr={:08X} x{}", fr, v, pc, ad, n);
            }
        }
                let exc_after: Vec<u32> = (0..16).map(|v| m.cpu.exc_counts[v] - exc_boot[v]).collect();
        let mut distinct = shot_hashes.clone();
        distinct.sort();
        distinct.dedup();
        let text = format!(
            "frames={}\nscreen={}x{}\npc={:06X}\nsr={:04X}\nhalted={}\nstopped={}\nflat={}\ncolors={}\nshots={}\ndistinct_shots={}\nexc_boot={:?}\nexc_after={:?}\nfdc_ok={}\nfdc_err={}\nfd0={}\nfd1={}\npool={}\nswaps={}\nwp={}\n",
            frames,
            m.bus.frame_w,
            m.bus.frame_h,
            m.cpu.pc,
            m.cpu.sr,
            m.cpu.halted,
            m.cpu.stopped,
            flat,
            colors.len(),
            shot_hashes.len(),
            distinct.len(),
            exc_boot,
            exc_after,
            m.bus.fdc.stat_ok,
            m.bus.fdc.stat_err,
            in_drive[0].map(|k| disk_label(&all_disks[k])).unwrap_or_default(),
            in_drive[1].map(|k| disk_label(&all_disks[k])).unwrap_or_default(),
            (0..all_disks.len()).filter(|k| in_drive[0] != Some(*k) && in_drive[1] != Some(*k)).map(|k| disk_label(&all_disks[k])).collect::<Vec<_>>().join("|"),
            swap_log.join("|"),
            (0..all_disks.len()).filter(|k| disk_wp[*k]).map(|k| disk_label(&all_disks[k])).collect::<Vec<_>>().join("|"),
        );
        if let Err(e) = std::fs::write(p, text) {
            println!("summary: {}", e);
        }
    }
    if regs {
        println!("cpu regs: d={:08X?} a={:08X?} sr={:04X} pc={:08X} usp={:08X} ssp={:08X}", m.cpu.d, m.cpu.a, m.cpu.sr, m.cpu.pc, m.cpu.usp, m.cpu.ssp);
        println!("cacr={:08X} cycle_ps={}", m.cpu.cacr, m.bus.cycle_ps);
        println!("sv: low={:02X} hi={:02X?} fc2_cut={}", m.bus.sv.low, m.bus.sv.hi, m.bus.fc2_cut);
        if m.bus.cfg.accel != x68k::bus::Accel::None {
            let x = m.cpu.ext040_state();
            println!("mmu040: tc={:04X} itt0={:08X} itt1={:08X} dtt0={:08X} dtt1={:08X} urp={:08X} srp={:08X} pcr={:08X} sfc={} dfc={} vbr={:08X} cacr={:08X}", x.tc, x.itt0, x.itt1, x.dtt0, x.dtt1, x.urp, x.srp, x.pcr, m.cpu.sfc, m.cpu.dfc, m.cpu.vbr, m.cpu.cacr);
        }
        if m.bus.cfg.mmu {
            let (tc, tt0, tt1, srp, crp, sr) = m.cpu.mmu_regs();
            println!("mmu: tc={:08X} tt0={:08X} tt1={:08X} srp={:08X}:{:08X} crp={:08X}:{:08X} mmusr={:04X}", tc, tt0, tt1, srp[0], srp[1], crp[0], crp[1], sr);
        }
        // 画面まわりのレジスタ（CRTC は本体から読めないものが多いので、中の値を出す）
        let v = &m.bus.video;
        let hex = |a: &[u16]| a.iter().map(|w| format!("{:04X}", w)).collect::<Vec<_>>().join(" ");
        println!("crtc: {}", hex(&v.crtc));
        println!("vc: {:04X} {:04X} {:04X}  op: {:02X}  bg: {}", v.vc0, v.vc1, v.vc2, v.op, hex(&v.bgr[..9]));
        println!("gpal: {}", hex(&v.pal[..256]));
        let f = &m.bus.fdc;
        println!("fd: 入っている={:?} 排出された={:?}", [f.drives[0].disk.is_some(), f.drives[1].disk.is_some()], &f.ejected[..2]);
    }
    println!("cpu: pc={:06X} sr={:04X} stopped={} halted={}", m.cpu.pc, m.cpu.sr, m.cpu.stopped, m.cpu.halted);
    // 巻き戻しの確認：「--rewind-test 秒」。その長さを記録しながら進め、いくつかの時点へ戻しては同じところまで
    // 進め直して、絵と最後の状態が 1 回目と同じになるかを見る（入力なしで動いている場面で使う）
    if rewind_test > 0.0 {
        let mut rw = x68k::rewind::Rewind::new();
        let mut ticks: Vec<f64> = Vec::new();
        let end = m.bus.now + (rewind_test * 1e9) as u64;
        // 進めて、（時刻、絵）の一覧と、最後の状態を返す
        let disks = |m: &mut Machine| -> u64 {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            for d in 0..2 {
                if let Some(x) = m.bus.fdc.disk_mut(d) {
                    x.content_hash().hash(&mut h);
                }
            }
            for p in &rewind_files {
                std::fs::read(p).unwrap_or_default().hash(&mut h);
            }
            h.finish()
        };
        let big_files = !rewind_files.is_empty() && rewind_files[0] != "/dev/null";
        let marks: std::cell::RefCell<Vec<(u64, u64)>> = Default::default();
        let go = |m: &mut Machine, rw: Option<&mut x68k::rewind::Rewind>, ticks: &mut Vec<f64>| -> (Vec<(u64, u64)>, Vec<u8>, f64) {
            let mut v = Vec::new();
            let mut rw = rw;
            let t = std::time::Instant::now();
            while m.bus.now < end {
                if m.run_slice(2_000_000) {
                    use std::hash::{Hash, Hasher};
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    m.bus.frame.hash(&mut h);
                    v.push((m.bus.frame_at, h.finish()));
                    if let Some(r) = rw.as_mut() {
                        let t = std::time::Instant::now();
                        r.tick(m);
                        ticks.push(t.elapsed().as_secs_f64() * 1e3);
                        // 記録したときのディスクの中身も覚えておく（大きなイメージは、ときどきだけ）
                        let n = ticks.len();
                        if n % 3 == 1 && (!big_files || n % 90 == 1) {
                            let d = disks(m);
                            marks.borrow_mut().push((m.bus.now, d));
                        }
                    }
                }
                if let Some(r) = rw.as_mut() {
                    r.midi[0].feed(&m.bus.midi.out);
                }
                m.bus.fdc.ejected = [false; 4]; // 画面への知らせ用の印。本体では、そのつど読み取られる
                m.bus.audio.clear();
                m.bus.midi.out.clear();
            }
            let el = t.elapsed().as_secs_f64();
            m.bus.sram_dirty = false;
            (v, m.debug_raw(), el)
        };
        let start = m.save_state();
        // ディスクに書き込む場面では、記録なしの回をすると中身が変わってしまうので、省く
        let (base, last, el0) = if rewind_files.is_empty() { go(&mut m, None, &mut ticks) } else { (Vec::new(), Vec::new(), 0.0) };
        if let Err(e) = m.load_state(&start) {
            println!("rewind-test: {}", e);
        }
        m.bus.midi.out.clear();
        let (first, last1, el1) = go(&mut m, Some(&mut rw), &mut ticks);
        println!(
            "rewind-test: 記録なしと同じ絵 {} / 同じ状態 {}、{} 枚、記録 {} 回 {:.1} 秒分 {:.1}MB、実行 {:.2} → {:.2} 秒",
            base == first, last == last1, first.len(), rw.count(), rw.length(&m), rw.bytes() as f64 / 1048576.0, el0, el1
        );
        let disk1 = disks(&mut m);
        let midi1 = format!("{:?}", rw.midi);
        if !base.is_empty() && last != last1 {
            let v: Vec<_> = last.iter().zip(&last1).enumerate().filter(|(_, (a, b))| a != b).map(|(k, (a, b))| (k, *a, *b)).collect();
            println!("rewind-test: 記録なしとのちがい 長さ {} {}、{} か所 {:?}", last.len(), last1.len(), v.len(), &v[..v.len().min(12)]);
        }
        let mut big: Vec<f64> = ticks.iter().cloned().filter(|t| *t > 0.02).collect();
        big.sort_by(|a, b| a.partial_cmp(b).unwrap());
        if !big.is_empty() {
            println!("rewind-test: 1 回の記録 平均 {:.2} / 95% {:.2} / 最長 {:.2} ms", big.iter().sum::<f64>() / big.len() as f64, big[big.len() * 95 / 100], big[big.len() - 1]);
        }
        for back in [0.3f32, 2.0, 7.5, 1.0, 15.0, 29.9] {
            let Some(i) = rw.find(&m, back) else {
                println!("rewind-test: {} 秒前の記録がありません", back);
                continue;
            };
            // ディスクの中身を覚えてある記録にそろえる
            let i = if big_files { i - i % 30 } else { i };
            let sec = rw.back(&m, i);
            let t = std::time::Instant::now();
            let img = rw.image(i);
            let ti = t.elapsed().as_secs_f64() * 1e3;
            let t = std::time::Instant::now();
            let r = rw.restore(&mut m, i);
            let tr = t.elapsed().as_secs_f64() * 1e3;
            rw.midi[0].feed(&m.bus.midi.out);
            println!("rewind-test: 再開で送り直す MIDI {} バイト", m.bus.midi.out.len());
            m.bus.midi.out.clear();
            let was = marks.borrow().iter().find(|x| x.0 == m.bus.now).map(|x| x.1);
            if let Some(w) = was {
                let d = disks(&mut m);
                println!("rewind-test: ディスクの中身：最後とは {}、記録したときと {}", if w == disk1 { "同じ" } else { "ちがう" }, if d == w { "同じ" } else { "ちがう（失敗）" });
            }
            let at = m.bus.now;
            let same_img = img.map(|x| x.2 == m.bus.frame_place && x.3 == m.bus.frame).unwrap_or(false);
            let mut none = Vec::new();
            let (again, last2, _) = go(&mut m, Some(&mut rw), &mut none);
            if last2 != last1 {
                let v: Vec<_> = last1.iter().zip(&last2).enumerate().filter(|(_, (a, b))| a != b).map(|(k, (a, b))| (k, *a, *b)).collect();
                println!("rewind-test: 状態の長さ {} {}、ちがい {} か所 {:?}", last1.len(), last2.len(), v.len(), &v[..v.len().min(12)]);
            }
            println!("rewind-test: 最後の MIDI の音色・音量 {}", if format!("{:?}", rw.midi) == midi1 { "同じ" } else { "ちがう" });
            let want: Vec<_> = first.iter().filter(|x| x.0 > at).cloned().collect();
            let diff = want.iter().zip(&again).filter(|(a, b)| a != b).count();
            println!(
                "rewind-test: {:.2} 秒前へ（{:?}、絵の取り出し {:.1}ms、戻す {:.1}ms）絵の一致 {} / {} 枚中 {} 枚ちがう / 最後の状態 {} / ディスク {}",
                sec, r, ti, tr, same_img, want.len(), diff + want.len().abs_diff(again.len()), if last2 == last1 { "同じ" } else { "ちがう" }, if disks(&mut m) == disk1 { "同じ" } else { "ちがう" }
            );
        }
    }
    if state_bench > 0 {
        // ステートの大きさと、保存・読み込みにかかる時間
        if state_bench_fill {
            // いちばん時間のかかる場合を見るために、メモリを圧縮の効かない乱数で埋める（本体はもう動かさない）
            let mut s = 0x9E37_79B9_7F4A_7C15u64;
            for b in m.bus.ram.iter_mut() {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                *b = (s >> 32) as u8;
            }
        }
        let mut save_ms = Vec::new();
        let mut load_ms = Vec::new();
        let mut size = 0;
        for _ in 0..state_bench {
            let t = std::time::Instant::now();
            let data = m.save_state();
            save_ms.push(t.elapsed().as_secs_f64() * 1e3);
            size = data.len();
            let t = std::time::Instant::now();
            let r = m.load_state(&data);
            load_ms.push(t.elapsed().as_secs_f64() * 1e3);
            if let Err(e) = r {
                println!("state-bench: 読み込めません: {}", e);
            }
            // 読み込んだものをもう一度書き出して、同じになることも見ておく
            if m.save_state() != data {
                println!("state-bench: 読み込んだあとの書き出しが、元と一致しません");
            }
        }
        let stat = |v: &[f64]| (v.iter().cloned().fold(f64::MAX, f64::min), v.iter().sum::<f64>() / v.len() as f64, v.iter().cloned().fold(0.0, f64::max));
        let (s0, s1, s2) = stat(&save_ms);
        let (l0, l1, l2) = stat(&load_ms);
        println!(
            "state-bench: メモリ {}MB、ステート {} バイト、保存 最短 {:.1} / 平均 {:.1} / 最長 {:.1} ms、読み込み 最短 {:.1} / 平均 {:.1} / 最長 {:.1} ms（{} 回）",
            m.bus.cfg.ram_mb, size, s0, s1, s2, l0, l1, l2, state_bench
        );
    }
    m.flush_disks();
}
