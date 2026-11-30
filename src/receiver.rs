//! 接收端：UDP 收包 → 序号处理/丢包补偿 → 抖动缓冲 → 输出设备。
//!
//! 线程模型：
//! - 网络线程（最高优先级）阻塞在 recv 上，包一到立刻解码推入无锁环形缓冲；
//!   它同时拥有输出流，格式变化/设备故障/默认设备切换时重建；
//! - 打开输出设备放在一次性的辅助线程里：系统音频服务偶尔会卡住很久不回应，
//!   不能让它拖住心跳、统计和"断开"按钮；
//! - 输出回调（系统音频线程）只做 `Playout::render`。

use crate::audio;
use crate::i18n::tr;
use crate::jitter::{JitterShared, Playout};
use crate::protocol::{self, Kind, Packet};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReceiverConfig {
    /// 发送端地址："192.168.1.10" 或 "host:port"。
    pub server: String,
    /// 输出设备名；None = 系统默认。"麦克风模式"即选择虚拟声卡（VB-CABLE / BlackHole）。
    pub output: Option<String>,
    /// 输出设备缓冲帧数，0 = 默认。
    pub buffer_frames: u32,
    /// 目标抖动缓冲（毫秒）。自适应模式下为下限。
    pub target_ms: f32,
    pub adaptive: bool,
    pub gain_db: f32,
    pub pin: u32,
    /// Windows：在输出设备上把音频引擎周期压到最小。
    pub win_lowlat: bool,
    /// Windows：独占模式输出（绕过混音引擎，周期可到 3ms；占用期间其他程序不能在这个设备上出声）。
    pub win_exclusive: bool,
    /// 不打开输出设备，只收包做统计（回声测试用）。
    #[serde(skip)]
    pub no_output: bool,
}

impl Default for ReceiverConfig {
    fn default() -> Self {
        Self {
            server: String::new(),
            output: None,
            buffer_frames: 32,
            target_ms: 2.0,
            adaptive: true,
            gain_db: 0.0,
            pin: 0,
            win_lowlat: true,
            win_exclusive: false,
            no_output: false,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Connecting = 0,
    Streaming = 1,
    Reconnecting = 2,
    Rejected = 3,
    Error = 4,
}

impl State {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => State::Streaming,
            2 => State::Reconnecting,
            3 => State::Rejected,
            4 => State::Error,
            _ => State::Connecting,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            State::Connecting => tr("连接中…", "Connecting…"),
            State::Streaming => tr("传输中", "Streaming"),
            State::Reconnecting => tr("连接中断，重连中…", "Connection lost, reconnecting…"),
            State::Rejected => tr("被发送端拒绝", "Rejected by sender"),
            State::Error => tr("错误", "Error"),
        }
    }
}

#[derive(Default)]
pub struct ReceiverStats {
    pub state: AtomicU8,
    pub packets: AtomicU64,
    pub lost: AtomicU64,
    pub late: AtomicU64,
    pub overflow: AtomicU64,
    pub bytes: AtomicU64,
    pub rtt_us: AtomicU32,
    pub rtt_min_us: AtomicU32,
    /// RFC 3550 到达间隔抖动（微秒）。
    pub jitter_us: AtomicU32,
    pub sender_capture_us: AtomicU32,
    pub packet_frames: AtomicU32,
    pub src_rate: AtomicU32,
    pub src_ch: AtomicU32,
    pub dst_rate: AtomicU32,
    pub dst_ch: AtomicU32,
    pub sender_name: Mutex<String>,
    pub sender_source: Mutex<String>,
    pub output_device: Mutex<String>,
    pub last_error: Mutex<Option<String>>,
    pub engine: Mutex<Option<String>>,
    /// 回声测试探针：最近一次检测到"静→响"起音的时刻（本机单调时钟，微秒）。
    pub probe_onset_us: AtomicU64,
    pub probe_count: AtomicU64,
    /// 输出设备报告的 xrun 次数（系统音频线程回调超时等，非致命）。
    pub device_xruns: AtomicU64,
    /// 估计端到端延迟：当前值 / 最近 10 秒平均 / 最近 10 秒最大（微秒）。
    pub est_us: AtomicU32,
    pub est_avg_us: AtomicU32,
    pub est_max_us: AtomicU32,
    /// xrun 过多时自动加大后的输出缓冲帧数（0 = 未调整）。
    pub auto_buffer: AtomicU32,
}

/// 端到端延迟分解（毫秒）。
#[derive(Clone, Copy, Debug, Default)]
pub struct Latency {
    /// 发送端：采集设备 + 等待发包。
    pub send: f64,
    /// 网络单程（往返的一半）。
    pub net: f64,
    /// 抖动缓冲中的平均等待。
    pub buffer: f64,
    /// 输出设备（回调 → 实际播放）。
    pub output: f64,
}

impl Latency {
    pub fn total(&self) -> f64 {
        self.send + self.net + self.buffer + self.output
    }
}

