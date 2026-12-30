//! フロッピーディスクイメージ（XDF / HDM / D88）を DIM 形式に変換する。
//!
//! 使い方:
//!   fdconv <元のイメージ> <出力.dim>
//!   fdconv --list <一覧ファイル>      1 行に「元のイメージ<TAB>出力.dim」（UTF-8）
//!   fdconv --info <一覧ファイル>      1 行に 1 つのイメージ。中身の指紋と Human68k の版を出す
//!
//! 結果は 1 件 1 行で標準出力に出す。
//!   OK<TAB>元<TAB>種類<TAB>並べ直したトラックの数<TAB>書き込み禁止（0/1）
//!   NG<TAB>元<TAB>理由
//! 出力は、書いたものを読み直して元のイメージと中身が同じことを確かめてから OK にする。
//! 出力先に同じ名前のファイルがあるときは上書きしない。

use std::path::Path;
use x68k::disk::Disk;

fn convert(src: &Path, dst: &Path) -> Result<String, String> {
    if dst.exists() {
        return Err("出力先に同じ名前のファイルがあります".into());
    }
    let disk = Disk::load(src).map_err(|e| e.to_string())?;
    let (bytes, media, reordered) = disk.to_dim()?;
    std::fs::write(dst, &bytes).map_err(|e| e.to_string())?;
    let ok = Disk::load(dst).map(|d| d.same_content(&disk)).unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(dst);
        return Err("書いた DIM を読み直したら、元と中身が違いました".into());
    }
    Ok(format!("{media}\t{reordered}\t{}", disk.write_protect as u8))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut jobs = Vec::new();
    match args.as_slice() {
        [flag, out] if flag == "--blank" => {
            // フォーマット済みの空の 2HD イメージを作る（本体の「空のディスクを作る」と同じもの）
            match x68k::disk::Disk::create_blank(std::path::Path::new(out)) {
                Ok(()) => println!("作りました: {out}"),
                Err(e) => eprintln!("作れません: {e}"),
            }
            return;
        }
        [flag, kind, mb, out, src] if flag == "--blank-hd" => {
            // フォーマット済みのハードディスクイメージを作る（本体の「新規…」と同じもの）。kind は scsi・sasi・mo、src は FORMAT.X を探す場所
            let f = x68k::hdformat::find_format_x(&[std::path::PathBuf::from(src)]);
            let mb = mb.parse().unwrap_or(100);
            let r = if kind == "mo" {
                let len = x68k::scsi::MO_SIZES.iter().find(|s| s.0 == mb).expect("MO は 128・230・540・640").1;
                x68k::hdformat::create_mo(std::path::Path::new(out), len, f.as_deref())
            } else if kind == "sasi" {
                x68k::hdformat::create_sasi(std::path::Path::new(out), mb, f.as_deref())
            } else {
                x68k::hdformat::create_scsi(std::path::Path::new(out), mb, f.as_deref())
            };
            println!("{:?}（true ならフォーマット済み）: {out}", r);
            return;
        }
        [flag, list] if flag == "--list" => {
            let text = std::fs::read_to_string(list).expect("一覧ファイルが読めません");
            for line in text.lines() {
                if let Some((a, b)) = line.split_once('\t') {
                    jobs.push((a.to_string(), b.to_string()));
                }
            }
        }
        [flag, list] if flag == "--info" => {
            // 1 行に 1 つのイメージ。「指紋<TAB>Human68k の版（無ければ -）<TAB>イメージ」を出す。
            let text = std::fs::read_to_string(list).expect("一覧ファイルが読めません");
            for line in text.lines().filter(|l| !l.is_empty()) {
                match Disk::load(Path::new(line)) {
                    Ok(d) => {
                        let ver = d.human_version().map(|(a, b)| format!("{a}.{b:02}")).unwrap_or_else(|| "-".into());
                        println!("{:016x}\t{ver}\t{line}", d.content_hash());
                    }
                    Err(e) => println!("NG\t{e}\t{line}"),
                }
            }
            return;
        }
        [src, dst] => jobs.push((src.clone(), dst.clone())),
        _ => {
            eprintln!("使い方: fdconv <元のイメージ> <出力.dim> | fdconv --list <一覧ファイル>");
            std::process::exit(2);
        }
    }
    let mut failed = false;
    for (src, dst) in jobs {
        match convert(Path::new(&src), Path::new(&dst)) {
            Ok(info) => println!("OK\t{src}\t{info}"),
            Err(e) => {
                failed = true;
                println!("NG\t{src}\t{e}");
            }
        }
    }
    std::process::exit(failed as i32);
}
