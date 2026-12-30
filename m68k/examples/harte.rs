//! SingleStepTests/680x0 の 68000 テストを回すハーネス。
//!
//! 使い方: cargo run --release --example harte -- [--dir DIR] [--show N] [--cyc] [フィルタ...]
//!   フィルタはファイル名の部分一致（例: MOVE.l ADD）。
//!   --show N で、各ファイルの最初の N 件の不一致を詳しく表示。
//!   --cyc を付けると、クロック数の不一致も表示対象にする。
//!   --name S で、テスト名に S を含むものだけ実行。

use m68k::{Bus, BusError, Cpu, IrqAck};
use serde_json::Value;
use std::io::Read;
use std::sync::{Arc, Mutex};

struct Mem {
    ram: Vec<u8>,
    touched: Vec<u32>,
}

impl Mem {
    fn new() -> Self {
        Mem { ram: vec![0; 1 << 24], touched: Vec::new() }
    }
    fn set(&mut self, a: u32, v: u8) {
        let a = a & 0xFF_FFFF;
        self.ram[a as usize] = v;
        self.touched.push(a);
    }
    fn clear(&mut self) {
        for &a in &self.touched {
            self.ram[a as usize] = 0;
        }
        self.touched.clear();
    }
}

impl Bus for Mem {
    fn read8(&mut self, addr: u32) -> Result<u8, BusError> {
        Ok(self.ram[addr as usize])
    }
    fn read16(&mut self, addr: u32) -> Result<u16, BusError> {
        Ok(((self.ram[addr as usize] as u16) << 8) | self.ram[(addr as usize + 1) & 0xFF_FFFF] as u16)
    }
    fn write8(&mut self, addr: u32, val: u8) -> Result<(), BusError> {
        self.set(addr, val);
        Ok(())
    }
    fn write16(&mut self, addr: u32, val: u16) -> Result<(), BusError> {
        self.set(addr, (val >> 8) as u8);
        self.set(addr + 1, val as u8);
        Ok(())
    }
    fn irq_ack(&mut self, _level: u8) -> IrqAck {
        IrqAck::Auto
    }
    fn reset_out(&mut self) {}
}

#[derive(Default, Clone)]
struct Stat {
    name: String,
    total: u32,
    pass: u32,
    cyc_ok: u32,
    g0_total: u32,
    g0_pass: u32,
    excluded: u32,
    log: String,
    sum: std::collections::BTreeMap<String, u32>,
}