/// 当前的延迟分解。水位是在回调消耗之前测的，其中本次回调要取走的那部分平均只等待半个回调周期。
/// Wi-Fi 周期性卡顿的诊断（界面提示和命令行共用）。
pub struct StallAdvice {
    /// 近 30 秒超过 20ms 的卡顿次数、最长一次（毫秒）
    pub count: u32,
    pub peak_ms: f64,
    /// 当前缓冲（自适应时按上限算）能不能盖住
    pub covered: bool,
    pub target_ms: f64,
    pub limit_ms: f64,
}

/// 近 30 秒卡顿达到这么多次才提示（约每 5 秒一次）。
pub const STALL_ADVICE_MIN: u32 = 6;
/// 「稳定」档的缓冲上限（15ms × 8）：超过它的卡顿加缓冲也盖不住。
const STABLE_LIMIT_MS: f64 = 120.0;

pub fn stall_advice(st: &ReceiverStats, j: &JitterShared) -> Option<StallAdvice> {
    let count = j.stall_count.load(Ordering::Relaxed);
    if count < STALL_ADVICE_MIN {
        return None;
    }
    let rate = st.src_rate.load(Ordering::Relaxed).max(1) as f64;
    let ms = |f: u32| f as f64 * 1000.0 / rate;
    let peak_ms = j.stall_peak_us.load(Ordering::Relaxed) as f64 / 1000.0;
    let target_ms = ms(j.target_frames.load(Ordering::Relaxed));
    let adaptive = j.mode_adaptive.load(Ordering::Relaxed) != 0;
    let limit_ms = if adaptive { ms(j.max_target_frames.load(Ordering::Relaxed)) } else { target_ms };
    let need = j.stall_cover_frames(rate);
    let covered = if adaptive { need <= j.max_target_frames.load(Ordering::Relaxed) } else { peak_ms <= target_ms };
    Some(StallAdvice { count, peak_ms, covered, target_ms, limit_ms })
}

impl StallAdvice {
    pub fn message(&self) -> String {
        let (n, p, t, lim) = (self.count, self.peak_ms, self.target_ms, self.limit_ms);
        let head = tf!(
            "Wi-Fi 周期性卡顿：近 30 秒 {n} 次，最长 {p:.0} ms。",
            "Periodic Wi-Fi stalls: {n} in the last 30 s, longest {p:.0} ms. "
        );
        let body = if self.covered {
            tf!(
                "缓冲已加到 {t:.0} ms 来盖住它，所以延迟比平时高。",
                "The buffer is now {t:.0} ms to ride them out, so latency is higher than usual. "
            )
        } else if p * 1.15 + 1.0 <= STABLE_LIMIT_MS {
            tf!(
                "当前缓冲上限 {lim:.0} ms 盖不住，每次卡顿都会断音；不想断音可以切到「稳定（抗 Wi-Fi 卡顿）」档（延迟会多约 {p:.0} ms）。",
                "The current buffer limit ({lim:.0} ms) can't cover them, so each stall drops out. To avoid dropouts, switch to the Stable (Wi-Fi stalls) preset (adds about {p:.0} ms). "
            )
        } else {
            tf!(
                "卡顿太长，加缓冲也盖不住，建议用有线网络。",
                "The stalls are too long to buffer through; use a wired connection. "
            )
        };
        let fix = tr(
            "如果某一端是用 Wi-Fi 的 Mac，这通常是 AWDL（隔空投送 / 接力 / 随航）造成的：在那台 Mac 的 LatRelay「设置 → 网络」里勾选「运行期间关闭 AWDL」（退出后自动恢复），或在终端执行 sudo ifconfig awdl0 down（重启或 sudo ifconfig awdl0 up 恢复）。",
            "If either end is a Mac on Wi-Fi, this is usually AWDL (AirDrop / Handoff / Sidecar): on that Mac, tick \"Turn off AWDL while LatRelay runs\" under Settings → Network (restored when LatRelay quits), or run sudo ifconfig awdl0 down in Terminal (sudo ifconfig awdl0 up or a restart restores it).",
        );
        format!("{head}{body}{fix}")
    }
}

pub fn latency(st: &ReceiverStats, j: &JitterShared) -> Latency {
    let src_rate = st.src_rate.load(Ordering::Relaxed).max(1) as f64;
    let dst_rate = st.dst_rate.load(Ordering::Relaxed).max(1) as f64;
    let fill = j.fill_frames.load(Ordering::Relaxed) as f64 * 1000.0 / src_rate;
    let cb = j.callback_frames.load(Ordering::Relaxed) as f64 * 1000.0 / dst_rate;
    Latency {
        send: st.sender_capture_us.load(Ordering::Relaxed) as f64 / 1000.0,
        net: st.rtt_us.load(Ordering::Relaxed) as f64 / 2000.0,
        buffer: (fill - cb / 2.0).max(0.0),
        output: j.output_latency_us.load(Ordering::Relaxed) as f64 / 1000.0,
    }
}

impl ReceiverStats {
    pub fn state(&self) -> State {
        State::from_u8(self.state.load(Ordering::Relaxed))
    }
    fn set_state(&self, s: State) {
        self.state.store(s as u8, Ordering::Relaxed);
    }
    fn set_error(&self, e: impl Into<String>) {
        let e = e.into();
        eprintln!("[receiver] {e}");
        *self.last_error.lock().unwrap() = Some(e);
    }
}

