//! イーサネットボードの相手側。エミュレータの中だけの小さな LAN と、外への中継（NAT）。
//!
//! 管理者権限もドライバも使わず、Windows のふつうのソケットだけで外へ出る。中の機械から見ると：
//!
//! ```text
//!   10.0.2.15   中の機械（DHCP で配る。手で設定するならこの番地、ネットマスク 255.255.255.0）
//!   10.0.2.2    ゲートウェイ兼 DNS サーバ（この中継そのもの）。ここへの TCP 接続は、ホストの 127.0.0.1 へつながる
//! ```
//!
//! - TCP：中の機械が出した接続を、こちらで受けて（[`smoltcp`]）、同じあて先へホストのソケットでつなぎ直し、中身を写す。
//! - UDP：送信元ポートごとにホストのソケットを 1 つ作って中継する。
//! - DHCP：上の番地を配る。DNS：A レコードだけ、ホストの名前解決（getaddrinfo）で答える。
//! - ICMP：10.0.2.2 への ping には答える。外への ping は通らない（ふつうのソケットでは出せない）。
//! - 外から中の機械への接続（待ち受け）はできない。
//!
//! 全部を 1 本のスレッドで回す。本体側とはフレーム（イーサネットの 1 パケット）をチャンネルでやり取りするだけ。

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpListenEndpoint};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;

pub const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
pub const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
/// 中継側のイーサネットアドレス
const GW_MAC: [u8; 6] = [0x02, 0x68, 0x30, 0x47, 0x57, 0x02];
const BROADCAST: [u8; 6] = [0xFF; 6];

/// TCP の 1 接続あたりのバッファ
const TCP_BUF: usize = 64 * 1024;
/// 同時に持つ TCP 接続の上限
const TCP_MAX: usize = 128;
/// 使われなくなった UDP の中継を片づけるまでの時間
const UDP_IDLE: Duration = Duration::from_secs(60);
const UDP_MAX: usize = 64;

/// 本体側の口。落とすと中継のスレッドも終わる。
pub struct Nat {
    to_nat: Sender<Vec<u8>>,
    from_nat: Receiver<Vec<u8>>,
}

impl Nat {
    pub fn start() -> Nat {
        let (to_nat, rx) = mpsc::channel::<Vec<u8>>();
        let (tx, from_nat) = mpsc::channel::<Vec<u8>>();
        let _ = std::thread::Builder::new().name("nat".into()).spawn(move || Worker::new(tx).run(rx));
        Nat { to_nat, from_nat }
    }

    /// 中の機械が送ったフレームを渡す
    pub fn send(&self, frame: Vec<u8>) {
        let _ = self.to_nat.send(frame);
    }

    /// ボードが送ったフレームを中継へ渡し、中継から届いたフレームをボードへ渡す（1 フレームごとに呼ぶ）
    pub fn pump(&self, net: &mut crate::ne2000::Ne2000) {
        // 環境変数 X68_NETLOG があれば、行き来するフレームの先頭を標準エラーへ書く（調査用）
        static LOG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let log = *LOG.get_or_init(|| std::env::var_os("X68_NETLOG").is_some());
        let dump = |dir: &str, f: &[u8]| {
            let head: String = f.iter().take(48).map(|b| format!("{:02x}", b)).collect();
            eprintln!("NET {} {:4} {}", dir, f.len(), head);
        };
        for f in net.tx.drain(..) {
            if log {
                dump("送", &f);
            }
            self.send(f);
        }
        while let Some(f) = self.recv() {
            if log {
                dump("受", &f);
            }
            net.receive(f);
        }
    }

    /// 中の機械へ届けるフレームを 1 つ取り出す
    pub fn recv(&self) -> Option<Vec<u8>> {
        self.from_nat.try_recv().ok()
    }
}

/// smoltcp に見せる「LAN の線」。受け取るフレームと送るフレームを溜めるだけ。
#[derive(Default)]
struct Wire {
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
}

struct WireRx(Vec<u8>);
struct WireTx<'a>(&'a mut Vec<Vec<u8>>);

impl RxToken for WireRx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for WireTx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = vec![0u8; len];
        let r = f(&mut buf);
        self.0.push(buf);
        r
    }
}

impl Device for Wire {
    type RxToken<'a> = WireRx;
    type TxToken<'a> = WireTx<'a>;

