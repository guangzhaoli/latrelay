// GUI 发布版在 Windows 上不弹黑色控制台窗口；CLI 子命令会挂回父控制台。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[macro_use]
mod i18n;
mod icon;
mod audio;
mod autostart;
#[cfg(target_os = "macos")]
mod awdl;
mod config;
mod dsp;
mod gui;
mod jitter;
mod net;
mod protocol;
mod receiver;
mod pcm;
mod resample;
mod sender;
mod tray;
mod ui_kit;
mod update;
mod util;
mod voice;
#[cfg(windows)]
mod wasapi;
#[cfg(windows)]
mod win;

use clap::{Parser, Subcommand};
use receiver::{Receiver, ReceiverConfig};
use sender::{ChannelMode, Sender, SenderConfig};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "latrelay", version, about = "LatRelay — 面向电竞的超低延迟局域网音频中继")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// 本机在其他设备上显示的名字
    #[arg(long, global = true)]
    name: Option<String>,
    /// 图形界面启动后最小化（开机自启时使用）
    #[arg(long)]
    minimized: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// 列出音频设备
    Devices,
    /// Windows：探测各播放设备的独占模式能力（最小周期、支持的格式）
    #[cfg(windows)]
    #[command(hide = true)]
    WinProbe,
    /// 搜索局域网内的发送端
    Discover {
        #[arg(long, default_value_t = protocol::DEFAULT_PORT)]
        port: u16,
    },
    /// 发送端：把本机声音或麦克风发给其他设备
    Send(SendArgs),
    /// 接收端：接收并播放另一台设备的声音
    Recv(RecvArgs),
    /// 回声实测（发起方）：发送脉冲，测量经对端 `reflect` 回来的真实往返延迟
    Echo {
        /// 运行 `reflect` 的对端地址（可带端口，默认 47800）。用 --capture 时不需要
        peer: Option<String>,
        /// 不经网络收回声，而是回环采集本机这个播放设备，检测脉冲回来的时刻。
        /// 用来测任意回传路径（例如对端把声音经另一款软件传回本机、播放到这个设备）
        #[arg(long)]
        capture: Option<String>,
        /// 本机发送端口
        #[arg(long, default_value_t = protocol::DEFAULT_PORT)]
        port: u16,
        #[arg(long, default_value_t = 2.0)]
        packet_ms: f32,
        /// 测多少个脉冲
        #[arg(long, default_value_t = 40)]
        count: usize,
        /// 在脉冲底下垫一个持续的低电平底音（幅度，如 0.01；须低于检测门限 0.02），
        /// 让链路上始终有声音，排除对方软件在静音时暂停 / 重新缓冲的影响
        #[arg(long, default_value_t = 0.0)]
        bed: f32,
    },
    /// 回声实测（反射方）：接收对端声音播放到某设备，再回环采集该设备发回去
    Reflect {
        /// 运行 `echo` 的对端地址
        peer: String,
        /// 播放/回环的设备名（默认 = 系统默认播放设备）
        #[arg(long)]
        device: Option<String>,
        #[arg(long, default_value_t = 32)]
        buffer: u32,
        #[arg(long, default_value_t = 2.0)]
        target_ms: f32,
        #[arg(long)]
        no_lowlat: bool,
        /// 本机发送端口
        #[arg(long, default_value_t = protocol::DEFAULT_PORT)]
        port: u16,
        /// 对端（echo 发起方）的端口
        #[arg(long, default_value_t = protocol::DEFAULT_PORT)]
        peer_port: u16,
    },
}