pub struct Receiver {
    stop: Arc<AtomicBool>,
    th: Option<JoinHandle<()>>,
    pub stats: Arc<ReceiverStats>,
    pub jitter: Arc<JitterShared>,
    pub server: SocketAddr,
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.th.take() {
            let _ = t.join();
        }
    }
}

impl Receiver {
    pub fn start(cfg: ReceiverConfig, name: String) -> Result<Receiver> {
        let server = crate::net::resolve(&cfg.server)?;
        let sock = crate::net::udp_socket(0)?;
        // 超时只决定空闲时多久醒一次做定时任务；有包时 recv 立即返回。
        sock.set_read_timeout(Some(Duration::from_millis(20)))?;
        let stats = Arc::new(ReceiverStats::default());
        let jitter = JitterShared::new(
            ms_to_frames(cfg.target_ms, 48000),
            cfg.adaptive,
            crate::dsp::db_to_lin(cfg.gain_db),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let th = {
            let (stats, jitter, stop) = (stats.clone(), jitter.clone(), stop.clone());
            std::thread::Builder::new()
                .name("receiver-net".into())
                .spawn(move || {
                    crate::util::boost_thread();
                    net_loop(cfg, name, server, sock, stats, jitter, stop)
                })?
        };
        Ok(Receiver {
            stop,
            th: Some(th),
            stats,
            jitter,
            server,
        })
    }

    /// 运行中调整目标缓冲 / 模式（UI 滑块用）。
    pub fn set_target(&self, target_ms: f32, adaptive: bool) {
        let rate = self.stats.src_rate.load(Ordering::Relaxed).max(8000);
        let f = ms_to_frames(target_ms, rate);
        self.jitter.min_target_frames.store(f, Ordering::Relaxed);
        self.jitter.max_target_frames.store(f.max(48) * 8, Ordering::Relaxed);
        self.jitter.mode_adaptive.store(adaptive as u32, Ordering::Relaxed);
        let cur = self.jitter.target_frames.load(Ordering::Relaxed);
        if !adaptive || cur < f {
            self.jitter.target_frames.store(f, Ordering::Relaxed);
        }
    }
}

pub fn ms_to_frames(ms: f32, rate: u32) -> u32 {
    ((ms.max(0.1) * rate as f32 / 1000.0).round() as u32).max(16)
}

/// 输出端流水线。Drop 即关闭输出流。
struct Pipeline {
    prod: rtrb::Producer<f32>,
    rate: u32,
    ch: usize,
    failed: Arc<AtomicBool>,
    default_name: Option<String>,
    _stream: OutputStream,
    #[cfg(windows)]
    _engine: Option<crate::win::EnginePeriodGuard>,
}

/// 实际在用的输出流：cpal（共享模式）或 Windows 独占模式。Drop 即关闭。
enum OutputStream {
    Cpal(#[allow(dead_code)] cpal::Stream),
    #[cfg(windows)]
    Exclusive(#[allow(dead_code)] crate::wasapi::ExclusiveOutput),
}

fn build_pipeline(
    cfg: &ReceiverConfig,
    rate: u32,
    ch: usize,
    jitter: &Arc<JitterShared>,
    stats: &Arc<ReceiverStats>,
) -> Result<Pipeline> {
    let device = audio::find_output(cfg.output.as_deref())?;
    let dev_name = audio::device_name(&device);
    // Windows：先撑起最小引擎周期，再打开 cpal 流。
    #[cfg(windows)]
    let engine = if cfg.win_lowlat && !cfg.win_exclusive {
        let target = Some(dev_name.clone());
        match crate::win::keep_engine_alive(target, true) {
            Ok(g) => {
                *stats.engine.lock().unwrap() = Some(crate::sender::engine_text(&g.info));
                Some(g)
            }
            Err(e) => {
                *stats.engine.lock().unwrap() = Some(tf!("未启用：{e}", "Not enabled: {e}"));
                None
            }
        }
    } else {
        None
    };

    // 环形缓冲 0.5 秒：只是容量上限，实际延迟由目标水位决定。
    let cap = (rate as usize / 2) * ch;
    let prod_slot: RefCell<Option<rtrb::Producer<f32>>> = RefCell::new(None);

    // 新格式下重新换算目标缓冲
    let min_t = ms_to_frames(cfg.target_ms, rate);
    jitter.min_target_frames.store(min_t, Ordering::Relaxed);
    jitter.max_target_frames.store(min_t.max(48) * 8, Ordering::Relaxed);
    jitter.target_frames.store(min_t, Ordering::Relaxed);

    let failed = Arc::new(AtomicBool::new(false));
    // 每次（重新）打开输出流时建一个新的播放器；返回的渲染函数收 (输出缓冲, 输出延迟 µs)。
    // cpal 和 Windows 独占两条路径共用它。
    let make_render = |dst_rate: u32, dst_ch: usize, prod_slot: &RefCell<Option<rtrb::Producer<f32>>>| {
        let (prod, cons) = rtrb::RingBuffer::new(cap);
        *prod_slot.borrow_mut() = Some(prod);
        let mut playout = Playout::new(cons, jitter.clone(), rate, dst_rate, ch, dst_ch);
        let js = jitter.clone();
        let mut last_cb = 0u64;
        move |buf: &mut [f32], lat: u32| {
            let now = protocol::now_us();
            js.callback_frames.store((buf.len() / dst_ch) as u32, Ordering::Relaxed);
            let interval = if last_cb != 0 { (now - last_cb) as u32 } else { 0 };
            if interval != 0 {
                js.callback_interval_us.store(interval, Ordering::Relaxed);
            }
            last_cb = now;
            // Windows 共享模式下 cpal 报的输出延迟按整个共享缓冲算（实测约 32ms），
            // 但本机回声实测整个往返才 23–30ms，放不下这么长的排队：按一个回调周期（≈ 引擎周期）估算。
            // u32::MAX = 调用方不提供（独占模式下由渲染线程按实测排队深度单独写入）
            #[cfg(windows)]
            let lat = if interval != 0 && lat != u32::MAX { lat.min(interval) } else { lat };
            if lat != u32::MAX {
                js.output_latency_us.store(lat, Ordering::Relaxed);
            }
            playout.render_at(buf, now);
            // 本机发送端开了回声消除时，把实际播放的声音作为参考交给它（否则只是一次原子读）
            crate::voice::bus().write_interleaved(dst_rate, buf, dst_ch);
        }
    };

    #[cfg(windows)]
    if cfg.win_exclusive {
        match open_exclusive_output(cfg, rate, &dev_name, jitter, stats, &failed, &make_render, &prod_slot) {
            Ok(out) => {
                stats.dst_rate.store(out.info.rate, Ordering::Relaxed);
                stats.dst_ch.store(out.info.ch as u32, Ordering::Relaxed);
                *stats.engine.lock().unwrap() = Some(out.info.describe());
                *stats.output_device.lock().unwrap() = dev_name.clone();
                let prod = prod_slot.into_inner().ok_or_else(|| {
                    anyhow::anyhow!("{}", tr("内部错误：环形缓冲未创建", "Internal error: ring buffer not created"))
                })?;
                return Ok(Pipeline {
                    prod,
                    rate,
                    ch,
                    failed,
                    default_name: if cfg.output.is_none() { Some(dev_name) } else { None },
                    _stream: OutputStream::Exclusive(out),
                    _engine: None,
                });
            }
            Err(e) => {
                // 退回共享模式，并写明实际用的模式
                eprintln!("{}", tf!("独占模式不可用：{e}；改用共享模式", "Exclusive mode unavailable: {e}; using shared mode"));
                *stats.engine.lock().unwrap() =
                    Some(tf!("独占模式不可用（{e}），已改用共享模式", "Exclusive mode unavailable ({e}); using shared mode"));
            }
        }
    }
    #[cfg(windows)]
    let engine = if cfg.win_exclusive && engine.is_none() && cfg.win_lowlat {
        // 独占失败退回共享：补上引擎周期保活
        crate::win::keep_engine_alive(Some(dev_name.clone()), true).ok()
    } else {
        engine
    };

    let f2 = failed.clone();
    let st2 = stats.clone();
    let opened = audio::open_output(
        &device,
        cfg.buffer_frames,
        |dst_rate, dst_ch| {
            let mut cb = make_render(dst_rate, dst_ch, &prod_slot);
            move |buf: &mut [f32], info: &cpal::OutputCallbackInfo| {
                let ts = info.timestamp();
                let lat = ts.playback.saturating_duration_since(ts.callback).as_micros() as u32;
                cb(buf, lat);
            }
        },
        move |e| {
            if audio::is_fatal(&e) {
                st2.set_error(tf!("播放设备错误：{e}", "Playback device error: {e}"));
                f2.store(true, Ordering::Relaxed);
            } else if e.kind() == cpal::ErrorKind::Xrun {
                st2.device_xruns.fetch_add(1, Ordering::Relaxed);
            }
        },
    )?;
    use cpal::traits::StreamTrait;
    opened.stream.play()?;
    stats.dst_rate.store(opened.config.sample_rate, Ordering::Relaxed);
    stats.dst_ch.store(opened.config.channels as u32, Ordering::Relaxed);
    *stats.output_device.lock().unwrap() = dev_name.clone();
    let prod = prod_slot
        .into_inner()
        .ok_or_else(|| anyhow::anyhow!("{}", tr("内部错误：环形缓冲未创建", "Internal error: ring buffer not created")))?;
    Ok(Pipeline {
        prod,
        rate,
        ch,
        failed,
        default_name: if cfg.output.is_none() { Some(dev_name) } else { None },
        _stream: OutputStream::Cpal(opened.stream),
        #[cfg(windows)]
        _engine: engine,
    })
}

/// Windows 独占模式输出：渲染线程里建播放器；晚唤醒计为 xrun，设备错误置 `failed`（触发重建），
/// 输出延迟用实测的驱动排队深度（写入位置 − 播放位置）。
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn open_exclusive_output<F, R>(
    cfg: &ReceiverConfig,
    rate: u32,
    dev_name: &str,
    jitter: &Arc<JitterShared>,
    stats: &Arc<ReceiverStats>,
    failed: &Arc<AtomicBool>,
    make_render: &F,
    prod_slot: &RefCell<Option<rtrb::Producer<f32>>>,
) -> std::result::Result<crate::wasapi::ExclusiveOutput, String>
where
    F: Fn(u32, usize, &RefCell<Option<rtrb::Producer<f32>>>) -> R,
    R: FnMut(&mut [f32], u32) + Send + 'static,
{
    use crate::wasapi::ExclusiveEvent;
    // 渲染函数要在调用线程上建好（它要往 prod_slot 里放生产端），再整个交给渲染线程。
    // 设备格式要打开后才知道，所以先按"设备混音格式"探一次……为简单起见：先用源采样率 / 2 声道建，
    // 若设备实际格式不同，渲染线程里会收到不同的 (rate, ch)，这里用通道把它们传回来重建。
    let _ = (cfg, dev_name);
    let (fmt_tx, fmt_rx) = std::sync::mpsc::channel::<(u32, usize)>();
    let (cb_tx, cb_rx) = std::sync::mpsc::channel::<R>();
    let js = jitter.clone();
    let st = stats.clone();
    let f2 = failed.clone();
    // 用 cpal 已经按子串解析出的完整设备名（和 keep_engine_alive 一致），
    // 否则 "--output Realtek" 这种简写在 WASAPI 侧按全名匹配会找不到。
    let name = Some(dev_name.to_string());
    let handle = std::thread::spawn(move || {
        crate::wasapi::open_exclusive(
            name,
            rate,
            move |r, c| {
                let _ = fmt_tx.send((r, c));
                let mut cb = cb_rx.recv().ok();
                move |buf: &mut [f32]| match cb.as_mut() {
                    Some(cb) => cb(buf, u32::MAX),
                    None => buf.fill(0.0),
                }
            },
            move |ev| match ev {
                ExclusiveEvent::Late => {
                    st.device_xruns.fetch_add(1, Ordering::Relaxed);
                }
                ExclusiveEvent::Fatal(e) => {
                    st.set_error(tf!("播放设备错误：{e}", "Playback device error: {e}"));
                    f2.store(true, Ordering::Relaxed);
                }
                ExclusiveEvent::QueueDepth(us) => {
                    js.output_latency_us.store(us, Ordering::Relaxed);
                }
            },
        )
    });
    // 渲染线程选好格式后告诉我们 (rate, ch)：在这里建播放器（放好生产端），再把渲染函数送过去
    match fmt_rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok((r, c)) => {
            let cb = make_render(r, c, prod_slot);
            let _ = cb_tx.send(cb);
        }
        Err(_) => {
            drop(cb_tx);
        }
    }
    handle.join().map_err(|_| "exclusive thread panicked".to_string())?
}

/// 打开输出设备迟迟不返回时的提示。
#[cfg(target_os = "macos")]
fn open_stall_hint() -> &'static str {
    tr(
        "打开输出设备超过 3 秒仍未完成。若输出选的是带输入的虚拟声卡（BlackHole / EShareAudio 等），\
macOS 会先弹出\"麦克风\"授权：请在弹窗里点\"允许\"，或到 系统设置 → 隐私与安全性 → 麦克风 打开 LatRelay。\
否则请换一个输出设备或重启本软件",
        "Opening the output device is taking over 3 s. If the output is a virtual sound card with an input \
(BlackHole / EShareAudio, etc.), macOS first asks for microphone permission: click \"Allow\" in the prompt, \
or enable LatRelay in System Settings > Privacy & Security > Microphone. \
Otherwise pick another output device or restart LatRelay",
    )
}
#[cfg(not(target_os = "macos"))]
fn open_stall_hint() -> &'static str {
    tr(
        "打开输出设备超过 3 秒仍未完成（系统音频服务无响应）。可换一个输出设备，或重启本软件",
        "Opening the output device is taking over 3 s (system audio service not responding). \
Try another output device or restart LatRelay",
    )
}

