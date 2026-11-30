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
#[command(name = "latrelay", version, about = "LatRelay — ultra-low-latency LAN audio relay for gaming")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Name this machine shows on other devices
    #[arg(long, global = true)]
    name: Option<String>,
    /// Start the GUI minimized (used by launch at login)
    #[arg(long)]
    minimized: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// List audio devices
    Devices,
    /// Windows: probe exclusive-mode support of each playback device (min period, formats)
    #[cfg(windows)]
    #[command(hide = true)]
    WinProbe,
    /// Find senders on the LAN
    Discover {
        #[arg(long, default_value_t = protocol::DEFAULT_PORT)]
        port: u16,
    },
    /// Sender: stream this machine's system audio or microphone
    Send(SendArgs),
    /// Receiver: play audio from another device
    Recv(RecvArgs),
    /// Echo test (initiator): send clicks and measure the real round trip through a peer running `reflect`
    Echo {
        /// Address of the peer running `reflect` (port optional, default 47800). Not needed with --capture
        peer: Option<String>,
        /// Instead of receiving the echo over the network, loopback-capture this local playback device.
        /// Measures any return path (e.g. the peer sends audio back through another app to this device)
        #[arg(long)]
        capture: Option<String>,
        /// Local send port
        #[arg(long, default_value_t = protocol::DEFAULT_PORT)]
        port: u16,
        #[arg(long, default_value_t = 2.0)]
        packet_ms: f32,
        /// Number of clicks
        #[arg(long, default_value_t = 40)]
        count: usize,
        /// Add a constant low-level bed under the clicks (amplitude, e.g. 0.01; must stay below the 0.02 threshold)
        /// so the path never goes silent and other software cannot pause or rebuffer on silence
        #[arg(long, default_value_t = 0.0)]
        bed: f32,
    },
    /// Echo test (reflector): play the peer's audio on a device and loop it back
    Reflect {
        /// Address of the peer running `echo`
        peer: String,
        /// Playback/loopback device (default: system default output)
        #[arg(long)]
        device: Option<String>,
        #[arg(long, default_value_t = 32)]
        buffer: u32,
        #[arg(long, default_value_t = 2.0)]
        target_ms: f32,
        #[arg(long)]
        no_lowlat: bool,
        /// Local send port
        #[arg(long, default_value_t = protocol::DEFAULT_PORT)]
        port: u16,
        /// Port of the peer running `echo`
        #[arg(long, default_value_t = protocol::DEFAULT_PORT)]
        peer_port: u16,
    },
}

#[derive(clap::Args)]
struct SendArgs {
    /// Source device name (default: system default)
    #[arg(long)]
    source: Option<String>,
    /// Capture an input device (microphone) instead of system audio
    #[arg(long)]
    mic: bool,
    #[arg(long, default_value_t = protocol::DEFAULT_PORT)]
    port: u16,
    /// Packet duration in ms; smaller means lower latency and more packets
    #[arg(long, default_value_t = 2.0)]
    packet_ms: f32,
    /// Device buffer size in frames (0 = default)
    #[arg(long, default_value_t = 32)]
    buffer: u32,
    /// Send mono (half the bandwidth, good for microphones)
    #[arg(long)]
    mono: bool,
    #[arg(long, default_value_t = 0.0)]
    gain_db: f32,
    /// Noise gate threshold in dB, e.g. -50; off if omitted
    #[arg(long)]
    gate_db: Option<f32>,
    /// RNNoise noise suppression (+10 ms, 48 kHz only)
    #[arg(long)]
    denoise: bool,
    /// Echo cancellation (mic only; removes audio played by the local LatRelay receiver, +10 ms, shared with denoise)
    #[arg(long)]
    aec: bool,
    /// Automatic gain control (mic only, +10 ms, shared with denoise)
    #[arg(long)]
    agc: bool,
    /// Pairing PIN
    #[arg(long, default_value_t = 0)]
    pin: u32,
    /// Send a 440 Hz test tone
    #[arg(long)]
    tone: bool,
    /// Disable the Windows audio engine period tweak
    #[arg(long)]
    no_lowlat: bool,
    /// Do not print stats
    #[arg(long, short)]
    quiet: bool,
}

