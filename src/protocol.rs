//! 线协议（UDP，小端序）。
//!
//! 设计原则：一个 UDP 包 = 一个完整的音频帧组，无分片、无握手、无重传。
//! 接收端周期性发送 SUBSCRIBE 作为心跳，发送端据此维护订阅者列表，
//! 断线重连天然成立（接收端只要继续发心跳即可）。
//!
//! 公共头 4 字节：magic "LR" | version | kind

pub const MAGIC: [u8; 2] = *b"LR";
pub const VERSION: u8 = 1;
pub const DEFAULT_PORT: u16 = 47800;

/// 单包最大 UDP 负载，保证在 1500 MTU 的以太网/Wi-Fi 上不分片。
pub const MAX_PACKET: usize = 1472;
pub const AUDIO_HEADER_LEN: usize = 24;
/// 单包最多能放多少个 i16 采样。
pub const MAX_SAMPLES_PER_PACKET: usize = (MAX_PACKET - AUDIO_HEADER_LEN) / 2;

const MAX_NAME: usize = 64;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Audio = 1,
    Subscribe = 2,
    Unsubscribe = 3,
    Ping = 4,
    Pong = 5,
    Discover = 6,
    Announce = 7,
    Reject = 8,
}

impl Kind {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Kind::Audio,
            2 => Kind::Subscribe,
            3 => Kind::Unsubscribe,
            4 => Kind::Ping,
            5 => Kind::Pong,
            6 => Kind::Discover,
            7 => Kind::Announce,
            8 => Kind::Reject,
            _ => return None,
        })
    }
}