    fn receive(&mut self, _now: Instant) -> Option<(WireRx, WireTx<'_>)> {
        let f = self.rx.pop_front()?;
        Some((WireRx(f), WireTx(&mut self.tx)))
    }

    fn transmit(&mut self, _now: Instant) -> Option<WireTx<'_>> {
        Some(WireTx(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c
    }
}

/// TCP の接続の目印（中の機械の送信元ポート、あて先）
type Key = (u16, Ipv4Addr, u16);

enum Host {
    /// ホスト側でつないでいる途中。つながるまで、中の機械の SYN は持っておく。
    Connecting(Receiver<std::io::Result<TcpStream>>, Vec<u8>),
    Open(TcpStream),
}

struct Conn {
    key: Key,
    host: Host,
    handle: Option<SocketHandle>,
    /// 中の機械から受けて、まだホストへ書けていない分
    to_host: Vec<u8>,
    /// ホストから読んで、まだ中の機械へ送れていない分
    to_guest: Vec<u8>,
    host_eof: bool,
    guest_eof: bool,
    fin_sent: bool,
}

struct UdpFlow {
    sock: UdpSocket,
    /// 中の機械が送ったあて先のうち、ゲートウェイあてだったもの（返事の送信元を 10.0.2.2 に戻すため）
    via_gw: bool,
    last: std::time::Instant,
}

struct Worker {
    out: Sender<Vec<u8>>,
    wire: Wire,
    iface: Interface,
    sockets: SocketSet<'static>,
    conns: Vec<Conn>,
    udp: HashMap<u16, UdpFlow>,
    /// 名前解決の結果（別スレッドから届く）：できあがった返事のフレーム
    dns_tx: Sender<Vec<u8>>,
    dns_rx: Receiver<Vec<u8>>,
    guest_mac: [u8; 6],
}

fn now() -> Instant {
    Instant::now()
}

impl Worker {
    fn new(out: Sender<Vec<u8>>) -> Worker {
        let mut wire = Wire::default();
        let mut cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress(GW_MAC)));
        cfg.random_seed = 0x6830_0001;
        let mut iface = Interface::new(cfg, &mut wire, now());
        iface.update_ip_addrs(|a| {
            let _ = a.push(IpCidr::new(IpAddress::Ipv4(GATEWAY), 24));
        });
        // どのあて先の TCP も自分あてとして受ける（あて先ごとにソケットを作って、ホストのソケットへ中継する）
        let _ = iface.routes_mut().add_default_ipv4_route(GATEWAY);
        iface.set_any_ip(true);
        let (dns_tx, dns_rx) = mpsc::channel();
        Worker { out, wire, iface, sockets: SocketSet::new(Vec::new()), conns: Vec::new(), udp: HashMap::new(), dns_tx, dns_rx, guest_mac: BROADCAST }
    }

    fn run(mut self, rx: Receiver<Vec<u8>>) {
        loop {
            // 仕事が無いときは少し待つ。あるあいだは待たずに回す。
            let busy = !self.conns.is_empty() || !self.udp.is_empty();
            let first = if busy { rx.recv_timeout(Duration::from_millis(1)) } else { rx.recv_timeout(Duration::from_millis(20)) };
            match first {
                Ok(f) => self.from_guest(f),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            loop {
                match rx.try_recv() {
                    Ok(f) => self.from_guest(f),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            self.pump_tcp();
            self.iface.poll(now(), &mut self.wire, &mut self.sockets);
            self.pump_tcp();
            self.iface.poll(now(), &mut self.wire, &mut self.sockets);
            self.pump_udp();
            while let Ok(f) = self.dns_rx.try_recv() {
                self.wire.tx.push(f);
            }
            for f in self.wire.tx.drain(..) {
                if self.out.send(f).is_err() {
                    return;
                }
            }
        }
    }

    /// 中の機械が送ったフレームを振り分ける
    fn from_guest(&mut self, f: Vec<u8>) {
        if f.len() < 14 {
            return;
        }
        self.guest_mac.copy_from_slice(&f[6..12]);
        match u16::from_be_bytes([f[12], f[13]]) {
            0x0806 => {
                // ARP。any_ip のままだと「その番地は私です」と何にでも答えてしまい、中の機械が自分の番地を
                // 確かめる問い合わせ（DHCP のあとの重複検査）にまで答えるので、ゲートウェイあての問い合わせと、返事だけを通す。
                if f.len() >= 42 {
                    let op = u16::from_be_bytes([f[20], f[21]]);
                    let target = Ipv4Addr::new(f[38], f[39], f[40], f[41]);
                    if op == 2 || (op == 1 && target == GATEWAY) {
                        self.wire.rx.push_back(f);
                    }
                }
            }
            0x0800 => self.from_guest_ip(f),
            _ => {}
        }
    }

    fn from_guest_ip(&mut self, f: Vec<u8>) {
        let ip = &f[14..];
        if ip.len() < 20 || ip[0] >> 4 != 4 {
            return;
        }
        let ihl = ((ip[0] & 15) as usize) * 4;
        let total = (u16::from_be_bytes([ip[2], ip[3]]) as usize).min(ip.len());
        if ihl < 20 || total < ihl {
            return;
        }
        // 分割されたパケットは扱わない
        if u16::from_be_bytes([ip[6], ip[7]]) & 0x3FFF != 0 {
            return;
        }
        let src = Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]);
        let dst = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);
        let body = &ip[ihl..total];
        match ip[9] {
            17 if body.len() >= 8 => {
                let sport = u16::from_be_bytes([body[0], body[1]]);
                let dport = u16::from_be_bytes([body[2], body[3]]);
                let data = body[8..].to_vec();
                self.udp_from_guest(src, sport, dst, dport, data);
            }
            6 if body.len() >= 20 => {
                let sport = u16::from_be_bytes([body[0], body[1]]);
                let dport = u16::from_be_bytes([body[2], body[3]]);
                let flags = body[13];
                let key = (sport, dst, dport);
                // Some(true)＝つながっている接続、Some(false)＝ホスト側でつないでいる途中
                let known = self.conns.iter().find(|c| c.key == key).map(|c| c.handle.is_some());
                if flags & 0x12 == 0x02 {
                    // 新しい接続（SYN）。ホスト側でつなぎ始めて、つながったら中の機械に答える。
                    match known {
                        Some(true) => self.wire.rx.push_back(f),
                        // つないでいる途中の再送は捨てる（最初の SYN を持っている）
                        Some(false) => {}
                        None if self.conns.len() < TCP_MAX && src != dst => self.tcp_open(key, f),
                        None => {}
                    }
                } else {
                    self.wire.rx.push_back(f);
                }
            }
            1 => {
                if dst == GATEWAY {
                    self.wire.rx.push_back(f);
                }
            }
            _ => {}
        }
    }

    fn tcp_open(&mut self, key: Key, syn: Vec<u8>) {
        // ゲートウェイあては、ホスト自身（127.0.0.1）へ
        let ip = if key.1 == GATEWAY { Ipv4Addr::LOCALHOST } else { key.1 };
        let addr = SocketAddr::V4(SocketAddrV4::new(ip, key.2));
        let (tx, rx) = mpsc::channel();
        let ok = std::thread::Builder::new().name("nat-connect".into()).spawn(move || {
            let _ = tx.send(TcpStream::connect_timeout(&addr, Duration::from_secs(20)));
        });
        if ok.is_err() {
            return;
        }
        self.conns.push(Conn { key, host: Host::Connecting(rx, syn), handle: None, to_host: Vec::new(), to_guest: Vec::new(), host_eof: false, guest_eof: false, fin_sent: false });
    }

    fn pump_tcp(&mut self) {
        let mut i = 0;
        while i < self.conns.len() {
            if self.pump_conn(i) {
                i += 1;
            } else {
                let c = self.conns.swap_remove(i);
                if let Some(h) = c.handle {
                    self.sockets.remove(h);
                }
            }
        }
    }

    /// 1 つの接続を進める。片づけてよくなったら false。
    fn pump_conn(&mut self, i: usize) -> bool {
        let c = &mut self.conns[i];
        if let Host::Connecting(rx, syn) = &mut c.host {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => return true,
                Ok(Ok(s)) => {
                    let _ = s.set_nonblocking(true);
                    let _ = s.set_nodelay(true);
                    // つながったので、持っておいた SYN をいま受けたことにする
                    let mut sock = tcp::Socket::new(tcp::SocketBuffer::new(vec![0u8; TCP_BUF]), tcp::SocketBuffer::new(vec![0u8; TCP_BUF]));
                    sock.set_nagle_enabled(false);
                    sock.set_ack_delay(None);
                    if sock.listen(IpListenEndpoint { addr: Some(IpAddress::Ipv4(c.key.1)), port: c.key.2 }).is_err() {
                        return false;
                    }
                    c.handle = Some(self.sockets.add(sock));
                    self.wire.rx.push_back(std::mem::take(syn));
                    c.host = Host::Open(s);
                    return true;
                }
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                    // つながらなかった。SYN を待ち受けなしで受ければ、接続拒否（RST）が返る。
                    self.wire.rx.push_back(std::mem::take(syn));
                    return false;
                }
            }
        }
        let Host::Open(stream) = &mut c.host else { return false };
        let Some(h) = c.handle else { return false };
        let sock = self.sockets.get_mut::<tcp::Socket>(h);
        if sock.state() == tcp::State::Closed {
            return false;
        }
        // 中の機械 → ホスト
        while c.to_host.len() < TCP_BUF && sock.can_recv() {
            let mut buf = [0u8; 4096];
            match sock.recv_slice(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => c.to_host.extend_from_slice(&buf[..n]),
            }
        }
        if !c.to_host.is_empty() {
            match stream.write(&c.to_host) {
                Ok(n) => {
                    c.to_host.drain(..n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    sock.abort();
                    return true;
                }
            }
        }
        // 中の機械が送り終えた（FIN）ら、ホスト側も送り終える
        if !c.guest_eof && c.to_host.is_empty() && !sock.may_recv() && sock.state() != tcp::State::Listen && sock.state() != tcp::State::SynReceived {
            c.guest_eof = true;
            let _ = stream.shutdown(Shutdown::Write);
        }
        // ホスト → 中の機械
        if c.to_guest.is_empty() && !c.host_eof {
            let mut buf = [0u8; 16384];
            match stream.read(&mut buf) {
                Ok(0) => c.host_eof = true,
                Ok(n) => c.to_guest.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    sock.abort();
                    return true;
                }
            }
        }
        if !c.to_guest.is_empty() && sock.can_send() {
            if let Ok(n) = sock.send_slice(&c.to_guest) {
                c.to_guest.drain(..n);
            }
        }
        if c.host_eof && c.to_guest.is_empty() && !c.fin_sent && sock.may_send() {
            c.fin_sent = true;
            sock.close();
        }
        true
    }

    fn udp_from_guest(&mut self, src: Ipv4Addr, sport: u16, dst: Ipv4Addr, dport: u16, data: Vec<u8>) {
        if dport == 67 {
            if let Some(reply) = dhcp_reply(&data) {
                let f = udp_frame(GW_MAC, BROADCAST, GATEWAY, 67, Ipv4Addr::BROADCAST, 68, &reply);
                self.wire.tx.push(f);
            }
            return;
        }
        if dst == GATEWAY && dport == 53 {
            // 名前解決は時間がかかることがあるので、別スレッドで
            let (tx, mac) = (self.dns_tx.clone(), self.guest_mac);
            let _ = std::thread::Builder::new().name("nat-dns".into()).spawn(move || {
                if let Some(reply) = dns_reply(&data) {
                    let _ = tx.send(udp_frame(GW_MAC, mac, GATEWAY, 53, src, sport, &reply));
                }
            });
            return;
        }
        if dst.is_broadcast() || dst.is_multicast() || dst.octets()[3] == 255 && dst.octets()[..3] == GATEWAY.octets()[..3] {
            return;
        }
        if !self.udp.contains_key(&sport) {
            if self.udp.len() >= UDP_MAX {
                return;
            }
            let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else { return };
            let _ = sock.set_nonblocking(true);
            self.udp.insert(sport, UdpFlow { sock, via_gw: false, last: std::time::Instant::now() });
        }
        let flow = self.udp.get_mut(&sport).unwrap();
        flow.last = std::time::Instant::now();
        flow.via_gw = dst == GATEWAY;
        let ip = if dst == GATEWAY { Ipv4Addr::LOCALHOST } else { dst };
        let _ = flow.sock.send_to(&data, SocketAddrV4::new(ip, dport));
    }

    fn pump_udp(&mut self) {
        let mut buf = [0u8; 2048];
        let mac = self.guest_mac;
        for (&port, flow) in self.udp.iter_mut() {
            while let Ok((n, from)) = flow.sock.recv_from(&mut buf) {
                let SocketAddr::V4(from) = from else { continue };
                if n > 1472 {
                    continue;
                }
                let ip = if flow.via_gw && from.ip().is_loopback() { GATEWAY } else { *from.ip() };
                self.wire.tx.push(udp_frame(GW_MAC, mac, ip, from.port(), GUEST, port, &buf[..n]));
                flow.last = std::time::Instant::now();
            }
        }
        self.udp.retain(|_, f| f.last.elapsed() < UDP_IDLE);
    }
}