#[derive(clap::Args)]
struct SendArgs {
    /// 音源设备名（默认 = 系统默认）
    #[arg(long)]
    source: Option<String>,
    /// 采集输入设备（麦克风）而不是系统声音
    #[arg(long)]
    mic: bool,
    #[arg(long, default_value_t = protocol::DEFAULT_PORT)]
    port: u16,
    /// 每包时长（毫秒），越小延迟越低、包率越高
    #[arg(long, default_value_t = 2.0)]
    packet_ms: f32,
    /// 设备缓冲帧数（0 = 默认）
    #[arg(long, default_value_t = 32)]
    buffer: u32,
    /// 单声道传输（带宽减半，适合麦克风）
    #[arg(long)]
    mono: bool,
    #[arg(long, default_value_t = 0.0)]
    gain_db: f32,
    /// 噪声门阈值（dB），例如 -50；不填则关闭
    #[arg(long)]
    gate_db: Option<f32>,
    /// RNNoise 降噪（增加 10ms 延迟，仅 48kHz）
    #[arg(long)]
    denoise: bool,
    /// 回声消除（仅麦克风；消除本机 LatRelay 接收端播放的声音，+10ms，与降噪共用）
    #[arg(long)]
    aec: bool,
    /// 自动增益（仅麦克风，+10ms，与降噪共用）
    #[arg(long)]
    agc: bool,
    /// 配对码
    #[arg(long, default_value_t = 0)]
    pin: u32,
    /// 发送 440Hz 测试音
    #[arg(long)]
    tone: bool,
    /// 关闭 Windows 引擎周期优化
    #[arg(long)]
    no_lowlat: bool,
    /// 不打印统计
    #[arg(long, short)]
    quiet: bool,
}

#[derive(clap::Args)]
struct RecvArgs {
    /// 发送端地址（IP 或 IP:端口）；不填则自动搜索并连接第一个
    server: Option<String>,
    /// 输出设备名（默认 = 系统默认）。用作虚拟麦克风时填虚拟声卡，如 "CABLE Input" / "BlackHole 2ch"
    #[arg(long)]
    output: Option<String>,
    #[arg(long, default_value_t = 32)]
    buffer: u32,
    /// 目标抖动缓冲（毫秒）；自适应模式下为下限
    #[arg(long, default_value_t = 2.0)]
    target_ms: f32,
    /// 固定缓冲（关闭自适应）
    #[arg(long)]
    fixed: bool,
    #[arg(long, default_value_t = 0.0)]
    gain_db: f32,
    #[arg(long, default_value_t = 0)]
    pin: u32,
    #[arg(long)]
    no_lowlat: bool,
    /// Windows：独占模式输出（绕过系统混音，周期约 3ms；占用期间其他程序不能在这个设备上出声）
    #[arg(long)]
    exclusive: bool,
    #[arg(long, short)]
    quiet: bool,
}

fn main() {
    #[cfg(windows)]
    {
        win::attach_parent_console();
        win::raise_process_priority();
    }
    let cli = Cli::parse();
    let name = cli.name.clone().unwrap_or_else(net::default_device_name);
    let r = match cli.cmd {
        None => gui::run(cli.minimized),
        Some(Cmd::Devices) => {
            cmd_devices();
            Ok(())
        }
        #[cfg(windows)]
        Some(Cmd::WinProbe) => {
            for l in wasapi::probe_exclusive() {
                println!("{l}");
            }
            Ok(())
        }
        Some(Cmd::Discover { port }) => {
            cmd_discover(port);
            Ok(())
        }
        Some(Cmd::Send(a)) => cmd_send(a, name),
        Some(Cmd::Recv(a)) => cmd_recv(a, name),
        Some(Cmd::Echo { peer, capture, port, packet_ms, count, bed }) => {
            cmd_echo(peer, capture, port, packet_ms, count, bed.clamp(0.0, 0.015), name)
        }
        Some(Cmd::Reflect { peer, device, buffer, target_ms, no_lowlat, port, peer_port }) => {
            cmd_reflect(peer, device, buffer, target_ms, !no_lowlat, port, peer_port, name)
        }
    };
    if let Err(e) = r {
        eprintln!("错误：{e:#}");
        std::process::exit(1);
    }
}

