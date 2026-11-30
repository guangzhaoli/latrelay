//! 发送端：采集 → DSP → 打包 → UDP 发给所有订阅者。
//!
//! 低延迟要点：
//! - 在采集回调里直接打包、直接 `send_to`，不经过任何队列或额外线程；
//! - 包长默认 2ms（48kHz 下 96 帧），打包延迟只有 2ms；
//! - 未压缩 PCM（i16）：零编解码延迟、零编解码 CPU。千兆/百兆有线和 5GHz Wi-Fi 都绰绰有余
//!   （48kHz 立体声 ≈ 1.5 Mbps）；
//! - 没有订阅者时回调直接返回，几乎零开销。

use crate::audio;
use crate::i18n::tr;
use crate::dsp::{Dsp, DspParams};
use crate::protocol::{self, AudioHeader, Packet, AUDIO_HEADER_LEN, MAX_PACKET};
use anyhow::Result;
use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelMode {
    Auto,
    Mono,
    Stereo,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SenderConfig {
    /// 设备名；None = 系统默认。
    pub source: Option<String>,
    /// true = 采集播放设备的声音（系统声音/游戏声音）；false = 采集麦克风等输入设备。
    pub loopback: bool,
    pub port: u16,
    pub packet_ms: f32,
    /// 设备缓冲帧数，0 = 设备默认。
    pub buffer_frames: u32,
    pub channels: ChannelMode,
    pub gain_db: f32,
    pub gate: bool,
    pub gate_db: f32,
    pub denoise: bool,
    /// 回声消除（仅麦克风）：消掉本机 LatRelay 接收端播放、又被麦克风收进来的声音。+10ms（与降噪共用）。
    pub aec: bool,
    /// 自动增益（仅麦克风）：把忽大忽小的人声拉到稳定音量。+10ms（与降噪共用）。
    pub agc: bool,
    /// 配对码（0 = 不需要）。仅用于防止局域网内他人误连，不是加密。
    pub pin: u32,
    /// 用 440Hz 测试音代替真实采集（排查问题用）。
    pub tone: bool,
    /// 用周期脉冲代替真实采集（端到端回声延迟实测用）。
    pub click: bool,
    /// 脉冲模式下垫在脉冲底下的持续 220Hz 底音幅度（0 = 无）。用来确认对方软件不会因为静音而暂停 / 重新缓冲。
    pub click_bed: f32,
    /// Windows：把音频引擎周期压到最小（IAudioClient3），并保持回环在静音时也持续出数据。
    pub win_lowlat: bool,
    pub max_clients: usize,
}

impl Default for SenderConfig {
    fn default() -> Self {
        Self {
            source: None,
            loopback: true,
            port: protocol::DEFAULT_PORT,
            packet_ms: 2.0,
            buffer_frames: 32,
            channels: ChannelMode::Auto,
            gain_db: 0.0,
            gate: false,
            gate_db: -50.0,
            denoise: false,
            aec: false,
            agc: false,
            pin: 0,
            tone: false,
            click: false,
            click_bed: 0.0,
            win_lowlat: true,
            max_clients: 16,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ClientView {
    pub addr: SocketAddr,
    pub name: String,
    pub since: Instant,
    pub last_seen: Instant,
}

#[derive(Default)]
pub struct SenderStats {
    pub packets_sent: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub send_errors: AtomicU64,
    pub capture_latency_us: AtomicU32,
    pub callback_frames: AtomicU32,
    pub peak_bits: AtomicU32,
    pub sample_rate: AtomicU32,
    pub channels: AtomicU32,
    pub packet_frames: AtomicU32,
    pub source: Mutex<String>,
    pub clients: Mutex<Vec<ClientView>>,
    pub last_error: Mutex<Option<String>>,
    pub engine: Mutex<Option<String>>,
    pub running: AtomicBool,
    /// 脉冲测试：最近一次脉冲进入发送管线的时刻（protocol::now_us）。
    pub last_click_us: AtomicU64,
    /// 回调内单次 send_to 的最长耗时（微秒），读取时清零。用于判断是否需要把发送移出音频线程。
    pub send_max_us: AtomicU32,
    /// 跨音频源重建保持连续的包序号（重建后从 0 开始会被接收端当作迟到包丢掉）。
    pub seq: AtomicU32,
    /// 采集设备报告的 xrun 次数（非致命）。
    pub device_xruns: AtomicU64,
    /// 采集到发出的延迟（包内第一帧的采集时刻 → 该包发出），平滑值，微秒。
    pub send_delay_us: AtomicU32,
    /// xrun 过多时自动加大后的设备缓冲帧数（0 = 未调整）。
    pub auto_buffer: AtomicU32,
}

impl SenderStats {
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak_bits.swap(0, Ordering::Relaxed))
    }
}

/// 打包器：运行在采集回调里。全部预分配。
struct Packetizer {
    sock: UdpSocket,
    clients: Arc<ArcSwap<Vec<SocketAddr>>>,
    stats: Arc<SenderStats>,
    buf: [u8; MAX_PACKET],
    fpp: usize,
    out_ch: usize,
    rate: u32,
    filled: usize,
    pkt_ts: u64,
    /// 每次回调结束时，攒到这么多帧就立即发出；不足的留到下一次回调。
    min_flush: usize,
    delay_ema_us: f64,
}

/// 回调结束时的最小发包帧数（约 0.67ms@48k）：再小的回调就合并，避免包率过高。
const MIN_FLUSH_FRAMES: usize = 32;

impl Packetizer {
    fn new(
        sock: UdpSocket,
        clients: Arc<ArcSwap<Vec<SocketAddr>>>,
        stats: Arc<SenderStats>,
        rate: u32,
        out_ch: usize,
        packet_ms: f32,
    ) -> Self {
        let max_fpp = protocol::MAX_SAMPLES_PER_PACKET / out_ch;
        let fpp = ((rate as f32 * packet_ms / 1000.0).round() as usize).clamp(16, max_fpp);
        stats.packet_frames.store(fpp as u32, Ordering::Relaxed);
        let min_flush = MIN_FLUSH_FRAMES.min(fpp);
        Self {
            sock,
            clients,
            stats,
            buf: [0; MAX_PACKET],
            fpp,
            out_ch,
            rate,
            filled: 0,
            pkt_ts: 0,
            min_flush,
            delay_ema_us: 0.0,
        }
    }

    /// `samples` 已经是 `out_ch` 声道（下混在 DSP 之前完成）。
    /// `first_ts_us`：这批样本第一帧的采集时刻（本机单调时钟）。
    ///
    /// 发包时机：攒满 `fpp`（每包上限，受 MTU 约束）就发；回调结束时手里只要有 ≥ `min_flush` 帧
    /// 也立即发出，不再等下一次回调凑整包——数据在发送端的停留时间因此只有"回调本身的长度"。
    #[inline]
    fn push(&mut self, samples: &[f32], first_ts_us: u64) {
        let ch = self.out_ch;
        let frames = samples.len() / ch;
        let us_per_frame = 1e6 / self.rate as f64;
        for f in 0..frames {
            if self.filled == 0 {
                self.pkt_ts = first_ts_us + (f as f64 * us_per_frame) as u64;
            }
            let base = AUDIO_HEADER_LEN + self.filled * ch * 2;
            for c in 0..ch {
                put(&mut self.buf, base + c * 2, samples[f * ch + c]);
            }
            self.filled += 1;
            if self.filled == self.fpp {
                self.flush();
            }
        }
        if self.filled >= self.min_flush {
            self.flush();
        }
    }

    fn flush(&mut self) {
        let h = AudioHeader {
            seq: self.stats.seq.fetch_add(1, Ordering::Relaxed),
            ts_us: self.pkt_ts,
            sample_rate: self.rate,
            channels: self.out_ch as u8,
            frames: self.filled as u16,
        };
        protocol::write_audio_header(&mut self.buf, &h);
        let len = AUDIO_HEADER_LEN + self.filled * self.out_ch * 2;
        // 采集 → 发出：包内第一帧等得最久，按它计
        let delay = protocol::now_us().saturating_sub(self.pkt_ts) as f64;
        self.delay_ema_us += (delay - self.delay_ema_us) * 0.05;
        self.stats.send_delay_us.store(self.delay_ema_us as u32, Ordering::Relaxed);
        self.stats.packet_frames.store(self.filled as u32, Ordering::Relaxed);
        let clients = self.clients.load();
        let mut t0 = Instant::now();
        for addr in clients.iter() {
            let r = send_nonblocking(&self.sock, &self.buf[..len], addr);
            let t1 = Instant::now();
            let us = (t1 - t0).as_micros() as u32;
            t0 = t1;
            self.stats.send_max_us.fetch_max(us, Ordering::Relaxed);
            match r {
                Ok(_) => {
                    self.stats.packets_sent.fetch_add(1, Ordering::Relaxed);
                    self.stats.bytes_sent.fetch_add(len as u64, Ordering::Relaxed);
                }
                Err(_) => {
                    self.stats.send_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.filled = 0;
    }
}

/// 从实时回调里发包：绝不能阻塞。
/// socket 本身是阻塞模式（控制线程要用带超时的 recv），而且发送端和控制线程必须共用同一个
/// 端口（Windows 防火墙只放行"从我订阅的那个地址:端口"回来的包），所以不能对它设置 O_NONBLOCK
/// （Unix 上 dup 出来的描述符共享该标志，会让控制线程的 recv 空转）。
/// 解决办法：Unix 上逐次传 MSG_DONTWAIT；Windows 的 UDP send 在发送缓冲满时直接丢包，不会阻塞。
#[inline]
fn send_nonblocking(sock: &UdpSocket, buf: &[u8], addr: &SocketAddr) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        let sa = socket2::SockAddr::from(*addr);
        socket2::SockRef::from(sock).send_to_with_flags(buf, &sa, libc::MSG_DONTWAIT)
    }
    #[cfg(not(unix))]
    {
        sock.send_to(buf, addr)
    }
}

#[inline]
fn put(buf: &mut [u8], at: usize, v: f32) {
    let s = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
    buf[at..at + 2].copy_from_slice(&s.to_le_bytes());
}

/// 把设备声道下混到传输声道（1 或 2）。环绕声按 ITU-R BS.775：
/// L = FL + 0.707·C + 0.707·(后环绕L + 侧环绕L)，R 同理；LFE 丢弃，结果软限幅。
/// 声道顺序按 WAVEFORMATEXTENSIBLE/CoreAudio 的标准顺序：FL FR C LFE BL BR SL SR。
/// 5.1/7.1 游戏耳机不下混会丢掉中置（人声）和环绕（脚步声）。
pub fn downmix(input: &[f32], in_ch: usize, out: &mut Vec<f32>, out_ch: usize) {
    out.clear();
    if in_ch == out_ch {
        out.extend_from_slice(input); // 声道数相同：直通
        return;
    }
    const K: f32 = 0.70710677;
    for fr in input.chunks_exact(in_ch) {
        let (l, r) = match in_ch {
            1 => (fr[0], fr[0]),
            2 => (fr[0], fr[1]),
            3 => (fr[0] + K * fr[2], fr[1] + K * fr[2]),
            4 => (fr[0] + K * fr[2], fr[1] + K * fr[3]), // 四声道：FL FR BL BR
            5 => (fr[0] + K * fr[2] + K * fr[3], fr[1] + K * fr[2] + K * fr[4]), // FL FR C BL BR
            n => {
                // 5.1 / 7.1 及以上：0=FL 1=FR 2=C 3=LFE 4=BL 5=BR 6=SL 7=SR
                let mut l = fr[0] + K * fr[2] + K * fr[4];
                let mut r = fr[1] + K * fr[2] + K * fr[5];
                if n >= 8 {
                    l += K * fr[6];
                    r += K * fr[7];
                }
                (l, r)
            }
        };
        let (l, r) = if in_ch > 2 { (soft(l), soft(r)) } else { (l, r) };
        if out_ch == 1 {
            out.push((l + r) * 0.5);
        } else {
            out.push(l);
            out.push(r);
        }
    }
}

#[inline]
fn soft(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.9 {
        x
    } else {
        x.signum() * (0.9 + 0.1 * ((a - 0.9) / 0.1).tanh())
    }
}

fn out_channels(mode: ChannelMode, dev_ch: usize) -> usize {
    match mode {
        ChannelMode::Mono => 1,
        ChannelMode::Stereo => 2,
        ChannelMode::Auto => dev_ch.clamp(1, 2),
    }
}

pub struct Sender {
    stop: Arc<AtomicBool>,
    ctrl: Option<JoinHandle<()>>,
    pub stats: Arc<SenderStats>,
    pub dsp: Arc<DspParams>,
    pub port: u16,
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.ctrl.take() {
            let _ = t.join();
        }
        self.stats.running.store(false, Ordering::Relaxed);
    }
}

impl Sender {
    pub fn start(cfg: SenderConfig, name: String) -> Result<Sender> {
        let sock = crate::net::udp_socket(cfg.port)?;
        sock.set_read_timeout(Some(Duration::from_millis(100)))?;
        let stats = Arc::new(SenderStats::default());
        // 随机起始序号：发送端整体重启后，接收端不会把新包误判为"迟到包"
        stats
            .seq
            .store((protocol::now_us() as u32) ^ (std::process::id().rotate_left(16)) ^ 0x9E37_79B9, Ordering::Relaxed);
        let dsp = DspParams::new(cfg.gain_db, cfg.gate, cfg.gate_db, cfg.denoise);
        dsp.aec_enabled.store(cfg.aec, Ordering::Relaxed);
        dsp.agc_enabled.store(cfg.agc, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let clients: Arc<ArcSwap<Vec<SocketAddr>>> = Arc::new(ArcSwap::from_pointee(Vec::new()));

        // 先在调用线程里打开一次音频，让"设备打不开"之类的错误直接返回给 UI。
        let ctx = AudioCtx {
            cfg: cfg.clone(),
            sock: sock.try_clone()?,
            clients: clients.clone(),
            stats: stats.clone(),
            dsp: dsp.clone(),
        };
        let first = ctx.open()?;
        stats.running.store(true, Ordering::Relaxed);

        let port = sock.local_addr()?.port();
        let ctrl = {
            let stop = stop.clone();
            let stats = stats.clone();
            std::thread::Builder::new()
                .name("sender-ctrl".into())
                .spawn(move || {
                    crate::util::boost_thread();
                    control_loop(ctx, first, sock, clients, stats, stop, name)
                })?
        };
        Ok(Sender {
            stop,
            ctrl: Some(ctrl),
            stats,
            dsp,
            port,
        })
    }
}

/// 构建（和重建）音频源所需的一切。
struct AudioCtx {
    cfg: SenderConfig,
    sock: UdpSocket,
    clients: Arc<ArcSwap<Vec<SocketAddr>>>,
    stats: Arc<SenderStats>,
    dsp: Arc<DspParams>,
}

/// 正在运行的音频源。Drop 即停止。
enum Running {
    Stream {
        _stream: cpal::Stream,
        failed: Arc<AtomicBool>,
        #[cfg(windows)]
        _engine: Option<crate::win::EnginePeriodGuard>,
        default_name: Option<String>,
    },
    Tone {
        stop: Arc<AtomicBool>,
        th: Option<JoinHandle<()>>,
    },
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Running::Tone { stop, th } = self {
            stop.store(true, Ordering::Relaxed);
            if let Some(t) = th.take() {
                let _ = t.join();
            }
        }
    }
}

impl AudioCtx {
    fn open(&self) -> Result<Running> {
        if self.cfg.tone || self.cfg.click {
            return self.open_tone();
        }
        let cfg = &self.cfg;
        let device = if cfg.loopback {
            audio::find_output(cfg.source.as_deref())?
        } else {
            audio::find_input(cfg.source.as_deref())?
        };
        let dev_name = audio::device_name(&device);

        // Windows：回环前先在同一播放设备上开一个持续输出静音的流。
        // 它保证没有声音时回环也持续出数据（否则接收端会反复断流）；
        // 开启 win_lowlat 时还会把音频引擎周期压到最小。
        #[cfg(windows)]
        let engine = if cfg.loopback {
            match crate::win::keep_engine_alive(Some(dev_name.clone()), cfg.win_lowlat) {
                Ok(g) => {
                    *self.stats.engine.lock().unwrap() = Some(engine_text(&g.info));
                    Some(g)
                }
                Err(e) => {
                    *self.stats.engine.lock().unwrap() = Some(tf!("未启用：{e}", "Not enabled: {e}"));
                    None
                }
            }
        } else {
            None
        };

        let failed = Arc::new(AtomicBool::new(false));
        let f2 = failed.clone();
        let st = self.stats.clone();
        let opened = audio::open_input(
            &device,
            cfg.loopback,
            cfg.buffer_frames,
            |rate, ch| {
                let out_ch = out_channels(cfg.channels, ch);
                let mut pk = Packetizer::new(
                    self.sock.try_clone().expect("socket clone"),
                    self.clients.clone(),
                    self.stats.clone(),
                    rate,
                    out_ch,
                    cfg.packet_ms,
                );
                // DSP 在下混之后运行：降噪/噪声门只处理 1–2 个声道
                let mut dsp = Dsp::new(self.dsp.clone(), out_ch, rate, !cfg.loopback);
                let mut work: Vec<f32> = Vec::with_capacity(16384 * 2);
                let stats = self.stats.clone();
                let clients = self.clients.clone();
                move |data: &[f32], info: &cpal::InputCallbackInfo| {
                    let now = protocol::now_us();
                    let ts = info.timestamp();
                    let cap_lat = ts.callback.saturating_duration_since(ts.capture).as_micros() as u64;
                    stats.capture_latency_us.store(cap_lat as u32, Ordering::Relaxed);
                    stats.callback_frames.store((data.len() / ch) as u32, Ordering::Relaxed);
                    if clients.load().is_empty() {
                        // 没人听：只更新电平表，跳过 DSP/打包
                        let pk_v = data.iter().fold(0f32, |m, s| m.max(s.abs()));
                        bump_peak(&stats, pk_v);
                        pk.filled = 0;
                        return;
                    }
                    downmix(data, ch, &mut work, out_ch);
                    dsp.process(&mut work);
                    bump_peak(&stats, work.iter().fold(0f32, |m, s| m.max(s.abs())));
                    // cpal 的 capture 时间戳是本批第一帧的采集时刻
                    pk.push(&work, now.saturating_sub(cap_lat));
                }
            },
            move |e| {
                if audio::is_fatal(&e) {
                    *st.last_error.lock().unwrap() = Some(tf!("采集设备错误：{e}", "Capture device error: {e}"));
                    f2.store(true, Ordering::Relaxed);
                } else if e.kind() == cpal::ErrorKind::Xrun {
                    st.device_xruns.fetch_add(1, Ordering::Relaxed);
                }
            },
        )?;
        use cpal::traits::StreamTrait;
        opened.stream.play()?;
        self.stats
            .sample_rate
            .store(opened.config.sample_rate, Ordering::Relaxed);
        self.stats.channels.store(
            out_channels(cfg.channels, opened.config.channels as usize) as u32,
            Ordering::Relaxed,
        );
        *self.stats.source.lock().unwrap() = if cfg.loopback {
            tf!("系统声音：{dev_name}", "System audio: {dev_name}")
        } else {
            dev_name.clone()
        };
        *self.stats.last_error.lock().unwrap() = None;
        Ok(Running::Stream {
            _stream: opened.stream,
            failed,
            #[cfg(windows)]
            _engine: engine,
            default_name: if cfg.source.is_none() {
                Some(dev_name)
            } else {
                None
            },
        })
    }

    fn open_tone(&self) -> Result<Running> {
        let stop = Arc::new(AtomicBool::new(false));
        let rate = 48000u32;
        let ch = out_channels(self.cfg.channels, 2);
        let mut pk = Packetizer::new(
            self.sock.try_clone()?,
            self.clients.clone(),
            self.stats.clone(),
            rate,
            ch,
            self.cfg.packet_ms,
        );
        self.stats.sample_rate.store(rate, Ordering::Relaxed);
        self.stats.channels.store(ch as u32, Ordering::Relaxed);
        let click = self.cfg.click;
        let click_bed = self.cfg.click_bed;
        *self.stats.source.lock().unwrap() =
            if click { tr("测试脉冲（每 0.5–0.75s）", "Test pulse (every 0.5–0.75 s)").into() } else { tr("测试音 440Hz", "Test tone 440 Hz").into() };
        let stats = self.stats.clone();
        let clients = self.clients.clone();
        let s2 = stop.clone();
        let th = std::thread::Builder::new().name("tone".into()).spawn(move || {
            crate::util::boost_thread();
            let fpp = pk.fpp;
            let period = Duration::from_secs_f64(fpp as f64 / rate as f64);
            let mut phase = 0f64;
            let mut buf = vec![0f32; fpp * ch];
            let mut next = Instant::now();
            // 脉冲：1kHz、5ms、幅度 0.8，间隔 500–750ms 随机。
            // 间隔不固定：Wi-Fi 卡顿常是周期性的（如 AWDL 每 0.5s），固定间隔只会一直采到卡顿周期里的同一个相位。
            let burst_len = (rate / 200) as usize;
            let mut burst_left = 0usize;
            let mut next_click = Instant::now() + Duration::from_millis(500);
            let mut rng = protocol::now_us() | 1;
            let mut bed_phase = 0f64;
            while !s2.load(Ordering::Relaxed) {
                if click && burst_left == 0 && Instant::now() >= next_click {
                    // xorshift64
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    next_click += Duration::from_millis(500 + rng % 251);
                    burst_left = burst_len;
                    phase = 0.0;
                    stats.last_click_us.store(protocol::now_us(), Ordering::Relaxed);
                }
                for f in 0..fpp {
                    let v = if click {
                        let bed = (bed_phase * std::f64::consts::TAU).sin() as f32 * click_bed;
                        bed_phase = (bed_phase + 220.0 / rate as f64) % 1.0;
                        if burst_left > 0 {
                            burst_left -= 1;
                            let v = (phase * std::f64::consts::TAU).sin() as f32 * 0.8;
                            phase = (phase + 1000.0 / rate as f64) % 1.0;
                            v + bed
                        } else {
                            bed
                        }
                    } else {
                        let v = (phase * std::f64::consts::TAU).sin() as f32 * 0.25;
                        phase = (phase + 440.0 / rate as f64) % 1.0;
                        v
                    };
                    for c in 0..ch {
                        buf[f * ch + c] = v;
                    }
                }
                bump_peak(&stats, buf.iter().fold(0f32, |m, s| m.max(s.abs())));
                if !clients.load().is_empty() {
                    pk.push(&buf, protocol::now_us());
                }
                next += period;
                crate::util::sleep_until(next);
            }
        })?;
        Ok(Running::Tone { stop, th: Some(th) })
    }
}

#[cfg(windows)]
pub fn engine_text(i: &crate::win::EngineInfo) -> String {
    let ms = |f: u32| f as f64 * 1000.0 / i.sample_rate.max(1) as f64;
    tf!(
        "「{}」引擎周期 {:.2}ms（默认 {:.2}ms，最小 {:.2}ms）{}",
        "\"{}\" engine period {:.2}ms (default {:.2}ms, min {:.2}ms) {}",
        i.device,
        ms(i.active_period_frames),
        ms(i.default_period_frames),
        ms(i.min_period_frames),
        i.note
    )
}

#[inline]
fn bump_peak(stats: &SenderStats, v: f32) {
    let prev = f32::from_bits(stats.peak_bits.load(Ordering::Relaxed));
    if v > prev {
        stats.peak_bits.store(v.to_bits(), Ordering::Relaxed);
    }
}

fn control_loop(
    mut ctx: AudioCtx,
    first: Running,
    sock: UdpSocket,
    clients: Arc<ArcSwap<Vec<SocketAddr>>>,
    stats: Arc<SenderStats>,
    stop: Arc<AtomicBool>,
    name: String,
) {
    let mut running = Some(first);
    let mut table: HashMap<SocketAddr, ClientView> = HashMap::new();
    let mut buf = [0u8; 2048];
    let mut out = Vec::with_capacity(256);
    let mut last_housekeep = Instant::now();
    let mut retry_at: Option<Instant> = None;
    let mut last_default_check = Instant::now();
    let mut guard = crate::util::XrunGuard::new(0);

    let announce = |out: &mut Vec<u8>, n_clients: usize| {
        protocol::encode_announce(
            out,
            &protocol::Announce {
                name: name.clone(),
                os: crate::net::os_name().into(),
                source: stats.source.lock().unwrap().clone(),
                sample_rate: stats.sample_rate.load(Ordering::Relaxed),
                channels: stats.channels.load(Ordering::Relaxed) as u8,
                needs_pin: ctx.cfg.pin != 0,
                clients: n_clients as u8,
                app_version: crate::update::CURRENT.to_string(),
            },
        );
    };

    while !stop.load(Ordering::Relaxed) {
        match sock.recv_from(&mut buf) {
            // 版本不同的接收端：回一个本版本的通告，让对方能识别出"版本不一致"并提示用户
            Ok((n, from)) if protocol::foreign_version(&buf[..n]).is_some() => {
                announce(&mut out, table.len());
                let _ = sock.send_to(&out, from);
            }
            Ok((n, from)) => match protocol::decode(&buf[..n]) {
                Some(Packet::Ping(p)) => {
                    // 立刻回 PONG：RTT 测量的准确度取决于这里的响应速度
                    protocol::encode_pong(
                        &mut out,
                        &protocol::Pong {
                            id: p.id,
                            echo_t_us: p.t_us,
                            sender_now_us: protocol::now_us(),
                            // 字段语义：采集 → 发出（含采集设备延迟和发送端停留）
                            capture_latency_us: stats.send_delay_us.load(Ordering::Relaxed),
                            packet_frames: stats.packet_frames.load(Ordering::Relaxed) as u16,
                        },
                    );
                    let _ = sock.send_to(&out, from);
                }
                Some(Packet::Subscribe(s)) => {
                    if ctx.cfg.pin != 0 && s.pin != ctx.cfg.pin {
                        protocol::encode_reject(&mut out, tr("配对码错误", "Wrong pairing code"));
                        let _ = sock.send_to(&out, from);
                        continue;
                    }
                    let now = Instant::now();
                    let is_new = !table.contains_key(&from);
                    if is_new && table.len() >= ctx.cfg.max_clients {
                        protocol::encode_reject(&mut out, tr("发送端连接数已满", "Sender has too many connections"));
                        let _ = sock.send_to(&out, from);
                        continue;
                    }
                    let e = table.entry(from).or_insert(ClientView {
                        addr: from,
                        name: s.name.clone(),
                        since: now,
                        last_seen: now,
                    });
                    e.last_seen = now;
                    e.name = s.name;
                    if is_new {
                        publish(&table, &clients, &stats);
                    }
                    announce(&mut out, table.len());
                    let _ = sock.send_to(&out, from);
                }
                Some(Packet::Unsubscribe) => {
                    if table.remove(&from).is_some() {
                        publish(&table, &clients, &stats);
                    }
                }
                Some(Packet::Discover) => {
                    announce(&mut out, table.len());
                    let _ = sock.send_to(&out, from);
                }
                _ => {}
            },
            Err(e) if crate::net::is_transient(&e) => {}
            Err(e) => {
                *stats.last_error.lock().unwrap() = Some(tf!("网络错误：{e}", "Network error: {e}"));
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        let now = Instant::now();
        if now.duration_since(last_housekeep) >= Duration::from_millis(250) {
            last_housekeep = now;
            // 超过 3 秒没心跳的订阅者移除
            let before = table.len();
            table.retain(|_, c| now.duration_since(c.last_seen) < Duration::from_secs(3));
            if table.len() != before {
                publish(&table, &clients, &stats);
            } else {
                *stats.clients.lock().unwrap() = table.values().cloned().collect();
            }

            // 设备故障或默认设备变化 → 重建音频源。
            // 查询默认设备在 Windows 上要走 COM 枚举，所以只每 2 秒查一次。
            let check_default = now.duration_since(last_default_check) >= Duration::from_secs(2);
            if check_default {
                last_default_check = now;
            }
            let need_rebuild = match &running {
                Some(Running::Stream { failed, default_name, .. }) => {
                    failed.load(Ordering::Relaxed)
                        || (check_default && default_name.as_ref().is_some_and(|n| {
                            let cur = if ctx.cfg.loopback {
                                audio::default_output_name()
                            } else {
                                audio::host_default_input_name()
                            };
                            cur.as_ref().is_some_and(|c| c != n)
                        }))
                }
                Some(Running::Tone { .. }) => false,
                None => retry_at.is_some_and(|t| now >= t),
            };
            let mut need_rebuild = need_rebuild;
            if matches!(running, Some(Running::Stream { .. })) {
                let x = stats.device_xruns.load(Ordering::Relaxed);
                if let Some(b) = guard.check(x, ctx.cfg.buffer_frames) {
                    ctx.cfg.buffer_frames = b;
                    stats.auto_buffer.store(b, Ordering::Relaxed);
                    need_rebuild = true;
                }
            }
            if need_rebuild {
                running = None; // 先释放旧流
                match ctx.open() {
                    Ok(r) => {
                        running = Some(r);
                        retry_at = None;
                    }
                    Err(e) => {
                        *stats.last_error.lock().unwrap() = Some(format!("{e:#}"));
                        retry_at = Some(now + Duration::from_secs(2));
                    }
                }
            }
        }
    }
    drop(running);
}

fn publish(
    table: &HashMap<SocketAddr, ClientView>,
    clients: &ArcSwap<Vec<SocketAddr>>,
    stats: &SenderStats,
) {
    clients.store(Arc::new(table.keys().copied().collect()));
    *stats.clients.lock().unwrap() = table.values().cloned().collect();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surround_downmix_keeps_center_and_rears() {
        // 7.1：只有中置（人声）有信号
        let mut fr = [0f32; 8];
        fr[2] = 0.5;
        let mut out = Vec::new();
        downmix(&fr, 8, &mut out, 2);
        assert!((out[0] - 0.3536).abs() < 1e-3 && (out[1] - 0.3536).abs() < 1e-3);
        // 5.1：只有左后环绕（脚步声）有信号 → 进左声道
        let mut fr = [0f32; 6];
        fr[4] = 0.5;
        downmix(&fr, 6, &mut out, 2);
        assert!(out[0] > 0.3 && out[1].abs() < 1e-6);
        // LFE 丢弃
        let mut fr = [0f32; 6];
        fr[3] = 1.0;
        downmix(&fr, 6, &mut out, 2);
        assert_eq!(out, vec![0.0, 0.0]);
        // 全满幅叠加后软限幅，不超过 1
        downmix(&[1.0; 8], 8, &mut out, 1);
        assert!(out[0] <= 1.0);
        // 立体声直通
        downmix(&[0.1, -0.2], 2, &mut out, 2);
        assert_eq!(out, vec![0.1, -0.2]);
    }
}