/// 音频包头。负载紧随其后：交错存放的 i16 PCM。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioHeader {
    pub seq: u32,
    /// 发送端单调时钟（微秒），对应这一包第一帧的采集时刻。
    pub ts_us: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub frames: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subscribe {
    pub name: String,
    pub pin: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ping {
    pub id: u32,
    /// 接收端本地时钟（微秒），原样回显。
    pub t_us: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pong {
    pub id: u32,
    pub echo_t_us: u64,
    /// 发送端回包时刻的单调时钟，用于估计两端时钟偏移 → 计算单向抖动。
    pub sender_now_us: u64,
    /// 发送端采集设备的延迟（采集时刻 → 回调时刻），用于端到端延迟估计。
    /// 采集 → 发出（采集设备延迟 + 数据在发送端停留的时间）。
    pub capture_latency_us: u32,
    /// 发送端每包帧数。
    pub packet_frames: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Announce {
    pub name: String,
    pub os: String,
    pub source: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub needs_pin: bool,
    pub clients: u8,
    /// 对方程序版本（追加在报文末尾；旧版本不发也不读，空串 = 未知）。
    pub app_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Packet<'a> {
    Audio(AudioHeader, &'a [u8]),
    Subscribe(Subscribe),
    Unsubscribe,
    Ping(Ping),
    Pong(Pong),
    Discover,
    Announce(Announce),
    Reject(String),
}

fn put_header(buf: &mut Vec<u8>, kind: Kind) {
    buf.clear();
    buf.extend_from_slice(&MAGIC);
    buf.push(VERSION);
    buf.push(kind as u8);
}

fn put_str(buf: &mut Vec<u8>, s: &str) {
    let mut end = s.len().min(MAX_NAME);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    buf.push(end as u8);
    buf.extend_from_slice(&s.as_bytes()[..end]);
}

/// 把音频包头写进 `out[..AUDIO_HEADER_LEN]`。发送端在实时回调里调用，零分配。
#[inline]
pub fn write_audio_header(out: &mut [u8], h: &AudioHeader) {
    out[0..2].copy_from_slice(&MAGIC);
    out[2] = VERSION;
    out[3] = Kind::Audio as u8;
    out[4..8].copy_from_slice(&h.seq.to_le_bytes());
    out[8..16].copy_from_slice(&h.ts_us.to_le_bytes());
    out[16..20].copy_from_slice(&h.sample_rate.to_le_bytes());
    out[20] = h.channels;
    out[21] = 0; // 采样格式：0 = i16，保留扩展
    out[22..24].copy_from_slice(&h.frames.to_le_bytes());
}

pub fn encode_subscribe(buf: &mut Vec<u8>, s: &Subscribe) {
    put_header(buf, Kind::Subscribe);
    buf.extend_from_slice(&s.pin.to_le_bytes());
    put_str(buf, &s.name);
}

pub fn encode_simple(buf: &mut Vec<u8>, kind: Kind) {
    put_header(buf, kind);
}

pub fn encode_ping(buf: &mut Vec<u8>, p: &Ping) {
    put_header(buf, Kind::Ping);
    buf.extend_from_slice(&p.id.to_le_bytes());
    buf.extend_from_slice(&p.t_us.to_le_bytes());
}

pub fn encode_pong(buf: &mut Vec<u8>, p: &Pong) {
    put_header(buf, Kind::Pong);
    buf.extend_from_slice(&p.id.to_le_bytes());
    buf.extend_from_slice(&p.echo_t_us.to_le_bytes());
    buf.extend_from_slice(&p.sender_now_us.to_le_bytes());
    buf.extend_from_slice(&p.capture_latency_us.to_le_bytes());
    buf.extend_from_slice(&p.packet_frames.to_le_bytes());
}

pub fn encode_announce(buf: &mut Vec<u8>, a: &Announce) {
    put_header(buf, Kind::Announce);
    buf.extend_from_slice(&a.sample_rate.to_le_bytes());
    buf.push(a.channels);
    buf.push(a.needs_pin as u8);
    buf.push(a.clients);
    put_str(buf, &a.name);
    put_str(buf, &a.os);
    put_str(buf, &a.source);
    put_str(buf, &a.app_version);
}

pub fn encode_reject(buf: &mut Vec<u8>, reason: &str) {
    put_header(buf, Kind::Reject);
    put_str(buf, reason);
}

struct Reader<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.i..self.i + n)?;
        self.i += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u8()? as usize;
        Some(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
}

/// 是 LatRelay 的包但协议版本不同：返回对方的版本号。
pub fn foreign_version(b: &[u8]) -> Option<u8> {
    (b.len() >= 4 && b[0..2] == MAGIC && b[2] != VERSION).then(|| b[2])
}

pub fn decode(b: &[u8]) -> Option<Packet<'_>> {
    if b.len() < 4 || b[0..2] != MAGIC || b[2] != VERSION {
        return None;
    }
    let kind = Kind::from_u8(b[3])?;
    let mut r = Reader { b, i: 4 };
    Some(match kind {
        Kind::Audio => {
            let seq = r.u32()?;
            let ts_us = r.u64()?;
            let sample_rate = r.u32()?;
            let channels = r.u8()?;
            let fmt = r.u8()?;
            let frames = r.u16()?;
            if fmt != 0 || channels == 0 || sample_rate == 0 {
                return None;
            }
            let len = frames as usize * channels as usize * 2;
            let payload = r.take(len)?;
            Packet::Audio(
                AudioHeader {
                    seq,
                    ts_us,
                    sample_rate,
                    channels,
                    frames,
                },
                payload,
            )
        }
        Kind::Subscribe => {
            let pin = r.u32()?;
            let name = r.str()?;
            Packet::Subscribe(Subscribe { name, pin })
        }
        Kind::Unsubscribe => Packet::Unsubscribe,
        Kind::Ping => Packet::Ping(Ping {
            id: r.u32()?,
            t_us: r.u64()?,
        }),
        Kind::Pong => Packet::Pong(Pong {
            id: r.u32()?,
            echo_t_us: r.u64()?,
            sender_now_us: r.u64()?,
            capture_latency_us: r.u32()?,
            packet_frames: r.u16()?,
        }),
        Kind::Discover => Packet::Discover,
        Kind::Announce => {
            let sample_rate = r.u32()?;
            let channels = r.u8()?;
            let needs_pin = r.u8()? != 0;
            let clients = r.u8()?;
            Packet::Announce(Announce {
                name: r.str()?,
                os: r.str()?,
                source: r.str()?,
                sample_rate,
                channels,
                needs_pin,
                clients,
                app_version: r.str().unwrap_or_default(),
            })
        }
        Kind::Reject => Packet::Reject(r.str()?),
    })
}

/// 进程内单调时钟（微秒）。两端各自独立，不需要同步。
pub fn now_us() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_micros() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_roundtrip() {
        let h = AudioHeader {
            seq: 42,
            ts_us: 123_456_789,
            sample_rate: 48000,
            channels: 2,
            frames: 3,
        };
        let mut buf = vec![0u8; AUDIO_HEADER_LEN + 12];
        write_audio_header(&mut buf, &h);
        for (i, b) in buf[AUDIO_HEADER_LEN..].iter_mut().enumerate() {
            *b = i as u8;
        }
        match decode(&buf).unwrap() {
            Packet::Audio(h2, p) => {
                assert_eq!(h, h2);
                assert_eq!(p.len(), 12);
                assert_eq!(p[5], 5);
            }
            _ => panic!(),
        }
        // 截断的包必须被拒绝
        assert!(decode(&buf[..buf.len() - 1]).is_none());
    }

    #[test]
    fn control_roundtrip() {
        let mut b = Vec::new();
        encode_subscribe(&mut b, &Subscribe { name: "电竞主机".into(), pin: 7 });
        assert_eq!(
            decode(&b),
            Some(Packet::Subscribe(Subscribe { name: "电竞主机".into(), pin: 7 }))
        );
        let a = Announce {
            name: "PC".into(),
            os: "windows".into(),
            source: "系统声音".into(),
            sample_rate: 48000,
            channels: 2,
            needs_pin: true,
            clients: 1,
            app_version: "0.3.1".into(),
        };
        encode_announce(&mut b, &a);
        assert_eq!(decode(&b), Some(Packet::Announce(a.clone())));
        // 旧版本发的报文末尾没有版本号：照样能解，版本为空
        let n = b.len() - 1 - a.app_version.len();
        assert_eq!(decode(&b[..n]), Some(Packet::Announce(Announce { app_version: String::new(), ..a })));
        let p = Pong { id: 1, echo_t_us: 2, sender_now_us: 3, capture_latency_us: 4, packet_frames: 96 };
        encode_pong(&mut b, &p);
        assert_eq!(decode(&b), Some(Packet::Pong(p)));
        assert!(decode(b"XX\x01\x01").is_none());
    }

    #[test]
    fn long_utf8_name_is_truncated_on_char_boundary() {
        let mut b = Vec::new();
        let name = "延".repeat(40); // 120 字节
        encode_subscribe(&mut b, &Subscribe { name, pin: 0 });
        match decode(&b) {
            Some(Packet::Subscribe(s)) => assert_eq!(s.name.chars().count(), 21),
            _ => panic!(),
        }
    }
}