fn cmd_devices() {
    println!("可用音源（发送端）：");
    for s in audio::list_sources() {
        println!("  {}", s.label());
    }
    println!("\n播放设备（接收端）：");
    for (n, d) in audio::list_outputs() {
        let v = if audio::is_virtual_cable(&n) { "  ← 虚拟声卡，可作虚拟麦克风" } else { "" };
        println!("  {n}{}{v}", if d { "（默认）" } else { "" });
    }
    println!("\n本机 IP：{}", ips());
}

fn ips() -> String {
    net::local_ipv4().iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ")
}

fn cmd_discover(port: u16) {
    let found = net::discover(port, Duration::from_millis(800));
    if found.is_empty() {
        println!("没有发现发送端。确认对方已运行 `latrelay send`，且防火墙放行 UDP {port}。");
    }
    for f in found {
        println!(
            "{}  {}（{}）音源：{}  {}Hz/{}ch  {}{}",
            f.addr,
            f.info.name,
            f.info.os,
            f.info.source,
            f.info.sample_rate,
            f.info.channels,
            if f.info.needs_pin { "需要配对码 " } else { "" },
            format_args!("响应 {:.1}ms", f.rtt.as_secs_f64() * 1000.0)
        );
    }
}

fn wait_ctrl_c() -> std::sync::mpsc::Receiver<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = ctrlc_lite(move || {
        let _ = tx.send(());
    });
    rx
}

/// 极简 Ctrl-C：依赖进程退出时 Drop 不执行的问题由各模块自身的超时清理兜底
/// （发送端 3 秒后自动移除不再心跳的接收端）。
fn ctrlc_lite<F: Fn() + Send + 'static>(_f: F) -> Result<(), ()> {
    Ok(())
}

fn cmd_send(a: SendArgs, name: String) -> anyhow::Result<()> {
    let cfg = SenderConfig {
        source: a.source,
        loopback: !a.mic,
        port: a.port,
        packet_ms: a.packet_ms,
        buffer_frames: a.buffer,
        channels: if a.mono { ChannelMode::Mono } else { ChannelMode::Auto },
        gain_db: a.gain_db,
        gate: a.gate_db.is_some(),
        gate_db: a.gate_db.unwrap_or(-50.0),
        denoise: a.denoise,
        aec: a.aec,
        agc: a.agc,
        pin: a.pin,
        tone: a.tone,
        win_lowlat: !a.no_lowlat,
        ..Default::default()
    };
    let s = Sender::start(cfg, name.clone())?;
    let st = &s.stats;
    println!(
        "发送端「{name}」已启动：{}，{}Hz/{}ch，每包 {} 帧。本机 IP：{}  端口：{}",
        st.source.lock().unwrap(),
        st.sample_rate.load(Ordering::Relaxed),
        st.channels.load(Ordering::Relaxed),
        st.packet_frames.load(Ordering::Relaxed),
        ips(),
        s.port
    );
    let rate = st.sample_rate.load(Ordering::Relaxed);
    if a.denoise && rate != 48000 && rate != 0 {
        eprintln!("注意：音源是 {rate} Hz，RNNoise 降噪只支持 48000 Hz，本次不生效");
    }
    if let Some(e) = st.engine.lock().unwrap().as_ref() {
        println!("Windows 音频引擎：{e}");
    }
    let _stop = wait_ctrl_c();
    let mut last_pk = 0u64;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        if a.quiet {
            continue;
        }
        let pk = st.packets_sent.load(Ordering::Relaxed);
        let clients = st.clients.lock().unwrap().clone();
        let peak = st.take_peak();
        let names: Vec<String> = clients.iter().map(|c| format!("{}@{}", c.name, c.addr.ip())).collect();
        let err = st.last_error.lock().unwrap().clone().unwrap_or_default();
        println!(
            "接收端 {}：[{}]  {}包/s  采集延迟 {:.2}ms  回调 {} 帧  电平 {:>5.1}dB  send最长 {}µs  发送失败 {} {}",
            clients.len(),
            names.join(", "),
            pk - last_pk,
            st.capture_latency_us.load(Ordering::Relaxed) as f64 / 1000.0,
            st.callback_frames.load(Ordering::Relaxed),
            20.0 * peak.max(1e-6).log10(),
            st.send_max_us.swap(0, Ordering::Relaxed),
            st.send_errors.load(Ordering::Relaxed),
            err
        );
        last_pk = pk;
    }
}