/// 正在后台打开的输出设备。
struct Opening {
    rx: mpsc::Receiver<Result<Pipeline>>,
    started: Instant,
    warned: bool,
}

/// 在一次性线程里打开输出设备。若系统音频服务一直不回应，该线程会一直挂着，
/// 但网络线程照常工作；结果送回时接收端已关闭的话，流会在该线程里直接释放。
fn spawn_open(
    cfg: &ReceiverConfig,
    rate: u32,
    ch: usize,
    jitter: &Arc<JitterShared>,
    stats: &Arc<ReceiverStats>,
) -> Opening {
    let (tx, rx) = mpsc::channel();
    let tx_err = tx.clone();
    let (cfg, jitter, stats) = (cfg.clone(), jitter.clone(), stats.clone());
    let spawned = std::thread::Builder::new()
        .name("receiver-open".into())
        .spawn(move || {
            let _ = tx.send(build_pipeline(&cfg, rate, ch, &jitter, &stats));
        });
    if let Err(e) = spawned {
        let _ = tx_err.send(Err(anyhow::anyhow!(tf!("无法创建线程：{e}", "Failed to create thread: {e}"))));
    }
    Opening { rx, started: Instant::now(), warned: false }
}

/// 丢包补偿：第一个丢失的包用"上一包淡出"填充，之后补静音。
/// 比直接补零少一次爆音，开销几乎为零。
fn conceal(prod: &mut rtrb::Producer<f32>, last: &[f32], ch: usize, lost_packets: u32, frames: usize) {
    for k in 0..lost_packets {
        let n = frames * ch;
        if prod.slots() < n {
            return;
        }
        if let Ok(mut chunk) = prod.write_chunk_uninit(n) {
            let (a, b) = chunk.as_mut_slices();
            let mut i = 0usize;
            for slot in a.iter_mut().chain(b.iter_mut()) {
                let v = if k == 0 && !last.is_empty() {
                    let f = i / ch;
                    let fade = 1.0 - f as f32 / frames as f32;
                    last[i % last.len()] * fade
                } else {
                    0.0
                };
                slot.write(v);
                i += 1;
            }
            unsafe { chunk.commit_all() };
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn net_loop(
    mut cfg: ReceiverConfig,
    name: String,
    server: SocketAddr,
    sock: UdpSocket,
    stats: Arc<ReceiverStats>,
    jitter: Arc<JitterShared>,
    stop: Arc<AtomicBool>,
) {
    let mut out = Vec::with_capacity(128);
    let mut buf = [0u8; 2048];
    let mut pipeline: Option<Pipeline> = None;
    let mut retry_at: Option<Instant> = None;
    let mut expected: Option<u32> = None;
    let mut last_pkt: Vec<f32> = Vec::with_capacity(protocol::MAX_SAMPLES_PER_PACKET);
    let mut prev_transit: Option<i64> = None;
    let mut hold_meter = crate::jitter::HoldMeter::default();
    let mut jit = 0f64;
    let mut last_sub = Instant::now() - Duration::from_secs(10);
    let mut last_ping = Instant::now() - Duration::from_secs(10);
    let mut pings_sent = 0u32;
    let mut last_audio: Option<Instant> = None;
    let mut last_house = Instant::now();
    let mut last_default_check = Instant::now();
    let mut rtt_min = u32::MAX;
    let mut probe_gate = OnsetGate::default();
    let mut rejected_until: Option<Instant> = None;
    let mut opening: Option<Opening> = None;
    // 最近 10 秒的延迟估计（每 250ms 一个样本）
    let mut est_hist = [0f32; 40];
    let mut est_n = 0usize;
    let mut guard = crate::util::XrunGuard::new(0);
    stats.set_state(State::Connecting);

    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        // —— 定时任务：订阅心跳、ping ——
        let sub_every = if rejected_until.is_some() { 2000 } else { 500 };
        if now.duration_since(last_sub) >= Duration::from_millis(sub_every) {
            last_sub = now;
            protocol::encode_subscribe(
                &mut out,
                &protocol::Subscribe { name: name.clone(), pin: cfg.pin },
            );
            let _ = sock.send_to(&out, server);
        }
        // 前 5 个 ping 每 100ms 一个，尽快拿到 RTT；之后每秒一个
        let ping_every = if pings_sent < 5 { 100 } else { 1000 };
        if now.duration_since(last_ping) >= Duration::from_millis(ping_every) {
            last_ping = now;
            pings_sent += 1;
            protocol::encode_ping(&mut out, &protocol::Ping { id: pings_sent, t_us: protocol::now_us() });
            let _ = sock.send_to(&out, server);
        }

        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                if from != server {
                    continue; // 只接受我们订阅的那个确切地址
                }
                let arrival = protocol::now_us();
                if let Some(v) = protocol::foreign_version(&buf[..n]) {
                    if stats.state() != State::Error {
                        stats.set_state(State::Error);
                        stats.set_error(tf!(
                            "发送端的协议版本（{v}）与本机（{}）不一致，请把两边升级到同一版本",
                            "Sender protocol version ({v}) differs from this device ({}); update both to the same version",
                            protocol::VERSION
                        ));
                    }
                    continue;
                }
                match protocol::decode(&buf[..n]) {
                    Some(Packet::Audio(h, payload)) => {
                        last_audio = Some(now);
                        rejected_until = None;
                        // 先记网络滞留，再以 Release 发布到达时刻：回调看到新包时一定也看到它的滞留
                        hold_meter.record(&jitter, arrival, h.ts_us);
                        jitter.last_packet_us.store(arrival, Ordering::Release);
                        let frames = h.frames as usize;
                        let ch = h.channels as usize;
                        jitter.packet_us.store(
                            (frames as u64 * 1_000_000 / h.sample_rate as u64) as u32,
                            Ordering::Relaxed,
                        );
                        stats.packets.fetch_add(1, Ordering::Relaxed);
                        stats.bytes.fetch_add(n as u64, Ordering::Relaxed);
                        stats.packet_frames.store(h.frames as u32, Ordering::Relaxed);
                        if stats.state() != State::Streaming {
                            stats.set_state(State::Streaming);
                        }

                        if cfg.no_output {
                            // 只有回声测试（echo）不出声，它需要起音检测
                            probe_packet(&stats, payload, frames, ch, h.sample_rate, arrival, &mut probe_gate);
                            continue;
                        }
                        // 格式变化 / 首包 / 设备故障后：在辅助线程里重建输出
                        let mismatch = pipeline
                            .as_ref()
                            .is_none_or(|p| p.rate != h.sample_rate || p.ch != ch);
                        if mismatch && opening.is_none() && retry_at.is_none_or(|t| now >= t) {
                            if let Some(p) = &pipeline {
                                eprintln!(
                                    "[receiver] format changed {}Hz/{}ch -> {}Hz/{}ch, rebuilding output",
                                    p.rate, p.ch, h.sample_rate, ch
                                );
                            }
                            pipeline = None;
                            stats.src_rate.store(h.sample_rate, Ordering::Relaxed);
                            stats.src_ch.store(ch as u32, Ordering::Relaxed);
                            opening = Some(spawn_open(&cfg, h.sample_rate, ch, &jitter, &stats));
                        }
                        let Some(p) = pipeline.as_mut() else { continue };

                        // —— 序号处理 ——
                        if let Some(e) = expected {
                            let d = h.seq.wrapping_sub(e) as i32;
                            if d < 0 && d > -64 {
                                stats.late.fetch_add(1, Ordering::Relaxed); // 迟到/乱序：已过时，丢弃
                                continue;
                            }
                            if d > 0 && d <= 16 {
                                stats.lost.fetch_add(d as u64, Ordering::Relaxed);
                                conceal(&mut p.prod, &last_pkt, ch, d as u32, frames);
                            } else if d > 16 {
                                stats.lost.fetch_add(16, Ordering::Relaxed); // 长中断：不补偿，直接续上
                            }
                        }
                        expected = Some(h.seq.wrapping_add(1));

                        // —— 到达抖动（RFC 3550）——
                        let transit = arrival as i64 - h.ts_us as i64;
                        if let Some(pt) = prev_transit {
                            let d = (transit - pt).abs() as f64;
                            jit += (d - jit) / 16.0;
                            stats.jitter_us.store(jit as u32, Ordering::Relaxed);
                        }
                        prev_transit = Some(transit);

                        // —— 解码入缓冲（同时留一份给丢包补偿用）——
                        let ns = frames * ch;
                        last_pkt.clear();
                        last_pkt.extend(
                            payload.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0),
                        );
                        if p.prod.slots() < ns {
                            stats.overflow.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        if let Ok(chunk) = p.prod.write_chunk_uninit(ns) {
                            chunk.fill_from_iter(last_pkt.iter().copied());
                        }
                    }
                    Some(Packet::Pong(pg)) => {
                        let rtt = protocol::now_us().saturating_sub(pg.echo_t_us) as u32;
                        stats.rtt_us.store(rtt, Ordering::Relaxed);
                        rtt_min = rtt_min.min(rtt);
                        stats.rtt_min_us.store(rtt_min, Ordering::Relaxed);
                        stats.sender_capture_us.store(pg.capture_latency_us, Ordering::Relaxed);
                    }
                    Some(Packet::Announce(a)) => {
                        *stats.sender_name.lock().unwrap() = a.name;
                        *stats.sender_source.lock().unwrap() = a.source;
                        if stats.state() == State::Rejected {
                            stats.set_state(State::Connecting);
                        }
                    }
                    Some(Packet::Reject(reason)) => {
                        stats.set_state(State::Rejected);
                        stats.set_error(reason);
                        rejected_until = Some(now + Duration::from_secs(2));
                    }
                    _ => {}
                }
            }
            Err(e) if crate::net::is_transient(&e) => {}
            Err(e) => {
                stats.set_error(tf!("网络错误：{e}", "Network error: {e}"));
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        // —— 输出设备打开结果 ——
        if let Some(o) = &mut opening {
            match o.rx.try_recv() {
                Ok(Ok(p)) => {
                    pipeline = Some(p);
                    opening = None;
                    retry_at = None;
                    expected = None;
                    *stats.last_error.lock().unwrap() = None;
                }
                Ok(Err(e)) => {
                    stats.set_error(format!("{e:#}"));
                    opening = None;
                    retry_at = Some(Instant::now() + Duration::from_secs(1));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if !o.warned && o.started.elapsed() > Duration::from_secs(3) {
                        o.warned = true;
                        stats.set_error(open_stall_hint());
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    stats.set_error(tr(
                        "打开输出设备失败（内部线程异常退出）",
                        "Failed to open output device (internal thread exited unexpectedly)",
                    ));
                    opening = None;
                    retry_at = Some(Instant::now() + Duration::from_secs(1));
                }
            }
        }

        // —— 维护（每 250ms）——
        let now = Instant::now();
        if now.duration_since(last_house) >= Duration::from_millis(250) {
            last_house = now;
            if pipeline.is_some() && stats.state() == State::Streaming {
                let e = latency(&stats, &jitter).total() as f32;
                est_hist[est_n % est_hist.len()] = e;
                est_n += 1;
                let k = est_n.min(est_hist.len());
                let avg = est_hist[..k].iter().sum::<f32>() / k as f32;
                let max = est_hist[..k].iter().fold(0f32, |m, &x| m.max(x));
                stats.est_us.store((e * 1000.0) as u32, Ordering::Relaxed);
                stats.est_avg_us.store((avg * 1000.0) as u32, Ordering::Relaxed);
                stats.est_max_us.store((max * 1000.0) as u32, Ordering::Relaxed);
            }
            if let Some(t) = last_audio {
                if now.duration_since(t) > Duration::from_secs(1) && stats.state() == State::Streaming {
                    stats.set_state(State::Reconnecting);
                }
            }
            let failed = pipeline.as_ref().is_some_and(|p| p.failed.load(Ordering::Relaxed));
            let mut drop_pipeline = failed;
            if pipeline.is_some() {
                let x = stats.device_xruns.load(Ordering::Relaxed);
                if let Some(b) = guard.check(x, cfg.buffer_frames) {
                    eprintln!("[receiver] too many device xruns, output buffer raised to {b} frames");
                    cfg.buffer_frames = b;
                    stats.auto_buffer.store(b, Ordering::Relaxed);
                    drop_pipeline = true;
                }
            }
            if !drop_pipeline && now.duration_since(last_default_check) >= Duration::from_secs(2) {
                last_default_check = now;
                if let Some(p) = &pipeline {
                    if let Some(n) = &p.default_name {
                        if audio::default_output_name().is_some_and(|c| &c != n) {
                            eprintln!("[receiver] system default output changed, rebuilding output");
                            drop_pipeline = true; // 系统默认输出切换了（如插上耳机）
                        }
                    }
                }
            }
            if drop_pipeline {
                pipeline = None; // 下一个音频包到来时按当前格式重建
                // 设备故障后稍等再重建，避免可复现的故障导致每秒反复开关设备
                retry_at = if failed { Some(now + Duration::from_millis(500)) } else { None };
            }
        }
    }

    protocol::encode_simple(&mut out, Kind::Unsubscribe);
    let _ = sock.send_to(&out, server);
    drop(pipeline);
}

/// 回声测试的起音判定（逐样本）：安静 200ms 之后开始起振（越过 0.02），并在起振后 5ms 内越过 0.1，
/// 才算一次脉冲到达；之后 200ms 内持续有声都不再触发。
///
/// 起振阶段（0.02–0.1 之间的头几个样本，重采样/插值时常见）不能直接触发静默期，
/// 否则紧接着越过 0.1 的样本会被当成"持续声音"忽略，大部分脉冲都测不到。
#[derive(Default)]
pub struct OnsetGate {
    quiet_until: u64,
    rise_at: Option<u64>,
}

impl OnsetGate {
    const QUIET_US: u64 = 200_000;
    const RISE_US: u64 = 5_000;

    /// 喂一个样本（时刻 `t` µs，幅度 `a`），返回这个样本是否是一次起音。
    pub fn feed(&mut self, t: u64, a: f32) -> bool {
        if a <= 0.02 {
            return false;
        }
        if t >= self.quiet_until {
            self.rise_at = Some(t);
        }
        self.quiet_until = t + Self::QUIET_US;
        match self.rise_at {
            Some(r) if a > 0.1 => {
                self.rise_at = None;
                t - r <= Self::RISE_US
            }
            _ => false,
        }
    }
}

/// 不输出时的轻量起音检测（与本机采集探针相同的判据）。
fn probe_packet(
    stats: &ReceiverStats,
    payload: &[u8],
    frames: usize,
    ch: usize,
    rate: u32,
    arrival: u64,
    gate: &mut OnsetGate,
) {
    let first = arrival.saturating_sub(frames as u64 * 1_000_000 / rate as u64);
    for (f, fr) in payload.chunks_exact(2 * ch).enumerate() {
        let a = fr
            .chunks_exact(2)
            .fold(0f32, |m, b| m.max((i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).abs()));
        if gate.feed(first + f as u64 * 1_000_000 / rate as u64, a) {
            stats.probe_onset_us.store(first + f as u64 * 1_000_000 / rate as u64, Ordering::Relaxed);
            stats.probe_count.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::OnsetGate;

    /// 1kHz 脉冲，前几个样本只有 0.02–0.1（起振），每 0.5–0.75s 一次：每个都要测到，且只测到一次。
    #[test]
    fn onset_gate_catches_every_soft_rise_click() {
        let mut g = OnsetGate::default();
        let (mut hits, mut clicks) = (Vec::new(), Vec::new());
        let mut start = 300_000u64;
        for i in 0..20u64 {
            clicks.push(start);
            for k in 0..240u64 {
                let t = start + k * 1_000_000 / 48_000;
                // 2ms 线性淡入的 0.8 幅度正弦
                let env = (k as f32 / 96.0).min(1.0);
                let a = 0.8 * env * ((k as f32) * std::f32::consts::TAU / 48.0).sin().abs();
                if g.feed(t, a) {
                    hits.push(t);
                }
            }
            start += 500_000 + (i * 37_000) % 250_000;
        }
        assert_eq!(hits.len(), clicks.len(), "{hits:?}");
        for (h, c) in hits.iter().zip(&clicks) {
            assert!(h - c < 3_000, "起音时刻偏差 {}µs", h - c);
        }
    }

    /// 持续的声音（如音乐）里慢慢变响，不能被当成脉冲。
    #[test]
    fn onset_gate_ignores_slow_swell() {
        let mut g = OnsetGate::default();
        let mut hits = 0;
        for k in 0..48_000u64 {
            let a = 0.03 + 0.5 * k as f32 / 48_000.0;
            if g.feed(k * 1_000_000 / 48_000, a) {
                hits += 1;
            }
        }
        assert_eq!(hits, 0);
    }
}