#[derive(clap::Args)]
struct RecvArgs {
    /// Sender address (IP or IP:port); if omitted, discover and connect to the first one
    server: Option<String>,
    /// Output device (default: system default). For a virtual mic use a virtual cable, e.g. "CABLE Input" / "BlackHole 2ch"
    #[arg(long)]
    output: Option<String>,
    #[arg(long, default_value_t = 32)]
    buffer: u32,
    /// Target jitter buffer in ms; the floor in adaptive mode
    #[arg(long, default_value_t = 2.0)]
    target_ms: f32,
    /// Fixed buffer (disable adaptive)
    #[arg(long)]
    fixed: bool,
    #[arg(long, default_value_t = 0.0)]
    gain_db: f32,
    #[arg(long, default_value_t = 0)]
    pin: u32,
    #[arg(long)]
    no_lowlat: bool,
    /// Windows: exclusive-mode output (bypasses the system mixer, ~3 ms period; other apps cannot use the device meanwhile)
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
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn cmd_devices() {
    println!("Sources (send):");
    for s in audio::list_sources() {
        println!("  {}", s.label());
    }
    println!("\nOutputs (receive):");
    for (n, d) in audio::list_outputs() {
        let v = if audio::is_virtual_cable(&n) { "  <- virtual cable, usable as a virtual mic" } else { "" };
        println!("  {n}{}{v}", if d { " (default)" } else { "" });
    }
    println!("\nLocal IP: {}", ips());
}

fn ips() -> String {
    net::local_ipv4().iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ")
}

fn cmd_discover(port: u16) {
    let found = net::discover(port, Duration::from_millis(800));
    if found.is_empty() {
        println!("No senders found. Make sure the other machine runs `latrelay send` and the firewall allows UDP {port}.");
    }
    for f in found {
        println!(
            "{}  {} ({})  source: {}  {}Hz/{}ch  {}{}",
            f.addr,
            f.info.name,
            f.info.os,
            f.info.source,
            f.info.sample_rate,
            f.info.channels,
            if f.info.needs_pin { "PIN required  " } else { "" },
            format_args!("rtt {:.1}ms", f.rtt.as_secs_f64() * 1000.0)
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
        "Sender \"{name}\" started: {}, {}Hz/{}ch, {} frames/packet. Local IP: {}  port: {}",
        st.source.lock().unwrap(),
        st.sample_rate.load(Ordering::Relaxed),
        st.channels.load(Ordering::Relaxed),
        st.packet_frames.load(Ordering::Relaxed),
        ips(),
        s.port
    );
    let rate = st.sample_rate.load(Ordering::Relaxed);
    if a.denoise && rate != 48000 && rate != 0 {
        eprintln!("note: source is {rate} Hz; RNNoise only supports 48000 Hz, denoise disabled");
    }
    if let Some(e) = st.engine.lock().unwrap().as_ref() {
        println!("Windows audio engine: {e}");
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
            "receivers {}: [{}]  {} pkt/s  capture {:.2}ms  callback {} frames  level {:>5.1}dB  send max {}µs  send errors {} {}",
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
            println!("Searching for senders…");
            let f = net::discover(protocol::DEFAULT_PORT, Duration::from_millis(800));
            let first = f.first().ok_or_else(|| anyhow::anyhow!("no senders found; pass an IP address"))?;
            println!("Found {} ({}), connecting…", first.info.name, first.addr);
            first.addr.to_string()
        }
    };
    let r = Receiver::start(recv_cfg(&a, server), name)?;
    println!("Receiver started, connecting to {}", r.server);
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
        "{} {} | RTT {:.2}ms jitter {:.2}ms | buffer {:.1}/{:.1}ms | output {:.2}ms callback {}fr/{:.2}ms | est. end-to-end {:.1}ms (send {:.1} net {:.2} buffer {:.1}) | lost {} late {} underrun {} xrun {} gaps {} max hold {:.1}ms stalls {}/30s (max {:.0}ms) drift {:+.0}ppm {}",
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
        println!("  Windows audio engine: {e}");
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
            println!("  hint: {}", a.message());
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
        |e| eprintln!("capture device error: {e}"),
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
        (None, None) => anyhow::bail!("a peer address is required, or use --capture <output device> to capture the echo locally"),
    };
    let probe_state = || match (&r, &probe) {
        (Some(r), _) => (r.stats.probe_count.load(Ordering::Relaxed), r.stats.probe_onset_us.load(Ordering::Relaxed)),
        (_, Some(p)) => (p.count.load(Ordering::Relaxed), p.onset_us.load(Ordering::Relaxed)),
        _ => (0, 0),
    };
    match &capture {
        Some(dev) => println!(
            "Echo test: sending clicks on local port {port}, detecting the echo by loopback-capturing \"{dev}\" (local IP: {})",
            ips()
        ),
        None => println!(
            "Echo test: sending clicks on local port {port}; on the peer run: latrelay reflect <this IP> (local IP: {})",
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
                println!("click #{:<3} round trip {:.2}ms", sent, ms);
            }
        }
        if sent >= count && protocol::now_us().saturating_sub(last_click) > ECHO_TIMEOUT_US {
            break;
        }
        if t0.elapsed() > Duration::from_secs(5) && samples.is_empty() && t0.elapsed().as_secs() % 5 == 0 {
            match &r {
                Some(r) => println!(
                    "No echo yet… (peer subscribers {}, packets from peer {}, state {})",
                    s.stats.clients.lock().unwrap().len(),
                    r.stats.packets.load(Ordering::Relaxed),
                    r.stats.state().label()
                ),
                None => println!("No echo detected yet… (devices subscribed to the clicks: {})", s.stats.clients.lock().unwrap().len()),
            }
            std::thread::sleep(Duration::from_millis(1000));
        }
    }
    let lost = sent - samples.len();
    if samples.is_empty() {
        anyhow::bail!("sent {sent} clicks but detected no echo");
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |p: f64| samples[((samples.len() - 1) as f64 * p).round() as usize];
    let path = if capture.is_some() {
        "click -> peer and back -> local playback -> local loopback capture"
    } else {
        "click -> peer playback -> peer loopback capture -> back over the network"
    };
    println!(
        "\nMeasured round trip ({path}): min {:.2}ms  median {:.2}ms  P95 {:.2}ms  lost {lost}/{sent} ({:.0}%)",
        pct(0.0),
        pct(0.5),
        pct(0.95),
        lost as f64 * 100.0 / sent as f64
    );
    if capture.is_none() {
        println!("One-way end-to-end is roughly half the round trip (includes peer playback + capture, not local playback).");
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
    println!("Reflector started: playing the peer's audio and looping \"{}\" back.", s.stats.source.lock().unwrap());
    loop {
        std::thread::sleep(Duration::from_secs(1));
        print_recv_stats(&r);
        println!(
            "  loopback: callback {} frames, capture {:.2}ms, send max {}µs, subscribers {}",
            s.stats.callback_frames.load(Ordering::Relaxed),
            s.stats.capture_latency_us.load(Ordering::Relaxed) as f64 / 1000.0,
            s.stats.send_max_us.swap(0, Ordering::Relaxed),
            s.stats.clients.lock().unwrap().len()
        );
    }
}
