//! 网络工具：UDP socket 设置、本机地址、局域网发现。

use crate::protocol::{self, Announce, Kind, Packet};
use anyhow::{Context, Result};
use socket2::{Domain, Protocol, Socket, Type};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

/// DSCP EF（加急转发，0x2E<<2）。支持 QoS 的路由器/交换机会优先转发音频包。
const TOS_EF: u32 = 0xB8;

/// 创建 UDP socket：绑定地址、DSCP EF、适中的收发缓冲、允许广播。
pub fn udp_socket(bind_port: u16) -> Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = s.set_tos_v4(TOS_EF);
    let _ = s.set_broadcast(true);
    // 接收缓冲不宜过大：我们宁可在内核丢包也不要排队（排队 = 延迟）。
    // 但要容纳一次 GUI 卡顿/调度抖动期间到达的包（约 100ms）。
    let _ = s.set_recv_buffer_size(256 * 1024);
    let _ = s.set_send_buffer_size(256 * 1024);
    let addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, bind_port);
    s.bind(&addr.into())
        .with_context(|| tf!("无法绑定 UDP 端口 {bind_port}（是否被占用？）", "Cannot bind UDP port {bind_port} (already in use?)"))?;
    disable_udp_connreset(&s);
    Ok(s.into())
}

/// Windows 上向已关闭端口发 UDP 后，下一次 recv 会收到 WSAECONNRESET（10054）。
/// 用 SIO_UDP_CONNRESET 关掉这个行为；其他平台无需处理。
#[cfg(windows)]
fn disable_udp_connreset(s: &Socket) {
    use std::os::windows::io::AsRawSocket;
    const SIO_UDP_CONNRESET: u32 = 0x9800000C;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAIoctl(
            s: usize,
            code: u32,
            inbuf: *const core::ffi::c_void,
            inlen: u32,
            outbuf: *mut core::ffi::c_void,
            outlen: u32,
            ret: *mut u32,
            ov: *mut core::ffi::c_void,
            cr: *mut core::ffi::c_void,
        ) -> i32;
    }
    let off: u32 = 0;
    let mut ret = 0u32;
    unsafe {
        WSAIoctl(
            s.as_raw_socket() as usize,
            SIO_UDP_CONNRESET,
            &off as *const u32 as *const _,
            4,
            std::ptr::null_mut(),
            0,
            &mut ret,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
    }
}
#[cfg(not(windows))]
fn disable_udp_connreset(_: &Socket) {}

/// recv 出错时是否应忽略并继续（超时、被中断、Windows 的 ICMP 回弹）。
pub fn is_transient(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted | ErrorKind::ConnectionReset
    )
}

/// 解析 "host"、"host:port"、"1.2.3.4" 等形式。
pub fn resolve(server: &str) -> Result<SocketAddr> {
    let s = server.trim();
    let with_port = if s.contains(':') {
        s.to_string()
    } else {
        format!("{s}:{}", protocol::DEFAULT_PORT)
    };
    with_port
        .to_socket_addrs()
        .with_context(|| tf!("无法解析地址：{s}", "Cannot resolve address: {s}"))?
        .find(|a| a.is_ipv4())
        .with_context(|| tf!("{s} 没有 IPv4 地址", "{s} has no IPv4 address"))
}

/// 本机所有非回环 IPv4 地址（显示给用户手动连接用）。
pub fn local_ipv4() -> Vec<Ipv4Addr> {
    let mut v: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) if !a.ip.is_loopback() && !a.ip.is_link_local() => Some(a.ip),
            _ => None,
        })
        .collect();
    // 私有网段排在前面
    v.sort_by_key(|ip| !ip.is_private());
    v.dedup();
    v
}

/// 给人看的本机地址：最可能是真实局域网网卡的排在最前面。
/// 虚拟网卡（VPN、代理 TUN、虚拟机/容器网桥）的地址也能用，但放在后面，避免用户填错。
pub fn display_ipv4() -> Vec<Ipv4Addr> {
    let mut v: Vec<(u8, Ipv4Addr)> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) if !a.ip.is_loopback() && !a.ip.is_link_local() => {
                let name = i.name.to_ascii_lowercase();
                let o = a.ip.octets();
                let virt_name = ["utun", "bridge", "vnic", "vethernet", "docker", "tailscale", "vmware", "virtualbox", "vbox", "feth", "orb", "wsl", "hyper-v", "zerotier", "wireguard", "tun", "tap"]
                    .iter()
                    .any(|k| name.contains(k));
                let virt_ip = (o[0] == 198 && (o[1] & 0xfe) == 18) || (o[0] == 100 && (o[1] & 0xc0) == 64);
                let rank = if virt_ip || o[3] == 0 {
                    3
                } else if virt_name {
                    2
                } else if a.ip.is_private() {
                    0
                } else {
                    1
                };
                Some((rank, a.ip))
            }
            _ => None,
        })
        .collect();
    v.sort();
    v.dedup_by_key(|x| x.1);
    v.into_iter().map(|x| x.1).collect()
}

fn broadcast_targets() -> Vec<Ipv4Addr> {
    let mut v = vec![Ipv4Addr::BROADCAST];
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(a) = i.addr {
            if let Some(b) = a.broadcast {
                if !a.ip.is_loopback() && !v.contains(&b) {
                    v.push(b);
                }
            }
        }
    }
    v
}

#[derive(Clone, Debug)]
pub struct Found {
    pub addr: SocketAddr,
    pub info: Announce,
    pub rtt: Duration,
}

/// 向局域网广播 DISCOVER，收集 `wait` 时间内回复的发送端。
pub fn discover(port: u16, wait: Duration) -> Vec<Found> {
    let Ok(sock) = udp_socket(0) else { return vec![] };
    let mut b = Vec::new();
    protocol::encode_simple(&mut b, Kind::Discover);
    let t0 = Instant::now();
    for ip in broadcast_targets() {
        let _ = sock.send_to(&b, SocketAddrV4::new(ip, port));
    }
    // 回环地址也问一下，方便同一台机器上测试
    let _ = sock.send_to(&b, SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let mut found: Vec<Found> = Vec::new();
    let mut buf = [0u8; 1500];
    let deadline = t0 + wait;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let _ = sock.set_read_timeout(Some(deadline - now));
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                if let Some(Packet::Announce(a)) = protocol::decode(&buf[..n]) {
                    // 同一台机器可能从多个地址回复（含 127.0.0.1），按名字+端口去重，优先非回环地址
                    let dup = found.iter_mut().find(|f| f.info.name == a.name && f.addr.port() == from.port());
                    match dup {
                        Some(f) if f.addr.ip().is_loopback() && !from.ip().is_loopback() => {
                            f.addr = from;
                        }
                        Some(_) => {}
                        None => found.push(Found {
                            addr: from,
                            info: a,
                            rtt: t0.elapsed(),
                        }),
                    }
                }
            }
            Err(e) if is_transient(&e) => continue,
            Err(_) => break,
        }
    }
    found
}

pub fn os_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    }
}

pub fn default_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("scutil")
                .args(["--get", "ComputerName"])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| tf!("{} 设备", "{} device", os_name()))
}