fn skel(name: &str) -> String {
    let a = name.find('[').map(|i| i + 1).unwrap_or(0);
    let b = name.rfind(']').unwrap_or(name.len());
    let s: Vec<char> = name[a..b].chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        let prev_alnum = i > 0 && s[i - 1].is_alphanumeric();
        if (c == 'A' || c == 'D') && !prev_alnum && i + 1 < s.len() && s[i + 1].is_ascii_digit() && (i + 2 >= s.len() || !s[i + 2].is_alphanumeric()) {
            out.push(c);
            out.push('n');
            i += 2;
        } else if c == '#' {
            out.push('#');
            i += 1;
            while i < s.len() && (s[i].is_ascii_digit() || s[i] == '-') {
                i += 1;
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

fn u(v: &Value, k: &str) -> u32 {
    v[k].as_u64().unwrap() as u32
}

fn run_file(path: &std::path::Path, show: usize, show_cyc: bool, name_filter: &Option<String>, mem: &mut Mem) -> Stat {
    let mut st = Stat { name: path.file_name().unwrap().to_string_lossy().replace(".json.gz", ""), ..Default::default() };
    let mut text = String::new();
    flate2::read::GzDecoder::new(std::fs::File::open(path).unwrap()).read_to_string(&mut text).unwrap();
    let tests: Value = serde_json::from_str(&text).unwrap();
    let mut shown = 0;
    for t in tests.as_array().unwrap() {
        let name = t["name"].as_str().unwrap();
        if let Some(f) = name_filter {
            if !name.contains(f.as_str()) {
                continue;
            }
        }
        let ini = &t["initial"];
        let fin = &t["final"];
        let op = ini["prefetch"][0].as_u64().unwrap() as u32;
        // 既知の誤りがあるテストの扱い
        //  sr_mask: SR の比較から外すビット
        let mut sr_mask = 0xFFFFu16;
        if st.name.starts_with("ASR") && (op >> 6) & 3 != 3 && op & 0x20 != 0 {
            // ASR でシフト数がオペランドのビット数を超え、値が負のとき、テストは C=X=0 を期待するが、実機は符号ビットが入る
            let sz = 8u32 << ((op >> 6) & 3);
            let cnt = u(ini, &format!("d{}", (op >> 9) & 7)) & 63;
            let v = u(ini, &format!("d{}", op & 7));
            if cnt > sz && (v >> (sz - 1)) & 1 != 0 {
                st.excluded += 1;
                continue;
            }
        }
        if st.name == "ASL.b" && (name.ends_with("] 1583") || name.ends_with("] 1761")) {
            // 期待値のレジスタが壊れている 2 件
            st.excluded += 1;
            continue;
        }
        if (st.name == "DIVU" || st.name == "DIVS") && u(fin, "sr") & 2 != 0 && u(fin, "pc") != 0x1400 {
            // オーバーフロー時の N・Z（未定義）。テストは「変化なし」、実機は N=1 Z=0
            sr_mask = !0x000C;
        }
        if st.name == "DIVU" && name.ends_with("] 5745") {
            // ゼロ除算の 1 件。テストは積む PC が DIVU 自身のアドレスで、フラグも実機の報告と違う
            st.excluded += 1;
            continue;
        }
        mem.clear();
        let mut cpu = Cpu::new();
        for i in 0..8 {
            cpu.d[i] = u(ini, &format!("d{}", i));
        }
        for i in 0..7 {
            cpu.a[i] = u(ini, &format!("a{}", i));
        }
        cpu.sr = u(ini, "sr") as u16;
        cpu.usp = u(ini, "usp");
        cpu.ssp = u(ini, "ssp");
        cpu.a[7] = if cpu.sr & 0x2000 != 0 { cpu.ssp } else { cpu.usp };
        cpu.pc = u(ini, "pc");
        let pf = ini["prefetch"].as_array().unwrap();
        for (i, w) in pf.iter().enumerate() {
            let w = w.as_u64().unwrap() as u32;
            let a = cpu.pc.wrapping_add(i as u32 * 2);
            mem.set(a, (w >> 8) as u8);
            mem.set(a + 1, w as u8);
        }
        for e in ini["ram"].as_array().unwrap() {
            mem.set(e[0].as_u64().unwrap() as u32, e[1].as_u64().unwrap() as u8);
        }
        let cyc = cpu.step(mem, 0);

        let mut diff = String::new();
        let mut kinds: Vec<String> = Vec::new();
        let ini_ssp = u(ini, "ssp");
        for i in 0..8 {
            let e = u(fin, &format!("d{}", i));
            if cpu.d[i] != e {
                diff += &format!("  d{}: got {:08x} exp {:08x} (ini {:08x})\n", i, cpu.d[i], e, u(ini, &format!("d{}", i)));
                kinds.push("Dn".into());
            }
        }
        for i in 0..7 {
            let e = u(fin, &format!("a{}", i));
            if cpu.a[i] != e {
                diff += &format!("  a{}: got {:08x} exp {:08x} (ini {:08x})\n", i, cpu.a[i], e, u(ini, &format!("a{}", i)));
                kinds.push(format!("An{:+}", cpu.a[i].wrapping_sub(e) as i32));
            }
        }
        let fsr = u(fin, "sr") as u16;
        let (gusp, gssp) = if cpu.sr & 0x2000 != 0 { (cpu.usp, cpu.a[7]) } else { (cpu.a[7], cpu.ssp) };
        if gusp != u(fin, "usp") {
            diff += &format!("  usp: got {:08x} exp {:08x} (ini {:08x})\n", gusp, u(fin, "usp"), u(ini, "usp"));
            kinds.push("usp".into());
        }
        if gssp != u(fin, "ssp") {
            diff += &format!("  ssp: got {:08x} exp {:08x} (ini {:08x})\n", gssp, u(fin, "ssp"), u(ini, "ssp"));
            kinds.push("ssp".into());
        }
        if (cpu.sr ^ fsr) & sr_mask != 0 {
            diff += &format!("  sr: got {:04x} exp {:04x} (ini {:04x})\n", cpu.sr, fsr, u(ini, "sr"));
            kinds.push("sr".into());
        }
        if cpu.pc != u(fin, "pc") {
            diff += &format!("  pc: got {:08x} exp {:08x} (ini {:08x})\n", cpu.pc, u(fin, "pc"), u(ini, "pc"));
            kinds.push("pc".into());
        }
        for e in fin["ram"].as_array().unwrap() {
            let a = e[0].as_u64().unwrap() as u32;
            let v = e[1].as_u64().unwrap() as u8;
            let g = mem.ram[(a & 0xFF_FFFF) as usize];
            if g != v {
                diff += &format!("  ram[{:06x}]: got {:02x} exp {:02x}\n", a, g, v);
                let off = (a & 0xFF_FFFF).wrapping_sub(ini_ssp.wrapping_sub(14) & 0xFF_FFFF);
                let k = match off {
                    0..=1 => "f.status".to_string(),
                    2..=5 => "f.addr".to_string(),
                    6..=7 => "f.ir".to_string(),
                    8..=9 => "f.sr".to_string(),
                    10..=13 => {
                        // 積まれた PC の差を出す
                        {
                            let r = |b: u32| mem.ram[(b & 0xFF_FFFF) as usize] as u32;
                            let b = ini_ssp.wrapping_sub(4);
                            let g = r(b) << 24 | r(b + 1) << 16 | r(b + 2) << 8 | r(b + 3);
                            let x = fin["ram"].as_array().unwrap().iter().fold([0u32; 4], |mut s, e| {
                                let o = (e[0].as_u64().unwrap() as u32).wrapping_sub(b & 0xFF_FFFF);
                                if o < 4 { s[o as usize] = e[1].as_u64().unwrap() as u32; }
                                s
                            });
                            format!("f.pc{:+}", g.wrapping_sub(x[0] << 24 | x[1] << 16 | x[2] << 8 | x[3]) as i32)
                        }
                    }
                    _ => "ram".to_string(),
                };
                if !kinds.contains(&k) {
                    kinds.push(k);
                }
            }
        }
        let len = t["length"].as_u64().unwrap() as u32;
        // グループ 0 例外かどうか: SSP が 14 減っている
        let is_g0 = u(fin, "ssp").wrapping_add(14) == if u(ini, "sr") & 0x2000 != 0 { u(ini, "ssp") } else { u(ini, "ssp") }
            && (fsr & 0x2000 != 0);
        st.total += 1;
        if is_g0 {
            st.g0_total += 1;
        }
        let ok = diff.is_empty();
        if !ok || (show_cyc && cyc != len) {
            kinds.sort();
            kinds.dedup();
            let mut key = format!("{}{} :: {}", if is_g0 { "[G0] " } else { "" }, skel(name), kinds.join(","));
            if cyc != len {
                key += &format!(" cyc{:+}", cyc as i32 - len as i32);
            }
            *st.sum.entry(key).or_insert(0) += 1;
        }
        if ok {
            st.pass += 1;
            if is_g0 {
                st.g0_pass += 1;
            }
        }
        if cyc == len {
            st.cyc_ok += 1;
        }
        if (!ok || (show_cyc && cyc != len && !is_g0)) && shown < show {
            shown += 1;
            st.log += &format!("--- {} {}(cyc got {} exp {})\n", name, if is_g0 { "[G0] " } else { "" }, cyc, len);
            st.log += &format!("  ini: sr={:04x} pc={:08x} prefetch={:04x} {:04x}\n", u(ini, "sr"), u(ini, "pc"), pf[0].as_u64().unwrap(), pf[1].as_u64().unwrap());
            st.log += &diff;
            st.log += &format!("  ini ram: {}\n  fin ram: {}\n  tx: {}\n", ini["ram"], fin["ram"], t["transactions"]);
        }
    }
    st
}

fn main() {
    let mut dir = "Z:/TEMP/x68k-build/harte/68000/v1".to_string();
    let mut show = 0usize;
    let mut show_cyc = false;
    let mut summary = false;
    let mut name_filter = None;
    let mut filters: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--dir" => dir = args.next().unwrap(),
            "--show" => show = args.next().unwrap().parse().unwrap(),
            "--cyc" => show_cyc = true,
            "--sum" => summary = true,
            "--name" => name_filter = Some(args.next().unwrap()),
            _ => filters.push(a),
        }
    }
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().ends_with(".json.gz"))
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy().to_string();
            filters.is_empty() || filters.iter().any(|f| n.starts_with(f.as_str()))
        })
        .collect();
    files.sort();
    let queue = Arc::new(Mutex::new(files.into_iter().enumerate().collect::<Vec<_>>()));
    let results = Arc::new(Mutex::new(Vec::new()));
    let nthreads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(12);
    let mut handles = Vec::new();
    for _ in 0..nthreads {
        let queue = queue.clone();
        let results = results.clone();
        let name_filter = name_filter.clone();
        handles.push(std::thread::spawn(move || {
            let mut mem = Mem::new();
            loop {
                let item = queue.lock().unwrap().pop();
                let Some((i, path)) = item else { break };
                let st = run_file(&path, show, show_cyc, &name_filter, &mut mem);
                results.lock().unwrap().push((i, st));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let mut results = results.lock().unwrap().clone();
    results.sort_by_key(|r| r.0);
    let (mut tt, mut tp, mut tc, mut tg, mut tgp) = (0u32, 0u32, 0u32, 0u32, 0u32);
    for (_, st) in &results {
        print!("{}", st.log);
        if summary {
            for (k, c) in &st.sum {
                println!("{:>5} {}", c, k);
            }
        }
    }
    println!("{:<14} {:>6} {:>6} {:>8}  {:>9} {:>11} {:>5}", "file", "pass", "total", "pass%", "cyc_ok", "g0 pass/tot", "excl");
    for (_, st) in &results {
        if st.total == 0 {
            continue;
        }
        println!(
            "{:<14} {:>6} {:>6} {:>7.2}%  {:>8.2}% {:>5}/{:<5} {:>5}{}",
            st.name,
            st.pass,
            st.total,
            st.pass as f64 * 100.0 / st.total as f64,
            st.cyc_ok as f64 * 100.0 / st.total as f64,
            st.g0_pass,
            st.g0_total,
            st.excluded,
            if st.pass == st.total { "" } else { "  <--" }
        );
        tt += st.total;
        tp += st.pass;
        tc += st.cyc_ok;
        tg += st.g0_total;
        tgp += st.g0_pass;
    }
    println!(
        "TOTAL pass {}/{} ({:.3}%)  cyc_ok {}/{} ({:.3}%)  g0 {}/{}",
        tp, tt, tp as f64 * 100.0 / tt.max(1) as f64, tc, tt, tc as f64 * 100.0 / tt.max(1) as f64, tgp, tg
    );
}