fn recv_cfg(a: &RecvArgs, server: String) -> ReceiverConfig {
    ReceiverConfig {
        server,
        output: a.output.clone(),
        buffer_frames: a.buffer,
        target_ms: a.target_ms,
        adaptive: !a.fixed,
        gain_db: a.gain_db,
        pin: a.pin,
        win_lowlat: !a.no_lowlat,
        win_exclusive: a.exclusive,
        no_output: false,
    }
}

fn cmd_recv(a: RecvArgs, name: String) -> anyhow::Result<()> {
    let server = match a.server.clone() {
        Some(s) => s,
        None => {
            println!("正在搜索发送端…");
            let f = net::discover(protocol::DEFAULT_PORT, Duration::from_millis(800));
            let first = f.first().ok_or_else(|| anyhow::anyhow!("没有发现发送端，请直接指定 IP"))?;
            println!("找到 {}（{}），连接中…", first.info.name, first.addr);
            first.addr.to_string()
        }
    };
    let r = Receiver::start(recv_cfg(&a, server), name)?;
    println!("接收端已启动，连接 {}", r.server);
    loop {
        std::thread::sleep(Duration::from_secs(1));
        if !a.quiet {
            print_recv_stats(&r);
        }
    }
}

fn print_recv_stats(r: &Receiver) {
    let st = &r.stats;
    let j = &r.jitter;
    let src_rate = st.src_rate.load(Ordering::Relaxed).max(1) as f64;
    let ms = |frames: u32| frames as f64 * 1000.0 / src_rate;
    let rtt = st.rtt_us.load(Ordering::Relaxed) as f64 / 1000.0;
    let fill = ms(j.fill_frames.load(Ordering::Relaxed));
    let lat = receiver::latency(st, j);
    let out = lat.output;
    let est = lat.total();
    let err = st.last_error.lock().unwrap().clone().unwrap_or_default();
    println!(
        "{} {} | RTT {:.2}ms 抖动 {:.2}ms | 缓冲 {:.1}/{:.1}ms | 输出 {:.2}ms 回调 {}帧/{:.2}ms | 估计端到端 {:.1}ms（发送 {:.1} 网络 {:.2} 缓冲 {:.1}）| 丢 {} 迟 {} 欠载 {} xrun {} 中断 {} 网络滞留最大 {:.1}ms 卡顿 {}次/30s（最长 {:.0}ms） 漂移 {:+.0}ppm {}",
        st.state().label(),
        st.sender_name.lock().unwrap(),
        rtt,
        st.jitter_us.load(Ordering::Relaxed) as f64 / 1000.0,
        fill,
        ms(j.target_frames.load(Ordering::Relaxed)),
        out,
        j.callback_frames.load(Ordering::Relaxed),
        j.callback_interval_us.load(Ordering::Relaxed) as f64 / 1000.0,
        est,
        lat.send,
        lat.net,
        lat.buffer,
        st.lost.load(Ordering::Relaxed),
        st.late.load(Ordering::Relaxed),
        j.underruns.load(Ordering::Relaxed),
        st.device_xruns.load(Ordering::Relaxed),
        j.stream_gaps.load(Ordering::Relaxed),
        j.max_hold_us.swap(0, Ordering::Relaxed) as f64 / 1000.0,
        j.stall_count.load(Ordering::Relaxed),
        j.stall_peak_us.load(Ordering::Relaxed) as f64 / 1000.0,
        j.drift_ppm(),
        err,
    );
    if let Some(e) = st.engine.lock().unwrap().as_ref() {
        println!("  Windows 音频引擎：{e}");
    }
    // 周期性卡顿：状态变化时提示一次（不是每秒都打印）
    {
        use std::sync::atomic::AtomicU8;
        static LAST: AtomicU8 = AtomicU8::new(0);
        let adv = receiver::stall_advice(st, j);
        let now = match &adv {
            None => 0,
            Some(a) if a.covered => 1,
            Some(_) => 2,
        };
        if LAST.swap(now, Ordering::Relaxed) != now
            && let Some(a) = adv
        {
            println!("  提示：{}", a.message());
        }
    }
}