fn checksum(data: &[u8]) -> u16 {
    let mut sum = 0u32;
    for c in data.chunks(2) {
        sum += ((c[0] as u32) << 8) | *c.get(1).unwrap_or(&0) as u32;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// イーサネット＋IPv4＋UDP のフレームを作る（UDP のチェックサムは省く）
fn udp_frame(smac: [u8; 6], dmac: [u8; 6], sip: Ipv4Addr, sport: u16, dip: Ipv4Addr, dport: u16, data: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(42 + data.len());
    f.extend_from_slice(&dmac);
    f.extend_from_slice(&smac);
    f.extend_from_slice(&[0x08, 0x00]);
    let total = (28 + data.len()) as u16;
    let mut ip = [0u8; 20];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&total.to_be_bytes());
    ip[6] = 0x40;
    ip[8] = 64;
    ip[9] = 17;
    ip[12..16].copy_from_slice(&sip.octets());
    ip[16..20].copy_from_slice(&dip.octets());
    let c = checksum(&ip);
    ip[10..12].copy_from_slice(&c.to_be_bytes());
    f.extend_from_slice(&ip);
    f.extend_from_slice(&sport.to_be_bytes());
    f.extend_from_slice(&dport.to_be_bytes());
    f.extend_from_slice(&((8 + data.len()) as u16).to_be_bytes());
    f.extend_from_slice(&[0, 0]);
    f.extend_from_slice(data);
    f
}

/// DHCP の問い合わせへの返事（BOOTP の中身）。DISCOVER には OFFER、REQUEST には ACK。
fn dhcp_reply(q: &[u8]) -> Option<Vec<u8>> {
    if q.len() < 240 || q[0] != 1 || q[236..240] != [99, 130, 83, 99] {
        return None;
    }
    let mut kind = 0;
    let mut i = 240;
    while i + 1 < q.len() && q[i] != 255 {
        if q[i] == 0 {
            i += 1;
            continue;
        }
        let len = q[i + 1] as usize;
        if q[i] == 53 && len == 1 && i + 2 < q.len() {
            kind = q[i + 2];
        }
        i += 2 + len;
    }
    let answer = match kind {
        1 => 2,
        3 => 5,
        _ => return None,
    };
    let mut r = vec![0u8; 240];
    r[0] = 2;
    r[1] = 1;
    r[2] = 6;
    r[4..8].copy_from_slice(&q[4..8]);
    r[10..12].copy_from_slice(&q[10..12]);
    r[16..20].copy_from_slice(&GUEST.octets());
    r[20..24].copy_from_slice(&GATEWAY.octets());
    r[28..44].copy_from_slice(&q[28..44]);
    r[236..240].copy_from_slice(&[99, 130, 83, 99]);
    r.extend_from_slice(&[53, 1, answer]);
    r.extend_from_slice(&[54, 4]);
    r.extend_from_slice(&GATEWAY.octets());
    r.extend_from_slice(&[51, 4]);
    r.extend_from_slice(&86400u32.to_be_bytes());
    r.extend_from_slice(&[1, 4]);
    r.extend_from_slice(&NETMASK.octets());
    r.extend_from_slice(&[3, 4]);
    r.extend_from_slice(&GATEWAY.octets());
    r.extend_from_slice(&[6, 4]);
    r.extend_from_slice(&GATEWAY.octets());
    r.push(255);
    // BOOTP の最小の長さ（300 バイト）まで埋める
    if r.len() < 300 {
        r.resize(300, 0);
    }
    Some(r)
}

/// DNS の問い合わせから名前と種類を取り出す。（名前、種類、質問の終わりの位置）
fn dns_question(q: &[u8]) -> Option<(String, u16, usize)> {
    if q.len() < 17 || q[2] & 0x80 != 0 || u16::from_be_bytes([q[4], q[5]]) != 1 {
        return None;
    }
    let mut name = String::new();
    let mut i = 12;
    loop {
        let len = *q.get(i)? as usize;
        if len == 0 {
            i += 1;
            break;
        }
        if len > 63 {
            return None;
        }
        let label = q.get(i + 1..i + 1 + len)?;
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(std::str::from_utf8(label).ok()?);
        i += 1 + len;
    }
    let qtype = u16::from_be_bytes([*q.get(i)?, *q.get(i + 1)?]);
    q.get(i + 3)?;
    Some((name, qtype, i + 4))
}

/// DNS の返事を作る。A レコード（IPv4 の番地）だけ、ホストの名前解決で答える。ほかの種類は「答えなし」。
fn dns_reply(q: &[u8]) -> Option<Vec<u8>> {
    let (name, qtype, end) = dns_question(q)?;
    let addrs: Option<Vec<Ipv4Addr>> = if qtype == 1 { Some(resolve(&name)) } else { None };
    Some(dns_answer(q, end, addrs.as_deref()))
}

fn resolve(name: &str) -> Vec<Ipv4Addr> {
    let mut v: Vec<Ipv4Addr> = match (name, 0).to_socket_addrs() {
        Ok(it) => it
            .filter_map(|a| match a {
                SocketAddr::V4(a) => Some(*a.ip()),
                _ => None,
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    v.dedup();
    v.truncate(8);
    v
}

/// `addrs` が Some で空なら「その名前は無い」、None なら「この種類の答えは無い」
fn dns_answer(q: &[u8], end: usize, addrs: Option<&[Ipv4Addr]>) -> Vec<u8> {
    let mut r = q[..end].to_vec();
    let rcode = if matches!(addrs, Some(a) if a.is_empty()) { 3 } else { 0 };
    // 返事、再帰あり。問い合わせの RD ビットはそのまま返す。
    r[2] = 0x80 | (q[2] & 0x01);
    r[3] = 0x80 | rcode;
    let n = addrs.map_or(0, |a| a.len()) as u16;
    r[6..8].copy_from_slice(&n.to_be_bytes());
    r[8..12].copy_from_slice(&[0; 4]);
    for a in addrs.unwrap_or(&[]) {
        // 名前は質問の位置（12）を指す。種類 A、クラス IN、TTL 60 秒、長さ 4。
        r.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
        r.extend_from_slice(&a.octets());
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0x02, 0x68, 0x30, 0x4E, 0x58, 0x01];

    fn eth(dst: [u8; 6], kind: u16, body: &[u8]) -> Vec<u8> {
        let mut f = dst.to_vec();
        f.extend_from_slice(&MAC);
        f.extend_from_slice(&kind.to_be_bytes());
        f.extend_from_slice(body);
        f
    }

    fn wait(nat: &Nat, ms: u64) -> Option<Vec<u8>> {
        let t = std::time::Instant::now();
        while t.elapsed() < Duration::from_millis(ms) {
            if let Some(f) = nat.recv() {
                return Some(f);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    }

    fn arp(op: u16, target: Ipv4Addr) -> Vec<u8> {
        let mut b = vec![0, 1, 8, 0, 6, 4, 0, op as u8];
        b.extend_from_slice(&MAC);
        b.extend_from_slice(&GUEST.octets());
        b.extend_from_slice(&[0; 6]);
        b.extend_from_slice(&target.octets());
        eth(BROADCAST, 0x0806, &b)
    }

    #[test]
    fn answers_arp_only_for_gateway() {
        let nat = Nat::start();
        nat.send(arp(1, GUEST));
        nat.send(arp(1, Ipv4Addr::new(10, 0, 2, 99)));
        assert!(wait(&nat, 150).is_none());
        nat.send(arp(1, GATEWAY));
        let f = wait(&nat, 1000).expect("ARP の返事");
        assert_eq!(&f[12..14], &[0x08, 0x06]);
        assert_eq!(&f[22..28], &GW_MAC);
        assert_eq!(&f[28..32], &GATEWAY.octets());
    }

    #[test]
    fn dhcp_offers_and_acks() {
        let mut q = vec![0u8; 240];
        q[0] = 1;
        q[4..8].copy_from_slice(&[1, 2, 3, 4]);
        q[28..34].copy_from_slice(&MAC);
        q[236..240].copy_from_slice(&[99, 130, 83, 99]);
        q.extend_from_slice(&[53, 1, 1, 255]);
        let r = dhcp_reply(&q).unwrap();
        assert_eq!(r[0], 2);
        assert_eq!(&r[4..8], &[1, 2, 3, 4]);
        assert_eq!(&r[16..20], &GUEST.octets());
        assert_eq!(&r[240..243], &[53, 1, 2]);
        q[242] = 3;
        assert_eq!(&dhcp_reply(&q).unwrap()[240..243], &[53, 1, 5]);
        q[242] = 7;
        assert!(dhcp_reply(&q).is_none());
    }

    #[test]
    fn dns_parses_and_answers() {
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        q.extend_from_slice(b"\x07example\x03org\x00");
        q.extend_from_slice(&[0, 1, 0, 1]);
        let (name, qtype, end) = dns_question(&q).unwrap();
        assert_eq!((name.as_str(), qtype, end), ("example.org", 1, q.len()));
        let r = dns_answer(&q, end, Some(&[Ipv4Addr::new(192, 0, 2, 7)]));
        assert_eq!(&r[..4], &[0x12, 0x34, 0x81, 0x80]);
        assert_eq!(&r[6..8], &[0, 1]);
        assert_eq!(&r[r.len() - 4..], &[192, 0, 2, 7]);
        // 見つからなければ「その名前は無い」、A 以外は答えなし
        assert_eq!(dns_answer(&q, end, Some(&[]))[3], 0x83);
        assert_eq!(dns_answer(&q, end, None)[3], 0x80);
    }

    #[test]
    fn udp_frame_has_valid_ip_checksum() {
        let f = udp_frame(GW_MAC, MAC, GATEWAY, 53, GUEST, 1234, b"hello");
        assert_eq!(f.len(), 42 + 5);
        assert_eq!(checksum(&f[14..34]), 0);
        assert_eq!(&f[42..], b"hello");
    }

    /// 中の機械の代わりに smoltcp の TCP ソケットで、ホストの上に立てたサーバへ「ゲートウェイあて」でつなぎ、往復させる
    #[test]
    fn relays_tcp_to_host() {
        use std::net::TcpListener;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 5];
            s.read_exact(&mut buf).unwrap();
            let mut out = buf.to_vec();
            out.reverse();
            s.write_all(&out).unwrap();
        });
        let nat = Nat::start();
        let mut wire = Wire::default();
        let mut iface = Interface::new(Config::new(HardwareAddress::Ethernet(EthernetAddress(MAC))), &mut wire, now());
        iface.update_ip_addrs(|a| {
            let _ = a.push(IpCidr::new(IpAddress::Ipv4(GUEST), 24));
        });
        let _ = iface.routes_mut().add_default_ipv4_route(GATEWAY);
        let mut sockets = SocketSet::new(Vec::new());
        let h = sockets.add(tcp::Socket::new(tcp::SocketBuffer::new(vec![0u8; 4096]), tcp::SocketBuffer::new(vec![0u8; 4096])));
        sockets.get_mut::<tcp::Socket>(h).connect(iface.context(), (IpAddress::Ipv4(GATEWAY), port), 40000).unwrap();
        let (mut sent, mut got) = (false, Vec::new());
        let t = std::time::Instant::now();
        while t.elapsed() < Duration::from_secs(10) && got.len() < 5 {
            iface.poll(now(), &mut wire, &mut sockets);
            for f in wire.tx.drain(..) {
                nat.send(f);
            }
            while let Some(f) = nat.recv() {
                wire.rx.push_back(f);
            }
            let s = sockets.get_mut::<tcp::Socket>(h);
            if !sent && s.can_send() {
                s.send_slice(b"hello").unwrap();
                sent = true;
            }
            if s.can_recv() {
                let mut buf = [0u8; 16];
                let n = s.recv_slice(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(got, b"olleh");
    }
}