/// 本机回环采集的起音检测（`echo --capture`）：与接收端探针相同的判据。
struct CaptureProbe {
    onset_us: std::sync::Arc<std::sync::atomic::AtomicU64>,
    count: std::sync::Arc<std::sync::atomic::AtomicU64>,
    _stream: cpal::Stream,
}

fn capture_probe(dev: &str) -> anyhow::Result<CaptureProbe> {
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;
    let device = audio::find_output(Some(dev))?;
    let onset_us = Arc::new(AtomicU64::new(0));
    let count = Arc::new(AtomicU64::new(0));
    let (o2, c2) = (onset_us.clone(), count.clone());
    let opened = audio::open_input(
        &device,
        true,
        32,
        |rate, ch| {
            let (o, c) = (o2.clone(), c2.clone());
            let mut gate = receiver::OnsetGate::default();
            move |data: &[f32], info: &cpal::InputCallbackInfo| {
                let now = protocol::now_us();
                let ts = info.timestamp();
                let cap_lat = ts.callback.saturating_duration_since(ts.capture).as_micros() as u64;
                let first = now.saturating_sub(cap_lat);
                for (f, fr) in data.chunks_exact(ch).enumerate() {
                    let t = first + f as u64 * 1_000_000 / rate as u64;
                    let a = fr.iter().fold(0f32, |m, s| m.max(s.abs()));
                    if gate.feed(t, a) {
                        o.store(t, Ordering::Relaxed);
                        c.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        },
        |e| eprintln!("采集设备错误：{e}"),
    )?;
    use cpal::traits::StreamTrait;
    opened.stream.play()?;
    Ok(CaptureProbe { onset_us, count, _stream: opened.stream })
}

fn cmd_echo(
    peer: Option<String>,
    capture: Option<String>,
    port: u16,
    packet_ms: f32,
    count: usize,
    bed: f32,
    name: String,
) -> anyhow::Result<()> {
    let s = Sender::start(
        SenderConfig { click: true, click_bed: bed, packet_ms, port, ..Default::default() },
        format!("{name}-echo"),
    )?;
    // 回声从哪里回来：网络（对端 reflect）或本机设备回环采集
    let (r, probe) = match (&capture, &peer) {
        (Some(dev), _) => (None, Some(capture_probe(dev)?)),
        (None, Some(peer)) => (
            Some(Receiver::start(
                ReceiverConfig { server: peer.clone(), no_output: true, ..Default::default() },
                format!("{name}-echo"),
            )?),
            None,
        ),
        (None, None) => anyhow::bail!("需要对端地址，或用 --capture <播放设备> 从本机采集回声"),
    };
    let probe_state = || match (&r, &probe) {
        (Some(r), _) => (r.stats.probe_count.load(Ordering::Relaxed), r.stats.probe_onset_us.load(Ordering::Relaxed)),
        (_, Some(p)) => (p.count.load(Ordering::Relaxed), p.onset_us.load(Ordering::Relaxed)),
        _ => (0, 0),
    };
    match &capture {
        Some(dev) => println!(
            "回声测试：向本机端口 {port} 发送脉冲，回环采集本机「{dev}」检测回声（本机 IP：{}）",
            ips()
        ),
        None => println!(
            "回声测试：向本机端口 {port} 发送脉冲；请在对端运行：latrelay reflect <本机IP>（本机 IP：{}）",
            ips()
        ),
    }
    // 回声超过这个时间还没测到，就算这个脉冲丢了（断音、卡顿把它吞掉了）。
    const ECHO_TIMEOUT_US: u64 = 400_000;
    let mut seen = 0u64;
    let mut samples: Vec<f64> = Vec::new();
    // 已发出的脉冲数（最近一个之后再等 ECHO_TIMEOUT 才算发完），用来统计丢失率
    let (mut sent, mut last_click, mut matched_click) = (0usize, 0u64, 0u64);
    let t0 = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(20));
        let click = s.stats.last_click_us.load(Ordering::Relaxed);
        if click != last_click {
            if sent >= count {
                break;
            }
            last_click = click;
            sent += 1;
        }
        let (n, onset) = probe_state();
        if n != seen {
            seen = n;
            // 每个脉冲最多配对一次回声
            if click != matched_click && onset > click && onset - click < ECHO_TIMEOUT_US {
                matched_click = click;
                let ms = (onset - click) as f64 / 1000.0;
                samples.push(ms);
                println!("脉冲 #{:<3} 往返 {:.2}ms", sent, ms);
            }
        }
        if sent >= count && protocol::now_us().saturating_sub(last_click) > ECHO_TIMEOUT_US {
            break;
        }
        if t0.elapsed() > Duration::from_secs(5) && samples.is_empty() && t0.elapsed().as_secs() % 5 == 0 {
            match &r {
                Some(r) => println!(
                    "尚未收到回声…（对端订阅数 {}，收到对端包 {}，状态 {}）",
                    s.stats.clients.lock().unwrap().len(),
                    r.stats.packets.load(Ordering::Relaxed),
                    r.stats.state().label()
                ),
                None => println!("尚未检测到回声…（订阅本机脉冲的设备数 {}）", s.stats.clients.lock().unwrap().len()),
            }
            std::thread::sleep(Duration::from_millis(1000));
        }
    }
    let lost = sent - samples.len();
    if samples.is_empty() {
        anyhow::bail!("发出 {sent} 个脉冲，一个回声都没测到");
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |p: f64| samples[((samples.len() - 1) as f64 * p).round() as usize];
    let path = if capture.is_some() {
        "脉冲 → 经对端绕回 → 本机设备播放 → 本机回环采集"
    } else {
        "脉冲 → 对端播放 → 对端回环采集 → 回到本机网络层"
    };
    println!(
        "\n实测往返（{path}）：最小 {:.2}ms  中位 {:.2}ms  P95 {:.2}ms  丢失 {lost}/{sent}（{:.0}%）",
        pct(0.0),
        pct(0.5),
        pct(0.95),
        lost as f64 * 100.0 / sent as f64
    );
    if capture.is_none() {
        println!("单程端到端约为往返的一半（对端的播放+采集计入，本机播放未计入）。");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_reflect(
    peer: String,
    device: Option<String>,
    buffer: u32,
    target_ms: f32,
    lowlat: bool,
    port: u16,
    peer_port: u16,
    name: String,
) -> anyhow::Result<()> {
    let server = if peer.contains(':') { peer } else { format!("{peer}:{peer_port}") };
    let r = Receiver::start(
        ReceiverConfig {
            server,
            output: device.clone(),
            buffer_frames: buffer,
            target_ms,
            win_lowlat: lowlat,
            ..Default::default()
        },
        format!("{name}-reflect"),
    )?;
    let s = Sender::start(
        SenderConfig {
            source: device,
            loopback: true,
            buffer_frames: buffer,
            win_lowlat: lowlat,
            port,
            ..Default::default()
        },
        format!("{name}-reflect"),
    )?;
    println!("反射端已启动：播放对端声音，并回环采集「{}」发回。", s.stats.source.lock().unwrap());
    loop {
        std::thread::sleep(Duration::from_secs(1));
        print_recv_stats(&r);
        println!(
            "  回环采集：回调 {} 帧，采集延迟 {:.2}ms，send最长 {}µs，订阅者 {}",
            s.stats.callback_frames.load(Ordering::Relaxed),
            s.stats.capture_latency_us.load(Ordering::Relaxed) as f64 / 1000.0,
            s.stats.send_max_us.swap(0, Ordering::Relaxed),
            s.stats.clients.lock().unwrap().len()
        );
    }
}
